use std::io;

use super::invalid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct PixelFormat {
    bits: u8,
    depth: u8,
    big_endian: bool,
    max: [u16; 3],
    shift: [u8; 3],
}

impl PixelFormat {
    pub const RGB: Self = Self {
        bits: 32,
        depth: 24,
        big_endian: false,
        max: [255; 3],
        shift: [16, 8, 0],
    };

    pub fn bytes(self) -> usize {
        usize::from(self.bits / 8)
    }

    pub fn decode(bytes: [u8; 16]) -> io::Result<Self> {
        let format = Self {
            bits: bytes[0],
            depth: bytes[1],
            big_endian: bytes[2] != 0,
            max: [
                u16::from_be_bytes([bytes[4], bytes[5]]),
                u16::from_be_bytes([bytes[6], bytes[7]]),
                u16::from_be_bytes([bytes[8], bytes[9]]),
            ],
            shift: [bytes[10], bytes[11], bytes[12]],
        };
        if bytes[3] == 0 || !matches!(format.bits, 8 | 16 | 32) || format.depth > format.bits {
            return Err(invalid("unsupported TrueColor pixel format"));
        }
        let mut used = 0_u64;
        for (max, shift) in format.max.into_iter().zip(format.shift) {
            if max == 0 || u32::from(max) & (u32::from(max) + 1) != 0 || shift >= format.bits {
                return Err(invalid("invalid TrueColor component"));
            }
            let mask = u64::from(max) << shift;
            if mask >= (1_u64 << format.bits) || used & mask != 0 {
                return Err(invalid("invalid TrueColor component mask"));
            }
            used |= mask;
        }
        if used.count_ones() > u32::from(format.depth) {
            return Err(invalid("invalid TrueColor depth"));
        }
        Ok(format)
    }

    pub fn encode(self) -> [u8; 16] {
        let [r, g, b] = self.max.map(u16::to_be_bytes);
        [
            self.bits,
            self.depth,
            self.big_endian as u8,
            1,
            r[0],
            r[1],
            g[0],
            g[1],
            b[0],
            b[1],
            self.shift[0],
            self.shift[1],
            self.shift[2],
            0,
            0,
            0,
        ]
    }

    pub fn write_rgb(self, rgb: u32, output: &mut Vec<u8>) {
        let mut pixel = 0;
        for (index, rgb_shift) in [16, 8, 0].into_iter().enumerate() {
            let component = (rgb >> rgb_shift) & 255;
            let scaled = (component * u32::from(self.max[index]) + 127) / 255;
            pixel |= scaled << self.shift[index];
        }
        if self.big_endian {
            output.extend_from_slice(&pixel.to_be_bytes()[4 - self.bytes()..]);
        } else {
            output.extend_from_slice(&pixel.to_le_bytes()[..self.bytes()]);
        }
    }

    pub fn write_row(self, pixels: &[u32], output: &mut Vec<u8>) {
        if self == Self::RGB {
            output.extend(pixels.iter().flat_map(|value| value.to_le_bytes()));
        } else {
            for &pixel in pixels {
                self.write_rgb(pixel, output);
            }
        }
    }

    pub fn tight_rgb24(self) -> bool {
        self.bits == 32 && self.depth == 24 && self.max == [255; 3]
    }

    pub fn write_tight_pixel(self, value: u32, output: &mut Vec<u8>) {
        if self.tight_rgb24() {
            output.extend_from_slice(&value.to_be_bytes()[1..]);
        } else {
            self.write_rgb(value, output);
        }
    }

    pub fn write_zrle_pixel(self, value: u32, output: &mut Vec<u8>) {
        if self == Self::RGB {
            output.extend_from_slice(&value.to_le_bytes()[..3]);
            return;
        }
        let start = output.len();
        self.write_rgb(value, output);
        if self.bits == 32 && self.depth <= 24 {
            let mask = self
                .max
                .into_iter()
                .zip(self.shift)
                .fold(0_u32, |mask, (value, shift)| {
                    mask | (u32::from(value) << shift)
                });
            let bytes = &mut output[start..];
            if mask & 0xff00_0000 == 0 {
                if self.big_endian {
                    bytes.copy_within(1..4, 0);
                }
                output.truncate(start + 3);
            } else if mask & 0xff == 0 {
                if !self.big_endian {
                    bytes.copy_within(1..4, 0);
                }
                output.truncate(start + 3);
            }
        }
    }
}
