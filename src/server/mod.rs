use std::io;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;

use ruvnc::session::TlsFiles;

type AppResult = Result<(), Box<dyn std::error::Error>>;

const USAGE: &str = "ruvnc server [--listen IP] [--port PORT] [--display NUMBER] [--password PASSWORD] [--view-only] [--test-pattern] [--allow-sas] [--prevent-sleep] [--uac|--no-uac] [--service | --service-uninstall]
--prevent-sleep: keep the PC from sleeping while listening so clients can connect
--gpu-kbps N: enable experimental GPU H.264 video with the specified target bitrate (kbit/s)
--uac: run from an administrator console so the viewer can answer UAC prompts (--service uses this by default, like UltraVNC; --no-uac runs the worker as the signed-in user)
TLS: --tls-ca FILE --tls-cert FILE --tls-key FILE [--enable-audio [--audio-port PORT]] [--update-key FILE] [--enable-file-transfer]
Web client: --web-port PORT [--web-root DIR] (listens on 127.0.0.1 only, for an SSH tunnel)
Shares the Windows primary display via DXGI. Defaults: 127.0.0.1:5900.";

/// `ruvnc server` の設定。`ruvnc.json` の値をコマンドライン引数で上書きしたもの。
struct ServerArgs {
    address: IpAddr,
    port: u16,
    display: Option<u32>,
    password: Option<String>,
    view_only: bool,
    test_pattern: bool,
    allow_sas: bool,
    prevent_sleep: bool,
    tls: TlsFiles,
    legacy_allow_client: bool,
    audio: bool,
    audio_port: Option<u16>,
    file_transfer: bool,
    update_key: Option<PathBuf>,
    gpu_kbps: Option<u32>,
    /// Web クライアント用の待ち受けポート (127.0.0.1 固定)。
    web_port: Option<u16>,
    web_root: Option<PathBuf>,
    /// SYSTEM 権限の補助プロセス (UAC の画面も扱う) で動かす。
    uac: bool,
    /// 内部用: LocalSystem の補助プロセスが入力デスクトップに追従する。
    secure_desktop: bool,
    service: bool,
    service_uninstall: bool,
}

impl ServerArgs {
    /// 引数を解釈する。`--help` のときは使い方を表示して `None` を返す。
    fn parse(
        mut args: impl Iterator<Item = String>,
        config: crate::config::ServerConfig,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let mut uac = config.uac;
        let mut this = Self {
            address: config.listen.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            port: config.port.unwrap_or(5900),
            display: config.display,
            password: config.password,
            view_only: config.view_only,
            test_pattern: config.test_pattern,
            allow_sas: config.allow_sas,
            prevent_sleep: config.prevent_sleep,
            tls: TlsFiles::from(config.tls),
            legacy_allow_client: !config.allow_client.is_empty(),
            audio: config.enable_audio,
            audio_port: config.audio_port,
            file_transfer: config.enable_file_transfer,
            update_key: config.update_key,
            gpu_kbps: config.gpu_kbps,
            web_port: config.web_port,
            web_root: config.web_root,
            uac: false,
            secure_desktop: false,
            service: false,
            service_uninstall: false,
        };
        while let Some(argument) = args.next() {
            let mut value = |name: &str| args.next().ok_or(format!("missing {name}"));
            match argument.as_str() {
                "--listen" => this.address = value("IP address")?.parse()?,
                "--port" => this.port = value("port")?.parse()?,
                "--display" => this.display = Some(value("display number")?.parse()?),
                "--password" => this.password = Some(value("VNC password")?),
                "--view-only" => this.view_only = true,
                "--no-view-only" => this.view_only = false,
                "--tls-ca" => this.tls.ca = Some(value("TLS CA")?.into()),
                "--tls-cert" => this.tls.cert = Some(value("TLS certificate")?.into()),
                "--tls-key" => this.tls.key = Some(value("TLS key")?.into()),
                "--allow-client" => {
                    // 既存のサービスが保存した起動引数に対応する。
                    value("client certificate")?;
                    this.legacy_allow_client = true;
                }
                "--enable-audio" => this.audio = true,
                "--no-audio" => {
                    this.audio = false;
                    this.audio_port = None;
                }
                "--enable-file-transfer" => this.file_transfer = true,
                "--no-file-transfer" => this.file_transfer = false,
                "--audio-port" => this.audio_port = Some(value("audio port")?.parse()?),
                "--update-key" => this.update_key = Some(value("update public key")?.into()),
                "--gpu-kbps" => this.gpu_kbps = Some(value("GPU video bitrate")?.parse()?),
                "--web-port" => this.web_port = Some(value("web port")?.parse()?),
                "--web-root" => this.web_root = Some(value("web folder")?.into()),
                "--no-web" => this.web_port = None,
                "--test-pattern" => this.test_pattern = true,
                "--no-test-pattern" => this.test_pattern = false,
                "--service" => this.service = true,
                "--service-uninstall" => this.service_uninstall = true,
                "--uac" => uac = Some(true),
                "--no-uac" => uac = Some(false),
                "--secure-desktop" => this.secure_desktop = true,
                "--allow-sas" => this.allow_sas = true,
                "--no-sas" => this.allow_sas = false,
                "--prevent-sleep" => this.prevent_sleep = true,
                "--no-prevent-sleep" => this.prevent_sleep = false,
                "-h" | "--help" => {
                    println!("{USAGE}");
                    return Ok(None);
                }
                _ => return Err(format!("unknown argument: {argument}").into()),
            }
        }
        // サービスは既定で UltraVNC と同じく SYSTEM 権限でワーカーを動かす。
        // 利用者の権限で動くプロセスは、省電力の待機 (モダンスタンバイ) 中に Windows が一時停止させるため、
        // 待機中のサーバーへ接続できなくなる。--no-uac で従来どおり利用者の権限にできる。
        this.uac = uac.unwrap_or(this.service && !this.test_pattern);
        Ok(Some(this))
    }

    /// PWA のフォルダー。省略時は EXE と同じ場所の `web`。
    fn web_root(&self) -> PathBuf {
        self.web_root.clone().unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("web")))
                .unwrap_or_else(|| PathBuf::from("web"))
        })
    }

    fn validate(&self) -> Result<(), &'static str> {
        if let Some(rate) = self.gpu_kbps {
            if !(250..=50_000).contains(&rate) {
                return Err("--gpu-kbps must be between 250 and 50000");
            }
            if !self.tls.configured() || self.uac || self.secure_desktop || self.test_pattern {
                return Err(
                    "--gpu-kbps requires mutual TLS and a normal Windows desktop (--no-uac)",
                );
            }
        }
        if self.display == Some(0) || (self.display.is_some() && self.test_pattern) {
            return Err("--display needs a positive Windows display number and a live desktop");
        }
        if self.port == 0 {
            return Err("port must be between 1 and 65535");
        }
        if (self.uac || self.secure_desktop) && self.test_pattern {
            return Err("--uac requires a live desktop");
        }
        if self.uac && !self.service && self.update_key.is_some() {
            return Err("--uac without --service does not support remote updates");
        }
        if self.allow_sas && (self.test_pattern || self.view_only) {
            return Err("--allow-sas requires an interactive desktop session");
        }
        if self.web_port == Some(0)
            || (self.web_port.is_some()
                && [Some(self.port), self.audio_port].contains(&self.web_port))
        {
            return Err("--web-port must be nonzero and differ from the screen and audio ports");
        }
        if self.web_root.is_some() && self.web_port.is_none() {
            return Err("--web-root requires --web-port");
        }
        if self.audio_port == Some(0) || (self.audio_port.is_some() && !self.audio) {
            return Err("--audio-port requires --enable-audio and a nonzero port");
        }
        if self.file_transfer && (!self.tls.configured() || self.view_only) {
            return Err("--enable-file-transfer requires mutual TLS and an interactive server");
        }
        if !self.tls.configured()
            && (self.audio || self.update_key.is_some() || self.legacy_allow_client)
        {
            return Err("audio, remote updates and client certificates require mutual TLS");
        }
        Ok(())
    }

    /// サービスのワーカーまたは UAC 補助プロセスに渡す引数。サービス登録時は参照ファイルを
    /// インストール先へ配置し、実行ファイルの隣のファイル名で渡す。
    fn worker_arguments(&mut self, password: String) -> io::Result<Vec<String>> {
        use std::path::Path;
        let service = self.service;
        if service {
            // 別のフォルダーから実行したときは、EXE と参照ファイルを %ProgramFiles%\ruVNC へ配置する。
            let mut paths: Vec<&mut PathBuf> = [
                self.tls.ca.as_mut(),
                self.tls.cert.as_mut(),
                self.tls.key.as_mut(),
                self.update_key.as_mut(),
            ]
            .into_iter()
            .flatten()
            .collect();
            let sources: Vec<PathBuf> = paths.iter().map(|path| path.to_path_buf()).collect();
            let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
            let names = ruvnc::service::stage(&sources)?;
            for (path, name) in paths.iter_mut().zip(names) {
                **path = name;
            }
        }
        // サービスは実行ファイルの隣のファイルだけを、UAC 補助プロセスは絶対パスを使う。
        let file = |path: &Path| -> io::Result<String> {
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
            self.address.to_string(),
            "--port".into(),
            self.port.to_string(),
            "--password".into(),
            password,
        ];
        for (enabled, flag) in [
            (self.audio, "--enable-audio"),
            (self.file_transfer, "--enable-file-transfer"),
            (self.view_only, "--view-only"),
            (self.test_pattern, "--test-pattern"),
            (self.allow_sas, "--allow-sas"),
            (self.prevent_sleep, "--prevent-sleep"),
            (self.uac || self.secure_desktop, "--secure-desktop"),
        ] {
            if enabled {
                options.push(flag.into());
            }
        }
        if let Some(number) = self.display {
            options.extend(["--display".into(), number.to_string()]);
        }
        if let Some(port) = self.audio_port {
            options.extend(["--audio-port".into(), port.to_string()]);
        }
        if let Some(rate) = self.gpu_kbps {
            options.extend(["--gpu-kbps".into(), rate.to_string()]);
        }
        if let Some(port) = self.web_port {
            options.extend(["--web-port".into(), port.to_string()]);
        }
        // 省略時はワーカーが自分の EXE の隣の web を使う。指定時はフォルダーを配置しないため絶対パスで渡す。
        if let (Some(_), Some(root)) = (self.web_port, &self.web_root) {
            options.extend(["--web-root".into(), path_text(&std::path::absolute(root)?)?]);
        }
        for (flag, path) in [
            ("--tls-ca", self.tls.ca.as_deref()),
            ("--tls-cert", self.tls.cert.as_deref()),
            ("--tls-key", self.tls.key.as_deref()),
            ("--update-key", self.update_key.as_deref()),
        ] {
            if let Some(path) = path {
                options.extend([flag.into(), file(path)?]);
            }
        }
        Ok(options)
    }
}

pub fn run(args: impl Iterator<Item = String>, config: crate::config::ServerConfig) -> AppResult {
    // 前面で動くサーバーをダブルクリックしたときは、ログを表示するコンソールを開く。
    ruvnc::platform::windows::console::ensure_console();
    let Some(mut args) = ServerArgs::parse(args, config)? else {
        return Ok(());
    };
    // ファイル転送モードで前回の起動中に作った一時フォルダーを消す。
    ruvnc::transfer::mark_started();
    if args.service && args.service_uninstall {
        return Err("choose either --service or --service-uninstall".into());
    }
    if args.service_uninstall {
        return Ok(ruvnc::service::uninstall()?);
    }
    args.validate()?;
    if args.legacy_allow_client {
        ruvnc::log_info!(
            "allow_client / --allow-client is obsolete; client certificates are verified against --tls-ca"
        );
    }

    ruvnc::platform::windows::enable_per_monitor_dpi();
    let password = match args
        .password
        .take()
        .or_else(ruvnc::update::restart_password)
    {
        Some(value) => value,
        None => {
            ruvnc::prompt_password("サーバーの VNC パスワードを設定してください (1～8 文字)。")?
        }
    };
    let vnc_password = ruvnc::rfb::Password::new(password.as_bytes())?;
    let web_password = ruvnc::rfb::Password::new(password.as_bytes())?;
    if args.service || args.uac {
        let options = args.worker_arguments(password)?;
        if args.service {
            return Ok(ruvnc::service::install(
                options,
                args.update_key.as_deref(),
            )?);
        }
        return Ok(ruvnc::uac::run_console(options)?);
    }
    // 待ち受け中に PC がスリープすると接続できなくなる。指定時だけスリープを防ぐ (モニターの消灯は止めない)。
    if args.prevent_sleep && !args.test_pattern {
        ruvnc::platform::windows::keep_system_awake();
    }
    let ServerArgs {
        view_only,
        allow_sas,
        display,
        secure_desktop,
        test_pattern,
        gpu_kbps,
        ..
    } = args;
    let desktop = Arc::new(ruvnc::rfb::SharedDesktop::new(move || {
        if test_pattern {
            Ok(ruvnc::rfb::test_desktop())
        } else {
            open_desktop(view_only, allow_sas, display, secure_desktop, gpu_kbps)
        }
    }));
    if let Some(port) = args.web_port {
        serve_web(port, args.web_root(), desktop.clone(), web_password)?;
    }
    if args.tls.configured() {
        let policy = args
            .update_key
            .as_deref()
            .map(ruvnc::update::Policy::read)
            .transpose()?;
        return Ok(ruvnc::session::serve(
            ruvnc::session::ServerOptions {
                address: (args.address, args.port).into(),
                audio_port: args.audio_port,
                files: args.tls,
                audio: args.audio,
                audio_controls: !view_only && !test_pattern,
                file_transfer: args.file_transfer,
                // SYSTEM で動く --uac のワーカーは、ファイルを SYSTEM 権限で読み書きしない。
                file_transfer_as_user: secure_desktop,
                // Windows のメディアセッションは利用者ごとなので、SYSTEM からは見えない。
                audio_controls_as_user: secure_desktop,
                password: vnc_password,
                update: policy,
            },
            move || desktop.connect(),
        )?);
    }
    serve_plain(&args, desktop, vnc_password)
}

/// 互換モード: TLS なしの RFB を待ち受け、接続ごとにスレッドを起こす。
fn serve_plain<F>(
    args: &ServerArgs,
    desktop: Arc<ruvnc::rfb::SharedDesktop<F>>,
    password: ruvnc::rfb::Password,
) -> AppResult
where
    F: Fn() -> io::Result<Box<dyn ruvnc::rfb::Desktop + Send>> + Send + Sync + 'static,
{
    let listener = TcpListener::bind((args.address, args.port))?;
    ruvnc::update::mark_ready()?;
    ruvnc::log_info!(
        "RFB {} listening on {}",
        if args.test_pattern {
            "test screen"
        } else {
            "desktop"
        },
        listener.local_addr()?
    );
    let password = Arc::new(password);
    let slots = Arc::new(tokio::sync::Semaphore::new(ruvnc::rfb::MAX_CONNECTIONS));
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
                ruvnc::log::closed(&who, "screen", started, &result);
            })?;
    }
    Ok(())
}

/// Web クライアント用: 127.0.0.1 で PWA の配信と RFB over WebSocket を待ち受けるスレッドを起こす。
fn serve_web<F>(
    port: u16,
    root: PathBuf,
    desktop: Arc<ruvnc::rfb::SharedDesktop<F>>,
    password: ruvnc::rfb::Password,
) -> io::Result<()>
where
    F: Fn() -> io::Result<Box<dyn ruvnc::rfb::Desktop + Send>> + Send + Sync + 'static,
{
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    ruvnc::log_info!(
        "Web client listening on http://{} (files from {})",
        listener.local_addr()?,
        root.display()
    );
    if !root.join("index.html").is_file() {
        ruvnc::log_error!("web: {} has no index.html", root.display());
    }
    let slots = Arc::new(tokio::sync::Semaphore::new(ruvnc::rfb::MAX_CONNECTIONS));
    let handler: Arc<ruvnc::web::RfbHandler> = Arc::new(move |stream, who: String| {
        let Ok(_slot) = slots.clone().try_acquire_owned() else {
            ruvnc::log_error!("{who}: rejected (too many connections)");
            return;
        };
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
        ruvnc::log::closed(&who, "screen", started, &result);
    });
    std::thread::Builder::new()
        .name("ruvnc-web-listen".into())
        .spawn(move || {
            if let Err(error) = ruvnc::web::serve(listener, Some(root), handler) {
                ruvnc::log_error!("web: listener stopped: {error}");
            }
        })?;
    Ok(())
}

fn path_text(path: &std::path::Path) -> io::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("path is not Unicode"))
}

fn open_desktop(
    view_only: bool,
    allow_sas: bool,
    display: Option<u32>,
    secure_desktop: bool,
    gpu_kbps: Option<u32>,
) -> io::Result<Box<dyn ruvnc::rfb::Desktop + Send>> {
    if secure_desktop {
        return Ok(Box::new(ruvnc::platform::windows::SecureCapture::open(
            view_only, allow_sas, display,
        )?));
    }
    let mut capture =
        ruvnc::platform::windows::Capture::open_for_client(view_only, allow_sas, display)?;
    capture.set_video_bitrate(gpu_kbps.map(|rate| rate * 1000));
    Ok(Box::new(capture))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> ServerArgs {
        ServerArgs::parse(
            args.iter().map(|arg| (*arg).to_owned()),
            crate::config::ServerConfig::default(),
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn service_defaults_to_uac_unless_disabled() {
        assert!(parse(&["--service"]).uac);
        assert!(!parse(&["--service", "--no-uac"]).uac);
        assert!(!parse(&[]).uac);
        assert!(!parse(&["--service", "--test-pattern"]).uac);
    }

    #[test]
    fn obsolete_allow_client_is_accepted_without_loading_or_forwarding_paths() {
        let config = crate::config::ServerConfig {
            allow_client: vec!["config.pem".into()],
            ..Default::default()
        };
        let mut args = ServerArgs::parse(
            [
                "--tls-ca",
                "ca.pem",
                "--allow-client",
                "missing.pem",
                "--allow-client",
                "also-missing.pem",
            ]
            .into_iter()
            .map(str::to_owned),
            config,
        )
        .unwrap()
        .unwrap();
        assert!(args.legacy_allow_client);
        assert!(args.validate().is_ok());
        let worker = args.worker_arguments("test".into()).unwrap();
        assert!(!worker.iter().any(|arg| arg == "--allow-client"));
        assert!(
            parse(&["--allow-client", "missing.pem"])
                .validate()
                .is_err()
        );
    }

    #[test]
    fn validation_rejects_inconsistent_options() {
        assert!(parse(&["--port", "0"]).validate().is_err());
        assert!(parse(&["--audio-port", "5901"]).validate().is_err());
        assert!(parse(&["--enable-audio"]).validate().is_err());
        assert!(
            parse(&["--test-pattern", "--display", "1"])
                .validate()
                .is_err()
        );
        assert!(parse(&["--test-pattern"]).validate().is_ok());
    }

    #[test]
    fn web_port_is_validated_and_forwarded() {
        assert!(parse(&["--web-port", "0"]).validate().is_err());
        assert!(parse(&["--web-port", "5900"]).validate().is_err());
        assert!(parse(&["--web-root", "web"]).validate().is_err());
        let mut args = parse(&["--web-port", "5800", "--web-root", "pwa"]);
        assert!(args.validate().is_ok());
        let worker = args.worker_arguments("test".into()).unwrap();
        let at = worker.iter().position(|arg| arg == "--web-port").unwrap();
        assert_eq!(worker[at + 1], "5800");
        let at = worker.iter().position(|arg| arg == "--web-root").unwrap();
        assert!(std::path::Path::new(&worker[at + 1]).is_absolute());
        let worker = parse(&["--web-port", "5800"])
            .worker_arguments("test".into())
            .unwrap();
        assert!(!worker.iter().any(|arg| arg == "--web-root"));
    }
}
