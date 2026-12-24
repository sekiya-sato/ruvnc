//! 接続先の選択画面 (タスクダイアログ) の行の右に「WOL」ボタンを置く。
//!
//! タスクダイアログには行の中にボタンを足す機能がないため、行 (コマンド リンク) の幅を縮め、
//! 同じ親ウィンドウの空いた場所に標準のボタンを作る。

use std::{cell::RefCell, ffi::c_void};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM},
        UI::{
            Controls::{BCM_GETIDEALSIZE, TASKDIALOG_NOTIFICATIONS, TDE_CONTENT, TDM_SET_ELEMENT_TEXT, TDN_CREATED},
            HiDpi::GetDpiForWindow,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, HRESULT, w},
};

use super::process::wide;

// windows クレートにない、コマンド リンクの種類 (commctrl.h)。
const BS_COMMANDLINK: i32 = 0xe;
const BS_DEFCOMMANDLINK: i32 = 0xf;
const SUBCLASS_ID: usize = 1;
const BUTTON_ID: usize = 1000;
/// 96 dpi での大きさ。
const WIDTH: i32 = 56;
const HEIGHT: i32 = 28;
const GAP: i32 = 8;

/// 選択画面の 1 ページ。
pub(super) struct WakePage<'a> {
    /// ページ内の各行に WOL ボタンを置くか。
    pub rows: &'a [bool],
    /// 最初に出す説明。
    pub text: &'a str,
    /// ページ内の行の番号を受け取って送信し、画面に出す結果を返す。
    pub send: &'a dyn Fn(usize) -> String,
    // ウィンドウの処理がアドレスで参照するので、Vec が伸びても動かないようにする。
    #[expect(clippy::vec_box)]
    buttons: RefCell<Vec<Box<WakeButton<'a>>>>,
}

struct WakeButton<'a> {
    send: &'a dyn Fn(usize) -> String,
    row: usize,
    dialog: HWND,
    link: HWND,
    button: HWND,
}

impl<'a> WakePage<'a> {
    pub fn new(rows: &'a [bool], text: &'a str, send: &'a dyn Fn(usize) -> String) -> Self {
        Self {
            rows,
            text,
            send,
            buttons: RefCell::default(),
        }
    }

    fn add_buttons(&self, dialog: HWND) {
        let mut children = Children::default();
        unsafe {
            let _ = EnumChildWindows(
                Some(dialog),
                Some(collect),
                LPARAM((&raw mut children) as isize),
            );
        }
        // ページ送りのリンクは接続先の後に並ぶので、zip で除かれる。
        for (row, (&link, _)) in children
            .links
            .iter()
            .zip(self.rows)
            .enumerate()
            .filter(|(_, (_, wake))| **wake)
        {
            if let Some(button) = self.add_button(dialog, link, row, children.font) {
                self.buttons.borrow_mut().push(button);
            }
        }
        // 狭くした幅で行の高さを決め直させる。
        if !self.buttons.borrow().is_empty() {
            set_content(dialog, self.text);
        }
    }

    fn add_button(
        &self,
        dialog: HWND,
        link: HWND,
        row: usize,
        font: LRESULT,
    ) -> Option<Box<WakeButton<'a>>> {
        unsafe {
            let parent = GetParent(link).ok()?;
            let button = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("BUTTON"),
                w!("WOL"),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                0,
                0,
                Some(parent),
                Some(HMENU(BUTTON_ID as *mut c_void)),
                None,
                None,
            )
            .ok()?;
            SendMessageW(
                button,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
            let item = Box::new(WakeButton {
                send: self.send,
                row,
                dialog,
                link,
                button,
            });
            let data = (&raw const *item) as usize;
            if !SetWindowSubclass(parent, Some(parent_message), SUBCLASS_ID, data).as_bool() {
                let _ = DestroyWindow(button);
                return None;
            }
            let _ = SetWindowSubclass(link, Some(link_message), SUBCLASS_ID, data);
            item.arrange(parent);
            Some(item)
        }
    }
}

impl WakeButton<'_> {
    fn scale(&self, value: i32) -> i32 {
        value * unsafe { GetDpiForWindow(self.dialog) }.max(96) as i32 / 96
    }

    /// 行の右に空ける幅。
    fn reserved(&self) -> i32 {
        self.scale(WIDTH + GAP)
    }

    fn arrange(&self, parent: HWND) {
        let mut area = RECT::default();
        unsafe {
            if GetClientRect(parent, &mut area).is_err() {
                return;
            }
            let (width, height) = (self.scale(WIDTH), self.scale(HEIGHT));
            let _ = SetWindowPos(
                self.link,
                None,
                0,
                0,
                (area.right - self.reserved()).max(0),
                area.bottom,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = SetWindowPos(
                self.button,
                None,
                area.right - width,
                (area.bottom - height) / 2,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

/// 説明の文字を変える。ダイアログは大きさと配置を決め直す。
fn set_content(dialog: HWND, text: &str) {
    let text = wide(text);
    unsafe {
        SendMessageW(
            dialog,
            TDM_SET_ELEMENT_TEXT.0 as u32,
            Some(WPARAM(TDE_CONTENT.0 as usize)),
            Some(LPARAM(text.as_ptr() as isize)),
        )
    };
}

/// タスクダイアログの通知。`data` は [`WakePage`]。
pub(super) unsafe extern "system" fn notify(
    dialog: HWND,
    notification: TASKDIALOG_NOTIFICATIONS,
    _wparam: WPARAM,
    _lparam: LPARAM,
    data: isize,
) -> HRESULT {
    if notification == TDN_CREATED {
        unsafe { &*(data as *const WakePage) }.add_buttons(dialog);
    }
    HRESULT(0)
}

#[derive(Default)]
struct Children {
    links: Vec<HWND>,
    /// 「閉じる」ボタンの文字。
    font: LRESULT,
}

unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
    let children = unsafe { &mut *(data.0 as *mut Children) };
    let mut class = [0; 16];
    let length = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    if String::from_utf16_lossy(&class[..length]).eq_ignore_ascii_case("button") {
        let kind = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } & BS_TYPEMASK;
        if kind == BS_COMMANDLINK || kind == BS_DEFCOMMANDLINK {
            children.links.push(hwnd);
        } else {
            children.font = unsafe { SendMessageW(hwnd, WM_GETFONT, None, None) };
        }
    }
    true.into()
}

unsafe extern "system" fn parent_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    let item = unsafe { &*(data as *const WakeButton) };
    match message {
        WM_COMMAND if lparam.0 == item.button.0 as isize => {
            if (wparam.0 >> 16) as u32 == BN_CLICKED {
                set_content(item.dialog, &(item.send)(item.row));
            }
            return LRESULT(0);
        }
        WM_NCDESTROY => unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(parent_message), SUBCLASS_ID);
        },
        _ => {}
    }
    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if message == WM_SIZE {
        item.arrange(hwnd);
    }
    result
}

/// タスクダイアログが行の大きさを決めるときに、ボタンの場所を空けておく。
unsafe extern "system" fn link_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    match message {
        // 狭い幅で折り返したときの高さを答える。
        BCM_GETIDEALSIZE if lparam.0 != 0 => unsafe {
            let reserved = (*(data as *const WakeButton)).reserved();
            let size = lparam.0 as *mut SIZE;
            if (*size).cx > reserved {
                (*size).cx -= reserved;
            }
            let result = DefSubclassProc(hwnd, message, wparam, lparam);
            (*size).cx += reserved;
            return result;
        },
        WM_WINDOWPOSCHANGING => unsafe {
            let item = &*(data as *const WakeButton);
            let position = &mut *(lparam.0 as *mut WINDOWPOS);
            let mut area = RECT::default();
            if !position.flags.contains(SWP_NOSIZE)
                && let Ok(parent) = GetParent(hwnd)
                && GetClientRect(parent, &mut area).is_ok()
            {
                position.cx = position.cx.min((area.right - item.reserved()).max(0));
            }
        },
        WM_NCDESTROY => unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(link_message), SUBCLASS_ID);
        },
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}
