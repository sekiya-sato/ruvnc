use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use super::codec::*;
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
}

impl std::str::FromStr for Encoding {
    type Err = io::Error;

    fn from_str(value: &str) -> io::Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "raw" => Ok(Self::Raw),
            "zrle" => Ok(Self::Zrle),
            "tight" => Ok(Self::Tight),
            _ => Err(invalid("encoding must be auto, raw, zrle or tight")),
        }
    }
}

pub struct ClientOptions {
    pub encoding: Encoding,
    pub quality: Option<u8>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            encoding: Encoding::Auto,
            quality: Some(6),
        }
    }
}

pub struct Client {
    stream: BufReader<CountingSocket>,
    input: InputSender,
    decoder: Decoder,
    pub width: u16,
    pub height: u16,
    pub name: String,
    pixels: Vec<u32>,
    counts: [u64; 6],
    encoding: &'static str,
    cursor: Option<Arc<CursorShape>>,
    /// A FramebufferUpdateRequest has been sent and its update has not arrived yet.
    requested: bool,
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
        };
        formats.extend([
            COPY_RECT,
            CURSOR,
            DESKTOP_SIZE,
            EXTENDED_DESKTOP_SIZE,
            LAST_RECT,
        ]);
        if formats.contains(&TIGHT) {
            formats.push(-255); // Low-latency compression level 1.
            if let Some(quality) = options.quality {
                if quality > 9 {
                    return Err(invalid("JPEG quality must be between 0 and 9"));
                }
                formats.push(-32 + i32::from(quality));
            }
        }
        let count = (formats.len() as u16).to_be_bytes();
        let mut encodings = vec![2, 0, count[0], count[1]];
        for id in formats {
            encodings.extend(id.to_be_bytes());
        }
        stream.get_mut().write_all(&encodings)?;

        Ok(Self {
            input: InputSender(Arc::new(Mutex::new(stream.get_ref().try_clone()?))),
            stream,
            decoder: Decoder::default(),
            width,
            height,
            name,
            pixels: vec![0; area],
            counts: [0; 6],
            encoding: "—",
            cursor: None,
            requested: false,
        })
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
    pub fn cursor(&self) -> Option<Arc<CursorShape>> {
        self.cursor.clone()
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
        self.requested = true;
        Ok(())
    }

    pub fn update(&mut self, incremental: bool) -> io::Result<&[u32]> {
        let mut incremental = incremental;
        if !incremental || !self.requested {
            self.request(incremental)?;
        }
        loop {
            self.socket()
                .set_read_timeout(if incremental { None } else { Some(IO_TIMEOUT) })?;
            match read_array::<1>(&mut self.stream)?[0] {
                0 => {
                    self.requested = false;
                    self.socket().set_read_timeout(Some(IO_TIMEOUT))?;
                    // Ask for the next incremental update before decoding this one, so the
                    // server captures and encodes the next frame while this one is decoded
                    // and presented. Only one request is ever outstanding.
                    if incremental {
                        self.request(true)?;
                    }
                    let (resized, received_pixels) = self.read_framebuffer()?;
                    if resized || (!incremental && !received_pixels) {
                        incremental = false;
                        self.request(false)?;
                        continue;
                    }
                    return Ok(&self.pixels);
                }
                2 => (), // Bell.
                3 => {
                    self.socket().set_read_timeout(Some(IO_TIMEOUT))?;
                    read_array::<3>(&mut self.stream)?;
                    read_text(&mut self.stream)?;
                }
                kind => return Err(invalid(format!("unsupported RFB server message: {kind}"))),
            }
        }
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
                _ => self.encoding,
            };
            match encoding {
                LAST_RECT => return Ok((resized, received_pixels)),
                CURSOR => self.cursor = Some(Arc::new(read_cursor(&mut self.stream, rect)?)),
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
                        resized = true;
                    }
                }
                _ => {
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
}

impl CountingSocket {
    fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            socket: self.socket.try_clone()?,
            traffic: self.traffic.clone(),
        })
    }
}

impl Read for CountingSocket {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let count = self.socket.read(data)?;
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
