//! 低速回線向けの再現ベンチ。決まった動きの画面を配信するサーバーと、遅延・FPS・転送量を測る
//! クライアントを 1 つにまとめたもの。scripts/bench.py が擬似 WAN (scripts/wan-relay.py) と
//! 組み合わせて回す。
//!
//!   cargo build --release --example bench
//!   bench server --port 15990 --scene scroll [--image screen_1920x1200.bgra]
//!   bench client 127.0.0.1::15991 --seconds 20 [--lossless | --quality 0-9] [--adaptive-quality]
//!          [--scene NAME] [--image FILE]   (as given to the server)
//!   bench codec [--image FILE] [--quality 0-9]   圧縮と展開だけの 1 画面あたりの時間と量
//!
//! 各フレームの左上 (128x8) に生成時刻 (ミリ秒の下位 32 ビット) を白黒のブロックで書く。
//! クライアントは同じ PC の時計で読み取り、画面が変わってから受け取り終えるまでの時間を求める。
//! `--image` は 32 ビット BGRA の生データで、ファイル名の末尾 `_幅x高さ.bgra` から大きさを読む。
//! 省略時は文字と写真を模した 1920x1080 の合成画像を使う。

use std::io;
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ruvnc::rfb::{
    Client, ClientOptions, Damage, Desktop, Encoding, Input, MoveRect, Password, Rect, serve,
};

const PASSWORD: &[u8] = b"benchpw";
const STAMP_BITS: u16 = 32;
const STAMP_BLOCK: u16 = 4;
const STAMP_WIDTH: u16 = STAMP_BITS * STAMP_BLOCK;
const STAMP_HEIGHT: u16 = STAMP_BLOCK * 2;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("server") => run_server(&args[1..]),
        Some("client") => run_client(&args[1..]),
        Some("codec") => run_codec(&args[1..]),
        _ => Err(invalid(
            "usage: bench server --port N --scene static|typing|scroll|window|video|mixed [--image FILE] \
             | bench client HOST::PORT [--seconds N] [--lossless|--quality N] [--adaptive-quality] \
             | bench codec [--image FILE] [--quality N]",
        )),
    };
    if let Err(error) = result {
        eprintln!("bench: {error}");
        std::process::exit(1);
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

fn now_ms() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u32
}

// ---------------------------------------------------------------- server

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Static,
    Typing,
    Scroll,
    Window,
    Video,
    /// Video in the lower half while text is typed above it. The stamp changes only with the
    /// typing, so the latency is that of the typed text behind the video.
    Mixed,
}

impl Kind {
    fn parse(name: &str) -> io::Result<Self> {
        Ok(match name {
            "static" => Self::Static,
            "typing" => Self::Typing,
            "scroll" => Self::Scroll,
            "window" => Self::Window,
            "video" => Self::Video,
            "mixed" => Self::Mixed,
            _ => return Err(invalid(format!("unknown scene {name}"))),
        })
    }

    /// Frames per second of the scene's own motion.
    fn fps(self) -> u64 {
        match self {
            Self::Static => 1,
            Self::Typing => 10,
            Self::Scroll => 10,
            Self::Window => 20,
            Self::Video | Self::Mixed => 30,
        }
    }
}

fn run_server(args: &[String]) -> io::Result<()> {
    let port: u16 = value(args, "--port")
        .unwrap_or("15990")
        .parse()
        .map_err(|_| invalid("invalid --port"))?;
    let kind = Kind::parse(value(args, "--scene").unwrap_or("static"))?;
    let (width, height, base) = match value(args, "--image") {
        Some(path) => load_image(path)?,
        None => synthetic_image(1920, 1080),
    };
    let password = Password::new(PASSWORD)?;
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    eprintln!("bench server: 127.0.0.1:{port} {width}x{height}");
    for stream in listener.incoming() {
        let stream = stream?;
        let scene = Scene::new(kind, width, height, base.clone());
        if let Err(error) = serve(stream, &password, || Ok(Box::new(scene)), || {}) {
            eprintln!("bench server: connection ended: {error}");
        }
    }
    Ok(())
}

fn load_image(path: &str) -> io::Result<(u16, u16, Vec<u32>)> {
    let stem = std::path::Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| invalid("invalid image name"))?;
    let size = stem.rsplit('_').next().unwrap_or_default();
    let (w, h) = size
        .split_once('x')
        .ok_or_else(|| invalid("image name must end with _WIDTHxHEIGHT"))?;
    let width: u16 = w.parse().map_err(|_| invalid("invalid image width"))?;
    let height: u16 = h.parse().map_err(|_| invalid("invalid image height"))?;
    let bytes = std::fs::read(path)?;
    if bytes.len() != usize::from(width) * usize::from(height) * 4 {
        return Err(invalid("image size does not match its name"));
    }
    let pixels = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_le_bytes(*bytes) & 0xff_ffff)
        .collect();
    Ok((width, height, pixels))
}

/// A small deterministic generator, so that runs are repeatable.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as u32
    }
}

/// Black text-like glyph rows on white, a gray UI band and a photo-like area.
fn synthetic_image(width: u16, height: u16) -> (u16, u16, Vec<u32>) {
    let (w, h) = (usize::from(width), usize::from(height));
    let mut pixels = vec![0x00ff_ffff; w * h];
    let mut random = Lcg(7);
    for y in 0..h {
        for x in 0..w {
            pixels[y * w + x] = if y < 80 {
                0x00e8_e8ec
            } else if x >= w * 2 / 3 && y >= h / 2 {
                photo(x as u32, y as u32, &mut random)
            } else {
                0x00ff_ffff
            };
        }
    }
    let mut line = 100;
    while line + 18 < h {
        let mut x = 40;
        while x + 10 < w * 2 / 3 - 40 {
            if !random.next().is_multiple_of(6) {
                draw_glyph(&mut pixels, w, x, line, random.next());
            }
            x += 10;
        }
        line += 24;
    }
    (width, height, pixels)
}

fn photo(x: u32, y: u32, random: &mut Lcg) -> u32 {
    let noise = random.next() % 7;
    let r = (128.0 + 100.0 * ((x as f32) / 97.0).sin()) as u32 + noise;
    let g = (120.0 + 90.0 * ((y as f32) / 71.0).cos()) as u32 + noise;
    let b = (110.0 + 80.0 * (((x + y) as f32) / 53.0).sin()) as u32 + noise;
    (r.min(255) << 16) | (g.min(255) << 8) | b.min(255)
}

/// A 10x18 cell with an 8x14 pseudo-glyph: dark strokes with gray anti-aliased edges.
fn draw_glyph(pixels: &mut [u32], stride: usize, x: usize, y: usize, seed: u32) {
    const SHADES: [u32; 3] = [0x0020_2020, 0x0070_7070, 0x00b0_b0b0];
    let mut random = Lcg(u64::from(seed));
    for row in 0..18 {
        for column in 0..10 {
            let inside = (2..16).contains(&row) && (1..9).contains(&column);
            pixels[(y + row) * stride + x + column] = if inside && random.next().is_multiple_of(3) {
                SHADES[(random.next() % 3) as usize]
            } else {
                0x00ff_ffff
            };
        }
    }
}

struct Scene {
    kind: Kind,
    width: u16,
    height: u16,
    base: Vec<u32>,
    pixels: Vec<u32>,
    /// When the motion started: at the viewer's first pointer event, which it sends once the
    /// whole first screen has arrived. Until then the scene holds frame 0.
    started: Option<Instant>,
    /// The last frame index rendered into `pixels`.
    frame: u64,
    damage: Damage,
    /// Video texture, larger than the video area so that it can pan.
    texture: Vec<u32>,
}

const VIDEO_WIDTH: u16 = 640;
const VIDEO_HEIGHT: u16 = 360;
const TEXTURE_SIDE: usize = 1024;
const WINDOW_WIDTH: u16 = 640;
const WINDOW_HEIGHT: u16 = 400;
const SCROLL_STEP: usize = 30;
const TYPING_LEFT: usize = 300;
const TYPING_TOP: usize = 160;

impl Scene {
    fn new(kind: Kind, width: u16, height: u16, base: Vec<u32>) -> Self {
        let mut texture = Vec::new();
        if matches!(kind, Kind::Video | Kind::Mixed) {
            let mut random = Lcg(11);
            texture = (0..TEXTURE_SIDE * TEXTURE_SIDE)
                .map(|i| {
                    photo(
                        (i % TEXTURE_SIDE) as u32,
                        (i / TEXTURE_SIDE) as u32,
                        &mut random,
                    )
                })
                .collect();
        }
        let mut scene = Self {
            kind,
            width,
            height,
            pixels: base.clone(),
            base,
            started: None,
            frame: 0,
            damage: Damage::default(),
            texture,
        };
        scene.render(0);
        scene.stamp();
        scene
    }

    fn stride(&self) -> usize {
        usize::from(self.width)
    }

    fn rect(x: usize, y: usize, width: usize, height: usize) -> Rect {
        Rect {
            x: x as u16,
            y: y as u16,
            width: width as u16,
            height: height as u16,
        }
    }

    fn window_at(&self, frame: u64) -> (usize, usize) {
        let span_x = usize::from(self.width.saturating_sub(WINDOW_WIDTH)).max(1);
        let span_y = usize::from(self.height.saturating_sub(WINDOW_HEIGHT + 40)).max(1);
        let angle = frame as f32 * 0.05;
        (
            ((angle.cos() * 0.5 + 0.5) * span_x as f32) as usize,
            40 + ((angle.sin() * 0.5 + 0.5) * span_y as f32) as usize,
        )
    }

    /// Draws frame `frame` and records its damage against the previous one.
    fn render(&mut self, frame: u64) {
        let previous = self.frame;
        self.damage.rectangles.clear();
        self.damage.moves.clear();
        let (w, h) = (usize::from(self.width), usize::from(self.height));
        match self.kind {
            Kind::Static => (),
            Kind::Typing => self.type_text(previous, frame, 25),
            Kind::Mixed => {
                self.type_text(previous / 3, frame / 3, 8);
                self.play_video(frame, (h - usize::from(VIDEO_HEIGHT)) - 80);
            }
            Kind::Scroll => {
                let offset = |frame: u64| frame as usize * SCROLL_STEP % h;
                let at = offset(frame);
                for row in 0..h {
                    let source = (row + at) % h * w;
                    self.pixels[row * w..row * w + w]
                        .copy_from_slice(&self.base[source..source + w]);
                }
                let shift = (frame - previous) as usize * SCROLL_STEP;
                if frame > 0 && shift < h {
                    self.damage.moves.push(MoveRect {
                        source_x: 0,
                        source_y: shift as u16,
                        destination: Self::rect(0, 0, w, h - shift),
                    });
                    self.damage
                        .rectangles
                        .push(Self::rect(0, h - shift, w, shift));
                } else if frame > 0 {
                    self.damage.rectangles.push(Self::rect(0, 0, w, h));
                }
            }
            Kind::Window => {
                let (old_x, old_y) = self.window_at(previous);
                let (x, y) = self.window_at(frame);
                let (ww, wh) = (usize::from(WINDOW_WIDTH), usize::from(WINDOW_HEIGHT));
                for row in old_y..old_y + wh {
                    self.pixels[row * w + old_x..row * w + old_x + ww]
                        .copy_from_slice(&self.base[row * w + old_x..row * w + old_x + ww]);
                }
                // The window shows the middle of the image, with a dark frame.
                let (source_x, source_y) = ((w - ww) / 2, (h - wh) / 2);
                for row in 0..wh {
                    for column in 0..ww {
                        let edge = row < 2 || row >= wh - 2 || column < 2 || column >= ww - 2;
                        self.pixels[(y + row) * w + x + column] = if edge {
                            0x0030_3040
                        } else if row < 28 {
                            0x00d8_e0f0
                        } else {
                            self.base[(source_y + row) * w + source_x + column]
                        };
                    }
                }
                if frame > 0 {
                    self.damage.moves.push(MoveRect {
                        source_x: old_x as u16,
                        source_y: old_y as u16,
                        destination: Self::rect(x, y, ww, wh),
                    });
                    self.damage
                        .rectangles
                        .push(Self::rect(old_x, old_y, ww, wh));
                }
            }
            Kind::Video => self.play_video(frame, (h - usize::from(VIDEO_HEIGHT)) / 2),
        }
        self.frame = frame;
    }

    /// Types the characters `from..to` into an editor area of `lines` lines.
    fn type_text(&mut self, from: u64, to: u64, lines: usize) {
        let (w, h) = (usize::from(self.width), usize::from(self.height));
        let per_line = (w - TYPING_LEFT * 2) / 10;
        if self.frame == 0 && from == 0 {
            // An empty editor area under the text.
            for row in TYPING_TOP..(h - 40).min(TYPING_TOP + lines * 24) {
                self.pixels[row * w + TYPING_LEFT..row * w + w - TYPING_LEFT].fill(0x00ff_ffff);
            }
        }
        for index in from..to {
            let line = (index as usize / per_line) % lines;
            let x = TYPING_LEFT + (index as usize % per_line) * 10;
            let y = TYPING_TOP + line * 24;
            draw_glyph(&mut self.pixels, w, x, y, index as u32 * 2_654_435_761);
            self.damage.rectangles.push(Self::rect(x, y, 10, 18));
        }
    }

    fn play_video(&mut self, frame: u64, top: usize) {
        let w = usize::from(self.width);
        let (vw, vh) = (usize::from(VIDEO_WIDTH), usize::from(VIDEO_HEIGHT));
        let left = (w - vw) / 2;
        let pan = frame as usize * 3;
        let shade = (frame % 32) as u32;
        for row in 0..vh {
            let source =
                (row + pan / 2) % (TEXTURE_SIDE - vh) * TEXTURE_SIDE + pan % (TEXTURE_SIDE - vw);
            for column in 0..vw {
                let color = self.texture[source + column];
                let r = ((color >> 16) + shade).min(255);
                self.pixels[(top + row) * w + left + column] = (r << 16) | (color & 0xffff);
            }
        }
        self.damage.rectangles.push(Self::rect(left, top, vw, vh));
    }

    /// Writes the current time into the top-left strip: one row of bits, then their inverse.
    /// Scenes that change large areas also stamp the bottom-right corner. A frame counts as
    /// received only when both stamps agree, so an update that the server sends in parts is
    /// measured when its last part arrives, not when the small top-left tile does.
    fn stamp(&mut self) {
        let value = now_ms();
        self.stamp_at(0, 0, value);
        if !matches!(self.kind, Kind::Typing | Kind::Mixed) {
            let (w, h) = (usize::from(self.width), usize::from(self.height));
            self.stamp_at(
                w - usize::from(STAMP_WIDTH),
                h - usize::from(STAMP_HEIGHT),
                value,
            );
        }
    }

    fn stamp_at(&mut self, left: usize, top: usize, value: u32) {
        let stride = self.stride();
        for bit in 0..STAMP_BITS {
            let one = value >> (STAMP_BITS - 1 - bit) & 1 != 0;
            for (half, set) in [(0, one), (1, !one)] {
                let color = if set { 0x00ff_ffff } else { 0 };
                for row in 0..STAMP_BLOCK {
                    let y = top + usize::from(half * STAMP_BLOCK + row);
                    let x = left + usize::from(bit * STAMP_BLOCK);
                    self.pixels[y * stride + x..y * stride + x + usize::from(STAMP_BLOCK)]
                        .fill(color);
                }
            }
        }
        self.damage.rectangles.push(Rect {
            x: left as u16,
            y: top as u16,
            width: STAMP_WIDTH,
            height: STAMP_HEIGHT,
        });
    }
}

impl Desktop for Scene {
    fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    fn name(&self) -> &str {
        "ruVNC bench"
    }

    fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    fn refresh(&mut self) -> io::Result<bool> {
        let Some(started) = self.started.filter(|_| self.kind != Kind::Static) else {
            return Ok(false);
        };
        let frame = started.elapsed().as_millis() as u64 * self.kind.fps() / 1000;
        if frame == self.frame {
            return Ok(false);
        }
        let typed = frame / 3;
        let stamp = self.kind != Kind::Mixed || typed != self.frame / 3;
        self.render(frame);
        if stamp {
            self.stamp();
        }
        Ok(true)
    }

    fn damage(&self) -> Option<&Damage> {
        Some(&self.damage)
    }

    fn input(&mut self, event: Input) -> io::Result<()> {
        if matches!(event, Input::Pointer { .. }) {
            self.started.get_or_insert_with(Instant::now);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- codec

/// 回線もスレッドも通さず、サーバーと同じタイル分けで 1 画面を圧縮し、展開する時間を測る。
fn run_codec(args: &[String]) -> io::Result<()> {
    use ruvnc_rfb_core::PixelFormat;
    use ruvnc_rfb_core::codec::{Decoder, EncodeOptions, Encoder, TIGHT};

    let quality: usize = value(args, "--quality")
        .unwrap_or("6")
        .parse()
        .map_err(|_| invalid("invalid --quality"))?;
    // サーバーが画質レベル 0〜9 に割り当てる JPEG の画質。
    let quality = *[20, 30, 40, 50, 60, 70, 78, 85, 92, 96]
        .get(quality)
        .ok_or_else(|| invalid("invalid --quality"))?;
    let (width, height, screen) = match value(args, "--image") {
        Some(path) => load_image(path)?,
        None => synthetic_image(1920, 1080),
    };
    let stride = usize::from(width);
    let mut random = Lcg(11);
    let photo: Vec<u32> = (0..screen.len())
        .map(|i| photo((i % stride) as u32, (i / stride) as u32, &mut random))
        .collect();
    let whole = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    for (name, image, quality) in [
        ("screen", &screen, Some(quality)),
        ("screen-lossless", &screen, None),
        ("photo", &photo, Some(quality)),
        ("photo-lossless", &photo, None),
    ] {
        let options = EncodeOptions {
            encoding: TIGHT,
            quality,
            format: PixelFormat::RGB,
        };
        let (mut encoder, mut decoder) = (Encoder::default(), Decoder::default());
        let mut shown = vec![0; image.len()];
        let (mut encode, mut decode, mut bytes) = (Vec::new(), Vec::new(), 0);
        for _ in 0..15 {
            let mut wire = Vec::new();
            let started = Instant::now();
            for tile in whole.even_tiles(256, 64) {
                encoder.rectangle(&mut wire, options, tile, stride, image)?;
            }
            encode.push(started.elapsed());
            bytes = wire.len();
            let mut input = wire.as_slice();
            let started = Instant::now();
            while !input.is_empty() {
                let mut header = [0; 8];
                io::Read::read_exact(&mut input, &mut header)?;
                let rect = Rect::decode(header);
                let mut encoding = [0; 4];
                io::Read::read_exact(&mut input, &mut encoding)?;
                decoder.rectangle(
                    &mut input,
                    i32::from_be_bytes(encoding),
                    rect,
                    stride,
                    usize::from(height),
                    &mut shown,
                )?;
            }
            decode.push(started.elapsed());
        }
        let error = shown
            .iter()
            .zip(image)
            .flat_map(|(a, b)| [0, 8, 16].map(|s| (a >> s & 255).abs_diff(b >> s & 255)))
            .map(u64::from)
            .sum::<u64>() as f64
            / (image.len() * 3) as f64;
        encode.sort_unstable();
        decode.sort_unstable();
        println!(
            "{name:16} {width}x{height}  encode {:6.2} ms  decode {:6.2} ms  {:7.1} KB  mean error {error:.3}",
            encode[encode.len() / 2].as_secs_f64() * 1000.0,
            decode[decode.len() / 2].as_secs_f64() * 1000.0,
            bytes as f64 / 1024.0,
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- client

fn run_client(args: &[String]) -> io::Result<()> {
    let address = args
        .first()
        .filter(|arg| !arg.starts_with("--"))
        .ok_or_else(|| invalid("missing HOST::PORT"))?;
    let (host, port) = address
        .split_once("::")
        .ok_or_else(|| invalid("address must be HOST::PORT"))?;
    // 0 seconds measures only the first full screen (the static scene never changes).
    let seconds: f64 = value(args, "--seconds")
        .unwrap_or("20")
        .parse()
        .map_err(|_| invalid("invalid --seconds"))?;
    let quality = if args.iter().any(|arg| arg == "--lossless") {
        None
    } else {
        Some(
            value(args, "--quality")
                .unwrap_or("6")
                .parse()
                .map_err(|_| invalid("invalid --quality"))?,
        )
    };
    let options = ClientOptions {
        encoding: Encoding::Tight,
        quality,
        adaptive_quality: args.iter().any(|arg| arg == "--adaptive-quality"),
        ..ClientOptions::default()
    };
    let connecting = Instant::now();
    let stream = TcpStream::connect((host, port.parse().map_err(|_| invalid("invalid port"))?))?;
    let mut client = Client::with_options(stream, &Password::new(PASSWORD)?, options)?;
    let traffic = client.traffic();
    client.update(false)?;
    // "first" is the time until the whole first screen has arrived, even when the server sends
    // it in parts. Then a pointer event at the editor starts the scene's motion, so that every
    // build is measured from the same complete screen.
    {
        let kind = Kind::parse(value(args, "--scene").unwrap_or("static"))?;
        let (width, height, base) = match value(args, "--image") {
            Some(path) => load_image(path)?,
            None => synthetic_image(1920, 1080),
        };
        let expected = Scene::new(kind, width, height, base).pixels;
        while !matches(client.pixels(), &expected, usize::from(width)) {
            if std::env::var_os("BENCH_DEBUG").is_some() {
                let bad = client
                    .pixels()
                    .iter()
                    .zip(&expected)
                    .filter(|(a, b)| a != b)
                    .count();
                eprintln!("{:?} differing pixels {bad}", connecting.elapsed());
            }
            client.update(true)?;
        }
    }
    let first = connecting.elapsed();
    client.input_sender().send(Input::Pointer {
        x: (TYPING_LEFT + 40) as u16,
        y: (TYPING_TOP + 10) as u16,
        buttons: 0,
    })?;
    let (start_bytes, started) = (traffic.bytes().1, Instant::now());
    let mut last = read_stamp(client.pixels(), client.width, client.height);
    let (mut updates, mut frames, mut latencies) = (0_u64, 0_u64, Vec::new());
    while started.elapsed().as_secs_f64() < seconds {
        client.update(true)?;
        updates += 1;
        let stamp = read_stamp(client.pixels(), client.width, client.height);
        if let Some(value) = stamp.filter(|_| stamp != last) {
            frames += 1;
            latencies.push(now_ms().wrapping_sub(value));
            last = stamp;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let bytes = traffic.bytes().1 - start_bytes;
    latencies.sort_unstable();
    let percentile = |p: f64| {
        latencies
            .get(((latencies.len() as f64 - 1.0) * p).round() as usize)
            .copied()
            .unwrap_or(0)
    };
    println!(
        "{{\"first_ms\":{},\"updates\":{updates},\"frames\":{frames},\"fps\":{:.2},\
         \"kbps\":{:.0},\"kb_per_frame\":{:.1},\"latency_p50\":{},\"latency_p95\":{},\
         \"latency_max\":{},\"quality\":{},\"link_kbps\":{:.0}}}",
        first.as_millis(),
        frames as f64 / elapsed,
        bytes as f64 * 8.0 / 1000.0 / elapsed,
        bytes as f64 / 1024.0 / (frames.max(1)) as f64,
        percentile(0.5),
        percentile(0.95),
        latencies.last().copied().unwrap_or(0),
        client.quality().map_or(-1, i32::from),
        client.link_kbps().unwrap_or(0.0),
    );
    // Leave without waiting for the server's next update.
    let _ = client.socket().shutdown(std::net::Shutdown::Both);
    std::thread::sleep(Duration::from_millis(50));
    Ok(())
}

/// Whether every 64x64 block (outside the stamp) is close to the expected image, so that
/// JPEG differences pass but blocks not received yet do not.
fn matches(pixels: &[u32], expected: &[u32], stride: usize) -> bool {
    if pixels.len() != expected.len() {
        return false;
    }
    let rows = expected.len() / stride;
    (0..rows).step_by(64).all(|top| {
        (0..stride).step_by(64).all(|left| {
            let (sw, sh) = (usize::from(STAMP_WIDTH), usize::from(STAMP_HEIGHT));
            let stamped =
                |x: usize, y: usize| left < x + sw && x < left + 64 && top < y + sh && y < top + 64;
            if stamped(0, 0) || stamped(stride - sw, rows - sh) {
                return true;
            }
            let mut difference = 0_u64;
            let mut count = 0_u64;
            for y in top..(top + 64).min(rows) {
                for x in left..(left + 64).min(stride) {
                    let (a, b) = (pixels[y * stride + x], expected[y * stride + x]);
                    for shift in [0, 8, 16] {
                        difference += u64::from((a >> shift & 255).abs_diff(b >> shift & 255));
                    }
                    count += 3;
                }
            }
            difference <= count * 12
        })
    })
}

/// Reads the time stamp, or None when the strip is not intact. When the bottom-right corner
/// holds a stamp too, both must agree.
fn read_stamp(pixels: &[u32], width: u16, height: u16) -> Option<u32> {
    if width < STAMP_WIDTH || height < STAMP_HEIGHT {
        return None;
    }
    let first = read_stamp_at(pixels, width, 0, 0)?;
    match read_stamp_at(pixels, width, width - STAMP_WIDTH, height - STAMP_HEIGHT) {
        Some(second) if second != first => None,
        _ => Some(first),
    }
}

fn read_stamp_at(pixels: &[u32], width: u16, left: u16, top: u16) -> Option<u32> {
    let stride = usize::from(width);
    let bright = |x: u16, y: u16| {
        let pixel = pixels[usize::from(top + y) * stride + usize::from(left + x)];
        let sum = (pixel >> 16 & 255) + (pixel >> 8 & 255) + (pixel & 255);
        sum > 384
    };
    let mut value = 0;
    for bit in 0..STAMP_BITS {
        let x = bit * STAMP_BLOCK + STAMP_BLOCK / 2;
        let one = bright(x, STAMP_BLOCK / 2);
        if one == bright(x, STAMP_BLOCK + STAMP_BLOCK / 2) {
            return None;
        }
        value = value << 1 | u32::from(one);
    }
    Some(value)
}
