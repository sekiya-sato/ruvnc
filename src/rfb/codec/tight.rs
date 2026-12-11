use super::*;

impl Decoder {
    pub(super) fn tight(
        &mut self,
        input: &mut impl Read,
        rect: Rect,
        stride: usize,
        pixels: &mut [u32],
    ) -> io::Result<()> {
        let control = read_array::<1>(input)?[0];
        for (index, stream) in self.tight.iter_mut().enumerate() {
            if control & (1 << index) != 0 {
                stream.reset(true);
            }
        }
        let mode = control >> 4;
        match mode {
            8 => {
                let color = rgb24(read_array(input)?);
                for row in rect.rows_mut(stride, pixels) {
                    row.fill(color);
                }
                return Ok(());
            }
            9 => {
                let length = read_compact_length(input)?;
                read_payload(input, length, 0x3f_ffff, &mut self.payload)?;
                return decode_jpeg(&self.payload, rect, stride, pixels);
            }
            0..=7 => (),
            _ => return Err(invalid("unsupported Tight subencoding")),
        }
        if rect.width > 2048 {
            return Err(invalid("Tight rectangle wider than 2048 pixels"));
        }
        let filter = if mode & 4 != 0 {
            read_array::<1>(input)?[0]
        } else {
            0
        };
        let mut palette = [0; 256];
        let mut colors = 0;
        let expected = match filter {
            0 | 2 => rect.area() * 3,
            1 => {
                colors = usize::from(read_array::<1>(input)?[0]) + 1;
                if colors < 2 {
                    return Err(invalid("invalid Tight palette"));
                }
                for entry in &mut palette[..colors] {
                    *entry = rgb24(read_array(input)?);
                }
                if colors == 2 {
                    usize::from(rect.width).div_ceil(8) * usize::from(rect.height)
                } else {
                    rect.area()
                }
            }
            _ => return Err(invalid("unknown Tight filter")),
        };
        let data = if expected < 12 {
            self.decoded.resize(expected, 0);
            input.read_exact(&mut self.decoded)?;
            self.decoded.as_slice()
        } else {
            let length = read_compact_length(input)?;
            read_payload(
                input,
                length,
                expected + expected / 8 + 128,
                &mut self.payload,
            )?;
            let bytes = inflate(
                &mut self.tight[usize::from(mode & 3)],
                &self.payload,
                expected,
                &mut self.decoded,
            )?;
            if bytes.len() != expected {
                return Err(invalid("Tight payload does not fill its rectangle"));
            }
            bytes
        };
        match filter {
            0 => put_rgb(data, rect, stride, pixels),
            1 => put_palette(data, &palette[..colors], rect, stride, pixels)?,
            2 => put_gradient(data, rect, stride, pixels),
            _ => unreachable!(),
        }
        Ok(())
    }
}

fn put_palette(
    data: &[u8],
    palette: &[u32],
    rect: Rect,
    stride: usize,
    pixels: &mut [u32],
) -> io::Result<()> {
    if palette.len() == 2 {
        let bytes_per_row = usize::from(rect.width).div_ceil(8);
        for (target, row) in rect
            .rows_mut(stride, pixels)
            .zip(data.chunks_exact(bytes_per_row))
        {
            for (i, pixel) in target.iter_mut().enumerate() {
                *pixel = palette[usize::from((row[i / 8] >> (7 - i % 8)) & 1)];
            }
        }
    } else {
        for (target, row) in rect
            .rows_mut(stride, pixels)
            .zip(data.chunks_exact(usize::from(rect.width)))
        {
            for (pixel, &index) in target.iter_mut().zip(row) {
                *pixel = *palette
                    .get(usize::from(index))
                    .ok_or_else(|| invalid("invalid Tight palette index"))?;
            }
        }
    }
    Ok(())
}

fn put_gradient(data: &[u8], rect: Rect, stride: usize, pixels: &mut [u32]) {
    let width = usize::from(rect.width);
    let mut above = vec![[0_u8; 3]; width];
    for (target, data) in rect
        .rows_mut(stride, pixels)
        .zip(data.chunks_exact(width * 3))
    {
        let mut left = [0_u8; 3];
        let mut upper_left = [0_u8; 3];
        for (index, (pixel, residual)) in target.iter_mut().zip(data.as_chunks::<3>().0).enumerate()
        {
            let upper = above[index];
            for k in 0..3 {
                let predicted = (i16::from(left[k]) + i16::from(upper[k])
                    - i16::from(upper_left[k]))
                .clamp(0, 255);
                left[k] = (predicted as u8).wrapping_add(residual[k]);
            }
            upper_left = upper;
            above[index] = left;
            *pixel = rgb24(left);
        }
    }
}

fn put_rgb(data: &[u8], rect: Rect, stride: usize, pixels: &mut [u32]) {
    for (target, row) in rect
        .rows_mut(stride, pixels)
        .zip(data.chunks_exact(rect.width as usize * 3))
    {
        for (pixel, bytes) in target.iter_mut().zip(row.as_chunks::<3>().0) {
            *pixel = rgb24(*bytes);
        }
    }
}

fn decode_jpeg(data: &[u8], rect: Rect, stride: usize, pixels: &mut [u32]) -> io::Result<()> {
    let mut jpeg = jpeg_decoder::Decoder::new(data);
    jpeg.set_max_decoding_buffer_size(rect.area() * 3);
    jpeg.read_info().map_err(invalid_error)?;
    let info = jpeg
        .info()
        .ok_or_else(|| invalid("missing Tight JPEG dimensions"))?;
    if (info.width, info.height) != (rect.width, rect.height) {
        return Err(invalid("Tight JPEG dimensions do not match its rectangle"));
    }
    let data = jpeg.decode().map_err(invalid_error)?;
    match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => put_rgb(&data, rect, stride, pixels),
        jpeg_decoder::PixelFormat::L8 => {
            for (pixel, &sample) in rect.rows_mut(stride, pixels).flatten().zip(&data) {
                *pixel = rgb24([sample; 3]);
            }
        }
        _ => return Err(invalid("unsupported Tight JPEG color format")),
    }
    Ok(())
}

impl Encoder {
    pub(super) fn write_tight(
        &mut self,
        out: &mut impl Write,
        quality: Option<u8>,
        format: PixelFormat,
        rect: Rect,
        stride: usize,
        pixels: &[u32],
    ) -> io::Result<()> {
        let first = rect.rows(stride, pixels).next().unwrap()[0];
        if rect
            .rows(stride, pixels)
            .all(|row| row.iter().all(|&pixel| pixel == first))
        {
            out.write_all(&[0x80])?;
            self.plain.clear();
            format.write_tight_pixel(first, &mut self.plain);
            return out.write_all(&self.plain);
        }
        self.plain.clear();
        for row in rect.rows(stride, pixels) {
            for &value in row {
                format.write_tight_pixel(value, &mut self.plain);
            }
        }
        if let Some(quality) =
            quality.filter(|_| format.tight_rgb24() && rect.area() >= JPEG_MIN_AREA)
            && photo_like(&self.plain)
        {
            self.compressed.clear();
            let mut jpeg = jpeg_encoder::Encoder::new(&mut self.compressed, quality);
            jpeg.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
            jpeg.encode(
                &self.plain,
                rect.width,
                rect.height,
                jpeg_encoder::ColorType::Rgb,
            )
            .map_err(invalid_error)?;
            out.write_all(&[0x90])?;
            write_compact_length(out, self.compressed.len())?;
            return out.write_all(&self.compressed);
        }
        out.write_all(&[0])?;
        if self.plain.len() < 12 {
            return out.write_all(&self.plain);
        }
        deflate(&mut self.tight, &self.plain, &mut self.compressed)?;
        write_compact_length(out, self.compressed.len())?;
        out.write_all(&self.compressed)
    }
}

/// Smaller areas stay lossless. A 64x64 area of video costs several kilobytes through zlib
/// but well under one as JPEG, headers included.
const JPEG_MIN_AREA: usize = 4_096;

/// More distinct colors than this send the rectangle as JPEG, like the UltraVNC server
/// (palMaxColorsWithJPEG at its default Tight level). Fewer colors (text, flat UI) stay
/// lossless, where zlib also compresses them well.
const JPEG_MIN_COLORS: usize = 24;

/// Whether the rectangle has more than JPEG_MIN_COLORS exact colors. Sampling or coarse
/// color buckets miss soft video such as pastel animation: its tiles then went out lossless
/// at several times the JPEG size.
fn photo_like(rgb: &[u8]) -> bool {
    let mut colors = [[0; 3]; JPEG_MIN_COLORS];
    let mut count = 0;
    for sample in rgb.as_chunks::<3>().0 {
        if !colors[..count].contains(sample) {
            if count == JPEG_MIN_COLORS {
                return true;
            }
            colors[count] = *sample;
            count += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_video_counts_as_photo_and_flat_areas_do_not() {
        // A pastel gradient stays inside a few coarse color buckets but has many colors.
        let pastel: Vec<u8> = (0..4096_u32)
            .flat_map(|i| [240, 200 + (i % 40) as u8, 220 + (i / 512) as u8])
            .collect();
        assert!(photo_like(&pastel));
        let few: Vec<u8> = (0..4096_u32)
            .flat_map(|i| [(i % JPEG_MIN_COLORS as u32) as u8, 0, 0])
            .collect();
        assert!(!photo_like(&few));
        let more: Vec<u8> = (0..4096_u32)
            .flat_map(|i| [(i % (JPEG_MIN_COLORS as u32 + 1)) as u8, 0, 0])
            .collect();
        assert!(photo_like(&more));
    }
}
