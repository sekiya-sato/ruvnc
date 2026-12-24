//! VNC パスワードの入力ダイアログと、エラー表示。
//!
//! GUI サブシステムではコンソール入力を前提にできないため、パスワードは常にダイアログで受け取る。

use std::io;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::SetFocus, WindowsAndMessaging::*},
    },
    core::PCWSTR,
};

const ID_LABEL: u16 = 100;
const ID_EDIT: u16 = 101;
const ID_OK: u16 = 1;
const ID_CANCEL: u16 = 2;
const EM_LIMITTEXT: u32 = 0x00C5;

/// 入力できる文字数の上限と、入力された文字。
struct Entry {
    limit: usize,
    text: Vec<u16>,
}

const SS_LEFT: u32 = 0x0000;
const ES_PASSWORD: u32 = 0x0020;
const ES_AUTOHSCROLL: u32 = 0x0080;
const BS_PUSHBUTTON: u32 = 0x0000;
const BS_DEFPUSHBUTTON: u32 = 0x0001;
const DS_MODALFRAME: u32 = 0x80;
const DS_SETFOREGROUND: u32 = 0x200;
const DS_SETFONT: u32 = 0x40;
const DS_CENTER: u32 = 0x800;

struct Template(Vec<u16>);

impl Template {
    fn u16(&mut self, value: u16) {
        self.0.push(value);
    }
    fn u32(&mut self, value: u32) {
        self.0.push(value as u16);
        self.0.push((value >> 16) as u16);
    }
    fn text(&mut self, text: &str) {
        self.0.extend(text.encode_utf16().chain(Some(0)));
    }
    fn align(&mut self) {
        if !self.0.len().is_multiple_of(2) {
            self.0.push(0);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn item(&mut self, style: u32, rect: [i16; 4], id: u16, class: u16, text: &str) {
        self.align();
        self.u32(style | (WS_CHILD | WS_VISIBLE).0);
        self.u32(0);
        for value in rect {
            self.u16(value as u16);
        }
        self.u16(id);
        self.u16(0xFFFF);
        self.u16(class);
        self.text(text);
        self.u16(0);
    }
    /// DLGTEMPLATE は DWORD 境界に置く必要がある。
    fn into_aligned(self) -> Vec<u32> {
        let mut words = vec![0u32; self.0.len().div_ceil(2)];
        for (index, unit) in self.0.iter().enumerate() {
            words[index / 2] |= u32::from(*unit) << ((index % 2) * 16);
        }
        words
    }
}

fn template(title: &str, label: &str) -> Vec<u32> {
    let mut t = Template(Vec::new());
    t.u32(
        DS_MODALFRAME
            | DS_SETFONT
            | DS_CENTER
            | DS_SETFOREGROUND
            | (WS_POPUP | WS_CAPTION | WS_SYSMENU).0,
    );
    t.u32(WS_EX_TOPMOST.0);
    t.u16(4);
    for value in [0i16, 0, 230, 74] {
        t.u16(value as u16);
    }
    t.u16(0); // メニューなし
    t.u16(0); // 既定のダイアログクラス
    t.text(title);
    t.u16(9);
    t.text("Segoe UI");
    t.item(SS_LEFT, [8, 8, 214, 18], ID_LABEL, 0x0082, label);
    t.item(
        (WS_BORDER | WS_TABSTOP).0 | ES_PASSWORD | ES_AUTOHSCROLL,
        [8, 30, 214, 14],
        ID_EDIT,
        0x0081,
        "",
    );
    t.item(
        WS_TABSTOP.0 | BS_DEFPUSHBUTTON,
        [118, 52, 50, 14],
        ID_OK,
        0x0080,
        "OK",
    );
    t.item(
        WS_TABSTOP.0 | BS_PUSHBUTTON,
        [172, 52, 50, 14],
        ID_CANCEL,
        0x0080,
        "キャンセル",
    );
    t.into_aligned()
}

unsafe extern "system" fn dialog_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    unsafe {
        match message {
            WM_INITDIALOG => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, lparam.0);
                SendDlgItemMessageW(
                    hwnd,
                    i32::from(ID_EDIT),
                    EM_LIMITTEXT,
                    WPARAM((lparam.0 as *const Entry).as_ref().map_or(0, |entry| entry.limit)),
                    LPARAM(0),
                );
                let _ = SetForegroundWindow(hwnd);
                if let Ok(edit) = GetDlgItem(Some(hwnd), i32::from(ID_EDIT)) {
                    let _ = SetFocus(Some(edit));
                }
                0
            }
            WM_COMMAND => match (wparam.0 & 0xFFFF) as u16 {
                ID_OK => {
                    let output = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Entry;
                    if let Some(output) = output.as_mut() {
                        let mut buffer = vec![0u16; output.limit + 2];
                        let length =
                            GetDlgItemTextW(hwnd, i32::from(ID_EDIT), &mut buffer) as usize;
                        output
                            .text
                            .extend_from_slice(&buffer[..length.min(buffer.len())]);
                        buffer.fill(0);
                    }
                    let _ = EndDialog(hwnd, 1);
                    1
                }
                ID_CANCEL => {
                    let _ = EndDialog(hwnd, 0);
                    1
                }
                _ => 0,
            },
            _ => 0,
        }
    }
}

/// `limit` 文字までのパスワード入力ダイアログを開く。キャンセルしたときは `None`。
pub fn prompt_password(label: &str, limit: usize) -> io::Result<Option<String>> {
    let template = template("ruVNC", label);
    let mut output = Entry {
        limit,
        text: Vec::new(),
    };
    let instance = unsafe { GetModuleHandleW(None) }.map_err(io::Error::other)?;
    let result = unsafe {
        DialogBoxIndirectParamW(
            Some(instance.into()),
            template.as_ptr().cast(),
            None,
            Some(dialog_proc),
            LPARAM(&mut output as *mut Entry as isize),
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    if result == 0 {
        return Ok(None);
    }
    let password = String::from_utf16(&output.text).map_err(io::Error::other);
    output.text.fill(0);
    password.map(Some)
}

/// コンソールのないときのエラー表示。
pub fn show_error(message: &str) {
    let title: Vec<_> = "ruVNC".encode_utf16().chain(Some(0)).collect();
    let message: Vec<_> = message.encode_utf16().chain(Some(0)).collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// はい/いいえの確認。「はい」なら true。
pub fn confirm(message: &str) -> bool {
    let title: Vec<_> = "ruVNC".encode_utf16().chain(Some(0)).collect();
    let message: Vec<_> = message.encode_utf16().chain(Some(0)).collect();
    let answer = unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND,
        )
    };
    answer == IDYES
}
