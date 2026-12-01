use std::io;
use std::net::{IpAddr, Ipv4Addr, TcpListener};

pub fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut address = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut port = 5900_u16;
    let mut password = None;
    let mut view_only = false;
    let mut test_pattern = false;
    let mut allow_sas = false;
    let mut tls = ruvnc::session::TlsFiles::default();
    let mut allowed = Vec::new();
    let mut audio = false;
    let mut audio_port = None;
    let mut update_key = None;

    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--listen" => address = args.next().ok_or("missing IP address")?.parse()?,
            "--port" => port = args.next().ok_or("missing port")?.parse()?,
            "--password" => password = Some(args.next().ok_or("missing VNC password")?),
            "--view-only" => view_only = true,
            "--tls-ca" => tls.ca = Some(args.next().ok_or("missing TLS CA")?.into()),
            "--tls-cert" => tls.cert = Some(args.next().ok_or("missing TLS certificate")?.into()),
            "--tls-key" => tls.key = Some(args.next().ok_or("missing TLS key")?.into()),
            "--allow-client" => {
                allowed.push(args.next().ok_or("missing client certificate")?.into())
            }
            "--enable-audio" => audio = true,
            "--audio-port" => audio_port = Some(args.next().ok_or("missing audio port")?.parse()?),
            "--update-key" => {
                update_key = Some(std::path::PathBuf::from(
                    args.next().ok_or("missing update public key")?,
                ))
            }
            "--test-pattern" => test_pattern = true,
            "--allow-sas" => allow_sas = true,
            "-h" | "--help" => {
                println!(
                    "ruvnc server [--listen IP] [--port PORT] [--password PASSWORD] [--view-only] [--test-pattern] [--allow-sas]\nTLS: --tls-ca FILE --tls-cert FILE --tls-key FILE --allow-client CERT [--enable-audio [--audio-port PORT]] [--update-key FILE]\nShares the Windows primary display via DXGI. Defaults: 127.0.0.1:5900."
                );
                return Ok(());
            }
            _ => return Err(format!("unknown argument: {argument}").into()),
        }
    }
    if port == 0 {
        return Err("port must be between 1 and 65535".into());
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
    let password = match password.or_else(ruvnc::update::restart_password) {
        Some(value) => value,
        None => rpassword::prompt_password("VNC password: ")?,
    };
    let password = ruvnc::rfb::Password::new(password.as_bytes())?;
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
                password,
                update: policy,
            },
            move || {
                if test_pattern {
                    Ok(ruvnc::rfb::test_desktop())
                } else {
                    open_desktop(view_only, allow_sas)
                }
            },
        )?);
    }
    if audio || update_key.is_some() || !allowed.is_empty() {
        return Err("audio, remote updates and client certificates require mutual TLS".into());
    }

    let listener = TcpListener::bind((address, port))?;
    println!(
        "RFB {} listening on {}",
        if test_pattern {
            "test screen"
        } else {
            "desktop"
        },
        listener.local_addr()?
    );
    for connection in listener.incoming() {
        let stream = connection?;
        let peer = stream.peer_addr()?;
        let mut first_update = true;
        let on_update = || {
            if first_update {
                println!("{peer}: sent first framebuffer");
                first_update = false;
            }
        };
        let result = if test_pattern {
            ruvnc::rfb::serve_test_screen(stream, &password, on_update)
        } else {
            ruvnc::rfb::serve(
                stream,
                &password,
                || open_desktop(view_only, allow_sas),
                on_update,
            )
        };
        if let Err(error) = result
            && !matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof
            )
        {
            eprintln!("{peer}: {error}");
        }
    }
    Ok(())
}

fn open_desktop(view_only: bool, allow_sas: bool) -> io::Result<Box<dyn ruvnc::rfb::Desktop>> {
    #[cfg(windows)]
    {
        Ok(Box::new(ruvnc::platform::windows::Capture::open(
            view_only, allow_sas,
        )?))
    }
    #[cfg(not(windows))]
    {
        let _ = (view_only, allow_sas);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "DXGI requires Windows",
        ))
    }
}
