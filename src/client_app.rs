use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use ruvnc::rfb::{Client, ClientOptions};

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn std::error::Error>> {
    let target = args.next().unwrap_or_else(|| "127.0.0.1".to_owned());
    if matches!(target.as_str(), "-h" | "--help") {
        println!(
            "ruvnc client [host[:display] | host::port] [--encoding auto|raw|zrle|tight] [--quality 0-9 | --lossless] [--stats] [--password PASSWORD] [--view-only] [--snapshot FILE.ppm]\nTLS: --tls-ca FILE --tls-cert FILE --tls-key FILE [--audio [--audio-port PORT]] [--update-signature FILE | --update-server]"
        );
        return Ok(());
    }
    let mut snapshot = None;
    let mut view_only = false;
    let mut options = ClientOptions::default();
    let mut stats = false;
    let mut password = None;
    let mut tls = ruvnc::session::TlsFiles::default();
    let mut audio = false;
    let mut audio_port = None;
    let mut signature = None;
    let mut update_now = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--encoding" => options.encoding = args.next().ok_or("missing encoding")?.parse()?,
            "--quality" => {
                options.quality = Some(args.next().ok_or("missing JPEG quality")?.parse()?)
            }
            "--lossless" => options.quality = None,
            "--stats" => stats = true,
            "--password" => password = Some(args.next().ok_or("missing VNC password")?),
            "--tls-ca" => tls.ca = Some(args.next().ok_or("missing TLS CA")?.into()),
            "--tls-cert" => tls.cert = Some(args.next().ok_or("missing TLS certificate")?.into()),
            "--tls-key" => tls.key = Some(args.next().ok_or("missing TLS key")?.into()),
            "--audio" => audio = true,
            "--audio-port" => audio_port = Some(args.next().ok_or("missing audio port")?.parse()?),
            "--update-signature" => {
                signature = Some(args.next().ok_or("missing release signature")?.into())
            }
            "--update-server" => update_now = true,
            "--view-only" => view_only = true,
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
        None => ruvnc::read_password()?,
    };
    let (mut client, audio_peer, mut update_peer) = if tls.configured() {
        let connection =
            ruvnc::session::connect_screen(host, port, audio_port, &tls, options, &password)?;
        (connection.client, connection.audio, connection.update)
    } else {
        if audio || signature.is_some() || update_now {
            return Err("audio and server updates require mutual TLS".into());
        }
        (
            Client::with_options(connect_legacy(host, port)?, &password, options)?,
            None,
            None,
        )
    };
    if let Some(peer) = &mut update_peer {
        peer.set_signature(signature);
    }
    let name = client.name.clone();
    client.update(false)?;
    let (width, height) = (client.width, client.height);
    println!("Connected: {width}x{height} RFB framebuffer");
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
        window(client, &name, first, view_only, stats, update_peer)
    }
    #[cfg(not(windows))]
    {
        let _ = (name, view_only, audio_peer);
        Err("the GUI requires Windows; use --snapshot on this platform".into())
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
fn window(
    mut client: Client,
    name: &str,
    pixels: Vec<u32>,
    view_only: bool,
    stats: bool,
    update_peer: Option<ruvnc::update::UpdatePeer>,
) -> Result<(), Box<dyn std::error::Error>> {
    use minifb::{ScaleMode, Window, WindowOptions};
    use ruvnc::platform::windows::{
        cursor::RemoteCursor,
        enable_per_monitor_dpi,
        viewer::{Controls, fit_to_work_area, set_application_icon, sync_framebuffer_viewport},
    };
    use ruvnc::rfb::CursorShape;
    use std::net::Shutdown;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    struct Frame {
        width: u16,
        height: u16,
        pixels: Vec<u32>,
        cursor: Option<Arc<CursorShape>>,
        sequence: u64,
        encodings: [u64; 6],
    }

    let mut current = Frame {
        width: client.width,
        height: client.height,
        pixels,
        cursor: client.cursor(),
        sequence: 0,
        encodings: client.encoding_counts(),
    };
    enable_per_monitor_dpi();
    let mut window = Window::new(
        &format!("RUvnc — {}", name.replace('\0', "")),
        usize::from(current.width).min(1280),
        usize::from(current.height).min(720),
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )?;
    set_application_icon(&window)?;
    let remote = client.input_sender();
    let mut controls = (!view_only || update_peer.is_some())
        .then(|| {
            Controls::install(
                &window,
                current.width,
                current.height,
                !view_only,
                update_peer.is_some(),
            )
        })
        .transpose()?;
    let mut cursor = RemoteCursor::install(&window)?;
    cursor.show(current.cursor.clone())?;
    fit_to_work_area(&window)?;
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
                        .map_or_else(Vec::new, |frame| frame.pixels);
                    pixels.clear();
                    pixels.extend_from_slice(image);
                    *next = Some(Ok(Frame {
                        width: client.width,
                        height: client.height,
                        pixels,
                        cursor: client.cursor(),
                        sequence,
                        encodings: client.encoding_counts(),
                    }));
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
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let (mut start, mut presented, mut last_sequence) = (Instant::now(), 0_u64, 0_u64);
        while window.is_open() {
            sync_framebuffer_viewport(&window);
            let next = pending.lock().unwrap().take();
            if let Some(next) = next {
                let image = match next {
                    Ok(image) => image,
                    Err(error) if updating.is_some() => {
                        connection_error = Some(error);
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                if (image.width, image.height) != (current.width, current.height)
                    && let Some(controls) = &mut controls
                {
                    controls.resize(&remote, image.width, image.height);
                }
                cursor.show(image.cursor.clone())?;
                window.update_with_buffer(
                    &image.pixels,
                    usize::from(image.width),
                    usize::from(image.height),
                )?;
                current = image; // Retain the old painting buffer until minifb switches to the new one.
                presented += 1;
            } else {
                window.update();
            }
            if let Some(controls) = &mut controls {
                if connection_error.is_none()
                    && let Err(error) = controls.flush(&remote)
                {
                    if updating.is_none() {
                        return Err(error.into());
                    }
                    connection_error = Some(error);
                }
                if controls.take_update()
                    && updating.is_none()
                    && let Some(peer) = update_peer.clone()
                    && controls.confirm_update()
                {
                    updating = Some(
                        std::thread::Builder::new()
                            .name("ruvnc-upload-update".into())
                            .spawn(move || peer.upload())?,
                    );
                }
            }
            if updating.as_ref().is_some_and(|worker| worker.is_finished()) {
                let result = updating
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| io::Error::other("update worker stopped"))?;
                if let Some(controls) = &controls {
                    controls.show_update_result(&result);
                }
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
    if let Some(controls) = &mut controls {
        controls.release(&remote);
    }
    let _ = shutdown.shutdown(Shutdown::Both);
    let _ = worker.join();
    result
}
