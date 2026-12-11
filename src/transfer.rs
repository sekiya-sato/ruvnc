use crate::session::{Endpoint, FILE_ALPN, TIMEOUT};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_PATH: usize = 32_768;
const MAX_ENTRIES: usize = 65_536;
const CHUNK: usize = 65_536;
const LIST: u8 = 1;
const UPLOAD: u8 = 2;
const DOWNLOAD: u8 = 3;
/// フォルダーを作る。同じ名前のフォルダーがあれば何もしない (0.7.3 以降)。
const MAKE_FOLDER: u8 = 4;
/// 同じ名前のファイルを置き換えて送る (0.7.3 以降)。
const UPLOAD_REPLACE: u8 = 5;
/// フォルダーの作成・上書き・接続の使い回しに対応するサーバーの版。
const EXTENDED_SINCE: [u32; 3] = [0, 7, 3];
/// サーバーが次の操作を待つ時間。
const IDLE: Duration = Duration::from_secs(30);
/// クライアントが接続を使い回す時間。サーバーが閉じる前に新しくつなぎ直す。
const REUSE: Duration = Duration::from_secs(20);
/// フォルダーごと転送するときの上限。
const MAX_DEPTH: usize = 64;
const MAX_FILES: usize = 200_000;

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
type Stream = Box<dyn Io>;

pub struct Entry {
    pub name: String,
    pub directory: bool,
    pub size: u64,
}

pub struct FilePeer {
    route: Route,
    /// フォルダーの作成・上書き・接続の使い回しに対応するサーバーか。
    pub(crate) extended: bool,
}

/// サーバーの版がフォルダーの作成と上書きに対応するか。
pub(crate) fn supports_extended(version: Option<&str>) -> bool {
    let Some(version) = version else {
        return false;
    };
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts.is_some_and(|parts| parts.as_slice() >= EXTENDED_SINCE.as_slice())
}

/// ファイル転送の接続先。
enum Route {
    Tls {
        endpoint: Endpoint,
        ticket: [u8; 32],
    },
    /// テスト用。接続ごとに相手 (サーバーの処理) を新しく動かす。
    #[cfg(test)]
    Local(std::sync::Arc<dyn Fn(tokio::io::DuplexStream) + Send + Sync>),
}

impl FilePeer {
    pub(crate) fn new(endpoint: Endpoint, ticket: [u8; 32], extended: bool) -> Self {
        Self {
            route: Route::Tls { endpoint, ticket },
            extended,
        }
    }

    /// フォルダーの作成と上書きに対応するか (サーバー 0.7.3 以降)。
    pub fn extended(&self) -> bool {
        self.extended
    }

    pub fn session(&self) -> io::Result<FileSession<'_>> {
        Ok(FileSession {
            peer: self,
            runtime: crate::session::runtime()?,
            stream: None,
        })
    }

    pub fn list(&self, directory: &str) -> io::Result<Vec<Entry>> {
        self.session()?.list(directory)
    }

    async fn connect(&self) -> io::Result<Stream> {
        let (endpoint, ticket) = match &self.route {
            Route::Tls { endpoint, ticket } => (endpoint, ticket),
            #[cfg(test)]
            Route::Local(serve) => {
                let (mut stream, server) = tokio::io::duplex(1 << 16);
                serve(server);
                if tokio::time::timeout(TIMEOUT, stream.read_u8()).await?? != 0 {
                    return Err(io::Error::other("file transfer is unavailable"));
                }
                return Ok(Box::new(stream));
            }
        };
        // サーバーは同時に 1 本しか受けない。閉じたばかりの接続をサーバーが片付ける前だと
        // 断られるため、少し待ってつなぎ直す。
        let mut attempts = 0;
        loop {
            let mut stream = endpoint.connect(FILE_ALPN).await?;
            let accepted = tokio::time::timeout(TIMEOUT, async {
                stream.write_all(ticket).await?;
                stream.flush().await?;
                Ok::<_, io::Error>(stream.read_u8().await? == 0)
            })
            .await??;
            if accepted {
                return Ok(Box::new(stream));
            }
            attempts += 1;
            if attempts >= 20 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "file transfer is unavailable",
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// 続けて行うファイル操作。対応するサーバーでは 1 本の接続を使い回す。
pub struct FileSession<'a> {
    peer: &'a FilePeer,
    runtime: tokio::runtime::Runtime,
    stream: Option<(Stream, Instant)>,
}

impl FileSession<'_> {
    pub fn extended(&self) -> bool {
        self.peer.extended
    }

    /// 操作を始める。失敗した操作の接続は使い回さない (やり取りの途中かもしれないため)。
    fn begin(&mut self, kind: u8, path: &str) -> io::Result<Stream> {
        let reuse = self
            .stream
            .take()
            .filter(|(_, used)| self.peer.extended && used.elapsed() < REUSE)
            .map(|(stream, _)| stream);
        let peer = self.peer;
        self.runtime.block_on(async {
            let mut stream = match reuse {
                Some(stream) => stream,
                None => peer.connect().await?,
            };
            tokio::time::timeout(TIMEOUT, async {
                stream.write_u8(kind).await?;
                write_string(&mut stream, path).await?;
                stream.flush().await
            })
            .await??;
            Ok(stream)
        })
    }

    fn finish<T>(&mut self, stream: Stream, result: io::Result<T>) -> io::Result<T> {
        if result.is_ok() {
            self.stream = Some((stream, Instant::now()));
        }
        result
    }

    pub fn list(&mut self, directory: &str) -> io::Result<Vec<Entry>> {
        let mut stream = self.begin(LIST, directory)?;
        let result = self.runtime.block_on(async {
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
        });
        self.finish(stream, result)
    }

    /// サーバーにフォルダーを作る。同じ名前のフォルダーがあればそのまま使う。
    pub fn make_folder(&mut self, remote: &str) -> io::Result<()> {
        if !self.peer.extended {
            return Err(needs_extended());
        }
        let mut stream = self.begin(MAKE_FOLDER, remote)?;
        let result = self
            .runtime
            .block_on(async { tokio::time::timeout(TIMEOUT, check(&mut stream)).await? });
        self.finish(stream, result)
    }

    /// ローカルのファイルをサーバーの `remote` へ送る。`replace` なら同名のファイルを置き換える。
    pub fn upload(&mut self, remote: &str, local: &Path, replace: bool) -> io::Result<()> {
        if replace && !self.peer.extended {
            return Err(needs_extended());
        }
        let (mut file, size) = self.runtime.block_on(async {
            let file = tokio::fs::File::open(local).await?;
            let info = file.metadata().await?;
            if !info.is_file() {
                return Err(invalid("select a regular file"));
            }
            Ok((file, info.len()))
        })?;
        let kind = if replace { UPLOAD_REPLACE } else { UPLOAD };
        let mut stream = self.begin(kind, remote)?;
        let result = self.runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                stream.write_u64(size).await?;
                stream.flush().await?;
                check(&mut stream).await
            })
            .await??;
            copy_exact(&mut file, &mut stream, size).await?;
            // サーバーはディスクへ書き終えてから答えるため、大きいファイルほど待つ。
            tokio::time::timeout(saving_time(size), check(&mut stream)).await?
        });
        self.finish(stream, result)
    }

    /// サーバーの `remote` をローカルへ受け取る。`replace` なら同名のファイルを置き換える。
    pub fn download(&mut self, remote: &str, local: &Path, replace: bool) -> io::Result<()> {
        let mut stream = self.begin(DOWNLOAD, remote)?;
        let result = self.runtime.block_on(async {
            let size = tokio::time::timeout(TIMEOUT, async {
                check(&mut stream).await?;
                stream.read_u64().await
            })
            .await??;
            save(&mut stream, local, size, replace).await
        });
        self.finish(stream, result)
    }
}

/// 送り終えたファイルをサーバーが保存し終えるまで待つ時間。8 MiB ごとに 1 秒足す (上限 10 分)。
fn saving_time(size: u64) -> Duration {
    (TIMEOUT + Duration::from_secs(size >> 23)).min(Duration::from_secs(600))
}

fn needs_extended() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "フォルダーの送信と上書きには、サーバーの ruVNC 0.7.3 以降が必要です",
    )
}

pub fn with_separator(path: &str) -> String {
    if path.ends_with('\\') {
        path.to_owned()
    } else {
        format!("{path}\\")
    }
}

fn remote_join(directory: &str, name: &str) -> String {
    format!("{}{name}", with_separator(directory))
}

/// 転送する 1 ファイル。
pub struct FileStep {
    pub remote: String,
    pub local: PathBuf,
    /// 転送先に同じ名前のファイルがある。
    pub exists: bool,
}

/// 転送の計画。転送先に作るフォルダーと、送受信するファイル。
pub struct Plan {
    /// サーバーへ送るなら true。
    pub send: bool,
    /// 転送先に作るフォルダー (親から順)。送信ならサーバーのパス、受信ならローカルのパスを使う。
    folders: Vec<(String, PathBuf)>,
    pub files: Vec<FileStep>,
    /// 転送できずに飛ばすもの (ファイルとフォルダーの名前の衝突、使えない名前、リンク)。
    pub blocked: Vec<String>,
}

impl Plan {
    fn new(send: bool) -> Self {
        Self {
            send,
            folders: Vec::new(),
            files: Vec::new(),
            blocked: Vec::new(),
        }
    }

    /// ローカルのファイルとフォルダーをサーバーの `directory` へ送る計画を立てる。
    pub fn send(
        session: &mut FileSession<'_>,
        directory: &str,
        locals: &[PathBuf],
    ) -> io::Result<Self> {
        let mut plan = Self::new(true);
        let existing = remote_names(session, directory)?;
        for local in locals {
            let name = local.file_name().and_then(|name| name.to_str());
            let Some(name) = name.filter(|name| safe_name(name)) else {
                plan.blocked.push(local.display().to_string());
                continue;
            };
            let info = std::fs::symlink_metadata(local)?;
            let remote = remote_join(directory, name);
            if info.is_dir() {
                plan.send_folder(session, local, remote, existing.get(name).copied(), 0)?;
            } else if info.is_file() {
                plan.add_file(remote, local.clone(), existing.get(name).copied());
            } else {
                plan.blocked.push(local.display().to_string());
            }
        }
        Ok(plan)
    }

    fn send_folder(
        &mut self,
        session: &mut FileSession<'_>,
        local: &Path,
        remote: String,
        existing: Option<bool>,
        depth: usize,
    ) -> io::Result<()> {
        if depth >= MAX_DEPTH {
            return Err(invalid("folders are nested too deeply"));
        }
        let children = match existing {
            Some(false) => {
                // 同じ名前のファイルがあるため、フォルダーを作れない。
                self.blocked.push(remote);
                return Ok(());
            }
            Some(true) => remote_names(session, &remote)?,
            None => {
                self.folders.push((remote.clone(), local.to_owned()));
                HashMap::new()
            }
        };
        let entries: io::Result<Vec<_>> =
            std::fs::read_dir(local).and_then(|entries| entries.collect());
        let Ok(mut entries) = entries else {
            // 読めないフォルダーは飛ばして、ほかを送る。
            self.blocked.push(local.display().to_string());
            return Ok(());
        };
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let kind = entry.file_type()?;
            let name = entry.file_name().into_string().ok();
            let Some(name) = name.filter(|name| safe_name(name)) else {
                self.blocked.push(path.display().to_string());
                continue;
            };
            let target = remote_join(&remote, &name);
            let existing = children.get(&name).copied();
            if kind.is_dir() {
                self.send_folder(session, &path, target, existing, depth + 1)?;
            } else if kind.is_file() {
                self.add_file(target, path, existing);
            } else {
                // シンボリックリンクなどはたどらない。
                self.blocked.push(path.display().to_string());
            }
        }
        Ok(())
    }

    /// サーバーのファイルとフォルダー (パスとフォルダーか) をローカルの `directory` へ受け取る計画を立てる。
    pub fn receive(
        session: &mut FileSession<'_>,
        remotes: &[(String, bool)],
        directory: &Path,
    ) -> io::Result<Self> {
        let mut plan = Self::new(false);
        for (remote, folder) in remotes {
            let name = remote.trim_end_matches('\\').rsplit('\\').next();
            let Some(name) = name.filter(|name| safe_name(name)) else {
                plan.blocked.push(remote.clone());
                continue;
            };
            let local = directory.join(name);
            if *folder {
                plan.receive_folder(session, remote, local, 0)?;
            } else {
                let existing = local_kind(&local);
                plan.add_file(remote.clone(), local, existing);
            }
        }
        Ok(plan)
    }

    /// 1 つのファイルを指定の名前で受け取る。上書きの確認はファイルの保存ダイアログで済んでいる。
    pub fn receive_as(remote: String, local: PathBuf) -> Self {
        let mut plan = Self::new(false);
        let existing = local_kind(&local);
        plan.add_file(remote, local, existing);
        plan
    }

    fn receive_folder(
        &mut self,
        session: &mut FileSession<'_>,
        remote: &str,
        local: PathBuf,
        depth: usize,
    ) -> io::Result<()> {
        if depth >= MAX_DEPTH {
            return Err(invalid("folders are nested too deeply"));
        }
        match local_kind(&local) {
            Some(false) => {
                self.blocked.push(local.display().to_string());
                return Ok(());
            }
            Some(true) => (),
            None => self.folders.push((remote.to_owned(), local.clone())),
        }
        let entries = match session.list(remote) {
            Ok(entries) => entries,
            // 開けないフォルダー (権限やジャンクション) は飛ばして、ほかを受け取る。
            Err(error) if error.kind() != io::ErrorKind::TimedOut => {
                self.blocked.push(remote.to_owned());
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for entry in entries {
            let path = remote_join(remote, &entry.name);
            // 受信先のフォルダーの外を指す名前は受け取らない。
            if !safe_name(&entry.name) {
                self.blocked.push(path);
                continue;
            }
            let target = local.join(&entry.name);
            if entry.directory {
                self.receive_folder(session, &path, target, depth + 1)?;
            } else {
                let existing = local_kind(&target);
                self.add_file(path, target, existing);
            }
        }
        Ok(())
    }

    fn add_file(&mut self, remote: String, local: PathBuf, existing: Option<bool>) {
        match existing {
            // 同じ名前のフォルダーがあるため、ファイルを置けない。
            Some(true) => self.blocked.push(if self.send {
                remote
            } else {
                local.display().to_string()
            }),
            exists => self.files.push(FileStep {
                remote,
                local,
                exists: exists.is_some(),
            }),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.folders.is_empty()
    }

    /// サーバーにフォルダーを作る必要があるか。
    pub fn makes_remote_folders(&self) -> bool {
        self.send && !self.folders.is_empty()
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &FileStep> {
        self.files.iter().filter(|file| file.exists)
    }

    /// 転送先での表示名。
    pub fn target_name<'a>(&self, file: &'a FileStep) -> std::borrow::Cow<'a, str> {
        if self.send {
            file.remote.as_str().into()
        } else {
            file.local.to_string_lossy()
        }
    }

    /// 計画どおりに転送する。`overwrite` でなければ同名のファイルは飛ばす。結果の説明を返す。
    pub fn run(&self, peer: &FilePeer, overwrite: bool) -> io::Result<String> {
        if self.files.len() > MAX_FILES {
            return Err(invalid("too many files"));
        }
        let mut session = peer.session()?;
        let mut sent = 0;
        let mut replaced = 0;
        let mut skipped = 0;
        let failed = |sent: usize, name: &str, error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("{sent} 件を転送した後、{name} で失敗しました。\n{error}"),
            )
        };
        for (remote, local) in &self.folders {
            let result = if self.send {
                session.make_folder(remote)
            } else {
                std::fs::create_dir_all(local)
            };
            if let Err(error) = result {
                let name = if self.send {
                    remote.clone()
                } else {
                    local.display().to_string()
                };
                return Err(failed(sent, &name, error));
            }
        }
        for file in &self.files {
            if file.exists && !overwrite {
                skipped += 1;
                continue;
            }
            let result = if self.send {
                session.upload(&file.remote, &file.local, file.exists)
            } else {
                session.download(&file.remote, &file.local, file.exists)
            };
            if let Err(error) = result {
                return Err(failed(sent, &self.target_name(file), error));
            }
            sent += 1;
            if file.exists {
                replaced += 1;
            }
        }
        let mut message = format!("{sent} 件のファイルを転送しました。");
        if !self.folders.is_empty() {
            message += &format!("\nフォルダーを {} 件作りました。", self.folders.len());
        }
        if replaced > 0 {
            message += &format!("\n上書き  {replaced} 件");
        }
        if skipped > 0 {
            message += &format!("\n同名のためスキップ  {skipped} 件");
        }
        if let Some(first) = self.blocked.first() {
            message += &format!(
                "\n転送できないためスキップ  {} 件 (例: {first})",
                self.blocked.len()
            );
        }
        Ok(message)
    }
}

/// サーバーのフォルダーにある名前 (フォルダーなら true)。
fn remote_names(
    session: &mut FileSession<'_>,
    directory: &str,
) -> io::Result<HashMap<String, bool>> {
    Ok(session
        .list(directory)?
        .into_iter()
        .map(|entry| (entry.name, entry.directory))
        .collect())
}

/// ローカルにある同じ名前のもの (フォルダーなら true)。
fn local_kind(path: &Path) -> Option<bool> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|info| info.is_dir())
}

pub(crate) async fn serve(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> io::Result<()> {
    tokio::time::timeout(TIMEOUT, async {
        stream.write_u8(0).await?;
        stream.flush().await
    })
    .await??;
    // 0.7.3 以降のクライアントは 1 本の接続で続けて操作する。古いクライアントは 1 件で閉じる。
    let mut first = true;
    loop {
        let wait = if first { TIMEOUT } else { IDLE };
        let kind = match tokio::time::timeout(wait, stream.read_u8()).await {
            Ok(Ok(kind)) => kind,
            Ok(Err(error)) if first => return Err(error),
            Err(elapsed) if first => return Err(elapsed.into()),
            // 相手が閉じたか、しばらく操作がない。
            _ => return Ok(()),
        };
        first = false;
        serve_one(stream, kind).await?;
    }
}

async fn serve_one(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), kind: u8) -> io::Result<()> {
    let (path, size) = tokio::time::timeout(TIMEOUT, async {
        let path = read_string(stream).await?;
        let size = if matches!(kind, UPLOAD | UPLOAD_REPLACE) {
            stream.read_u64().await?
        } else {
            0
        };
        Ok::<_, io::Error>((path, size))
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
        MAKE_FOLDER => {
            let result = async {
                let path = validate_path(&path, false)?;
                match tokio::fs::create_dir(path).await {
                    Err(error)
                        if error.kind() == io::ErrorKind::AlreadyExists
                            && tokio::fs::metadata(path)
                                .await
                                .is_ok_and(|info| info.is_dir()) =>
                    {
                        Ok(())
                    }
                    result => result,
                }
            }
            .await;
            tokio::time::timeout(TIMEOUT, report(stream, result)).await??;
            Ok(())
        }
        UPLOAD | UPLOAD_REPLACE => {
            let replace = kind == UPLOAD_REPLACE;
            let path = validate_path(&path, false).map(PathBuf::from);
            let target = match path {
                Ok(path) => match Pending::create(&path, replace).await {
                    Ok(value) => Ok((path, value)),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let Some((path, pending)) =
                tokio::time::timeout(TIMEOUT, report(stream, target)).await??
            else {
                // 拒んだ送信のデータは送られてこない。
                return Ok(());
            };
            let result = finish_save(stream, &path, size, pending, replace).await;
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
            // 知らない操作の続きは読めないため、接続を終える。
            Err(invalid("unknown file operation"))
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
    /// 転送先の隣に一時ファイルを作る。`replace` なら同じ名前のファイルがあってもよい。
    async fn create(destination: &Path, replace: bool) -> io::Result<(Self, tokio::fs::File)> {
        match tokio::fs::symlink_metadata(destination).await {
            Ok(info) if replace && info.is_file() => (),
            Ok(info) if info.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a folder with the same name already exists",
                ));
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination already exists",
                ));
            }
            Err(_) => (),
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

async fn save(
    stream: &mut (impl AsyncRead + Unpin),
    path: &Path,
    size: u64,
    replace: bool,
) -> io::Result<()> {
    let pending = Pending::create(path, replace).await?;
    finish_save(stream, path, size, pending, replace).await
}

async fn finish_save(
    stream: &mut (impl AsyncRead + Unpin),
    path: &Path,
    size: u64,
    pending: (Pending, tokio::fs::File),
    replace: bool,
) -> io::Result<()> {
    let (work, mut file) = pending;
    copy_exact(stream, &mut file, size).await?;
    file.sync_all().await?;
    drop(file);
    publish(&work.0, path, replace)
}

#[cfg(windows)]
fn publish(source: &Path, destination: &Path, replace: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
    };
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
            if replace {
                MOVEFILE_REPLACE_EXISTING
            } else {
                MOVE_FILE_FLAGS(0)
            },
        )
    }
    .map_err(io::Error::other)
}

#[cfg(not(windows))]
fn publish(source: &Path, destination: &Path, replace: bool) -> io::Result<()> {
    if replace {
        std::fs::rename(source, destination)
    } else {
        std::fs::hard_link(source, destination)
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_operations_need_server_0_7_3() {
        assert!(!supports_extended(None));
        assert!(!supports_extended(Some("0.7.2")));
        assert!(!supports_extended(Some("0.6.17")));
        assert!(supports_extended(Some("0.7.3")));
        assert!(supports_extended(Some("0.10.0")));
        assert!(supports_extended(Some("1.0.0")));
        assert!(!supports_extended(Some("invalid")));
    }

    async fn send_request(
        stream: &mut (impl AsyncWrite + Unpin),
        kind: u8,
        path: &str,
        size: Option<u64>,
    ) {
        stream.write_u8(kind).await.unwrap();
        write_string(stream, path).await.unwrap();
        if let Some(size) = size {
            stream.write_u64(size).await.unwrap();
        }
        stream.flush().await.unwrap();
    }

    async fn upload(
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        kind: u8,
        path: &str,
        data: &[u8],
    ) -> io::Result<()> {
        send_request(stream, kind, path, Some(data.len() as u64)).await;
        check(stream).await?;
        stream.write_all(data).await?;
        stream.flush().await?;
        check(stream).await
    }

    /// 1 本の接続で、フォルダーの作成、送信、上書きの拒否と許可、一覧を続けて行える。
    #[cfg(windows)]
    #[test]
    fn one_connection_creates_folders_and_replaces_files() {
        let root = std::env::temp_dir().join(format!("ruvnc-transfer-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let folder = root.join("sub").display().to_string();
        let file = format!(r"{folder}\a.txt");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (mut client, mut server) = tokio::io::duplex(1 << 16);
            let server = tokio::spawn(async move { serve(&mut server).await });
            assert_eq!(client.read_u8().await.unwrap(), 0);

            for _ in 0..2 {
                // 2 回目は既にあるフォルダーなのでそのまま使う。
                send_request(&mut client, MAKE_FOLDER, &folder, None).await;
                check(&mut client).await.unwrap();
            }
            upload(&mut client, UPLOAD, &file, b"first").await.unwrap();
            let refused = upload(&mut client, UPLOAD, &file, b"second").await;
            assert!(refused.is_err());
            upload(&mut client, UPLOAD_REPLACE, &file, b"second")
                .await
                .unwrap();
            // フォルダーはファイルで置き換えない。
            assert!(
                upload(&mut client, UPLOAD_REPLACE, &folder, b"x")
                    .await
                    .is_err()
            );

            send_request(&mut client, LIST, &folder, None).await;
            check(&mut client).await.unwrap();
            assert_eq!(client.read_u32().await.unwrap(), 1);
            assert_eq!(read_string(&mut client).await.unwrap(), "a.txt");
            assert_eq!(client.read_u8().await.unwrap(), 0);
            assert_eq!(client.read_u64().await.unwrap(), 6);

            drop(client);
            server.await.unwrap().unwrap();
        });
        assert_eq!(
            std::fs::read(root.join("sub").join("a.txt")).unwrap(),
            b"second"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn saving_time_grows_with_size() {
        assert_eq!(saving_time(0), TIMEOUT);
        assert_eq!(saving_time(1 << 30), TIMEOUT + Duration::from_secs(128));
        assert_eq!(saving_time(u64::MAX), Duration::from_secs(600));
    }

    /// 送信先に同じ名前のファイルがあれば上書きの候補に、フォルダーがあれば転送できないものにする。
    #[test]
    fn plan_marks_conflicts() {
        let mut plan = Plan::new(false);
        plan.add_file(r"C:\a".into(), PathBuf::from("a"), None);
        plan.add_file(r"C:\b".into(), PathBuf::from("b"), Some(false));
        plan.add_file(r"C:\c".into(), PathBuf::from("c"), Some(true));
        assert_eq!(plan.files.len(), 2);
        assert_eq!(plan.conflicts().count(), 1);
        assert_eq!(plan.blocked, ["c"]);
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ruvnc-transfer-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        fn remote(&self, name: &str) -> String {
            self.join(name).display().to_string()
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 接続ごとに本物のサーバー処理 (`serve`) とつなぐ相手。
    fn local_peer() -> FilePeer {
        responder(|mut stream| async move {
            let _ = serve(&mut stream).await;
        })
    }

    fn responder<F, Fut>(serve: F) -> FilePeer
    where
        F: Fn(tokio::io::DuplexStream) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        FilePeer {
            route: Route::Local(std::sync::Arc::new(move |stream| {
                tokio::spawn(serve(stream));
            })),
            extended: true,
        }
    }

    fn write(path: &Path, data: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    /// ファイルとフォルダーを送って受け取り直すと、中身と構成がそろう。
    #[cfg(windows)]
    #[test]
    fn sends_and_receives_files_and_folders() {
        let local = TempDir::new("local");
        let server = TempDir::new("server");
        let back = TempDir::new("back");
        let big: Vec<u8> = (0..CHUNK * 3 + 17).map(|i| (i % 251) as u8).collect();
        write(&local.join("empty.txt"), b"");
        write(&local.join("big.bin"), &big);
        write(&local.join("日本語 ファイル.txt"), "こんにちは".as_bytes());
        write(&local.join(r"sub\inner\deep.txt"), b"deep");
        std::fs::create_dir_all(local.join(r"sub\空のフォルダー")).unwrap();
        let locals: Vec<PathBuf> = ["empty.txt", "big.bin", "日本語 ファイル.txt", "sub"]
            .iter()
            .map(|name| local.join(name))
            .collect();

        let peer = local_peer();
        let plan = Plan::send(&mut peer.session().unwrap(), &server.remote(""), &locals).unwrap();
        assert_eq!(plan.files.len(), 4);
        assert_eq!(plan.conflicts().count(), 0);
        assert!(plan.blocked.is_empty());
        plan.run(&peer, false).unwrap();
        assert_eq!(std::fs::read(server.join("big.bin")).unwrap(), big);
        assert_eq!(
            std::fs::read(server.join(r"sub\inner\deep.txt")).unwrap(),
            b"deep"
        );
        assert!(server.join(r"sub\空のフォルダー").is_dir());

        // 2 回目は全部が同名。スキップすれば変わらず、上書きすれば置き換わる。
        write(&local.join(r"sub\inner\deep.txt"), b"changed");
        let plan = Plan::send(&mut peer.session().unwrap(), &server.remote(""), &locals).unwrap();
        assert_eq!(plan.conflicts().count(), 4);
        assert!(plan.run(&peer, false).unwrap().contains("スキップ  4 件"));
        assert_eq!(
            std::fs::read(server.join(r"sub\inner\deep.txt")).unwrap(),
            b"deep"
        );
        plan.run(&peer, true).unwrap();
        assert_eq!(
            std::fs::read(server.join(r"sub\inner\deep.txt")).unwrap(),
            b"changed"
        );

        let remotes = [
            (server.remote("sub"), true),
            (server.remote("big.bin"), false),
            (server.remote("日本語 ファイル.txt"), false),
        ];
        let plan = Plan::receive(&mut peer.session().unwrap(), &remotes, &back.0).unwrap();
        plan.run(&peer, false).unwrap();
        assert_eq!(std::fs::read(back.join("big.bin")).unwrap(), big);
        assert_eq!(
            std::fs::read(back.join(r"sub\inner\deep.txt")).unwrap(),
            b"changed"
        );
        assert_eq!(
            std::fs::read_to_string(back.join("日本語 ファイル.txt")).unwrap(),
            "こんにちは"
        );
        assert!(back.join(r"sub\空のフォルダー").is_dir());

        // 名前を付けて保存は、既にあるファイルを置き換える。
        let target = back.join("renamed.bin");
        write(&target, b"old");
        Plan::receive_as(server.remote("big.bin"), target.clone())
            .run(&peer, true)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), big);
        // 一時ファイルは残らない。
        for dir in [&server.0, &back.0] {
            for entry in std::fs::read_dir(dir).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(!name.to_string_lossy().starts_with(".ruvnc-transfer-"));
            }
        }
    }

    /// サーバーの一覧に危ない名前があっても、受信先のフォルダーの外には書かない。
    /// 開けないフォルダーは飛ばして、ほかを受け取る。
    #[test]
    fn receive_ignores_unsafe_names_and_unreadable_folders() {
        let back = TempDir::new("unsafe");
        let peer = responder(|mut stream| async move {
            stream.write_u8(0).await.unwrap();
            while let Ok(kind) = stream.read_u8().await {
                let path = read_string(&mut stream).await.unwrap();
                assert_eq!(kind, LIST);
                if path.ends_with("locked") {
                    report::<()>(&mut stream, Err(io::Error::other("access denied")))
                        .await
                        .unwrap();
                    continue;
                }
                let names = [
                    ("..", true),
                    (r"..\escape.txt", false),
                    (r"C:\absolute.txt", false),
                    ("../up.txt", false),
                    ("locked", true),
                    ("ok.txt", false),
                ];
                stream.write_u8(0).await.unwrap();
                stream.write_u32(names.len() as u32).await.unwrap();
                for (name, directory) in names {
                    write_string(&mut stream, name).await.unwrap();
                    stream.write_u8(u8::from(directory)).await.unwrap();
                    stream.write_u64(1).await.unwrap();
                }
                stream.flush().await.unwrap();
            }
        });
        let remotes = [(r"C:\shared\folder".to_owned(), true)];
        let plan = Plan::receive(&mut peer.session().unwrap(), &remotes, &back.0).unwrap();
        let files: Vec<_> = plan.files.iter().map(|file| file.local.clone()).collect();
        assert_eq!(files, [back.join("folder").join("ok.txt")]);
        assert_eq!(plan.blocked.len(), 5);
    }
}
