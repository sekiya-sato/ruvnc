//! Web クライアント用の待ち受け。PWA の静的ファイルを配信し、`/ws` の WebSocket (RFC 6455)
//! を TLS なしの RFB に橋渡しする。暗号化は SSH トンネルに任せるため、loopback だけで待ち受ける。

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// RFB の接続を受け取る処理。`who` はログ用の接続元。
pub type RfbHandler = dyn Fn(TcpStream, String) + Send + Sync;

const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HEAD: usize = 16 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// クライアントから受け取る 1 フレームの上限。入力とクリップボードには十分な大きさ。
const MAX_FRAME: u64 = 16 * 1024 * 1024;
const SEND_CHUNK: usize = 64 * 1024;
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; \
     connect-src 'self'; img-src 'self' blob: data:; style-src 'self'; worker-src 'self'";

/// `listener` で受けた接続を処理し続ける。`root` は PWA のファイルを置いたフォルダー。
pub fn serve(listener: TcpListener, root: Option<PathBuf>, rfb: Arc<RfbHandler>) -> io::Result<()> {
    let root = Arc::new(root);
    for connection in listener.incoming() {
        let stream = match connection {
            Ok(stream) => stream,
            Err(error) => {
                crate::log_error!("web: accept failed: {error}");
                continue;
            }
        };
        let root = root.clone();
        let rfb = rfb.clone();
        std::thread::Builder::new()
            .name("ruvnc-web".into())
            .spawn(move || {
                let who = stream
                    .peer_addr()
                    .map(|peer| crate::log::endpoints(peer, stream.local_addr().ok()))
                    .unwrap_or_else(|_| "web".into());
                if let Err(error) = handle(stream, root.as_deref(), rfb.as_ref(), &who) {
                    crate::log_error!("{who}: web request failed: {error}");
                }
            })?;
    }
    Ok(())
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn header_has(&self, name: &str, token: &str) -> bool {
        self.header(name).is_some_and(|value| {
            value
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case(token))
        })
    }
}

fn handle(stream: TcpStream, root: Option<&Path>, rfb: &RfbHandler, who: &str) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HEAD_TIMEOUT))?;
    stream.set_write_timeout(Some(HEAD_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let Some(request) = read_request(&mut reader)? else {
        return respond(
            &stream,
            "400 Bad Request",
            "text/plain",
            b"bad request\n",
            false,
        );
    };
    let path = request.path.split(['?', '#']).next().unwrap_or("/");
    if path == "/ws" {
        return websocket(stream, reader, &request, rfb, who);
    }
    let head = match request.method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => {
            return respond(&stream, "405 Method Not Allowed", "text/plain", b"", false);
        }
    };
    match root.and_then(|root| static_file(root, path)) {
        Some(file) => match fs::read(&file) {
            Ok(body) => respond(&stream, "200 OK", content_type(&file), &body, head),
            Err(_) => respond(&stream, "404 Not Found", "text/plain", b"not found\n", head),
        },
        None if root.is_none() => respond(
            &stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            "web_root is not configured\n".as_bytes(),
            head,
        ),
        None => respond(&stream, "404 Not Found", "text/plain", b"not found\n", head),
    }
}

/// HTTP/1.1 の要求行とヘッダーを読む。形式が崩れていれば `None`。
fn read_request(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut total = 0;
    let mut line = String::new();
    let mut next_line = |line: &mut String| -> io::Result<bool> {
        line.clear();
        let read = reader.take((MAX_HEAD - total) as u64).read_line(line)?;
        total += read;
        Ok(read > 0 && line.ends_with('\n'))
    };
    if !next_line(&mut line)? {
        return Ok(None);
    }
    let mut parts = line.split_ascii_whitespace();
    let (Some(method), Some(path), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(None);
    };
    if !version.starts_with("HTTP/1.") || !path.starts_with('/') {
        return Ok(None);
    }
    let mut request = Request {
        method: method.to_owned(),
        path: path.to_owned(),
        headers: Vec::new(),
    };
    loop {
        if !next_line(&mut line)? {
            return Ok(None);
        }
        let text = line.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            return Ok(Some(request));
        }
        let Some((name, value)) = text.split_once(':') else {
            return Ok(None);
        };
        request
            .headers
            .push((name.trim().to_owned(), value.trim().to_owned()));
    }
}

fn respond(
    mut stream: &TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head: bool,
) -> io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: {CONTENT_SECURITY_POLICY}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head {
        stream.write_all(body)?;
    }
    stream.flush()
}

/// URL のパスを `root` 内のファイルに対応させる。`..` や隠しファイル、root の外は拒否する。
fn static_file(root: &Path, path: &str) -> Option<PathBuf> {
    let mut file = root.to_path_buf();
    let relative = path.trim_start_matches('/');
    let relative = if relative.is_empty() || relative.ends_with('/') {
        format!("{relative}index.html")
    } else {
        relative.to_owned()
    };
    for part in relative.split('/') {
        let valid = !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte));
        if !valid {
            return None;
        }
        file.push(part);
    }
    file.is_file().then_some(file)
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// WebSocket の開始要求を確かめ、RFB の接続に橋渡しする。
fn websocket(
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    request: &Request,
    rfb: &RfbHandler,
    who: &str,
) -> io::Result<()> {
    let key = request.header("Sec-WebSocket-Key");
    let upgrade = request.method == "GET"
        && request.header_has("Upgrade", "websocket")
        && request.header_has("Connection", "upgrade")
        && request.header("Sec-WebSocket-Version") == Some("13");
    let (Some(key), true) = (key, upgrade) else {
        return respond(
            &stream,
            "400 Bad Request",
            "text/plain",
            b"websocket required\n",
            false,
        );
    };
    // 端末内の別のサイトから 127.0.0.1 へつながれないよう、ブラウザが付ける Origin を確かめる。
    if let Some(origin) = request.header("Origin")
        && !same_origin(origin, request.header("Host"))
    {
        crate::log_error!("{who}: web socket rejected (origin {origin})");
        return respond(
            &stream,
            "403 Forbidden",
            "text/plain",
            b"origin not allowed\n",
            false,
        );
    }
    // noVNC などは "binary" を求める。求められたときだけ応じる。
    let protocol = if request.header_has("Sec-WebSocket-Protocol", "binary") {
        "Sec-WebSocket-Protocol: binary\r\n"
    } else {
        ""
    };
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n{protocol}\r\n",
        accept_key(key)
    );
    (&stream).write_all(response.as_bytes())?;
    // 複製したソケットの設定は共有されないことがあるため、読み取り側にも設定する。
    stream.set_read_timeout(None)?;
    reader.get_ref().set_read_timeout(None)?;
    stream.set_write_timeout(Some(HEAD_TIMEOUT))?;
    crate::log_info!("{who}: screen connected (RFB over WebSocket)");

    let (local, peer) = crate::session::local_pair()?;
    // local_pair は非ブロッキングで受け付けるため、Windows では受けた側にもそれが残る。
    local.set_nonblocking(false)?;
    peer.set_nonblocking(false)?;
    let handler_who = who.to_owned();
    // 入力側 (ブラウザ → RFB) は別スレッドで送り、こちらは画面 (RFB → ブラウザ) を送る。
    let writer = Arc::new(std::sync::Mutex::new(stream.try_clone()?));
    let inbound = {
        let local = local.try_clone()?;
        let writer = writer.clone();
        let stream = stream.try_clone()?;
        std::thread::Builder::new()
            .name("ruvnc-web-in".into())
            .spawn(move || {
                let result = forward_inbound(reader, &local, &writer);
                let _ = local.shutdown(Shutdown::Write);
                if result.is_err() {
                    let _ = stream.shutdown(Shutdown::Both);
                }
                result
            })?
    };
    std::thread::scope(|scope| {
        scope.spawn(|| rfb(peer, handler_who));
        let result = forward_outbound(&local, &writer);
        let _ = send_frame(&writer, 0x8, &1000_u16.to_be_bytes());
        let _ = local.shutdown(Shutdown::Both);
        let _ = stream.shutdown(Shutdown::Both);
        let inbound = inbound.join().unwrap_or(Ok(()));
        // こちらから閉じた後の受信エラーは無視し、プロトコル違反だけを報告する。
        result.and(inbound.or_else(|error| match error.kind() {
            io::ErrorKind::InvalidData => Err(error),
            _ => Ok(()),
        }))
    })
}

fn ignore_disconnect(error: io::Error) -> io::Result<()> {
    match error.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::NotConnected => Ok(()),
        _ => Err(error),
    }
}

fn same_origin(origin: &str, host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .is_some_and(|rest| rest.eq_ignore_ascii_case(host))
}

pub(crate) fn accept_key(key: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        format!("{key}{WEBSOCKET_GUID}").as_bytes(),
    );
    base64(digest.as_ref())
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = u32::from(chunk[0]) << 16
            | u32::from(chunk.get(1).copied().unwrap_or(0)) << 8
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(TABLE[(value >> (18 - 6 * index) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// ブラウザからのフレームをほどいて RFB に渡す。Close を受けたら応答して終える。
fn forward_inbound(
    mut reader: impl Read,
    mut local: &TcpStream,
    writer: &std::sync::Mutex<TcpStream>,
) -> io::Result<()> {
    let mut payload = Vec::new();
    loop {
        let header = read_bytes::<2>(&mut reader)?;
        let opcode = header[0] & 0x0f;
        if header[1] & 0x80 == 0 {
            // クライアントのフレームはマスク必須 (RFC 6455 5.1)。
            send_frame(writer, 0x8, &1002_u16.to_be_bytes())?;
            return Err(invalid("unmasked WebSocket frame"));
        }
        let length = match header[1] & 0x7f {
            126 => u64::from(u16::from_be_bytes(read_bytes(&mut reader)?)),
            127 => u64::from_be_bytes(read_bytes(&mut reader)?),
            length => u64::from(length),
        };
        if length > MAX_FRAME {
            send_frame(writer, 0x8, &1009_u16.to_be_bytes())?;
            return Err(invalid("WebSocket frame too large"));
        }
        let mask = read_bytes::<4>(&mut reader)?;
        payload.resize(length as usize, 0);
        reader.read_exact(&mut payload)?;
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        match opcode {
            // 継続フレームもバイナリの続きとして流す。
            0x0 | 0x2 => local.write_all(&payload)?,
            0x8 => {
                let _ = send_frame(writer, 0x8, payload.get(..2).unwrap_or(&[]));
                return Ok(());
            }
            0x9 => send_frame(writer, 0xA, &payload)?,
            0xA => (),
            _ => {
                send_frame(writer, 0x8, &1003_u16.to_be_bytes())?;
                return Err(invalid("unsupported WebSocket frame"));
            }
        }
    }
}

/// RFB の出力をバイナリフレームにしてブラウザへ送る。
fn forward_outbound(mut local: &TcpStream, writer: &std::sync::Mutex<TcpStream>) -> io::Result<()> {
    let mut buffer = vec![0; SEND_CHUNK];
    loop {
        let read = match local.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) => return ignore_disconnect(error),
        };
        send_frame(writer, 0x2, &buffer[..read]).or_else(ignore_disconnect)?;
    }
}

fn send_frame(writer: &std::sync::Mutex<TcpStream>, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 10);
    frame.push(0x80 | opcode);
    match payload.len() {
        length @ 0..=125 => frame.push(length as u8),
        length @ 126..=0xffff => {
            frame.push(126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        }
        length => {
            frame.push(127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    let mut stream = writer
        .lock()
        .map_err(|_| io::Error::other("web socket writer unavailable"))?;
    stream.write_all(&frame)
}

fn read_bytes<const N: usize>(reader: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(root: Option<PathBuf>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let rfb: Arc<RfbHandler> = Arc::new(|stream, _who| {
            let _ = crate::rfb::serve_test_screen(
                stream,
                &crate::rfb::Password::new(b"testvnc").unwrap(),
                || {},
            );
        });
        std::thread::spawn(move || serve(listener, root, rfb));
        address
    }

    fn request(address: std::net::SocketAddr, text: &str) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(read_bytes::<1>(&mut stream).unwrap()[0]);
        }
        (stream, String::from_utf8(head).unwrap())
    }

    fn upgrade(origin: &str, host: &str) -> String {
        format!(
            "GET /ws HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Origin: {origin}\r\n\r\n"
        )
    }

    fn masked(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mask = [1, 2, 3, 4];
        let mut frame = vec![0x80 | opcode, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        frame
    }

    fn read_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let header = read_bytes::<2>(stream).unwrap();
        assert_eq!(header[1] & 0x80, 0, "server frames are unmasked");
        let length = match header[1] & 0x7f {
            126 => usize::from(u16::from_be_bytes(read_bytes(stream).unwrap())),
            127 => u64::from_be_bytes(read_bytes(stream).unwrap()) as usize,
            length => usize::from(length),
        };
        let mut payload = vec![0; length];
        stream.read_exact(&mut payload).unwrap();
        (header[0] & 0x0f, payload)
    }

    /// フレームの境界によらず、RFB のバイト列を `count` バイト集める。
    fn read_rfb(stream: &mut TcpStream, pending: &mut Vec<u8>, count: usize) -> Vec<u8> {
        while pending.len() < count {
            let (opcode, payload) = read_frame(stream);
            assert_eq!(opcode, 0x2);
            pending.extend(payload);
        }
        pending.drain(..count).collect()
    }

    #[test]
    fn accept_key_matches_rfc_6455_example() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"a"), "YQ==");
    }

    #[test]
    fn websocket_carries_rfb_handshake_both_ways() {
        let address = start(None);
        let host = address.to_string();
        let (mut stream, head) = request(address, &upgrade(&format!("http://{host}"), &host));
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        let mut pending = Vec::new();
        assert_eq!(read_rfb(&mut stream, &mut pending, 12), b"RFB 003.008\n");
        stream.write_all(&masked(0x2, b"RFB 003.008\n")).unwrap();
        // Security types: one type, VNC Authentication.
        assert_eq!(read_rfb(&mut stream, &mut pending, 2), [1, 2]);
        stream.write_all(&masked(0x9, b"hi")).unwrap();
        stream
            .write_all(&masked(0x8, &1000_u16.to_be_bytes()))
            .unwrap();
        let mut saw_pong = false;
        loop {
            let (opcode, payload) = read_frame(&mut stream);
            if opcode == 0xA {
                assert_eq!(payload, b"hi");
                saw_pong = true;
            }
            if opcode == 0x8 {
                break;
            }
        }
        assert!(saw_pong);
    }

    #[test]
    fn websocket_rejects_other_origins() {
        let address = start(None);
        let host = address.to_string();
        let (_, head) = request(address, &upgrade("https://example.com", &host));
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    }

    #[test]
    fn static_files_stay_inside_root() {
        let root = std::env::temp_dir().join(format!("ruvnc-web-test-{}", std::process::id()));
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("index.html"), "<p>ok</p>").unwrap();
        fs::write(root.join("sub").join("app.wasm"), [0, 97, 115, 109]).unwrap();
        fs::write(root.join(".secret"), "no").unwrap();
        let address = start(Some(root.clone()));
        let get = |path: &str| {
            let (mut stream, head) =
                request(address, &format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n"));
            let mut body = Vec::new();
            let _ = stream.read_to_end(&mut body);
            (head, body)
        };
        let (head, body) = get("/");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("text/html"));
        assert_eq!(body, b"<p>ok</p>");
        let (head, _) = get("/sub/app.wasm?v=1");
        assert!(head.contains("application/wasm"), "{head}");
        for path in [
            "/.secret",
            "/../index.html",
            "/sub/../index.html",
            "/%2e%2e/x",
        ] {
            assert!(get(path).0.starts_with("HTTP/1.1 404"), "{path}");
        }
        let _ = fs::remove_dir_all(root);
    }
}
