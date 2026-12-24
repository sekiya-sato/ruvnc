// ダブルクリックでコンソールを開かない。コマンドラインからは呼び出し元のコンソールへ出力する。
#![cfg_attr(windows, windows_subsystem = "windows")]

mod client;
mod config;
mod mcp;
#[cfg(windows)]
mod server;

use ruvnc::update;
use std::{ffi::OsString, path::Path};
type AppResult = Result<(), Box<dyn std::error::Error>>;

fn main() -> AppResult {
    // 更新時の一時的な環境変数を、他のスレッドより先に片付ける。
    update::take_environment();
    #[cfg(windows)]
    ruvnc::platform::windows::console::attach_parent();
    let result = run();
    if let Err(error) = &result
        && ruvnc::log::to_file()
    {
        ruvnc::log_error!("{error}");
    }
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
                config::Config::default()
            } else {
                config::Config::load()?
            };
            client::run(args, config.client, &config.ignored)
        }
        Some("mcp") => mcp::run(text_arguments(args)?),
        #[cfg(windows)]
        Some("server") => {
            let args = text_arguments(args)?;
            let config =
                if args.as_slice().first().is_some_and(|arg| {
                    matches!(arg.as_str(), "-h" | "--help" | "--service-uninstall")
                }) {
                    config::ServerConfig::default()
                } else {
                    let config = config::Config::load()?;
                    config::Config::log_ignored(&config.ignored);
                    config.server.unwrap_or_default()
                };
            server::run(args, config)
        }
        #[cfg(not(windows))]
        Some("server") => Err("server mode requires Windows".into()),
        #[cfg(windows)]
        Some("gpu-probe") => {
            if args.next().is_some() {
                return Err("usage: ruvnc gpu-probe".into());
            }
            ruvnc::platform::windows::video::probe()?;
            Ok(())
        }
        #[cfg(windows)]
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
            server::run(
                ruvnc::uac::helper_arguments()?.into_iter(),
                config::ServerConfig::default(),
            )
        }
        #[cfg(windows)]
        Some("service-worker") => {
            let (port, secret) = worker_link(args, "worker")?;
            server::run(
                ruvnc::service::worker_configuration(port, &secret)?.into_iter(),
                config::ServerConfig::default(),
            )
        }
        #[cfg(windows)]
        Some("file-worker") => {
            let (port, secret) = worker_link(args, "file worker")?;
            // 画面のない子プロセスなので、通信の失敗をダイアログで表示しない。中継側がログに残す。
            let _ = ruvnc::transfer::run_user_worker(port, &secret);
            Ok(())
        }
        #[cfg(windows)]
        Some("media-worker") => {
            let (port, secret) = worker_link(args, "media worker")?;
            // 画面のない子プロセスなので、失敗はダイアログで表示しない。SYSTEM 側がログに残す。
            let _ = ruvnc::audio::run_media_worker(port, &secret);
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
        client::run(args, Some(client), &config.ignored)
    } else if let Some(settings) = config.server {
        config::Config::log_ignored(&config.ignored);
        #[cfg(windows)]
        return server::run(args, settings);
        #[cfg(not(windows))]
        {
            let _ = settings;
            Err("server mode requires Windows".into())
        }
    } else if args.as_slice().is_empty() {
        usage();
        Ok(())
    } else {
        Err("choose client or server, or set a mode in ruvnc.json".into())
    }
}

/// 内部用の子プロセスの引数 `PORT SECRET`。親プロセスとの接続先と合言葉。
#[cfg(windows)]
fn worker_link(
    mut args: impl Iterator<Item = OsString>,
    name: &str,
) -> Result<(u16, String), Box<dyn std::error::Error>> {
    let port = args
        .next()
        .and_then(|arg| arg.to_str()?.parse().ok())
        .ok_or(format!("invalid {name} port"))?;
    let secret = args
        .next()
        .and_then(|arg| arg.into_string().ok())
        .ok_or(format!("missing {name} secret"))?;
    if args.next().is_some() {
        return Err(format!("invalid {name} arguments").into());
    }
    Ok((port, secret))
}

fn usage() {
    #[cfg(windows)]
    println!("ruvnc client|server|mcp|gpu-probe|update-keygen|update-sign|update-verify");
    #[cfg(not(windows))]
    println!("ruvnc client [NAME | host[:display] | host::port]\nruvnc mcp");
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
