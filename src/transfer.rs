use crate::session::{Endpoint, FILE_ALPN, TIMEOUT};
use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio::sync::{Notify, watch};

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
/// 対応する機能を問い合わせる。古いサーバーは知らない操作として断り、接続を閉じる。
const CAPABILITIES: u8 = 6;
/// 更新日時を付けて送る・受け取る。
const UPLOAD_TIMED: u8 = 7;
const UPLOAD_REPLACE_TIMED: u8 = 8;
const DOWNLOAD_TIMED: u8 = 9;
/// サーバーのクリップボードにあるファイルを調べる。
const CLIPBOARD_FILES: u8 = 10;
/// サーバーに新しい一時フォルダー (クリップボードへ渡すファイルの置き場) を作る。
const CLIPBOARD_STAGE: u8 = 11;
/// 一時フォルダーの中身をサーバーのクリップボードに入れる。
const CLIPBOARD_SET: u8 = 12;
/// ファイルを、1 件ごとの応答を待たずに続けて送る。サーバーは保存した順に 1 件ずつ答える。
/// 失敗したら以降のデータは読み捨て、接続を終える。
const UPLOAD_QUEUED: u8 = 13;
/// サーバーのクリップボードに新しいファイルが入るのを待って調べる。
const CLIPBOARD_WAIT: u8 = 14;
/// フォルダーの中のすべてのフォルダーの一覧をまとめて調べる。
const LIST_TREE: u8 = 15;
/// サーバーでドラッグしているファイルを調べる。
const DRAG_FILES: u8 = 16;
/// 更新日時を送受信できる。
pub const CAP_TIMESTAMPS: u32 = 1;
/// クリップボードのファイルを扱える。
pub const CAP_CLIPBOARD: u32 = 2;
/// ファイルを応答を待たずに続けて送れる (`UPLOAD_QUEUED`)。
const CAP_QUEUED: u32 = 4;
/// クリップボードの変化をサーバー側で待てる (`CLIPBOARD_WAIT`)。
const CAP_CLIPBOARD_WAIT: u32 = 8;
/// フォルダーの一覧をまとめて調べられる (`LIST_TREE`)。
const CAP_TREE: u32 = 16;
/// ドラッグしているファイルを調べられる (`DRAG_FILES`)。
const CAP_DRAG: u32 = 32;
/// 応答を待たずに進めるファイルの数と大きさの上限。大きいファイルを保存し終えるまで次を始めない
/// ようにして、保存を待つ間に通信が時間切れにならないようにする。
const QUEUE_FILES: usize = 256;
const QUEUE_BYTES: u64 = 4 << 20;
/// クリップボードの変化を調べる間隔。サーバー側と、待つ操作のない古いサーバーに問い合わせるとき。
const WAIT_POLL: Duration = Duration::from_millis(10);
const REMOTE_POLL: Duration = Duration::from_millis(150);
/// サーバーが 1 回の操作でクリップボードの変化を待つ上限 (`TIMEOUT` より短くする)。
const MAX_WAIT: Duration = Duration::from_secs(4);
const UNKNOWN_OPERATION: &str = "unknown file operation";
/// クリップボードへ渡すファイルを置く一時フォルダーの名前。
const STAGE_DIRECTORY: &str = "ruVNC-clip";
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
    /// サーバーが対応する機能 (`CAP_*`)。初めて必要になったときに問い合わせる。
    capabilities: OnceLock<u32>,
    /// 前の操作で使い終えた接続。続く操作で使い回す。
    idle: Mutex<Option<(Stream, Instant)>>,
    /// 接続を使い回せるよう、すべての操作を同じランタイムで動かす。
    runtime: OnceLock<tokio::runtime::Runtime>,
}

/// サーバーのクリップボードにあるファイルやフォルダー。
pub struct RemoteItem {
    pub path: String,
    pub folder: bool,
    /// ファイルの大きさ。フォルダーは 0。
    pub size: u64,
}

/// サーバーの版がフォルダーの作成と上書きに対応するか。
pub(crate) fn supports_extended(version: Option<&str>) -> bool {
    let Some(version) = version else {
        return false;
    };
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts.is_some_and(|parts| parts.as_slice() >= EXTENDED_SINCE.as_slice())
}

/// フォルダーのパスごとの一覧。開けないフォルダーは None。
type Listings = HashMap<String, Option<Vec<Entry>>>;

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
            capabilities: OnceLock::new(),
            idle: Mutex::new(None),
            runtime: OnceLock::new(),
        }
    }

    /// フォルダーの作成と上書きに対応するか (サーバー 0.7.3 以降)。
    pub fn extended(&self) -> bool {
        self.extended
    }

    pub fn session(&self) -> io::Result<FileSession<'_>> {
        let runtime = match self.runtime.get() {
            Some(runtime) => runtime,
            None => {
                let created = crate::session::runtime()?;
                self.runtime.get_or_init(|| created)
            }
        };
        Ok(FileSession {
            peer: self,
            runtime,
            stream: self.idle.lock().unwrap().take(),
            progress: None,
            cancel: None,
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
    runtime: &'a tokio::runtime::Runtime,
    stream: Option<(Stream, Instant)>,
    /// 送受信したバイト数を足していく先。
    progress: Option<Arc<AtomicU64>>,
    /// 知らせると、続けて転送しているファイルを途中でやめる。
    cancel: Option<Arc<Notify>>,
}

impl Drop for FileSession<'_> {
    fn drop(&mut self) {
        if self.peer.extended
            && let Some(stream) = self.stream.take()
            && let Ok(mut idle) = self.peer.idle.lock()
        {
            *idle = Some(stream);
        }
    }
}

impl FileSession<'_> {
    pub fn extended(&self) -> bool {
        self.peer.extended
    }

    /// サーバーが対応する機能 (`CAP_*`)。知らないサーバーは 0。
    pub fn capabilities(&mut self) -> io::Result<u32> {
        if let Some(&capabilities) = self.peer.capabilities.get() {
            return Ok(capabilities);
        }
        let mut stream = self.begin(CAPABILITIES, "")?;
        let result = self.runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                check(&mut stream).await?;
                stream.read_u32().await
            })
            .await?
        });
        let capabilities = match result {
            Ok(capabilities) => {
                self.finish(stream, Ok(()))?;
                capabilities
            }
            // 古いサーバーはここで接続を閉じる。次の操作はつなぎ直す。
            Err(error) if error.to_string() == UNKNOWN_OPERATION => 0,
            Err(error) => return Err(error),
        };
        let _ = self.peer.capabilities.set(capabilities);
        Ok(capabilities)
    }

    fn require(&mut self, capability: u32) -> io::Result<()> {
        if self.capabilities()? & capability == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "サーバーの ruVNC がこの機能に対応していません。サーバ更新をしてからお試しください。",
            ));
        }
        Ok(())
    }

    /// サーバーのクリップボードの変更番号と、そこにあるファイルやフォルダー。
    pub fn clipboard_files(&mut self) -> io::Result<(u32, Vec<RemoteItem>)> {
        self.require(CAP_CLIPBOARD)?;
        let mut stream = self.begin(CLIPBOARD_FILES, "")?;
        let result = self.runtime.block_on(read_clipboard_reply(&mut stream));
        self.finish(stream, result)
    }

    /// サーバーのクリップボードが `baseline` から変わり、ファイルが入るまで待つ。
    /// `timeout` までに入らなければ、そのときの変更番号だけを返す。
    pub fn wait_clipboard_files(
        &mut self,
        baseline: u32,
        timeout: Duration,
    ) -> io::Result<(u32, Vec<RemoteItem>)> {
        let start = Instant::now();
        if self.capabilities()? & CAP_CLIPBOARD_WAIT != 0 {
            let timeout = timeout.min(MAX_WAIT);
            let mut stream = self.begin(CLIPBOARD_WAIT, "")?;
            let result = self.runtime.block_on(async {
                tokio::time::timeout(TIMEOUT, async {
                    stream.write_u32(baseline).await?;
                    stream.write_u32(timeout.as_millis() as u32).await?;
                    stream.flush().await
                })
                .await??;
                read_clipboard_reply(&mut stream).await
            });
            return self.finish(stream, result);
        }
        loop {
            let (sequence, items) = self.clipboard_files()?;
            if sequence != baseline && !items.is_empty() {
                return Ok((sequence, items));
            }
            if start.elapsed() >= timeout {
                return Ok((sequence, Vec::new()));
            }
            std::thread::sleep(REMOTE_POLL);
        }
    }

    /// サーバーのマウスでドラッグしているファイルを、`timeout` まで待って調べる。
    /// なければ空。対応しないサーバーでも空を返す。
    pub fn dragged_files(&mut self, timeout: Duration) -> io::Result<Vec<RemoteItem>> {
        if self.capabilities()? & CAP_DRAG == 0 {
            return Ok(Vec::new());
        }
        let mut stream = self.begin(DRAG_FILES, "")?;
        let result = self.runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                stream
                    .write_u32(timeout.min(MAX_WAIT).as_millis() as u32)
                    .await?;
                stream.flush().await
            })
            .await??;
            read_clipboard_reply(&mut stream).await
        });
        Ok(self.finish(stream, result)?.1)
    }

    /// サーバーに新しい一時フォルダーを作り、そのパスと空き容量を返す。
    pub fn clipboard_stage(&mut self) -> io::Result<(String, u64)> {
        self.require(CAP_CLIPBOARD)?;
        let mut stream = self.begin(CLIPBOARD_STAGE, "")?;
        let result = self.runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                check(&mut stream).await?;
                let path = read_string(&mut stream).await?;
                Ok((path, stream.read_u64().await?))
            })
            .await?
        });
        self.finish(stream, result)
    }

    /// サーバーの一時フォルダー `stage` の中身を、サーバーのクリップボードに入れる。
    /// 入れた後のクリップボードの変更番号を返す。
    pub fn set_clipboard(&mut self, stage: &str) -> io::Result<u32> {
        self.require(CAP_CLIPBOARD)?;
        let mut stream = self.begin(CLIPBOARD_SET, stage)?;
        let result = self.runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                check(&mut stream).await?;
                stream.read_u32().await
            })
            .await?
        });
        self.finish(stream, result)
    }

    /// 操作を始める。失敗した操作の接続は使い回さない (やり取りの途中かもしれないため)。
    fn begin(&mut self, kind: u8, path: &str) -> io::Result<Stream> {
        let mut stream = self.connection()?;
        self.runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                stream.write_u8(kind).await?;
                write_string(&mut stream, path).await?;
                stream.flush().await
            })
            .await??;
            Ok(stream)
        })
    }

    /// 使い回せる接続があればそれを、なければ新しい接続を返す。
    fn connection(&mut self) -> io::Result<Stream> {
        let reuse = self
            .stream
            .take()
            .filter(|(_, used)| self.peer.extended && used.elapsed() < REUSE);
        match reuse {
            Some((stream, _)) => Ok(stream),
            None => self.runtime.block_on(self.peer.connect()),
        }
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
                read_entries(&mut stream).await
            })
            .await?
        });
        self.finish(stream, result)
    }

    /// `directory` とその中のフォルダーの一覧をまとめて調べる。対応しないサーバーでは空を返す。
    /// 数が多すぎるときは途中までの一覧を返す。
    fn list_tree(&mut self, directory: &str) -> io::Result<Listings> {
        if self.capabilities()? & CAP_TREE == 0 {
            return Ok(Listings::new());
        }
        let mut stream = self.begin(LIST_TREE, directory)?;
        let result = self.runtime.block_on(async {
            let mut listings = Listings::new();
            let mut total = 0;
            // 大きいフォルダーは調べ終わったものから届く。
            while let Some((path, entries)) = tokio::time::timeout(TIMEOUT, async {
                if stream.read_u8().await? == 0 {
                    return Ok::<_, io::Error>(None);
                }
                let path = read_string(&mut stream).await?;
                let entries = match stream.read_u8().await? {
                    0 => Some(read_entries(&mut stream).await?),
                    _ => None,
                };
                Ok(Some((path, entries)))
            })
            .await??
            {
                total += 1 + entries.as_ref().map_or(0, Vec::len);
                if total > MAX_FILES + MAX_ENTRIES {
                    return Err(invalid("too many entries"));
                }
                listings.insert(path, entries);
            }
            Ok(listings)
        });
        self.finish(stream, result)
    }

    /// サーバーにフォルダーを順に作る。同じ名前のフォルダーがあればそのまま使う。
    /// 応答を待たずに続けて頼む。失敗したら、それまでに作った件数とエラーを返す。
    fn make_folders(&mut self, folders: &[&str]) -> Result<(), (usize, io::Error)> {
        if !self.peer.extended {
            return Err((0, needs_extended()));
        }
        let stream = self.connection().map_err(|error| (0, error))?;
        let (mut reader, writer) = tokio::io::split(stream);
        let mut writer = BufWriter::new(writer);
        let mut made = 0;
        let result = self.runtime.block_on(async {
            let receive = async {
                for _ in folders {
                    tokio::time::timeout(TIMEOUT, check(&mut reader)).await??;
                    made += 1;
                }
                Ok(())
            };
            let send = async {
                for folder in folders {
                    tokio::time::timeout(TIMEOUT, async {
                        writer.write_u8(MAKE_FOLDER).await?;
                        write_string(&mut writer, folder).await
                    })
                    .await??;
                }
                tokio::time::timeout(TIMEOUT, writer.flush()).await?
            };
            tokio::try_join!(biased; receive, send)
        });
        result.map_err(|error| (made, error))?;
        self.stream = Some((reader.unsplit(writer.into_inner()), Instant::now()));
        Ok(())
    }

    /// ローカルのファイルをサーバーの `remote` へ送る。`replace` なら同名のファイルを置き換える。
    pub fn upload(&mut self, remote: &str, local: &Path, replace: bool) -> io::Result<()> {
        if replace && !self.peer.extended {
            return Err(needs_extended());
        }
        let timed = self.capabilities()? & CAP_TIMESTAMPS != 0;
        let (mut file, size, modified) = self.runtime.block_on(open_file(local))?;
        let kind = match (replace, timed) {
            (false, false) => UPLOAD,
            (true, false) => UPLOAD_REPLACE,
            (false, true) => UPLOAD_TIMED,
            (true, true) => UPLOAD_REPLACE_TIMED,
        };
        let mut stream = self.begin(kind, remote)?;
        let progress = self.progress.clone();
        let result = self.runtime.block_on(async {
            tokio::time::timeout(TIMEOUT, async {
                stream.write_u64(size).await?;
                if timed {
                    stream.write_u64(to_millis(modified)).await?;
                }
                stream.flush().await?;
                check(&mut stream).await
            })
            .await??;
            copy_exact(&mut file, &mut stream, size, progress.as_deref()).await?;
            // サーバーはディスクへ書き終えてから答えるため、大きいファイルほど待つ。
            tokio::time::timeout(saving_time(size), check(&mut stream)).await?
        });
        self.finish(stream, result)
    }

    /// サーバーの `remote` をローカルへ受け取る。`replace` なら同名のファイルを置き換える。
    pub fn download(&mut self, remote: &str, local: &Path, replace: bool) -> io::Result<()> {
        let timed = self.capabilities()? & CAP_TIMESTAMPS != 0;
        let mut stream = self.begin(if timed { DOWNLOAD_TIMED } else { DOWNLOAD }, remote)?;
        let progress = self.progress.clone();
        let result = self.runtime.block_on(receive_file(
            &mut stream,
            timed,
            local,
            replace,
            progress.as_deref(),
        ));
        self.finish(stream, result)
    }

    /// `files` を順に転送する。対応するサーバーとは、1 件ごとの応答を待たずに続けて進める。
    /// 失敗したら、それまでに終えた件数とエラーを返す。
    fn transfer(&mut self, files: &[&FileStep], send: bool) -> Result<(), (usize, io::Error)> {
        let capabilities = self.capabilities().map_err(|error| (0, error))?;
        let queued = if send {
            capabilities & CAP_QUEUED != 0
        } else {
            self.peer.extended
        };
        if !queued || (files.len() < 2 && self.cancel.is_none()) {
            for (done, file) in files.iter().enumerate() {
                if send {
                    self.upload(&file.remote, &file.local, file.exists)
                } else {
                    self.download(&file.remote, &file.local, file.exists)
                }
                .map_err(|error| (done, error))?;
            }
            return Ok(());
        }
        let stream = self.connection().map_err(|error| (0, error))?;
        let progress = self.progress.clone();
        let progress = progress.as_deref();
        let cancel = self.cancel.clone();
        let stream = self.runtime.block_on(async {
            let transfer = async {
                if send {
                    send_queued(stream, files, progress).await
                } else {
                    let timed = capabilities & CAP_TIMESTAMPS != 0;
                    receive_queued(stream, files, timed, progress).await
                }
            };
            let cancelled = async {
                match &cancel {
                    Some(cancel) => cancel.notified().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                result = transfer => result,
                () = cancelled => Err((0, io::ErrorKind::Interrupted.into())),
            }
        })?;
        self.stream = Some((stream, Instant::now()));
        Ok(())
    }
}

/// 応答を待たずに進めたファイルの記録。
struct Queue {
    /// 始めたファイルまでの大きさの合計。
    ends: RefCell<Vec<u64>>,
    /// 終えたファイルの数。
    done: watch::Sender<usize>,
}

impl Queue {
    fn new() -> Self {
        Self {
            ends: RefCell::default(),
            done: watch::Sender::new(0),
        }
    }

    fn started(&self) -> usize {
        self.ends.borrow().len()
    }

    fn done(&self) -> usize {
        *self.done.borrow()
    }

    fn start(&self, size: u64) {
        let mut ends = self.ends.borrow_mut();
        let total = ends.last().copied().unwrap_or(0);
        ends.push(total.saturating_add(size));
    }

    fn finish_one(&self) {
        self.done.send_modify(|done| *done += 1);
    }

    /// `done` 件を終えたとき、次のファイルを始めてよいか。
    fn has_room(&self, done: usize) -> bool {
        let ends = self.ends.borrow();
        let total = |count: usize| count.checked_sub(1).map_or(0, |last| ends[last]);
        ends.len() - done < QUEUE_FILES && total(ends.len()) - total(done) <= QUEUE_BYTES
    }

    async fn room(&self) {
        let _ = self
            .done
            .subscribe()
            .wait_for(|&done| self.has_room(done))
            .await;
    }

    /// 始めたファイルをすべて終えるまで待つ。
    async fn drained(&self) {
        let started = self.started();
        let _ = self
            .done
            .subscribe()
            .wait_for(|&done| done >= started)
            .await;
    }
}

/// `UPLOAD_QUEUED` でファイルを続けて送り、並行して 1 件ずつの結果を受け取る。
async fn send_queued(
    stream: Stream,
    files: &[&FileStep],
    progress: Option<&AtomicU64>,
) -> Result<Stream, (usize, io::Error)> {
    let (mut reader, writer) = tokio::io::split(stream);
    let mut writer = BufWriter::with_capacity(CHUNK, writer);
    let queue = Queue::new();
    // 中身まで送り終えたファイルの数。保存の待ち時間はそこから数える。
    let sent = watch::Sender::new(0);
    let receive = async {
        let mut sent = sent.subscribe();
        for index in 0..files.len() {
            let late = async {
                let _ = sent.wait_for(|&sent| sent > index).await;
                let size = {
                    let ends = queue.ends.borrow();
                    ends[index] - index.checked_sub(1).map_or(0, |last| ends[last])
                };
                tokio::time::sleep(saving_time(size)).await;
            };
            tokio::select! {
                biased;
                status = check(&mut reader) => status?,
                () = late => return Err(io::ErrorKind::TimedOut.into()),
            }
            queue.finish_one();
        }
        Ok(())
    };
    let send = async {
        for file in files {
            queue.room().await;
            let (mut source, size, modified) = match open_file(&file.local).await {
                Ok(opened) => opened,
                Err(error) => {
                    // 送り終えた分の結果を受け取ってから、このファイルの失敗として終える。
                    queue.drained().await;
                    return Err(error);
                }
            };
            queue.start(size);
            tokio::time::timeout(TIMEOUT, async {
                writer.write_u8(UPLOAD_QUEUED).await?;
                write_string(&mut writer, &file.remote).await?;
                writer.write_u64(size).await?;
                writer.write_u64(to_millis(modified)).await?;
                writer.write_u8(u8::from(file.exists)).await
            })
            .await??;
            copy_exact(&mut source, &mut writer, size, progress).await?;
            sent.send_modify(|sent| *sent += 1);
        }
        Ok(())
    };
    // 送信も同時に失敗したときは、理由の分かるサーバーの答えを優先する。
    let result = tokio::try_join!(biased; receive, send);
    match result {
        Ok(_) => Ok(reader.unsplit(writer.into_inner())),
        Err(error) => Err((queue.done(), error)),
    }
}

/// ファイルの要求を先に出しておき、届いた順に保存する。操作はこれまでと同じなので、
/// 接続を使い回せるサーバー (0.7.3 以降) ならどれとでも使える。
async fn receive_queued(
    stream: Stream,
    files: &[&FileStep],
    timed: bool,
    progress: Option<&AtomicU64>,
) -> Result<Stream, (usize, io::Error)> {
    let (mut reader, writer) = tokio::io::split(stream);
    let mut writer = BufWriter::with_capacity(CHUNK, writer);
    let queue = Queue::new();
    let receive = async {
        for file in files {
            receive_file(&mut reader, timed, &file.local, file.exists, progress).await?;
            queue.finish_one();
        }
        Ok(())
    };
    let send = async {
        for file in files {
            if !queue.has_room(queue.done()) {
                tokio::time::timeout(TIMEOUT, writer.flush()).await??;
                queue.room().await;
            }
            queue.start(file.size);
            tokio::time::timeout(TIMEOUT, async {
                writer
                    .write_u8(if timed { DOWNLOAD_TIMED } else { DOWNLOAD })
                    .await?;
                write_string(&mut writer, &file.remote).await
            })
            .await??;
        }
        tokio::time::timeout(TIMEOUT, writer.flush()).await?
    };
    let result = tokio::try_join!(biased; receive, send);
    match result {
        Ok(_) => Ok(reader.unsplit(writer.into_inner())),
        Err(error) => Err((queue.done(), error)),
    }
}

/// 要求したファイルを受け取り、`local` へ保存する。
async fn receive_file(
    stream: &mut (impl AsyncRead + Unpin),
    timed: bool,
    local: &Path,
    replace: bool,
    progress: Option<&AtomicU64>,
) -> io::Result<()> {
    let (size, modified) = tokio::time::timeout(TIMEOUT, async {
        check(stream).await?;
        let size = stream.read_u64().await?;
        let modified = if timed { stream.read_u64().await? } else { 0 };
        Ok::<_, io::Error>((size, from_millis(modified)))
    })
    .await??;
    let pending = Pending::create(local, replace).await?;
    let target = Target {
        path: local,
        replace,
        modified,
    };
    finish_save(stream, size, pending, target, progress).await
}

/// 送るファイルを開き、大きさと更新日時を調べる。
async fn open_file(path: &Path) -> io::Result<(tokio::fs::File, u64, Option<SystemTime>)> {
    let file = tokio::fs::File::open(path).await?;
    let info = file.metadata().await?;
    if !info.is_file() {
        return Err(invalid("select a regular file"));
    }
    Ok((file, info.len(), info.modified().ok()))
}

/// サーバーのクリップボードの変更番号とファイルの一覧を読む。
async fn read_clipboard_reply(
    stream: &mut (impl AsyncRead + Unpin),
) -> io::Result<(u32, Vec<RemoteItem>)> {
    tokio::time::timeout(TIMEOUT, async {
        check(stream).await?;
        let sequence = stream.read_u32().await?;
        let count = stream.read_u32().await? as usize;
        if count > MAX_ENTRIES {
            return Err(invalid("too many entries"));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let path = read_string(stream).await?;
            let folder = stream.read_u8().await? != 0;
            let size = stream.read_u64().await?;
            items.push(RemoteItem { path, folder, size });
        }
        Ok((sequence, items))
    })
    .await?
}

/// 更新日時を UNIX 時刻のミリ秒で表す。分からなければ 0。
fn to_millis(time: Option<SystemTime>) -> u64 {
    time.and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| {
            elapsed.as_millis().min(u128::from(u64::MAX)) as u64
        })
}

fn from_millis(millis: u64) -> Option<SystemTime> {
    (millis != 0).then(|| SystemTime::UNIX_EPOCH + Duration::from_millis(millis))
}

/// このプログラム (サービスで動くサーバーでは、その SYSTEM のプロセス) を起動した時刻。
static STARTED: OnceLock<SystemTime> = OnceLock::new();

/// 起動したことを記録し、前回までに作った一時フォルダーを消す。
/// 貼り付けがいつ終わるか分からないため、使っている間は消さず、次に起動したときに消す。
pub fn mark_started() {
    set_started(SystemTime::now());
}

/// ビューアー用。一時フォルダーにプロセス ID を付け、同時に開いているほかのビューアーの分は消さない。
pub fn mark_viewer_started() {
    let _ = OWNER.set(std::process::id());
    mark_started();
}

/// 一時フォルダーの名前に付けるプロセス ID (ビューアーのみ)。
static OWNER: OnceLock<u32> = OnceLock::new();

/// 一時フォルダーの名前から、作ったプロセスの ID と乱数部分を読む。
fn parse_stage_name(name: &str) -> Option<(Option<u32>, &str)> {
    let (owner, nonce) = match name.split_once('-') {
        Some((owner, nonce)) => (Some(owner.parse().ok()?), nonce),
        None => (None, name),
    };
    (nonce.len() == 16 && nonce.bytes().all(|b| b.is_ascii_hexdigit())).then_some((owner, nonce))
}

#[cfg(windows)]
fn process_running(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return false;
    };
    let mut code = 0;
    let running =
        unsafe { GetExitCodeProcess(process, &mut code) }.is_ok() && code == STILL_ACTIVE.0 as u32;
    let _ = unsafe { CloseHandle(process) };
    running
}

#[cfg(not(windows))]
fn process_running(_pid: u32) -> bool {
    false
}

fn set_started(time: SystemTime) {
    let _ = STARTED.set(time);
    remove_old_stages();
}

/// 起動より前に作った一時フォルダーを消す。開いているファイルがあれば残し、次の機会に消す。
fn remove_old_stages() {
    let Some(&started) = STARTED.get() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir().join(STAGE_DIRECTORY)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((owner, _)) = name.to_str().and_then(parse_stage_name) else {
            continue;
        };
        if owner.is_some_and(process_running) {
            continue;
        }
        let created = entry
            .metadata()
            .and_then(|info| info.created().or_else(|_| info.modified()));
        if created.is_ok_and(|created| created < started) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// クリップボードへ渡すファイルを置く、新しい一時フォルダーを作る。
pub fn new_stage() -> io::Result<PathBuf> {
    let root = std::env::temp_dir().join(STAGE_DIRECTORY);
    // サービスでは利用者ごとの一時フォルダーを使うため、ここで前回の分を消す。
    remove_old_stages();
    let mut nonce = [0; 8];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let nonce = u64::from_be_bytes(nonce);
    let name = match OWNER.get() {
        Some(pid) => format!("{pid}-{nonce:016x}"),
        None => format!("{nonce:016x}"),
    };
    let path = root.join(name);
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

/// `stage` が `new_stage` の作る一時フォルダーか。
fn is_stage(stage: &Path) -> bool {
    let root = std::env::temp_dir().join(STAGE_DIRECTORY);
    stage.parent() == Some(root.as_path())
        && stage
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(parse_stage_name)
            .is_some()
}

/// 一時フォルダーの直下にあるもの (クリップボードに入れるファイルやフォルダー)。
pub fn stage_items(stage: &Path) -> io::Result<Vec<PathBuf>> {
    let mut items: Vec<PathBuf> = std::fs::read_dir(stage)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<_>>()?;
    items.retain(|path| {
        !path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".ruvnc-transfer-"))
    });
    items.sort();
    Ok(items)
}

/// `path` のあるドライブの空き容量。分からなければ `u64::MAX`。
#[cfg(windows)]
pub fn free_space(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0;
    match unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) } {
        Ok(()) => available,
        Err(_) => u64::MAX,
    }
}

#[cfg(not(windows))]
pub fn free_space(_path: &Path) -> u64 {
    u64::MAX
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
    /// 大きさ (バイト)。
    pub size: u64,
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
                plan.add_file(
                    remote,
                    local.clone(),
                    existing.get(name).copied(),
                    info.len(),
                );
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
                let size = entry.metadata().map_or(0, |info| info.len());
                self.add_file(target, path, existing, size);
            } else {
                // シンボリックリンクなどはたどらない。
                self.blocked.push(path.display().to_string());
            }
        }
        Ok(())
    }

    /// サーバーのファイルとフォルダーをローカルの `directory` へ受け取る計画を立てる。
    pub fn receive(
        session: &mut FileSession<'_>,
        remotes: &[RemoteItem],
        directory: &Path,
    ) -> io::Result<Self> {
        let mut plan = Self::new(false);
        for item in remotes {
            let remote = &item.path;
            let Some(local) = received_path(remote, directory) else {
                plan.blocked.push(remote.clone());
                continue;
            };
            if item.folder {
                let mut listings = session.list_tree(remote)?;
                plan.receive_folder(session, &mut listings, remote, local, 0)?;
            } else {
                let existing = local_kind(&local);
                plan.add_file(remote.clone(), local, existing, item.size);
            }
        }
        Ok(plan)
    }

    /// 1 つのファイルを指定の名前で受け取る。上書きの確認はファイルの保存ダイアログで済んでいる。
    pub fn receive_as(remote: String, local: PathBuf, size: u64) -> Self {
        let mut plan = Self::new(false);
        let existing = local_kind(&local);
        plan.add_file(remote, local, existing, size);
        plan
    }

    fn receive_folder(
        &mut self,
        session: &mut FileSession<'_>,
        listings: &mut Listings,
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
        let listed = match listings.remove(remote) {
            Some(Some(entries)) => Ok(entries),
            Some(None) => Err(io::ErrorKind::PermissionDenied.into()),
            // まとめて調べられないサーバーか、多すぎて途中までの一覧になったとき。
            None => session.list(remote),
        };
        let entries = match listed {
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
                self.receive_folder(session, listings, &path, target, depth + 1)?;
            } else {
                let existing = local_kind(&target);
                self.add_file(path, target, existing, entry.size);
            }
        }
        Ok(())
    }

    fn add_file(&mut self, remote: String, local: PathBuf, existing: Option<bool>, size: u64) {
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
                size,
            }),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.folders.is_empty()
    }

    /// 転送するファイルの合計 (バイト)。
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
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
        self.run_with_progress(peer, overwrite, None)
    }

    /// `run` と同じ。送受信したバイト数を `progress` に足していく。
    pub fn run_with_progress(
        &self,
        peer: &FilePeer,
        overwrite: bool,
        progress: Option<Arc<AtomicU64>>,
    ) -> io::Result<String> {
        self.run_cancellable(peer, overwrite, progress, None)
    }

    /// `run_with_progress` と同じ。`cancel` に知らせると、`Interrupted` のエラーで途中でやめる。
    pub fn run_cancellable(
        &self,
        peer: &FilePeer,
        overwrite: bool,
        progress: Option<Arc<AtomicU64>>,
        cancel: Option<Arc<Notify>>,
    ) -> io::Result<String> {
        if self.files.len() > MAX_FILES {
            return Err(invalid("too many files"));
        }
        let mut session = peer.session()?;
        session.progress = progress.clone();
        session.cancel = cancel;
        let mut skipped = 0;
        let failed = |sent: usize, name: &str, error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("{sent} 件を転送した後、{name} で失敗しました。\n{error}"),
            )
        };
        if self.send {
            let folders: Vec<_> = self.folders.iter().map(|(remote, _)| &**remote).collect();
            if !folders.is_empty()
                && let Err((made, error)) = session.make_folders(&folders)
            {
                return Err(failed(0, folders.get(made).unwrap_or(&""), error));
            }
        } else {
            for (_, local) in &self.folders {
                std::fs::create_dir_all(local)
                    .map_err(|error| failed(0, &local.display().to_string(), error))?;
            }
        }
        let mut files = Vec::with_capacity(self.files.len());
        for file in &self.files {
            if file.exists && !overwrite {
                skipped += 1;
                if let Some(progress) = &progress {
                    progress.fetch_add(file.size, Ordering::Relaxed);
                }
            } else {
                files.push(file);
            }
        }
        if let Err((sent, error)) = session.transfer(&files, self.send) {
            let name = files
                .get(sent)
                .map_or_else(Default::default, |file| self.target_name(file));
            return Err(failed(sent, &name, error));
        }
        let sent = files.len();
        let replaced = files.iter().filter(|file| file.exists).count();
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
    let timed = matches!(kind, UPLOAD_TIMED | UPLOAD_REPLACE_TIMED | UPLOAD_QUEUED);
    let (path, size, modified) = tokio::time::timeout(TIMEOUT, async {
        let path = read_string(stream).await?;
        let size = if matches!(kind, UPLOAD | UPLOAD_REPLACE) || timed {
            stream.read_u64().await?
        } else {
            0
        };
        let modified = if timed { stream.read_u64().await? } else { 0 };
        Ok::<_, io::Error>((path, size, from_millis(modified)))
    })
    .await??;
    match kind {
        CAPABILITIES => {
            let mut capabilities = CAP_TIMESTAMPS | CAP_QUEUED | CAP_TREE;
            if cfg!(windows) {
                capabilities |= CAP_CLIPBOARD | CAP_CLIPBOARD_WAIT | CAP_DRAG;
            }
            tokio::time::timeout(TIMEOUT, async {
                report(stream, Ok(())).await?;
                stream.write_u32(capabilities).await?;
                stream.flush().await
            })
            .await?
        }
        CLIPBOARD_FILES | CLIPBOARD_WAIT | DRAG_FILES => {
            let files = if kind == DRAG_FILES {
                let timeout = tokio::time::timeout(TIMEOUT, stream.read_u32()).await??;
                let timeout = Duration::from_millis(timeout.into()).min(MAX_WAIT);
                tokio::task::spawn_blocking(move || dragged_files(timeout))
                    .await
                    .map_err(io::Error::other)?
            } else if kind == CLIPBOARD_WAIT {
                let (baseline, timeout) = tokio::time::timeout(TIMEOUT, async {
                    Ok::<_, io::Error>((stream.read_u32().await?, stream.read_u32().await?))
                })
                .await??;
                wait_clipboard_files(baseline, Duration::from_millis(timeout.into())).await
            } else {
                tokio::task::spawn_blocking(clipboard_files)
                    .await
                    .map_err(io::Error::other)?
            };
            tokio::time::timeout(TIMEOUT, async {
                if let Some((sequence, items)) = report(stream, files).await? {
                    stream.write_u32(sequence).await?;
                    stream.write_u32(items.len() as u32).await?;
                    for item in items {
                        write_string(stream, &item.path).await?;
                        stream.write_u8(u8::from(item.folder)).await?;
                        stream.write_u64(item.size).await?;
                    }
                }
                stream.flush().await
            })
            .await?
        }
        CLIPBOARD_STAGE => {
            let stage = tokio::task::spawn_blocking(|| {
                let stage = new_stage()?;
                let path = stage
                    .to_str()
                    .ok_or_else(|| invalid("temporary folder path is not Unicode"))?
                    .to_owned();
                Ok((path, free_space(&stage)))
            })
            .await
            .map_err(io::Error::other)?;
            tokio::time::timeout(TIMEOUT, async {
                if let Some((path, free)) = report(stream, stage).await? {
                    write_string(stream, &path).await?;
                    stream.write_u64(free).await?;
                }
                stream.flush().await
            })
            .await?
        }
        CLIPBOARD_SET => {
            let result = tokio::task::spawn_blocking(move || {
                let stage = PathBuf::from(path);
                if !is_stage(&stage) {
                    return Err(invalid("not a clipboard staging folder"));
                }
                set_clipboard_files(&stage_items(&stage)?)
            })
            .await
            .map_err(io::Error::other)?;
            tokio::time::timeout(TIMEOUT, async {
                if let Some(sequence) = report(stream, result).await? {
                    stream.write_u32(sequence).await?;
                }
                stream.flush().await
            })
            .await?
        }
        LIST => {
            let entries = tokio::task::spawn_blocking(move || list(&path))
                .await
                .map_err(io::Error::other)?;
            tokio::time::timeout(TIMEOUT, async {
                if let Some(entries) = report(stream, entries).await? {
                    write_entries(stream, &entries).await?;
                }
                stream.flush().await
            })
            .await?
        }
        LIST_TREE => {
            let (found, mut listings) = tokio::sync::mpsc::channel(16);
            // 相手が切断すると受け取り側がなくなり、調べるのをやめる。
            tokio::task::spawn_blocking(move || list_tree(path, &found));
            let mut writer = BufWriter::with_capacity(CHUNK, stream);
            while let Some((path, entries)) = listings.recv().await {
                tokio::time::timeout(TIMEOUT, async {
                    writer.write_u8(1).await?;
                    write_string(&mut writer, &path).await?;
                    match &entries {
                        Some(entries) => {
                            writer.write_u8(0).await?;
                            write_entries(&mut writer, entries).await?;
                        }
                        None => writer.write_u8(1).await?,
                    }
                    if listings.is_empty() {
                        writer.flush().await?;
                    }
                    Ok::<_, io::Error>(())
                })
                .await??;
            }
            tokio::time::timeout(TIMEOUT, async {
                writer.write_u8(0).await?;
                writer.flush().await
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
        UPLOAD | UPLOAD_REPLACE | UPLOAD_TIMED | UPLOAD_REPLACE_TIMED => {
            let replace = matches!(kind, UPLOAD_REPLACE | UPLOAD_REPLACE_TIMED);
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
            let target = Target {
                path: &path,
                replace,
                modified,
            };
            let result = finish_save(stream, size, pending, target, None).await;
            tokio::time::timeout(TIMEOUT, report(stream, result)).await??;
            Ok(())
        }
        UPLOAD_QUEUED => {
            let replace = tokio::time::timeout(TIMEOUT, stream.read_u8()).await?? != 0;
            let result = async {
                let path = validate_path(&path, false)?;
                let pending = Pending::create(path, replace).await?;
                let target = Target {
                    path,
                    replace,
                    modified,
                };
                finish_save(stream, size, pending, target, None).await
            }
            .await;
            let saved = tokio::time::timeout(TIMEOUT, report(stream, result)).await??;
            if saved.is_none() {
                // 続くファイルがもう送られてきている。中身を操作として読まないよう、相手が
                // 閉じるまで読み捨てる (先に閉じると、失敗の理由が相手に届かないことがある)。
                let mut bytes = vec![0; CHUNK];
                while tokio::time::timeout(TIMEOUT, stream.read(&mut bytes)).await?? > 0 {}
            }
            Ok(())
        }
        DOWNLOAD | DOWNLOAD_TIMED => {
            let file = async { open_file(validate_path(&path, false)?).await }.await;
            let Some((mut file, size, modified)) =
                tokio::time::timeout(TIMEOUT, report(stream, file)).await??
            else {
                return Ok(());
            };
            tokio::time::timeout(TIMEOUT, async {
                stream.write_u64(size).await?;
                if kind == DOWNLOAD_TIMED {
                    stream.write_u64(to_millis(modified)).await?;
                }
                Ok::<_, io::Error>(())
            })
            .await??;
            copy_exact(&mut file, stream, size, None).await
        }
        _ => {
            tokio::time::timeout(
                TIMEOUT,
                report::<()>(stream, Err(invalid(UNKNOWN_OPERATION))),
            )
            .await??;
            // 知らない操作の続きは読めないため、接続を終える。
            Err(invalid(UNKNOWN_OPERATION))
        }
    }
}

/// サーバーのクリップボードにあるファイルやフォルダー。
#[cfg(windows)]
fn clipboard_files() -> io::Result<(u32, Vec<RemoteItem>)> {
    let (sequence, paths) = crate::platform::windows::read_clipboard_files()?;
    Ok((sequence, remote_items(paths)))
}

/// ドラッグしているファイル。変更番号の欄は使わない。
#[cfg(windows)]
fn dragged_files(timeout: Duration) -> io::Result<(u32, Vec<RemoteItem>)> {
    let paths = crate::platform::windows::drag::dragged_files(timeout)?;
    Ok((0, remote_items(paths)))
}

#[cfg(not(windows))]
fn dragged_files(_timeout: Duration) -> io::Result<(u32, Vec<RemoteItem>)> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// 送れるファイルやフォルダーだけを、大きさを添えて返す。
#[cfg(windows)]
fn remote_items(paths: Vec<PathBuf>) -> Vec<RemoteItem> {
    let mut items = Vec::new();
    for path in paths {
        // ドライブのパスで表せないもの (ネットワーク上の場所など) は扱わない。
        let Some(text) = path
            .to_str()
            .filter(|text| validate_path(text, false).is_ok())
        else {
            continue;
        };
        let Ok(info) = std::fs::metadata(&path) else {
            continue;
        };
        items.push(RemoteItem {
            path: text.to_owned(),
            folder: info.is_dir(),
            size: if info.is_file() { info.len() } else { 0 },
        });
    }
    items
}

#[cfg(not(windows))]
fn clipboard_files() -> io::Result<(u32, Vec<RemoteItem>)> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// クリップボードが `baseline` から変わり、ファイルが入るまで待つ。
/// `timeout` までに入らなければ、そのときの変更番号と空の一覧を返す。
#[cfg(windows)]
async fn wait_clipboard_files(
    baseline: u32,
    timeout: Duration,
) -> io::Result<(u32, Vec<RemoteItem>)> {
    use crate::platform::windows::{clipboard_has_files, clipboard_sequence};
    let deadline = Instant::now() + timeout.min(MAX_WAIT);
    let mut seen = baseline;
    loop {
        let sequence = clipboard_sequence();
        if sequence != seen && clipboard_has_files() {
            // コピーしたアプリがまだ開いていて読めないときは、次の周回で読み直す。
            if let Ok((sequence, items)) = tokio::task::spawn_blocking(clipboard_files)
                .await
                .map_err(io::Error::other)?
            {
                if sequence != baseline && !items.is_empty() {
                    return Ok((sequence, items));
                }
                seen = sequence;
            }
        }
        if Instant::now() >= deadline {
            return Ok((clipboard_sequence(), Vec::new()));
        }
        tokio::time::sleep(WAIT_POLL).await;
    }
}

#[cfg(not(windows))]
async fn wait_clipboard_files(
    _baseline: u32,
    _timeout: Duration,
) -> io::Result<(u32, Vec<RemoteItem>)> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// ファイルをクリップボードに入れ、そのときの変更番号を返す。
#[cfg(windows)]
fn set_clipboard_files(paths: &[PathBuf]) -> io::Result<u32> {
    crate::platform::windows::write_clipboard_files(paths)?;
    Ok(crate::platform::windows::clipboard_sequence())
}

#[cfg(not(windows))]
fn set_clipboard_files(_paths: &[PathBuf]) -> io::Result<u32> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

async fn copy_exact(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    mut size: u64,
    progress: Option<&AtomicU64>,
) -> io::Result<()> {
    let mut bytes = vec![0; CHUNK];
    while size > 0 {
        let count = size.min(CHUNK as u64) as usize;
        tokio::time::timeout(TIMEOUT, from.read_exact(&mut bytes[..count])).await??;
        tokio::time::timeout(TIMEOUT, to.write_all(&bytes[..count])).await??;
        size -= count as u64;
        if let Some(progress) = progress {
            progress.fetch_add(count as u64, Ordering::Relaxed);
        }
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

async fn read_entries(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<Entry>> {
    let count = stream.read_u32().await? as usize;
    if count > MAX_ENTRIES {
        return Err(invalid("too many entries"));
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let name = read_string(stream).await?;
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
}

async fn write_entries(
    stream: &mut (impl AsyncWrite + Unpin),
    entries: &[Entry],
) -> io::Result<()> {
    stream.write_u32(entries.len() as u32).await?;
    for entry in entries {
        write_string(stream, &entry.name).await?;
        stream.write_u8(u8::from(entry.directory)).await?;
        stream.write_u64(entry.size).await?;
    }
    Ok(())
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

/// サーバーの `remote` を `directory` へ受け取るときのパス。使えない名前なら None。
/// 名前はサーバーから届くので、`..` や `C:` で `directory` の外を指させない。
pub fn received_path(remote: &str, directory: &Path) -> Option<PathBuf> {
    let name = remote.trim_end_matches('\\').rsplit('\\').next()?;
    safe_name(name).then(|| directory.join(name))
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

/// `root` とその中のフォルダーの一覧を、親から順に `found` へ送る。深さと数の上限で打ち切る。
fn list_tree(root: String, found: &tokio::sync::mpsc::Sender<(String, Option<Vec<Entry>>)>) {
    let mut folders = std::collections::VecDeque::from([(root, 0)]);
    let mut total = 0;
    while let Some((path, depth)) = folders.pop_front() {
        let entries = list(&path).ok();
        for entry in entries.iter().flatten().filter(|entry| entry.directory) {
            let child = remote_join(&path, &entry.name);
            if depth + 1 < MAX_DEPTH && child.len() <= MAX_PATH {
                folders.push_back((child, depth + 1));
            }
        }
        total += 1 + entries.as_ref().map_or(0, Vec::len);
        if found.blocking_send((path, entries)).is_err() || total > MAX_FILES {
            return;
        }
    }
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

/// 保存先と、置き換えるか、付ける更新日時。
struct Target<'a> {
    path: &'a Path,
    replace: bool,
    modified: Option<SystemTime>,
}

async fn finish_save(
    stream: &mut (impl AsyncRead + Unpin),
    size: u64,
    pending: (Pending, tokio::fs::File),
    target: Target<'_>,
    progress: Option<&AtomicU64>,
) -> io::Result<()> {
    let (work, mut file) = pending;
    copy_exact(stream, &mut file, size, progress).await?;
    file.sync_all().await?;
    if let Some(modified) = target.modified {
        let file = file.into_std().await;
        // 日時を付けられなくても中身は保存する。
        if let Err(error) = file.set_modified(modified) {
            crate::log_error!("File transfer: could not set the modified time: {error}");
        }
    } else {
        drop(file);
    }
    publish(&work.0, target.path, target.replace)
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
    // 一時フォルダーを「サーバーの起動より前のもの」だけ消せるよう、起動した時刻を伝える。
    let started = to_millis(STARTED.get().copied());
    tokio::time::timeout(TIMEOUT, worker.write_u64(started)).await??;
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
        let started = tokio::time::timeout(TIMEOUT, socket.read_u64()).await??;
        if let Some(started) = from_millis(started) {
            let _ = STARTED.set(started);
        }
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
        plan.add_file(r"C:\a".into(), PathBuf::from("a"), None, 1);
        plan.add_file(r"C:\b".into(), PathBuf::from("b"), Some(false), 2);
        plan.add_file(r"C:\c".into(), PathBuf::from("c"), Some(true), 4);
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
            capabilities: OnceLock::new(),
            idle: Mutex::new(None),
            runtime: OnceLock::new(),
        }
    }

    fn write(path: &Path, data: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    fn item(path: String, folder: bool) -> RemoteItem {
        RemoteItem {
            path,
            folder,
            size: 0,
        }
    }

    fn modified(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn modified_time_round_trips_in_milliseconds() {
        let time = SystemTime::UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
        assert_eq!(from_millis(to_millis(Some(time))), Some(time));
        assert_eq!(to_millis(None), 0);
        assert_eq!(from_millis(0), None);
    }

    /// 古いサーバーは機能の問い合わせを断る。そのときは対応する機能がないものとして続ける。
    #[test]
    fn old_server_has_no_capabilities() {
        let peer = responder(|mut stream| async move {
            stream.write_u8(0).await.unwrap();
            let kind = stream.read_u8().await.unwrap();
            let _ = read_string(&mut stream).await;
            assert_eq!(kind, CAPABILITIES);
            report::<()>(&mut stream, Err(invalid(UNKNOWN_OPERATION)))
                .await
                .unwrap();
        });
        let mut session = peer.session().unwrap();
        assert_eq!(session.capabilities().unwrap(), 0);
        let error = session.clipboard_files().err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    /// 一時フォルダーへ送ったファイルを、サーバーの操作でクリップボードに入れ、読み戻せる。
    /// 実際のクリップボードを書き換えるため、明示したときだけ動かす
    /// (`cargo test --locked -- --ignored clipboard`)。
    #[cfg(windows)]
    #[test]
    #[ignore = "overwrites the clipboard"]
    fn clipboard_round_trip_through_server() {
        let local = TempDir::new("clip-local");
        write(&local.join("a.txt"), b"alpha");
        write(&local.join(r"folder\b.txt"), b"beta");
        let peer = local_peer();
        let mut session = peer.session().unwrap();
        assert_eq!(
            session.capabilities().unwrap(),
            CAP_TIMESTAMPS | CAP_CLIPBOARD | CAP_QUEUED | CAP_CLIPBOARD_WAIT | CAP_TREE | CAP_DRAG
        );
        let (stage, free) = session.clipboard_stage().unwrap();
        assert!(free > 0);
        let locals = [local.join("a.txt"), local.join("folder")];
        let plan = Plan::send(&mut session, &stage, &locals).unwrap();
        plan.run(&peer, false).unwrap();
        let sequence = session.set_clipboard(&stage).unwrap();
        // 一時フォルダーでないものは入れない。
        assert!(session.set_clipboard(&local.remote("")).is_err());

        // 変わっていなければ時間まで待って空を返し、変わっていればすぐ返す。
        let wait = Duration::from_millis(100);
        let (now, items) = session.wait_clipboard_files(sequence, wait).unwrap();
        assert_eq!((now, items.len()), (sequence, 0));
        let start = Instant::now();
        let (now, items) = session
            .wait_clipboard_files(sequence.wrapping_sub(1), Duration::from_secs(3))
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!((now, items.len()), (sequence, 2));

        let (now, items) = session.clipboard_files().unwrap();
        assert_eq!(now, sequence);
        let names: Vec<_> = items
            .iter()
            .map(|item| {
                (
                    item.path.rsplit('\\').next().unwrap().to_owned(),
                    item.folder,
                    item.size,
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("a.txt".to_owned(), false, 5),
                ("folder".to_owned(), true, 0)
            ]
        );

        // 受け取る側: クリップボードのファイルを一時フォルダーへ受け取る。
        let back = TempDir::new("clip-back");
        let plan = Plan::receive(&mut session, &items, &back.0).unwrap();
        assert_eq!(plan.total_bytes(), 9);
        plan.run(&peer, false).unwrap();
        assert_eq!(std::fs::read(back.join(r"folder\b.txt")).unwrap(), b"beta");
        let _ = std::fs::remove_dir_all(&stage);
    }

    /// 一時フォルダーの名前は、ビューアーならプロセス ID 付き、サーバーなら乱数だけ。
    /// それ以外のフォルダーはクリップボードに入れず、消さない。
    #[test]
    fn stage_names_are_recognized() {
        assert_eq!(
            parse_stage_name("0123456789abcdef"),
            Some((None, "0123456789abcdef"))
        );
        assert_eq!(
            parse_stage_name("4242-0123456789abcdef"),
            Some((Some(4242), "0123456789abcdef"))
        );
        assert_eq!(parse_stage_name("x-0123456789abcdef"), None);
        assert_eq!(parse_stage_name("0123"), None);
        let root = std::env::temp_dir().join(STAGE_DIRECTORY);
        assert!(is_stage(&root.join("0123456789abcdef")));
        assert!(!is_stage(&root.join("other")));
        assert!(!is_stage(&std::env::temp_dir().join("0123456789abcdef")));
    }

    #[test]
    fn plan_totals_file_sizes() {
        let mut plan = Plan::new(true);
        plan.add_file(r"C:\a".into(), PathBuf::from("a"), None, 10);
        plan.add_file(r"C:\b".into(), PathBuf::from("b"), None, 32);
        assert_eq!(plan.total_bytes(), 42);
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
        // 送受信しても更新日時は変わらない。
        let old = SystemTime::UNIX_EPOCH + Duration::from_millis(1_600_000_000_500);
        std::fs::File::options()
            .write(true)
            .open(local.join("big.bin"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let locals: Vec<PathBuf> = ["empty.txt", "big.bin", "日本語 ファイル.txt", "sub"]
            .iter()
            .map(|name| local.join(name))
            .collect();

        let peer = local_peer();
        let plan = Plan::send(&mut peer.session().unwrap(), &server.remote(""), &locals).unwrap();
        assert_eq!(plan.files.len(), 4);
        assert_eq!(plan.conflicts().count(), 0);
        assert!(plan.blocked.is_empty());
        assert_eq!(plan.total_bytes(), big.len() as u64 + 15 + 4);
        let progress = Arc::new(AtomicU64::new(0));
        plan.run_with_progress(&peer, false, Some(progress.clone()))
            .unwrap();
        assert_eq!(progress.load(Ordering::Relaxed), plan.total_bytes());
        assert_eq!(std::fs::read(server.join("big.bin")).unwrap(), big);
        assert_eq!(modified(&server.join("big.bin")), old);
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
            item(server.remote("sub"), true),
            item(server.remote("big.bin"), false),
            item(server.remote("日本語 ファイル.txt"), false),
        ];
        let plan = Plan::receive(&mut peer.session().unwrap(), &remotes, &back.0).unwrap();
        plan.run(&peer, false).unwrap();
        assert_eq!(std::fs::read(back.join("big.bin")).unwrap(), big);
        assert_eq!(modified(&back.join("big.bin")), old);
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
        Plan::receive_as(server.remote("big.bin"), target.clone(), big.len() as u64)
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
        let serve_names = |mut stream: tokio::io::DuplexStream| async move {
            stream.write_u8(0).await.unwrap();
            while let Ok(kind) = stream.read_u8().await {
                let path = read_string(&mut stream).await.unwrap();
                if kind == LIST_TREE {
                    stream.write_u8(1).await.unwrap();
                    write_string(&mut stream, &path).await.unwrap();
                } else {
                    assert_eq!(kind, LIST);
                }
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
                if kind == LIST_TREE {
                    stream.write_u8(1).await.unwrap();
                    write_string(&mut stream, &format!(r"{path}\locked"))
                        .await
                        .unwrap();
                    stream.write_all(&[1, 0]).await.unwrap();
                }
                stream.flush().await.unwrap();
            }
        };
        // 1 つずつ調べるサーバーと、まとめて調べるサーバー。
        for capabilities in [0, CAP_TREE] {
            let peer = responder(serve_names);
            peer.capabilities.set(capabilities).unwrap();
            let remotes = [item(r"C:\shared\folder".to_owned(), true)];
            let plan = Plan::receive(&mut peer.session().unwrap(), &remotes, &back.0).unwrap();
            let files: Vec<_> = plan.files.iter().map(|file| file.local.clone()).collect();
            assert_eq!(files, [back.join("folder").join("ok.txt")]);
            assert_eq!(plan.blocked.len(), 5);
        }
    }

    /// 接続した回数を数える相手。
    #[cfg(windows)]
    fn counting_peer() -> (FilePeer, Arc<AtomicU64>) {
        let count = Arc::new(AtomicU64::new(0));
        let connected = count.clone();
        let peer = responder(move |mut stream| {
            connected.fetch_add(1, Ordering::Relaxed);
            async move {
                let _ = serve(&mut stream).await;
            }
        });
        (peer, count)
    }

    /// 続けて送る数と大きさの上限をまたいでも中身がそろい、計画から転送まで 1 本の接続で済む。
    #[cfg(windows)]
    #[test]
    fn queued_transfer_keeps_contents_on_one_connection() {
        let local = TempDir::new("queue-local");
        let server = TempDir::new("queue-server");
        let back = TempDir::new("queue-back");
        let content = |i: usize| vec![(i % 251) as u8; if i == 40 { 5 << 20 } else { i * 7 }];
        let count = QUEUE_FILES + 50;
        for i in 0..count {
            write(&local.join(&format!(r"many\{i:03}.bin")), &content(i));
        }
        let (peer, connections) = counting_peer();
        let plan = Plan::send(
            &mut peer.session().unwrap(),
            &server.remote(""),
            &[local.join("many")],
        )
        .unwrap();
        let progress = Arc::new(AtomicU64::new(0));
        plan.run_with_progress(&peer, false, Some(progress.clone()))
            .unwrap();
        assert_eq!(progress.load(Ordering::Relaxed), plan.total_bytes());

        let items = [item(server.remote("many"), true)];
        let plan = Plan::receive(&mut peer.session().unwrap(), &items, &back.0).unwrap();
        plan.run(&peer, false).unwrap();
        for i in 0..count {
            let name = format!(r"many\{i:03}.bin");
            assert!(std::fs::read(server.join(&name)).unwrap() == content(i));
            assert!(std::fs::read(back.join(&name)).unwrap() == content(i));
        }
        assert_eq!(connections.load(Ordering::Relaxed), 1);
    }

    /// サーバーから届いた名前で、受け取り先のフォルダーの外を指させない。
    #[cfg(windows)]
    #[test]
    fn received_path_stays_in_directory() {
        let stage = Path::new(r"C:\stage");
        assert_eq!(
            received_path(r"D:\work\日本語\", stage),
            Some(PathBuf::from(r"C:\stage\日本語"))
        );
        for remote in [
            "",
            "C:",
            r"C:\",
            r"C:\..",
            r"C:\a\..\",
            r"C:\a/b",
            r"C:\NUL",
        ] {
            assert_eq!(received_path(remote, stage), None, "{remote}");
        }
    }

    /// 中止すると 1 件だけの転送でも途中でやめ、ファイルを残さない。次の操作は行える。
    #[cfg(windows)]
    #[test]
    fn cancelled_transfer_stops_and_leaves_nothing() {
        let server = TempDir::new("cancel-server");
        let back = TempDir::new("cancel-back");
        write(&server.join("a.bin"), &vec![7; 5 << 20]);
        let peer = local_peer();
        let items = [item(server.remote("a.bin"), false)];
        let plan = Plan::receive(&mut peer.session().unwrap(), &items, &back.0).unwrap();
        let cancel = Arc::new(Notify::new());
        cancel.notify_one();
        let error = plan
            .run_cancellable(&peer, false, None, Some(cancel))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(std::fs::read_dir(&back.0).unwrap().count(), 0);
        plan.run(&peer, false).unwrap();
        assert_eq!(std::fs::read(back.join("a.bin")).unwrap().len(), 5 << 20);
    }

    /// 途中のファイルを断られたら、続けて送っていたファイルは保存せず、中身を操作としても読まない。
    #[cfg(windows)]
    #[test]
    fn queued_upload_stops_at_refused_file() {
        let local = TempDir::new("refuse-local");
        let server = TempDir::new("refuse-server");
        // 中身を操作として読むと、フォルダーができる。
        let trap = server.remote("trap");
        let mut data = vec![MAKE_FOLDER];
        data.extend((trap.len() as u16).to_be_bytes());
        data.extend(trap.as_bytes());
        for i in 0..6 {
            write(&local.join(&format!("{i}.bin")), &data);
        }
        let locals: Vec<_> = (0..6).map(|i| local.join(&format!("{i}.bin"))).collect();
        let peer = local_peer();
        let plan = Plan::send(&mut peer.session().unwrap(), &server.remote(""), &locals).unwrap();
        // 計画の後にできた同名のファイル。
        write(&server.join("2.bin"), b"keep");
        let error = plan.run(&peer, false).unwrap_err().to_string();
        assert!(
            error.starts_with("2 件を転送した後") && error.contains("2.bin"),
            "{error}"
        );
        assert_eq!(std::fs::read(server.join("2.bin")).unwrap(), b"keep");
        // 次の操作は新しい接続で行える。
        let names: Vec<_> = peer
            .list(&server.remote(""))
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["0.bin", "1.bin", "2.bin"]);
    }

    /// 送る途中で手元のファイルがなくなっても、その前のファイルは保存される。受信でも同じ。
    #[cfg(windows)]
    #[test]
    fn queued_transfer_reports_missing_file() {
        let local = TempDir::new("missing-local");
        let server = TempDir::new("missing-server");
        let back = TempDir::new("missing-back");
        for name in ["a", "b", "c"] {
            write(&local.join(name), name.as_bytes());
            write(&server.join(&format!(r"from\{name}")), name.as_bytes());
        }
        let peer = local_peer();
        let locals = ["a", "b", "c"].map(|name| local.join(name));
        let send = Plan::send(&mut peer.session().unwrap(), &server.remote(""), &locals).unwrap();
        let items = [item(server.remote("from"), true)];
        let receive = Plan::receive(&mut peer.session().unwrap(), &items, &back.0).unwrap();
        std::fs::remove_file(local.join("b")).unwrap();
        std::fs::remove_file(server.join(r"from\b")).unwrap();

        for plan in [send, receive] {
            let error = plan.run(&peer, false).unwrap_err().to_string();
            assert!(error.starts_with("1 件を転送した後"), "{error}");
        }
        for (root, folder) in [(&server, ""), (&back, r"from\")] {
            assert_eq!(
                std::fs::read(root.join(&format!("{folder}a"))).unwrap(),
                b"a"
            );
            assert!(!root.join(&format!("{folder}c")).exists());
        }
    }

    /// 続けて送る操作のないサーバーへは、これまでどおり 1 件ずつ送る。
    #[cfg(windows)]
    #[test]
    fn older_server_gets_one_file_at_a_time() {
        let local = TempDir::new("older-local");
        let server = TempDir::new("older-server");
        let locals = ["a", "b"].map(|name| local.join(name));
        for path in &locals {
            write(path, b"data");
        }
        let peer = responder(|mut stream| async move {
            stream.write_u8(0).await.unwrap();
            while let Ok(kind) = stream.read_u8().await {
                assert!(kind != UPLOAD_QUEUED && kind != CLIPBOARD_WAIT);
                if serve_one(&mut stream, kind).await.is_err() {
                    break;
                }
            }
        });
        peer.capabilities.set(CAP_TIMESTAMPS).unwrap();
        let plan = Plan::send(&mut peer.session().unwrap(), &server.remote(""), &locals).unwrap();
        plan.run(&peer, false).unwrap();
        assert_eq!(std::fs::read(server.join("b")).unwrap(), b"data");
    }

    /// まとめて調べた一覧でも、1 つずつ調べたときと同じ計画になる。
    #[cfg(windows)]
    #[test]
    fn tree_listing_gives_the_same_plan() {
        let server = TempDir::new("tree-server");
        let back = TempDir::new("tree-back");
        write(&server.join(r"top\a.txt"), b"a");
        write(&server.join(r"top\深い\中\b.txt"), b"bb");
        std::fs::create_dir_all(server.join(r"top\空")).unwrap();
        let items = [item(server.remote("top"), true)];
        let plan = |peer: &FilePeer| {
            let mut session = peer.session().unwrap();
            let plan = Plan::receive(&mut session, &items, &back.0).unwrap();
            let files: Vec<_> = plan
                .files
                .iter()
                .map(|file| (file.remote.clone(), file.local.clone(), file.size))
                .collect();
            (plan.folders, files, plan.blocked)
        };
        let peer = local_peer();
        let listings = peer.session().unwrap().list_tree(&items[0].path).unwrap();
        assert_eq!(listings.len(), 4);
        let older = local_peer();
        older.capabilities.set(CAP_TIMESTAMPS).unwrap();
        let expected = plan(&older);
        assert_eq!((expected.0.len(), expected.1.len()), (4, 2));
        assert_eq!(plan(&peer), expected);

        // 開けないフォルダーは転送できないものになる。
        let missing = [item(server.remote("missing"), true)];
        let plan = Plan::receive(&mut peer.session().unwrap(), &missing, &back.0).unwrap();
        assert_eq!(plan.blocked, [missing[0].path.clone()]);
    }
}
