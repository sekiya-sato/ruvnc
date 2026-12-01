//! uac_probe の確認用クライアント。接続を維持したまま、コマンドファイルに追記された
//! 操作 (snap FILE.ppm / click X Y / key KEYSYM / quit) を順に実行する。
//!   uac_drive HOST PORT PASSWORD COMMAND_FILE

use std::{
    fs,
    io::Write,
    net::TcpStream,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use ruvnc::rfb::{Client, Input, Password};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [host, port, password, commands] = args.as_slice() else {
        return Err("usage: uac_drive HOST PORT PASSWORD COMMAND_FILE".into());
    };
    let stream = TcpStream::connect((host.as_str(), port.parse::<u16>()?))?;
    let mut client = Client::new(stream, &Password::new(password.as_bytes())?)?;
    let input = client.input_sender();
    let frame = Arc::new(Mutex::new((Vec::<u32>::new(), 0u64)));
    let (width, height) = {
        let pixels = client.update(false)?.to_vec();
        let n = pixels.len();
        *frame.lock().unwrap() = (pixels, 1);
        // 幅は接続時の画面サイズから決める (コマンドで指定)。
        let _ = n;
        (0usize, 0usize)
    };
    let _ = (width, height);
    let updater = {
        let frame = frame.clone();
        thread::spawn(move || -> std::io::Result<()> {
            let start = Instant::now();
            loop {
                let pixels = client.update(true)?.to_vec();
                let mut guard = frame.lock().unwrap();
                guard.0 = pixels;
                guard.1 += 1;
                drop(guard);
                if start.elapsed() > Duration::from_secs(600) {
                    return Ok(());
                }
            }
        })
    };
    println!("connected");
    let mut done = 0;
    loop {
        if updater.is_finished() {
            println!("DISCONNECTED: {:?}", updater.join());
            return Ok(());
        }
        let text = fs::read_to_string(commands).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        for line in &lines[done.min(lines.len())..] {
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts.as_slice() {
                ["snap", path, w] => {
                    let w: usize = w.parse()?;
                    let guard = frame.lock().unwrap();
                    let h = guard.0.len() / w;
                    let mut out = fs::File::create(path)?;
                    write!(out, "P6\n{w} {h}\n255\n")?;
                    let mut bytes = Vec::with_capacity(w * h * 3);
                    for p in &guard.0 {
                        bytes.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
                    }
                    out.write_all(&bytes)?;
                    println!("snap {path} frames={}", guard.1);
                }
                ["click", x, y] => {
                    let (x, y) = (x.parse()?, y.parse()?);
                    input.send(Input::Pointer { x, y, buttons: 0 })?;
                    thread::sleep(Duration::from_millis(150));
                    input.send(Input::Pointer { x, y, buttons: 1 })?;
                    thread::sleep(Duration::from_millis(80));
                    input.send(Input::Pointer { x, y, buttons: 0 })?;
                    println!("click {x} {y}");
                }
                ["key", sym] => {
                    let keysym = u32::from_str_radix(sym.trim_start_matches("0x"), 16)?;
                    input.send(Input::Key { keysym, down: true })?;
                    thread::sleep(Duration::from_millis(60));
                    input.send(Input::Key {
                        keysym,
                        down: false,
                    })?;
                    println!("key {sym}");
                }
                ["quit"] => {
                    println!("quit; still connected");
                    return Ok(());
                }
                _ => println!("ignored: {line}"),
            }
            let _ = std::io::stdout().flush();
        }
        done = lines.len();
        thread::sleep(Duration::from_millis(200));
    }
}
