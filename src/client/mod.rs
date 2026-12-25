#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod agent;
#[cfg(windows)]
mod file_mode;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod frames;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod portable;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
mod wake;
#[cfg(windows)]
mod windows;

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use crate::config::{DEFAULT_TARGET, ClientConfig, ClientSection, Config, Protocol};
use ruvnc::brynhildr;
use ruvnc::remote::Client;
use ruvnc::rfb::{self, ClientOptions};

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
            "ruvnc client [NAME | host[:display] | host::port] [--protocol ruvnc|brynhildr] [--encoding auto|raw|zrle|tight|gpu] [--quality 0-9 | --lossless] [--adaptive-quality|--no-adaptive-quality] [--min-quality 0-9] [--stats|--no-stats] [--log-file FILE] [--password PASSWORD] [--view-only|--no-view-only] [--clipboard|--no-clipboard] [--name NAME] [--mcp|--no-mcp] [--snapshot FILE.ppm]\nTLS: --tls-ca FILE --tls-cert FILE --tls-key FILE [--audio [--audio-port PORT] [--video-delay off|auto|auto-bt-small|auto-bt-medium|auto-bt-large|MS] | --no-audio] [--update-signature FILE | --update-server]\nNAME is the name of an entry in client.connections. --mcp lets AI tools control this viewer through \"ruvnc mcp\".\n--protocol brynhildr connects to Brynhildr 2 in public mode (port 55500 by default; host:port also works; not encrypted)."
        );
        return Ok(());
    }
    // 設定にない接続先か。引数で接続先を書かなければ、設定の接続先を使う。
    let mut unlisted = !config.as_ref().is_some_and(|section| {
        target_override
            .as_deref()
            .is_none_or(|target| configured(section, target))
    });
    let Some(config) = select_configuration(config, target_override.as_deref())? else {
        return Ok(());
    };
    // ファイル転送モードで前回の起動中に受け取った一時フォルダーを消す。
    ruvnc::transfer::mark_viewer_started();
    #[cfg(windows)]
    let remember_target = target_override.is_none();
    let mut profile_name = config.name.filter(|name| !name.trim().is_empty());
    let target = config
        .target
        .unwrap_or_else(|| DEFAULT_TARGET.to_owned());
    let mut protocol = config.protocol;
    let mut snapshot = None;
    let mut view_only = config.view_only;
    // 起動引数で決めた値。前の接続で覚えた値より優先する。
    let mut clipboard = None;
    let mut video_delay = None;
    let mut video_delay_media_only = None;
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
    let mut mcp = config.mcp;
    let mut log_file = config.log_file;
    let mut saved_password = config.password;
    let mut password = None;
    let mut tls = ruvnc::session::TlsFiles::from(config.tls);
    let mut audio = config.audio;
    let mut audio_port = config.audio_port;
    let configured_delay = config
        .video_delay
        .as_ref()
        .map(|value| value.choice())
        .transpose()?
        .unwrap_or_default();
    let mut signature = config.update_signature;
    let mut update_now = false;
    #[cfg(windows)]
    let transfer_warn = config
        .transfer_warn_mb
        .unwrap_or(DEFAULT_TRANSFER_WARN_MB)
        .saturating_mul(1 << 20);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--protocol" => {
                let chosen = args.next().ok_or("missing protocol")?.parse()?;
                if chosen != protocol {
                    // 設定とは別の接続先として扱い、設定のパスワードも送らない。
                    protocol = chosen;
                    unlisted = true;
                    saved_password = None;
                }
            }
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
            "--name" => profile_name = Some(args.next().ok_or("missing connection name")?),
            "--mcp" => mcp = true,
            "--no-mcp" => mcp = false,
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
            "--video-delay" => {
                video_delay = Some(args.next().ok_or("missing video delay")?.parse()?)
            }
            "--video-delay-media-only" => video_delay_media_only = Some(true),
            "--no-video-delay-media-only" => video_delay_media_only = Some(false),
            "--update-signature" => {
                signature = Some(args.next().ok_or("missing release signature")?.into())
            }
            "--update-server" => update_now = true,
            "--view-only" => view_only = true,
            "--no-view-only" => view_only = false,
            "--clipboard" => clipboard = Some(true),
            "--no-clipboard" => clipboard = Some(false),
            "--snapshot" => snapshot = Some(args.next().ok_or("missing snapshot path")?),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    if options.quality.is_some_and(|value| value > 9) || options.min_quality > 9 {
        return Err("quality and min_quality must be 0–9".into());
    }
    #[cfg(windows)]
    let remembered = if snapshot.is_none() && !update_now {
        memory::settings(profile_name.as_deref().unwrap_or(&target))
    } else {
        memory::Settings::default()
    };
    #[cfg(windows)]
    {
        clipboard = clipboard.or(remembered.clipboard);
        video_delay = video_delay.or(remembered
            .video_delay
            .as_deref()
            .and_then(|value| value.parse().ok()));
        video_delay_media_only = video_delay_media_only.or(remembered.video_delay_media_only);
    }
    let clipboard = clipboard.or(config.clipboard).unwrap_or(true);
    let video_delay = video_delay.unwrap_or(configured_delay);
    let video_delay_media_only = video_delay_media_only.unwrap_or(config.video_delay_media_only);
    if let Some(path) = &log_file {
        ruvnc::log::set_file(path)?;
        ruvnc::log_info!(
            "ruVNC client {} {}: connecting to {target}",
            env!("CARGO_PKG_VERSION"),
            env!("RUVNC_BUILD_TIME")
        );
    }
    Config::log_ignored(ignored);
    let (host, port) = target_address(&target, protocol)?;
    if mcp && unlisted && snapshot.is_none() && !update_now {
        approve(&target)?;
    }
    if audio_port == Some(0) || (audio_port.is_some() && !audio) || (audio && snapshot.is_some()) {
        return Err("audio requires --audio, a nonzero port, and an interactive viewer".into());
    }
    #[cfg(not(windows))]
    if audio {
        return Err("audio playback requires Windows; use --no-audio".into());
    }
    if protocol == Protocol::Brynhildr {
        if cfg!(not(windows)) {
            return Err("the brynhildr protocol requires Windows".into());
        }
        if tls.configured() || audio || signature.is_some() || update_now {
            return Err("the brynhildr protocol does not support TLS, audio or server updates".into());
        }
        if !matches!(options.encoding, rfb::Encoding::Auto) {
            return Err("the brynhildr protocol does not support --encoding".into());
        }
    }
    let (kind, limit) = match protocol {
        Protocol::Ruvnc => ("VNC", ruvnc::MAX_VNC_PASSWORD),
        Protocol::Brynhildr => ("Brynhildr", brynhildr::MAX_PASSWORD),
    };
    let password = match password.or(saved_password) {
        Some(value) => value,
        None => ruvnc::read_password(&target, kind, limit)?,
    };
    let (mut client, audio_peer, mut update_peer, transfer, server_version) = if protocol
        == Protocol::Brynhildr
    {
        let password = brynhildr::Password::new(password.as_bytes())?;
        let stream = connect_legacy(host, port)?;
        // 可逆の方式はないので、最高画質で代える。
        let quality = options.quality.unwrap_or(9);
        let client = brynhildr::Client::new(stream, &password, quality, view_only)?;
        let version = Some("Brynhildr".to_owned());
        (Client::from(client), None, None, None, version)
    } else if tls.configured() {
        let password = rfb::Password::new(password.as_bytes())?;
        let connection =
            ruvnc::session::connect_screen(host, port, audio_port, &tls, options, &password)?;
        (
            Client::from(connection.client),
            connection.audio,
            connection.update,
            connection.transfer,
            connection.server_version,
        )
    } else {
        if audio || signature.is_some() || update_now {
            return Err("audio and server updates require mutual TLS".into());
        }
        let password = rfb::Password::new(password.as_bytes())?;
        let stream = connect_legacy(host, port)?;
        let client = rfb::Client::with_options(stream, &password, options)?;
        let version = legacy_version(&client.name).map(str::to_owned);
        (
            Client::from(client),
            None,
            None,
            None,
            version,
        )
    };
    if let Some(peer) = &mut update_peer {
        peer.set_signature(signature);
    }
    let server_version = server_version.unwrap_or_else(|| "取得不可".into());
    let versions = format!(
        "ruVNC  Server {server_version}  Client {}",
        env!("CARGO_PKG_VERSION")
    );
    let connection = profile_name.as_deref().unwrap_or(&target);
    let title = window_title(&server_version, connection);
    client.update(false)?;
    let (width, height) = (client.width(), client.height());
    ruvnc::log_info!("Connected: {width}x{height} {kind} framebuffer | {versions}");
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
        let _reconnect = match protocol {
            Protocol::Ruvnc if remember_target => windows::ReconnectTarget::save(&target),
            // 同じホストの VNC の設定と取り違えないよう、ポートまで書く。
            Protocol::Brynhildr if remember_target && !unlisted => {
                windows::ReconnectTarget::save(&format!("{host}::{port}"))
            }
            _ => None,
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
                connection,
                title,
                versions,
                server_version,
                transfer_warn,
                view_only,
                audio_playback: audio_playback.as_ref(),
                video_delay,
                video_delay_media_only,
                clipboard,
                mcp,
                stats,
                update_peer,
                transfer,
                remembered,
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
        portable::window(client, connection, &title, view_only, mcp, stats)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (
            title,
            versions,
            view_only,
            clipboard,
            mcp,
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
    // 起動引数の接続先は、設定の接続先より優先する。
    let given = |config: ClientConfig| ClientConfig {
        target: target.map(str::to_owned).or(config.target.clone()),
        ..config
    };
    let mut choices = match config {
        None => return Ok(Some(given(ClientConfig::default()))),
        Some(ClientSection::Single(client)) if target.is_some_and(|name| named(&client, name)) => {
            return Ok(Some(*client));
        }
        Some(ClientSection::Single(client)) => return Ok(Some(given(*client))),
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
        addresses.push(target_address(address, entry.protocol)?);
    }
    if let Some(target) = target {
        if let Some(index) = choices.iter().position(|entry| named(entry, target)) {
            return Ok(Some(choices.remove(index)));
        }
        // ポートの既定値が違うので、既定の通信方式の接続先を先に探す。
        let position = [Protocol::Ruvnc, Protocol::Brynhildr]
            .into_iter()
            .find_map(|protocol| {
                let (host, port) = target_address(target, protocol).ok()?;
                choices
                    .iter()
                    .zip(&addresses)
                    .position(|(entry, (name, number))| {
                        entry.protocol == protocol
                            && host.eq_ignore_ascii_case(name)
                            && port == *number
                    })
            });
        return Ok(Some(given(position.map_or_else(
            ClientConfig::default,
            |index| choices.remove(index),
        ))));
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
                let protocol = if config.protocol == Protocol::Brynhildr {
                    "Brynhildr"
                } else if config.tls.ca.is_some()
                    || config.tls.cert.is_some()
                    || config.tls.key.is_some()
                {
                    "ruVNC / TLS"
                } else {
                    "VNC"
                };
                let label = config.label();
                format!("{label}\n{address}  ·  {protocol}")
            })
            .collect::<Vec<_>>();
        let wake = choices
            .iter()
            .map(|config| config.wake_mac.is_some())
            .collect::<Vec<_>>();
        let send = |index: usize| {
            let config = &choices[index];
            let mac = config.wake_mac.as_deref().unwrap_or_default();
            match wake::send(mac, config.wake_broadcast) {
                Ok(()) => format!("{} に WOL を送信しました。", config.label()),
                Err(error) => format!("{} に WOL を送信できません: {error}", config.label()),
            }
        };
        let last = memory::last_connection()
            .and_then(|name| choices.iter().position(|config| config.label() == name));
        let selected =
            ruvnc::platform::windows::viewer::choose_connection(&labels, &wake, last, &send)?;
        if let Some(index) = selected {
            memory::save_last_connection(choices[index].label());
        }
        Ok(selected.map(|index| choices.remove(index)))
    }
    #[cfg(not(windows))]
    Err("give the target explicitly when multiple connections are configured".into())
}

/// 設定に、この接続名か接続先があるか。
pub(crate) fn configured(section: &ClientSection, target: &str) -> bool {
    section.connections().iter().any(|entry| {
        named(entry, target)
            || target_address(target, entry.protocol).is_ok_and(|(host, port)| {
                let own = entry.target.as_deref().unwrap_or(DEFAULT_TARGET);
                target_address(own, entry.protocol)
                    .is_ok_and(|(own, number)| host.eq_ignore_ascii_case(own) && port == number)
            })
    })
}

/// 起動引数の接続先として使えるか。
pub(crate) fn check_target(target: &str) -> Result<(), Box<dyn std::error::Error>> {
    if target.starts_with('-') || target.contains(|c: char| c.is_control() || c.is_whitespace()) {
        return Err("invalid connection target".into());
    }
    target_address(target, Protocol::default()).map(drop)
}

/// 設定にない接続先を AI 操作つきで開く前に、必ず利用者の承認を得る。省略する方法は設けない。
#[cfg(windows)]
fn approve(target: &str) -> io::Result<()> {
    let message = format!(
        "設定 (ruvnc.json) にない接続先へ接続し、AI (MCP) による操作を許可しようとしています。\n\n接続先: {target}\n\n画面の内容が AI に送られ、キーボードとマウスの操作ができるようになります。心当たりがなければ「いいえ」を選んでください。\n\n接続を許可しますか？"
    );
    if ruvnc::platform::windows::confirm(&message) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the user declined AI control of a target that is not in ruvnc.json",
        ))
    }
}

#[cfg(not(windows))]
fn approve(_target: &str) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "AI control of a target that is not in ruvnc.json needs approval, which is only available on Windows; add the target to ruvnc.json",
    ))
}

/// 設定の接続名 `name` を指定されたか。
fn named(config: &ClientConfig, name: &str) -> bool {
    config
        .name
        .as_deref()
        .is_some_and(|own| !own.trim().is_empty() && own.trim() == name.trim())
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

/// 接続先のホストとポート。`host:N` は、VNC ではディスプレイ番号、Brynhildr ではポート番号。
fn target_address(
    target: &str,
    protocol: Protocol,
) -> Result<(&str, u16), Box<dyn std::error::Error>> {
    let brynhildr = protocol == Protocol::Brynhildr;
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
        if brynhildr {
            value.parse()?
        } else {
            5900_u16
                .checked_add(value.parse()?)
                .ok_or("display number is too large")?
        }
    } else if suffix.is_empty() {
        if brynhildr {
            brynhildr::DEFAULT_PORT
        } else {
            5900
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn select(json: &str, target: &str) -> ClientConfig {
        let section = serde_json::from_str(json).unwrap();
        select_configuration(Some(section), Some(target))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn ports_follow_the_protocol() {
        for (target, protocol, port) in [
            ("a", Protocol::Ruvnc, 5900),
            ("a:1", Protocol::Ruvnc, 5901),
            ("a::5901", Protocol::Ruvnc, 5901),
            ("a", Protocol::Brynhildr, 55500),
            ("a:55501", Protocol::Brynhildr, 55501),
            ("a::55501", Protocol::Brynhildr, 55501),
        ] {
            assert_eq!(target_address(target, protocol).unwrap(), ("a", port));
        }
    }

    #[test]
    fn a_connection_can_be_chosen_by_name_or_address() {
        let list = r#"{ "connections": [
            { "name": "作業 PC", "target": "192.0.2.10::5901", "quality": 3 },
            { "name": "b", "target": "192.0.2.11", "mcp": true }
        ] }"#;
        let named = select(list, "作業 PC");
        assert_eq!(named.target.as_deref(), Some("192.0.2.10::5901"));
        assert_eq!(named.quality, Some(3));
        let addressed = select(list, "192.0.2.11:0");
        assert_eq!(addressed.target.as_deref(), Some("192.0.2.11:0"));
        assert!(addressed.mcp);
        let other = select(list, "192.0.2.12");
        assert_eq!(other.target.as_deref(), Some("192.0.2.12"));
        assert_eq!((other.name, other.quality), (None, None));
        // 一覧にない接続先を AI 操作つきで開くときは、承認が要る。
        let section: ClientSection = serde_json::from_str(list).unwrap();
        for listed in ["作業 PC", "192.0.2.10::5901", "192.0.2.11"] {
            assert!(configured(&section, listed), "{listed}");
        }
        for other in ["192.0.2.10", "192.0.2.12", "c"] {
            assert!(!configured(&section, other), "{other}");
        }
        assert!(check_target("--mcp").is_err() && check_target("a b").is_err());

        // 同じホストでは既定の通信方式を優先し、ポートが合えば Brynhildr の設定を使う。
        let mixed = r#"{ "connections": [
            { "name": "bryn", "protocol": "brynhildr", "target": "192.0.2.10" },
            { "name": "vnc", "target": "192.0.2.10" },
            { "name": "only", "protocol": "brynhildr", "target": "192.0.2.20:55501" }
        ] }"#;
        for (target, name) in [
            ("192.0.2.10", "vnc"),
            ("192.0.2.10::55500", "bryn"),
            ("192.0.2.20::55501", "only"),
        ] {
            assert_eq!(select(mixed, target).name.as_deref(), Some(name));
        }
        assert_eq!(select(mixed, "bryn").protocol, Protocol::Brynhildr);
        assert_eq!(select(mixed, "192.0.2.30").protocol, Protocol::Ruvnc);

        let single = r#"{ "name": "one", "target": "192.0.2.10" }"#;
        assert_eq!(select(single, "one").target.as_deref(), Some("192.0.2.10"));
        assert_eq!(select(single, "two").target.as_deref(), Some("two"));
    }
}
