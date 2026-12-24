//! AI に渡す画面の画像。座標の枠、縮小、PNG / JPEG、Base64。

use std::io::{self, Write};

use flate2::{Compression, Crc, write::ZlibEncoder};

/// 画像を読むモデルが縮小せずに扱える大きさ。これを超える画像は受け取り側で縮小され、
/// 画像の上で読み取った座標が合わなくなる。
const MAX_SIDE: f64 = 1568.0;
const MAX_AREA: f64 = 1_150_000.0;
/// PNG がこれより大きければ JPEG にする (写真や動画の画面)。
const MAX_PNG: usize = 1 << 20;
const JPEG_QUALITY: u8 = 80;

/// `width` x `height` を上限に収めた大きさ。全画面ではこれが座標の枠になる。
pub fn fit(width: usize, height: usize) -> (usize, usize) {
    let (w, h) = (width.max(1) as f64, height.max(1) as f64);
    let scale = (MAX_SIDE / w.max(h)).min((MAX_AREA / (w * h)).sqrt()).min(1.0);
    (
        ((w * scale) as usize).max(1),
        ((h * scale) as usize).max(1),
    )
}

/// 枠の座標を接続先の座標にする。枠の画素の中央に当てる。
pub fn to_screen(value: u32, frame: usize, screen: u16) -> u16 {
    let screen = u64::from(screen);
    let position = (u64::from(value) * 2 + 1) * screen / (2 * frame.max(1) as u64);
    position.min(screen.saturating_sub(1)) as u16
}

/// 元の画素の範囲 (x, y, 幅, 高さ)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// `area` を面積平均で `size` に縮小し、RGB で返す。
pub fn scale(pixels: &[u32], stride: usize, area: Area, size: (usize, usize)) -> Vec<u8> {
    let mut out = Vec::with_capacity(size.0 * size.1 * 3);
    if size == (area.width, area.height) {
        for y in area.y..area.y + area.height {
            for pixel in &pixels[y * stride + area.x..][..area.width] {
                out.extend_from_slice(&pixel.to_be_bytes()[1..]);
            }
        }
        return out;
    }
    let columns = spans(area.width, size.0);
    let rows = spans(area.height, size.1);
    // 行を分けて、いくつかのスレッドで縮小する。
    let threads = std::thread::available_parallelism().map_or(1, |count| count.get().min(4));
    out.resize(size.0 * size.1 * 3, 0);
    let share = rows.len().div_ceil(threads);
    std::thread::scope(|scope| {
        for (rows, out) in rows.chunks(share).zip(out.chunks_mut(share * size.0 * 3)) {
            let columns = &columns;
            scope.spawn(move || scale_rows(pixels, stride, area, columns, rows, out));
        }
    });
    out
}

type Span = (usize, Vec<u32>);

fn scale_rows(
    pixels: &[u32],
    stride: usize,
    area: Area,
    columns: &[Span],
    rows: &[Span],
    out: &mut [u8],
) {
    let mut sums = vec![[0_u32; 3]; columns.len()];
    for ((first, weights), out) in rows.iter().zip(out.chunks_exact_mut(columns.len() * 3)) {
        sums.fill([0; 3]);
        for (offset, &row_weight) in weights.iter().enumerate() {
            let row = &pixels[(area.y + first + offset) * stride + area.x..][..area.width];
            for (sum, (start, weights)) in sums.iter_mut().zip(columns) {
                let mut part = [0_u32; 3];
                for (&pixel, &weight) in row[*start..].iter().zip(weights) {
                    part[0] += (pixel >> 16 & 0xff) * weight;
                    part[1] += (pixel >> 8 & 0xff) * weight;
                    part[2] += (pixel & 0xff) * weight;
                }
                for (sum, part) in sum.iter_mut().zip(part) {
                    *sum += part * row_weight;
                }
            }
        }
        for (out, sum) in out.as_chunks_mut::<3>().0.iter_mut().zip(&sums) {
            *out = sum.map(|value| ((value + (1 << 19)) >> 20) as u8);
        }
    }
}

/// 縮小後の各画素に入る元の画素の先頭と重み。重みの合計は 1024。
fn spans(from: usize, to: usize) -> Vec<Span> {
    let ratio = from as f64 / to as f64;
    (0..to)
        .map(|index| {
            let (start, end) = (index as f64 * ratio, (index + 1) as f64 * ratio);
            let first = start as usize;
            let last = (end.ceil() as usize).clamp(first + 1, from);
            let mut weights: Vec<_> = (first..last)
                .map(|source| {
                    let covered = end.min((source + 1) as f64) - start.max(source as f64);
                    (covered.max(0.0) / ratio * 1024.0).round() as i64
                })
                .collect();
            let rest = 1024 - weights.iter().sum::<i64>();
            let largest = (0..weights.len()).max_by_key(|&i| weights[i]).unwrap_or(0);
            weights[largest] += rest;
            (first, weights.into_iter().map(|w| w.max(0) as u32).collect())
        })
        .collect()
}

pub struct Encoded {
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

/// 文字がにじまない PNG にし、大きくなりすぎるなら JPEG にする。
pub fn encode(rgb: &[u8], size: (usize, usize)) -> io::Result<Encoded> {
    let png = png(rgb, size)?;
    if png.len() <= MAX_PNG {
        return Ok(Encoded {
            mime: "image/png",
            bytes: png,
        });
    }
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, JPEG_QUALITY)
        .encode(
            rgb,
            size.0 as u16,
            size.1 as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .map_err(io::Error::other)?;
    Ok(Encoded {
        mime: "image/jpeg",
        bytes,
    })
}

fn png(rgb: &[u8], (width, height): (usize, usize)) -> io::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    let stride = width * 3;
    let mut previous = vec![0; stride];
    let mut line = vec![0; stride + 1];
    for row in rgb.chunks_exact(stride) {
        // Up: 上の行と同じ部分 (画面の余白や枠) が 0 になる。
        line[0] = 2;
        for ((out, &now), &above) in line[1..].iter_mut().zip(row).zip(&previous) {
            *out = now.wrapping_sub(above);
        }
        encoder.write_all(&line)?;
        previous.copy_from_slice(row);
    }
    let data = encoder.finish()?;
    let mut header = Vec::with_capacity(13);
    header.extend((width as u32).to_be_bytes());
    header.extend((height as u32).to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", &header), (b"IDAT", &data), (b"IEND", &Vec::new())] {
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(data);
        let mut crc = Crc::new();
        crc.update(kind);
        crc.update(data);
        out.extend(crc.sum().to_be_bytes());
    }
    Ok(out)
}

pub fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut group = [0; 4];
        group[1..=chunk.len()].copy_from_slice(chunk);
        let group = u32::from_be_bytes(group);
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(
                    TABLE[(group >> (18 - 6 * index) & 63) as usize],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn the_frame_fits_the_limits_and_maps_back() {
        assert_eq!(fit(640, 360), (640, 360));
        let (width, height) = fit(1920, 1080);
        assert!(width * height <= 1_150_000 && width > 1400);
        assert!(fit(5120, 1440).0 <= 1568);
        assert_eq!(to_screen(0, 640, 640), 0);
        assert_eq!(to_screen(639, 640, 640), 639);
        assert_eq!(to_screen(width as u32 - 1, width, 1920), 1919);
        assert_eq!(to_screen(99_999, width, 1920), 1919);
    }

    #[test]
    fn scaling_averages_and_keeps_flat_colors() {
        let pixels = [0x00ff_ffff, 0, 0, 0x00ff_ffff];
        let all = Area {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        assert_eq!(scale(&pixels, 2, all, (1, 1)), [128; 3]);
        let area = Area {
            x: 1,
            y: 0,
            width: 1,
            height: 2,
        };
        assert_eq!(scale(&pixels, 2, area, (1, 2)), [0, 0, 0, 255, 255, 255]);
        let flat = vec![0x0012_34ff; 1920 * 30];
        let all = Area {
            x: 0,
            y: 0,
            width: 1920,
            height: 30,
        };
        assert!(
            scale(&flat, 1920, all, (1429, 22))
                .chunks(3)
                .all(|pixel| pixel == [0x12, 0x34, 0xff])
        );
    }

    #[test]
    fn png_holds_the_pixels() {
        let rgb: Vec<u8> = (0..60).collect();
        let png = encode(&rgb, (5, 4)).unwrap();
        assert_eq!(png.mime, "image/png");
        let bytes = png.bytes;
        assert_eq!(bytes[16..24], [0, 0, 0, 5, 0, 0, 0, 4]);
        let length = u32::from_be_bytes(bytes[33..37].try_into().unwrap()) as usize;
        assert_eq!(&bytes[37..41], b"IDAT");
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&bytes[41..41 + length])
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(raw.len(), 4 * 16);
        assert_eq!(raw[..16], [2, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]);
        assert!(raw[17..32].iter().all(|&byte| byte == 15));
    }

    #[test]
    fn base64_pads_the_last_group() {
        for (bytes, text) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(bytes.as_bytes()), text);
        }
    }

    #[test]
    #[ignore = "timing"]
    fn bench_screenshot() {
        // 文字のような細かい模様と、写真のような模様を半分ずつ。
        for (width, height) in [(1920_usize, 1080_usize), (3840, 2160)] {
            let pixels: Vec<u32> = (0..width * height)
                .map(|i| {
                    let (x, y) = (i % width, i / width);
                    if x < width / 2 {
                        if (x * 7 + y * 13) % 11 < 3 && y % 20 < 12 { 0x0020_2020 } else { 0x00ff_ffff }
                    } else {
                        (x as u32 / 5) << 16 | (y as u32 / 5) << 8 | (x * y) as u32 >> 4 & 0x1f
                    }
                })
                .collect();
            let all = Area { x: 0, y: 0, width, height };
            let size = fit(width, height);
            let mut best = [f64::MAX; 3];
            let mut bytes = 0;
            for _ in 0..10 {
                let started = std::time::Instant::now();
                let rgb = scale(&pixels, width, all, size);
                let scaled = started.elapsed();
                let encoded = encode(&rgb, size).unwrap();
                let done = started.elapsed();
                let text = base64(&encoded.bytes);
                let all = started.elapsed();
                bytes = text.len();
                for (best, time) in best.iter_mut().zip([scaled, done - scaled, all - done]) {
                    *best = best.min(time.as_secs_f64() * 1000.0);
                }
            }
            println!("{width}x{height}: scale {:.1} encode {:.1} base64 {:.1} ms, {bytes} chars", best[0], best[1], best[2]);
        }
    }
}
