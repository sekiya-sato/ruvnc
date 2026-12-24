//! `ruvnc mcp` と起動中のビューアーをつなぐ、同じ PC の中だけの通信。
//!
//! ビューアーは 127.0.0.1 の空きポートで待ち受け、接続名・ポート・合言葉を利用者のフォルダー
//! (`~/.ruvnc`) のファイルに書く。合言葉を読めるのは同じ利用者のプロセスだけ。
//! 1 本の接続で「合言葉の行、依頼の行、応答の行」をやり取りする。画面の応答だけは、続けて
//! 画素 (0x00RRGGBB のリトルエンディアン) を送る。

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const PREFIX: &str = "viewer-";
/// 同じ PC の中なのですぐつながる。Windows は閉じたポートでも再送して待つので、短く切る。
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
/// 応答を待つ時間。[`MAX_WAIT_MS`] の間待つ依頼より長くする。
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// 1 回の入力に含められる待ち時間の合計。
pub const MAX_WAIT_MS: u64 = 30_000;
/// 1 行の上限。クリップボードの上限 (1 MiB) を JSON にした長さより大きい。
pub const MAX_LINE: u64 = 8 << 20;

#[derive(Clone, Serialize, Deserialize)]
pub struct Registration {
    pub name: String,
    pub pid: u32,
    pub port: u16,
    pub secret: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    State,
    Screen,
    /// `size` は座標の前提にした画面の大きさ。変わっていれば送らない。
    Input {
        size: (u16, u16),
        events: Vec<Event>,
    },
    ReadClipboard,
    WriteClipboard {
        text: String,
    },
    /// ビューアーを閉じる。
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Key { keysym: u32, down: bool },
    Pointer { x: u16, y: u16, buttons: u8 },
    Wait(u32),
}

impl Event {
    pub fn wait_ms(&self) -> u64 {
        match self {
            Self::Wait(ms) => u64::from(*ms),
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct State {
    /// 利用者が AI 操作を許可しているか。
    pub enabled: bool,
    pub view_only: bool,
    pub width: u16,
    pub height: u16,
    /// 画面更新の通し番号。
    pub sequence: u64,
    /// 最後の画面更新からの時間。
    pub idle_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    State(State),
    Screen {
        width: u16,
        height: u16,
        sequence: u64,
    },
    /// 接続先のクリップボードにある最後のテキスト。`serial` は接続先から届くたびに増える。
    Clipboard {
        serial: u64,
        text: Option<String>,
    },
    Done,
    /// まだ画面がない。少し待てば届く。
    NotReady,
    Error {
        message: String,
    },
}

pub struct Screen {
    pub width: u16,
    pub height: u16,
    pub sequence: u64,
    pub pixels: Vec<u32>,
}

pub fn directory() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".ruvnc"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))
}

impl Registration {
    pub fn new(name: String, port: u16) -> io::Result<Self> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(io::Error::other)?;
        Ok(Self {
            name,
            pid: std::process::id(),
            port,
            secret: secret.iter().map(|byte| format!("{byte:02x}")).collect(),
        })
    }

    /// 起動中のビューアーとして載せる。書いたファイルは終了時に消す。
    pub fn save(&self, directory: &Path) -> io::Result<PathBuf> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(directory)?;
        let name = format!("{PREFIX}{}-{}.json", self.pid, self.port);
        let path = directory.join(name);
        // 書きかけを読まれないよう、別名で書いてから名前を変える。
        let partial = path.with_extension("tmp");
        let _ = fs::remove_file(&partial);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&partial)?
            .write_all(&serde_json::to_vec(self)?)?;
        fs::rename(&partial, &path)?;
        Ok(path)
    }

    fn connect(&self) -> io::Result<TcpStream> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        // つながらないことと、応答が遅いことを呼び出し側で区別できるようにする。
        let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
            .map_err(|_| io::Error::from(io::ErrorKind::ConnectionRefused))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
        stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
        Ok(stream)
    }

    fn exchange(&self, request: &Request) -> io::Result<(Reply, BufReader<TcpStream>)> {
        let mut stream = self.connect()?;
        let mut message = format!("{}\n", self.secret).into_bytes();
        serde_json::to_writer(&mut message, request)?;
        message.push(b'\n');
        stream.write_all(&message)?;
        let mut reader = BufReader::with_capacity(256 * 1024, stream);
        let line = read_line(&mut reader, MAX_LINE)?;
        match serde_json::from_slice(&line)? {
            Reply::Error { message } => Err(io::Error::other(message)),
            reply => Ok((reply, reader)),
        }
    }

    pub fn request(&self, request: &Request) -> io::Result<Reply> {
        self.exchange(request).map(|(reply, _)| reply)
    }

    pub fn state(&self) -> io::Result<State> {
        match self.request(&Request::State)? {
            Reply::State(state) => Ok(state),
            _ => Err(unexpected()),
        }
    }

    /// 今の画面。まだ届いていなければ `None`。
    pub fn screen(&self) -> io::Result<Option<Screen>> {
        let (reply, mut reader) = self.exchange(&Request::Screen)?;
        let (width, height, sequence) = match reply {
            Reply::Screen {
                width,
                height,
                sequence,
            } => (width, height, sequence),
            Reply::NotReady => return Ok(None),
            _ => return Err(unexpected()),
        };
        let area = ruvnc::rfb::framebuffer_area(width, height)?;
        let mut bytes = vec![0; area * 4];
        reader.read_exact(&mut bytes)?;
        let pixels = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from_le_bytes(*pixel))
            .collect();
        Ok(Some(Screen {
            width,
            height,
            sequence,
            pixels,
        }))
    }
}

pub fn unexpected() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unexpected reply from the ruVNC viewer; use the same ruVNC version for both",
    )
}

/// 改行までを読む。改行は含めない。
pub fn read_line(reader: &mut impl BufRead, limit: u64) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.take(limit).read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete or too long message",
        ));
    }
    Ok(line)
}

/// 起動中のビューアーと、その状態。応答しない (強制終了した) ビューアーのファイルは消す。
pub fn running(directory: &Path) -> io::Result<Vec<(Registration, State)>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths: Vec<_> = entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension().is_some_and(|extension| extension == "json")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(PREFIX))
        })
        .collect();
    paths.sort();
    let mut viewers = Vec::new();
    for path in paths {
        let Some(viewer) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Registration>(&bytes).ok())
        else {
            continue;
        };
        match viewer.state() {
            Ok(state) => viewers.push((viewer, state)),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                let _ = fs::remove_file(&path);
            }
            Err(_) => (),
        }
    }
    Ok(viewers)
}
