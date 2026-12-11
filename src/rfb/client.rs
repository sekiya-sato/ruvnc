use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use super::clipboard::{self, CutText, Peer};
use super::codec::*;
use super::desktops::{self, VirtualDesktops};
use super::{
    IO_TIMEOUT, InputSender, MAX_RECTANGLES, Password, PixelFormat, Rect, Version, auth, configure,
    framebuffer_area, invalid, read_array, read_text, read_u32,
};

#[derive(Clone, Copy, Debug, Default)]
pub enum Encoding {
    #[default]
    Auto,
    Raw,
    Zrle,
    Tight,
    #[cfg(windows)]
    Gpu,
}

impl std::str::FromStr for Encoding {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "raw" => Ok(Self::Raw),
            "zrle" => Ok(Self::Zrle),
            "tight" => Ok(Self::Tight),
            #[cfg(windows)]
            "gpu" => Ok(Self::Gpu),
            _ => Err(invalid(
                "unsupported encoding; use auto, raw, zrle, tight or gpu (Windows)",
            )),
        }
    }
}

#[derive(Clone, Copy)]
pub struct ClientOptions {
    pub encoding: Encoding,
    pub quality: Option<u8>,
    /// Lower the JPEG quality on slow links, never above `quality`.
    pub adaptive_quality: bool,
    /// The adaptive JPEG quality never drops below this level.
    pub min_quality: u8,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            encoding: Encoding::Auto,
            quality: Some(6),
            adaptive_quality: false,
            min_quality: 1,
        }
    }
}

/// Screen updates may use this share of the measured link speed. The rest stays free,
/// so audio and input are not queued behind a frame in the router.
const LINK_SHARE: f64 = 0.75;
/// Links measured faster than this are not paced: a LAN frame is limited by capture and
/// encoding, which the measurement cannot tell apart from the network.
const PACE_BELOW_KBPS: f64 = 50_000.0;
/// Updates smaller than this arrive in one read and say nothing about the link.
const MEASURE_MIN_BYTES: u64 = 32 * 1024;
/// The adaptive JPEG quality changes at most this often.
const QUALITY_HOLD: Duration = Duration::from_secs(10);
/// Request intervals the pacer chooses from: 60, 30, 25, 20, 15, 12, 10, 8, 6, 5, 4, 3, 2.5,
/// 2, 1.5 and 1 updates/s. A steady rate looks smoother than one that follows each frame's
/// size.
const PACE_STEPS_MS: [u64; 16] = [
    16, 33, 40, 50, 66, 83, 100, 125, 166, 200, 250, 333, 400, 500, 666, 1000,
];
/// A faster rate is taken only when the average frame fits in this share of its interval.
const PACE_HEADROOM: f64 = 0.9;
/// A faster rate must fit this long before it is taken; slower rates apply at once.
const PACE_RAISE_AFTER: Duration = Duration::from_secs(1);

/// Link speed estimated from the time spent waiting for update data, smoothed like the
/// UltraVNC viewer (ClientConnection, avg_kbitsPerSecond).
#[derive(Default)]
struct LinkSpeed {
    kbps: Option<f64>,
    samples: u32,
}

impl LinkSpeed {
    fn record(&mut self, bytes: u64, waited: Duration) {
        if bytes < MEASURE_MIN_BYTES {
            return;
        }
        // At most 1 Gbit/s, so an update read entirely from buffers stays finite.
        let seconds = waited.as_secs_f64().max(bytes as f64 * 8.0 / 1e9);
        let sample = bytes as f64 * 0.008 / seconds;
        self.kbps = Some(match self.kbps {
            None => sample,
            Some(average) if sample >= average / 2.0 && sample <= average * 1.5 => {
                (average + sample) / 2.0
            }
            Some(average) => (average * 3.0 + sample) / 4.0,
        });
        self.samples += 1;
    }
}

/// Chooses a steady update rate that the measured link can carry. Updates in between are
/// skipped: the server always answers with the screen as it is when the request arrives.
#[derive(Default)]
struct FramePacer {
    /// Average update size in bytes.
    frame_bytes: Option<f64>,
    /// Index into PACE_STEPS_MS; None while the link is fast or not measured yet.
    step: Option<usize>,
    /// Since when a faster step has fitted.
    faster_since: Option<Instant>,
}

impl FramePacer {
    /// Records an update and returns the interval between requests, if pacing applies.
    fn record(&mut self, bytes: u64, kbps: Option<f64>, now: Instant) -> Option<Duration> {
        let bytes = bytes as f64;
        // Sizes rise quickly, so a scene change slows down at once, and fall slowly.
        self.frame_bytes = Some(match self.frame_bytes {
            None => bytes,
            Some(average) if bytes > average => (average + bytes) / 2.0,
            Some(average) => (average * 3.0 + bytes) / 4.0,
        });
        let Some(kbps) = kbps.filter(|&kbps| kbps < PACE_BELOW_KBPS) else {
            (self.step, self.faster_since) = (None, None);
            return None;
        };
        let ideal_ms = self.frame_bytes.unwrap_or(bytes) * 8.0 / (kbps * LINK_SHARE);
        let fit = |ms: f64| {
            PACE_STEPS_MS
                .iter()
                .position(|&step| step as f64 >= ms)
                .unwrap_or(PACE_STEPS_MS.len() - 1)
        };
        let slower = fit(ideal_ms);
        let faster = fit(ideal_ms / PACE_HEADROOM);
        match self.step {
            Some(current) if slower > current => {
                self.step = Some(slower);
                self.faster_since = None;
            }
            Some(current) if faster < current => {
                let since = *self.faster_since.get_or_insert(now);
                if now.duration_since(since) >= PACE_RAISE_AFTER {
                    self.step = Some(faster);
                    self.faster_since = None;
                }
            }
            Some(_) => self.faster_since = None,
            None => self.step = Some(slower),
        }
        self.interval()
    }

    fn interval(&self) -> Option<Duration> {
        self.step
            .map(|step| Duration::from_millis(PACE_STEPS_MS[step]))
    }
}

/// JPEG quality level for the measured link, never above the configured one nor below the
/// floor. The bands follow the UltraVNC viewer's automatic mode, which also steps down below
/// 10 Mbit/s.
fn quality_for(kbps: f64, configured: u8, floor: u8) -> u8 {
    let limit = match kbps {
        k if k >= 20_000.0 => 9,
        k if k >= 8_000.0 => 5,
        k if k >= 3_000.0 => 3,
        _ => 1,
    };
    limit.max(floor).min(configured)
}

pub struct Client {
    stream: BufReader<CountingSocket>,
    input: InputSender,
    decoder: Decoder,
    pub width: u16,
    pub height: u16,
    pub name: String,
    server_build_time: Option<String>,
    /// The server's virtual desktops. None until a server that supports the list sends it.
    virtual_desktops: Option<Arc<VirtualDesktops>>,
    pixels: Vec<u32>,
    counts: [u64; 6],
    encoding: &'static str,
    cursor: Option<Arc<CursorShape>>,
    /// Outstanding requests. Legacy encodings coalesce requests; GPU mode can negotiate two.
    requests: u8,
    formats: Vec<i32>,
    configured_quality: Option<u8>,
    quality: Option<u8>,
    adaptive_quality: bool,
    min_quality: u8,
    quality_changed: Option<Instant>,
    link: LinkSpeed,
    pacer: FramePacer,
    /// When the last incremental request went out; paced requests follow it at a steady
    /// interval.
    requested_at: Option<Instant>,
    /// The next request waits until then, so screen updates leave part of the link free.
    not_before: Option<Instant>,
    clipboard: Arc<Mutex<ClipboardState>>,
    clipboard_sink: Option<Box<dyn FnMut(String) + Send>>,
    #[cfg(windows)]
    gpu_requested: bool,
    #[cfg(windows)]
    video_advertised: bool,
    #[cfg(windows)]
    video_window: bool,
    #[cfg(windows)]
    video: Option<VideoAccessUnit>,
}

#[cfg(windows)]
pub struct VideoAccessUnit {
    pub reset: bool,
    pub bytes: Vec<u8>,
}

struct ClipboardState {
    peer: Peer,
    /// 共有中のローカルのテキスト。サーバーの要求にはこれで応える。
    local: Option<String>,
    /// 最初の画面更新が届いた。サーバーが Extended Clipboard の能力を送るならその前に届いている。
    ready: bool,
}

impl ClipboardState {
    fn announce(&self) -> Option<Vec<u8>> {
        if !self.ready {
            return None;
        }
        self.peer.announce(self.local.as_deref()?)
    }
}

/// ビューアーのクリップボードをサーバーへ送る。別のスレッドから使える。
#[derive(Clone)]
pub struct ClipboardLink {
    writer: InputSender,
    state: Arc<Mutex<ClipboardState>>,
}

impl ClipboardLink {
    /// ローカルのテキストを送る。None なら送らず、サーバーの要求にも応えない。
    /// 接続直後は、サーバーの対応がわかる最初の画面更新まで送るのを待つ。
    pub fn send(&self, text: Option<String>) -> io::Result<()> {
        let message = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| io::Error::other("clipboard state unavailable"))?;
            state.local = text;
            state.announce()
        };
        match message {
            Some(message) => self.writer.write(&message),
            None => Ok(()),
        }
    }
}

pub const MAX_CURSOR_SIDE: u16 = 256;

#[derive(Debug)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub pixels: Vec<u32>,
    pub mask: Vec<u8>,
}

impl CursorShape {
    pub fn hidden() -> Self {
        Self {
            width: 0,
            height: 0,
            hot_x: 0,
            hot_y: 0,
            pixels: vec![],
            mask: vec![],
        }
    }

    pub fn visible_at(&self, x: usize, y: usize) -> bool {
        let stride = usize::from(self.width).div_ceil(8);
        self.mask[y * stride + x / 8] & (128 >> (x % 8)) != 0
    }
}

impl Client {
    pub fn new(stream: TcpStream, password: &Password) -> io::Result<Self> {
        Self::with_options(stream, password, ClientOptions::default())
    }

    pub fn with_options(
        stream: TcpStream,
        password: &Password,
        options: ClientOptions,
    ) -> io::Result<Self> {
        configure(&stream)?;
        let mut stream = BufReader::with_capacity(
            64 * 1024,
            CountingSocket {
                socket: stream,
                traffic: Traffic::default(),
                wait: None,
            },
        );
        let version = Version::read(&mut stream)?;
        version.write(stream.get_mut())?;
        // The authentication exchange must read through the same buffered reader.
        let mut auth_stream = BufferedSocket(&mut stream);
        auth::client(&mut auth_stream, version, password)?;
        stream.get_mut().write_all(&[1])?;

        let width = u16::from_be_bytes(read_array(&mut stream)?);
        let height = u16::from_be_bytes(read_array(&mut stream)?);
        let area = framebuffer_area(width, height)?;
        read_array::<16>(&mut stream)?;
        let name = read_text(&mut stream)?;
        let mut format = [0; 20];
        format[4..].copy_from_slice(&PixelFormat::RGB.encode());
        stream.get_mut().write_all(&format)?;

        let mut formats = match options.encoding {
            Encoding::Auto => vec![TIGHT, ZRLE, RAW],
            Encoding::Raw => vec![RAW],
            Encoding::Zrle => vec![ZRLE, RAW],
            Encoding::Tight => vec![TIGHT, RAW],
            #[cfg(windows)]
            Encoding::Gpu => vec![TIGHT, ZRLE, RAW],
        };
        formats.extend([
            COPY_RECT,
            CURSOR,
            DESKTOP_SIZE,
            EXTENDED_DESKTOP_SIZE,
            LAST_RECT,
            clipboard::EXTENDED_CLIPBOARD,
            BUILD_TIME,
            desktops::VIRTUAL_DESKTOPS,
        ]);
        if options.quality.is_some_and(|quality| quality > 9) {
            return Err(invalid("JPEG quality must be between 0 and 9"));
        }
        let tight = formats.contains(&TIGHT);
        if tight {
            formats.push(-255); // Low-latency compression level 1.
        }
        stream.get_mut().write_all(&encodings_message(
            &formats,
            options.quality.filter(|_| tight),
        ))?;

        Ok(Self {
            input: InputSender(Arc::new(Mutex::new(stream.get_ref().try_clone()?))),
            stream,
            decoder: Decoder::default(),
            width,
            height,
            name,
            server_build_time: None,
            virtual_desktops: None,
            pixels: vec![0; area],
            counts: [0; 6],
            encoding: "—",
            cursor: None,
            requests: 0,
            formats,
            configured_quality: options.quality,
            quality: options.quality,
            adaptive_quality: options.adaptive_quality && tight && options.quality.is_some(),
            min_quality: options.min_quality,
            quality_changed: None,
            link: LinkSpeed::default(),
            pacer: FramePacer::default(),
            requested_at: None,
            not_before: None,
            clipboard: Arc::new(Mutex::new(ClipboardState {
                peer: Peer::new(clipboard::CLIENT_CUT_TEXT),
                local: None,
                ready: false,
            })),
            clipboard_sink: None,
            #[cfg(windows)]
            gpu_requested: matches!(options.encoding, Encoding::Gpu) && options.quality.is_some(),
            #[cfg(windows)]
            video_advertised: false,
            #[cfg(windows)]
            video_window: false,
            #[cfg(windows)]
            video: None,
        })
    }

    #[cfg(windows)]
    pub fn gpu_requested(&self) -> bool {
        self.gpu_requested
    }

    #[cfg(windows)]
    pub fn enable_gpu(&mut self) -> io::Result<()> {
        self.formats
            .splice(..0, [OPEN_H264, GPU_VIDEO, GPU_REQUEST_WINDOW]);
        self.adaptive_quality = false;
        self.input
            .write(&encodings_message(&self.formats, self.quality))?;
        self.video_advertised = true;
        Ok(())
    }

    #[cfg(windows)]
    pub fn disable_gpu(&mut self) -> io::Result<()> {
        self.gpu_requested = false;
        self.video_window = false;
        self.formats
            .retain(|&id| !matches!(id, OPEN_H264 | GPU_VIDEO | GPU_REQUEST_WINDOW));
        self.input
            .write(&encodings_message(&self.formats, self.quality))?;
        self.request(false)
    }

    #[cfg(windows)]
    pub fn take_video(&mut self) -> Option<VideoAccessUnit> {
        self.video.take()
    }

    /// Estimated link speed in kbit/s, once a large enough update has arrived.
    pub fn link_kbps(&self) -> Option<f64> {
        self.link.kbps
    }
    /// Updates per second the client paces requests to, while the link is slow.
    pub fn paced_rate(&self) -> Option<f64> {
        self.pacer
            .interval()
            .map(|interval| 1.0 / interval.as_secs_f64())
    }
    /// JPEG quality level currently requested (None for lossless).
    pub fn quality(&self) -> Option<u8> {
        self.quality
    }

    pub fn socket(&self) -> &TcpStream {
        &self.stream.get_ref().socket
    }
    pub fn input_sender(&self) -> InputSender {
        self.input.clone()
    }
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }
    pub fn encoding_counts(&self) -> [u64; 6] {
        self.counts
    }
    pub fn traffic(&self) -> Traffic {
        self.stream.get_ref().traffic.clone()
    }
    pub fn image_encoding(&self) -> &'static str {
        self.encoding
    }

    pub fn server_build_time(&self) -> Option<&str> {
        self.server_build_time.as_deref()
    }
    /// The server's virtual desktop list, if the server sends one (ruVNC 0.8.0 and later).
    pub fn virtual_desktops(&self) -> Option<Arc<VirtualDesktops>> {
        self.virtual_desktops.clone()
    }
    pub fn cursor(&self) -> Option<Arc<CursorShape>> {
        self.cursor.clone()
    }
    pub fn clipboard_link(&self) -> ClipboardLink {
        ClipboardLink {
            writer: self.input.clone(),
            state: self.clipboard.clone(),
        }
    }
    /// サーバーから届いたクリップボードのテキスト (改行は CRLF) を受け取る。
    /// 設定しなければ受信したテキストは捨てる。
    pub fn on_clipboard(&mut self, sink: impl FnMut(String) + Send + 'static) {
        self.clipboard_sink = Some(Box::new(sink));
    }

    fn clipboard_state(&self) -> io::Result<std::sync::MutexGuard<'_, ClipboardState>> {
        self.clipboard
            .lock()
            .map_err(|_| io::Error::other("clipboard state unavailable"))
    }

    fn receive_clipboard(&mut self, message: CutText) -> io::Result<()> {
        let accept = self.clipboard_sink.is_some();
        let response = {
            let mut state = self.clipboard_state()?;
            let local = state.local.clone();
            state.peer.receive(message, local.as_deref(), accept)
        };
        if let Some(reply) = response.reply {
            self.input.write(&reply)?;
        }
        if let (Some(text), Some(sink)) = (response.set, &mut self.clipboard_sink) {
            sink(text);
        }
        Ok(())
    }

    /// 最初の画面更新で、待たせていたローカルのテキストを送る。
    fn clipboard_ready(&mut self) -> io::Result<()> {
        let message = {
            let mut state = self.clipboard_state()?;
            if state.ready {
                return Ok(());
            }
            state.ready = true;
            state.announce()
        };
        match message {
            Some(message) => self.input.write(&message),
            None => Ok(()),
        }
    }

    fn request(&mut self, incremental: bool) -> io::Result<()> {
        let rect = Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        let mut request = [0; 10];
        request[0] = 3;
        request[1] = u8::from(incremental);
        request[2..].copy_from_slice(&rect.encode());
        self.input.write(&request)?;
        if incremental {
            self.requested_at = Some(Instant::now());
        }
        self.requests = if incremental {
            (self.requests + 1).min(self.request_limit())
        } else {
            1
        };
        Ok(())
    }

    fn request_limit(&self) -> u8 {
        #[cfg(windows)]
        if self.video_window {
            return GPU_MAX_REQUESTS;
        }
        1
    }

    fn fill_requests(&mut self) -> io::Result<()> {
        while self.requests < self.request_limit() {
            self.request(true)?;
        }
        Ok(())
    }

    pub fn update(&mut self, incremental: bool) -> io::Result<&[u32]> {
        let mut incremental = incremental;
        if !incremental || self.requests == 0 {
            if incremental && let Some(at) = self.not_before {
                std::thread::sleep(at.saturating_duration_since(Instant::now()));
            }
            self.request(incremental)?;
        }
        loop {
            self.socket()
                .set_read_timeout(if incremental { None } else { Some(IO_TIMEOUT) })?;
            match read_array::<1>(&mut self.stream)?[0] {
                0 => {
                    self.requests = self.requests.saturating_sub(1);
                    self.clipboard_ready()?;
                    self.socket().set_read_timeout(Some(IO_TIMEOUT))?;
                    let started = Instant::now();
                    // Ask for the next incremental update before decoding this one, so the
                    // server captures and encodes the next frame while this one is decoded
                    // and presented. GPU mode can negotiate a second request to overlap RTT.
                    if incremental && self.not_before.is_none_or(|at| at <= started) {
                        self.fill_requests()?;
                    }
                    let before =
                        self.stream.get_ref().traffic.bytes().1 - self.stream.buffer().len() as u64;
                    self.stream.get_mut().wait = Some(Duration::ZERO);
                    let read = self.read_framebuffer();
                    let waited = self.stream.get_mut().wait.take().unwrap_or_default();
                    let (resized, received_pixels) = read?;
                    let bytes = self.stream.get_ref().traffic.bytes().1
                        - self.stream.buffer().len() as u64
                        - before;
                    self.pace(bytes, waited)?;
                    if resized || (!incremental && !received_pixels) {
                        incremental = false;
                        self.request(false)?;
                        continue;
                    }
                    #[cfg(windows)]
                    if incremental
                        && self.video_window
                        && self.not_before.is_none_or(|at| at <= Instant::now())
                    {
                        self.fill_requests()?;
                    }
                    return Ok(&self.pixels);
                }
                2 => (), // Bell.
                clipboard::SERVER_CUT_TEXT => {
                    self.socket().set_read_timeout(Some(IO_TIMEOUT))?;
                    let message = clipboard::read(&mut self.stream)?;
                    self.receive_clipboard(message)?;
                }
                desktops::MESSAGE => {
                    self.socket().set_read_timeout(Some(IO_TIMEOUT))?;
                    let list = VirtualDesktops::read(&mut self.stream)?;
                    self.virtual_desktops = Some(Arc::new(list));
                }
                kind => return Err(invalid(format!("unsupported RFB server message: {kind}"))),
            }
        }
    }

    /// Measures the link from the update just read, spaces the next request so that the
    /// screen leaves room for audio, and adapts the JPEG quality to the link.
    fn pace(&mut self, bytes: u64, waited: Duration) -> io::Result<()> {
        self.link.record(bytes, waited);
        let previous = self.pacer.step;
        let interval = self.pacer.record(bytes, self.link.kbps, Instant::now());
        // Requests keep a steady rhythm from the last one, instead of waiting after each
        // update for as long as that update took: large and small frames then alternate
        // evenly rather than in bursts and pauses.
        self.not_before = interval.zip(self.requested_at).map(|(gap, at)| at + gap);
        if self.pacer.step != previous
            && let (Some(rate), Some(kbps)) = (self.paced_rate(), self.link.kbps)
        {
            crate::log_info!(
                "Screen: link about {kbps:.0} kbit/s, update about {:.0} KB; pacing at {rate:.1} updates/s",
                self.pacer.frame_bytes.unwrap_or_default() / 1024.0
            );
        }
        let Some(kbps) = self.link.kbps.filter(|_| self.adaptive_quality) else {
            return Ok(());
        };
        let (Some(configured), Some(current)) = (self.configured_quality, self.quality) else {
            return Ok(());
        };
        let wanted = quality_for(kbps, configured, self.min_quality);
        if wanted == current
            || self.link.samples < 3
            || self
                .quality_changed
                .is_some_and(|at| at.elapsed() < QUALITY_HOLD)
        {
            return Ok(());
        }
        self.input
            .write(&encodings_message(&self.formats, Some(wanted)))?;
        self.quality = Some(wanted);
        self.quality_changed = Some(Instant::now());
        crate::log_info!(
            "Screen: link about {:.0} kbit/s; JPEG quality {current} -> {wanted}",
            kbps
        );
        if wanted > current {
            // Areas sent at the lower quality would otherwise stay blurred until they change.
            self.request(false)?;
        }
        Ok(())
    }

    fn read_framebuffer(&mut self) -> io::Result<(bool, bool)> {
        let [_, hi, lo] = read_array(&mut self.stream)?;
        let count = u16::from_be_bytes([hi, lo]);
        if count > MAX_RECTANGLES && count != u16::MAX {
            return Err(invalid("too many framebuffer rectangles"));
        }
        let mut resized = false;
        let mut received_pixels = false;
        for _ in 0..count.min(MAX_RECTANGLES) {
            let rect = Rect::decode(read_array(&mut self.stream)?);
            let encoding = read_u32(&mut self.stream)? as i32;
            if let Some(index) = match encoding {
                RAW => Some(0),
                COPY_RECT => Some(1),
                ZRLE => Some(2),
                TIGHT => Some(3),
                CURSOR => Some(4),
                DESKTOP_SIZE | EXTENDED_DESKTOP_SIZE => Some(5),
                _ => None,
            } {
                self.counts[index] += 1;
            }
            self.encoding = match encoding {
                RAW => "Raw",
                COPY_RECT => "CopyRect",
                ZRLE => "ZRLE",
                TIGHT => "Tight",
                #[cfg(windows)]
                OPEN_H264 => "H.264 GPU",
                _ => self.encoding,
            };
            match encoding {
                LAST_RECT => return Ok((resized, received_pixels)),
                BUILD_TIME => {
                    let time = read_array::<BUILD_TIME_LEN>(&mut self.stream)?;
                    if time
                        .iter()
                        .zip(b"00/00/00 00:00")
                        .all(|(&byte, &expected)| {
                            if expected == b'0' {
                                byte.is_ascii_digit()
                            } else {
                                byte == expected
                            }
                        })
                    {
                        self.server_build_time = String::from_utf8(time.to_vec()).ok();
                    }
                }
                CURSOR => self.cursor = Some(Arc::new(read_cursor(&mut self.stream, rect)?)),
                #[cfg(windows)]
                OPEN_H264 => {
                    if !self.video_advertised {
                        return Err(invalid("unsolicited H.264 update"));
                    }
                    if rect.x != 0
                        || rect.y != 0
                        || (rect.width, rect.height) != (self.width, self.height)
                    {
                        return Err(invalid("expected a full-screen H.264 rectangle"));
                    }
                    let length = read_u32(&mut self.stream)? as usize;
                    let flags = read_u32(&mut self.stream)?;
                    let had_window = self.video_window;
                    self.video_window = self.gpu_requested && flags & GPU_REQUEST_WINDOW_ACK != 0;
                    if had_window && flags & 3 != 0 {
                        // A full update can have been sent by the UI, outside this reader.
                        // Refill the bounded window after a codec reset.
                        self.requests = 0;
                    }
                    if length > MAX_VIDEO_PAYLOAD || self.video.is_some() {
                        return Err(invalid("invalid H.264 framebuffer update"));
                    }
                    let mut bytes = vec![0; length];
                    self.stream.read_exact(&mut bytes)?;
                    self.video = Some(VideoAccessUnit {
                        reset: flags & 3 != 0,
                        bytes,
                    });
                    received_pixels |= length > 0;
                }
                DESKTOP_SIZE | EXTENDED_DESKTOP_SIZE => {
                    if encoding == EXTENDED_DESKTOP_SIZE {
                        let screens = read_array::<4>(&mut self.stream)?[0];
                        let mut layout = [0; 16];
                        for _ in 0..screens {
                            self.stream.read_exact(&mut layout)?;
                        }
                        if rect.x != 0 && rect.y != 0 {
                            continue;
                        } // Server refused a resize.
                    }
                    if (rect.width, rect.height) != (self.width, self.height) {
                        let area = framebuffer_area(rect.width, rect.height)?;
                        (self.width, self.height) = (rect.width, rect.height);
                        self.pixels.clear();
                        self.pixels.resize(area, 0);
                        #[cfg(windows)]
                        {
                            self.encoding = "Resize";
                        }
                        resized = true;
                    }
                }
                _ => {
                    #[cfg(windows)]
                    if std::mem::take(&mut self.video_window) {
                        // The server returns to coalescing requests when it sends pixels.
                        self.requests = 0;
                    }
                    if !rect.fits(self.width, self.height) {
                        return Err(invalid("framebuffer rectangle outside desktop"));
                    }
                    received_pixels = true;
                    self.decoder.rectangle(
                        &mut self.stream,
                        encoding,
                        rect,
                        usize::from(self.width),
                        usize::from(self.height),
                        &mut self.pixels,
                    )?;
                }
            }
        }
        if count == u16::MAX {
            return Err(invalid("missing LastRect marker"));
        }
        Ok((resized, received_pixels))
    }
}

fn encodings_message(formats: &[i32], quality: Option<u8>) -> Vec<u8> {
    let quality = quality.map(|quality| -32 + i32::from(quality));
    let count = (formats.len() + usize::from(quality.is_some())) as u16;
    let mut message = vec![2, 0];
    message.extend(count.to_be_bytes());
    for id in formats.iter().copied().chain(quality) {
        message.extend(id.to_be_bytes());
    }
    message
}

fn read_cursor(input: &mut impl Read, rect: Rect) -> io::Result<CursorShape> {
    if rect.width == 0 && rect.height == 0 {
        return Ok(CursorShape::hidden());
    }
    if rect.width > MAX_CURSOR_SIDE
        || rect.height > MAX_CURSOR_SIDE
        || rect.x >= rect.width
        || rect.y >= rect.height
    {
        return Err(invalid("invalid Cursor size or hot spot"));
    }
    let mut pixels = Vec::with_capacity(rect.area());
    let mut data = vec![0; rect.area() * 4];
    input.read_exact(&mut data)?;
    pixels.extend(
        data.as_chunks::<4>()
            .0
            .iter()
            .map(|p| u32::from_le_bytes(*p) & 0xff_ffff),
    );
    let mut mask = vec![0; usize::from(rect.width).div_ceil(8) * usize::from(rect.height)];
    input.read_exact(&mut mask)?;
    Ok(CursorShape {
        width: rect.width,
        height: rect.height,
        hot_x: rect.x,
        hot_y: rect.y,
        pixels,
        mask,
    })
}

#[derive(Clone, Default)]
pub struct Traffic(Arc<[AtomicU64; 2]>);

impl Traffic {
    pub fn bytes(&self) -> (u64, u64) {
        (
            self.0[0].load(Ordering::Relaxed),
            self.0[1].load(Ordering::Relaxed),
        )
    }
}

pub(super) struct CountingSocket {
    socket: TcpStream,
    traffic: Traffic,
    /// Time spent blocked in reads, while an update is being measured.
    wait: Option<Duration>,
}

impl CountingSocket {
    fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            socket: self.socket.try_clone()?,
            traffic: self.traffic.clone(),
            wait: None,
        })
    }
}

impl Read for CountingSocket {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let started = self.wait.is_some().then(Instant::now);
        let count = self.socket.read(data)?;
        if let (Some(wait), Some(started)) = (&mut self.wait, started) {
            *wait += started.elapsed();
        }
        self.traffic.0[1].fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }
}

impl Write for CountingSocket {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = self.socket.write(data)?;
        self.traffic.0[0].fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

struct BufferedSocket<'a>(&'a mut BufReader<CountingSocket>);

impl Read for BufferedSocket<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.read(data)
    }
}

impl Write for BufferedSocket<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.get_mut().write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.get_mut().flush()
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn link_speed_ignores_small_updates_and_smooths_like_ultravnc() {
        let mut link = LinkSpeed::default();
        link.record(1000, Duration::from_millis(100));
        assert_eq!(link.kbps, None);
        link.record(100_000, Duration::from_millis(100)); // 8,000 kbit/s
        assert_eq!(link.kbps, Some(8000.0));
        link.record(100_000, Duration::from_millis(80)); // 10,000: within range
        assert_eq!(link.kbps, Some(9000.0));
        link.record(100_000, Duration::from_millis(10)); // 80,000: an outlier
        assert_eq!(link.kbps, Some(26750.0));
    }

    #[test]
    fn slow_links_get_a_steady_rate_and_fast_links_none() {
        let now = Instant::now();
        let mut pacer = FramePacer::default();
        assert_eq!(pacer.record(100_000, None, now), None);
        assert_eq!(pacer.record(100_000, Some(100_000.0), now), None);
        // 100 KB at 75% of 6 Mbit/s takes 177.8 ms: 5 updates/s.
        let mut pacer = FramePacer::default();
        let interval = pacer.record(100_000, Some(6000.0), now);
        assert_eq!(interval, Some(Duration::from_millis(200)));
        // Tiny updates on a slow link still stop at 60 updates/s.
        let mut pacer = FramePacer::default();
        assert_eq!(
            pacer.record(100, Some(6000.0), now),
            Some(Duration::from_millis(16))
        );
        // Links too slow even for 1 update/s still get one.
        let mut pacer = FramePacer::default();
        assert_eq!(
            pacer.record(1_000_000, Some(500.0), now),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn the_rate_drops_at_once_and_rises_only_after_it_fits_for_a_while() {
        let now = Instant::now();
        let mut pacer = FramePacer::default();
        assert_eq!(
            pacer.record(40_000, Some(6000.0), now),
            Some(Duration::from_millis(83))
        );
        // A scene change: the average jumps to 120 KB and the rate drops right away.
        let slow = pacer.record(200_000, Some(6000.0), now);
        assert_eq!(slow, Some(Duration::from_millis(250)));
        // Small frames again: the rate stays until the faster one has fitted for a second.
        for _ in 0..10 {
            assert_eq!(pacer.record(10_000, Some(6000.0), now), slow);
        }
        let later = now + PACE_RAISE_AFTER;
        let fast = pacer.record(10_000, Some(6000.0), later).unwrap();
        assert!(fast < Duration::from_millis(100), "{fast:?}");
    }

    #[test]
    fn instant_reads_stay_finite() {
        let mut link = LinkSpeed::default();
        link.record(MEASURE_MIN_BYTES, Duration::ZERO);
        assert_eq!(link.kbps, Some(1_000_000.0));
    }

    #[test]
    fn quality_follows_the_link_but_never_exceeds_the_setting() {
        assert_eq!(quality_for(100_000.0, 6, 1), 6);
        assert_eq!(quality_for(10_000.0, 6, 1), 5);
        assert_eq!(quality_for(10_000.0, 2, 1), 2);
        assert_eq!(quality_for(4_000.0, 6, 1), 3);
        assert_eq!(quality_for(500.0, 6, 1), 1);
        assert_eq!(quality_for(500.0, 6, 4), 4);
        assert_eq!(quality_for(500.0, 3, 4), 3);
    }

    #[test]
    fn encodings_message_appends_the_quality() {
        assert_eq!(
            encodings_message(&[TIGHT, RAW], Some(4)),
            [2, 0, 0, 3, 0, 0, 0, 7, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xe4]
        );
        assert_eq!(encodings_message(&[RAW], None), [2, 0, 0, 1, 0, 0, 0, 0]);
    }
}
