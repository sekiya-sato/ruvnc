use std::io;
use std::net::{IpAddr, Ipv4Addr, TcpListener};

pub fn run(
    mut args: impl Iterator<Item = String>,
    config: crate::config::ServerConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    // 前面で動くサーバーをダブルクリックしたときは、ログを表示するコンソールを開く。
    #[cfg(windows)]
    ruvnc::platform::windows::console::ensure_console();
    let mut address = config.listen.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let mut port = config.port.unwrap_or(5900);
    let mut display = config.display;
    let mut password = config.password;
    let mut view_only = config.view_only;
    let mut test_pattern = config.test_pattern;
    let mut allow_sas = config.allow_sas;
    let mut prevent_sleep = config.prevent_sleep;
    let mut tls = ruvnc::session::TlsFiles::from(config.tls);
    let mut allowed = config.allow_client;
    let mut explicit_clients = false;
    let mut audio = config.enable_audio;
    let mut service = false;
    let mut service_uninstall = false;
    let mut file_transfer = config.enable_file_transfer;
    let mut audio_port = config.audio_port;
    let mut update_key = config.update_key;
    let mut uac = config.uac;
    let mut secure_desktop = false;

    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--listen" => address = args.next().ok_or("missing IP address")?.parse()?,
            "--port" => port = args.next().ok_or("missing port")?.parse()?,
            "--display" => display = Some(args.next().ok_or("missing display number")?.parse()?),
            "--password" => password = Some(args.next().ok_or("missing VNC password")?),
            "--view-only" => view_only = true,
            "--no-view-only" => view_only = false,
            "--tls-ca" => tls.ca = Some(args.next().ok_or("missing TLS CA")?.into()),
            "--tls-cert" => tls.cert = Some(args.next().ok_or("missing TLS certificate")?.into()),
            "--tls-key" => tls.key = Some(args.next().ok_or("missing TLS key")?.into()),
            "--allow-client" => {
                if !explicit_clients {
                    allowed.clear();
                    explicit_clients = true;
                }
                allowed.push(args.next().ok_or("missing client certificate")?.into())
            }
            "--enable-audio" => audio = true,
            "--no-audio" => {
                audio = false;
                audio_port = None;
            }
            "--enable-file-transfer" => file_transfer = true,
            "--no-file-transfer" => file_transfer = false,
            "--audio-port" => audio_port = Some(args.next().ok_or("missing audio port")?.parse()?),
            "--update-key" => {
                update_key = Some(std::path::PathBuf::from(
                    args.next().ok_or("missing update public key")?,
                ))
            }
            "--test-pattern" => test_pattern = true,
            "--no-test-pattern" => test_pattern = false,
            "--service" => service = true,
            "--service-uninstall" => service_uninstall = true,
            "--uac" => uac = Some(true),
            "--no-uac" => uac = Some(false),
            // 内部用: LocalSystem の補助プロセスが入力デスクトップに追従する。
            "--secure-desktop" => secure_desktop = true,
            "--allow-sas" => allow_sas = true,
            "--no-sas" => allow_sas = false,
            "--prevent-sleep" => prevent_sleep = true,
            "--no-prevent-sleep" => prevent_sleep = false,
            "-h" | "--help" => {
                println!(
                    "ruvnc server [--listen IP] [--port PORT] [--display NUMBER] [--password PASSWORD] [--view-only] [--test-pattern] [--allow-sas] [--prevent-sleep] [--uac|--no-uac] [--service | --service-uninstall]\n--prevent-sleep: keep the PC from sleeping while listening so clients can connect
--uac: run from an administrator console so the viewer can answer UAC prompts (--service uses this by default, like UltraVNC; --no-uac runs the worker as the signed-in user)\nTLS: --tls-ca FILE --tls-cert FILE --tls-key FILE --allow-client CERT [--enable-audio [--audio-port PORT]] [--update-key FILE] [--enable-file-transfer]\nShares the Windows primary display via DXGI. Defaults: 127.0.0.1:5900."
                );
                return Ok(());
            }
            _ => return Err(format!("unknown argument: {argument}").into()),
        }
    }
    // サービスは既定で UltraVNC と同じく SYSTEM 権限でワーカーを動かす。
    // 利用者の権限で動くプロセスは、省電力の待機 (モダンスタンバイ) 中に Windows が一時停止させるため、
    // 待機中のサーバーへ接続できなくなる。--no-uac で従来どおり利用者の権限にできる。
    let uac = uac.unwrap_or(service && !test_pattern);
    if service && service_uninstall {
        return Err("choose either --service or --service-uninstall".into());
    }
    if service_uninstall {
        #[cfg(windows)]
        return Ok(ruvnc::service::uninstall()?);
        #[cfg(not(windows))]
        return Err("Windows service mode requires Windows".into());
    }
    if display == Some(0) || (display.is_some() && test_pattern) {
        return Err("--display needs a positive Windows display number and a live desktop".into());
    }
    if port == 0 {
        return Err("port must be between 1 and 65535".into());
    }
    if (uac || secure_desktop) && test_pattern {
        return Err("--uac requires a live desktop".into());
    }
    if uac && !service && update_key.is_some() {
        return Err("--uac without --service does not support remote updates".into());
    }
    if allow_sas && (test_pattern || view_only) {
        return Err("--allow-sas requires an interactive desktop session".into());
    }

    #[cfg(windows)]
    ruvnc::platform::windows::enable_per_monitor_dpi();
    #[cfg(not(windows))]
    if !test_pattern {
        return Err(
            "DXGI desktop capture requires Windows; use --test-pattern on this platform".into(),
        );
    }

    if audio_port == Some(0) || (audio_port.is_some() && !audio) {
        return Err("--audio-port requires --enable-audio and a nonzero port".into());
    }
    if file_transfer && (!tls.configured() || view_only) {
        return Err("--enable-file-transfer requires mutual TLS and an interactive server".into());
    }
    let password = match password.or_else(ruvnc::update::restart_password) {
        Some(value) => value,
        None => {
            ruvnc::prompt_password("サーバーの VNC パスワードを設定してください (1～8 文字)。")?
        }
    };
    let vnc_password = ruvnc::rfb::Password::new(password.as_bytes())?;
    if service || uac {
        #[cfg(windows)]
        {
            if service {
                // 別のフォルダーから実行したときは、EXE と参照ファイルを %ProgramFiles%\ruVNC へ配置し、
                // 以降はインストール先のファイル名で登録する。
                let mut paths: Vec<&mut std::path::PathBuf> = [
                    tls.ca.as_mut(),
                    tls.cert.as_mut(),
                    tls.key.as_mut(),
                    update_key.as_mut(),
                ]
                .into_iter()
                .flatten()
                .chain(allowed.iter_mut())
                .collect();
                let sources: Vec<std::path::PathBuf> =
                    paths.iter().map(|p| p.to_path_buf()).collect();
                let sources: Vec<&std::path::Path> = sources.iter().map(|p| p.as_path()).collect();
                let names = ruvnc::service::stage(&sources)?;
                for (path, name) in paths.iter_mut().zip(names) {
                    **path = name;
                }
            }
            // サービスは実行ファイルの隣のファイルだけを、UAC 補助プロセスは絶対パスを使う。
            let file = |path: &std::path::Path| -> io::Result<String> {
                if service {
                    ruvnc::service::adjacent_file(path)
                } else {
                    std::path::absolute(path)?
                        .into_os_string()
                        .into_string()
                        .map_err(|_| io::Error::other("path is not Unicode"))
                }
            };
            let mut options = vec![
                "--listen".into(),
                address.to_string(),
                "--port".into(),
                port.to_string(),
                "--password".into(),
                password,
            ];
            for (enabled, flag) in [
                (audio, "--enable-audio"),
                (file_transfer, "--enable-file-transfer"),
                (view_only, "--view-only"),
                (test_pattern, "--test-pattern"),
                (allow_sas, "--allow-sas"),
                (prevent_sleep, "--prevent-sleep"),
                (uac || secure_desktop, "--secure-desktop"),
            ] {
                if enabled {
                    options.push(flag.into());
                }
            }
            if let Some(number) = display {
                options.extend(["--display".into(), number.to_string()]);
            }
            if let Some(port) = audio_port {
                options.extend(["--audio-port".into(), port.to_string()]);
            }
            for (flag, path) in [
                ("--tls-ca", tls.ca.as_deref()),
                ("--tls-cert", tls.cert.as_deref()),
                ("--tls-key", tls.key.as_deref()),
                ("--update-key", update_key.as_deref()),
            ] {
                if let Some(path) = path {
                    options.extend([flag.into(), file(path)?]);
                }
            }
            for path in &allowed {
                options.extend(["--allow-client".into(), file(path)?]);
            }
            if !service {
                return Ok(ruvnc::uac::run_console(options)?);
            }
            return Ok(ruvnc::service::install(options, update_key.as_deref())?);
        }
        #[cfg(not(windows))]
        return Err("Windows service mode requires Windows".into());
    }
    let password = vnc_password;
    // 待ち受け中に PC がスリープすると接続できなくなる。指定時だけスリープを防ぐ (モニターの消灯は止めない)。
    #[cfg(windows)]
    if prevent_sleep && !test_pattern {
        ruvnc::platform::windows::keep_system_awake();
    }
    let desktop = ruvnc::rfb::SharedDesktop::new(move || {
        if test_pattern {
            Ok(ruvnc::rfb::test_desktop())
        } else {
            open_desktop(view_only, allow_sas, display, secure_desktop)
        }
    });
    if tls.configured() {
        let policy = update_key
            .as_deref()
            .map(ruvnc::update::Policy::read)
            .transpose()?;
        return Ok(ruvnc::session::serve(
            ruvnc::session::ServerOptions {
                address: (address, port).into(),
                audio_port,
                files: tls,
                allowed,
                audio,
                file_transfer,
                // SYSTEM で動く --uac のワーカーは、ファイルを SYSTEM 権限で読み書きしない。
                file_transfer_as_user: secure_desktop,
                password,
                update: policy,
            },
            move || desktop.connect(),
        )?);
    }
    if audio || update_key.is_some() || !allowed.is_empty() {
        return Err("audio, remote updates and client certificates require mutual TLS".into());
    }

    let listener = TcpListener::bind((address, port))?;
    ruvnc::update::mark_ready()?;
    ruvnc::log_info!(
        "RFB {} listening on {}",
        if test_pattern {
            "test screen"
        } else {
            "desktop"
        },
        listener.local_addr()?
    );
    let desktop = std::sync::Arc::new(desktop);
    let password = std::sync::Arc::new(password);
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(ruvnc::rfb::MAX_CONNECTIONS));
    for connection in listener.incoming() {
        let stream = connection?;
        let peer = stream.peer_addr()?;
        let who = ruvnc::log::endpoints(peer, stream.local_addr().ok());
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            ruvnc::log_error!("{who}: rejected (too many connections)");
            continue;
        };
        ruvnc::log_info!("{who}: screen connected (RFB without TLS)");
        let desktop = desktop.clone();
        let password = password.clone();
        std::thread::Builder::new()
            .name("ruvnc-rfb".into())
            .spawn(move || {
                let _slot = slot;
                let started = std::time::Instant::now();
                let mut first = true;
                let result = ruvnc::rfb::serve(
                    stream,
                    &password,
                    || desktop.connect(),
                    || {
                        if first {
                            ruvnc::log_info!("{who}: sent first framebuffer");
                            first = false;
                        }
                    },
                );
                let elapsed = started.elapsed().as_secs_f64();
                match result {
                    Ok(()) => ruvnc::log_info!("{who}: screen closed ({elapsed:.1}s)"),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof
                        ) =>
                    {
                        ruvnc::log_info!("{who}: screen closed by peer ({elapsed:.1}s)")
                    }
                    Err(error) => {
                        ruvnc::log_error!("{who}: screen failed ({elapsed:.1}s): {error}")
                    }
                }
            })?;
    }
    Ok(())
}

fn open_desktop(
    view_only: bool,
    allow_sas: bool,
    display: Option<u32>,
    secure_desktop: bool,
) -> io::Result<Box<dyn ruvnc::rfb::Desktop + Send>> {
    #[cfg(windows)]
    {
        if secure_desktop {
            return Ok(Box::new(ruvnc::platform::windows::SecureCapture::open(
                view_only, allow_sas, display,
            )?));
        }
        Ok(Box::new(
            ruvnc::platform::windows::Capture::open_for_client(view_only, allow_sas, display)?,
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = (view_only, allow_sas, display, secure_desktop);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "DXGI requires Windows",
        ))
    }
}
