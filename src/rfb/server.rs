use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use super::clipboard::{self, ClipboardAccess, CutText, Peer};
use super::codec::*;
use super::desktops::{self, VirtualDesktops};
use super::{
    CursorShape, IO_TIMEOUT, Input, MAX_RECTANGLES, Password, PixelFormat, Rect, Version, auth,
    configure, framebuffer_area, invalid, read_array, read_u32,
};

#[derive(Clone, Copy, Debug)]
pub struct MoveRect {
    pub source_x: u16,
    pub source_y: u16,
    pub destination: Rect,
}

impl MoveRect {
    fn fits(self, width: u16, height: u16) -> bool {
        self.destination.fits(width, height)
            && (Rect {
                x: self.source_x,
                y: self.source_y,
                ..self.destination
            })
            .fits(width, height)
    }
}

/// How often the virtual desktop list is read again while a viewer wants it.
const DESKTOP_POLL: Duration = Duration::from_millis(500);

#[derive(Clone, Default)]
pub struct Damage {
    pub rectangles: Vec<Rect>,
    pub moves: Vec<MoveRect>,
}

pub trait Desktop {
    #[cfg(windows)]
    fn video_frame(&self) -> Option<&crate::platform::windows::video::CaptureFrame> {
        None
    }
    #[cfg(windows)]
    fn supports_video(&self) -> bool {
        false
    }
    #[cfg(windows)]
    fn use_video(&mut self, _enabled: bool) -> io::Result<bool> {
        Ok(false)
    }
    fn release_input(&mut self) {}
    fn size(&self) -> (u16, u16);
    fn name(&self) -> &str;
    fn pixels(&self) -> &[u32];
    fn refresh(&mut self) -> io::Result<bool>;
    fn damage(&self) -> Option<&Damage> {
        None
    }
    fn cursor(&self) -> Option<&Arc<CursorShape>> {
        None
    }
    fn input(&mut self, _event: Input) -> io::Result<()> {
        Ok(())
    }
    /// 画面全体を取り込み直す。ビューアーが差分でない更新 (再表示) を求めたときに呼ぶ。
    /// 取り込み直した画像に置き換えたら true を返す。
    fn resync(&mut self) -> bool {
        false
    }
    /// 共有するクリップボード。None ならクリップボードは共有しない。
    fn clipboard(&self) -> Option<ClipboardAccess> {
        None
    }
    /// 接続先の仮想デスクトップの一覧。取得できなければ None (ビューアーへ送らない)。
    fn virtual_desktops(&mut self) -> Option<VirtualDesktops> {
        None
    }
}

pub fn serve(
    stream: TcpStream,
    password: &Password,
    create_desktop: impl FnOnce() -> io::Result<Box<dyn Desktop>>,
    on_update: impl FnMut(),
) -> io::Result<()> {
    serve_initialized(stream, password, create_desktop, || {}, on_update)
}

pub(crate) fn serve_initialized(
    mut stream: TcpStream,
    password: &Password,
    create_desktop: impl FnOnce() -> io::Result<Box<dyn Desktop>>,
    initialized: impl FnOnce(),
    on_update: impl FnMut(),
) -> io::Result<()> {
    configure(&stream)?;
    Version::V38.write(&mut stream)?;
    let version = Version::read(&mut stream)?;
    auth::server(&mut stream, version, password)?;
    read_array::<1>(&mut stream)?;

    let mut desktop = create_desktop()?;
    let (width, height) = desktop.size();
    framebuffer_area(width, height)?;
    let name = desktop.name().as_bytes();
    let mut init = Vec::with_capacity(24 + name.len());
    init.extend_from_slice(&width.to_be_bytes());
    init.extend_from_slice(&height.to_be_bytes());
    init.extend_from_slice(&PixelFormat::RGB.encode());
    init.extend_from_slice(&(name.len() as u32).to_be_bytes());
    init.extend_from_slice(name);
    stream.write_all(&init)?;
    initialized();

    let mut source = stream.try_clone()?;
    let (sender, receiver) = mpsc::sync_channel(64);
    let mut sharing = desktop.clipboard().map(|access| {
        let changed = Arc::new(AtomicBool::new(false));
        let (flag, wake) = (changed.clone(), sender.clone());
        let id = access.local.attach(Box::new(move || {
            flag.store(true, Ordering::Release);
            // 満杯なら送信ループは動いており、次の周回でフラグを見る。
            let _ = wake.try_send(Ok(Message::Ignore));
        }));
        Sharing {
            access,
            id,
            changed,
            peer: Peer::new(clipboard::SERVER_CUT_TEXT),
            applying: false,
        }
    });
    let reader = std::thread::spawn(move || {
        loop {
            match read_message(&mut source) {
                Ok(Some(message)) => {
                    if sender.send(Ok(message)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    // クリップボードの監視も送信側を持つので、切断は明示して知らせる。
                    let _ = sender.send(Ok(Message::Closed));
                    break;
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                    break;
                }
            }
        }
    });

    let result = send_updates(
        &mut stream,
        &mut *desktop,
        &receiver,
        &mut sharing,
        on_update,
    );
    drop(sharing);
    drop(desktop); // Release injected input before waiting for the network thread.
    drop(receiver);
    let _ = stream.shutdown(Shutdown::Both);
    let _ = reader.join();
    result
}

enum Message {
    PixelFormat(PixelFormat),
    Encodings(Encodings),
    Resize,
    Request { rect: Rect, incremental: bool },
    Input(Input),
    CutText(CutText),
    Closed,
    Ignore,
}

/// 接続ごとのクリップボード共有。破棄すると監視をやめる。
struct Sharing {
    access: ClipboardAccess,
    id: u64,
    changed: Arc<AtomicBool>,
    peer: Peer,
    /// 受信したテキストを、まだ反映し終えていないかもしれない。
    applying: bool,
}

/// 受信したテキストの反映を、次のキー入力の前に待つ上限。
const APPLY_WAIT: Duration = Duration::from_millis(250);

impl Sharing {
    fn send_local(&mut self, out: &mut impl Write) -> io::Result<()> {
        if !self.changed.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        if let Some(message) = self
            .access
            .local
            .text()
            .and_then(|text| self.peer.announce(&text))
        {
            out.write_all(&message)?;
            out.flush()?;
        }
        Ok(())
    }

    fn receive(&mut self, message: CutText, out: &mut impl Write) -> io::Result<()> {
        let local = self.access.local.text();
        let response = self
            .peer
            .receive(message, local.as_deref(), self.access.writable);
        if let Some(text) = response.set {
            self.access.local.set_text(self.id, text);
            self.applying = true;
        }
        if let Some(reply) = response.reply {
            out.write_all(&reply)?;
            out.flush()?;
        }
        Ok(())
    }

    /// テキストに続けて届いた Ctrl+V が古い内容を貼り付けないよう、反映を待つ。
    fn settle(&mut self) {
        if std::mem::take(&mut self.applying) {
            self.access.local.wait_applied(APPLY_WAIT);
        }
    }

    /// SetEncodings で Extended Clipboard に対応したら能力を送る。
    fn encodings(&mut self, encodings: &Encodings, out: &mut impl Write) -> io::Result<()> {
        if let Some(caps) = self.peer.set_extended(encodings.extended_clipboard) {
            out.write_all(&caps)?;
            out.flush()?;
        }
        Ok(())
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.access.local.detach(self.id);
    }
}

fn read_message(stream: &mut TcpStream) -> io::Result<Option<Message>> {
    stream.set_read_timeout(None)?;
    let mut kind = [0];
    if stream.read(&mut kind)? == 0 {
        return Ok(None);
    }
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    let message = match kind[0] {
        0 => {
            read_array::<3>(stream)?;
            Message::PixelFormat(PixelFormat::decode(read_array(stream)?)?)
        }
        2 => {
            let [_, hi, lo] = read_array(stream)?;
            let count = u16::from_be_bytes([hi, lo]);
            if count > MAX_RECTANGLES {
                return Err(invalid("too many requested encodings"));
            }
            Message::Encodings(Encodings::read(stream, count)?)
        }
        3 => Message::Request {
            incremental: read_array::<1>(stream)?[0] != 0,
            rect: Rect::decode(read_array(stream)?),
        },
        4 => {
            let [down, _, _, a, b, c, d] = read_array(stream)?;
            Message::Input(Input::Key {
                keysym: u32::from_be_bytes([a, b, c, d]),
                down: down != 0,
            })
        }
        5 => {
            let [buttons, xh, xl, yh, yl] = read_array(stream)?;
            Message::Input(Input::Pointer {
                x: u16::from_be_bytes([xh, xl]),
                y: u16::from_be_bytes([yh, yl]),
                buttons,
            })
        }
        clipboard::CLIENT_CUT_TEXT => Message::CutText(clipboard::read(stream)?),
        251 => {
            let [_, _, _, _, _, screens, _] = read_array(stream)?;
            let mut entry = [0; 16];
            for _ in 0..screens {
                stream.read_exact(&mut entry)?;
            }
            Message::Resize
        }
        kind => return Err(invalid(format!("unsupported RFB client message: {kind}"))),
    };
    Ok(Some(message))
}

fn send_updates(
    stream: &mut TcpStream,
    desktop: &mut dyn Desktop,
    receiver: &Receiver<io::Result<Message>>,
    sharing: &mut Option<Sharing>,
    mut on_update: impl FnMut(),
) -> io::Result<()> {
    // 刻みが粗いままだと、下の 5 ms の待ちが約 16 ms になり、画面の更新が遅れる。
    #[cfg(windows)]
    let _timer = crate::platform::windows::FineTimer::start();
    let mut session = UpdateSession::new(desktop, stream);
    loop {
        if let Some(sharing) = sharing.as_mut() {
            sharing.send_local(&mut session.writer)?;
        }
        session.send_virtual_desktops()?;
        if session.pending.is_some() && session.try_send()? {
            on_update();
        }
        let message = if session.pending.is_some() {
            match receiver.recv_timeout(Duration::from_millis(5)) {
                Ok(message) => message?,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        } else {
            match receiver.recv() {
                Ok(message) => message?,
                Err(_) => return Ok(()),
            }
        };
        match (message, sharing.as_mut()) {
            (Message::Closed, _) => return Ok(()),
            (Message::CutText(message), Some(sharing)) => {
                sharing.receive(message, &mut session.writer)?
            }
            (Message::Encodings(encodings), Some(sharing)) => {
                sharing.encodings(&encodings, &mut session.writer)?;
                session.handle(Message::Encodings(encodings))?;
            }
            (message @ Message::Input(Input::Key { down: true, .. }), Some(sharing)) => {
                sharing.settle();
                session.handle(message)?;
            }
            (message, _) => session.handle(message)?,
        }
    }
}

/// Per-viewer state of the update loop: what the viewer asked for and what it already has.
struct UpdateSession<'a, W: Write> {
    desktop: &'a mut dyn Desktop,
    writer: io::BufWriter<W>,
    width: u16,
    height: u16,
    format: PixelFormat,
    encodings: Encodings,
    /// The union of the requested areas not answered yet.
    pending: Option<Rect>,
    /// まだ応えていない要求の数。`Encodings::request_window` のときだけ数え、それ以外は 0。
    requests: u8,
    window_acknowledged: bool,
    /// The viewer shows the complete framebuffer as of the last change.
    synced: bool,
    /// The pending area must be sent even if nothing changed (non-incremental request).
    force: bool,
    /// Input is dropped until the first update after a resize, so clicks use the new layout.
    resizing: bool,
    cursor_sent: Option<Arc<CursorShape>>,
    build_time_sent: bool,
    /// The virtual desktop list the viewer has, and when to read the list again.
    desktops_sent: Option<VirtualDesktops>,
    next_desktops: Option<std::time::Instant>,
    encoder: Encoder,
    /// The encoded rectangles of the update being sent.
    frame: Vec<u8>,
    mirror: Mirror,
    #[cfg(windows)]
    video: Option<crate::platform::windows::video::ScreenEncoder>,
    #[cfg(windows)]
    video_failed: bool,
    #[cfg(windows)]
    gpu_capture: bool,
    #[cfg(windows)]
    next_video_frame: Option<std::time::Instant>,
    #[cfg(windows)]
    video_requests: u8,
}

/// How the desktop changed since the viewer's last update.
#[derive(Clone, Copy)]
struct Change {
    changed: bool,
    force: bool,
    synced: bool,
}

impl<'a, W: Write> UpdateSession<'a, W> {
    fn new(desktop: &'a mut dyn Desktop, stream: W) -> Self {
        let (width, height) = desktop.size();
        Self {
            desktop,
            writer: io::BufWriter::with_capacity(64 * 1024, stream),
            width,
            height,
            format: PixelFormat::RGB,
            encodings: Encodings::default(),
            pending: None,
            requests: 0,
            window_acknowledged: false,
            synced: false,
            force: false,
            resizing: false,
            cursor_sent: None,
            build_time_sent: false,
            desktops_sent: None,
            next_desktops: None,
            encoder: Encoder::default(),
            frame: Vec::new(),
            mirror: Mirror::default(),
            #[cfg(windows)]
            video: None,
            #[cfg(windows)]
            video_failed: false,
            #[cfg(windows)]
            gpu_capture: false,
            #[cfg(windows)]
            next_video_frame: None,
            #[cfg(windows)]
            video_requests: 0,
        }
    }

    fn handle(&mut self, message: Message) -> io::Result<()> {
        match message {
            Message::PixelFormat(format) => {
                self.format = format;
                self.synced = false;
                self.force |= self.pending.is_some();
                self.cursor_sent = None;
            }
            Message::Encodings(encodings) => {
                #[cfg(windows)]
                if self.encodings.video && !encodings.video && self.video.take().is_some() {
                    self.synced = false;
                    self.mirror.valid = false;
                    self.force |= self.pending.is_some();
                }
                #[cfg(windows)]
                if !encodings.video_window {
                    self.video_requests = 0;
                }
                if !encodings.request_window {
                    self.requests = 0;
                } else if !self.encodings.request_window {
                    self.requests = u8::from(self.pending.is_some());
                }
                self.encodings = encodings;
                self.cursor_sent = None;
            }
            Message::Resize => {
                // The server's display layout is protected: refuse with reason 1, status 1.
                if self.encodings.extended_size {
                    write_size(
                        &mut self.writer,
                        self.width,
                        self.height,
                        EXTENDED_DESKTOP_SIZE,
                        1,
                        1,
                    )?;
                }
            }
            Message::Request {
                mut rect,
                incremental,
            } => {
                rect.width = rect.width.min(self.width.saturating_sub(rect.x));
                rect.height = rect.height.min(self.height.saturating_sub(rect.y));
                if rect.width == 0 || rect.height == 0 {
                    if self.pending.is_none() {
                        write_header(&mut self.writer, 0)?;
                        self.writer.flush()?;
                    }
                } else {
                    #[cfg(windows)]
                    if self.encodings.video_window && self.next_video_frame.is_some() {
                        self.video_requests = if incremental {
                            (self.video_requests + 1).min(GPU_MAX_REQUESTS)
                        } else {
                            1
                        };
                    }
                    if !incremental {
                        // 取り込み済みの画像が古いままでも、今の画面を送れるようにする。
                        self.desktop.resync();
                    }
                    if self.encodings.request_window {
                        self.requests = self.requests.saturating_add(1);
                    }
                    self.pending = Some(self.pending.map_or(rect, |previous| previous.union(rect)));
                    self.force |= !incremental || !self.synced;
                }
            }
            Message::Input(event) if !self.resizing => self.desktop.input(event)?,
            Message::Input(_) | Message::CutText(_) | Message::Closed | Message::Ignore => (),
        }
        Ok(())
    }

    /// Sends the virtual desktop list when it changed, at most once per poll interval.
    /// Between updates only, so the message never splits a framebuffer update.
    fn send_virtual_desktops(&mut self) -> io::Result<()> {
        if !self.encodings.virtual_desktops {
            return Ok(());
        }
        let now = std::time::Instant::now();
        if self.next_desktops.is_some_and(|at| now < at) {
            return Ok(());
        }
        self.next_desktops = Some(now + DESKTOP_POLL);
        let Some(list) = self.desktop.virtual_desktops() else {
            return Ok(());
        };
        if self.desktops_sent.as_ref() != Some(&list) {
            list.write(&mut self.writer)?;
            self.writer.flush()?;
            self.desktops_sent = Some(list);
        }
        Ok(())
    }

    /// Answers the pending request if there is something to send. Returns whether an update
    /// with pixels or a cursor went out; otherwise the request stays pending.
    fn try_send(&mut self) -> io::Result<bool> {
        let Some(rect) = self.pending else {
            return Ok(false);
        };
        #[cfg(windows)]
        if self.gpu_capture
            && self.video.is_some()
            && !self.force
            && self
                .next_video_frame
                .is_some_and(|next| std::time::Instant::now() < next)
        {
            return Ok(false);
        }
        #[cfg(windows)]
        if self.encodings.video || self.gpu_capture {
            let whole =
                rect.x == 0 && rect.y == 0 && (rect.width, rect.height) == self.desktop.size();
            self.gpu_capture = self
                .desktop
                .use_video(whole && self.encodings.video && !self.video_failed)?;
        }
        let changed = self.desktop.refresh()?;
        if self.desktop.size() != (self.width, self.height) {
            self.announce_resize()?;
            return Ok(false);
        }
        let (width, height) = (self.width, self.height);
        let cursor = self
            .desktop
            .cursor()
            .filter(|shape| {
                self.encodings.cursor
                    && self
                        .cursor_sent
                        .as_ref()
                        .is_none_or(|last| !Arc::ptr_eq(last, shape))
            })
            .cloned();
        #[cfg(windows)]
        if let Some(sent) = self.try_video(rect, changed, cursor.clone())? {
            return Ok(sent);
        }
        let pixels = self.desktop.pixels();
        // A cursor-only update must not satisfy the first full request while the source is
        // still waiting for an initial image.
        let have_pixels = pixels.len() == usize::from(width) * usize::from(height);
        if !have_pixels || !(changed || self.force || cursor.is_some()) {
            return Ok(false);
        }
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let full = (rect.x, rect.y, rect.width, rect.height) == (0, 0, width, height);
        let change = Change {
            changed,
            force: self.force,
            synced: self.synced,
        };
        let (moves, dirty) = plan_damage(
            rect,
            whole,
            change,
            self.desktop.damage(),
            self.encodings.copy_rect,
        );
        let covers_all = dirty
            .iter()
            .any(|entry| (entry.x, entry.y, entry.width, entry.height) == (0, 0, width, height));
        let stride = usize::from(width);
        self.mirror.apply_moves(&moves, stride);
        let rectangles: Vec<_> = if self.mirror.valid && !self.force {
            // Capture damage is often far coarser than the change: drop the tiles the viewer
            // already shows.
            dirty
                .iter()
                .flat_map(|rect| rect.even_tiles(256, 64))
                .filter(|tile| self.mirror.differs(*tile, stride, pixels))
                .collect()
        } else if self.encodings.pixels == TIGHT {
            // Small enough tiles isolate photo and video areas, which then qualify for JPEG
            // (16,384 pixels or more). On a busy 1920x1080 desktop this sent 6% less than
            // 1024x256 tiles at the default quality. The largest framebuffer stays near
            // 2,000 tiles.
            dirty
                .iter()
                .flat_map(|rect| rect.even_tiles(256, 64))
                .collect()
        } else {
            dirty
        };
        if rectangles.is_empty() && moves.is_empty() && cursor.is_none() && !self.force {
            // Nothing visible changed: keep the request pending.
            return Ok(false);
        }
        let count = rectangles.len() + moves.len() + usize::from(cursor.is_some());
        if count > usize::from(MAX_RECTANGLES) {
            return Err(invalid("too many capture rectangles"));
        }
        // Encode the whole update before its first byte goes out. The viewer estimates the
        // link from the time it waits for update data; encoding time in between would read
        // as a slow link and lower the JPEG quality for no reason.
        let options = EncodeOptions {
            encoding: self.encodings.pixels,
            quality: self.encodings.quality,
            format: self.format,
        };
        self.frame.clear();
        for &rect in &rectangles {
            self.encoder
                .rectangle(&mut self.frame, options, rect, stride, pixels)?;
        }
        let send_build_time = self.encodings.build_time
            && !self.build_time_sent
            && count < usize::from(MAX_RECTANGLES);
        let count = count + usize::from(send_build_time);
        let acknowledge = self.encodings.request_window
            && !self.window_acknowledged
            && count < usize::from(MAX_RECTANGLES);
        write_header(&mut self.writer, count as u16 + u16::from(acknowledge))?;
        if acknowledge {
            self.writer.write_all(&[0; 8])?;
            self.writer.write_all(&REQUEST_WINDOW.to_be_bytes())?;
            self.window_acknowledged = true;
        }
        if send_build_time {
            write_build_time(&mut self.writer)?;
            self.build_time_sent = true;
        }
        if let Some(shape) = cursor {
            write_cursor(&mut self.writer, self.format, &shape)?;
            self.cursor_sent = Some(shape);
        }
        for entry in moves {
            self.writer.write_all(&entry.destination.encode())?;
            self.writer.write_all(&COPY_RECT.to_be_bytes())?;
            self.writer.write_all(&entry.source_x.to_be_bytes())?;
            self.writer.write_all(&entry.source_y.to_be_bytes())?;
        }
        self.writer.write_all(&self.frame)?;
        self.writer.flush()?;
        self.mirror.record(&rectangles, stride, pixels, covers_all);
        if changed || self.force {
            self.synced = full;
            self.resizing = false;
        }
        self.requests = self.requests.saturating_sub(1);
        self.pending = (self.requests > 0).then_some(rect);
        self.force = false;
        #[cfg(windows)]
        {
            self.video_requests = 0;
            self.next_video_frame = None;
        }
        Ok(true)
    }

    #[cfg(windows)]
    fn try_video(
        &mut self,
        rect: Rect,
        changed: bool,
        cursor: Option<Arc<CursorShape>>,
    ) -> io::Result<Option<bool>> {
        use crate::platform::windows::video::ScreenEncoder;
        let whole =
            rect.x == 0 && rect.y == 0 && (rect.width, rect.height) == (self.width, self.height);
        let video = self.desktop.video_frame().cloned().filter(|_| {
            whole
                && self.encodings.video
                && !self.video_failed
                && self.width.is_multiple_of(2)
                && self.height.is_multiple_of(2)
        });
        let Some(frame) = video else {
            if self.video.take().is_some() {
                self.force = true;
                self.synced = false;
                self.mirror.valid = false;
            }
            return Ok(None);
        };
        if !changed && !self.force && cursor.is_none() {
            return Ok(Some(false));
        }
        let started = std::time::Instant::now();
        let reset = self.force
            || self
                .video
                .as_ref()
                .is_none_or(|encoder| !encoder.matches(&frame.texture));
        let encoded = (|| {
            if reset {
                self.video = Some(ScreenEncoder::open(
                    &frame.texture,
                    rect.width,
                    rect.height,
                    frame.bitrate,
                )?);
            }
            self.video.as_mut().unwrap().encode(&frame.texture)
        })();
        let bytes = match encoded {
            Ok(bytes) if (1..=MAX_VIDEO_PAYLOAD).contains(&bytes.len()) => bytes,
            result => {
                let detail = result.err().map_or_else(
                    || "invalid H.264 frame size".to_owned(),
                    |error| error.to_string(),
                );
                crate::log_error!("GPU video fallback: {detail}");
                self.video = None;
                self.video_failed = true;
                self.desktop.use_video(false)?;
                self.gpu_capture = false;
                self.force = true;
                self.synced = false;
                self.mirror.valid = false;
                return Ok(None);
            }
        };
        let send_build_time = self.encodings.build_time && !self.build_time_sent;
        write_header(
            &mut self.writer,
            1 + u16::from(cursor.is_some()) + u16::from(send_build_time),
        )?;
        if send_build_time {
            write_build_time(&mut self.writer)?;
            self.build_time_sent = true;
        }
        if let Some(shape) = cursor {
            write_cursor(&mut self.writer, self.format, &shape)?;
            self.cursor_sent = Some(shape);
        }
        self.writer.write_all(&rect.encode())?;
        self.writer.write_all(&OPEN_H264.to_be_bytes())?;
        self.writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
        let mut flags = u32::from(reset);
        if self.encodings.video_window {
            flags |= GPU_REQUEST_WINDOW_ACK;
        }
        self.writer.write_all(&flags.to_be_bytes())?;
        self.writer.write_all(&bytes)?;
        self.writer.flush()?;
        self.next_video_frame = Some(started + Duration::from_millis(33));
        self.synced = true;
        self.resizing = false;
        self.video_requests = self.video_requests.saturating_sub(1);
        self.pending = (self.video_requests > 0).then_some(rect);
        self.force = false;
        Ok(Some(true))
    }

    /// Tells the viewer about a new desktop size; it requests the new framebuffer afterwards.
    fn announce_resize(&mut self) -> io::Result<()> {
        (self.width, self.height) = self.desktop.size();
        framebuffer_area(self.width, self.height)?;
        let encoding = if self.encodings.extended_size {
            EXTENDED_DESKTOP_SIZE
        } else if self.encodings.desktop_size {
            DESKTOP_SIZE
        } else {
            return Err(invalid("viewer requires reconnection for desktop resize"));
        };
        write_size(&mut self.writer, self.width, self.height, encoding, 0, 0)?;
        // 大きさの通知も 1 件分の応答。残りの要求には、新しい画面の全体で応える。
        self.requests = self.requests.saturating_sub(1);
        self.pending = (self.requests > 0).then_some(Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        });
        self.synced = false;
        self.force = self.pending.is_some();
        self.resizing = true;
        self.cursor_sent = None;
        self.mirror.valid = false;
        #[cfg(windows)]
        {
            self.video = None;
            self.video_requests = 0;
            self.next_video_frame = None;
        }
        Ok(())
    }
}

/// Chooses the CopyRect moves and dirty rectangles that answer a request for `rect`.
///
/// Damage only describes the change from the previous frame, so it is used only when the
/// viewer already has that frame in full. A single move becomes CopyRect; when the damage is
/// fragmented, out of bounds or covers most of the request, the whole request is sent.
fn plan_damage(
    rect: Rect,
    whole: Rect,
    change: Change,
    damage: Option<&Damage>,
    copy_rect: bool,
) -> (Vec<MoveRect>, Vec<Rect>) {
    let Change {
        changed,
        force,
        synced,
    } = change;
    let full =
        (rect.x, rect.y, rect.width, rect.height) == (whole.x, whole.y, whole.width, whole.height);
    if force || changed && (!full || !synced) {
        return (Vec::new(), vec![rect]);
    }
    if !changed {
        return (Vec::new(), Vec::new()); // Cursor only.
    }
    let Some(damage) = damage else {
        return (Vec::new(), vec![rect]);
    };
    let mut moves = Vec::new();
    let mut dirty = Vec::new();
    if damage.moves.len() == 1 && copy_rect && damage.moves[0].fits(whole.width, whole.height) {
        moves.push(damage.moves[0]);
    } else {
        dirty.extend(damage.moves.iter().map(|entry| entry.destination));
    }
    dirty.extend_from_slice(&damage.rectangles);
    if dirty.is_empty() && moves.is_empty() {
        dirty.push(rect);
    }
    if dirty.len() > 64
        || dirty
            .iter()
            .any(|candidate| !candidate.fits(whole.width, whole.height))
        || dirty
            .iter()
            .map(|candidate| candidate.area())
            .sum::<usize>()
            >= rect.area() * 3 / 4
    {
        return (Vec::new(), vec![rect]);
    }
    (moves, dirty)
}

/// The framebuffer as the viewer has it, so unchanged tiles can be left out.
#[derive(Default)]
struct Mirror {
    pixels: Vec<u32>,
    /// Every pixel matches the viewer, after a full-framebuffer update.
    valid: bool,
}

impl Mirror {
    fn differs(&self, tile: Rect, stride: usize, pixels: &[u32]) -> bool {
        tile.rows(stride, &self.pixels)
            .zip(tile.rows(stride, pixels))
            .any(|(shown, current)| shown != current)
    }

    /// Applies CopyRect in the order the viewer does, before the update's rectangles.
    fn apply_moves(&mut self, moves: &[MoveRect], stride: usize) {
        if !self.valid {
            return;
        }
        for entry in moves {
            let target = entry.destination;
            let count = usize::from(target.width);
            let rows = usize::from(target.height);
            for i in 0..rows {
                let row = if target.y > entry.source_y {
                    rows - i - 1
                } else {
                    i
                };
                let from =
                    (usize::from(entry.source_y) + row) * stride + usize::from(entry.source_x);
                let to = (usize::from(target.y) + row) * stride + usize::from(target.x);
                self.pixels.copy_within(from..from + count, to);
            }
        }
    }

    fn record(&mut self, sent: &[Rect], stride: usize, pixels: &[u32], covers_all: bool) {
        if self.pixels.len() != pixels.len() {
            self.pixels.clear();
            self.pixels.resize(pixels.len(), 0);
            self.valid = false;
        }
        for rect in sent {
            let x = usize::from(rect.x);
            for (y, row) in (usize::from(rect.y)..).zip(rect.rows(stride, pixels)) {
                let start = y * stride + x;
                self.pixels[start..start + row.len()].copy_from_slice(row);
            }
        }
        self.valid |= covers_all;
    }
}

#[derive(Default)]
struct Encodings {
    pixels: i32,
    quality: Option<u8>,
    copy_rect: bool,
    cursor: bool,
    desktop_size: bool,
    extended_size: bool,
    extended_clipboard: bool,
    build_time: bool,
    virtual_desktops: bool,
    /// 要求をまとめず、1 件に 1 回ずつ応える。
    request_window: bool,
    #[cfg(windows)]
    video: bool,
    #[cfg(windows)]
    video_window: bool,
}

impl Encodings {
    fn read(stream: &mut impl Read, count: u16) -> io::Result<Self> {
        let mut preferences = Self::default();
        let mut selected = false;
        #[cfg(windows)]
        let (mut h264, mut trial) = (false, false);
        for _ in 0..count {
            match read_u32(stream)? as i32 {
                id @ (RAW | TIGHT | ZRLE) if !selected => {
                    preferences.pixels = id;
                    selected = true;
                }
                COPY_RECT => preferences.copy_rect = true,
                CURSOR => preferences.cursor = true,
                DESKTOP_SIZE => preferences.desktop_size = true,
                EXTENDED_DESKTOP_SIZE => preferences.extended_size = true,
                clipboard::EXTENDED_CLIPBOARD => preferences.extended_clipboard = true,
                BUILD_TIME => preferences.build_time = true,
                desktops::VIRTUAL_DESKTOPS => preferences.virtual_desktops = true,
                REQUEST_WINDOW => preferences.request_window = true,
                #[cfg(windows)]
                OPEN_H264 if !selected => h264 = true,
                #[cfg(windows)]
                GPU_VIDEO => trial = true,
                #[cfg(windows)]
                GPU_REQUEST_WINDOW => preferences.video_window = true,
                id @ -32..=-23 => {
                    preferences.quality =
                        Some([20, 30, 40, 50, 60, 70, 78, 85, 92, 96][(id + 32) as usize])
                }
                _ => (),
            }
        }
        #[cfg(windows)]
        {
            preferences.video = h264 && trial;
            preferences.video_window &= preferences.video;
            // H.264 は専用の数え方 (GPU_REQUEST_WINDOW) を使う。
            preferences.request_window &= !preferences.video;
        }
        Ok(preferences)
    }
}

fn write_header(out: &mut impl Write, count: u16) -> io::Result<()> {
    let [a, b] = count.to_be_bytes();
    out.write_all(&[0, 0, a, b])
}

fn write_build_time(out: &mut impl Write) -> io::Result<()> {
    out.write_all(&[0; 8])?;
    out.write_all(&BUILD_TIME.to_be_bytes())?;
    const BUILD_TIME_TEXT: &str = env!("RUVNC_BUILD_TIME");
    const _: () = assert!(BUILD_TIME_TEXT.len() == BUILD_TIME_LEN);
    out.write_all(BUILD_TIME_TEXT.as_bytes())
}

fn write_size(
    out: &mut impl Write,
    width: u16,
    height: u16,
    encoding: i32,
    reason: u16,
    status: u16,
) -> io::Result<()> {
    write_header(out, 1)?;
    out.write_all(
        &Rect {
            x: reason,
            y: status,
            width,
            height,
        }
        .encode(),
    )?;
    out.write_all(&encoding.to_be_bytes())?;
    if encoding == EXTENDED_DESKTOP_SIZE {
        out.write_all(&[1, 0, 0, 0])?; // Primary display, with session-stable ID 0.
        out.write_all(&0_u32.to_be_bytes())?;
        out.write_all(
            &Rect {
                x: 0,
                y: 0,
                width,
                height,
            }
            .encode(),
        )?;
        out.write_all(&0_u32.to_be_bytes())?;
    }
    out.flush()
}

fn write_cursor(out: &mut impl Write, format: PixelFormat, shape: &CursorShape) -> io::Result<()> {
    let rect = Rect {
        x: shape.hot_x,
        y: shape.hot_y,
        width: shape.width,
        height: shape.height,
    };
    let mut bytes = Vec::with_capacity(rect.area() * format.bytes());
    format.write_row(&shape.pixels, &mut bytes);
    out.write_all(&rect.encode())?;
    out.write_all(&CURSOR.to_be_bytes())?;
    out.write_all(&bytes)?;
    out.write_all(&shape.mask)
}

pub fn serve_test_screen(
    stream: TcpStream,
    password: &Password,
    on_update: impl FnMut(),
) -> io::Result<()> {
    serve(stream, password, || Ok(test_desktop()), on_update)
}

const TEST_WIDTH: u16 = 640;
const TEST_HEIGHT: u16 = 360;

pub fn test_desktop() -> Box<dyn Desktop + Send> {
    Box::new(TestScreen::new())
}

struct TestScreen(Vec<u32>);

impl TestScreen {
    fn new() -> Self {
        const BARS: [u32; 8] = [
            0x00ff_ffff,
            0x00ff_ff00,
            0x0000_ffff,
            0x0000_ff00,
            0x00ff_00ff,
            0x00ff_0000,
            0x0000_00ff,
            0x0000_0000,
        ];
        let mut pixels = Vec::with_capacity(usize::from(TEST_WIDTH) * usize::from(TEST_HEIGHT));
        for y in 0..TEST_HEIGHT {
            for x in 0..TEST_WIDTH {
                let bar = usize::from(x) * BARS.len() / usize::from(TEST_WIDTH);
                let rgb = if y < TEST_HEIGHT * 3 / 4 {
                    BARS[bar]
                } else if (x / 24 + y / 24) % 2 == 0 {
                    0x0018_1828
                } else {
                    0x0038_4870
                };
                pixels.push(rgb);
            }
        }
        Self(pixels)
    }
}

impl Desktop for TestScreen {
    fn size(&self) -> (u16, u16) {
        (TEST_WIDTH, TEST_HEIGHT)
    }

    fn name(&self) -> &str {
        concat!("ruVNC Raw test pattern ", env!("CARGO_PKG_VERSION"))
    }

    fn pixels(&self) -> &[u32] {
        &self.0
    }

    fn refresh(&mut self) -> io::Result<bool> {
        Ok(false)
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn video_window_is_opt_in_and_caps_pending_requests() {
        let encodings = |ids: &[i32]| {
            let bytes: Vec<u8> = ids.iter().flat_map(|id| id.to_be_bytes()).collect();
            Encodings::read(&mut bytes.as_slice(), ids.len() as u16).unwrap()
        };
        assert!(!encodings(&[OPEN_H264, GPU_REQUEST_WINDOW, TIGHT]).video_window);
        assert!(!encodings(&[OPEN_H264, GPU_VIDEO, TIGHT]).video_window);
        let encodings = encodings(&[OPEN_H264, GPU_VIDEO, GPU_REQUEST_WINDOW, TIGHT]);
        assert!(encodings.video_window);
        assert_eq!(encodings.pixels, TIGHT);

        let mut desktop = TestScreen::new();
        let mut update = UpdateSession::new(&mut desktop, Vec::new());
        update.encodings = encodings;
        update.next_video_frame = Some(std::time::Instant::now());
        for _ in 0..3 {
            update
                .handle(Message::Request {
                    rect: WHOLE,
                    incremental: true,
                })
                .unwrap();
        }
        assert_eq!(update.video_requests, 2);
        update
            .handle(Message::Request {
                rect: WHOLE,
                incremental: false,
            })
            .unwrap();
        assert_eq!(update.video_requests, 1);
    }

    const WHOLE: Rect = Rect {
        x: 0,
        y: 0,
        width: 1000,
        height: 1000,
    };

    fn rect(x: u16, y: u16, width: u16, height: u16) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn synced(changed: bool) -> Change {
        Change {
            changed,
            force: false,
            synced: true,
        }
    }

    #[test]
    fn unsynced_or_forced_requests_send_the_whole_area() {
        let damage = Damage {
            rectangles: vec![rect(0, 0, 10, 10)],
            moves: vec![],
        };
        let unsynced = Change {
            changed: true,
            force: false,
            synced: false,
        };
        let (moves, dirty) = plan_damage(WHOLE, WHOLE, unsynced, Some(&damage), true);
        assert!(moves.is_empty());
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].area(), WHOLE.area());
        let forced = Change {
            force: true,
            ..synced(false)
        };
        let (_, dirty) = plan_damage(WHOLE, WHOLE, forced, None, true);
        assert_eq!(dirty[0].area(), WHOLE.area());
    }

    #[test]
    fn cursor_only_updates_have_no_rectangles() {
        let (moves, dirty) = plan_damage(WHOLE, WHOLE, synced(false), None, true);
        assert!(moves.is_empty() && dirty.is_empty());
    }

    #[test]
    fn a_single_move_becomes_copy_rect() {
        let damage = Damage {
            rectangles: vec![rect(0, 900, 1000, 100)],
            moves: vec![MoveRect {
                source_x: 0,
                source_y: 100,
                destination: rect(0, 0, 1000, 800),
            }],
        };
        let (moves, dirty) = plan_damage(WHOLE, WHOLE, synced(true), Some(&damage), true);
        assert_eq!(moves.len(), 1);
        assert_eq!(dirty.len(), 1);
        // Without CopyRect the destination counts as dirty, which now covers most of the area.
        let (moves, dirty) = plan_damage(WHOLE, WHOLE, synced(true), Some(&damage), false);
        assert!(moves.is_empty());
        assert_eq!(dirty[0].area(), WHOLE.area());
    }

    #[test]
    fn fragmented_or_invalid_damage_falls_back_to_the_request() {
        let many = Damage {
            rectangles: (0..65).map(|i| rect(i, 0, 1, 1)).collect(),
            moves: vec![],
        };
        let (_, dirty) = plan_damage(WHOLE, WHOLE, synced(true), Some(&many), true);
        assert_eq!(dirty.len(), 1);
        let outside = Damage {
            rectangles: vec![rect(990, 0, 20, 20)],
            moves: vec![],
        };
        let (_, dirty) = plan_damage(WHOLE, WHOLE, synced(true), Some(&outside), true);
        assert_eq!(dirty[0].area(), WHOLE.area());
        let small = Damage {
            rectangles: vec![rect(10, 10, 20, 20)],
            moves: vec![],
        };
        let (_, dirty) = plan_damage(WHOLE, WHOLE, synced(true), Some(&small), true);
        assert_eq!(dirty[0].area(), 400);
    }
}
