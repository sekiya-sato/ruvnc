use super::*;

impl Decoder {
    pub fn zrle(
        &mut self,
        input: &mut impl Read,
        rect: Rect,
        stride: usize,
        pixels: &mut [u32],
    ) -> io::Result<()> {
        let length = read_u32(input)? as usize;
        let tiles = usize::from(rect.width).div_ceil(64) * usize::from(rect.height).div_ceil(64);
        let limit = rect.area() * 5 + tiles * 382;
        read_payload(input, length, limit + limit / 8 + 128, &mut self.payload)?;
        let mut decoded = inflate(&mut self.zrle, &self.payload, limit, &mut self.decoded)?;
        let mut scratch = [0_u32; 4096];
        for tile in rect.tiles(64, 64) {
            let block = &mut scratch[..tile.area()];
            decode_tile(&mut decoded, tile.width as usize, block)?;
            for (target, source) in tile
                .rows_mut(stride, pixels)
                .zip(block.chunks_exact(tile.width as usize))
            {
                target.copy_from_slice(source);
            }
        }
        if !decoded.is_empty() {
            return Err(invalid("extra ZRLE tile bytes"));
        }
        Ok(())
    }
}

#[cfg(feature = "server")]
impl Encoder {
    pub fn write_zrle(
        &mut self,
        out: &mut impl Write,
        format: PixelFormat,
        rect: Rect,
        stride: usize,
        pixels: &[u32],
    ) -> io::Result<()> {
        self.plain.clear();
        for tile in rect.tiles(64, 64) {
            let first = tile.rows(stride, pixels).next().unwrap()[0];
            let solid = tile
                .rows(stride, pixels)
                .all(|row| row.iter().all(|&p| p == first));
            if solid {
                self.plain.push(1);
                format.write_zrle_pixel(first, &mut self.plain);
            } else {
                self.plain.push(0);
                for row in tile.rows(stride, pixels) {
                    for &pixel in row {
                        format.write_zrle_pixel(pixel, &mut self.plain);
                    }
                }
            }
        }
        deflate(&mut self.zrle, &self.plain, &mut self.compressed)?;
        out.write_all(&(self.compressed.len() as u32).to_be_bytes())?;
        out.write_all(&self.compressed)
    }
}

fn decode_tile(input: &mut impl Read, width: usize, pixels: &mut [u32]) -> io::Result<()> {
    let mode = read_array::<1>(input)?[0];
    let palette_size = usize::from(mode & 127);
    let mut palette = [0; 127];
    if matches!(mode, 17..=127 | 129) {
        return Err(invalid("invalid ZRLE tile mode"));
    }
    for color in &mut palette[..palette_size] {
        *color = bgr24(read_array(input)?);
    }
    match mode {
        0 => {
            for pixel in pixels {
                *pixel = bgr24(read_array(input)?);
            }
        }
        1 => pixels.fill(palette[0]),
        2..=16 => {
            let bits = match palette_size {
                2 => 1,
                3..=4 => 2,
                _ => 4,
            };
            for row in pixels.chunks_exact_mut(width) {
                for group in row.chunks_mut(8 / bits) {
                    let byte = read_array::<1>(input)?[0];
                    for (i, pixel) in group.iter_mut().enumerate() {
                        let index = (byte >> (8 - (i + 1) * bits)) & ((1 << bits) - 1);
                        *pixel = palette[..palette_size]
                            .get(index as usize)
                            .copied()
                            .ok_or_else(|| invalid("invalid ZRLE palette index"))?;
                    }
                }
            }
        }
        _ => {
            let mut offset = 0;
            while offset < pixels.len() {
                let (color, run) = if mode == 128 {
                    (bgr24(read_array(input)?), true)
                } else {
                    let index = read_array::<1>(input)?[0];
                    let color = palette[..palette_size]
                        .get(usize::from(index & 127))
                        .copied()
                        .ok_or_else(|| invalid("invalid ZRLE palette index"))?;
                    (color, index & 128 != 0)
                };
                let remaining = pixels.len() - offset;
                let mut length = 1;
                if run {
                    loop {
                        let byte = read_array::<1>(input)?[0];
                        length += usize::from(byte);
                        if length > remaining {
                            return Err(invalid("ZRLE run overruns its tile"));
                        }
                        if byte != 255 {
                            break;
                        }
                    }
                }
                pixels[offset..offset + length].fill(color);
                offset += length;
            }
        }
    }
    Ok(())
}
