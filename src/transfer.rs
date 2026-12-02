use crate::session::{Endpoint, FILE_ALPN, TIMEOUT};
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_PATH: usize = 32_768;
const MAX_ENTRIES: usize = 65_536;
const CHUNK: usize = 65_536;
const LIST: u8 = 1;
const UPLOAD: u8 = 2;
const DOWNLOAD: u8 = 3;

pub struct Entry {
    pub name: String,
    pub directory: bool,
    pub size: u64,
}

pub struct FilePeer {
    pub(crate) endpoint: Endpoint,
    pub(crate) ticket: [u8; 32],
}

impl FilePeer {
    pub fn list(&self, directory: &str) -> io::Result<Vec<Entry>> {
        crate::session::runtime()?.block_on(async {
            let mut stream = self.request(LIST, directory).await?;
            tokio::time::timeout(TIMEOUT, async {
                check(&mut stream).await?;
                let count = stream.read_u32().await? as usize;
                if count > MAX_ENTRIES {
                    return Err(invalid("too many entries"));
                }
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let name = read_string(&mut stream).await?;
                    if name.len() > 1024 {
                        return Err(invalid("invalid directory entry name"));
                    }
                    let directory = stream.read_u8().await? != 0;
                    let size = stream.read_u64().await?;
                    entries.push(Entry {
                        name,
                        directory,
                        size,
                    });
                }
                Ok(entries)
            })
            .await?
        })
    }

    pub fn upload(&self, directory: &str, local: &Path) -> io::Result<()> {
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| safe_name(name))
            .ok_or_else(|| invalid("invalid filename"))?;
        if directory.is_empty() {
            return Err(invalid("select a destination folder first"));
        }
        let remote = format!("{}{name}", with_separator(directory));
        crate::session::runtime()?.block_on(async {
            let mut file = tokio::fs::File::open(local).await?;
            let info = file.metadata().await?;
            if !info.is_file() {
                return Err(invalid("select a regular file"));
            }
            let mut stream = self.request(UPLOAD, &remote).await?;
            tokio::time::timeout(TIMEOUT, async {
                stream.write_u64(info.len()).await?;
                stream.flush().await?;
                check(&mut stream).await
            })
            .await??;
            copy_exact(&mut file, &mut stream, info.len()).await?;
            tokio::time::timeout(TIMEOUT, check(&mut stream)).await?
        })
    }

    pub fn download(&self, remote: &str, local: &Path) -> io::Result<()> {
        crate::session::runtime()?.block_on(async {
            let mut stream = self.request(DOWNLOAD, remote).await?;
            let size = tokio::time::timeout(TIMEOUT, async {
                check(&mut stream).await?;
                stream.read_u64().await
            })
            .await??;
            save(&mut stream, local, size).await
        })
    }

    async fn request(
        &self,
        kind: u8,
        path: &str,
    ) -> io::Result<impl AsyncRead + AsyncWrite + Unpin> {
        let mut stream = self.endpoint.connect(FILE_ALPN).await?;
        tokio::time::timeout(TIMEOUT, async {
            stream.write_all(&self.ticket).await?;
            stream.flush().await?;
            if stream.read_u8().await? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "file transfer is unavailable",
                ));
            }
            stream.write_u8(kind).await?;
            write_string(&mut stream, path).await?;
            stream.flush().await?;
            Ok(stream)
        })
        .await?
    }
}

pub fn with_separator(path: &str) -> String {
    if path.ends_with('\\') {
        path.to_owned()
    } else {
        format!("{path}\\")
    }
}

pub(crate) async fn serve(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> io::Result<()> {
    let (kind, path, size) = tokio::time::timeout(TIMEOUT, async {
        stream.write_u8(0).await?;
        stream.flush().await?;
        let kind = stream.read_u8().await?;
        let path = read_string(stream).await?;
        let size = if kind == UPLOAD {
            stream.read_u64().await?
        } else {
            0
        };
        Ok::<_, io::Error>((kind, path, size))
    })
    .await??;
    match kind {
        LIST => {
            let entries = tokio::task::spawn_blocking(move || list(&path))
                .await
                .map_err(io::Error::other)?;
            tokio::time::timeout(TIMEOUT, async {
                if let Some(entries) = report(stream, entries).await? {
                    stream.write_u32(entries.len() as u32).await?;
                    for entry in entries {
                        write_string(stream, &entry.name).await?;
                        stream.write_u8(u8::from(entry.directory)).await?;
                        stream.write_u64(entry.size).await?;
                    }
                }
                stream.flush().await
            })
            .await?
        }
        UPLOAD => {
            let path = validate_path(&path, false).map(PathBuf::from);
            let target = match path {
                Ok(path) => match Pending::create(&path).await {
                    Ok(value) => Ok((path, value)),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let Some((path, pending)) =
                tokio::time::timeout(TIMEOUT, report(stream, target)).await??
            else {
                return Ok(());
            };
            let result = finish_save(stream, &path, size, pending).await;
            tokio::time::timeout(TIMEOUT, report(stream, result)).await??;
            Ok(())
        }
        DOWNLOAD => {
            let file = async {
                let path = validate_path(&path, false)?;
                let file = tokio::fs::File::open(path).await?;
                let info = file.metadata().await?;
                if !info.is_file() {
                    return Err(invalid("select a regular file"));
                }
                Ok((file, info.len()))
            }
            .await;
            let Some((mut file, size)) =
                tokio::time::timeout(TIMEOUT, report(stream, file)).await??
            else {
                return Ok(());
            };
            tokio::time::timeout(TIMEOUT, stream.write_u64(size)).await??;
            copy_exact(&mut file, stream, size).await
        }
        _ => {
            tokio::time::timeout(
                TIMEOUT,
                report::<()>(stream, Err(invalid("unknown file operation"))),
            )
            .await??;
            Ok(())
        }
    }
}

async fn copy_exact(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    mut size: u64,
) -> io::Result<()> {
    let mut bytes = vec![0; CHUNK];
    while size > 0 {
        let count = size.min(CHUNK as u64) as usize;
        tokio::time::timeout(TIMEOUT, from.read_exact(&mut bytes[..count])).await??;
        tokio::time::timeout(TIMEOUT, to.write_all(&bytes[..count])).await??;
        size -= count as u64;
    }
    tokio::time::timeout(TIMEOUT, to.flush()).await?
}

async fn check(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
    match stream.read_u8().await? {
        0 => Ok(()),
        1 => Err(io::Error::other(read_string(stream).await?)),
        _ => Err(invalid("unexpected file transfer status")),
    }
}

async fn report<T>(
    stream: &mut (impl AsyncWrite + Unpin),
    result: io::Result<T>,
) -> io::Result<Option<T>> {
    let value = match result {
        Ok(value) => {
            stream.write_u8(0).await?;
            Some(value)
        }
        Err(error) => {
            stream.write_u8(1).await?;
            write_string(stream, &error.to_string()).await?;
            None
        }
    };
    stream.flush().await?;
    Ok(value)
}

async fn read_string(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<String> {
    let length = stream.read_u16().await? as usize;
    if length > MAX_PATH {
        return Err(invalid("path is too long"));
    }
    let mut data = vec![0; length];
    stream.read_exact(&mut data).await?;
    String::from_utf8(data).map_err(io::Error::other)
}

async fn write_string(stream: &mut (impl AsyncWrite + Unpin), value: &str) -> io::Result<()> {
    if value.len() > MAX_PATH {
        return Err(invalid("path is too long"));
    }
    stream.write_u16(value.len() as u16).await?;
    stream.write_all(value.as_bytes()).await
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn safe_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && !name.ends_with([' ', '.'])
        && !name
            .chars()
            .any(|c| c.is_control() || r#"\/:"*?<>|"#.contains(c))
        && !matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !["COM", "LPT"].iter().any(|prefix| {
            base.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}

#[cfg(windows)]
fn drives() -> u32 {
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;
    unsafe { GetLogicalDrives() }
}

#[cfg(not(windows))]
fn drives() -> u32 {
    0
}

fn validate_path(path: &str, folder: bool) -> io::Result<&Path> {
    match path.as_bytes() {
        [drive, b':', b'\\', rest @ ..]
            if drive.is_ascii_alphabetic()
                && drives() & (1 << (drive.to_ascii_uppercase() - b'A')) != 0 =>
        {
            let suffix = std::str::from_utf8(rest).map_err(io::Error::other)?;
            let suffix = if folder {
                suffix.strip_suffix('\\').unwrap_or(suffix)
            } else {
                suffix
            };
            if (suffix.is_empty() && folder) || suffix.split('\\').all(safe_name) {
                return Ok(Path::new(path));
            }
        }
        _ => (),
    }
    Err(invalid(
        "select a folder or file on an available server drive",
    ))
}

fn list(path: &str) -> io::Result<Vec<Entry>> {
    if path.is_empty() {
        return Ok((b'A'..=b'Z')
            .filter(|letter| drives() & (1 << (letter - b'A')) != 0)
            .map(|letter| Entry {
                name: format!("{}:\\", char::from(letter)),
                directory: true,
                size: 0,
            })
            .collect());
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(validate_path(path, true)?)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !safe_name(&name) || name.starts_with(".ruvnc-transfer-") {
            continue;
        }
        let Ok(info) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if !info.is_dir() && !info.is_file() {
            continue;
        }
        if entries.len() >= MAX_ENTRIES {
            return Err(invalid("folder contains too many entries"));
        }
        entries.push(Entry {
            name,
            directory: info.is_dir(),
            size: info.len(),
        });
    }
    entries.sort_unstable_by(|left, right| {
        right
            .directory
            .cmp(&left.directory)
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(entries)
}

struct Pending(PathBuf);
impl Pending {
    async fn create(destination: &Path) -> io::Result<(Self, tokio::fs::File)> {
        if tokio::fs::symlink_metadata(destination).await.is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination already exists",
            ));
        }
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        let nonce = u128::from_be_bytes(nonce);
        let path = destination.with_file_name(format!(".ruvnc-transfer-{nonce:032x}.part"));
        // Arm cleanup before the asynchronous open so cancellation discards partial files.
        let pending = Self(path);
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending.0)
            .await?;
        Ok((pending, file))
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn save(stream: &mut (impl AsyncRead + Unpin), path: &Path, size: u64) -> io::Result<()> {
    let pending = Pending::create(path).await?;
    finish_save(stream, path, size, pending).await
}

async fn finish_save(
    stream: &mut (impl AsyncRead + Unpin),
    path: &Path,
    size: u64,
    pending: (Pending, tokio::fs::File),
) -> io::Result<()> {
    let (work, mut file) = pending;
    copy_exact(stream, &mut file, size).await?;
    file.sync_all().await?;
    drop(file);
    publish(&work.0, path)
}

#[cfg(windows)]
fn publish(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
    use windows::core::PCWSTR;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let dest: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(dest.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(io::Error::other)
}

#[cfg(not(windows))]
fn publish(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::hard_link(source, destination)
}

/// SYSTEM で動く `--uac` のワーカーでは、ファイル操作をセッションの利用者として動く
/// 子プロセス (`ruvnc file-worker`) に任せ、TLS の通信を中継する。
#[cfg(windows)]
pub(crate) async fn serve_as_session_user(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> io::Result<()> {
    use subtle::ConstantTimeEq;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(io::Error::other)?;
    let hex: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
    let _process = crate::uac::launch_as_session_user(&format!("file-worker {port} {hex}"))?;
    let mut worker = tokio::time::timeout(TIMEOUT, async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut received = [0u8; 32];
            let ok = tokio::time::timeout(TIMEOUT, socket.read_exact(&mut received))
                .await
                .is_ok_and(|read| read.is_ok());
            if ok && bool::from(received.ct_eq(&secret)) {
                return Ok::<_, io::Error>(socket);
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "file worker did not start"))??;
    worker.set_nodelay(true)?;
    tokio::io::copy_bidirectional(stream, &mut worker).await?;
    Ok(())
}

/// `ruvnc file-worker PORT SECRET`: 利用者の権限で1件のファイル操作を処理する。
pub fn run_user_worker(port: u16, secret: &str) -> io::Result<()> {
    let secret: Vec<u8> = (0..secret.len())
        .step_by(2)
        .map(|i| {
            secret
                .get(i..i + 2)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        })
        .collect::<Option<_>>()
        .filter(|bytes: &Vec<u8>| bytes.len() == 32)
        .ok_or_else(|| invalid("invalid file worker secret"))?;
    crate::session::runtime()?.block_on(async {
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        socket.set_nodelay(true)?;
        socket.write_all(&secret).await?;
        serve(&mut socket).await?;
        socket.shutdown().await
    })
}
