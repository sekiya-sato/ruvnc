//! Brynhildr 2 のパブリックモード (モード 5) のクライアント。
//!
//! 通信形式は、作者がパブリックドメインで公開したクライアントのサンプルソース
//! 「ブリュンヒルデ零式改参」 (<https://blog.x-row.net/?p=11892>) に基づく。
//! 同じポートへ操作系と画像系の 2 本を接続する。操作系は 256 バイトのヘッダーを 1 往復ずつ
//! やり取りし、画像系には画面全体の JPEG が届く。
//!
//! 通信は暗号化されず、パスワードも簡単に復元できる形で流れる。

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::rfb::{Input, Traffic, enable_keepalive, framebuffer_area};

pub const DEFAULT_PORT: u16 = 55500;
pub const MAX_PASSWORD: usize = 16;

const HEADER: usize = 256;
const PUBLIC_MODE: i32 = 5;
const INTERVAL: Duration = Duration::from_millis(10);
const TIMEOUT: Duration = Duration::from_secs(10);
/// 画像系をつなぐまでに、操作系で往復する回数 (サンプルと同じ)。
const WARM_UP: u32 = 5;
const MAX_JPEG: usize = 32 << 20;
/// 送信待ちがこれより多い間は、押し続けたキーの繰り返しを送らない。
const MAX_REPEAT_QUEUE: usize = 4;

const SHIFT: u8 = 0x10;
const KEYSYM_SHIFT: [u32; 2] = [0xffe1, 0xffe2];

fn failure(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

/// パスワード。16 バイトに満たない分は '@' で埋める。
#[derive(Clone)]
pub struct Password([u8; MAX_PASSWORD]);

impl Password {
    pub fn new(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() > MAX_PASSWORD || !bytes.iter().all(|byte| (b' '..=b'~').contains(byte)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Brynhildr password must contain up to 16 printable ASCII bytes",
            ));
        }
        let mut key = [b'@'; MAX_PASSWORD];
        key[..bytes.len()].copy_from_slice(bytes);
        Ok(Self(key))
    }
}

/// ruVNC の JPEG 画質 (0–9) を、Brynhildr の 5 段階 (1、3、5、7、9) に直す。
fn video_quality(quality: u8) -> u8 {
    quality.min(9) | 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Move(i32, i32),
    /// ボタンのヘッダー上の位置と、押したか。
    Button(usize, bool),
    Wheel(i8),
    /// 仮想キーコードと、押したか。
    Key(u8, bool),
}

/// RFB のボタンのビットと、ヘッダー上の位置 (左、中、右)。
const BUTTONS: [(u8, usize); 3] = [(1, 76), (2, 78), (4, 77)];
const WHEEL: [(u8, i8); 2] = [(8, 12), (16, -12)];

/// 256 バイト固定のヘッダー。数値はリトルエンディアン。
struct Header([u8; HEADER]);

impl Header {
    fn set(&mut self, offset: usize, value: i32) {
        self.0[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn get(&self, offset: usize) -> i32 {
        i32::from_le_bytes(self.0[offset..offset + 4].try_into().unwrap())
    }

    /// 操作系で送る 1 回分。
    fn control(
        password: &Password,
        size: (i32, i32),
        quality: u8,
        control: bool,
        event: Option<Event>,
        held: bool,
    ) -> Self {
        let mut header = Self([0; HEADER]);
        header.0[0] = 1; // 通常データ
        header.0[1] = 1; // 操作系
        header.0[36..40].copy_from_slice(b"0000"); // 通信バージョン
        header.set(44, size.0);
        header.set(48, size.1);
        header.set(60, control.into());
        header.0[84] = 1; // モニター番号
        header.set(92, 1); // CoreAudio (音声そのものは求めない)
        header.set(136, held.into());
        header.set(140, quality.into());
        for offset in [168, 172, 176, 180] {
            header.set(offset, 0x7fff); // ゲームパッドなし
        }
        header.0[216..224].copy_from_slice(&1.0_f64.to_le_bytes()); // 等倍
        header.set(228, PUBLIC_MODE);
        header.set(232, 3); // 音質
        header.set(240, 0xffff); // ゲームパッドなし
        match event {
            Some(Event::Move(x, y)) => {
                header.0[64] = 1;
                header.set(68, x);
                header.set(72, y);
            }
            Some(Event::Button(offset, down)) => header.0[offset] = if down { 1 } else { 2 },
            Some(Event::Wheel(amount)) => header.0[79] = amount.cast_unsigned(),
            Some(Event::Key(code, down)) => {
                header.0[80] = code;
                header.0[81] = if down { 0x80 } else { 0 };
                header.set(136, 1);
            }
            None => (),
        }
        // パスワードの照合値。
        let sum = i32::from(header.0[0]) + (header.get(8) & 0xffff);
        header.set(32, !sum);
        for (index, &byte) in password.0.iter().enumerate() {
            header.0[16 + index] = (!byte).wrapping_add((index as i32).wrapping_mul(sum) as u8);
        }
        header
    }

    fn read(stream: &mut TcpStream, traffic: &Traffic) -> io::Result<Self> {
        let mut header = Self([0; HEADER]);
        stream.read_exact(&mut header.0)?;
        traffic.add(0, HEADER as u64);
        Ok(header)
    }
}

#[derive(Default)]
struct Queue {
    events: VecDeque<Event>,
    /// 取り出した入力を送っている途中。
    sending: bool,
    /// 押しているキーの keysym と仮想キーコード。
    keys: Vec<(u32, u8)>,
    position: Option<(i32, i32)>,
    buttons: u8,
    /// 届いた画面の大きさ。入力の座標はこの大きさが前提。
    frame: (u16, u16),
    /// サーバーの画面の大きさ。
    server: (i32, i32),
    closed: bool,
    error: Option<String>,
}

impl Queue {
    /// 続けて届いたマウス移動は、最後の位置だけを残す。
    fn push(&mut self, event: Event) {
        if let (Event::Move(..), Some(last @ Event::Move(..))) = (event, self.events.back_mut()) {
            *last = event;
        } else {
            self.events.push_back(event);
        }
    }

    fn key(&mut self, keysym: u32, down: bool, key: Option<(u8, bool)>) {
        let held = self.keys.iter().position(|&(symbol, _)| symbol == keysym);
        match (held, down) {
            (Some(index), false) => {
                let (_, code) = self.keys.remove(index);
                self.push(Event::Key(code, false));
            }
            (Some(index), true) => {
                if self.events.len() < MAX_REPEAT_QUEUE {
                    self.push(Event::Key(self.keys[index].1, true));
                }
            }
            (None, true) => {
                let Some((code, shift)) = key else {
                    return;
                };
                // AI 操作は、Shift を押さずに大文字や記号の keysym だけを送る。
                let shift = shift && !self.keys.iter().any(|(key, _)| KEYSYM_SHIFT.contains(key));
                if shift {
                    self.push(Event::Key(SHIFT, true));
                }
                self.push(Event::Key(code, true));
                if shift {
                    self.push(Event::Key(SHIFT, false));
                }
                self.keys.push((keysym, code));
            }
            (None, false) => (),
        }
    }

    fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
        let scale = |value: u16, frame: u16, server: i32| {
            (i64::from(value) * i64::from(server) / i64::from(frame.max(1))) as i32
        };
        let position = (
            scale(x, self.frame.0, self.server.0),
            scale(y, self.frame.1, self.server.1),
        );
        if self.position != Some(position) {
            self.position = Some(position);
            self.push(Event::Move(position.0, position.1));
        }
        for (bit, offset) in BUTTONS {
            if (self.buttons ^ buttons) & bit != 0 {
                self.push(Event::Button(offset, buttons & bit != 0));
            }
        }
        for (bit, amount) in WHEEL {
            if buttons & !self.buttons & bit != 0 {
                self.push(Event::Wheel(amount));
            }
        }
        self.buttons = buttons;
    }
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    sent: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self, error: Option<String>) {
        let mut queue = self.lock();
        queue.closed = true;
        if queue.error.is_none() {
            queue.error = error;
        }
        drop(queue);
        self.sent.notify_all();
    }
}

#[derive(Clone)]
pub struct InputSender(Arc<Shared>);

impl InputSender {
    pub fn send(&self, event: Input) -> io::Result<()> {
        let mut queue = self.0.lock();
        if queue.closed {
            return Err(failure(
                queue
                    .error
                    .as_deref()
                    .unwrap_or("Brynhildr connection closed"),
            ));
        }
        match event {
            Input::Key { keysym, down } => queue.key(keysym, down, virtual_key(keysym)),
            Input::Pointer { x, y, buttons } => queue.pointer(x, y, buttons),
        }
        Ok(())
    }

    pub fn supports(&self, event: Input) -> bool {
        match event {
            Input::Key { keysym, .. } => virtual_key(keysym).is_some(),
            Input::Pointer { .. } => true,
        }
    }

    pub fn wait_sent(&self, timeout: Duration) {
        let queue = self.0.lock();
        let _ = self.0.sent.wait_timeout_while(queue, timeout, |queue| {
            !queue.closed && (queue.sending || !queue.events.is_empty())
        });
    }
}

/// keysym に当たる Windows の仮想キーコードと、Shift が要るか。
#[cfg(windows)]
fn virtual_key(keysym: u32) -> Option<(u8, bool)> {
    let (code, shift) = crate::platform::windows::virtual_key(keysym)?;
    Some((
        match code {
            0xa0 | 0xa1 => SHIFT,
            0xa2 | 0xa3 => 0x11, // Ctrl
            0xa4 | 0xa5 => 0x12, // Alt
            0xf3 | 0xf4 => 0x19, // 半角/全角
            _ => code,
        },
        shift,
    ))
}

#[cfg(not(windows))]
fn virtual_key(_keysym: u32) -> Option<(u8, bool)> {
    None
}

/// 操作系の接続。
struct Control {
    stream: TcpStream,
    password: Password,
    quality: u8,
    view_only: bool,
    size: (i32, i32),
    traffic: Traffic,
}

impl Control {
    fn exchange(&mut self, event: Option<Event>, held: bool) -> io::Result<()> {
        let header = Header::control(
            &self.password,
            self.size,
            self.quality,
            !self.view_only,
            event,
            held,
        );
        self.stream.write_all(&header.0)?;
        self.traffic.add(HEADER as u64, 0);
        let reply = Header::read(&mut self.stream, &self.traffic)?;
        match reply.get(228) {
            PUBLIC_MODE => (),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Brynhildr のパスワードが違います",
                ));
            }
            -1 => return Err(failure("ほかのクライアントが Brynhildr に接続中です")),
            mode => {
                return Err(failure(format!(
                    "Brynhildr サーバーが接続を受け付けません (mode {mode})"
                )));
            }
        }
        let size = (reply.get(52), reply.get(56));
        if u16::try_from(size.0).is_ok_and(|width| width > 0)
            && u16::try_from(size.1).is_ok_and(|height| height > 0)
        {
            self.size = size;
        }
        Ok(())
    }

    /// 入力を 1 件ずつ送る。入力がない間も、接続を保つために送り続ける。
    fn run(mut self, shared: &Shared) -> io::Result<()> {
        loop {
            let started = Instant::now();
            let (event, held) = {
                let mut queue = shared.lock();
                if queue.closed {
                    return Ok(());
                }
                let event = queue.events.pop_front();
                queue.sending = event.is_some();
                (event, !queue.keys.is_empty())
            };
            self.exchange(event, held)?;
            {
                let mut queue = shared.lock();
                queue.sending = false;
                queue.server = self.size;
            }
            shared.sent.notify_all();
            std::thread::sleep(INTERVAL.saturating_sub(started.elapsed()));
        }
    }
}

pub struct Client {
    video: TcpStream,
    control: TcpStream,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    traffic: Traffic,
    quality: u8,
    size: (u16, u16),
    pixels: Vec<u32>,
    /// 最後に表示した JPEG。画面が変わらない間も同じものが届き続ける。
    jpeg: Vec<u8>,
}

impl Client {
    /// `stream` は操作系に使う。画像系は同じ接続先へつなぐ。`quality` は 0–9。
    pub fn new(
        stream: TcpStream,
        password: &Password,
        quality: u8,
        view_only: bool,
    ) -> io::Result<Self> {
        configure(&stream)?;
        let traffic = Traffic::default();
        let quality = video_quality(quality);
        let mut control = Control {
            stream: stream.try_clone()?,
            password: password.clone(),
            quality,
            view_only,
            size: (1920, 1080),
            traffic: traffic.clone(),
        };
        for _ in 0..WARM_UP {
            control.exchange(None, false).map_err(|error| {
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                ) {
                    failure(format!(
                        "Brynhildr サーバーが応答しません。brynhildr.ini の publicmode=1 とポートを確認してください ({error})"
                    ))
                } else {
                    error
                }
            })?;
            std::thread::sleep(INTERVAL);
        }
        let video = TcpStream::connect_timeout(&stream.peer_addr()?, TIMEOUT)?;
        configure(&video)?;

        let size = (control.size.0 as u16, control.size.1 as u16);
        let shared = Arc::new(Shared::default());
        {
            let mut queue = shared.lock();
            queue.server = control.size;
            queue.frame = size;
        }
        let mut client = Self {
            video,
            control: stream,
            shared: shared.clone(),
            worker: None,
            traffic,
            quality,
            size,
            pixels: vec![0; framebuffer_area(size.0, size.1)?],
            jpeg: Vec::new(),
        };
        let video = client.video.try_clone()?;
        client.worker = Some(
            std::thread::Builder::new()
                .name("ruvnc-brynhildr-control".into())
                .spawn(move || {
                    let result = control.run(&shared);
                    shared.close(result.err().map(|error| error.to_string()));
                    // 画像を待っている側を起こして、理由を伝える。
                    let _ = video.shutdown(Shutdown::Both);
                })?,
        );
        Ok(client)
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// サーバーに求めている画質 (1、3、5、7、9)。
    pub fn quality(&self) -> u8 {
        self.quality
    }

    pub fn traffic(&self) -> Traffic {
        self.traffic.clone()
    }

    pub fn input_sender(&self) -> InputSender {
        InputSender(self.shared.clone())
    }

    pub fn sockets(&self) -> io::Result<Vec<TcpStream>> {
        Ok(vec![self.video.try_clone()?, self.control.try_clone()?])
    }

    /// 次の画面を受け取る。`incremental` なら、前と違う画面が届くまで待つ。
    pub fn update(&mut self, incremental: bool) -> io::Result<()> {
        self.receive(incremental)
            .map_err(|error| match self.shared.lock().error.take() {
                Some(reason) => failure(reason),
                None => error,
            })
    }

    fn receive(&mut self, incremental: bool) -> io::Result<()> {
        // 応答が途絶えたことは操作系で分かるので、画面が変わるのを待つ間は時間を区切らない。
        self.video
            .set_read_timeout((!incremental).then_some(TIMEOUT))?;
        loop {
            let header = Header::read(&mut self.video, &self.traffic)?;
            let size = usize::try_from(header.get(8))
                .ok()
                .filter(|&size| size <= MAX_JPEG)
                .ok_or_else(|| failure("invalid Brynhildr image size"))?;
            if size == 0 {
                continue;
            }
            let mut jpeg = vec![0; size];
            self.video.read_exact(&mut jpeg)?;
            self.traffic.add(0, size as u64);
            if incremental && jpeg == self.jpeg {
                continue;
            }
            self.decode(&jpeg)?;
            self.jpeg = jpeg;
            self.shared.lock().frame = self.size;
            return Ok(());
        }
    }

    fn decode(&mut self, jpeg: &[u8]) -> io::Result<()> {
        let invalid = |error: jpeg_decoder::Error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Brynhildr image: {error}"),
            )
        };
        let mut decoder = jpeg_decoder::Decoder::new(jpeg);
        decoder.read_info().map_err(invalid)?;
        let info = decoder
            .info()
            .ok_or_else(|| failure("missing JPEG information"))?;
        if info.pixel_format != jpeg_decoder::PixelFormat::RGB24 {
            return Err(failure("unsupported Brynhildr JPEG format"));
        }
        framebuffer_area(info.width, info.height)?;
        let data = decoder.decode().map_err(invalid)?;
        self.pixels.clear();
        self.pixels.extend(
            data.as_chunks::<3>()
                .0
                .iter()
                .map(|&[r, g, b]| u32::from_be_bytes([0, r, g, b])),
        );
        self.size = (info.width, info.height);
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shared.close(None);
        for socket in [&self.video, &self.control] {
            let _ = socket.shutdown(Shutdown::Both);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    enable_keepalive(stream)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    fn jpeg(color: [u8; 3]) -> Vec<u8> {
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90)
            .encode(&color.repeat(64 * 32), 64, 32, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }

    /// 決まった応答だけを返すサーバー。入力のあるヘッダーを `Receiver` へ渡す。
    fn server(mode: i32, images: Vec<Vec<u8>>) -> (TcpStream, Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, received) = channel();
        std::thread::spawn(move || {
            let (mut control, _) = listener.accept().unwrap();
            std::thread::spawn(move || {
                let Ok((mut video, _)) = listener.accept() else {
                    return;
                };
                for image in images {
                    let mut header = Header([0; HEADER]);
                    header.set(8, image.len() as i32);
                    video.write_all(&header.0).unwrap();
                    video.write_all(&image).unwrap();
                }
                // 相手が閉じるまで開いておく。
                let _ = video.read(&mut [0]);
            });
            let mut request = [0; HEADER];
            while control.read_exact(&mut request).is_ok() {
                if request[64..82].iter().any(|&byte| byte != 0) {
                    let _ = sender.send(request.to_vec());
                }
                let mut reply = Header([0; HEADER]);
                reply.set(228, mode);
                reply.set(52, 128);
                reply.set(56, 64);
                if control.write_all(&reply.0).is_err() {
                    break;
                }
            }
        });
        (TcpStream::connect(address).unwrap(), received)
    }

    fn password() -> Password {
        Password::new(b"abc").unwrap()
    }

    #[test]
    fn control_header_follows_the_public_sample() {
        let event = Some(Event::Key(0x41, true));
        let header = Header::control(&password(), (1920, 1080), 7, true, event, false);
        assert_eq!(&header.0[..2], &[1, 1]);
        assert_eq!(&header.0[36..40], b"0000");
        assert_eq!((header.get(44), header.get(48)), (1920, 1080));
        assert_eq!((header.get(60), header.get(140)), (1, 7));
        assert_eq!(&header.0[80..82], &[0x41, 0x80]);
        assert_eq!((header.get(136), header.get(228)), (1, 5));
        // data_type が 1 で本体がないので、照合値は !1、各バイトは !文字 + 位置。
        assert_eq!(header.get(32), !1);
        assert_eq!(header.0[16], !b'a');
        assert_eq!(header.0[17], (!b'b').wrapping_add(1));
        assert_eq!(header.0[31], (!b'@').wrapping_add(15));
    }

    #[test]
    fn passwords_and_quality_are_limited() {
        assert_eq!(Password::new(b"").unwrap().0, [b'@'; 16]);
        assert!(Password::new(b"0123456789abcdef").is_ok());
        assert!(Password::new(b"0123456789abcdefg").is_err());
        assert!(Password::new("あ".as_bytes()).is_err());
        assert_eq!([0, 1, 2, 6, 8, 9].map(video_quality), [1, 1, 3, 7, 9, 9]);
    }

    #[test]
    fn pointer_input_becomes_moves_buttons_and_wheel() {
        let mut queue = Queue {
            frame: (100, 100),
            server: (200, 400),
            ..Queue::default()
        };
        queue.pointer(1, 1, 0);
        queue.pointer(2, 2, 0);
        queue.pointer(2, 2, 1);
        queue.pointer(3, 2, 1);
        queue.pointer(3, 2, 8);
        queue.pointer(3, 2, 0);
        assert_eq!(
            queue.events,
            [
                Event::Move(4, 8),
                Event::Button(76, true),
                Event::Move(6, 8),
                Event::Button(76, false),
                Event::Wheel(12),
            ]
        );
    }

    #[test]
    fn shift_is_added_only_when_it_is_not_held() {
        let mut queue = Queue::default();
        queue.key(0x41, true, Some((0x41, true)));
        queue.key(0x41, false, None);
        assert_eq!(
            std::mem::take(&mut queue.events),
            [
                Event::Key(SHIFT, true),
                Event::Key(0x41, true),
                Event::Key(SHIFT, false),
                Event::Key(0x41, false),
            ]
        );
        queue.key(0xffe1, true, Some((SHIFT, false)));
        queue.key(0x41, true, Some((0x41, true)));
        // 対応するキーがない文字は送らない。
        queue.key(0x0100_3042, true, None);
        queue.key(0x0100_3042, false, None);
        assert_eq!(
            queue.events,
            [Event::Key(SHIFT, true), Event::Key(0x41, true)]
        );
    }

    #[cfg(windows)]
    #[test]
    fn keysyms_become_virtual_keys() {
        for (keysym, code) in [
            (0xff0d, 0x0d),
            (0xffe1, SHIFT),
            (0xffe4, 0x11),
            (0xffe9, 0x12),
            (0xff51, 0x25),
            (0xffbe, 0x70),
            (0xff28, 0x19),
        ] {
            assert_eq!(virtual_key(keysym), Some((code, false)), "{keysym:#x}");
        }
        assert_eq!(virtual_key(0x0100_3042), None);
    }

    #[test]
    fn screens_and_input_are_exchanged() {
        let (red, blue) = (jpeg([255, 0, 0]), jpeg([0, 0, 255]));
        let (stream, received) = server(PUBLIC_MODE, vec![red.clone(), red, blue]);
        let mut client = Client::new(stream, &password(), 6, false).unwrap();
        assert_eq!((client.size(), client.quality()), ((128, 64), 7));
        client.update(false).unwrap();
        assert_eq!((client.size(), client.pixels().len()), ((64, 32), 64 * 32));
        assert!(client.pixels()[0] >> 16 > 200);
        // 同じ画面は飛ばす。
        client.update(true).unwrap();
        assert!(client.pixels()[0] & 0xff > 200);

        let input = client.input_sender();
        input
            .send(Input::Pointer {
                x: 10,
                y: 10,
                buttons: 4,
            })
            .unwrap();
        input.wait_sent(Duration::from_secs(5));
        let moved = Header(received.recv().unwrap().try_into().unwrap());
        assert_eq!((moved.0[64], moved.get(68), moved.get(72)), (1, 20, 20));
        assert_eq!(received.recv().unwrap()[77], 1);
        drop(client);
        assert!(
            input
                .send(Input::Pointer {
                    x: 0,
                    y: 0,
                    buttons: 0
                })
                .is_err()
        );
    }

    #[test]
    fn wrong_password_is_reported() {
        let (stream, _received) = server(0, vec![]);
        let error = Client::new(stream, &password(), 6, false).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
