use std::{
    io,
    sync::Mutex,
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{CloseHandle, FreeLibrary, HANDLE, RECT},
    Security::{
        GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUIAccess, TokenUser,
        WinLocalSystemSid,
    },
    System::{
        LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        Power::{
            ES_AWAYMODE_REQUIRED, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
            SetThreadExecutionState,
        },
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
    UI::{
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN,
            SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        },
    },
};
use windows::core::{BOOL, s, w};

use crate::rfb::Input;

pub(super) const INJECTION_MARKER: usize = 0x5255_564e;
pub(super) const CONTROL: u32 = 0xffe3;
pub(super) const ALT: u32 = 0xffe9;
pub(super) const WIN: u32 = 0xffeb;
pub(super) const DELETE: u32 = 0xffff;
const KP_DELETE: u32 = 0xff9f;
pub(super) const TAB: u32 = 0xff09;
pub(super) const ESCAPE: u32 = 0xff1b;

#[derive(Clone, Copy)]
enum Key {
    Virtual(VIRTUAL_KEY, bool),
    Unicode(u16),
}

/// 入力を送るときの画面復帰の間隔。
pub(super) const WAKE_ON_INPUT: Duration = Duration::from_secs(1);
/// 接続中にモニターの消灯とスリープを防ぐ間隔。
pub(super) const KEEP_AWAKE: Duration = Duration::from_secs(30);

static LAST_WAKE: Mutex<Option<Instant>> = Mutex::new(None);

/// モニターの消灯とスリープまでの待ち時間を数え直し、消灯中なら点灯させる。
/// 前回から `interval` 経っていなければ何もしない。
pub(super) fn wake_display(interval: Duration) {
    let now = Instant::now();
    let mut last = LAST_WAKE.lock().unwrap_or_else(|error| error.into_inner());
    if last.is_some_and(|last| now.duration_since(last) < interval) {
        return;
    }
    *last = Some(now);
    unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
}

/// 消灯中のモニターを今すぐ点灯させる。
///
/// Windows 8 以降は `SetThreadExecutionState` だけでは消えた画面が点かないため、
/// UltraVNC と同じく、差し引きゼロのマウス移動を1組送って入力があったことにする。
pub(super) fn wake_monitor() {
    unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    for dy in [1, -1] {
        let _ = send_mouse(MOUSEEVENTF_MOVE, 0, dy, 0);
    }
}

/// サーバーが待ち受けている間、PC が省電力の待機 (スリープ) に入らないようにする。
///
/// スリープ中はネットワークも止まり、クライアントから接続できない。モニターの消灯は止めない。
/// `ES_CONTINUOUS` は呼んだスレッドが生きている間だけ効くため、専用のスレッドで保持する。
pub fn keep_system_awake() {
    let spawned = std::thread::Builder::new()
        .name("ruvnc-power".into())
        .spawn(|| {
            let previous = unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_AWAYMODE_REQUIRED)
            };
            if previous.0 == 0 {
                crate::log_error!("could not prevent the PC from sleeping");
                return;
            }
            loop {
                std::thread::park();
            }
        });
    if let Err(error) = spawned {
        crate::log_error!("could not prevent the PC from sleeping: {error}");
    }
}

/// Ctrl+Alt+Del を受けたときの処理先。UltraVNC の `vncKeymap::keyEvent` と同じ分け方をする。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SasRoute {
    /// サービスのワーカー: 名前付きイベントの代わりにサービスとのリンクで依頼し、
    /// セッション 0 のサービスが `SendSAS(FALSE)` を呼ぶ。
    Service,
    /// LocalSystem の補助プロセス (`--uac` の一時サービス): 自分で `SendSAS(FALSE)` を呼ぶ。
    System,
    /// 署名済み UIAccess 配備: `SendSAS(TRUE)`。
    UiAccess,
    /// 利用者として単独で動くサーバー: UltraVNC と同じくタスク マネージャーを開く。
    TaskManager,
    /// 何もしない (SYSTEM でタスク マネージャーを開くと権限が上がるため)。
    Unavailable,
}

fn choose_sas_route(allow_sas: bool, service: bool, system: bool, ui_access: bool) -> SasRoute {
    match (allow_sas, service, system, ui_access) {
        (true, true, _, _) => SasRoute::Service,
        (true, false, true, _) => SasRoute::System,
        (true, false, false, true) => SasRoute::UiAccess,
        (_, _, true, _) => SasRoute::Unavailable,
        _ => SasRoute::TaskManager,
    }
}

pub(super) struct Injector {
    bounds: RECT,
    keys: Vec<(u32, Key, bool)>,
    buttons: u8,
    sas: SasRoute,
}

impl Injector {
    pub fn new(bounds: RECT, allow_sas: bool) -> io::Result<Self> {
        let system = is_local_system().unwrap_or(false);
        let sas = choose_sas_route(
            allow_sas,
            crate::service::has_link(),
            system,
            allow_sas && !system && has_ui_access().unwrap_or(false),
        );
        if allow_sas && sas == SasRoute::TaskManager {
            crate::log_error!(
                "Ctrl+Alt+Del: SAS needs the ruVNC service or a UIAccess installation; opening Task Manager instead"
            );
        }
        Ok(Self {
            bounds,
            keys: Vec::new(),
            buttons: 0,
            sas,
        })
    }

    pub fn apply(&mut self, event: Input) -> io::Result<()> {
        // 消灯中の画面は取り込めないため、入力のたびに点灯させる。
        wake_display(WAKE_ON_INPUT);
        match event {
            Input::Key { keysym, down } => self.apply_key(keysym, down),
            Input::Pointer { x, y, buttons } => self.apply_pointer(x, y, buttons),
        }
    }

    fn apply_key(&mut self, keysym: u32, down: bool) -> io::Result<()> {
        let index = self
            .keys
            .iter()
            .position(|(symbol, _, _)| *symbol == keysym);
        if !down {
            if let Some(index) = index {
                send_key(self.keys[index].1, false)?;
                self.keys.remove(index);
            }
            return Ok(());
        }
        if matches!(keysym, DELETE | KP_DELETE)
            && self
                .keys
                .iter()
                .any(|(symbol, _, _)| matches!(*symbol, CONTROL | 0xffe4))
            && self
                .keys
                .iter()
                .any(|(symbol, _, _)| matches!(*symbol, ALT | 0xffea))
        {
            if let Err(error) = secure_attention(self.sas) {
                crate::log_error!("Ctrl+Alt+Del: {error}");
            }
            return Ok(());
        }

        let shift_active = self
            .keys
            .iter()
            .any(|(symbol, _, _)| matches!(*symbol, 0xffe1 | 0xffe2))
            || unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) } < 0;
        let translated = index
            .map(|index| (self.keys[index].1, self.keys[index].2))
            .or_else(|| translate_keysym(keysym));
        let Some((mut key, shift)) = translated else {
            return Ok(());
        };
        // A printable keysym already includes the effect of the viewer's Shift key.
        // Use Unicode for a layout mismatch while preserving physical control shortcuts.
        if index.is_none()
            && shift_active
            && !shift
            && !self.keys.iter().any(|(symbol, _, _)| {
                matches!(*symbol, CONTROL | 0xffe4 | ALT | 0xffea | WIN | 0xffec)
            })
            && let Some(unit) = unicode_unit(keysym)
        {
            key = Key::Unicode(unit);
        }
        let add_shift = shift && !shift_active;
        let shift_key = Key::Virtual(VK_LSHIFT, false);
        if add_shift {
            send_key(shift_key, true)?;
        }
        let result = send_key(key, true);
        if result.is_ok() && index.is_none() {
            self.keys.push((keysym, key, shift));
        }
        if add_shift {
            let release = send_key(shift_key, false);
            return result.and(release);
        }
        result
    }

    fn apply_pointer(&mut self, x: u16, y: u16, buttons: u8) -> io::Result<()> {
        let x = self.bounds.left + i32::from(x);
        let y = self.bounds.top + i32::from(y);
        let inside = x < self.bounds.right && y < self.bounds.bottom;
        if inside {
            let (left, top, width, height) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            let normalize = |value: i32, origin: i32, span: i32| {
                ((i64::from(value - origin) * 65_536 + 32_768) / i64::from(span.max(1)))
                    .clamp(0, 65_535) as i32
            };
            send_mouse(
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                normalize(x, left, width),
                normalize(y, top, height),
                0,
            )?;
        }

        for (bit, press, release) in buttons_for_desktop() {
            if self.buttons & bit != 0 && buttons & bit == 0 {
                send_mouse(release, 0, 0, 0)?;
                self.buttons &= !bit;
            } else if inside && self.buttons & bit == 0 && buttons & bit != 0 {
                send_mouse(press, 0, 0, 0)?;
                self.buttons |= bit;
            }
        }
        if inside {
            for (bit, flag, delta) in [
                (8, MOUSEEVENTF_WHEEL, 120_i32),
                (16, MOUSEEVENTF_WHEEL, -120),
                (32, MOUSEEVENTF_HWHEEL, -120),
                (64, MOUSEEVENTF_HWHEEL, 120),
            ] {
                if buttons & bit != 0 && self.buttons & bit == 0 {
                    send_mouse(flag, 0, 0, delta as u32)?;
                }
            }
        }
        self.buttons = (self.buttons & 7) | (buttons & 0x78);
        Ok(())
    }
}

const BUTTONS: [(u8, MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS); 3] = [
    (1, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    (2, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    (4, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
];

/// RFB のボタン 1 (主ボタン) と 3 を、サーバーの左右入れ替え設定に合わせた物理ボタンにする。
/// `SendInput` は物理ボタンとして扱われ、左利き設定では Windows が左右を入れ替えるため
/// (UltraVNC も `SM_SWAPBUTTON` を見て入れ替える)。
fn buttons_for_desktop() -> [(u8, MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS); 3] {
    let mut buttons = BUTTONS;
    if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
        buttons[0].1 = MOUSEEVENTF_RIGHTDOWN;
        buttons[0].2 = MOUSEEVENTF_RIGHTUP;
        buttons[2].1 = MOUSEEVENTF_LEFTDOWN;
        buttons[2].2 = MOUSEEVENTF_LEFTUP;
    }
    buttons
}

impl Injector {
    pub fn release(&mut self) {
        for (_, key, _) in self.keys.drain(..).rev() {
            let _ = send_key(key, false);
        }
        for (bit, _, release) in buttons_for_desktop() {
            if self.buttons & bit != 0 {
                let _ = send_mouse(release, 0, 0, 0);
            }
        }
        self.buttons = 0;
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release();
    }
}

fn send_key(key: Key, down: bool) -> io::Result<()> {
    let (virtual_key, scan, flags) = match key {
        // IME のキーにはスキャンコードも付ける。IME が実キーと同じに扱えるようにする (UltraVNC と同じ)。
        Key::Virtual(vk, extended) => (
            vk,
            if is_ime_key(vk) {
                (unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) }) as u16 & 0xff
            } else {
                0
            },
            if extended {
                KEYEVENTF_EXTENDEDKEY
            } else {
                KEYBD_EVENT_FLAGS(0)
            },
        ),
        Key::Unicode(unit) => (VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE),
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: virtual_key,
                wScan: scan,
                dwFlags: if down { flags } else { flags | KEYEVENTF_KEYUP },
                dwExtraInfo: INJECTION_MARKER,
                ..Default::default()
            },
        },
    };
    send(input)
}

fn send_mouse(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: u32) -> io::Result<()> {
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data,
                dwFlags: flags,
                dwExtraInfo: INJECTION_MARKER,
                ..Default::default()
            },
        },
    })
}

fn send(input: INPUT) -> io::Result<()> {
    if unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1 {
        Ok(())
    } else {
        Err(io::Error::other(
            "Windows rejected input for the current desktop",
        ))
    }
}

fn translate_keysym(symbol: u32) -> Option<(Key, bool)> {
    if let Some((_, vk, extended)) = SPECIAL.iter().find(|(keysym, _, _)| *keysym == symbol) {
        return Some((Key::Virtual(*vk, *extended), false));
    }
    if (0xffbe..=0xffd5).contains(&symbol) {
        return Some((
            Key::Virtual(VIRTUAL_KEY(VK_F1.0 + (symbol - 0xffbe) as u16), false),
            false,
        ));
    }
    if (0xffb0..=0xffb9).contains(&symbol) {
        return Some((
            Key::Virtual(VIRTUAL_KEY(VK_NUMPAD0.0 + (symbol - 0xffb0) as u16), false),
            false,
        ));
    }

    let unit = unicode_unit(symbol)?;
    let thread = unsafe { GetWindowThreadProcessId(GetForegroundWindow(), None) };
    let mapped = unsafe { VkKeyScanExW(unit, GetKeyboardLayout(thread)) };
    if mapped != -1 && mapped as u16 & 0xfe00 == 0 {
        Some((
            Key::Virtual(VIRTUAL_KEY(mapped as u16 & 255), false),
            mapped & 0x100 != 0,
        ))
    } else {
        Some((Key::Unicode(unit), false))
    }
}

/// keysym に当たる仮想キーコードと、Shift が要るか。キーのない文字は `None`。
pub(crate) fn virtual_key(symbol: u32) -> Option<(u8, bool)> {
    let (Key::Virtual(vk, _), shift) = translate_keysym(symbol)? else {
        return None;
    };
    // Caps Lock は接続先にも送っているので、英字の Shift は手元の状態に合わせて反転する。
    let letter = u8::try_from(symbol).is_ok_and(|byte| byte.is_ascii_alphabetic());
    let caps = letter && unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1 != 0;
    Some((u8::try_from(vk.0).ok()?, shift != caps))
}

fn unicode_unit(symbol: u32) -> Option<u16> {
    match symbol {
        0x20..=0x7e | 0xa0..=0xff | 0x0100_0020..=0x0100_d7ff | 0x0100_e000..=0x0100_ffff => {
            Some(symbol as u16)
        }
        _ => None,
    }
}

pub(super) fn viewer_keysym(vk: VIRTUAL_KEY, scan: u32, extended: bool) -> Option<u32> {
    let vk = match vk {
        VK_SHIFT if scan == 0x36 => VK_RSHIFT,
        VK_SHIFT => VK_LSHIFT,
        VK_CONTROL if extended => VK_RCONTROL,
        VK_CONTROL => VK_LCONTROL,
        VK_MENU if extended => VK_RMENU,
        VK_MENU => VK_LMENU,
        VK_RETURN if extended => return Some(0xff8d),
        _ => vk,
    };
    if let Some((symbol, _, _)) = SPECIAL
        .iter()
        .find(|(symbol, key, _)| *key == vk && *symbol != 0xff8d)
    {
        return Some(*symbol);
    }
    if (VK_F1.0..=VK_F24.0).contains(&vk.0) {
        return Some(0xffbe + u32::from(vk.0 - VK_F1.0));
    }
    if (VK_NUMPAD0.0..=VK_NUMPAD9.0).contains(&vk.0) {
        return Some(0xffb0 + u32::from(vk.0 - VK_NUMPAD0.0));
    }

    let mut state = [0; 256];
    unsafe { GetKeyboardState(&mut state) }.ok()?;
    // Keep physical Ctrl/Alt events separate from ordinary printable keysyms.
    for modifier in [
        VK_CONTROL,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_MENU,
        VK_LMENU,
        VK_RMENU,
    ] {
        state[usize::from(modifier.0)] = 0;
    }
    let mut units = [0; 8];
    let count = unsafe {
        ToUnicodeEx(
            u32::from(vk.0),
            scan,
            &state,
            &mut units,
            4,
            Some(GetKeyboardLayout(0)),
        )
    };
    if count != 1 || units[0] < 0x20 {
        return None;
    }
    let unit = u32::from(units[0]);
    Some(if unit <= 0xff {
        unit
    } else {
        0x0100_0000 | unit
    })
}

const SPECIAL: &[(u32, VIRTUAL_KEY, bool)] = &[
    (0xff08, VK_BACK, false),
    (TAB, VK_TAB, false),
    (0xff0d, VK_RETURN, false),
    (ESCAPE, VK_ESCAPE, false),
    (0xff13, VK_PAUSE, false),
    (0xff14, VK_SCROLL, false),
    (0xff50, VK_HOME, true),
    (0xff51, VK_LEFT, true),
    (0xff52, VK_UP, true),
    (0xff53, VK_RIGHT, true),
    (0xff54, VK_DOWN, true),
    (0xff55, VK_PRIOR, true),
    (0xff56, VK_NEXT, true),
    (0xff57, VK_END, true),
    (0xff61, VK_SNAPSHOT, true),
    (0xff63, VK_INSERT, true),
    (0xff67, VK_APPS, true),
    (0xff7f, VK_NUMLOCK, true),
    (0xff8d, VK_RETURN, true),
    (0xffaa, VK_MULTIPLY, false),
    (0xffab, VK_ADD, false),
    (0xffad, VK_SUBTRACT, false),
    (0xffae, VK_DECIMAL, false),
    (0xffaf, VK_DIVIDE, true),
    (0xffe1, VK_LSHIFT, false),
    (0xffe2, VK_RSHIFT, false),
    (CONTROL, VK_LCONTROL, false),
    (0xffe4, VK_RCONTROL, true),
    (0xffe5, VK_CAPITAL, false),
    (ALT, VK_LMENU, false),
    (0xffea, VK_RMENU, true),
    (WIN, VK_LWIN, true),
    (0xffec, VK_RWIN, true),
    (DELETE, VK_DELETE, true),
    (0xff21, VK_KANJI, false),
    (0xff22, VK_NONCONVERT, false),
    (0xff23, VK_CONVERT, false),
    (0xff27, VK_KANA, false),
    // 日本語キーボードの IME キー。UltraVNC と同じ対応にする。
    // 半角/全角キーは押すたびに 0xF3 と 0xF4 が入れ替わる。
    (0xff28, VK_DBE_SBCSCHAR, false),     // XK_Zenkaku (半角/全角)
    (0xff29, VK_DBE_DBCSCHAR, false),     // XK_Hankaku (半角/全角)
    (0xff2a, VK_KANJI, false),            // XK_Zenkaku_Hankaku (他のビューア向け)
    (0xff30, VK_DBE_ALPHANUMERIC, false), // XK_Eisu_toggle (英数)
    (0xff26, VK_DBE_KATAKANA, false),     // XK_Katakana
    (0xff25, VK_DBE_HIRAGANA, false),     // XK_Hiragana (カタカナひらがな)
    (0xff24, VK_DBE_ROMAN, false),        // XK_Romaji
];

/// クライアントの IME に渡さず、そのまま接続先へ送るキー。
pub(super) fn is_ime_key(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_KANJI
            | VK_KANA
            | VK_CONVERT
            | VK_NONCONVERT
            | VK_DBE_ALPHANUMERIC
            | VK_DBE_KATAKANA
            | VK_DBE_HIRAGANA
            | VK_DBE_SBCSCHAR
            | VK_DBE_DBCSCHAR
            | VK_DBE_ROMAN
    )
}

fn has_ui_access() -> io::Result<bool> {
    let mut token = HANDLE::default();
    let mut enabled = 0_u32;
    let mut length = 0;
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(io::Error::other)?;
        let status = GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&raw mut enabled).cast()),
            size_of::<u32>() as u32,
            &mut length,
        );
        let _ = CloseHandle(token);
        status.map_err(io::Error::other)?;
    }
    Ok(enabled != 0)
}

/// プロセスが LocalSystem で動いているか。
pub(crate) fn is_local_system() -> io::Result<bool> {
    let mut token = HANDLE::default();
    let mut buffer = [0_u64; 16];
    let mut length = 0;
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(io::Error::other)?;
        let status = GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut length,
        );
        let _ = CloseHandle(token);
        status.map_err(io::Error::other)?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        Ok(IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool())
    }
}

fn secure_attention(route: SasRoute) -> io::Result<()> {
    match route {
        SasRoute::Service => crate::service::request_sas()
            .unwrap_or_else(|| Err(io::Error::other("the service link is unavailable"))),
        SasRoute::System => send_sas(false),
        SasRoute::UiAccess => send_sas(true),
        SasRoute::TaskManager => open_task_manager(),
        SasRoute::Unavailable => Err(io::Error::other(
            "SAS is disabled; register the service with --allow-sas",
        )),
    }
}

/// UltraVNC が利用者として動くときの代わりの処理 (`WinExec("taskmgr.exe")`)。
/// 自動昇格に対応するため `ShellExecuteW` で開く。
fn open_task_manager() -> io::Result<()> {
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("taskmgr.exe"),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        return Err(io::Error::other(format!(
            "could not open Task Manager ({})",
            result.0 as isize
        )));
    }
    Ok(())
}

const SAS_POLICY_KEY: windows::core::PCWSTR =
    w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
const SAS_POLICY_VALUE: windows::core::PCWSTR = w!("SoftwareSASGeneration");
/// `SoftwareSASGeneration` のうち、サービスからの SAS を許すビット。
const SAS_POLICY_SERVICES: u32 = 1;

fn software_sas_policy() -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    let mut value = 0_u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            SAS_POLICY_KEY,
            SAS_POLICY_VALUE,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(value)
}

/// Windows のポリシーがサービスからの SAS を許しているか。
pub fn software_sas_allows_services() -> bool {
    software_sas_policy().is_some_and(|value| value & SAS_POLICY_SERVICES != 0)
}

/// `SoftwareSASGeneration` にサービスのビットを加える。UltraVNC の
/// `vncCad::Enable_softwareCAD` と同じ設定で、`--allow-sas` 付きの登録時だけ管理者権限で呼ぶ。
pub fn allow_software_sas_for_services() -> io::Result<()> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, REG_DWORD, RegSetKeyValueW};
    let current = software_sas_policy().unwrap_or(0);
    if current & SAS_POLICY_SERVICES != 0 {
        return Ok(());
    }
    let value = current | SAS_POLICY_SERVICES;
    unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            SAS_POLICY_KEY,
            SAS_POLICY_VALUE,
            REG_DWORD.0,
            Some((&raw const value).cast()),
            size_of::<u32>() as u32,
        )
    }
    .ok()
    .map_err(io::Error::other)
}

/// サービス (セッション 0 の LocalSystem) から SAS を送る。
pub fn send_sas_as_service() -> io::Result<()> {
    send_sas(false)
}

/// `SendSAS` を呼ぶ。`as_user` はサービスなら `false`、UIAccess のアプリなら `true`。
/// Windows のソフトウェア SAS ポリシー (`SoftwareSASGeneration`) が許すときだけ効く。
pub(crate) fn send_sas(as_user: bool) -> io::Result<()> {
    unsafe {
        let module = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(io::Error::other)?;
        let address = GetProcAddress(module, s!("SendSAS"));
        if let Some(address) = address {
            let signal: unsafe extern "system" fn(BOOL) = std::mem::transmute(address);
            signal(BOOL::from(as_user));
        }
        let _ = FreeLibrary(module);
        address.ok_or_else(|| io::Error::other("Windows SendSAS is unavailable"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{SasRoute, choose_sas_route};

    #[test]
    fn sas_route_follows_ultravnc() {
        assert_eq!(choose_sas_route(true, true, false, false), SasRoute::Service);
        assert_eq!(choose_sas_route(true, true, true, false), SasRoute::Service);
        assert_eq!(choose_sas_route(true, false, true, false), SasRoute::System);
        assert_eq!(choose_sas_route(true, false, false, true), SasRoute::UiAccess);
        assert_eq!(choose_sas_route(true, false, false, false), SasRoute::TaskManager);
        assert_eq!(choose_sas_route(false, true, false, true), SasRoute::TaskManager);
        assert_eq!(choose_sas_route(false, false, true, false), SasRoute::Unavailable);
    }
}
