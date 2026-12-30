mod tight;
#[cfg(feature = "server")]
use tight::Palette;
mod zrle;

#[cfg(feature = "server")]
use flate2::{Compress, FlushCompress};
use flate2::{Decompress, FlushDecompress, Status};
#[cfg(feature = "server")]
use std::io::Write;
use std::io::{self, Read};

#[cfg(feature = "server")]
use crate::PixelFormat;
use crate::{Rect, invalid, read_array, read_u32};

pub const RAW: i32 = 0;
pub const COPY_RECT: i32 = 1;
pub const TIGHT: i32 = 7;
pub const ZRLE: i32 = 16;
pub const CURSOR: i32 = -239;
pub const DESKTOP_SIZE: i32 = -223;
pub const EXTENDED_DESKTOP_SIZE: i32 = -308;
pub const LAST_RECT: i32 = -224;
// ruVNC pseudo-encoding with a fixed ASCII yy/mm/dd HH:mm payload.
pub const BUILD_TIME: i32 = 0xC072_7556_u32 as i32;
pub const BUILD_TIME_LEN: usize = 14;
pub const OPEN_H264: i32 = 50;
// Opt-in for ruVNC's single, full-screen H.264 context and GPU-side presentation.
pub const GPU_VIDEO: i32 = 0xC072_4750_u32 as i32;
pub const GPU_REQUEST_WINDOW: i32 = 0xC072_4751_u32 as i32;
pub const GPU_REQUEST_WINDOW_ACK: u32 = 1 << 31;
pub const GPU_MAX_REQUESTS: u8 = 2;
/// 画面の要求をまとめず、1 件に 1 回ずつ応える ruVNC の拡張。対応するサーバーは、大きさ 0 の同じ番号の
/// 矩形を 1 回返す。それまでは、まとめられて応答が減ることがあるので 1 件ずつ要求する。
pub const REQUEST_WINDOW: i32 = 0xC072_5257_u32 as i32;
pub const MAX_VIDEO_PAYLOAD: usize = 16 * 1024 * 1024;

pub struct Decoder {
    zrle: Decompress,
    tight: [Decompress; 4],
    payload: Vec<u8>,
    decoded: Vec<u8>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            zrle: Decompress::new(true),
            tight: std::array::from_fn(|_| Decompress::new(true)),
            payload: Vec::new(),
            decoded: Vec::new(),
        }
    }
}

impl Decoder {
    pub fn rectangle(
        &mut self,
        input: &mut impl Read,
        encoding: i32,
        rect: Rect,
        width: usize,
        height: usize,
        pixels: &mut [u32],
    ) -> io::Result<()> {
        match encoding {
            RAW => {
                self.payload.resize(usize::from(rect.width) * 4, 0);
                for row in rect.rows_mut(width, pixels) {
                    input.read_exact(&mut self.payload)?;
                    for (pixel, bytes) in row.iter_mut().zip(self.payload.as_chunks::<4>().0) {
                        *pixel = u32::from_le_bytes(*bytes) & 0xffffff;
                    }
                }
                Ok(())
            }
            COPY_RECT => {
                let source = Rect {
                    x: u16::from_be_bytes(read_array(input)?),
                    y: u16::from_be_bytes(read_array(input)?),
                    ..rect
                };
                if !source.fits(width as u16, height as u16) {
                    return Err(invalid("CopyRect source is outside the framebuffer"));
                }
                let count = usize::from(rect.width);
                let h = usize::from(rect.height);
                for i in 0..h {
                    let row = if rect.y > source.y { h - i - 1 } else { i };
                    let from = (usize::from(source.y) + row) * width + usize::from(source.x);
                    let to = (usize::from(rect.y) + row) * width + usize::from(rect.x);
                    pixels.copy_within(from..from + count, to);
                }
                Ok(())
            }
            TIGHT => self.tight(input, rect, width, pixels),
            ZRLE => self.zrle(input, rect, width, pixels),
            _ => Err(invalid(format!(
                "unsupported RFB rectangle encoding {encoding}"
            ))),
        }
    }
}

#[cfg(feature = "server")]
#[derive(Clone, Copy)]
pub struct EncodeOptions {
    pub encoding: i32,
    pub quality: Option<u8>,
    pub format: PixelFormat,
}

#[cfg(feature = "server")]
pub struct Encoder {
    zrle: Compress,
    /// Tight zlib streams 0 (full color), 1 (two-color bitmaps) and 2 (palette indices), so
    /// that each keeps a dictionary of its own kind of data, as TightVNC and TigerVNC do.
    tight: [Compress; 3],
    palette: Palette,
    plain: Vec<u8>,
    compressed: Vec<u8>,
}

#[cfg(feature = "server")]
impl Default for Encoder {
    fn default() -> Self {
        Self {
            zrle: Compress::new(flate2::Compression::fast(), true),
            tight: std::array::from_fn(|_| Compress::new(flate2::Compression::fast(), true)),
            palette: Palette::default(),
            plain: Vec::new(),
            compressed: Vec::new(),
        }
    }
}

#[cfg(feature = "server")]
impl Encoder {
    pub fn rectangle(
        &mut self,
        out: &mut impl Write,
        options: EncodeOptions,
        rect: Rect,
        width: usize,
        pixels: &[u32],
    ) -> io::Result<()> {
        let EncodeOptions {
            encoding,
            quality,
            format,
        } = options;
        out.write_all(&rect.encode())?;
        out.write_all(&encoding.to_be_bytes())?;
        match encoding {
            RAW => {
                for row in rect.rows(width, pixels) {
                    self.plain.clear();
                    format.write_row(row, &mut self.plain);
                    out.write_all(&self.plain)?;
                }
                Ok(())
            }
            TIGHT => self.write_tight(out, quality, format, rect, width, pixels),
            ZRLE => self.write_zrle(out, format, rect, width, pixels),
            _ => Err(invalid("internal unsupported encoder")),
        }
    }
}

fn read_payload(
    input: &mut impl Read,
    length: usize,
    limit: usize,
    payload: &mut Vec<u8>,
) -> io::Result<()> {
    if length == 0 || length > limit {
        return Err(invalid("invalid RFB compressed payload length"));
    }
    payload.resize(length, 0);
    input.read_exact(payload)
}

fn inflate<'a>(
    stream: &mut Decompress,
    compressed: &[u8],
    limit: usize,
    decoded: &'a mut Vec<u8>,
) -> io::Result<&'a [u8]> {
    // Reserve a sentinel byte so the decompressor can consume a sync marker even when
    // the payload has exactly the expected uncompressed length.
    decoded.resize(limit + 1, 0);
    let (input, output) = (stream.total_in(), stream.total_out());
    let status = stream
        .decompress(compressed, decoded, FlushDecompress::Sync)
        .map_err(invalid_error)?;
    let produced = (stream.total_out() - output) as usize;
    if stream.total_in() - input != compressed.len() as u64 || produced > limit {
        return Err(invalid("invalid RFB decompressed size"));
    }
    if status == Status::StreamEnd {
        stream.reset(true);
    }
    Ok(&decoded[..produced])
}

#[cfg(feature = "server")]
fn deflate(stream: &mut Compress, input: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
    output.clear();
    output.reserve(input.len() + input.len() / 8 + 128);
    let before = stream.total_in();
    stream
        .compress_vec(input, output, FlushCompress::Sync)
        .map_err(invalid_error)?;
    if stream.total_in() - before != input.len() as u64 {
        return Err(invalid("compression output exceeded its capacity"));
    }
    Ok(())
}

fn invalid_error(error: impl std::fmt::Display) -> io::Error {
    invalid(error.to_string())
}

fn rgb24(bytes: [u8; 3]) -> u32 {
    u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
}

fn bgr24(bytes: [u8; 3]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0])
}

fn read_compact_length(input: &mut impl Read) -> io::Result<usize> {
    let first = read_array::<1>(input)?[0];
    let mut result = usize::from(first & 127);
    if first & 128 != 0 {
        let second = read_array::<1>(input)?[0];
        result |= usize::from(second & 127) << 7;
        if second & 128 != 0 {
            result |= usize::from(read_array::<1>(input)?[0]) << 14;
        }
    }
    Ok(result)
}

#[cfg(feature = "server")]
fn write_compact_length(out: &mut impl Write, length: usize) -> io::Result<()> {
    if length > 0x3f_ffff {
        return Err(invalid("Tight rectangle exceeded its wire length"));
    }
    if length < 128 {
        out.write_all(&[length as u8])
    } else if length < 16384 {
        out.write_all(&[(length as u8 & 127) | 128, (length >> 7) as u8])
    } else {
        out.write_all(&[
            (length as u8 & 127) | 128,
            ((length >> 7) as u8 & 127) | 128,
            (length >> 14) as u8,
        ])
    }
}
