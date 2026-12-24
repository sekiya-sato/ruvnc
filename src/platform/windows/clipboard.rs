//! Windows のクリップボード (CF_UNICODETEXT) を見張り、書き込む。
//!
//! プロセスに 1 本の専用スレッドが、メッセージ専用ウィンドウと AddClipboardFormatListener で
//! 変更を受け取る。SYSTEM ワーカーでは画面取得のスレッドが Winlogon デスクトップへ移るが、
//! このスレッドは利用者の Default デスクトップに固定する。
//! 自分で設定した変更は、設定を頼んだ接続へは送り返さない (所有者が自分のウィンドウなら無視)。

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM},
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
            OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        StationsAndDesktops::{DESKTOP_CONTROL_FLAGS, OpenDesktopW, SetThreadDesktop},
    },
    UI::{
        Shell::{DROPFILES, DragQueryFileW, HDROP},
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            HWND_MESSAGE, MSG, PostMessageW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
            WM_CLIPBOARDUPDATE, WNDCLASSW,
        },
    },
};
use windows::core::w;

use crate::rfb::{LocalClipboard, MAX_CLIPBOARD};

const CF_UNICODETEXT: u32 = 13;
const SET_TEXT: u32 = WM_APP + 1;
/// 読み書きの間、ほかのアプリがクリップボードを開いていたら少し待ってやり直す。
/// たいていはすぐ空くので、短い間隔から始めて延ばす。
const OPEN_TIMEOUT: Duration = Duration::from_millis(200);
const OPEN_RETRY: Duration = Duration::from_millis(1);
const OPEN_RETRY_MAX: Duration = Duration::from_millis(20);
const GENERIC_ALL: u32 = 0x1000_0000;

type Listener = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Shared {
    listeners: Mutex<Vec<(u64, Listener)>>,
    next_id: AtomicU64,
    /// いまのテキスト。テキストでない、または上限を超えるときは None。
    current: Mutex<Option<String>>,
    /// 書き込み待ちのテキスト。後から来たものが優先する。
    outbox: Mutex<Option<Outgoing>>,
    /// 頼まれた書き込みと、終えた (失敗を含む) 書き込みの番号。
    writes: Mutex<Writes>,
    written: Condvar,
    hwnd: AtomicIsize,
}

/// 書き込みを頼まれたテキスト。
struct Outgoing {
    from: u64,
    text: String,
    /// 頼まれた順の番号。
    number: u64,
}

#[derive(Default)]
struct Writes {
    requested: u64,
    finished: u64,
}

impl Shared {
    fn finish_write(&self, number: u64) {
        let mut writes = self.writes.lock().unwrap();
        writes.finished = writes.finished.max(number);
        self.written.notify_all();
    }

    fn wait_written(&self, timeout: Duration) {
        let writes = self.writes.lock().unwrap();
        let target = writes.requested;
        let _ = self
            .written
            .wait_timeout_while(writes, timeout, |writes| writes.finished < target);
    }

    fn notify(&self, except: Option<u64>) {
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| Some(*id) != except)
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener();
        }
    }
}

static SHARED: OnceLock<Option<Arc<ClipboardHub>>> = OnceLock::new();

/// プロセス全体で共有するクリップボード。
pub struct ClipboardHub(Arc<Shared>);

/// クリップボードの監視スレッドを (初回だけ) 起動して返す。起動できなければ None。
pub fn clipboard_hub() -> Option<Arc<ClipboardHub>> {
    SHARED
        .get_or_init(|| match start() {
            Ok(hub) => Some(Arc::new(hub)),
            Err(error) => {
                crate::log_error!("Clipboard: unavailable: {error}");
                None
            }
        })
        .clone()
}

fn start() -> io::Result<ClipboardHub> {
    let shared = Arc::new(Shared::default());
    let (ready, started) = mpsc::channel();
    let thread_shared = shared.clone();
    std::thread::Builder::new()
        .name("ruvnc-clipboard".into())
        .spawn(move || run(thread_shared, ready))?;
    started
        .recv()
        .map_err(|_| io::Error::other("clipboard thread stopped"))??;
    Ok(ClipboardHub(shared))
}

thread_local! {
    static THREAD_SHARED: std::cell::RefCell<Option<Arc<Shared>>> = const { std::cell::RefCell::new(None) };
}

fn run(shared: Arc<Shared>, ready: mpsc::Sender<io::Result<()>>) {
    pin_default_desktop();
    let hwnd = match create_window() {
        Ok(hwnd) => hwnd,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    shared.hwnd.store(hwnd.0 as isize, Ordering::Release);
    *shared.current.lock().unwrap() = read_text(hwnd);
    THREAD_SHARED.with_borrow_mut(|slot| *slot = Some(shared));
    let _ = ready.send(Ok(()));
    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
        unsafe { DispatchMessageW(&message) };
    }
}

/// SYSTEM ワーカーでも利用者のクリップボードを扱えるよう、Default デスクトップで動かす。
fn pin_default_desktop() {
    match unsafe { OpenDesktopW(w!("Default"), DESKTOP_CONTROL_FLAGS(0), false, GENERIC_ALL) } {
        // ハンドルはスレッドが使い続けるので閉じない。
        Ok(desktop) => {
            if let Err(error) = unsafe { SetThreadDesktop(desktop) } {
                crate::log_error!("Clipboard: SetThreadDesktop(Default): {error}");
            }
        }
        Err(error) => crate::log_error!("Clipboard: OpenDesktop(Default): {error}"),
    }
}

fn create_window() -> io::Result<HWND> {
    let instance = unsafe { GetModuleHandleW(None) }.map_err(io::Error::other)?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: w!("ruVNC.Clipboard"),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("ruVNC.Clipboard"),
            w!("ruVNC clipboard"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(io::Error::other)?;
    unsafe { AddClipboardFormatListener(hwnd) }.map_err(io::Error::other)?;
    Ok(hwnd)
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLIPBOARDUPDATE => {
            THREAD_SHARED.with_borrow(|shared| {
                if let Some(shared) = shared {
                    changed(shared, hwnd);
                }
            });
            LRESULT(0)
        }
        SET_TEXT => {
            THREAD_SHARED.with_borrow(|shared| {
                if let Some(shared) = shared {
                    apply(shared, hwnd);
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn changed(shared: &Shared, hwnd: HWND) {
    // 自分で書き込んだ変更。`apply` が知らせ済み。
    if unsafe { GetClipboardOwner() }.is_ok_and(|owner| owner == hwnd) {
        return;
    }
    let text = read_text(hwnd);
    {
        let mut current = shared.current.lock().unwrap();
        // Office などは 1 回のコピーで何度も更新を知らせる。
        if *current == text {
            return;
        }
        *current = text.clone();
    }
    if text.is_some() {
        shared.notify(None);
    }
}

fn apply(shared: &Shared, hwnd: HWND) {
    let Some(Outgoing { from, text, number }) = shared.outbox.lock().unwrap().take() else {
        return;
    };
    let result = write_text(hwnd, &text);
    shared.finish_write(number);
    if let Err(error) = result {
        crate::log_error!("Clipboard: could not set text: {error}");
        return;
    }
    *shared.current.lock().unwrap() = Some(text);
    shared.notify(Some(from));
}

/// 開いている間だけ有効なクリップボード。
struct Opened;

impl Opened {
    fn new(hwnd: impl Into<Option<HWND>>) -> io::Result<Self> {
        let hwnd = hwnd.into();
        let start = Instant::now();
        let mut retry = OPEN_RETRY;
        loop {
            match unsafe { OpenClipboard(hwnd) } {
                Ok(()) => return Ok(Self),
                Err(_) if start.elapsed() < OPEN_TIMEOUT => {
                    std::thread::sleep(retry);
                    retry = (retry * 2).min(OPEN_RETRY_MAX);
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn read_text(hwnd: HWND) -> Option<String> {
    let _open = Opened::new(hwnd).ok()?;
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) }.ok()?;
    let memory = HGLOBAL(handle.0);
    let units = unsafe { GlobalSize(memory) } / 2;
    let data = unsafe { GlobalLock(memory) } as *const u16;
    if data.is_null() {
        return None;
    }
    let wide = unsafe { std::slice::from_raw_parts(data, units) };
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    // UTF-8 では 1 文字 (UTF-16 の 1 単位) が最大 3 バイト。明らかに大きいものは変換しない。
    let text = (end <= MAX_CLIPBOARD)
        .then(|| String::from_utf16_lossy(&wide[..end]))
        .filter(|text| !text.is_empty() && text.len() <= MAX_CLIPBOARD);
    let _ = unsafe { GlobalUnlock(memory) };
    text
}

fn write_text(hwnd: HWND, text: &str) -> io::Result<()> {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) }.map_err(io::Error::other)?;
    let data = unsafe { GlobalLock(memory) } as *mut u16;
    if data.is_null() {
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(io::Error::last_os_error());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), data, wide.len());
        let _ = GlobalUnlock(memory);
    }
    let result = Opened::new(hwnd).and_then(|_open| {
        unsafe { EmptyClipboard() }.map_err(io::Error::other)?;
        unsafe { SetClipboardData(CF_UNICODETEXT, Some(HANDLE(memory.0))) }
            .map_err(io::Error::other)
    });
    if result.is_err() {
        // 設定できたときはシステムが所有する。
        let _ = unsafe { GlobalFree(Some(memory)) };
    }
    result.map(|_| ())
}

pub(super) const CF_HDROP: u32 = 15;

/// クリップボードの変更番号。書き換えるたびに増える。
pub fn clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// クリップボードにファイル (エクスプローラーでコピーしたもの) があるか。
pub fn clipboard_has_files() -> bool {
    unsafe { IsClipboardFormatAvailable(CF_HDROP) }.is_ok()
}

/// クリップボードの変更番号と、そこにあるファイルやフォルダーのパス。ファイルがなければ空。
pub fn read_clipboard_files() -> io::Result<(u32, Vec<PathBuf>)> {
    let sequence = unsafe { GetClipboardSequenceNumber() };
    if !clipboard_has_files() {
        return Ok((sequence, Vec::new()));
    }
    let _open = Opened::new(None)?;
    let Ok(handle) = (unsafe { GetClipboardData(CF_HDROP) }) else {
        return Ok((sequence, Vec::new()));
    };
    Ok((sequence, dropped_files(HDROP(handle.0))))
}

/// `CF_HDROP` が指すファイルやフォルダーのパス。
pub(super) fn dropped_files(drop: HDROP) -> Vec<PathBuf> {
    let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let length = unsafe { DragQueryFileW(drop, index, None) } as usize;
        let mut buffer = vec![0u16; length + 1];
        let copied = unsafe { DragQueryFileW(drop, index, Some(&mut buffer)) } as usize;
        paths.push(PathBuf::from(OsString::from_wide(&buffer[..copied])));
    }
    paths
}

/// `paths` を `CF_HDROP` の形で共有メモリに置く。
pub(super) fn files_memory(paths: &[PathBuf]) -> io::Result<HGLOBAL> {
    let mut names: Vec<u16> = Vec::new();
    for path in paths {
        names.extend(path.as_os_str().encode_wide());
        names.push(0);
    }
    names.push(0);
    let header = size_of::<DROPFILES>();
    global_copy(header + names.len() * 2, |data| unsafe {
        let dropfiles = DROPFILES {
            pFiles: header as u32,
            fWide: true.into(),
            ..Default::default()
        };
        std::ptr::write_unaligned(data.cast::<DROPFILES>(), dropfiles);
        std::ptr::copy_nonoverlapping(
            names.as_ptr().cast::<u8>(),
            data.add(header),
            names.len() * 2,
        );
    })
}

/// ファイルやフォルダーをクリップボードに入れる (エクスプローラーで「コピー」したのと同じ)。
pub fn write_clipboard_files(paths: &[PathBuf]) -> io::Result<()> {
    let files = files_memory(paths)?;
    // 貼り付け先には「移動」ではなく「コピー」として扱わせる。
    let effect = global_copy(4, |data| unsafe {
        std::ptr::write_unaligned(data.cast::<u32>(), DROPEFFECT_COPY);
    });
    let effect = match effect {
        Ok(effect) => effect,
        Err(error) => {
            let _ = unsafe { GlobalFree(Some(files)) };
            return Err(error);
        }
    };
    // SetClipboardData には持ち主のウィンドウが要る。開いている間だけのウィンドウを作る。
    let owner = Owner::new()?;
    let mut pending = [Some(files), Some(effect)];
    let result = Opened::new(Some(owner.0)).and_then(|_open| {
        unsafe { EmptyClipboard() }.map_err(io::Error::other)?;
        unsafe { SetClipboardData(CF_HDROP, Some(HANDLE(files.0))) }.map_err(io::Error::other)?;
        // 設定できたものはシステムが持つ。
        pending[0] = None;
        let format = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
        if format != 0 && unsafe { SetClipboardData(format, Some(HANDLE(effect.0))) }.is_ok() {
            pending[1] = None;
        }
        Ok(())
    });
    for memory in pending.into_iter().flatten() {
        let _ = unsafe { GlobalFree(Some(memory)) };
    }
    result
}

const DROPEFFECT_COPY: u32 = 1;

/// `size` バイトの共有メモリを用意し、`fill` で書き込む。
fn global_copy(size: usize, fill: impl FnOnce(*mut u8)) -> io::Result<HGLOBAL> {
    let memory =
        unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size) }.map_err(io::Error::other)?;
    let data = unsafe { GlobalLock(memory) } as *mut u8;
    if data.is_null() {
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(io::Error::last_os_error());
    }
    fill(data);
    let _ = unsafe { GlobalUnlock(memory) };
    Ok(memory)
}

/// クリップボードの持ち主にする、見えないメッセージ専用ウィンドウ。
struct Owner(HWND);

impl Owner {
    fn new() -> io::Result<Self> {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("ruVNC clipboard files"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .map_err(io::Error::other)?;
        Ok(Self(hwnd))
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // 設定済みのデータは、持ち主のウィンドウがなくなってもクリップボードに残る。
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

impl LocalClipboard for ClipboardHub {
    fn attach(&self, changed: Box<dyn Fn() + Send + Sync>) -> u64 {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.0
            .listeners
            .lock()
            .unwrap()
            .push((id, Arc::from(changed)));
        id
    }

    fn detach(&self, id: u64) {
        self.0
            .listeners
            .lock()
            .unwrap()
            .retain(|(entry, _)| *entry != id);
    }

    fn text(&self) -> Option<String> {
        self.0.current.lock().unwrap().clone()
    }

    fn set_text(&self, from: u64, text: String) {
        if text.len() > MAX_CLIPBOARD {
            return;
        }
        let number = {
            let mut outbox = self.0.outbox.lock().unwrap();
            let mut writes = self.0.writes.lock().unwrap();
            writes.requested += 1;
            let number = writes.requested;
            *outbox = Some(Outgoing { from, text, number });
            number
        };
        let hwnd = HWND(self.0.hwnd.load(Ordering::Acquire) as _);
        if let Err(error) = unsafe { PostMessageW(Some(hwnd), SET_TEXT, WPARAM(0), LPARAM(0)) } {
            crate::log_error!("Clipboard: could not queue text: {error}");
            self.0.finish_write(number);
        }
    }

    fn wait_applied(&self, timeout: Duration) {
        self.0.wait_written(timeout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ほかのアプリがクリップボードを開いていても、`wait_applied` から戻れば反映されている。
    #[test]
    #[ignore = "overwrites the clipboard"]
    fn clipboard_text_is_applied_after_wait() {
        let hub = clipboard_hub().unwrap();
        for round in 0..20 {
            let (opened, ready) = mpsc::channel();
            let holder = std::thread::spawn(move || {
                let _open = Opened::new(None).unwrap();
                opened.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(15));
            });
            ready.recv().unwrap();
            let text = format!("貼り付け {round}");
            hub.set_text(1, text.clone());
            hub.wait_applied(Duration::from_secs(1));
            assert_eq!(read_text(HWND::default()), Some(text));
            holder.join().unwrap();
        }
    }
}
