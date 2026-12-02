// ダブルクリックでコンソールを開かない。コマンドラインからは呼び出し元のコンソールへ出力する。
#![cfg_attr(windows, windows_subsystem = "windows")]

mod client_app;
mod config;
mod server_app;

use ruvnc::update;
use std::{ffi::OsString, path::Path};
type AppResult = Result<(), Box<dyn std::error::Error>>;

fn main() -> AppResult {
    #[cfg(windows)]
    ruvnc::platform::windows::console::attach_parent();
    let result = run();
    #[cfg(windows)]
    if let Err(error) = &result
        && !ruvnc::platform::windows::console::has_output()
    {
        ruvnc::platform::windows::show_error(&error.to_string());
    }
    result
}

fn run() -> AppResult {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    match mode.as_deref().and_then(|value| value.to_str()) {
        Some("client") => {
            let args = text_arguments(args)?;
            let config = if args
                .as_slice()
                .first()
                .is_some_and(|arg| matches!(arg.as_str(), "-h" | "--help"))
            {
                None
            } else {
                config::Config::load()?.client
            };
            client_app::run(args, config)
        }
        Some("server") => {
            let args = text_arguments(args)?;
            let config =
                if args.as_slice().first().is_some_and(|arg| {
                    matches!(arg.as_str(), "-h" | "--help" | "--service-uninstall")
                }) {
                    config::ServerConfig::default()
                } else {
                    config::Config::load()?.server.unwrap_or_default()
                };
            server_app::run(args, config)
        }
        Some("apply-update") => Ok(update::apply(args)?),
        #[cfg(windows)]
        Some("run-service") => Ok(ruvnc::service::dispatch()?),
        #[cfg(windows)]
        Some("uac-service") => Ok(ruvnc::uac::dispatch()?),
        #[cfg(windows)]
        Some("uac-helper") => {
            if args.next().is_some() {
                return Err("invalid helper arguments".into());
            }
            server_app::run(
                ruvnc::uac::helper_arguments()?.into_iter(),
                config::ServerConfig::default(),
            )
        }
        #[cfg(windows)]
        Some("service-worker") => {
            let port = args
                .next()
                .and_then(|arg| arg.to_str()?.parse().ok())
                .ok_or("invalid worker port")?;
            let secret = args
                .next()
                .and_then(|arg| arg.into_string().ok())
                .ok_or("missing worker secret")?;
            if args.next().is_some() {
                return Err("invalid worker arguments".into());
            }
            server_app::run(
                ruvnc::service::worker_configuration(port, &secret)?.into_iter(),
                config::ServerConfig::default(),
            )
        }
        #[cfg(windows)]
        Some("file-worker") => {
            let port = args
                .next()
                .and_then(|arg| arg.to_str()?.parse().ok())
                .ok_or("invalid file worker port")?;
            let secret = args
                .next()
                .and_then(|arg| arg.into_string().ok())
                .ok_or("missing file worker secret")?;
            if args.next().is_some() {
                return Err("invalid file worker arguments".into());
            }
            // 画面のない子プロセスなので、通信の失敗をダイアログで表示しない。中継側がログに残す。
            let _ = ruvnc::transfer::run_user_worker(port, &secret);
            Ok(())
        }
        Some("update-keygen") => {
            let directory = args.next().unwrap_or_else(|| "data".into());
            if args.next().is_some() {
                return Err("usage: ruvnc update-keygen [DIRECTORY]".into());
            }
            Ok(update::keygen(Path::new(&directory))?)
        }
        Some("update-sign") => {
            let key = args
                .next()
                .unwrap_or_else(|| "data/update-private.pk8".into());
            let output = args.next().unwrap_or_else(|| "data/ruvnc.exe.sig".into());
            if args.next().is_some() {
                return Err("usage: ruvnc update-sign [KEY] [SIGNATURE]".into());
            }
            Ok(update::sign(Path::new(&key), Path::new(&output))?)
        }
        Some("update-verify") => {
            let public = args
                .next()
                .unwrap_or_else(|| "data/update-public.bin".into());
            let signature = args.next().unwrap_or_else(|| "data/ruvnc.exe.sig".into());
            if args.next().is_some() {
                return Err("usage: ruvnc update-verify [PUBLIC_KEY] [SIGNATURE]".into());
            }
            update::verify(Path::new(&public), Path::new(&signature))?;
            println!("Release signature verified");
            Ok(())
        }
        Some("--version" | "-V") => {
            println!("ruVNC {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help" | "-h") => {
            usage();
            Ok(())
        }
        None => run_configured(Vec::new().into_iter()),
        Some(flag) if flag.starts_with("--") => {
            run_configured(text_arguments(mode.into_iter().chain(args))?)
        }
        _ => Err("unknown mode; use ruvnc --help".into()),
    }
}

fn run_configured(args: std::vec::IntoIter<String>) -> AppResult {
    let config = config::Config::load()?;
    if let Some(client) = config.client {
        client_app::run(args, Some(client))
    } else if let Some(server) = config.server {
        server_app::run(args, server)
    } else if args.as_slice().is_empty() {
        usage();
        Ok(())
    } else {
        Err("choose client or server, or set a mode in ruvnc.json".into())
    }
}

fn usage() {
    println!("ruvnc client|server|update-keygen|update-sign|update-verify");
}

fn text_arguments(
    args: impl Iterator<Item = OsString>,
) -> Result<std::vec::IntoIter<String>, std::io::Error> {
    args.map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
        .map(Vec::into_iter)
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "argument is not valid Unicode",
            )
        })
}
