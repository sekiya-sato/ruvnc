mod auth;
mod client;
mod clipboard;
mod codec;
mod desktops;
mod pixel;
mod server;
mod shared;
pub use shared::{MAX_CONNECTIONS, SharedDesktop};

pub use auth::Password;
pub use client::{
    Client, ClientOptions, ClipboardLink, CursorShape, Encoding, MAX_CURSOR_SIDE, Traffic,
};
pub use clipboard::{ClipboardAccess, LocalClipboard, MAX_CLIPBOARD};
pub use desktops::{MAX_DESKTOPS, VirtualDesktops};
pub(crate) use server::serve_initialized;
pub use server::{Damage, Desktop, MoveRect, serve, serve_test_screen, test_desktop};

use pixel::PixelFormat;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_SIDE: u16 = 8192;
const MAX_PIXELS: usize = 33_177_600;
const MAX_TEXT: usize = 64 * 1024;
const MAX_RECTANGLES: u16 = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Version {
    V33,
    V37,
    V38,
}

impl Version {
    fn read(stream: &mut impl Read) -> io::Result<Self> {
        match &read_array::<12>(stream)? {
            b"RFB 003.003\n" => Ok(Self::V33),
            b"RFB 003.007\n" => Ok(Self::V37),
            b"RFB 003.008\n" => Ok(Self::V38),
            _ => Err(invalid("unsupported RFB version")),
        }
    }

    fn write(self, stream: &mut impl Write) -> io::Result<()> {
        stream.write_all(match self {
            Self::V33 => b"RFB 003.003\n",
            Self::V37 => b"RFB 003.007\n",
            Self::V38 => b"RFB 003.008\n",
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    fn decode(bytes: [u8; 8]) -> Self {
        Self {
            x: u16::from_be_bytes([bytes[0], bytes[1]]),
            y: u16::from_be_bytes([bytes[2], bytes[3]]),
            width: u16::from_be_bytes([bytes[4], bytes[5]]),
            height: u16::from_be_bytes([bytes[6], bytes[7]]),
        }
    }

    fn encode(self) -> [u8; 8] {
        let [x, y, width, height] = [self.x, self.y, self.width, self.height].map(u16::to_be_bytes);
        [
            x[0], x[1], y[0], y[1], width[0], width[1], height[0], height[1],
        ]
    }

    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }

    pub fn area(self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }
    fn tiles(self, w: u16, h: u16) -> impl Iterator<Item = Self> {
        (0..self.height)
            .step_by(usize::from(h))
            .flat_map(move |dy| {
                (0..self.width).step_by(usize::from(w)).map(move |dx| Self {
                    x: self.x + dx,
                    y: self.y + dy,
                    width: w.min(self.width - dx),
                    height: h.min(self.height - dy),
                })
            })
    }
    /// Tiles of about `w` x `h` that share out the remainder instead of leaving a narrow
    /// strip at the right or bottom edge: a strip of video would miss the JPEG threshold and
    /// go out losslessly. Each tile stays under 2w x 2h.
    fn even_tiles(self, w: u16, h: u16) -> impl Iterator<Item = Self> {
        let split = |length: u16, size: u16| {
            let count = u32::from((length / size).max(1));
            move |index: u32| {
                let at = |i: u32| (u32::from(length) * i / count) as u16;
                (at(index), at(index + 1) - at(index))
            }
        };
        let (columns, rows) = (
            u32::from((self.width / w).max(1)),
            u32::from((self.height / h).max(1)) * u32::from(self.area() > 0),
        );
        let (column, row) = (split(self.width, w), split(self.height, h));
        (0..rows).flat_map(move |r| {
            let (dy, height) = row(r);
            (0..columns).map(move |c| {
                let (dx, width) = column(c);
                Self {
                    x: self.x + dx,
                    y: self.y + dy,
                    width,
                    height,
                }
            })
        })
    }
    pub(super) fn rows(self, stride: usize, pixels: &[u32]) -> impl Iterator<Item = &[u32]> {
        let start = usize::from(self.y) * stride;
        let end = start + usize::from(self.height) * stride;
        let x = usize::from(self.x);
        pixels[start..end]
            .chunks_exact(stride)
            .map(move |row| &row[x..x + usize::from(self.width)])
    }
    pub(super) fn rows_mut(
        self,
        stride: usize,
        pixels: &mut [u32],
    ) -> impl Iterator<Item = &mut [u32]> {
        let start = usize::from(self.y) * stride;
        let end = start + usize::from(self.height) * stride;
        let x = usize::from(self.x);
        pixels[start..end]
            .chunks_exact_mut(stride)
            .map(move |row| &mut row[x..x + usize::from(self.width)])
    }

    fn fits(self, width: u16, height: u16) -> bool {
        self.width != 0
            && self.height != 0
            && u32::from(self.x) + u32::from(self.width) <= u32::from(width)
            && u32::from(self.y) + u32::from(self.height) <= u32::from(height)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input {
    Key { keysym: u32, down: bool },
    Pointer { x: u16, y: u16, buttons: u8 },
}

#[derive(Clone)]
pub struct InputSender(Arc<Mutex<client::CountingSocket>>);

impl InputSender {
    pub fn send(&self, event: Input) -> io::Result<()> {
        match event {
            Input::Key { keysym, down } => {
                let mut message = [4, u8::from(down), 0, 0, 0, 0, 0, 0];
                message[4..].copy_from_slice(&keysym.to_be_bytes());
                self.write(&message)
            }
            Input::Pointer { x, y, buttons } => {
                let [xh, xl] = x.to_be_bytes();
                let [yh, yl] = y.to_be_bytes();
                self.write(&[5, buttons, xh, xl, yh, yl])
            }
        }
    }

    /// 画面全体を差分ではなく送るようサーバーへ求める (非差分の FramebufferUpdateRequest)。
    /// サーバーは未処理の要求とまとめて応えるため、画面更新の読み取り側と並行して送ってよい。
    pub fn request_full_update(&self, width: u16, height: u16) -> io::Result<()> {
        let [wh, wl] = width.to_be_bytes();
        let [hh, hl] = height.to_be_bytes();
        self.write(&[3, 0, 0, 0, 0, 0, wh, wl, hh, hl])
    }

    fn write(&self, message: &[u8]) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("RFB writer unavailable"))?
            .write_all(message)
    }
}

pub fn framebuffer_area(width: u16, height: u16) -> io::Result<usize> {
    let area = usize::from(width) * usize::from(height);
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE || area > MAX_PIXELS {
        return Err(invalid("unsupported framebuffer dimensions"));
    }
    Ok(area)
}

/// Idle time before TCP keepalive probes start, and the time between probes (UltraVNC uses
/// the same values). Without them a half-open connection, such as after a Wi-Fi drop, holds a
/// connection slot and the input control as long as the screen stays still.
const KEEPALIVE_TIME: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// Detects dead peers on an idle connection with TCP keepalive.
pub(crate) fn enable_keepalive<S>(socket: &S) -> io::Result<()>
where
    for<'s> socket2::SockRef<'s>: From<&'s S>,
{
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_TIME)
        .with_interval(KEEPALIVE_INTERVAL);
    socket2::SockRef::from(socket).set_tcp_keepalive(&keepalive)
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    enable_keepalive(stream)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))
}

fn read_array<const N: usize>(stream: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn read_u32(stream: &mut impl Read) -> io::Result<u32> {
    Ok(u32::from_be_bytes(read_array(stream)?))
}

fn read_text(stream: &mut impl Read) -> io::Result<String> {
    let length = read_u32(stream)? as usize;
    if length > MAX_TEXT {
        return Err(invalid("RFB text exceeds 64 KiB"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests;
