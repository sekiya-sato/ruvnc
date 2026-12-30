use super::*;
use ruvnc_rfb_core::MAX_TEXT;
use std::io::Read;
use std::net::TcpListener;
use std::thread;

fn local_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    configure(&client).unwrap();
    (server, client)
}

#[test]
fn server_accepts_all_versions_and_fragmented_raw_request() {
    for version in [Version::V33, Version::V37, Version::V38] {
        let (server, mut client) = local_pair();
        let worker = thread::spawn(move || {
            serve_test_screen(server, &Password::new(b"testvnc").unwrap(), || {}).unwrap();
        });
        assert_eq!(Version::read(&mut client).unwrap(), Version::V38);
        let mut banner = Vec::new();
        version.write(&mut banner).unwrap();
        for byte in banner {
            client.write_all(&[byte]).unwrap();
        }
        auth::client(&mut client, version, &Password::new(b"testvnc").unwrap()).unwrap();
        client.write_all(&[1]).unwrap();
        assert_eq!(read_array::<4>(&mut client).unwrap(), [2, 128, 1, 104]);
        read_array::<16>(&mut client).unwrap();
        assert_eq!(
            read_text(&mut client).unwrap(),
            concat!("ruVNC Raw test pattern ", env!("CARGO_PKG_VERSION"))
        );

        let rgb565_big_endian = [16, 16, 1, 1, 0, 31, 0, 63, 0, 31, 11, 5, 0, 0, 0, 0];
        client.write_all(&[0; 4]).unwrap();
        client.write_all(&rgb565_big_endian).unwrap();
        let request = [3, 0, 0, 160, 0, 0, 0, 2, 0, 1];
        for chunk in request.chunks(2) {
            client.write_all(chunk).unwrap();
        }
        assert_eq!(read_array::<4>(&mut client).unwrap(), [0, 0, 0, 1]);
        assert_eq!(read_array::<8>(&mut client).unwrap(), request[2..]);
        assert_eq!(read_u32(&mut client).unwrap(), 0);
        assert_eq!(read_array::<4>(&mut client).unwrap(), [7, 255, 7, 255]);
        drop(client);
        worker.join().unwrap();
    }
}

#[test]
fn incorrect_password_is_rejected_in_each_version() {
    for version in [Version::V33, Version::V37, Version::V38] {
        let (mut server, mut client) = local_pair();
        configure(&server).unwrap();
        let worker = thread::spawn(move || {
            auth::server(&mut server, version, &Password::new(b"correct").unwrap())
                .unwrap_err()
                .kind()
        });
        let error =
            auth::client(&mut client, version, &Password::new(b"invalid").unwrap()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(worker.join().unwrap(), io::ErrorKind::PermissionDenied);
    }
}

#[test]
fn client_requires_vnc_authentication() {
    let (mut server, client) = local_pair();
    let worker = thread::spawn(move || {
        Version::V38.write(&mut server).unwrap();
        assert_eq!(Version::read(&mut server).unwrap(), Version::V38);
        server.write_all(&[1, 1]).unwrap(); // None only.
    });
    let error = Client::new(client, &Password::new(b"testvnc").unwrap())
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("does not offer VNC Authentication")
    );
    worker.join().unwrap();
}

#[test]
fn client_decodes_the_fixed_pattern() {
    let (server, client) = local_pair();
    let password = Password::new(b"testvnc").unwrap();
    let worker = thread::spawn(move || {
        serve_test_screen(server, &Password::new(b"testvnc").unwrap(), || {}).unwrap();
    });
    let mut client = Client::new(client, &password).unwrap();
    assert_eq!(client.server_build_time(), None);
    let pixels = client.update(false).unwrap();
    assert_eq!(pixels.len(), 640 * 360);
    assert_eq!(
        [
            pixels[0],
            pixels[80],
            pixels[160],
            pixels[400],
            pixels[480],
            pixels[560]
        ],
        [
            0x00ff_ffff,
            0x00ff_ff00,
            0x0000_ffff,
            0x00ff_0000,
            0x0000_00ff,
            0
        ]
    );
    assert_eq!(client.server_build_time(), Some(env!("RUVNC_BUILD_TIME")));
    drop(client);
    worker.join().unwrap();
}

#[test]
fn input_reaches_desktop_while_an_incremental_update_is_pending() {
    use std::sync::mpsc;

    struct Screen {
        pixels: [u32; 1],
        input: mpsc::Sender<Input>,
    }

    impl Desktop for Screen {
        fn size(&self) -> (u16, u16) {
            (1, 1)
        }
        fn name(&self) -> &str {
            "Input test"
        }
        fn pixels(&self) -> &[u32] {
            &self.pixels
        }
        fn refresh(&mut self) -> io::Result<bool> {
            Ok(false)
        }
        fn input(&mut self, event: Input) -> io::Result<()> {
            self.input.send(event).unwrap();
            Ok(())
        }
    }

    let (server, client) = local_pair();
    let (sent, observed) = mpsc::channel();
    let worker = thread::spawn(move || {
        serve(
            server,
            &Password::new(b"testvnc").unwrap(),
            || {
                Ok(Box::new(Screen {
                    pixels: [0x00a0_b0c0],
                    input: sent,
                }))
            },
            || {},
        )
        .unwrap();
    });
    let mut client = Client::new(client, &Password::new(b"testvnc").unwrap()).unwrap();
    assert_eq!(client.update(false).unwrap(), [0x00a0_b0c0]);
    let input = client.input_sender();
    let shutdown = client.socket().try_clone().unwrap();
    let waiter = thread::spawn(move || assert!(client.update(true).is_err()));
    for event in [
        Input::Key {
            keysym: 0xffeb,
            down: true,
        },
        Input::Pointer {
            x: 0,
            y: 0,
            buttons: 1,
        },
        Input::Key {
            keysym: 0xffeb,
            down: false,
        },
    ] {
        input.send(event).unwrap();
        assert_eq!(
            observed.recv_timeout(Duration::from_secs(2)).unwrap(),
            event
        );
    }
    shutdown.shutdown(std::net::Shutdown::Both).unwrap();
    waiter.join().unwrap();
    worker.join().unwrap();
}

#[test]
fn lossless_encodings_round_trip_with_multiple_updates() {
    struct Animation {
        pixels: Vec<u32>,
        step: u32,
    }
    impl Desktop for Animation {
        fn size(&self) -> (u16, u16) {
            (130, 67)
        }
        fn name(&self) -> &str {
            "encoding regression test"
        }
        fn pixels(&self) -> &[u32] {
            &self.pixels
        }
        fn refresh(&mut self) -> io::Result<bool> {
            self.step += 1;
            for (i, pixel) in self.pixels.iter_mut().enumerate() {
                let value = ((i as u32) ^ (self.step * 19)) & 255;
                *pixel = (value << 16) | ((255 - value) << 8) | (value / 2);
            }
            Ok(true)
        }
    }

    // 130x67 is one tile: the 3 rows past 64 join it instead of forming a strip. Each of
    // the three updates therefore sends one rectangle.
    for (encoding, counter, rectangles) in [
        (Encoding::Raw, 0, 3),
        (Encoding::Zrle, 2, 3),
        (Encoding::Tight, 3, 3),
    ] {
        let (server, client) = local_pair();
        let worker = thread::spawn(move || {
            let result = serve(
                server,
                &Password::new(b"testvnc").unwrap(),
                || {
                    Ok(Box::new(Animation {
                        pixels: vec![0; 130 * 67],
                        step: 0,
                    }))
                },
                || {},
            );
            // The viewer pipelines its next request, so the server may still be writing an
            // update when the viewer disconnects; a reset means the peer closed.
            if let Err(error) = result {
                assert!(
                    matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                    ),
                    "{error}"
                );
            }
        });
        let mut client = Client::with_options(
            client,
            &Password::new(b"testvnc").unwrap(),
            ClientOptions {
                encoding,
                quality: None,
                adaptive_quality: false,
                ..ClientOptions::default()
            },
        )
        .unwrap();
        for step in 1..=3 {
            let pixels = client.update(step != 1).unwrap();
            for (i, &pixel) in pixels.iter().enumerate() {
                let value = ((i as u32) ^ (step * 19)) & 255;
                assert_eq!(pixel, (value << 16) | ((255 - value) << 8) | (value / 2));
            }
        }
        assert_eq!(client.encoding_counts()[counter], rectangles);
        drop(client);
        worker.join().unwrap();
    }
}

#[test]
fn cursor_copyrect_and_resize_are_synchronized() {
    struct DesktopChanges {
        size: (u16, u16),
        pixels: Vec<u32>,
        phase: u8,
        damage: Damage,
        cursor: Arc<CursorShape>,
    }
    impl Desktop for DesktopChanges {
        fn size(&self) -> (u16, u16) {
            self.size
        }
        fn name(&self) -> &str {
            "resize test"
        }
        fn pixels(&self) -> &[u32] {
            &self.pixels
        }
        fn cursor(&self) -> Option<&Arc<CursorShape>> {
            Some(&self.cursor)
        }
        fn damage(&self) -> Option<&Damage> {
            (self.phase == 2).then_some(&self.damage)
        }
        fn refresh(&mut self) -> io::Result<bool> {
            self.phase += 1;
            match self.phase {
                2 => {
                    self.pixels.copy_within(0..6, 6);
                    self.pixels[0] = 42;
                    self.damage.rectangles.push(Rect {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    });
                    self.damage.moves.push(MoveRect {
                        source_x: 0,
                        source_y: 0,
                        destination: Rect {
                            x: 0,
                            y: 1,
                            width: 6,
                            height: 1,
                        },
                    });
                }
                3 => {
                    self.size = (3, 2);
                    self.pixels = vec![77; 6];
                }
                _ => (),
            }
            Ok(self.phase <= 3)
        }
    }

    let (server, client) = local_pair();
    let worker = thread::spawn(move || {
        let result = serve(
            server,
            &Password::new(b"testvnc").unwrap(),
            || {
                Ok(Box::new(DesktopChanges {
                    size: (6, 5),
                    pixels: (0..30).collect(),
                    phase: 0,
                    damage: Damage::default(),
                    cursor: Arc::new(CursorShape {
                        width: 2,
                        height: 1,
                        hot_x: 0,
                        hot_y: 0,
                        pixels: vec![0xff0000, 0x0000ff],
                        mask: vec![128],
                    }),
                }))
            },
            || {},
        );
        // The viewer pipelines its next request, so across the resize the server may still
        // be writing a superseded update when the viewer disconnects. The applications treat
        // a reset as the peer closing the connection.
        if let Err(error) = result {
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ),
                "{error}"
            );
        }
    });
    let mut client = Client::new(client, &Password::new(b"testvnc").unwrap()).unwrap();
    assert_eq!(client.update(false).unwrap().len(), 30);
    assert!(client.cursor().unwrap().visible_at(0, 0));
    assert!(!client.cursor().unwrap().visible_at(1, 0));
    let second = client.update(true).unwrap();
    assert_eq!(&second[..12], &[42, 1, 2, 3, 4, 5, 0, 1, 2, 3, 4, 5]);
    assert_eq!(client.encoding_counts()[1], 1);
    assert_eq!(client.update(true).unwrap(), &[77; 6]);
    assert_eq!((client.width, client.height), (3, 2));
    assert_eq!(client.encoding_counts()[5], 1);
    drop(client);
    worker.join().unwrap();
}

#[test]
fn even_tiles_leave_no_narrow_strip() {
    let rect = |x, y, width, height| Rect {
        x,
        y,
        width,
        height,
    };
    // An 854x480 video: plain 256x64 tiles leave an 86-pixel strip that misses JPEG.
    let video = rect(10, 20, 854, 480);
    let tiles: Vec<_> = video.even_tiles(256, 64).collect();
    assert_eq!(tiles.len(), 3 * 7);
    assert_eq!(
        tiles.iter().map(|tile| tile.area()).sum::<usize>(),
        video.area()
    );
    for tile in &tiles {
        assert!((256..512).contains(&tile.width) && (64..128).contains(&tile.height));
        assert!(tile.x >= 10 && tile.x + tile.width <= 864);
        assert!(tile.y >= 20 && tile.y + tile.height <= 500);
    }
    let small: Vec<_> = rect(0, 0, 100, 30)
        .even_tiles(256, 64)
        .map(|tile| (tile.x, tile.y, tile.width, tile.height))
        .collect();
    assert_eq!(small, [(0, 0, 100, 30)]);
    assert_eq!(rect(0, 0, 0, 30).even_tiles(256, 64).count(), 0);
}

#[test]
fn small_photo_tiles_use_jpeg() {
    use super::codec::{EncodeOptions, Encoder, TIGHT};
    let rect = Rect {
        x: 0,
        y: 0,
        width: 86,
        height: 64,
    };
    let source: Vec<u32> = (0..rect.area() as u32)
        .map(|i| i.wrapping_mul(2_654_435_761) & 0xff_ffff)
        .collect();
    let mut wire = Vec::new();
    Encoder::default()
        .rectangle(
            &mut wire,
            EncodeOptions {
                encoding: TIGHT,
                quality: Some(70),
                format: PixelFormat::RGB,
            },
            rect,
            86,
            &source,
        )
        .unwrap();
    assert_eq!(wire[12], 0x90);
}

#[test]
fn tight_palettes_round_trip_exactly() {
    use super::codec::{Decoder, EncodeOptions, Encoder, TIGHT};
    let rect = Rect {
        x: 0,
        y: 0,
        width: 77,
        height: 64,
    };
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();
    // Two colors (bitmap), a few, 256 (largest palette), 300 (full color), each with and
    // without JPEG. Up to 256 colors stay lossless even when JPEG is allowed.
    for colors in [2_u32, 9, 256, 300] {
        let source: Vec<u32> = (0..rect.area() as u32)
            .map(|i| (i * 7 + i / 77) % colors * 37)
            .collect();
        for quality in [None, Some(70)] {
            let mut wire = Vec::new();
            encoder
                .rectangle(
                    &mut wire,
                    EncodeOptions {
                        encoding: TIGHT,
                        quality,
                        format: PixelFormat::RGB,
                    },
                    rect,
                    77,
                    &source,
                )
                .unwrap();
            let control = wire[12];
            match colors {
                2 => assert_eq!(control, 0x50),
                9 | 256 => assert_eq!(control, 0x60),
                _ => assert_eq!(control, if quality.is_some() { 0x90 } else { 0 }),
            }
            if control == 0x90 {
                continue;
            }
            let mut decoded = vec![0; rect.area()];
            decoder
                .rectangle(&mut &wire[12..], TIGHT, rect, 77, 64, &mut decoded)
                .unwrap();
            assert_eq!(decoded, source, "{colors} colors, {quality:?}");
        }
    }
}

#[test]
fn tight_jpeg_has_matching_dimensions_and_colors() {
    use super::codec::{Decoder, EncodeOptions, Encoder, TIGHT};
    let rect = Rect {
        x: 0,
        y: 0,
        width: 256,
        height: 128,
    };
    let mut source = Vec::with_capacity(rect.area());
    for y in 0..u32::from(rect.height) {
        for x in 0..u32::from(rect.width) {
            source.push((x << 16) | ((y * 2) << 8) | ((x + y) / 2));
        }
    }
    let mut wire = Vec::new();
    Encoder::default()
        .rectangle(
            &mut wire,
            EncodeOptions {
                encoding: TIGHT,
                quality: Some(85),
                format: PixelFormat::RGB,
            },
            rect,
            256,
            &source,
        )
        .unwrap();
    assert_eq!(wire[12], 0x90);
    let mut decoded = vec![0; rect.area()];
    Decoder::default()
        .rectangle(&mut &wire[12..], TIGHT, rect, 256, 128, &mut decoded)
        .unwrap();
    for (&want, &actual) in source.iter().zip(&decoded) {
        for (a, b) in want
            .to_le_bytes()
            .into_iter()
            .zip(actual.to_le_bytes())
            .take(3)
        {
            assert!(a.abs_diff(b) < 14, "{want:#x} vs {actual:#x}");
        }
    }
}

#[test]
fn unchanged_tiles_are_not_resent() {
    // The capture reports the whole screen as changed, but only one 256x64 tile
    // really changes.
    struct CoarseDamage {
        pixels: Vec<u32>,
        step: u32,
        damage: Damage,
    }
    impl Desktop for CoarseDamage {
        fn size(&self) -> (u16, u16) {
            (512, 128)
        }
        fn name(&self) -> &str {
            "coarse damage test"
        }
        fn pixels(&self) -> &[u32] {
            &self.pixels
        }
        fn damage(&self) -> Option<&Damage> {
            Some(&self.damage)
        }
        fn refresh(&mut self) -> io::Result<bool> {
            self.step += 1;
            if self.step > 1 {
                self.pixels[512 * 100 + 300] = self.step;
            }
            Ok(self.step <= 3)
        }
    }

    let (server, client) = local_pair();
    let worker = thread::spawn(move || {
        let result = serve(
            server,
            &Password::new(b"testvnc").unwrap(),
            || {
                Ok(Box::new(CoarseDamage {
                    pixels: vec![7; 512 * 128],
                    step: 0,
                    damage: Damage {
                        rectangles: vec![Rect {
                            x: 0,
                            y: 0,
                            width: 512,
                            height: 128,
                        }],
                        moves: vec![],
                    },
                }))
            },
            || {},
        );
        if let Err(error) = result {
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset, "{error}");
        }
    });
    let mut client = Client::with_options(
        client,
        &Password::new(b"testvnc").unwrap(),
        ClientOptions {
            encoding: Encoding::Tight,
            quality: None,
            adaptive_quality: false,
            ..ClientOptions::default()
        },
    )
    .unwrap();
    client.update(false).unwrap();
    assert_eq!(client.encoding_counts()[3], 4);
    // The first update sends all four tiles. Later damage covers all four, but only
    // the tile at (256, 64) changed.
    let pixels = client.update(true).unwrap();
    assert_eq!(pixels[512 * 100 + 300], 2);
    assert_eq!(client.encoding_counts()[3], 5);
    let pixels = client.update(true).unwrap();
    assert_eq!(pixels[512 * 100 + 300], 3);
    assert_eq!(client.encoding_counts()[3], 6);
    drop(client);
    worker.join().unwrap();
}

#[test]
fn initial_layout_notice_does_not_publish_a_blank_frame() {
    let (mut server, client) = local_pair();
    let password = Password::new(b"testvnc").unwrap();
    let worker = thread::spawn(move || {
        Version::V38.write(&mut server).unwrap();
        assert_eq!(Version::read(&mut server).unwrap(), Version::V38);
        auth::server(
            &mut server,
            Version::V38,
            &Password::new(b"testvnc").unwrap(),
        )
        .unwrap();
        read_array::<1>(&mut server).unwrap();
        server.write_all(&[0, 1, 0, 1]).unwrap();
        server.write_all(&PixelFormat::RGB.encode()).unwrap();
        server.write_all(&[0, 0, 0, 0]).unwrap();
        read_array::<20>(&mut server).unwrap();
        let [2, _, a, b] = read_array(&mut server).unwrap() else {
            panic!("missing SetEncodings")
        };
        let mut requested = vec![0; usize::from(u16::from_be_bytes([a, b])) * 4];
        server.read_exact(&mut requested).unwrap();
        assert_eq!(read_array::<10>(&mut server).unwrap()[1], 0);
        server.write_all(&[0, 0, 0, 1]).unwrap();
        server.write_all(&[0, 0, 0, 0, 0, 1, 0, 1]).unwrap();
        server
            .write_all(&super::codec::DESKTOP_SIZE.to_be_bytes())
            .unwrap();
        assert_eq!(read_array::<10>(&mut server).unwrap()[1], 0);
        server
            .write_all(&[
                0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0x33, 0x22, 0x11, 0,
            ])
            .unwrap();
    });
    let mut client = Client::new(client, &password).unwrap();
    assert_eq!(client.update(false).unwrap(), &[0x112233]);
    assert_eq!(client.server_build_time(), None);
    worker.join().unwrap();
}

#[test]
fn copyrect_retains_source_rows_when_regions_overlap() {
    let rect = Rect {
        x: 0,
        y: 1,
        width: 3,
        height: 3,
    };
    let mut frame: Vec<u32> = (0..12).collect();
    super::codec::Decoder::default()
        .rectangle(
            &mut &[0_u8; 4][..],
            super::codec::COPY_RECT,
            rect,
            3,
            4,
            &mut frame,
        )
        .unwrap();
    assert_eq!(frame, [0, 1, 2, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn large_cut_text_is_skipped_without_ending_the_session() {
    let (server, mut client) = local_pair();
    let worker = thread::spawn(move || {
        serve_test_screen(server, &Password::new(b"testvnc").unwrap(), || {}).unwrap();
    });
    let password = Password::new(b"testvnc").unwrap();
    let version = Version::read(&mut client).unwrap();
    version.write(&mut client).unwrap();
    auth::client(&mut client, version, &password).unwrap();
    client.write_all(&[1]).unwrap();
    read_array::<20>(&mut client).unwrap();
    read_text(&mut client).unwrap();

    // ClientCutText well over the 64 KiB text limit, then a normal request.
    let text = vec![b'x'; MAX_TEXT * 4];
    let mut message = vec![6, 0, 0, 0];
    message.extend((text.len() as u32).to_be_bytes());
    message.extend(&text);
    client.write_all(&message).unwrap();
    client.write_all(&[3, 0, 0, 0, 0, 0, 0, 1, 0, 1]).unwrap();
    assert_eq!(read_array::<4>(&mut client).unwrap(), [0, 0, 0, 1]);
    read_array::<12>(&mut client).unwrap(); // Rectangle header, Raw.
    read_array::<4>(&mut client).unwrap(); // One 32-bit pixel.
    drop(client);
    worker.join().unwrap();
}

type Listener = Box<dyn Fn() + Send + Sync>;

/// テスト用のローカルクリップボード。設定されたテキストは `set` に届く。
struct FakeClipboard {
    text: std::sync::Mutex<Option<String>>,
    listeners: std::sync::Mutex<Vec<(u64, Listener)>>,
    set: std::sync::Mutex<std::sync::mpsc::Sender<(u64, String)>>,
}

impl FakeClipboard {
    fn new() -> (Arc<Self>, std::sync::mpsc::Receiver<(u64, String)>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let clipboard = Arc::new(Self {
            text: Default::default(),
            listeners: Default::default(),
            set: std::sync::Mutex::new(sender),
        });
        (clipboard, receiver)
    }

    /// 手元のアプリがコピーした。
    fn copy(&self, text: &str) {
        *self.text.lock().unwrap() = Some(text.into());
        for (_, listener) in self.listeners.lock().unwrap().iter() {
            listener();
        }
    }

    fn attached(&self) -> usize {
        self.listeners.lock().unwrap().len()
    }
}

impl LocalClipboard for FakeClipboard {
    fn attach(&self, changed: Box<dyn Fn() + Send + Sync>) -> u64 {
        let mut listeners = self.listeners.lock().unwrap();
        let id = listeners.len() as u64 + 1;
        listeners.push((id, changed));
        id
    }
    fn detach(&self, id: u64) {
        self.listeners
            .lock()
            .unwrap()
            .retain(|(entry, _)| *entry != id);
    }
    fn text(&self) -> Option<String> {
        self.text.lock().unwrap().clone()
    }
    fn set_text(&self, from: u64, text: String) {
        *self.text.lock().unwrap() = Some(text.clone());
        self.set.lock().unwrap().send((from, text)).unwrap();
        for (id, listener) in self.listeners.lock().unwrap().iter() {
            if *id != from {
                listener();
            }
        }
    }
}

struct ClipboardScreen(ClipboardAccess);

impl Desktop for ClipboardScreen {
    fn size(&self) -> (u16, u16) {
        (1, 1)
    }
    fn name(&self) -> &str {
        "Clipboard test"
    }
    fn pixels(&self) -> &[u32] {
        &[0]
    }
    fn refresh(&mut self) -> io::Result<bool> {
        Ok(false)
    }
    fn clipboard(&self) -> Option<ClipboardAccess> {
        Some(self.0.clone())
    }
}

fn clipboard_server(
    server: TcpStream,
    clipboard: &Arc<FakeClipboard>,
    writable: bool,
) -> thread::JoinHandle<()> {
    let access = ClipboardAccess {
        local: clipboard.clone(),
        writable,
    };
    thread::spawn(move || {
        serve(
            server,
            &Password::new(b"testvnc").unwrap(),
            || Ok(Box::new(ClipboardScreen(access))),
            || {},
        )
        .unwrap();
    })
}

#[test]
fn japanese_clipboard_text_round_trips_over_extended_clipboard() {
    let (server, client) = local_pair();
    let (clipboard, set) = FakeClipboard::new();
    let worker = clipboard_server(server, &clipboard, true);
    let mut client = Client::new(client, &Password::new(b"testvnc").unwrap()).unwrap();
    let (received, observed) = std::sync::mpsc::channel();
    client.on_clipboard(move |text| received.send(text).unwrap());
    let link = client.clipboard_link();
    client.update(false).unwrap();
    let shutdown = client.socket().try_clone().unwrap();
    let waiter = thread::spawn(move || assert!(client.update(true).is_err()));

    // ビューアー → サーバー。改行は CRLF になり、送ったビューアー自身へは戻らない。
    link.send(Some("ビューアーの日本語\n2 行目".into()))
        .unwrap();
    let (from, text) = set.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(text, "ビューアーの日本語\r\n2 行目");
    assert_eq!(from, 1);
    assert!(observed.recv_timeout(Duration::from_millis(200)).is_err());

    // サーバー → ビューアー。
    clipboard.copy("サーバーの日本語 🍣");
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(2)).unwrap(),
        "サーバーの日本語 🍣"
    );

    // 上限を超えるテキストは送らず、接続も続く。
    clipboard.copy(&"あ".repeat(MAX_CLIPBOARD));
    clipboard.copy("続き");
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(2)).unwrap(),
        "続き"
    );

    shutdown.shutdown(std::net::Shutdown::Both).unwrap();
    waiter.join().unwrap();
    worker.join().unwrap();
    assert_eq!(clipboard.attached(), 0);
}

/// 反映に時間のかかるクリップボード。
#[derive(Default)]
struct SlowClipboard {
    text: Arc<Mutex<Option<String>>>,
    writer: Mutex<Option<thread::JoinHandle<()>>>,
}

impl LocalClipboard for SlowClipboard {
    fn attach(&self, _changed: Box<dyn Fn() + Send + Sync>) -> u64 {
        1
    }
    fn detach(&self, _id: u64) {}
    fn text(&self) -> Option<String> {
        self.text.lock().unwrap().clone()
    }
    fn set_text(&self, _from: u64, text: String) {
        let target = self.text.clone();
        *self.writer.lock().unwrap() = Some(thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            *target.lock().unwrap() = Some(text);
        }));
    }
    fn wait_applied(&self, _timeout: Duration) {
        if let Some(writer) = self.writer.lock().unwrap().take() {
            writer.join().unwrap();
        }
    }
}

/// キーを受けた時点のクリップボードを記録する画面。
struct PasteScreen(Arc<SlowClipboard>, std::sync::mpsc::Sender<Option<String>>);

impl Desktop for PasteScreen {
    fn size(&self) -> (u16, u16) {
        (1, 1)
    }
    fn name(&self) -> &str {
        "Paste test"
    }
    fn pixels(&self) -> &[u32] {
        &[0]
    }
    fn refresh(&mut self) -> io::Result<bool> {
        Ok(false)
    }
    fn input(&mut self, event: Input) -> io::Result<()> {
        if matches!(event, Input::Key { down: true, .. }) {
            self.1.send(self.0.text()).unwrap();
        }
        Ok(())
    }
    fn clipboard(&self) -> Option<ClipboardAccess> {
        Some(ClipboardAccess {
            local: self.0.clone(),
            writable: true,
        })
    }
}

#[test]
fn paste_key_waits_for_received_text() {
    let (server, client) = local_pair();
    let (pressed, seen) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        serve(
            server,
            &Password::new(b"testvnc").unwrap(),
            || Ok(Box::new(PasteScreen(Arc::default(), pressed))),
            || {},
        )
        .unwrap();
    });
    let mut client = Client::new(client, &Password::new(b"testvnc").unwrap()).unwrap();
    client.update(false).unwrap();
    client.clipboard_link().send(Some("新しい".into())).unwrap();
    client
        .input_sender()
        .send(Input::Key {
            keysym: u32::from(b'v'),
            down: true,
        })
        .unwrap();
    assert_eq!(
        seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        Some("新しい".into())
    );
    client.socket().shutdown(std::net::Shutdown::Both).unwrap();
    worker.join().unwrap();
}

#[test]
fn view_only_server_ignores_viewer_clipboard() {
    let (server, client) = local_pair();
    let (clipboard, set) = FakeClipboard::new();
    let worker = clipboard_server(server, &clipboard, false);
    let mut client = Client::new(client, &Password::new(b"testvnc").unwrap()).unwrap();
    let (received, observed) = std::sync::mpsc::channel();
    client.on_clipboard(move |text| received.send(text).unwrap());
    let link = client.clipboard_link();
    client.update(false).unwrap();
    let shutdown = client.socket().try_clone().unwrap();
    let waiter = thread::spawn(move || assert!(client.update(true).is_err()));

    link.send(Some("拒否される".into())).unwrap();
    assert!(set.recv_timeout(Duration::from_millis(300)).is_err());
    // 閲覧専用でもサーバーのテキストはビューアーへ届く。
    clipboard.copy("読み取りは可");
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(2)).unwrap(),
        "読み取りは可"
    );

    shutdown.shutdown(std::net::Shutdown::Both).unwrap();
    waiter.join().unwrap();
    worker.join().unwrap();
}

#[test]
fn legacy_viewer_gets_latin1_cut_text() {
    let (server, mut client) = local_pair();
    let (clipboard, set) = FakeClipboard::new();
    let worker = clipboard_server(server, &clipboard, true);
    assert_eq!(Version::read(&mut client).unwrap(), Version::V38);
    Version::V38.write(&mut client).unwrap();
    auth::client(
        &mut client,
        Version::V38,
        &Password::new(b"testvnc").unwrap(),
    )
    .unwrap();
    client.write_all(&[1]).unwrap();
    read_array::<20>(&mut client).unwrap();
    read_text(&mut client).unwrap();
    // SetEncodings (Raw のみ) の後、更新要求で処理済みを確かめる。
    client.write_all(&[2, 0, 0, 1, 0, 0, 0, 0]).unwrap();
    client.write_all(&[3, 0, 0, 0, 0, 0, 0, 1, 0, 1]).unwrap();
    assert_eq!(read_array::<4>(&mut client).unwrap(), [0, 0, 0, 1]);
    read_array::<16>(&mut client).unwrap();

    clipboard.copy("café\r\n日本");
    assert_eq!(
        read_array::<8>(&mut client).unwrap(),
        [3, 0, 0, 0, 0, 0, 0, 7]
    );
    assert_eq!(&read_array::<7>(&mut client).unwrap(), b"caf\xe9\n??");

    client.write_all(&[6, 0, 0, 0, 0, 0, 0, 4]).unwrap();
    client.write_all(b"a\nb\xe9").unwrap();
    assert_eq!(
        set.recv_timeout(Duration::from_secs(2)).unwrap().1,
        "a\r\nbé"
    );
    drop(client);
    worker.join().unwrap();
}

#[test]
fn full_update_request_resyncs_the_desktop() {
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Screen {
        pixels: [u32; 1],
        resyncs: Arc<AtomicU32>,
    }

    impl Desktop for Screen {
        fn size(&self) -> (u16, u16) {
            (1, 1)
        }
        fn name(&self) -> &str {
            "Resync test"
        }
        fn pixels(&self) -> &[u32] {
            &self.pixels
        }
        fn refresh(&mut self) -> io::Result<bool> {
            Ok(false)
        }
        fn resync(&mut self) -> bool {
            // 取り込み直すたびに画像が変わる。差分の知らせがなくても今の画像が届くことを確かめる。
            let count = self.resyncs.fetch_add(1, Ordering::SeqCst) + 1;
            self.pixels = [count];
            true
        }
    }

    let resyncs = Arc::new(AtomicU32::new(0));
    let (server, client) = local_pair();
    let counter = resyncs.clone();
    let worker = thread::spawn(move || {
        let _ = serve(
            server,
            &Password::new(b"testvnc").unwrap(),
            || {
                Ok(Box::new(Screen {
                    pixels: [0],
                    resyncs: counter,
                }))
            },
            || {},
        );
    });
    let mut client = Client::new(client, &Password::new(b"testvnc").unwrap()).unwrap();
    assert_eq!(client.update(false).unwrap(), [1]);
    client.input_sender().request_full_update(1, 1).unwrap();
    assert_eq!(client.update(true).unwrap(), [2]);
    assert_eq!(resyncs.load(Ordering::SeqCst), 2);
    client.socket().shutdown(std::net::Shutdown::Both).unwrap();
    worker.join().unwrap();
}

/// 要求を 1 件ずつ数えるサーバーは、読み取りを待たずに届いた要求にも同じ回数だけ応え、
/// 拡張を求めないビューアーには従来どおりまとめて応える。
#[test]
fn counted_requests_are_answered_one_by_one() {
    use super::codec::REQUEST_WINDOW;
    struct Counter([u32; 1]);
    impl Desktop for Counter {
        fn size(&self) -> (u16, u16) {
            (1, 1)
        }
        fn name(&self) -> &str {
            "counter"
        }
        fn pixels(&self) -> &[u32] {
            &self.0
        }
        fn refresh(&mut self) -> io::Result<bool> {
            thread::sleep(Duration::from_millis(20));
            self.0[0] += 1;
            Ok(true)
        }
    }
    for (counted, answers) in [(true, 4), (false, 1)] {
        let (server, mut stream) = local_pair();
        let worker = serve_quietly(server, Box::new(Counter([0])));
        Version::read(&mut stream).unwrap();
        Version::V38.write(&mut stream).unwrap();
        auth::client(
            &mut stream,
            Version::V38,
            &Password::new(b"testvnc").unwrap(),
        )
        .unwrap();
        let mut message = vec![1];
        let ids: &[i32] = if counted { &[0, REQUEST_WINDOW] } else { &[0] };
        message.extend([2, 0, 0, ids.len() as u8]);
        message.extend(ids.iter().flat_map(|id| id.to_be_bytes()));
        // 全画面 1 件と差分 3 件を続けて送る。
        for incremental in [0, 1, 1, 1] {
            message.extend([3, incremental, 0, 0, 0, 0, 0, 1, 0, 1]);
        }
        stream.write_all(&message).unwrap();
        let mut init = [0; 24 + 7];
        stream.read_exact(&mut init).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut acknowledged = 0;
        // まとめて応える場合の回数は、届いた時刻によって変わる。
        for _ in 0..answers {
            let mut header = [0; 4];
            stream.read_exact(&mut header).unwrap();
            for _ in 0..header[3] {
                let mut rect = [0; 12];
                stream.read_exact(&mut rect).unwrap();
                if rect[8..] == REQUEST_WINDOW.to_be_bytes() {
                    acknowledged += 1;
                } else {
                    stream.read_exact(&mut [0; 4]).unwrap();
                }
            }
        }
        assert_eq!(acknowledged, i32::from(counted));
        assert!(
            !counted || stream.read(&mut [0]).is_err(),
            "余分な応答が届いた"
        );
        drop(stream);
        worker.join().unwrap();
    }
}

/// 画面側が全画面の要求を挟んでも、要求の数え方がずれて止まることがない。
#[test]
fn full_requests_from_the_window_do_not_stall_counted_updates() {
    struct Noise(Vec<u32>, u32);
    impl Desktop for Noise {
        fn size(&self) -> (u16, u16) {
            (256, 128)
        }
        fn name(&self) -> &str {
            "noise"
        }
        fn pixels(&self) -> &[u32] {
            &self.0
        }
        fn refresh(&mut self) -> io::Result<bool> {
            self.1 += 1;
            for (i, pixel) in self.0.iter_mut().enumerate() {
                *pixel = (i as u32 ^ self.1).wrapping_mul(2_654_435_761) >> 8;
            }
            Ok(true)
        }
    }
    let (server, client) = local_pair();
    let worker = serve_quietly(server, Box::new(Noise(vec![0; 256 * 128], 0)));
    let (done, finished) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let options = ClientOptions {
            quality: None,
            ..ClientOptions::default()
        };
        let mut client =
            Client::with_options(client, &Password::new(b"testvnc").unwrap(), options).unwrap();
        client.update(false).unwrap();
        for i in 0..300 {
            if i % 7 == 0 {
                client.input_sender().request_full_update(256, 128).unwrap();
            }
            client.update(true).unwrap();
        }
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(20))
        .expect("画面の更新が止まった");
    worker.join().unwrap();
}

/// 一覧を返すデスクトップなら、最初の画面更新より前に一覧が届く。返さないデスクトップ
/// (古いサーバーと同じ) なら何も届かない。
#[test]
fn virtual_desktop_list_arrives_before_the_first_update() {
    struct Screen(Option<VirtualDesktops>);

    impl Desktop for Screen {
        fn size(&self) -> (u16, u16) {
            (1, 1)
        }
        fn name(&self) -> &str {
            "Desktop list test"
        }
        fn pixels(&self) -> &[u32] {
            &[0]
        }
        fn refresh(&mut self) -> io::Result<bool> {
            Ok(false)
        }
        fn virtual_desktops(&mut self) -> Option<VirtualDesktops> {
            self.0.clone()
        }
    }

    let list = VirtualDesktops {
        names: vec!["デスクトップ 1".into(), "作業".into()],
        current: Some(1),
    };
    // 複数接続の共有デスクトップも元のデスクトップの一覧を返す。
    let source = list.clone();
    let shared = SharedDesktop::new(move || Ok(Box::new(Screen(Some(source.clone())))));
    assert_eq!(
        shared.connect().unwrap().virtual_desktops(),
        Some(list.clone())
    );
    for expected in [Some(list), None] {
        let (server, client) = local_pair();
        let served = expected.clone();
        let worker = thread::spawn(move || {
            let _ = serve(
                server,
                &Password::new(b"testvnc").unwrap(),
                || Ok(Box::new(Screen(served))),
                || {},
            );
        });
        let mut client = Client::new(client, &Password::new(b"testvnc").unwrap()).unwrap();
        client.update(false).unwrap();
        assert_eq!(client.virtual_desktops().as_deref(), expected.as_ref());
        client.socket().shutdown(std::net::Shutdown::Both).unwrap();
        worker.join().unwrap();
    }
}

/// Measures Tight and ZRLE on real screens: raw BGRA dumps named `<name>_<w>x<h>.bgra` in
/// the folder given by RUVNC_BENCH_DIR. Run with `cargo test --release -- --ignored bench_`.
#[test]
#[ignore]
fn bench_screen_encodings() {
    use super::codec::{EncodeOptions, Encoder, TIGHT, ZRLE};
    let Ok(dir) = std::env::var("RUVNC_BENCH_DIR") else {
        return;
    };
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "bgra") {
            continue;
        }
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let size = stem.rsplit('_').next().unwrap();
        let (w, h) = size.split_once('x').unwrap();
        let (width, height): (u16, u16) = (w.parse().unwrap(), h.parse().unwrap());
        let pixels: Vec<u32> = std::fs::read(&path)
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_le_bytes(*bytes) & 0xff_ffff)
            .collect();
        let whole = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };
        for (label, encoding, quality) in [
            ("Tight lossless", TIGHT, None),
            ("Tight JPEG q50", TIGHT, Some(50)),
            ("Tight JPEG q78", TIGHT, Some(78)),
            ("ZRLE", ZRLE, None),
        ] {
            let mut encoder = Encoder::default();
            let mut wire = Vec::new();
            let started = std::time::Instant::now();
            let tiles: Vec<_> = if encoding == TIGHT {
                whole.even_tiles(256, 64).collect()
            } else {
                vec![whole]
            };
            for tile in tiles {
                encoder
                    .rectangle(
                        &mut wire,
                        EncodeOptions {
                            encoding,
                            quality,
                            format: PixelFormat::RGB,
                        },
                        tile,
                        usize::from(width),
                        &pixels,
                    )
                    .unwrap();
            }
            println!(
                "{stem} {label}: {} KB, {:.1} ms",
                wire.len() / 1024,
                started.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}

/// Web クライアントの状態機械に、細かく区切ったバイト列を渡して `frames` 回分の更新を受け取る。
fn drive_web_session(
    mut stream: TcpStream,
    quality: Option<u8>,
    frames: usize,
) -> ruvnc_rfb_core::session::ClientSession {
    use ruvnc_rfb_core::session::{ClientSession, Event, SessionOptions};
    let mut session = ClientSession::new(
        Password::new(b"testvnc").unwrap(),
        SessionOptions {
            quality,
            ..SessionOptions::default()
        },
    )
    .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let sizes = [1, 3, 7, 64, 4096, 65536];
    let mut buffer = vec![0; 65536];
    let (mut reads, mut seen) = (0, 0);
    loop {
        let output = session.take_output();
        if !output.is_empty() {
            stream.write_all(&output).unwrap();
        }
        seen += session
            .take_events()
            .iter()
            .filter(|event| **event == Event::Frame)
            .count();
        if seen >= frames {
            return session;
        }
        let read = stream
            .read(&mut buffer[..sizes[reads % sizes.len()]])
            .unwrap();
        assert!(read > 0, "server closed the connection");
        reads += 1;
        session.receive(&buffer[..read]).unwrap();
    }
}

fn serve_quietly(server: TcpStream, desktop: Box<dyn Desktop + Send>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        // The viewer is dropped mid-update; a reset is the expected end.
        let _ = serve(
            server,
            &Password::new(b"testvnc").unwrap(),
            || Ok(desktop),
            || {},
        );
    })
}

#[test]
fn web_session_decodes_lossless_updates_from_fragmented_reads() {
    struct Animation {
        pixels: Vec<u32>,
        step: u32,
    }
    fn frame(step: u32, i: usize) -> u32 {
        let (x, y) = ((i % 300) as u32, (i / 300) as u32);
        if y < 100 {
            // Many colors: zlib with full color or gradient.
            ((x * 3 + step) & 255) << 16 | ((y * 5) & 255) << 8 | ((x ^ y ^ step) & 255)
        } else {
            // Few colors: palette and fill.
            [0x00ff_ffff, 0x0000_00ff, 0x0012_3456][((x / 20 + step) % 3) as usize]
        }
    }
    impl Desktop for Animation {
        fn size(&self) -> (u16, u16) {
            (300, 200)
        }
        fn name(&self) -> &str {
            "web session test"
        }
        fn pixels(&self) -> &[u32] {
            &self.pixels
        }
        fn refresh(&mut self) -> io::Result<bool> {
            self.step += 1;
            for (i, pixel) in self.pixels.iter_mut().enumerate() {
                *pixel = frame(self.step, i);
            }
            Ok(true)
        }
    }
    let (server, client) = local_pair();
    let worker = serve_quietly(
        server,
        Box::new(Animation {
            pixels: vec![0; 300 * 200],
            step: 0,
        }),
    );
    let session = drive_web_session(client, None, 3);
    assert_eq!((session.width(), session.height()), (300, 200));
    let pixels = session.pixels();
    assert!(
        (1..=20).any(|step| pixels.iter().enumerate().all(|(i, &p)| p == frame(step, i))),
        "decoded pixels match no animation step"
    );
    drop(session);
    worker.join().unwrap();
}

#[test]
fn web_session_matches_native_client_with_jpeg() {
    struct Photo(Vec<u32>);
    impl Desktop for Photo {
        fn size(&self) -> (u16, u16) {
            (256, 160)
        }
        fn name(&self) -> &str {
            "photo"
        }
        fn pixels(&self) -> &[u32] {
            &self.0
        }
        fn refresh(&mut self) -> io::Result<bool> {
            Ok(false)
        }
    }
    let photo = || {
        Box::new(Photo(
            (0..256 * 160_u32)
                .map(|i| {
                    let (x, y) = (i % 256, i / 256);
                    let noise = (x * 7919 + y * 104_729) % 37;
                    ((x + noise) & 255) << 16 | ((y + noise) & 255) << 8 | (((x + y) / 2) & 255)
                })
                .collect(),
        ))
    };
    let (server, client) = local_pair();
    let worker = serve_quietly(server, photo());
    let mut native = Client::with_options(
        client,
        &Password::new(b"testvnc").unwrap(),
        ClientOptions {
            encoding: Encoding::Tight,
            quality: Some(6),
            adaptive_quality: false,
            ..ClientOptions::default()
        },
    )
    .unwrap();
    let expected = native.update(false).unwrap().to_vec();
    assert!(native.encoding_counts()[3] > 0, "Tight was not used");
    drop(native);
    worker.join().unwrap();

    let (server, client) = local_pair();
    let worker = serve_quietly(server, photo());
    let session = drive_web_session(client, Some(6), 1);
    assert!(
        session.pixels() == expected.as_slice(),
        "web session differs"
    );
    drop(session);
    worker.join().unwrap();
}

/// Web クライアントの状態機械とサーバーの間でバイトを運び、`done` が真になるイベントまで待つ。
fn pump_web_session(
    stream: &mut TcpStream,
    session: &mut ruvnc_rfb_core::session::ClientSession,
    mut done: impl FnMut(&ruvnc_rfb_core::session::Event) -> bool,
) {
    let mut buffer = vec![0; 65536];
    loop {
        let output = session.take_output();
        if !output.is_empty() {
            stream.write_all(&output).unwrap();
        }
        if session.take_events().iter().any(&mut done) {
            return;
        }
        let read = stream.read(&mut buffer).unwrap();
        assert!(read > 0, "server closed the connection");
        session.receive(&buffer[..read]).unwrap();
    }
}

#[test]
fn web_session_shares_clipboard_and_switches_virtual_desktops() {
    use ruvnc_rfb_core::session::{ClientSession, Event, SessionOptions};
    struct WebScreen(ClipboardAccess, VirtualDesktops);
    impl Desktop for WebScreen {
        fn size(&self) -> (u16, u16) {
            (1, 1)
        }
        fn name(&self) -> &str {
            "web clipboard test"
        }
        fn pixels(&self) -> &[u32] {
            &[0]
        }
        fn refresh(&mut self) -> io::Result<bool> {
            Ok(false)
        }
        fn clipboard(&self) -> Option<ClipboardAccess> {
            Some(self.0.clone())
        }
        fn virtual_desktops(&mut self) -> Option<VirtualDesktops> {
            Some(self.1.clone())
        }
    }
    let (server, mut stream) = local_pair();
    let (clipboard, set) = FakeClipboard::new();
    let access = ClipboardAccess {
        local: clipboard.clone(),
        writable: true,
    };
    let list = VirtualDesktops {
        names: vec!["デスクトップ 1".into(), "作業".into(), "予備".into()],
        current: Some(2),
    };
    let served = list.clone();
    let worker = serve_quietly(server, Box::new(WebScreen(access, served)));
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut session = ClientSession::new(
        Password::new(b"testvnc").unwrap(),
        SessionOptions::default(),
    )
    .unwrap();
    let (mut framed, mut listed) = (false, false);
    pump_web_session(&mut stream, &mut session, |event| {
        framed |= *event == Event::Frame;
        listed |= *event == Event::Desktops;
        framed && listed
    });
    assert_eq!(session.desktops(), Some(&list));

    // ブラウザ → サーバー。日本語は拡張クリップボードの UTF-8 で届き、改行は CRLF になる。
    assert!(session.cut_text("ブラウザの日本語\n2 行目"));
    stream.write_all(&session.take_output()).unwrap();
    let (_, text) = set.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(text, "ブラウザの日本語\r\n2 行目");

    // サーバー → ブラウザ。
    clipboard.copy("サーバーの日本語 🍣");
    let mut received = None;
    pump_web_session(&mut stream, &mut session, |event| match event {
        Event::ServerText(text) => {
            received = Some(text.clone());
            true
        }
        _ => false,
    });
    assert_eq!(received.as_deref(), Some("サーバーの日本語 🍣"));

    // デスクトップ 3 から 1 へは Ctrl+Win+← を 2 回。
    assert!(session.switch_desktop(0));
    let keys: Vec<(u32, bool)> = session
        .take_output()
        .chunks(8)
        .map(|key| {
            assert_eq!(key[0], 4);
            (
                u32::from_be_bytes(key[4..8].try_into().unwrap()),
                key[1] != 0,
            )
        })
        .collect();
    assert_eq!(
        keys,
        [
            (0xffe3, true),
            (0xffeb, true),
            (0xff51, true),
            (0xff51, false),
            (0xff51, true),
            (0xff51, false),
            (0xffeb, false),
            (0xffe3, false),
        ]
    );
    assert!(!session.switch_desktop(2), "already on desktop 3");
    drop(stream);
    drop(session);
    worker.join().unwrap();
}

#[test]
fn web_session_paces_and_lowers_quality_on_a_slow_link() {
    use ruvnc_rfb_core::session::{ClientSession, Event, SessionOptions};
    struct Noise {
        pixels: Vec<u32>,
        step: u32,
    }
    impl Desktop for Noise {
        fn size(&self) -> (u16, u16) {
            (320, 240)
        }
        fn name(&self) -> &str {
            "slow link"
        }
        fn pixels(&self) -> &[u32] {
            &self.pixels
        }
        fn refresh(&mut self) -> io::Result<bool> {
            self.step += 1;
            for (i, pixel) in self.pixels.iter_mut().enumerate() {
                let value = (i as u32).wrapping_mul(2_654_435_761) ^ self.step.wrapping_mul(40_503);
                *pixel = value >> 8;
            }
            Ok(true)
        }
    }
    let (server, mut stream) = local_pair();
    let worker = serve_quietly(
        server,
        Box::new(Noise {
            pixels: vec![0; 320 * 240],
            step: 0,
        }),
    );
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut session = ClientSession::new(
        Password::new(b"testvnc").unwrap(),
        SessionOptions {
            quality: Some(6),
            adaptive_quality: true,
            min_quality: 1,
        },
    )
    .unwrap();
    // 2 Mbit/s の回線をまねる。サーバーは要求を受けてから送り始め、データは回線が空いた順に届く。
    let mut now = Duration::ZERO;
    let mut link_free = Duration::ZERO;
    let mut buffer = vec![0; 16 * 1024];
    let mut lowered = None;
    let mut waited = Duration::ZERO;
    for _ in 0..2000 {
        // 要求を待たせている間、サーバーは送るものがない。受信中でなければ時計を進める。
        if let Some(wait) = session.tick(now)
            && !session.receiving()
        {
            waited += wait;
            now += wait;
            session.tick(now);
        }
        let output = session.take_output();
        if !output.is_empty() {
            link_free = link_free.max(now);
            stream.write_all(&output).unwrap();
        }
        for event in session.take_events() {
            if let Event::Quality(quality) = event {
                lowered = Some(quality);
            }
        }
        if lowered.is_some() {
            break;
        }
        let read = stream.read(&mut buffer).unwrap();
        link_free += Duration::from_secs_f64(read as f64 * 8.0 / 2_000_000.0);
        now = now.max(link_free);
        session.receive_at(&buffer[..read], now).unwrap();
    }
    assert_eq!(lowered, Some(1), "JPEG quality follows the 2 Mbit/s link");
    assert_eq!(session.quality(), Some(1));
    let kbps = session.link_kbps().unwrap();
    assert!((1500.0..2500.0).contains(&kbps), "{kbps}");
    assert!(session.paced_rate().is_some(), "updates are paced");
    assert!(waited > Duration::ZERO, "requests waited for the link");
    drop(stream);
    drop(session);
    worker.join().unwrap();
}
