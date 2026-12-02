use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use super::codec::*;
use super::{
    CursorShape, IO_TIMEOUT, Input, MAX_RECTANGLES, Password, PixelFormat, Rect, Version, auth,
    configure, framebuffer_area, invalid, read_array, read_text, read_u32,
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

#[derive(Clone, Default)]
pub struct Damage {
    pub rectangles: Vec<Rect>,
    pub moves: Vec<MoveRect>,
}

pub trait Desktop {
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
    let reader = std::thread::spawn(move || {
        loop {
            match read_message(&mut source) {
                Ok(Some(message)) => {
                    if sender.send(Ok(message)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = sender.send(Err(error));
                    break;
                }
            }
        }
    });

    let result = send_updates(&mut stream, &mut *desktop, &receiver, on_update);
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
    Ignore,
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
        6 => {
            read_array::<3>(stream)?;
            read_text(stream)?;
            Message::Ignore
        }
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
    mut on_update: impl FnMut(),
) -> io::Result<()> {
    let (mut width, mut height) = desktop.size();
    let mut format = PixelFormat::RGB;
    let mut encodings = Encodings::default();
    let mut pending: Option<Rect> = None;
    let mut synced = false;
    let mut force = false;
    let mut resizing = false;
    let mut cursor_sent = None;
    let mut encoder = Encoder::default();
    let mut writer = io::BufWriter::with_capacity(64 * 1024, stream);
    let mut mirror = Mirror::default();

    loop {
        if let Some(rect) = pending {
            let changed = desktop.refresh()?;
            if desktop.size() != (width, height) {
                (width, height) = desktop.size();
                framebuffer_area(width, height)?;
                let encoding = if encodings.extended_size {
                    EXTENDED_DESKTOP_SIZE
                } else if encodings.desktop_size {
                    DESKTOP_SIZE
                } else {
                    return Err(invalid("viewer requires reconnection for desktop resize"));
                };
                write_size(&mut writer, width, height, encoding, 0, 0)?;
                pending = None;
                synced = false;
                force = false;
                resizing = true;
                cursor_sent = None;
                mirror.valid = false;
            } else {
                let cursor = desktop
                    .cursor()
                    .filter(|shape| {
                        encodings.cursor
                            && cursor_sent
                                .as_ref()
                                .is_none_or(|last| !Arc::ptr_eq(last, shape))
                    })
                    .cloned();
                let pixels = desktop.pixels();
                let have_pixels = pixels.len() == usize::from(width) * usize::from(height);
                let full =
                    rect.x == 0 && rect.y == 0 && rect.width == width && rect.height == height;

                // A cursor-only update must not satisfy the first full request while the source
                // is still waiting for an initial image.
                if have_pixels && (changed || force || cursor.is_some()) {
                    'send: {
                        let mut moves = Vec::new();
                        let mut dirty = Vec::new();
                        if force || changed && (!full || !synced) {
                            dirty.push(rect);
                        } else if changed {
                            if let Some(damage) = desktop.damage() {
                                if damage.moves.len() == 1
                                    && encodings.copy_rect
                                    && damage.moves[0].fits(width, height)
                                {
                                    moves.push(damage.moves[0]);
                                } else {
                                    dirty
                                        .extend(damage.moves.iter().map(|entry| entry.destination));
                                }
                                dirty.extend_from_slice(&damage.rectangles);
                                if dirty.is_empty() && moves.is_empty() {
                                    dirty.push(rect);
                                }
                                if dirty.len() > 64
                                    || dirty.iter().any(|candidate| !candidate.fits(width, height))
                                    || dirty
                                        .iter()
                                        .map(|candidate| candidate.area())
                                        .sum::<usize>()
                                        >= rect.area() * 3 / 4
                                {
                                    moves.clear();
                                    dirty.clear();
                                    dirty.push(rect);
                                }
                            } else {
                                dirty.push(rect);
                            }
                        }
                        let cached_full = full && (changed || force);
                        let stride = usize::from(width);
                        let covers_all = dirty.iter().any(|entry| {
                            (entry.x, entry.y, entry.width, entry.height) == (0, 0, width, height)
                        });
                        mirror.apply_moves(&moves, stride);
                        let rectangles: Vec<_> = if mirror.valid && !force {
                            // Capture damage is often far coarser than the change: drop the tiles
                            // the viewer already shows.
                            dirty
                                .iter()
                                .flat_map(|rect| rect.tiles(256, 64))
                                .filter(|tile| mirror.differs(*tile, stride, pixels))
                                .collect()
                        } else if encodings.pixels == TIGHT {
                            // Small enough tiles isolate photo and video areas, which then qualify
                            // for JPEG (16,384 pixels or more). On a busy 1920x1080 desktop this
                            // sent 6% less than 1024x256 tiles at the default quality. The largest
                            // framebuffer stays near 2,000 tiles.
                            dirty.iter().flat_map(|rect| rect.tiles(256, 64)).collect()
                        } else {
                            dirty
                        };
                        if rectangles.is_empty() && moves.is_empty() && cursor.is_none() && !force {
                            // Nothing visible changed: keep the request pending.
                            break 'send;
                        }
                        let count = rectangles.len() + moves.len() + usize::from(cursor.is_some());
                        if count > usize::from(MAX_RECTANGLES) {
                            return Err(invalid("too many capture rectangles"));
                        }
                        write_header(&mut writer, count as u16)?;
                        if let Some(shape) = cursor {
                            write_cursor(&mut writer, format, &shape)?;
                            cursor_sent = Some(shape);
                        }
                        for entry in moves {
                            writer.write_all(&entry.destination.encode())?;
                            writer.write_all(&COPY_RECT.to_be_bytes())?;
                            writer.write_all(&entry.source_x.to_be_bytes())?;
                            writer.write_all(&entry.source_y.to_be_bytes())?;
                        }
                        for &rect in &rectangles {
                            encoder.rectangle(
                                &mut writer,
                                EncodeOptions {
                                    encoding: encodings.pixels,
                                    quality: encodings.quality,
                                    format,
                                },
                                rect,
                                usize::from(width),
                                pixels,
                            )?;
                        }
                        writer.flush()?;
                        mirror.record(&rectangles, stride, pixels, covers_all);
                        if changed || force {
                            synced = cached_full;
                            resizing = false;
                        }
                        pending = None;
                        force = false;
                        on_update();
                    }
                }
            }
        }

        let message = if pending.is_some() {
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
        match message {
            Message::PixelFormat(new_format) => {
                format = new_format;
                synced = false;
                force |= pending.is_some();
                cursor_sent = None;
            }
            Message::Encodings(new_encodings) => {
                encodings = new_encodings;
                cursor_sent = None;
            }
            Message::Resize => {
                if encodings.extended_size {
                    write_size(&mut writer, width, height, EXTENDED_DESKTOP_SIZE, 1, 1)?;
                }
            }
            Message::Request {
                mut rect,
                incremental,
            } => {
                rect.width = rect.width.min(width.saturating_sub(rect.x));
                rect.height = rect.height.min(height.saturating_sub(rect.y));
                if rect.width == 0 || rect.height == 0 {
                    if pending.is_none() {
                        write_header(&mut writer, 0)?;
                        writer.flush()?;
                    }
                } else {
                    pending = Some(pending.map_or(rect, |previous| previous.union(rect)));
                    force |= !incremental || !synced;
                }
            }
            Message::Input(event) if !resizing => desktop.input(event)?,
            Message::Input(_) | Message::Ignore => (),
        }
    }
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
}

impl Encodings {
    fn read(stream: &mut impl Read, count: u16) -> io::Result<Self> {
        let mut preferences = Self::default();
        let mut selected = false;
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
                id @ -32..=-23 => {
                    preferences.quality =
                        Some([20, 30, 40, 50, 60, 70, 78, 85, 92, 96][(id + 32) as usize])
                }
                _ => (),
            }
        }
        Ok(preferences)
    }
}

fn write_header(out: &mut impl Write, count: u16) -> io::Result<()> {
    let [a, b] = count.to_be_bytes();
    out.write_all(&[0, 0, a, b])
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
