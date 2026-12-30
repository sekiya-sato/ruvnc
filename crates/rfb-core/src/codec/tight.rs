use super::*;
#[cfg(not(target_arch = "wasm32"))]
use zune_jpeg::JpegDecoder;
#[cfg(not(target_arch = "wasm32"))]
use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};

impl Decoder {
    pub fn tight(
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
                return decode_jpeg(&self.payload, rect, stride, pixels, &mut self.decoded);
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

/// Tight の JPEG を展開して画面へ書く。`buffer` は次の矩形でも使い回す。
#[cfg(not(target_arch = "wasm32"))]
fn decode_jpeg(
    data: &[u8],
    rect: Rect,
    stride: usize,
    pixels: &mut [u32],
    buffer: &mut Vec<u8>,
) -> io::Result<()> {
    // 途中で切れた JPEG は、欠けた部分を灰色で補わずにエラーにする。
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(usize::from(rect.width))
        .set_max_height(usize::from(rect.height))
        .jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut jpeg = JpegDecoder::new_with_options(ZCursor::new(data), options);
    jpeg.decode_headers().map_err(invalid_error)?;
    let info = jpeg
        .info()
        .ok_or_else(|| invalid("missing Tight JPEG dimensions"))?;
    if (info.width, info.height) != (rect.width, rect.height) {
        return Err(invalid("Tight JPEG dimensions do not match its rectangle"));
    }
    let gray = match jpeg.input_colorspace() {
        Some(ColorSpace::Luma) => true,
        Some(ColorSpace::YCbCr | ColorSpace::RGB) => false,
        _ => return Err(invalid("unsupported Tight JPEG color format")),
    };
    if gray {
        jpeg.set_options(options.jpeg_set_out_colorspace(ColorSpace::Luma));
    }
    let size = rect.area() * if gray { 1 } else { 4 };
    if jpeg.output_buffer_size() != Some(size) {
        return Err(invalid("unexpected Tight JPEG output size"));
    }
    buffer.resize(size, 0);
    jpeg.decode_into(buffer).map_err(invalid_error)?;
    if gray {
        for (pixel, &sample) in rect.rows_mut(stride, pixels).flatten().zip(&*buffer) {
            *pixel = rgb24([sample; 3]);
        }
    } else {
        for (target, row) in rect
            .rows_mut(stride, pixels)
            .zip(buffer.chunks_exact(usize::from(rect.width) * 4))
        {
            for (pixel, bytes) in target.iter_mut().zip(row.as_chunks::<4>().0) {
                *pixel = u32::from_le_bytes(*bytes) & 0xff_ffff;
            }
        }
    }
    Ok(())
}

/// Tight の JPEG を展開して画面へ書く (Web クライアント用)。
#[cfg(target_arch = "wasm32")]
fn decode_jpeg(
    data: &[u8],
    rect: Rect,
    stride: usize,
    pixels: &mut [u32],
    _buffer: &mut Vec<u8>,
) -> io::Result<()> {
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

#[cfg(feature = "server")]
impl Encoder {
    pub fn write_tight(
        &mut self,
        out: &mut impl Write,
        quality: Option<u8>,
        format: PixelFormat,
        rect: Rect,
        stride: usize,
        pixels: &[u32],
    ) -> io::Result<()> {
        let colors = self.palette.build(rect, stride, pixels, PALETTE_MAX);
        if colors == 1 {
            out.write_all(&[0x80])?;
            self.plain.clear();
            format.write_tight_pixel(self.palette.colors[0], &mut self.plain);
            return out.write_all(&self.plain);
        }
        if let Some(quality) = quality.filter(|_| {
            format.tight_rgb24() && rect.area() >= JPEG_MIN_AREA && colors > PALETTE_MAX
        }) {
            self.plain.clear();
            for row in rect.rows(stride, pixels) {
                for &value in row {
                    format.write_tight_pixel(value, &mut self.plain);
                }
            }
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
        self.plain.clear();
        let stream = if colors <= PALETTE_MAX {
            // Palette filter: text and flat UI shrink to one bit or one byte per pixel before
            // zlib, instead of three bytes (TightVNC, TigerVNC and UltraVNC all do this).
            out.write_all(&[if colors == 2 { 0x50 } else { 0x60 }, 1, (colors - 1) as u8])?;
            for &color in &self.palette.colors {
                format.write_tight_pixel(color, &mut self.plain);
            }
            out.write_all(&self.plain)?;
            self.plain.clear();
            if colors == 2 {
                let one = self.palette.colors[1];
                for row in rect.rows(stride, pixels) {
                    for group in row.chunks(8) {
                        let bits = group.iter().enumerate().fold(0_u8, |bits, (i, &value)| {
                            bits | (u8::from(value == one) << (7 - i))
                        });
                        self.plain.push(bits);
                    }
                }
                1
            } else {
                for row in rect.rows(stride, pixels) {
                    self.plain
                        .extend(row.iter().map(|&value| self.palette.index(value)));
                }
                2
            }
        } else {
            out.write_all(&[0])?;
            for row in rect.rows(stride, pixels) {
                for &value in row {
                    format.write_tight_pixel(value, &mut self.plain);
                }
            }
            0
        };
        if self.plain.len() < 12 {
            return out.write_all(&self.plain);
        }
        deflate(&mut self.tight[stream], &self.plain, &mut self.compressed)?;
        write_compact_length(out, self.compressed.len())?;
        out.write_all(&self.compressed)
    }
}

#[cfg(feature = "server")]
/// Smaller areas stay lossless. A 64x64 area of video costs several kilobytes through zlib
/// but well under one as JPEG, headers included.
const JPEG_MIN_AREA: usize = 4_096;

#[cfg(feature = "server")]
/// Rectangles with at most this many colors send palette indices instead of RGB, and only
/// rectangles with more go out as JPEG. Text and flat UI then stay lossless: anti-aliased
/// text has a few dozen colors, which the UltraVNC limit of 24 (palMaxColorsWithJPEG) sent
/// as blurred JPEG that was also larger. TigerVNC uses the same 256 limit. Exact colors are
/// counted: coarse color buckets miss soft video such as pastel animation.
const PALETTE_MAX: usize = 256;

#[cfg(feature = "server")]
/// The distinct colors of a rectangle, up to a limit, with a small open-addressing hash.
pub struct Palette {
    colors: Vec<u32>,
    /// Color and palette index + 1 (0 = empty).
    slots: Box<[(u32, u16); PALETTE_SLOTS]>,
    /// The occupied slots, to empty them for the next rectangle.
    used: Vec<usize>,
}

#[cfg(feature = "server")]
const PALETTE_SLOTS: usize = 1024;

#[cfg(feature = "server")]
impl Default for Palette {
    fn default() -> Self {
        Self {
            colors: Vec::with_capacity(PALETTE_MAX + 1),
            slots: Box::new([(0, 0); PALETTE_SLOTS]),
            used: Vec::with_capacity(PALETTE_MAX + 1),
        }
    }
}

#[cfg(feature = "server")]
impl Palette {
    fn slot(&self, color: u32) -> usize {
        let mut slot = (color.wrapping_mul(2_654_435_761) >> 22) as usize;
        loop {
            let (key, index) = self.slots[slot];
            if index == 0 || key == color {
                return slot;
            }
            slot = (slot + 1) % PALETTE_SLOTS;
        }
    }

    /// Collects the colors of `rect` and returns their count, or `limit + 1` as soon as
    /// there are more than `limit`.
    fn build(&mut self, rect: Rect, stride: usize, pixels: &[u32], limit: usize) -> usize {
        for slot in self.used.drain(..) {
            self.slots[slot].1 = 0;
        }
        self.colors.clear();
        let mut last = None;
        for row in rect.rows(stride, pixels) {
            for &color in row {
                if last == Some(color) {
                    continue;
                }
                last = Some(color);
                let slot = self.slot(color);
                if self.slots[slot].1 == 0 {
                    if self.colors.len() == limit {
                        return limit + 1;
                    }
                    self.colors.push(color);
                    self.slots[slot] = (color, self.colors.len() as u16);
                    self.used.push(slot);
                }
            }
        }
        self.colors.len()
    }

    fn index(&self, color: u32) -> u8 {
        (self.slots[self.slot(color)].1 - 1) as u8
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;

    fn count(rgb: &[u32]) -> usize {
        let rect = Rect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        };
        Palette::default().build(rect, 64, rgb, PALETTE_MAX)
    }

    /// 新しい展開の結果を、以前から使っている jpeg-decoder と画素ごとに比べる。
    #[test]
    fn jpeg_matches_the_reference_decoder() {
        use jpeg_encoder::{ColorType, SamplingFactor};
        // 端数のある大きさも、サーバーが送るタイルと同じく混ぜる。
        for (width, height) in [(256, 64), (257, 65), (86, 64), (511, 127), (1, 1), (17, 3)] {
            let count = usize::from(width) * usize::from(height);
            let rgb: Vec<u8> = (0..count)
                .flat_map(|i| {
                    let (x, y) = (i % usize::from(width), i / usize::from(width));
                    [(x * 2) as u8, (y * 3) as u8, (x + y) as u8]
                })
                .collect();
            let gray: Vec<u8> = (0..count).map(|i| (i / 3) as u8).collect();
            for (data, color) in [(&rgb, ColorType::Rgb), (&gray, ColorType::Luma)] {
                for sampling in [
                    SamplingFactor::F_1_1,
                    SamplingFactor::F_2_1,
                    SamplingFactor::F_2_2,
                ] {
                    let mut wire = Vec::new();
                    let mut encoder = jpeg_encoder::Encoder::new(&mut wire, 78);
                    encoder.set_sampling_factor(sampling);
                    encoder.encode(data, width, height, color).unwrap();
                    let expected = jpeg_decoder::Decoder::new(wire.as_slice())
                        .decode()
                        .unwrap();
                    let rect = Rect {
                        x: 2,
                        y: 1,
                        width,
                        height,
                    };
                    let stride = usize::from(width) + 3;
                    let mut screen = vec![0x0012_3456; stride * (usize::from(height) + 2)];
                    decode_jpeg(&wire, rect, stride, &mut screen, &mut Vec::new()).unwrap();
                    let mut worst = 0;
                    let shown = rect.rows(stride, &screen).flatten();
                    for (i, pixel) in shown.enumerate() {
                        let [zero, shown @ ..] = pixel.to_be_bytes();
                        assert_eq!(zero, 0);
                        for (k, sample) in shown.into_iter().enumerate() {
                            let wanted = match color {
                                ColorType::Luma => expected[i],
                                _ => expected[i * 3 + k],
                            };
                            worst = worst.max(sample.abs_diff(wanted));
                        }
                    }
                    assert!(worst <= 8, "{width}x{height} {sampling:?}: {worst}");
                    let outside = screen.iter().filter(|&&p| p == 0x0012_3456).count();
                    assert!(outside >= screen.len() - count, "矩形の外を書き換えた");
                    // 途中で切れたデータは、以前と同じくエラーになる。
                    if count > 4096 {
                        let cut = &wire[..wire.len() / 2];
                        assert!(
                            jpeg_decoder::Decoder::new(cut).decode().is_err(),
                            "以前の復号"
                        );
                        assert!(
                            decode_jpeg(cut, rect, stride, &mut screen, &mut Vec::new()).is_err()
                        );
                    }
                    // 矩形と大きさの違う JPEG は受け付けない。
                    let other = Rect {
                        width: width + 1,
                        ..rect
                    };
                    assert!(
                        decode_jpeg(&wire, other, stride, &mut screen, &mut Vec::new()).is_err()
                    );
                }
            }
        }
    }

    #[test]
    fn soft_video_counts_as_photo_and_flat_areas_do_not() {
        // A pastel gradient stays inside a few coarse color buckets but has many colors.
        let pastel: Vec<u32> = (0..4096_u32)
            .map(|i| rgb24([240, 200 + (i % 40) as u8, 216 + (i / 128) as u8]))
            .collect();
        assert!(count(&pastel) > PALETTE_MAX);
        let few: Vec<u32> = (0..4096_u32).map(|i| i % PALETTE_MAX as u32).collect();
        assert_eq!(count(&few), PALETTE_MAX);
        let more: Vec<u32> = (0..4096_u32)
            .map(|i| i % (PALETTE_MAX as u32 + 1))
            .collect();
        assert!(count(&more) > PALETTE_MAX);
    }
}
