//! ビューアーで変えた設定を `~/.ruvnc/client-state.json` に覚え、次の接続で使う。
//!
//! 覚えるのは画面で変えた項目だけ。起動引数の値やパスワードは書かない。

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use ruvnc::platform::windows::{TransferFolders, viewer::Placement};
use serde::{Deserialize, Serialize};

// 起動中のビューアーの登録 (`viewer-*.json`) と重ならない名前にする。
const FILE: &str = "client-state.json";
const LOCK: &str = "client-state.lock";

#[derive(Default, PartialEq, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Memory {
    /// 選択画面で最後に選んだ接続名。
    #[serde(skip_serializing_if = "Option::is_none")]
    last_connection: Option<String>,
    /// 手元のフォルダーは、どの接続先でも共通に使う。
    #[serde(skip_serializing_if = "Option::is_none")]
    local_send_folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_receive_folder: Option<String>,
    /// 接続名 (なければ接続先) ごとの設定。
    connections: BTreeMap<String, Connection>,
}

#[derive(Default, PartialEq, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Connection {
    #[serde(flatten)]
    settings: Settings,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_send_folder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_receive_folder: Option<String>,
}

/// 接続先ごとに覚える設定。`None` は覚えていない項目。
#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    /// `ruvnc.json` の `video_delay` と同じ書き方。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_delay: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_delay_media_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topmost: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_size: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<Placement>,
}

impl Settings {
    /// `base` から変わった項目だけを残す。
    fn changed_from(&self, base: &Self) -> Self {
        fn changed<T: PartialEq + Clone>(now: &Option<T>, base: &Option<T>) -> Option<T> {
            now.clone().filter(|_| now != base)
        }
        Self {
            video_delay: changed(&self.video_delay, &base.video_delay),
            video_delay_media_only: changed(
                &self.video_delay_media_only,
                &base.video_delay_media_only,
            ),
            clipboard: changed(&self.clipboard, &base.clipboard),
            topmost: changed(&self.topmost, &base.topmost),
            original_size: changed(&self.original_size, &base.original_size),
            window: changed(&self.window, &base.window),
        }
    }

    /// `changes` にある項目で上書きする。
    fn merge(&mut self, changes: Self) {
        fn merge<T>(own: &mut Option<T>, change: Option<T>) {
            if change.is_some() {
                *own = change;
            }
        }
        merge(&mut self.video_delay, changes.video_delay);
        merge(
            &mut self.video_delay_media_only,
            changes.video_delay_media_only,
        );
        merge(&mut self.clipboard, changes.clipboard);
        merge(&mut self.topmost, changes.topmost);
        merge(&mut self.original_size, changes.original_size);
        merge(&mut self.window, changes.window);
    }
}

fn read(directory: &Path) -> io::Result<Memory> {
    let bytes = match fs::read(directory.join(FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Memory::default()),
        Err(error) => return Err(error),
    };
    let json = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    // 壊れていても接続は止めない。次に覚えるときに書き直す。
    Ok(serde_json::from_slice(json).unwrap_or_else(|error| {
        ruvnc::log_error!(
            "{FILE} is invalid and ignored (line {}, column {})",
            error.line(),
            error.column()
        );
        Memory::default()
    }))
}

/// ほかのビューアーが書いた内容を残すよう、読み直してから書く。
fn update(directory: &Path, change: impl FnOnce(&mut Memory)) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(LOCK))?;
    lock.lock()?;
    let old = read(directory)?;
    let mut memory = old.clone();
    change(&mut memory);
    if memory == old {
        return Ok(());
    }
    // 書きかけを読まれないよう、別名で書いてから名前を変える。
    let partial = directory.join(format!("{FILE}.tmp"));
    let mut file = fs::File::create(&partial)?;
    file.write_all(&serde_json::to_vec_pretty(&memory)?)?;
    drop(file);
    fs::rename(&partial, directory.join(FILE))
}

fn load() -> Memory {
    crate::mcp::link::directory()
        .and_then(|directory| read(&directory))
        .inspect_err(|error| ruvnc::log_error!("Could not read {FILE}: {error}"))
        .unwrap_or_default()
}

/// 接続先 `connection` について覚えている設定。
pub(super) fn settings(connection: &str) -> Settings {
    load()
        .connections
        .remove(connection)
        .unwrap_or_default()
        .settings
}

pub(super) fn last_connection() -> Option<String> {
    load().last_connection
}

pub(super) fn save_last_connection(name: &str) {
    let saved = crate::mcp::link::directory().and_then(|directory| {
        update(&directory, |memory| {
            memory.last_connection = Some(name.to_owned())
        })
    });
    if let Err(error) = saved {
        ruvnc::log_error!("Could not save {FILE}: {error}");
    }
}

/// 起動中のビューアーの設定の変化を見て、変わった項目を覚える。
pub(super) struct Recorder {
    directory: Option<PathBuf>,
    connection: String,
    saved: Settings,
    pending: Settings,
    saved_folders: TransferFolders,
}

impl Recorder {
    /// `initial` は起動したときの設定。これと同じ間は何も書かない。
    pub fn new(connection: &str, initial: Settings) -> Self {
        Self::open(crate::mcp::link::directory().ok(), connection, initial)
    }

    fn open(directory: Option<PathBuf>, connection: &str, initial: Settings) -> Self {
        let mut memory = directory
            .as_deref()
            .and_then(|directory| read(directory).ok())
            .unwrap_or_default();
        let own = memory.connections.remove(connection).unwrap_or_default();
        Self {
            directory,
            connection: connection.to_owned(),
            saved: initial.clone(),
            pending: initial,
            saved_folders: TransferFolders {
                remote_send: own.remote_send_folder,
                remote_receive: own.remote_receive_folder,
                local_send: memory.local_send_folder,
                local_receive: memory.local_receive_folder,
            },
        }
    }

    pub fn folders(&self) -> TransferFolders {
        self.saved_folders.clone()
    }

    /// 今の設定を伝える。ウィンドウを動かしている途中で何度も書かないよう、続けて同じ値の
    /// ときに書く。
    pub fn observe(&mut self, now: Settings) {
        if now == self.pending {
            self.save();
        } else {
            self.pending = now;
        }
    }

    /// 閉じるときの設定を伝える。待たずに書く。
    pub fn finish(&mut self, now: Settings) {
        self.pending = now;
        self.save();
    }

    fn save(&mut self) {
        let changes = self.pending.changed_from(&self.saved);
        if changes == Settings::default() {
            return;
        }
        // 書けなくても、同じ変更を何度も試さない。
        self.saved.merge(changes.clone());
        self.update(|_, own| own.settings.merge(changes));
    }

    /// ファイル転送で選んだフォルダーを覚える。
    pub fn save_folders(&mut self, folders: &Mutex<TransferFolders>) {
        let now = folders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let old = std::mem::replace(&mut self.saved_folders, now.clone());
        if now == old {
            return;
        }
        self.update(|memory, own| {
            // ほかのビューアーが覚えた値を、変えていない項目で戻さない。
            for (target, now, old) in [
                (
                    &mut own.remote_send_folder,
                    now.remote_send,
                    old.remote_send,
                ),
                (
                    &mut own.remote_receive_folder,
                    now.remote_receive,
                    old.remote_receive,
                ),
                (
                    &mut memory.local_send_folder,
                    now.local_send,
                    old.local_send,
                ),
                (
                    &mut memory.local_receive_folder,
                    now.local_receive,
                    old.local_receive,
                ),
            ] {
                if now != old {
                    *target = now;
                }
            }
        });
    }

    fn update(&self, change: impl FnOnce(&mut Memory, &mut Connection)) {
        let Some(directory) = &self.directory else {
            return;
        };
        let saved = update(directory, |memory| {
            let mut own = memory
                .connections
                .remove(&self.connection)
                .unwrap_or_default();
            change(memory, &mut own);
            memory.connections.insert(self.connection.clone(), own);
        });
        if let Err(error) = saved {
            ruvnc::log_error!("Could not save {FILE}: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("ruvnc-memory-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }

        fn recorder(&self, connection: &str, initial: Settings) -> Recorder {
            Recorder::open(Some(self.0.clone()), connection, initial)
        }

        fn settings(&self, connection: &str) -> Settings {
            let mut memory = read(&self.0).unwrap();
            memory
                .connections
                .remove(connection)
                .unwrap_or_default()
                .settings
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn initial() -> Settings {
        Settings {
            video_delay: Some("200".into()),
            clipboard: Some(false),
            topmost: Some(false),
            ..Settings::default()
        }
    }

    #[test]
    fn only_changed_settings_are_saved_for_each_connection() {
        let directory = TempDir::new("changes");
        let mut a = directory.recorder("a", initial());
        a.finish(initial());
        assert!(!directory.0.exists());

        let mut b = directory.recorder("b", initial());
        a.finish(Settings {
            topmost: Some(true),
            ..initial()
        });
        // 後から開いたビューアーの保存で、先の保存を消さない。
        let window = Placement {
            left: -800,
            top: 10,
            right: 200,
            bottom: 700,
            maximized: true,
        };
        b.finish(Settings {
            window: Some(window),
            ..initial()
        });
        assert_eq!(
            directory.settings("a"),
            Settings {
                topmost: Some(true),
                ..Settings::default()
            }
        );
        assert_eq!(
            directory.settings("b"),
            Settings {
                window: Some(window),
                ..Settings::default()
            }
        );
    }

    #[test]
    fn a_setting_is_saved_once_it_settles() {
        let directory = TempDir::new("settle");
        let mut recorder = directory.recorder("a", initial());
        let moved = |clipboard| Settings {
            clipboard: Some(clipboard),
            ..initial()
        };
        recorder.observe(moved(true));
        assert!(!directory.0.exists());
        recorder.observe(moved(true));
        assert_eq!(directory.settings("a").clipboard, Some(true));
        // 元に戻したことも覚える。
        recorder.finish(moved(false));
        assert_eq!(directory.settings("a").clipboard, Some(false));
    }

    #[test]
    fn local_folders_are_shared_and_remote_folders_are_not() {
        let directory = TempDir::new("folders");
        let mut a = directory.recorder("a", initial());
        a.save_folders(&Mutex::new(TransferFolders {
            remote_send: Some(r"C:\remote".into()),
            local_receive: Some(r"D:\local".into()),
            ..TransferFolders::default()
        }));
        let b = directory.recorder("b", initial()).folders();
        assert_eq!(b.remote_send, None);
        assert_eq!(b.local_receive.as_deref(), Some(r"D:\local"));
        let a = directory.recorder("a", initial()).folders();
        assert_eq!(a.remote_send.as_deref(), Some(r"C:\remote"));
    }

    #[test]
    fn a_broken_file_is_ignored_and_replaced() {
        let directory = TempDir::new("broken");
        fs::create_dir_all(&directory.0).unwrap();
        fs::write(directory.0.join(FILE), b"{ broken").unwrap();
        assert_eq!(directory.settings("a"), Settings::default());
        directory.recorder("a", initial()).finish(Settings {
            topmost: Some(true),
            ..initial()
        });
        assert_eq!(directory.settings("a").topmost, Some(true));
    }
}
