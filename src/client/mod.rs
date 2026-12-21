#[cfg(windows)]
mod file_mode;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod frames;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod portable;
mod wake;
#[cfg(windows)]
mod windows;

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use crate::config::{ClientConfig, ClientSection, Config};
use ruvnc::rfb::{Client, ClientOptions};

pub fn run(
    args: impl Iterator<Item = String>,
    config: Option<ClientSection>,
    ignored: &[String],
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
            "ruvnc client [host[:display] | host::port] [--encoding auto|raw|zrle|tight|gpu] [--quality 0-9 | --lossless] [--adaptive-quality|--no-adaptive-quality] [--min-quality 0-9] [--stats|--no-stats] [--log-file FILE] [--password PASSWORD] [--view-only|--no-view-only] [--clipboard|--no-clipboard] [--snapshot FILE.ppm]\nTLS: --tls-ca FILE --tls-cert FILE --tls-key FILE [--audio [--audio-port PORT] [--video-delay off|auto|auto-bt-small|auto-bt-medium|auto-bt-large|MS] | --no-audio] [--update-signature FILE | --update-server]\nWake-on-LAN: --wake MAC | --no-wake"
        );
        return Ok(());
    }
    let Some(config) = select_configuration(config, target_override.as_deref())? else {
        return Ok(());
    };
    // ファイル転送モードで前回の起動中に受け取った一時フォルダーを消す。
    ruvnc::transfer::mark_viewer_started();
    #[cfg(windows)]
    let remember_target = target_override.is_none();
    let profile_name = config.name.filter(|name| !name.trim().is_empty());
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
        adaptive_quality: !config.lossless
            && config.adaptive_quality.unwrap_or(config.quality.is_none()),
        min_quality: config
            .min_quality
            .unwrap_or(ClientOptions::default().min_quality),
    };
    let mut stats = config.stats;
    let mut log_file = config.log_file;
    let mut password = config.password;
    let mut tls = ruvnc::session::TlsFiles::from(config.tls);
    let mut audio = config.audio;
    let mut audio_port = config.audio_port;
    let mut video_delay = config
        .video_delay
        .as_ref()
        .map(|value| value.choice())
        .transpose()?
        .unwrap_or_default();
    let mut video_delay_media_only = config.video_delay_media_only;
    let mut signature = config.update_signature;
    let mut update_now = false;
    let mut wake_mac = config.wake_mac;
    let mut wake_command = config.wake_command;
    #[cfg(windows)]
    let transfer_warn = config
        .transfer_warn_mb
        .unwrap_or(DEFAULT_TRANSFER_WARN_MB)
        .saturating_mul(1 << 20);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--encoding" => options.encoding = args.next().ok_or("missing encoding")?.parse()?,
            "--quality" => {
                options.quality = Some(args.next().ok_or("missing JPEG quality")?.parse()?);
                options.adaptive_quality = false;
            }
            "--lossless" => options.quality = None,
            "--adaptive-quality" => options.adaptive_quality = true,
            "--no-adaptive-quality" => options.adaptive_quality = false,
            "--min-quality" => {
                options.min_quality = args.next().ok_or("missing minimum JPEG quality")?.parse()?
            }
            "--log-file" => log_file = Some(args.next().ok_or("missing log file")?.into()),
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
            "--video-delay" => video_delay = args.next().ok_or("missing video delay")?.parse()?,
            "--video-delay-media-only" => video_delay_media_only = true,
            "--no-video-delay-media-only" => video_delay_media_only = false,
            "--update-signature" => {
                signature = Some(args.next().ok_or("missing release signature")?.into())
            }
            "--update-server" => update_now = true,
            "--view-only" => view_only = true,
            "--no-view-only" => view_only = false,
            "--clipboard" => clipboard = true,
            "--no-clipboard" => clipboard = false,
            "--snapshot" => snapshot = Some(args.next().ok_or("missing snapshot path")?),
            "--wake" => wake_mac = Some(args.next().ok_or("missing MAC address")?),
            "--no-wake" => {
                wake_mac = None;
                wake_command.clear();
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    if options.quality.is_some_and(|value| value > 9) || options.min_quality > 9 {
        return Err("quality and min_quality must be 0–9".into());
    }
    if let Some(path) = &log_file {
        ruvnc::log::set_file(path)?;
        ruvnc::log_info!(
            "ruVNC client {} {}: connecting to {target}",
            env!("CARGO_PKG_VERSION"),
            env!("RUVNC_BUILD_TIME")
        );
    }
    Config::log_ignored(ignored);
    let (host, port) = target_address(&target)?;
    let wake_wait = config.wake_wait.unwrap_or(wake::DEFAULT_WAIT);
    if !(1..=wake::MAX_WAIT).contains(&wake_wait) {
        return Err(format!("wake_wait must be 1–{} seconds", wake::MAX_WAIT).into());
    }
    let wake = wake::Wake {
        mac: wake_mac.as_deref().map(wake::parse_mac).transpose()?,
        broadcast: config
            .wake_broadcast
            .unwrap_or(std::net::Ipv4Addr::BROADCAST.into()),
        command: wake_command,
        wait: Duration::from_secs(wake_wait),
    };
    if audio_port == Some(0) || (audio_port.is_some() && !audio) || (audio && snapshot.is_some()) {
        return Err("audio requires --audio, a nonzero port, and an interactive viewer".into());
    }
    #[cfg(not(windows))]
    if audio {
        return Err("audio playback requires Windows; use --no-audio".into());
    }
    let password = match password {
        Some(value) => ruvnc::rfb::Password::new(value.as_bytes())?,
        None => ruvnc::read_password(&target)?,
    };
    let (mut client, audio_peer, mut update_peer, transfer, tls_version) = if tls.configured() {
        let connection = wake.connect(|| {
            ruvnc::session::connect_screen(host, port, audio_port, &tls, options, &password)
        })?;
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
            Client::with_options(
                wake.connect(|| connect_legacy(host, port))?,
                &password,
                options,
            )?,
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
    let title = window_title(&server_version, profile_name.as_deref().unwrap_or(&target));
    client.update(false)?;
    let (width, height) = (client.width, client.height);
    ruvnc::log_info!("Connected: {width}x{height} RFB framebuffer | {versions}");
    if stats {
        ruvnc::log_info!(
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
        let _reconnect = if remember_target {
            windows::ReconnectTarget::save(&target)
        } else {
            None
        };
        let server_version = match client.server_build_time() {
            Some(time) => format!("{server_version} {time}"),
            None => server_version,
        };
        let first = client.pixels().to_vec();
        let audio_playback = if audio {
            // 閲覧のみでも再生状態は受け取る (映像遅延の「再生中のみ」で使う)。メディアの
            // 操作は、閲覧のみならウィンドウに結び付けないので送らない。
            Some(ruvnc::audio::Playback::start(
                audio_peer.ok_or("server audio is disabled")?,
                true,
            )?)
        } else {
            None
        };
        windows::window(
            client,
            first,
            windows::ViewerSession {
                host,
                port,
                title,
                versions,
                server_version,
                transfer_warn,
                view_only,
                audio_playback: audio_playback.as_ref(),
                video_delay,
                video_delay_media_only,
                clipboard,
                stats,
                update_peer,
                transfer,
            },
        )
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = (
            clipboard,
            audio_peer,
            transfer,
            versions,
            video_delay,
            video_delay_media_only,
        );
        portable::window(client, &title, view_only, stats)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (
            title,
            versions,
            view_only,
            clipboard,
            audio_peer,
            transfer,
            video_delay,
            video_delay_media_only,
        );
        Err("the GUI is unavailable on this platform; use --snapshot".into())
    }
}

/// この大きさ (MiB) 以上のファイル転送は、始める前に確かめる。
#[cfg(windows)]
const DEFAULT_TRANSFER_WARN_MB: u64 = 1024;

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

/// Window title: app name, server/client versions, then the connection's name or target.
fn window_title(server_version: &str, destination: &str) -> String {
    format!(
        "ruVNC (sv {server_version} cl {}) {destination}",
        env!("CARGO_PKG_VERSION")
    )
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
