//! ダイアログとポップアップメニューを別のスレッドで出す。
//!
//! メッセージボックスやメニューは閉じるまで呼んだスレッドを止める。ビューアーの表示ループで
//! 出すと、その間は画面が止まる。別のスレッドで出し、結果は後から受け取る。所有者に
//! ビューアーを渡したダイアログは、開いている間ビューアーを無効にするので、操作は重ならない。

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow,
        EnumThreadWindows, GetForegroundWindow, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
        PostMessageW, SetForegroundWindow, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_TOPALIGN, TrackPopupMenu, WM_CLOSE, WM_NULL, WS_EX_TOOLWINDOW, WS_POPUP,
    },
};
use windows::core::{BOOL, PCWSTR, w};

/// 閉じるときに、開いたままのダイアログを閉じて待つ時間。
const CLOSE_WAIT: Duration = Duration::from_secs(3);

/// 別のスレッドで開いているダイアログ。
pub struct DialogTask<T> {
    worker: Option<JoinHandle<T>>,
    /// ダイアログのスレッドの ID。始まる前は 0。
    thread: Arc<AtomicU32>,
}

impl<T: Send + 'static> DialogTask<T> {
    /// `show` に所有者 (ビューアー) を渡して、別のスレッドで呼ぶ。
    pub fn spawn(
        owner: HWND,
        show: impl FnOnce(HWND) -> T + Send + 'static,
    ) -> io::Result<Self> {
        let owner = owner.0 as isize;
        let thread = Arc::new(AtomicU32::new(0));
        let id = thread.clone();
        let worker = std::thread::Builder::new()
            .name("ruvnc-dialog".into())
            .spawn(move || {
                id.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
                show(HWND(owner as *mut _))
            })?;
        Ok(Self {
            worker: Some(worker),
            thread,
        })
    }
}

impl<T> DialogTask<T> {
    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// 閉じたダイアログの結果。
    pub fn join(mut self) -> io::Result<T> {
        self.worker
            .take()
            .ok_or_else(|| io::Error::other("dialog already joined"))?
            .join()
            .map_err(|_| io::Error::other("dialog thread stopped"))
    }
}

impl<T> Drop for DialogTask<T> {
    fn drop(&mut self) {
        let Some(worker) = self.worker.take() else {
            return;
        };
        // ビューアーを閉じるときに開いていれば閉じる。はい/いいえだけの確認は閉じられない
        // ので、しばらく待って切り離す。
        let deadline = Instant::now() + CLOSE_WAIT;
        while !worker.is_finished() && Instant::now() < deadline {
            let thread = self.thread.load(Ordering::Acquire);
            if thread != 0 {
                let _ = unsafe { EnumThreadWindows(thread, Some(post_close), LPARAM(0)) };
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }
}

unsafe extern "system" fn post_close(hwnd: HWND, _: LPARAM) -> BOOL {
    let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    BOOL(1)
}

/// ポップアップメニューの項目。
pub enum PopupItem {
    Item {
        id: usize,
        text: String,
        checked: bool,
        enabled: bool,
    },
    Separator,
}

/// `at` (画面座標) にメニューを出す。選ばれたら所有者へ `message` を送り、`wparam` に
/// 項目の ID を入れる。メニューは隠したウィンドウから出す (TrackPopupMenu は呼んだ
/// スレッドのウィンドウにしか使えないため)。
pub fn popup_menu(
    owner: HWND,
    at: POINT,
    items: Vec<PopupItem>,
    message: u32,
) -> io::Result<DialogTask<()>> {
    DialogTask::spawn(owner, move |owner| {
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let Ok(anchor) = (unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                at.x,
                at.y,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }) else {
            return;
        };
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            let _ = unsafe { DestroyWindow(anchor) };
            return;
        };
        let built = items.iter().try_for_each(|item| match item {
            PopupItem::Item {
                id,
                text,
                checked,
                enabled,
            } => {
                let mut flags = MF_STRING;
                if *checked {
                    flags |= MF_CHECKED;
                }
                if !*enabled {
                    flags |= MF_GRAYED;
                }
                let text = wide(text);
                unsafe { AppendMenuW(menu, flags, *id, PCWSTR(text.as_ptr())) }
            }
            PopupItem::Separator => unsafe {
                AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())
            },
        });
        let selected = if built.is_ok() {
            // メニューの外をクリックしたときに閉じるよう、出す前に前面にする。
            let _ = unsafe { SetForegroundWindow(anchor) };
            let selected = unsafe {
                TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_NONOTIFY,
                    at.x,
                    at.y,
                    None,
                    anchor,
                    None,
                )
            }
            .0 as usize;
            let _ = unsafe { PostMessageW(Some(anchor), WM_NULL, WPARAM(0), LPARAM(0)) };
            selected
        } else {
            0
        };
        let _ = unsafe { DestroyMenu(menu) };
        // 選んだか Esc で閉じたときは、ビューアーへ戻す。ほかのウィンドウを
        // クリックして閉じたときは、そちらを前面のままにする。
        if selected != 0 || unsafe { GetForegroundWindow() } == anchor {
            let _ = unsafe { SetForegroundWindow(owner) };
        }
        let _ = unsafe { DestroyWindow(anchor) };
        if selected != 0 {
            let _ = unsafe {
                PostMessageW(Some(owner), message, WPARAM(selected), LPARAM(0))
            };
        }
    })
}
