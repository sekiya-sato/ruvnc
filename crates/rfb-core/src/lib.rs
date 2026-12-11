//! OS・ネットワーク・時刻に依存しない RFB の中核。exe と Web クライアントで共有する。

pub mod auth;
pub mod clipboard;
pub mod codec;
pub mod desktops;
pub mod pace;
pub mod pixel;
pub mod session;

pub use auth::Password;
pub use pixel::PixelFormat;

use std::io::{self, Read, Write};

pub const MAX_SIDE: u16 = 8192;
pub const MAX_PIXELS: usize = 33_177_600;
pub const MAX_TEXT: usize = 64 * 1024;
pub const MAX_RECTANGLES: u16 = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Version {
    V33,
    V37,
    V38,
}

impl Version {
    pub fn read(stream: &mut impl Read) -> io::Result<Self> {
        match &read_array::<12>(stream)? {
            b"RFB 003.003\n" => Ok(Self::V33),
            b"RFB 003.007\n" => Ok(Self::V37),
            b"RFB 003.008\n" => Ok(Self::V38),
            _ => Err(invalid("unsupported RFB version")),
        }
    }

    pub fn write(self, stream: &mut impl Write) -> io::Result<()> {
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
    pub fn decode(bytes: [u8; 8]) -> Self {
        Self {
            x: u16::from_be_bytes([bytes[0], bytes[1]]),
            y: u16::from_be_bytes([bytes[2], bytes[3]]),
            width: u16::from_be_bytes([bytes[4], bytes[5]]),
            height: u16::from_be_bytes([bytes[6], bytes[7]]),
        }
    }

    pub fn encode(self) -> [u8; 8] {
        let [x, y, width, height] = [self.x, self.y, self.width, self.height].map(u16::to_be_bytes);
        [
            x[0], x[1], y[0], y[1], width[0], width[1], height[0], height[1],
        ]
    }

    pub fn union(self, other: Self) -> Self {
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
    pub fn tiles(self, w: u16, h: u16) -> impl Iterator<Item = Self> {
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
    pub fn even_tiles(self, w: u16, h: u16) -> impl Iterator<Item = Self> {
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
    pub fn rows(self, stride: usize, pixels: &[u32]) -> impl Iterator<Item = &[u32]> {
        let start = usize::from(self.y) * stride;
        let end = start + usize::from(self.height) * stride;
        let x = usize::from(self.x);
        pixels[start..end]
            .chunks_exact(stride)
            .map(move |row| &row[x..x + usize::from(self.width)])
    }
    pub fn rows_mut(self, stride: usize, pixels: &mut [u32]) -> impl Iterator<Item = &mut [u32]> {
        let start = usize::from(self.y) * stride;
        let end = start + usize::from(self.height) * stride;
        let x = usize::from(self.x);
        pixels[start..end]
            .chunks_exact_mut(stride)
            .map(move |row| &mut row[x..x + usize::from(self.width)])
    }

    pub fn fits(self, width: u16, height: u16) -> bool {
        self.width != 0
            && self.height != 0
            && u32::from(self.x) + u32::from(self.width) <= u32::from(width)
            && u32::from(self.y) + u32::from(self.height) <= u32::from(height)
    }
}

pub fn framebuffer_area(width: u16, height: u16) -> io::Result<usize> {
    let area = usize::from(width) * usize::from(height);
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE || area > MAX_PIXELS {
        return Err(invalid("unsupported framebuffer dimensions"));
    }
    Ok(area)
}

pub fn read_array<const N: usize>(stream: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn read_u32(stream: &mut impl Read) -> io::Result<u32> {
    Ok(u32::from_be_bytes(read_array(stream)?))
}

pub fn read_text(stream: &mut impl Read) -> io::Result<String> {
    let length = read_u32(stream)? as usize;
    if length > MAX_TEXT {
        return Err(invalid("RFB text exceeds 64 KiB"));
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
