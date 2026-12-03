use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use crate::config::{ClientConfig, ClientSection};
use ruvnc::rfb::{Client, ClientOptions};

pub fn run(
    args: impl Iterator<Item = String>,
    config: Option<ClientSection>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut args = args.peekable();
    let target_override = if args
        .peek()
        .is_some_and(|arg| !arg.starts_with('-') || matches!(arg.as_str(), "--help" | "-h"))
    {
        args.next()
    } else {
        None
    };
    if matches!(target_override.as_deref(), Some("-h" | "--help")) {
        println!(
            "ruvnc client [host[:display] | host::port] [--encoding auto|raw|zrle|tight] [--quality 0-9 | --lossless] [--stats|--no-stats] [--password PASSWORD] [--view-only|--no-view-only] [--clipboard|--no-clipboard] [--snapshot FILE.ppm]\nTLS: --tls-ca FILE --tls-cert FILE --tls-key FILE [--audio [--audio-port PORT] | --no-audio] [--update-signature FILE | --update-server]"
        );
        return Ok(());
    }
    let Some(config) = select_configuration(config, target_override.as_deref())? else {
        return Ok(());
    };
    let target = target_override
        .or(config.target)
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let mut snapshot = None;
    let mut view_only = config.view_only;
    let mut clipboard = config.clipboard.unwrap_or(true);
    let mut options = ClientOptions {
        encoding: config
            .encoding
            .map(|value| value.parse())
            .transpose()?
            .unwrap_or_default(),
        quality: if config.lossless {
            None
        } else {
            config.quality.or(ClientOptions::default().quality)
        },
        adaptive_quality: !config.lossless && config.quality.is_none(),
    };
    if options.quality.is_some_and(|value| value > 9) {
        return Err("quality must be 0–9".into());
    }
    let mut stats = config.stats;
    let mut password = config.password;
    let mut tls = ruvnc::session::TlsFiles::from(config.tls);
    let mut audio = config.audio;
    let mut audio_port = config.audio_port;
    let mut signature = config.update_signature;
    let mut update_now = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--encoding" => options.encoding = args.next().ok_or("missing encoding")?.parse()?,
            "--quality" => {
                options.quality = Some(args.next().ok_or("missing JPEG quality")?.parse()?);
                options.adaptive_quality = false;
            }
            "--lossless" => options.quality = None,
            "--stats" => stats = true,
            "--no-stats" => stats = false,
            "--password" => password = Some(args.next().ok_or("missing VNC password")?),
            "--tls-ca" => tls.ca = Some(args.next().ok_or("missing TLS CA")?.into()),
            "--tls-cert" => tls.cert = Some(args.next().ok_or("missing TLS certificate")?.into()),
            "--tls-key" => tls.key = Some(args.next().ok_or("missing TLS key")?.into()),
            "--audio" => audio = true,
            "--no-audio" => {
                audio = false;
                audio_port = None;
            }
            "--audio-port" => audio_port = Some(args.next().ok_or("missing audio port")?.parse()?),
            "--update-signature" => {
                signature = Some(args.next().ok_or("missing release signature")?.into())
            }
            "--update-server" => update_now = true,
            "--view-only" => view_only = true,
            "--no-view-only" => view_only = false,
            "--clipboard" => clipboard = true,
            "--no-clipboard" => clipboard = false,
            "--snapshot" => snapshot = Some(args.next().ok_or("missing snapshot path")?),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    let (host, port) = target_address(&target)?;
    if audio_port == Some(0) || (audio_port.is_some() && !audio) || (audio && snapshot.is_some()) {
        return Err("audio requires --audio, a nonzero port, and an interactive viewer".into());
    }
    let password = match password {
        Some(value) => ruvnc::rfb::Password::new(value.as_bytes())?,
        None => ruvnc::read_password(&target)?,
    };
    let (mut client, audio_peer, mut update_peer, transfer, tls_version) = if tls.configured() {
        let connection =
            ruvnc::session::connect_screen(host, port, audio_port, &tls, options, &password)?;
        (
            connection.client,
            connection.audio,
            connection.update,
            connection.transfer,
            connection.server_version,
        )
    } else {
        if audio || signature.is_some() || update_now {
            return Err("audio and server updates require mutual TLS".into());
        }
        (
            Client::with_options(connect_legacy(host, port)?, &password, options)?,
            None,
            None,
            None,
            None,
        )
    };
    if let Some(peer) = &mut update_peer {
        peer.set_signature(signature);
    }
    let server_version = tls_version
        .or_else(|| legacy_version(&client.name).map(str::to_owned))
        .unwrap_or_else(|| "取得不可".into());
    let versions = format!(
        "ruVNC  Server {server_version}  Client {}",
        env!("CARGO_PKG_VERSION")
    );
    client.update(false)?;
    let (width, height) = (client.width, client.height);
    println!("Connected: {width}x{height} RFB framebuffer | {versions}");
    if stats {
        eprintln!(
            "Initial Raw/CopyRect/ZRLE/Tight/Cursor/Size counts: {:?}",
            client.encoding_counts()
        );
    }
    if update_now {
        if audio || snapshot.is_some() {
            return Err("--update-server is a separate operation".into());
        }
        update_peer
            .ok_or("server does not offer updates")?
            .upload()?;
        println!("Server accepted update and is restarting");
        return Ok(());
    }
    if let Some(path) = snapshot {
        write_ppm(Path::new(&path), width, height, client.pixels())?;
        return Ok(());
    }

    #[cfg(windows)]
    {
        let first = client.pixels().to_vec();
        let _audio = if audio {
            Some(ruvnc::audio::Playback::start(
                audio_peer.ok_or("server audio is disabled")?,
            )?)
        } else {
            None
        };
        window(
            client,
            first,
            ViewerSession {
                host,
                port,
                versions,
                server_version,
                view_only,
                clipboard,
                stats,
                update_peer,
                transfer,
            },
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (versions, view_only, clipboard, audio_peer, transfer);
        Err("the GUI requires Windows; use --snapshot on this platform".into())
    }
}

fn select_configuration(
    config: Option<ClientSection>,
    target: Option<&str>,
) -> Result<Option<ClientConfig>, Box<dyn std::error::Error>> {
    let mut choices = match config {
        None => return Ok(Some(ClientConfig::default())),
        Some(ClientSection::Single(client)) => return Ok(Some(*client)),
        Some(ClientSection::Multiple(profiles)) => profiles.connections,
    };
    if choices.is_empty() {
        return Err("client.connections must contain at least one entry".into());
    }
    let mut addresses = Vec::with_capacity(choices.len());
    for entry in &choices {
        let address = entry
            .target
            .as_deref()
            .ok_or("each client.connections entry requires a target")?;
        addresses.push(target_address(address)?);
    }
    if let Some(target) = target {
        let (host, port) = target_address(target)?;
        let position = addresses
            .iter()
            .position(|(name, number)| host.eq_ignore_ascii_case(name) && port == *number);
        return Ok(Some(position.map_or_else(ClientConfig::default, |index| {
            choices.remove(index)
        })));
    }
    if choices.len() == 1 {
        return Ok(choices.pop());
    }
    #[cfg(windows)]
    {
        let labels = choices
            .iter()
            .map(|config| {
                let address = config.target.as_deref().unwrap_or_default();
                let protocol = if config.tls.ca.is_some()
                    || config.tls.cert.is_some()
                    || config.tls.key.is_some()
                {
                    "ruVNC / TLS"
                } else {
                    "VNC"
                };
                let label = config
                    .name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(address);
                format!("{label}\n{address}  ·  {protocol}")
            })
            .collect::<Vec<_>>();
        Ok(
            ruvnc::platform::windows::viewer::choose_connection(&labels)?
                .map(|index| choices.remove(index)),
        )
    }
    #[cfg(not(windows))]
    Err("give the target explicitly when multiple connections are configured".into())
}

fn legacy_version(name: &str) -> Option<&str> {
    let version = name
        .strip_prefix("ruVNC Desktop ")
        .or_else(|| name.strip_prefix("ruVNC Raw test pattern "))?;
    if version.split('.').count() == 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        Some(version)
    } else {
        None
    }
}

fn connect_legacy(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last_error = io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved address");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, Duration::from_secs(5)) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn target_address(target: &str) -> Result<(&str, u16), Box<dyn std::error::Error>> {
    // Bracket IPv6 literals when using VNC's optional display or port suffix.
    let (host, suffix) = if let Some(target) = target.strip_prefix('[') {
        target
            .split_once(']')
            .ok_or("missing closing IPv6 bracket")?
    } else if let Some(index) = target.find(':') {
        target.split_at(index)
    } else {
        (target, "")
    };
    if host.is_empty() {
        return Err("missing hostname".into());
    }
    let port = if let Some(value) = suffix.strip_prefix("::") {
        value.parse::<u16>()?
    } else if let Some(value) = suffix.strip_prefix(':') {
        5900_u16
            .checked_add(value.parse()?)
            .ok_or("display number is too large")?
    } else if suffix.is_empty() {
        5900
    } else {
        return Err("invalid connection target".into());
    };
    if port == 0 {
        return Err("port must be between 1 and 65535".into());
    }
    Ok((host, port))
}

fn write_ppm(path: &Path, width: u16, height: u16, pixels: &[u32]) -> io::Result<()> {
    let mut file = BufWriter::new(File::options().write(true).create_new(true).open(path)?);
    write!(file, "P6\n{width} {height}\n255\n")?;
    for pixel in pixels {
        file.write_all(&pixel.to_be_bytes()[1..])?;
    }
    file.flush()
}

#[cfg(windows)]
struct ViewerSession<'a> {
    host: &'a str,
    port: u16,
    versions: String,
    server_version: String,
    view_only: bool,
    clipboard: bool,
    stats: bool,
    update_peer: Option<ruvnc::update::UpdatePeer>,
    transfer: Option<ruvnc::transfer::FilePeer>,
}

#[cfg(windows)]
fn window(
    mut client: Client,
    pixels: Vec<u32>,
    session: ViewerSession<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let ViewerSession {
        host,
        port,
        versions,
        server_version,
        view_only,
        clipboard,
        stats,
        update_peer,
        transfer,
    } = session;
    use minifb::{ScaleMode, Window, WindowOptions};
    use ruvnc::platform::windows::{
        cursor::RemoteCursor,
        enable_per_monitor_dpi,
        viewer::{
            Command, Controls, enable_smooth_scaling, fit_to_work_area, set_application_icon,
            sync_framebuffer_viewport,
        },
    };
    use ruvnc::rfb::CursorShape;
    use std::net::Shutdown;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    struct Frame {
        width: u16,
        height: u16,
        pixels: Arc<Vec<u32>>,
        cursor: Option<Arc<CursorShape>>,
        sequence: u64,
        encodings: [u64; 6],
        encoding: &'static str,
        link_kbps: Option<f64>,
        quality: Option<u8>,
    }

    impl Frame {
        /// The client's state after an update, with its pixels already copied out.
        fn snapshot(client: &Client, pixels: Vec<u32>, sequence: u64) -> Self {
            Self {
                width: client.width,
                height: client.height,
                pixels: Arc::new(pixels),
                cursor: client.cursor(),
                sequence,
                encodings: client.encoding_counts(),
                encoding: client.image_encoding(),
                link_kbps: client.link_kbps(),
                quality: client.quality(),
            }
        }
    }

    let mut current = Frame::snapshot(&client, pixels, 0);
    enable_per_monitor_dpi();
    // Open a provisional window so the monitor and menu can be measured.
    let mut window = Window::new(
        &versions,
        usize::from(current.width).min(800),
        usize::from(current.height).min(600),
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )?;
    set_application_icon(&window)?;
    enable_smooth_scaling(&window);
    let remote = client.input_sender();
    let sharing = ClipboardSharing::start(&mut client, clipboard, view_only);
    let mut controls = Controls::install(
        &window,
        current.width,
        current.height,
        !view_only,
        update_peer.is_some(),
        sharing.as_ref().map(|sharing| sharing.enabled.clone()),
    )?;
    let traffic = client.traffic();
    let mut cursor = RemoteCursor::install(&window)?;
    cursor.show(current.cursor.clone())?;
    fit_to_work_area(&window, current.width, current.height)?;
    window.set_target_fps(60);
    sync_framebuffer_viewport(&window);
    window.update_with_buffer(
        &current.pixels,
        usize::from(current.width),
        usize::from(current.height),
    )?;

    // Decoding always advances to preserve CopyRect and zlib state. Only presentation can
    // skip superseded frames. Keeping a single slot avoids blocking the network on the UI.
    let pending = Arc::new(Mutex::new(None::<io::Result<Frame>>));
    let producer = pending.clone();
    let shutdown = client.socket().try_clone()?;
    let worker = std::thread::spawn(move || {
        let mut sequence = 0_u64;
        loop {
            match client.update(true) {
                Ok(image) => {
                    sequence += 1;
                    let mut next = producer.lock().unwrap();
                    let mut pixels = next
                        .take()
                        .and_then(Result::ok)
                        .and_then(|frame| Arc::try_unwrap(frame.pixels).ok())
                        .unwrap_or_default();
                    pixels.clear();
                    pixels.extend_from_slice(image);
                    *next = Some(Ok(Frame::snapshot(&client, pixels, sequence)));
                }
                Err(error) => {
                    *producer.lock().unwrap() = Some(Err(error));
                    break;
                }
            }
        }
    });
    let update_peer = update_peer.map(Arc::new);
    let mut updating = None::<std::thread::JoinHandle<io::Result<()>>>;
    let mut connection_error = None;
    let transfer = transfer.filter(|_| !view_only).map(Arc::new);
    let mut transferring = None::<std::thread::JoinHandle<io::Result<()>>>;
    let mut sample = Instant::now();
    let mut previous_bytes = traffic.bytes().1;
    let mut sample_draws = 0u64;
    let mut fps = 0.0;
    let mut speed = 0.0;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let (mut start, mut presented, mut last_sequence) = (Instant::now(), 0_u64, 0_u64);
        let mut last_viewport = None;
        while window.is_open() {
            let next = match pending.lock().unwrap().take() {
                Some(Ok(image)) => Some(image),
                Some(Err(error)) if updating.is_some() => {
                    connection_error = Some(error);
                    None
                }
                Some(Err(error)) => return Err(error.into()),
                None => None,
            };
            if let Some(image) = &next {
                if (image.width, image.height) != (current.width, current.height) {
                    controls.resize(&remote, image.width, image.height);
                }
                cursor.show(image.cursor.clone())?;
            }
            let frame = next.as_ref().unwrap_or(&current);
            let viewport = controls.update_viewport(&frame.pixels)?;
            sync_framebuffer_viewport(&window);
            if next.is_some() || viewport != last_viewport {
                window.update_with_buffer(
                    &frame.pixels,
                    usize::from(frame.width),
                    usize::from(frame.height),
                )?;
                last_viewport = viewport;
                presented += 1;
                sample_draws += 1;
            } else {
                window.update();
            }
            if let Some(image) = next {
                current = image;
            }
            let (sent, received) = traffic.bytes();
            let elapsed = sample.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                fps = sample_draws as f64 / elapsed;
                speed = received.saturating_sub(previous_bytes) as f64 * 0.008 / elapsed;
                sample = Instant::now();
                sample_draws = 0;
                previous_bytes = received;
            }
            if connection_error.is_none()
                && let Err(error) = controls.flush(&remote)
            {
                if updating.is_none() {
                    return Err(error.into());
                }
                connection_error = Some(error);
            }
            match controls.take_command() {
                Some(Command::About) => controls.show_info(
                    "ruVNC About",
                    &format!(
                        "ruVNC Server {server_version} Client {}\n\nVNCライクなリモートソフト\n(c) 2026, 2027 Sekiya Sato\nhttps://github.com/sekiya-sato/",
                        env!("CARGO_PKG_VERSION")
                    ),
                ),
                Some(Command::Status) => {
                    let link = current
                        .link_kbps
                        .map_or_else(|| "測定中".to_owned(), |kbps| format!("{kbps:.0} kbit/s"));
                    let quality = current
                        .quality
                        .map_or_else(|| "可逆".to_owned(), |quality| quality.to_string());
                    let status = format!(
                        "サーバー  {host}\nポート  {port}\n接続状態  接続中\n解像度  {} × {}\nエンコード  {}\nJPEG 画質  {quality}\n受信速度  {speed:.1} kbit/s\n回線の推定  {link}\n表示  {fps:.1} FPS\n\nRFB 送信  {sent} B\nRFB 受信  {received} B\n\n{versions}",
                        current.width, current.height, current.encoding
                    );
                    controls.show_info("ruVNC Status", &status);
                }
                Some(Command::File) if updating.is_none() && transferring.is_none() => {
                    if let Some(peer) = transfer.clone() {
                        match controls.choose_transfer(&peer) {
                            Ok(Some(task)) => {
                                transferring = Some(std::thread::spawn(move || task.run(&peer)))
                            }
                            Ok(None) => (),
                            Err(error) => controls.show_info("ruVNC File", &error.to_string()),
                        }
                    } else {
                        controls.show_info("ruVNC File", "ファイル転送には相互 TLS、双方の ruVNC 0.2.0 以降とサーバーの --enable-file-transfer (サービス登録時も同じ) が必要です。閲覧専用では転送できません。");
                    }
                }
                Some(Command::Update)
                    if updating.is_none()
                        && transferring.is_none()
                        && let Some(peer) = update_peer.clone()
                        && controls.confirm_update() =>
                {
                    updating = Some(
                        std::thread::Builder::new()
                            .name("ruvnc-upload-update".into())
                            .spawn(move || peer.upload())?,
                    );
                }
                Some(Command::Update | Command::File) => {
                    controls.show_info("ruVNC", "処理が終わってからもう一度選択してください。")
                }
                None => (),
            }
            if transferring
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
            {
                let result = transferring
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| io::Error::other("file transfer worker stopped"))?;
                match result {
                    Ok(()) => controls.show_info("ruVNC File", "転送が完了しました。"),
                    Err(error) => {
                        controls.show_info("ruVNC File", &format!("転送に失敗しました。\n{error}"))
                    }
                }
            }
            if updating.as_ref().is_some_and(|worker| worker.is_finished()) {
                let result = updating
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| io::Error::other("update worker stopped"))?;
                controls.show_update_result(&result);
                if result.is_ok() {
                    break;
                }
                if let Some(error) = connection_error.take() {
                    return Err(error.into());
                }
            }
            if stats && start.elapsed().as_secs_f64() >= 2.0 {
                let elapsed = start.elapsed().as_secs_f64();
                eprintln!(
                    "RFB {:.1} updates/s, {:.1} draws/s; Raw/CopyRect/ZRLE/Tight/Cursor/Size totals: {:?}",
                    (current.sequence - last_sequence) as f64 / elapsed,
                    presented as f64 / elapsed,
                    current.encodings,
                );
                (start, presented, last_sequence) = (Instant::now(), 0, current.sequence);
            }
        }
        Ok(())
    })();
    controls.release(&remote);
    let _ = shutdown.shutdown(Shutdown::Both);
    let _ = worker.join();
    drop(sharing);
    if let Some(transfer) = transferring {
        let _ = transfer.join();
    }
    result
}

/// ビューアーのクリップボード共有。ローカルの変更をサーバーへ送り、サーバーのテキストを設定する。
/// 共有をオフにしている間は送受信とも止める。閲覧専用では受信だけ行う。
#[cfg(windows)]
struct ClipboardSharing {
    enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    hub: std::sync::Arc<ruvnc::platform::windows::ClipboardHub>,
    id: u64,
    sender: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl ClipboardSharing {
    fn start(client: &mut Client, enabled: bool, view_only: bool) -> Option<Self> {
        use ruvnc::rfb::LocalClipboard;
        use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering, mpsc};
        use std::time::Duration;

        let hub = ruvnc::platform::windows::clipboard_hub()?;
        let enabled = Arc::new(AtomicBool::new(enabled));
        let (wake, woken) = mpsc::sync_channel(1);
        let id = hub.attach(Box::new(move || {
            let _ = wake.try_send(());
        }));
        let (receiving, local) = (enabled.clone(), hub.clone());
        client.on_clipboard(move |text| {
            if receiving.load(Ordering::Relaxed) {
                local.set_text(id, text);
            }
        });
        let link = client.clipboard_link();
        let (sending, local) = (enabled.clone(), hub.clone());
        // 監視スレッドを止めないよう、送信は別のスレッドで行う。接続した時点のテキストは送らず
        // (サーバーのクリップボードを上書きしない)、次のコピーから送る。
        // メニューで Off から On に戻したときだけ、その時点のテキストを送る。
        let sender = (!view_only).then(|| {
            std::thread::spawn(move || {
                let mut was_enabled = sending.load(Ordering::Relaxed);
                loop {
                    let woke = match woken.recv_timeout(Duration::from_millis(250)) {
                        Ok(()) => true,
                        Err(mpsc::RecvTimeoutError::Timeout) => false,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    let now_enabled = sending.load(Ordering::Relaxed);
                    let result = if now_enabled && (woke || !was_enabled) {
                        link.send(local.text())
                    } else if !now_enabled && was_enabled {
                        link.send(None)
                    } else {
                        Ok(())
                    };
                    if result.is_err() {
                        break;
                    }
                    was_enabled = now_enabled;
                }
            })
        });
        Some(Self {
            enabled,
            hub,
            id,
            sender,
        })
    }
}

#[cfg(windows)]
impl Drop for ClipboardSharing {
    fn drop(&mut self) {
        use ruvnc::rfb::LocalClipboard;
        // 監視をやめると送信スレッドの待ち受けが切れて終わる。
        self.hub.detach(self.id);
        if let Some(sender) = self.sender.take() {
            let _ = sender.join();
        }
    }
}
