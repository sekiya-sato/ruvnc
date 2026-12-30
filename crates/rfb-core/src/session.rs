//! ブロッキングしない RFB クライアントの状態機械。受け取ったバイトを `receive` に渡し、
//! 送るバイトを `take_output` で取り出す。WebSocket の上で動く Web クライアントが使う。
//!
//! 受信は 2 段で処理する。矩形 1 つ分のバイトがそろったかをヘッダーだけで判定し (zlib の状態は
//! 巻き戻せないため)、そろった矩形だけを `Decoder` に渡す。

use std::io;
use std::time::Duration;

use crate::clipboard::{self, CLIENT_CUT_TEXT, EXTENDED_CLIPBOARD, Peer};
use crate::codec::{
    COPY_RECT, CURSOR, DESKTOP_SIZE, Decoder, EXTENDED_DESKTOP_SIZE, LAST_RECT, RAW,
    REQUEST_WINDOW, TIGHT, ZRLE,
};
use crate::desktops::{self, VIRTUAL_DESKTOPS, VirtualDesktops};
use crate::pace::{FramePacer, LinkSpeed, QUALITY_HOLD, quality_for, request_window};
use crate::{MAX_RECTANGLES, MAX_TEXT, Password, PixelFormat, Rect, framebuffer_area, invalid};

/// 1 辺の上限。これより大きいカーソルは不正として扱う。
pub const MAX_CURSOR_SIDE: u16 = 256;
/// サーバーのクリップボードのメッセージの上限 (これを超えると切断する)。上限内でも
/// `clipboard::MAX_CLIPBOARD` を超えるテキストは読み捨てる。
const MAX_CUT_TEXT: usize = 16 * 1024 * 1024;
const CONTROL: u32 = 0xffe3;
const SUPER: u32 = 0xffeb;
const LEFT: u32 = 0xff51;
const RIGHT: u32 = 0xff53;
/// Tight の圧縮レベル 1 (低遅延)。
const COMPRESS_LEVEL_1: i32 = -255;

#[derive(Clone, Copy, Debug)]
pub struct SessionOptions {
    /// JPEG の画質 0～9。`None` は可逆圧縮だけ。自動調整では上限になる。
    pub quality: Option<u8>,
    /// 回線の推定に合わせて JPEG の画質を下げる。
    pub adaptive_quality: bool,
    /// 自動調整で下げる下限。
    pub min_quality: u8,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            quality: None,
            adaptive_quality: false,
            min_quality: 1,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    /// 認証と初期化が終わった。
    Connected {
        width: u16,
        height: u16,
        name: String,
    },
    /// 画面の大きさが変わった。画面全体を描き直す。
    Resized {
        width: u16,
        height: u16,
    },
    /// 画面更新を 1 回分受け取った。
    Frame,
    /// カーソルの形が変わった (`cursor` で取り出す)。
    Cursor,
    Bell,
    /// サーバーのクリップボード。改行は CRLF。
    ServerText(String),
    /// 仮想デスクトップの一覧か、表示中のデスクトップが変わった (`desktops` で取り出す)。
    Desktops,
    /// 自動調整で JPEG の画質が変わった。
    Quality(u8),
}

/// RGBA のカーソル画像。大きさ 0 は非表示。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Version,
    SecurityTypes,
    SecurityType33,
    Challenge,
    SecurityResult,
    ServerInit,
    Normal,
    /// 画面更新の途中。残りの矩形数 (`None` は LastRect まで)。
    Update(Option<u16>),
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Version {
    V33,
    V37,
    V38,
}

pub struct ClientSession {
    state: State,
    version: Version,
    password: Password,
    options: SessionOptions,
    input: Vec<u8>,
    start: usize,
    output: Vec<u8>,
    events: Vec<Event>,
    decoder: Decoder,
    width: u16,
    height: u16,
    pixels: Vec<u32>,
    dirty: Option<Rect>,
    cursor: CursorImage,
    clipboard: Peer,
    /// 手元から送ったテキスト。サーバーの要求に応えるために残す。
    local_text: Option<String>,
    desktops: Option<VirtualDesktops>,
    /// 呼び出し側が渡した現在の時刻。
    now: Duration,
    link: LinkSpeed,
    pacer: FramePacer,
    /// 自動調整で使っている画質 (`options.quality` は上限)。
    quality: Option<u8>,
    quality_changed: Option<Duration>,
    /// 受信中の更新で続きを待った時間。復号と描画の時間は含めない。
    waited: Duration,
    /// 続きを待ち始めた時刻。処理中は `None`。
    idle_since: Option<Duration>,
    /// 受信中の更新のバイト数。
    update_bytes: u64,
    /// これまでに受け取ったバイト数と、処理したバイト数。
    received: u64,
    consumed: u64,
    /// 更新の先頭を含むかたまりの終わり。回線の推定は、ここより後に届いたバイトで行う。
    measure_from: u64,
    requested_at: Option<Duration>,
    /// 回線に合わせた間隔で、次の差分要求を送ってよい時刻。
    not_before: Option<Duration>,
    /// 間隔を空けるために送らずにいる差分要求がある。
    request_pending: bool,
    /// まだ応えられていない要求の数と、サーバーが要求を 1 件ずつ数えること。
    requests: u8,
    window: bool,
}

impl ClientSession {
    pub fn new(password: Password, options: SessionOptions) -> io::Result<Self> {
        if options.quality.is_some_and(|quality| quality > 9) {
            return Err(invalid("JPEG quality must be between 0 and 9"));
        }
        Ok(Self {
            state: State::Version,
            version: Version::V38,
            password,
            options,
            input: Vec::new(),
            start: 0,
            output: Vec::new(),
            events: Vec::new(),
            decoder: Decoder::default(),
            width: 0,
            height: 0,
            pixels: Vec::new(),
            dirty: None,
            cursor: CursorImage::default(),
            clipboard: Peer::new(CLIENT_CUT_TEXT),
            local_text: None,
            desktops: None,
            now: Duration::ZERO,
            link: LinkSpeed::default(),
            pacer: FramePacer::default(),
            quality: options.quality,
            quality_changed: None,
            waited: Duration::ZERO,
            idle_since: None,
            update_bytes: 0,
            received: 0,
            consumed: 0,
            measure_from: 0,
            requested_at: None,
            not_before: None,
            request_pending: false,
            requests: 0,
            window: false,
        })
    }

    /// `receive` と同じ。`now` は任意の起点からの時刻で、回線の推定と更新の間隔に使う。
    pub fn receive_at(&mut self, bytes: &[u8], now: Duration) -> io::Result<()> {
        self.busy(now);
        let result = self.receive(bytes);
        self.idle(now);
        result
    }

    /// `receive_at` と同じだが、次の更新の要求ができたところで戻る。処理の残りがあれば真を
    /// 返すので、出力を送ってから空のバイト列で呼び直す。復号の間にサーバーを待たせない。
    pub fn receive_until_request(&mut self, bytes: &[u8], now: Duration) -> io::Result<bool> {
        self.busy(now);
        let result = self.process(bytes, true);
        self.idle(now);
        result
    }

    /// 待つのをやめて、受信したバイトの処理や描画を始める時刻を知らせる。
    pub fn busy(&mut self, now: Duration) {
        self.now = self.now.max(now);
        if let Some(since) = self.idle_since.take() {
            self.waited += self.now.saturating_sub(since);
        }
    }

    /// 処理や描画を終えて、続きを待ち始める時刻を知らせる。
    pub fn idle(&mut self, now: Duration) {
        self.now = self.now.max(now);
        self.idle_since = Some(self.now);
    }

    /// 間隔を空けていた差分要求を、送ってよい時刻なら送る。まだなら待つ時間を返す。
    pub fn tick(&mut self, now: Duration) -> Option<Duration> {
        self.now = self.now.max(now);
        if !self.request_pending || !self.connected() {
            return None;
        }
        match self.not_before {
            Some(at) if at > self.now => Some(at - self.now),
            _ => {
                self.fill_requests();
                self.not_before
                    .filter(|_| self.request_pending)
                    .map(|at| at.saturating_sub(self.now))
            }
        }
    }

    fn request_limit(&self) -> u8 {
        request_window(self.window, self.link.kbps, self.pacer.interval())
    }

    /// 差分要求を上限まで送る。間隔を空ける分は `tick` に任せる。
    fn fill_requests(&mut self) {
        self.request_pending = false;
        while self.requests < self.request_limit() {
            if self.not_before.is_some_and(|at| at > self.now) {
                self.request_pending = true;
                break;
            }
            self.request(true);
        }
    }

    /// サーバーから届いたバイトを処理する。エラーの後は接続を閉じる。
    pub fn receive(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.process(bytes, false).map(|_| ())
    }

    fn process(&mut self, bytes: &[u8], until_request: bool) -> io::Result<bool> {
        if self.state == State::Failed {
            return Err(invalid("RFB session already failed"));
        }
        self.input.extend_from_slice(bytes);
        self.received += bytes.len() as u64;
        let result = loop {
            let requested = self.requested_at;
            match self.step() {
                Ok(true) if until_request && self.requested_at != requested => break Ok(true),
                Ok(true) => (),
                Ok(false) => break Ok(false),
                Err(error) => break Err(error),
            }
        };
        if result.is_err() {
            self.state = State::Failed;
        }
        // 処理済みのバイトを捨てる。大きな更新の途中では捨てずに続きを待つ。
        if self.start > 0 && (self.start == self.input.len() || self.start >= 64 * 1024) {
            self.input.drain(..self.start);
            self.start = 0;
        }
        result
    }

    /// サーバーへ送るバイトを取り出す。
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// 前回から描き変わった範囲。
    pub fn take_dirty(&mut self) -> Option<Rect> {
        self.dirty.take()
    }

    /// 画面更新を受信している途中か。
    pub fn receiving(&self) -> bool {
        matches!(self.state, State::Update(_))
    }

    pub fn connected(&self) -> bool {
        matches!(self.state, State::Normal | State::Update(_))
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// 画面の画素 (0x00RRGGBB、行の幅は `width`)。
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    pub fn cursor(&self) -> &CursorImage {
        &self.cursor
    }

    pub fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
        if !self.connected() {
            return;
        }
        let (x, y) = (
            x.min(self.width.saturating_sub(1)),
            y.min(self.height.saturating_sub(1)),
        );
        let [xh, xl] = x.to_be_bytes();
        let [yh, yl] = y.to_be_bytes();
        self.output.extend_from_slice(&[5, buttons, xh, xl, yh, yl]);
    }

    pub fn key(&mut self, keysym: u32, down: bool) {
        if !self.connected() {
            return;
        }
        self.output.extend_from_slice(&[4, u8::from(down), 0, 0]);
        self.output.extend_from_slice(&keysym.to_be_bytes());
    }

    /// 手元のクリップボードのテキストを送る。サーバーが拡張クリップボードに対応していれば UTF-8、
    /// していなければ Latin-1 (表せない文字は ?) で送る。送れなければ `false`。
    pub fn cut_text(&mut self, text: &str) -> bool {
        self.local_text = Some(text.to_owned());
        if !self.connected() {
            return false;
        }
        match self.clipboard.announce(text) {
            Some(message) => {
                self.output.extend_from_slice(&message);
                true
            }
            None => false,
        }
    }

    /// サーバーの仮想デスクトップの一覧。サーバーが送ってこなければ `None`。
    pub fn desktops(&self) -> Option<&VirtualDesktops> {
        self.desktops.as_ref()
    }

    /// 仮想デスクトップを切り替える。サーバーの Windows に Ctrl+Win+←/→ を必要な回数だけ送る。
    pub fn switch_desktop(&mut self, index: usize) -> bool {
        let Some(from) = self.desktops.as_ref().and_then(|list| list.current) else {
            return false;
        };
        if !self.connected() || index == from {
            return false;
        }
        let arrow = if index > from { RIGHT } else { LEFT };
        self.key(CONTROL, true);
        self.key(SUPER, true);
        for _ in 0..index.abs_diff(from) {
            self.key(arrow, true);
            self.key(arrow, false);
        }
        self.key(SUPER, false);
        self.key(CONTROL, false);
        true
    }

    /// 回線の推定 (kbit/s)。大きな更新を受け取るまでは `None`。
    pub fn link_kbps(&self) -> Option<f64> {
        self.link.kbps
    }

    /// 回線に合わせて間引いている更新の頻度 (回/s)。間引いていなければ `None`。
    pub fn paced_rate(&self) -> Option<f64> {
        self.pacer
            .interval()
            .map(|interval| 1.0 / interval.as_secs_f64())
    }

    /// いま要求している JPEG の画質 (`None` は可逆)。
    pub fn quality(&self) -> Option<u8> {
        self.quality
    }

    /// JPEG の画質 (自動調整では上限) を変え、画面全体を送り直してもらう。
    pub fn set_quality(&mut self, quality: Option<u8>, adaptive: bool) -> io::Result<()> {
        if quality.is_some_and(|quality| quality > 9) {
            return Err(invalid("JPEG quality must be between 0 and 9"));
        }
        self.options.quality = quality;
        self.options.adaptive_quality = adaptive;
        self.quality = quality;
        self.quality_changed = None;
        if self.connected() {
            self.send_encodings();
            self.request(false);
        }
        Ok(())
    }

    /// 画面全体を送り直してもらう。
    pub fn request_full_update(&mut self) {
        if self.connected() {
            self.request(false);
        }
    }

    fn available(&self) -> &[u8] {
        &self.input[self.start..]
    }

    /// `count` バイトがそろっていれば返す (消費はしない)。
    fn peek(&self, count: usize) -> Option<&[u8]> {
        self.available().get(..count)
    }

    fn consume(&mut self, count: usize) {
        self.start += count;
        self.consumed += count as u64;
    }

    /// 処理を 1 段進める。続きのバイトが必要なら `false`。
    fn step(&mut self) -> io::Result<bool> {
        match self.state {
            State::Version => {
                let Some(banner) = self.peek(12) else {
                    return Ok(false);
                };
                let version = match banner {
                    b"RFB 003.003\n" => Version::V33,
                    b"RFB 003.007\n" => Version::V37,
                    // UltraVNC などは 3.8 より新しい版を名乗ることがある。3.8 で応じる。
                    _ if banner.starts_with(b"RFB 003.") => Version::V38,
                    _ => return Err(invalid("unsupported RFB version")),
                };
                self.consume(12);
                self.version = version;
                self.output.extend_from_slice(match version {
                    Version::V33 => b"RFB 003.003\n",
                    Version::V37 => b"RFB 003.007\n",
                    Version::V38 => b"RFB 003.008\n",
                });
                self.state = if version == Version::V33 {
                    State::SecurityType33
                } else {
                    State::SecurityTypes
                };
            }
            State::SecurityType33 => {
                let Some(bytes) = self.peek(4) else {
                    return Ok(false);
                };
                match u32::from_be_bytes(bytes.try_into().unwrap()) {
                    0 => return self.reason(4).map(|_| false),
                    2 => {
                        self.consume(4);
                        self.state = State::Challenge;
                    }
                    _ => return Err(invalid("server does not offer VNC Authentication")),
                }
            }
            State::SecurityTypes => {
                let Some(&[count]) = self.peek(1) else {
                    return Ok(false);
                };
                if count == 0 {
                    return self.reason(1).map(|_| false);
                }
                let Some(types) = self.peek(1 + usize::from(count)) else {
                    return Ok(false);
                };
                if !types[1..].contains(&2) {
                    return Err(invalid("server does not offer VNC Authentication"));
                }
                self.consume(1 + usize::from(count));
                self.output.push(2);
                self.state = State::Challenge;
            }
            State::Challenge => {
                let Some(challenge) = self.peek(16) else {
                    return Ok(false);
                };
                let response = self.password.response(challenge.try_into().unwrap());
                self.consume(16);
                self.output.extend_from_slice(&response);
                self.state = State::SecurityResult;
            }
            State::SecurityResult => {
                let Some(bytes) = self.peek(4) else {
                    return Ok(false);
                };
                if bytes != [0; 4] {
                    if self.version == Version::V38 {
                        let reason = self.text(4)?;
                        let Some(reason) = reason else {
                            return Ok(false);
                        };
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "VNC authentication failed",
                    ));
                }
                self.consume(4);
                self.output.push(1); // ClientInit: 共有する。
                self.state = State::ServerInit;
            }
            State::ServerInit => {
                let Some(head) = self.peek(24) else {
                    return Ok(false);
                };
                let width = u16::from_be_bytes([head[0], head[1]]);
                let height = u16::from_be_bytes([head[2], head[3]]);
                let Some(name) = self.text(20)? else {
                    return Ok(false);
                };
                let area = framebuffer_area(width, height)?;
                let length = 24
                    + self.available()[20..24]
                        .iter()
                        .fold(0_usize, |value, &byte| value << 8 | usize::from(byte));
                self.consume(length);
                (self.width, self.height) = (width, height);
                self.pixels = vec![0; area];
                let mut format = vec![0, 0, 0, 0];
                format.extend_from_slice(&PixelFormat::RGB.encode());
                self.output.extend_from_slice(&format);
                self.send_encodings();
                self.request(false);
                self.events.push(Event::Connected {
                    width,
                    height,
                    name,
                });
                self.state = State::Normal;
            }
            State::Normal => {
                let Some(&[kind]) = self.peek(1) else {
                    return Ok(false);
                };
                match kind {
                    0 => {
                        let Some(head) = self.peek(4) else {
                            return Ok(false);
                        };
                        let count = u16::from_be_bytes([head[2], head[3]]);
                        if count > MAX_RECTANGLES && count != u16::MAX {
                            return Err(invalid("too many framebuffer rectangles"));
                        }
                        self.consume(4);
                        self.waited = Duration::ZERO;
                        self.update_bytes = 4;
                        self.measure_from = self.received;
                        // 次の差分要求を先に送り、この更新を描く間にサーバーが次の画面を用意できるようにする。
                        // 回線が細いときは、回線に収まる間隔まで待つ。
                        self.requests = self.requests.saturating_sub(1);
                        self.fill_requests();
                        self.state = State::Update((count != u16::MAX).then_some(count));
                    }
                    2 => {
                        self.consume(1);
                        self.events.push(Event::Bell);
                    }
                    clipboard::SERVER_CUT_TEXT => {
                        let Some(head) = self.peek(8) else {
                            return Ok(false);
                        };
                        // 負の長さは拡張クリップボードのメッセージ。
                        let length = i32::from_be_bytes(head[4..8].try_into().unwrap())
                            .unsigned_abs() as usize;
                        if length > MAX_CUT_TEXT {
                            return Err(invalid("server clipboard text is too large"));
                        }
                        let Some(bytes) = self.peek(8 + length) else {
                            return Ok(false);
                        };
                        let message = clipboard::read(&mut &bytes[1..])?;
                        self.consume(8 + length);
                        let response =
                            self.clipboard
                                .receive(message, self.local_text.as_deref(), true);
                        if let Some(reply) = response.reply {
                            self.output.extend_from_slice(&reply);
                        }
                        if let Some(text) = response.set {
                            self.events.push(Event::ServerText(text));
                        }
                    }
                    desktops::MESSAGE => {
                        let Some(length) = desktops_length(self.available()) else {
                            return Ok(false);
                        };
                        let list = VirtualDesktops::read(&mut &self.available()[1..length])?;
                        self.consume(length);
                        self.desktops = Some(list);
                        self.events.push(Event::Desktops);
                    }
                    kind => return Err(invalid(format!("unsupported RFB server message: {kind}"))),
                }
            }
            State::Update(Some(0)) => self.finish_update(),
            State::Update(remaining) => {
                let Some(head) = self.peek(12) else {
                    return Ok(false);
                };
                let rect = Rect::decode(head[..8].try_into().unwrap());
                let encoding = i32::from_be_bytes(head[8..12].try_into().unwrap());
                let Some(length) = rect_length(encoding, rect, &self.available()[12..])? else {
                    return Ok(false);
                };
                if self.available().len() < 12 + length {
                    return Ok(false);
                }
                let start = self.start + 12;
                let payload = self.input[start..start + length].to_vec();
                self.consume(12 + length);
                self.update_bytes += 12 + length as u64;
                if encoding == LAST_RECT {
                    self.finish_update();
                    return Ok(true);
                }
                self.rectangle(encoding, rect, &payload)?;
                self.state = State::Update(remaining.map(|count| count - 1));
            }
            State::Failed => return Err(invalid("RFB session already failed")),
        }
        Ok(true)
    }

    fn finish_update(&mut self) {
        self.events.push(Event::Frame);
        self.state = State::Normal;
        self.pace();
        if self.window {
            self.fill_requests();
        }
    }

    /// 受け取った更新から回線を推定し、次の要求の時刻と JPEG の画質を決める。
    fn pace(&mut self) {
        // 先頭と同じかたまりで届いたバイトは、届くまでの時間が分からないので推定に使わない。
        self.link
            .record(self.consumed.saturating_sub(self.measure_from), self.waited);
        let interval = self
            .pacer
            .record(self.update_bytes, self.link.kbps, self.now);
        // 要求は前回の要求から一定の間隔で送る。更新ごとの大きさに引きずられず、なめらかに見える。
        self.not_before = interval.zip(self.requested_at).map(|(gap, at)| at + gap);
        let (Some(kbps), true) = (self.link.kbps, self.options.adaptive_quality) else {
            return;
        };
        let (Some(configured), Some(current)) = (self.options.quality, self.quality) else {
            return;
        };
        let wanted = quality_for(kbps, configured, self.options.min_quality);
        if wanted == current
            || self.link.samples < 3
            || self
                .quality_changed
                .is_some_and(|at| self.now.saturating_sub(at) < QUALITY_HOLD)
        {
            return;
        }
        self.quality = Some(wanted);
        self.quality_changed = Some(self.now);
        self.send_encodings();
        self.events.push(Event::Quality(wanted));
        if wanted > current {
            // 低い画質で送られた部分は、変わるまでぼやけたままになるため送り直してもらう。
            self.request(false);
        }
    }

    fn rectangle(&mut self, encoding: i32, rect: Rect, mut payload: &[u8]) -> io::Result<()> {
        match encoding {
            REQUEST_WINDOW => self.window = true,
            CURSOR => {
                self.cursor = cursor_image(rect, payload)?;
                self.events.push(Event::Cursor);
            }
            DESKTOP_SIZE | EXTENDED_DESKTOP_SIZE => {
                // 拡張版で x と y がともに 0 でない場合は、サーバーが大きさの変更を断った通知。
                if encoding == EXTENDED_DESKTOP_SIZE && rect.x != 0 && rect.y != 0 {
                    return Ok(());
                }
                let area = framebuffer_area(rect.width, rect.height)?;
                (self.width, self.height) = (rect.width, rect.height);
                self.pixels.clear();
                self.pixels.resize(area, 0);
                self.dirty = None;
                self.events.push(Event::Resized {
                    width: rect.width,
                    height: rect.height,
                });
                self.request(false);
            }
            _ => {
                if !rect.fits(self.width, self.height) {
                    return Err(invalid("framebuffer rectangle outside desktop"));
                }
                self.decoder.rectangle(
                    &mut payload,
                    encoding,
                    rect,
                    usize::from(self.width),
                    usize::from(self.height),
                    &mut self.pixels,
                )?;
                if !payload.is_empty() {
                    return Err(invalid("extra bytes after framebuffer rectangle"));
                }
                self.dirty = Some(self.dirty.map_or(rect, |dirty| dirty.union(rect)));
            }
        }
        Ok(())
    }

    /// `offset` に長さ付きの文字列があれば返す (消費はしない)。
    fn text(&self, offset: usize) -> io::Result<Option<String>> {
        let Some(head) = self.peek(offset + 4) else {
            return Ok(None);
        };
        let length = u32::from_be_bytes(head[offset..].try_into().unwrap()) as usize;
        if length > MAX_TEXT {
            return Err(invalid("RFB text exceeds 64 KiB"));
        }
        Ok(self
            .peek(offset + 4 + length)
            .map(|bytes| String::from_utf8_lossy(&bytes[offset + 4..]).into_owned()))
    }

    /// 接続を断られた理由を読んでエラーにする。
    fn reason(&self, offset: usize) -> io::Result<()> {
        match self.text(offset)? {
            Some(reason) => Err(invalid(reason)),
            None => Ok(()),
        }
    }

    fn send_encodings(&mut self) {
        let quality = self.quality.map(|quality| -32 + i32::from(quality));
        let formats = [
            TIGHT,
            ZRLE,
            RAW,
            COPY_RECT,
            CURSOR,
            DESKTOP_SIZE,
            LAST_RECT,
            EXTENDED_CLIPBOARD,
            VIRTUAL_DESKTOPS,
            REQUEST_WINDOW,
            COMPRESS_LEVEL_1,
        ];
        let count = (formats.len() + usize::from(quality.is_some())) as u16;
        self.output.extend_from_slice(&[2, 0]);
        self.output.extend_from_slice(&count.to_be_bytes());
        for id in formats.into_iter().chain(quality) {
            self.output.extend_from_slice(&id.to_be_bytes());
        }
    }

    fn request(&mut self, incremental: bool) {
        let [wh, wl] = self.width.to_be_bytes();
        let [hh, hl] = self.height.to_be_bytes();
        self.output
            .extend_from_slice(&[3, u8::from(incremental), 0, 0, 0, 0, wh, wl, hh, hl]);
        self.requests = if self.window {
            self.requests.saturating_add(1)
        } else {
            1
        };
        if incremental {
            self.requested_at = Some(self.now);
            if self.request_limit() > 1 {
                // 先行する要求も一定の間隔で送る。
                self.not_before = self.pacer.interval().map(|interval| self.now + interval);
            }
        }
    }
}

/// 矩形 1 つ分 (ヘッダーの後ろ) のバイト数。判定に足りなければ `None`。
pub fn rect_length(encoding: i32, rect: Rect, data: &[u8]) -> io::Result<Option<usize>> {
    let (width, height) = (usize::from(rect.width), usize::from(rect.height));
    let mask = width.div_ceil(8) * height;
    Ok(match encoding {
        RAW => Some(rect.area() * 4),
        COPY_RECT => Some(4),
        ZRLE => data
            .get(..4)
            .map(|bytes| 4 + u32::from_be_bytes(bytes.try_into().unwrap()) as usize),
        TIGHT => tight_length(rect, data)?,
        CURSOR if width == 0 && height == 0 => Some(0),
        CURSOR => Some(rect.area() * 4 + mask),
        DESKTOP_SIZE | LAST_RECT | REQUEST_WINDOW => Some(0),
        EXTENDED_DESKTOP_SIZE => data.first().map(|&screens| 4 + usize::from(screens) * 16),
        _ => {
            return Err(invalid(format!(
                "unsupported RFB rectangle encoding {encoding}"
            )));
        }
    })
}

fn tight_length(rect: Rect, data: &[u8]) -> io::Result<Option<usize>> {
    let Some(&control) = data.first() else {
        return Ok(None);
    };
    let mode = control >> 4;
    let mut position = 1;
    match mode {
        8 => return Ok(Some(1 + 3)),
        9 => return Ok(compact_length(&data[1..]).map(|(length, size)| 1 + size + length)),
        0..=7 => (),
        _ => return Err(invalid("unsupported Tight subencoding")),
    }
    let filter = if mode & 4 != 0 {
        let Some(&filter) = data.get(position) else {
            return Ok(None);
        };
        position += 1;
        filter
    } else {
        0
    };
    let expected = match filter {
        0 | 2 => rect.area() * 3,
        1 => {
            let Some(&count) = data.get(position) else {
                return Ok(None);
            };
            let colors = usize::from(count) + 1;
            position += 1 + colors * 3;
            if colors == 2 {
                usize::from(rect.width).div_ceil(8) * usize::from(rect.height)
            } else {
                rect.area()
            }
        }
        _ => return Err(invalid("unknown Tight filter")),
    };
    if expected < 12 {
        return Ok(Some(position + expected));
    }
    Ok(data
        .get(position..)
        .and_then(compact_length)
        .map(|(length, size)| position + size + length))
}

/// 仮想デスクトップの一覧のメッセージ全体の長さ。足りなければ `None`。
fn desktops_length(data: &[u8]) -> Option<usize> {
    let count = usize::from(u16::from_be_bytes(data.get(4..6)?.try_into().unwrap()));
    let mut position = 6;
    for _ in 0..count.min(desktops::MAX_DESKTOPS + 1) {
        let length = usize::from(u16::from_be_bytes(
            data.get(position..position + 2)?.try_into().unwrap(),
        ));
        position += 2 + length;
    }
    (data.len() >= position).then_some(position)
}

/// Tight の可変長の長さ。値と、長さ自体のバイト数。
fn compact_length(data: &[u8]) -> Option<(usize, usize)> {
    let mut length = 0;
    for (index, &byte) in data.iter().take(3).enumerate() {
        let bits = if index == 2 { byte } else { byte & 127 };
        length |= usize::from(bits) << (7 * index);
        if index == 2 || byte & 128 == 0 {
            return Some((length, index + 1));
        }
    }
    None
}

fn cursor_image(rect: Rect, data: &[u8]) -> io::Result<CursorImage> {
    if rect.width == 0 && rect.height == 0 {
        return Ok(CursorImage::default());
    }
    if rect.width > MAX_CURSOR_SIDE
        || rect.height > MAX_CURSOR_SIDE
        || rect.x >= rect.width
        || rect.y >= rect.height
    {
        return Err(invalid("invalid Cursor size or hot spot"));
    }
    let (width, area) = (usize::from(rect.width), rect.area());
    let (colors, mask) = data.split_at(area * 4);
    let stride = width.div_ceil(8);
    let mut rgba = Vec::with_capacity(area * 4);
    for (index, pixel) in colors.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (index % width, index / width);
        let visible = mask[y * stride + x / 8] & (128 >> (x % 8)) != 0;
        // 画素形式は RGB (リトルエンディアンの 0x00RRGGBB)。
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], if visible { 255 } else { 0 }]);
    }
    Ok(CursorImage {
        width: rect.width,
        height: rect.height,
        hot_x: rect.x,
        hot_y: rect.y,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(width: u16, height: u16) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// 接続を終え、回線を測れる大きさの Raw の更新を受け取るセッション。
    fn connected() -> ClientSession {
        let options = SessionOptions::default();
        let mut session = ClientSession::new(Password::new(b"abc").unwrap(), options).unwrap();
        session.receive(b"RFB 003.008\n").unwrap();
        session.receive(&[1, 2]).unwrap();
        session.receive(&[0; 16]).unwrap();
        session.receive(&[0; 4]).unwrap();
        let mut init = vec![0, 200, 0, 200];
        init.extend_from_slice(&PixelFormat::RGB.encode());
        init.extend_from_slice(&[0, 0, 0, 1, b'x']);
        session.receive(&init).unwrap();
        assert!(session.connected());
        session.take_output();
        session
    }

    const UPDATE: [u8; 16] = [0, 0, 0, 1, 0, 0, 0, 0, 0, 200, 0, 200, 0, 0, 0, 0];

    #[test]
    fn the_link_estimate_leaves_out_local_work() {
        let ms = Duration::from_millis;
        let mut session = connected();
        session.receive_at(&UPDATE, ms(100)).unwrap();
        // 復号と描画に 500 ms かかり、続きは 10 ms 待って届いた。
        session.busy(ms(100));
        session.idle(ms(600));
        session.receive_at(&vec![0; 160_000], ms(610)).unwrap();
        let kbps = session.link_kbps().unwrap();
        assert!((120_000.0..136_000.0).contains(&kbps), "{kbps}");
    }

    #[test]
    fn the_next_request_is_ready_before_the_update_is_decoded() {
        let mut session = connected();
        let mut bytes = UPDATE.to_vec();
        bytes.extend(vec![0; 160_000]);
        let now = Duration::from_millis(100);
        assert!(session.receive_until_request(&bytes, now).unwrap());
        assert!(!session.take_output().is_empty());
        assert!(!session.take_events().contains(&Event::Frame));
        assert!(!session.receive_until_request(&[], now).unwrap());
        assert!(session.take_events().contains(&Event::Frame));
    }

    #[test]
    fn compact_length_reads_one_to_three_bytes() {
        assert_eq!(compact_length(&[5]), Some((5, 1)));
        assert_eq!(
            compact_length(&[0x90, 0x01]),
            Some((0x90 & 127 | 1 << 7, 2))
        );
        assert_eq!(compact_length(&[0xff, 0xff, 0xff]), Some((0x3f_ffff, 3)));
        assert_eq!(compact_length(&[0x80]), None);
    }

    #[test]
    fn tight_length_needs_only_headers() {
        // Fill.
        assert_eq!(tight_length(rect(8, 8), &[0x80]).unwrap(), Some(4));
        // JPEG with a 2-byte length.
        assert_eq!(
            tight_length(rect(8, 8), &[0x90, 0x81, 0x01]).unwrap(),
            Some(1 + 2 + 129)
        );
        // Two-color palette, 8x1 => 1 byte of bitmap, sent uncompressed.
        let palette = [0x40, 1, 1, 0, 0, 0, 255, 255, 255];
        assert_eq!(tight_length(rect(8, 1), &palette).unwrap(), Some(9 + 1));
        assert_eq!(tight_length(rect(8, 1), &palette[..2]).unwrap(), None);
        // Plain RGB, 4x4 => 48 bytes, compressed to 7.
        assert_eq!(tight_length(rect(4, 4), &[0x00, 7]).unwrap(), Some(2 + 7));
        assert!(tight_length(rect(4, 4), &[0xa0]).is_err());
    }

    #[test]
    fn cursor_mask_becomes_alpha() {
        let cursor = Rect {
            x: 1,
            y: 0,
            width: 2,
            height: 1,
        };
        let data = [0, 0, 255, 0, 255, 0, 0, 0, 0b1000_0000];
        let image = cursor_image(cursor, &data).unwrap();
        assert_eq!(image.rgba, [255, 0, 0, 255, 0, 0, 255, 0]);
        assert_eq!((image.hot_x, image.hot_y), (1, 0));
    }

    #[test]
    fn handshake_waits_for_complete_messages() {
        let mut session = ClientSession::new(
            Password::new(b"testvnc").unwrap(),
            SessionOptions::default(),
        )
        .unwrap();
        session.receive(b"RFB 003.0").unwrap();
        assert!(session.take_output().is_empty());
        session.receive(b"08\n").unwrap();
        assert_eq!(session.take_output(), b"RFB 003.008\n");
        session.receive(&[2, 1]).unwrap();
        assert!(session.take_output().is_empty());
        session.receive(&[2]).unwrap();
        assert_eq!(session.take_output(), [2]);
        session.receive(&[0; 16]).unwrap();
        assert_eq!(session.take_output().len(), 16);
        session.receive(&[0, 0, 0, 1, 0, 0, 0, 3, b'b']).unwrap();
        let error = session.receive(b"ad").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "bad");
    }
}
