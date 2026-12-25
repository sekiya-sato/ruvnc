use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;

use minifb::Window;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, ClientToScreen,
        DIB_RGB_COLORS, EndPaint, ExcludeClipRect, FillRect, GetDC, GetMonitorInfoW,
        GetStockObject, HALFTONE, HBRUSH, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL,
        MONITORINFO, MonitorFromRect, MonitorFromWindow, PAINTSTRUCT, PtInRect, RDW_ALLCHILDREN,
        RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, SRCCOPY, ScreenToClient,
        SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODT_MENU, SetScrollInfo, ShowScrollBar},
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        Input::Ime::{HIMC, ImmAssociateContext},
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetCapture, GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE,
            TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE,
            VK_LWIN, VK_MENU, VK_RWIN, VK_SCROLL, VK_SNAPSHOT, VK_TAB,
        },
        Shell::{
            DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryPoint, HDROP,
            RemoveWindowSubclass, SetWindowSubclass,
        },
        WindowsAndMessaging::*,
    },
};
use windows::core::{PCWSTR, w};

use crate::audio::{Bluetooth, DELAY_CHOICES, DelayChoice, VideoDelay};
use crate::remote::InputSender;
use crate::rfb::{Input, VirtualDesktops};

use super::input::{
    ALT, CONTROL, DELETE, ESCAPE, INJECTION_MARKER, TAB, WIN, is_ime_key, viewer_keysym,
};
use super::menu_bar::{self, Fonts, Look, Tooltip};
use super::modeless::{DialogTask, PopupItem, popup_menu};

const SUBCLASS_ID: usize = 1;
const HOOKED_KEY: u32 = WM_APP + 1;
const UPDATE_COMMAND: usize = 100;
const STATUS_COMMAND: usize = 101;
const FILE_COMMAND: usize = 102;
const ABOUT_COMMAND: usize = 103;
const ORIGINAL_COMMAND: usize = 104;
const CLIPBOARD_COMMAND: usize = 105;
const REFRESH_COMMAND: usize = 106;
const VIRTUAL_DESKTOP_COMMAND: usize = 107;
const FILE_MODE_COMMAND: usize = 108;
const VIDEO_DELAY_COMMAND: usize = 109;
const TOPMOST_COMMAND: usize = 110;
const AGENT_COMMAND: usize = 111;
/// 仮想デスクトップの一覧から選ぶ項目の ID (先頭)。
const DESKTOP_ITEMS: usize = 300;
/// 映像遅延のポップアップの項目。固定の量は `DELAY_FIXED + ms`。
const DELAY_OFF: usize = 400;
/// 自動の項目。`DELAY_AUTO + Bluetooth の番号` (401〜404)。
const DELAY_AUTO: usize = 401;
/// 「再生中のみ」の切り替え。
const DELAY_MEDIA_ONLY: usize = 410;
const DELAY_FIXED: usize = 1000;
/// ポップアップメニューで選ばれた項目 (wparam に ID) を、ビューアーのスレッドで受け取る。
const POPUP_CHOSEN: u32 = WM_APP + 0x52;
const PREVIOUS_DESKTOP: usize = 290;
const NEXT_DESKTOP: usize = 291;
const TASK_VIEW: usize = 292;
/// マウスを乗せてから説明を出すまでのタイマー。
const TIP_TIMER: usize = 0x5256;
const TIP_DELAY_MS: u32 = 400;
const LEFT: u32 = 0xff51;
const RIGHT: u32 = 0xff53;

pub enum Command {
    Update,
    Status,
    File,
    About,
    Refresh,
    /// ファイル転送モードの切り替えを求められた。
    FileMode,
    /// ファイル転送モードで、接続先へ Ctrl+C (Ctrl+X) を送った。
    CopyFiles,
    /// ファイル転送モードで、手元のファイルを貼り付ける Ctrl+V を止めた。
    PasteFiles,
    /// ファイル転送モードで、手元のファイルがビューアーに落とされた。接続先での位置を添える。
    DropFiles(Vec<PathBuf>, (u16, u16)),
    /// ファイル転送モードで、左ボタンを押したままビューアーの外へ出た。
    DragOut,
}
/// 接続先へ送るキー操作 (アイコン, 説明, キー)。メニューの ID は添字 + 1。
const COMMANDS: &[(char, &str, &[u32])] = &[
    ('\u{E72E}', "Ctrl+Alt+Del を送る", &[CONTROL, ALT, DELETE]),
    ('\u{E8A9}', "Win キーを送る (スタート メニュー)", &[WIN]),
    (
        '\u{E8AB}',
        "Alt+Tab を送る (ウィンドウの切り替え)",
        &[ALT, TAB],
    ),
    (
        '\u{E7F4}',
        "Win+D を送る (デスクトップの表示)",
        &[WIN, b'd' as u32],
    ),
    (
        '\u{E700}',
        "Ctrl+Esc を送る (スタート メニュー)",
        &[CONTROL, ESCAPE],
    ),
];

/// 低レベルキーボードフックの状態。フックは専用スレッドで動くため Mutex で共有する。
static HOOK: Mutex<Option<HookState>> = Mutex::new(None);

struct HookState {
    /// ビューアのウィンドウ (HWND の値)。
    hwnd: isize,
    /// Scroll Lock がオンなら、Win や Alt+Tab などの特殊キーも接続先へ送る。
    enabled: bool,
    /// Scroll Lock を押したままか。キーリピートで何度も切り替えないため。
    scroll_held: bool,
    swallowed: HashSet<u32>,
}

fn hook_state() -> MutexGuard<'static, Option<HookState>> {
    HOOK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn special_keys_enabled() -> bool {
    hook_state().as_ref().is_some_and(|hook| hook.enabled)
}

/// 低レベルキーボードフックを専用スレッドで動かす (UltraVNC の LowLevelHook と同じ)。
///
/// 低レベルフックは入れたスレッドがメッセージを取りに来るまで呼ばれない。描画や通信で
/// UI スレッドが遅れると、Windows はタイムアウトしたフックを黙って外し、Win キーなどが
/// 手元の Windows に漏れてしまう。
struct KeyboardHook {
    thread: u32,
    handle: Option<JoinHandle<()>>,
}

impl KeyboardHook {
    fn start() -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("keyboard hook".into())
            .spawn(move || {
                let mut message = MSG::default();
                // スレッドのメッセージキューを作ってから ID を知らせ、WM_QUIT を取りこぼさない。
                let _ = unsafe { PeekMessageW(&mut message, None, WM_USER, WM_USER, PM_NOREMOVE) };
                let module = unsafe { GetModuleHandleW(PCWSTR::null()) };
                let hook = module.and_then(|module| unsafe {
                    SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(keyboard_hook),
                        Some(HINSTANCE(module.0)),
                        0,
                    )
                });
                let hook = match hook {
                    Ok(hook) => hook,
                    Err(error) => {
                        let _ = sender.send(Err(io::Error::other(error)));
                        return;
                    }
                };
                let _ = sender.send(Ok(unsafe { GetCurrentThreadId() }));
                while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}
                let _ = unsafe { UnhookWindowsHookEx(hook) };
            })?;
        match receiver.recv() {
            Ok(Ok(thread)) => Ok(Self {
                thread,
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                let _ = handle.join();
                Err(io::Error::other("the keyboard hook thread stopped"))
            }
        }
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        let _ = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub struct Controls {
    hwnd: HWND,
    menu: HMENU,
    hook: Option<KeyboardHook>,
    /// 外す前の IME。閉じるときに戻す。
    ime: HIMC,
    state: Box<State>,
    /// 開いている知らせ (別のスレッドのメッセージボックス)。
    notices: Vec<DialogTask<()>>,
}

struct State {
    width: u16,
    height: u16,
    original: bool,
    /// ほかのウィンドウより常に手前に表示しているか。
    topmost: bool,
    pan: [usize; 2],
    viewport: Option<OriginalViewport>,
    original_pixels: Option<Arc<Vec<u32>>>,
    gpu_paint: bool,
    needs_paint: bool,
    keys: HashMap<(u16, u32, bool), u32>,
    buttons: u8,
    last_position: (u16, u16),
    scroll_delta: [i32; 2],
    pending: Vec<Input>,
    input_enabled: bool,
    command: Option<Command>,
    /// メニューに表示中の (原寸表示か, 倍率 %)。変わったときだけ書き換える。
    label: Option<(bool, u32)>,
    /// クリップボード共有のオン/オフ。None ならメニューに出さない。
    clipboard: Option<Arc<AtomicBool>>,
    /// 接続先の仮想デスクトップ。None は一覧を送らないサーバー (0.8.0 より前)。
    desktops: Option<Arc<VirtualDesktops>>,
    /// ファイル転送モードのオン/オフ。None ならメニューに出さない。
    file_mode: Option<bool>,
    /// 音声に合わせる映像遅延。None (音声なし) ならメニューに出さない。
    video_delay: Option<Arc<VideoDelay>>,
    /// AI 操作 (`ruvnc mcp`) のオン/オフ。None ならメニューに出さない。
    agent: Option<Arc<AtomicBool>>,
    /// 開いているポップアップメニュー。
    popup: Option<DialogTask<()>>,
    /// Ctrl+C と Ctrl+V を押したままか。キーリピートで何度も転送しないため。
    copy_held: bool,
    paste_held: bool,
    /// 左ボタンを押してから、ビューアーの外へ出たことを知らせたか。
    dragged_out: bool,
    /// 接続先でドラッグしているファイルを調べる間、接続先の左ボタンを押したままにする。
    /// 先に離すと、ファイルが接続先の画面の端に落ちる。
    holding: bool,
    fonts: Option<Fonts>,
    tooltip: Option<Tooltip>,
    /// 説明を出している項目と、出す予定の項目 (メニューの ID)。
    tip_shown: Option<usize>,
    tip_pending: Option<usize>,
    /// 閉じる直前のウィンドウの位置。
    last_placement: Option<Placement>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct OriginalViewport {
    size: [usize; 2],
    visible: [usize; 2],
    margin: [usize; 2],
    pan: [usize; 2],
    remote: [usize; 2],
}

impl OriginalViewport {
    pub fn video_rectangles(&self) -> (RECT, RECT) {
        let [x, y] = self.pan.map(|v| v as i32);
        let [width, height] = self.visible.map(|v| v as i32);
        let [left, top] = self.margin.map(|v| v as i32);
        (
            RECT {
                left: x,
                top: y,
                right: x + width,
                bottom: y + height,
            },
            RECT {
                left,
                top,
                right: left + width,
                bottom: top + height,
            },
        )
    }
    fn new(size: [usize; 2], remote: [usize; 2], pan: [usize; 2]) -> Self {
        let visible = std::array::from_fn(|i| size[i].min(remote[i]));
        Self {
            size,
            visible,
            margin: std::array::from_fn(|i| (size[i] - visible[i]) / 2),
            pan: std::array::from_fn(|i| pan[i].min(remote[i] - visible[i])),
            remote,
        }
    }

    fn paint(self, hwnd: HWND, pixels: &[u32]) {
        let [width, height] = self.remote.map(|length| length as i32);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut paint = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(hwnd, &mut paint) };
        // Equal source and destination sizes preserve one physical pixel per pixel.
        // The paint DC clips the unused portion of the remote framebuffer.
        unsafe {
            StretchDIBits(
                dc,
                self.margin[0] as i32 - self.pan[0] as i32,
                self.margin[1] as i32 - self.pan[1] as i32,
                width,
                height,
                0,
                0,
                width,
                height,
                Some(pixels.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            // Paint only the margins black. Filling the whole area first makes every
            // remote update flash black before the image is drawn over it.
            if self.visible != self.size {
                let [left, top] = self.margin.map(|value| value as i32);
                let [width, height] = self.visible.map(|value| value as i32);
                ExcludeClipRect(dc, left, top, left + width, top + height);
                let brush = GetStockObject(BLACK_BRUSH);
                FillRect(dc, &paint.rcPaint, HBRUSH(brush.0));
            }
            let _ = EndPaint(hwnd, &paint);
        }
    }

    fn remote_point(self, point: POINT, clamp: bool) -> Option<(u16, u16)> {
        let x = point.x - self.margin[0] as i32;
        let y = point.y - self.margin[1] as i32;
        let [width, height] = self.visible.map(|length| length as i32);
        if !clamp && (x < 0 || y < 0 || x >= width || y >= height) {
            return None;
        }
        Some((
            (self.pan[0] + x.clamp(0, width - 1) as usize) as u16,
            (self.pan[1] + y.clamp(0, height - 1) as usize) as u16,
        ))
    }
}

/// 接続先を選ぶ。`wake` が真の行には WOL ボタンを置き、押すと画面を開いたまま `send` を呼んで、
/// 返された結果を表示する。`last` は前に選んだ行で、最初に選んでおく。
pub fn choose_connection(
    labels: &[String],
    wake: &[bool],
    last: Option<usize>,
    send: &dyn Fn(usize) -> String,
) -> io::Result<Option<usize>> {
    const PAGE_SIZE: usize = 8;
    let pages = labels.len().div_ceil(PAGE_SIZE);
    let mut page = last.unwrap_or_default() / PAGE_SIZE;
    loop {
        let first = page * PAGE_SIZE;
        let mut buttons: Vec<_> = labels
            .iter()
            .skip(first)
            .take(PAGE_SIZE)
            .enumerate()
            .map(|(index, text)| (200 + index as i32, text.clone()))
            .collect();
        if page > 0 {
            buttons.push((100, "前のページ".into()));
        }
        if page + 1 < pages {
            buttons.push((101, "次のページ".into()));
        }
        let rows: Vec<_> = wake.iter().skip(first).take(PAGE_SIZE).copied().collect();
        let mut page_text = if pages > 1 {
            format!("{} / {}", page + 1, pages)
        } else {
            String::new()
        };
        // 送信の結果はこの場所に出す。最初に空だと、後から文字を出せない。
        if page_text.is_empty() && rows.contains(&true) {
            page_text.push_str("WOL: スリープ中の PC を起こします。");
        }
        let send_row = |row: usize| send(first + row);
        let wake_page = super::wake_button::WakePage::new(&rows, &page_text, &send_row);
        let selected = super::file_dialog::command_dialog(
            HWND::default(),
            "ruVNC 接続先",
            "接続先を選択",
            &page_text,
            &buttons,
            last.and_then(|last| last.checked_sub(first))
                .filter(|&row| row < PAGE_SIZE)
                .map_or(0, |row| 200 + row as i32),
            Some(&wake_page),
        )?;
        match selected {
            100 => page -= 1,
            101 => page += 1,
            200..208 => return Ok(Some(first + (selected - 200) as usize)),
            _ => return Ok(None),
        }
    }
}

/// 縮小表示で文字が潰れないよう、ウィンドウの描画 DC を HALFTONE 補間にする。
///
/// minifb のウィンドウクラスは CS_OWNDC なので、DC の設定はウィンドウが閉じるまで残る。
/// 既定の BLACKONWHITE は間引いた画素を AND 合成するため、白地の文字が黒く潰れる。
/// 拡大縮小しない (原寸) 描画では補間方式は使われない。
pub fn enable_smooth_scaling(window: &Window) {
    let hwnd = HWND(window.get_window_handle());
    unsafe {
        let dc = GetDC(Some(hwnd));
        if dc.is_invalid() {
            return;
        }
        SetStretchBltMode(dc, HALFTONE);
        // HALFTONE を設定した後はブラシ原点の再設定が必要。
        let _ = SetBrushOrgEx(dc, 0, 0, None);
    }
}

pub fn set_application_icon(window: &Window) -> io::Result<()> {
    let hwnd = HWND(window.get_window_handle());
    let module = unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(io::Error::other)?;
    let resource = PCWSTR(std::ptr::without_provenance(1)); // Resource ID assigned by winresource.
    for (kind, width, height) in [
        (ICON_BIG, SM_CXICON, SM_CYICON),
        (ICON_SMALL, SM_CXSMICON, SM_CYSMICON),
    ] {
        unsafe {
            let icon = LoadImageW(
                Some(HINSTANCE(module.0)),
                resource,
                IMAGE_ICON,
                GetSystemMetrics(width),
                GetSystemMetrics(height),
                LR_SHARED,
            )
            .map_err(io::Error::other)?;
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(kind as usize)),
                Some(LPARAM(icon.0 as isize)),
            );
        }
    }
    Ok(())
}

// Fit the outer window after attaching the command menu so the taskbar can never
// overlap the initial display.
pub fn fit_to_work_area(window: &Window, width: u16, height: u16) -> io::Result<()> {
    let hwnd = HWND(window.get_window_handle());
    let mut bounds = RECT::default();
    let mut client = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut bounds) }.map_err(io::Error::other)?;
    unsafe { GetClientRect(hwnd, &mut client) }.map_err(io::Error::other)?;
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return Err(io::Error::last_os_error());
    }
    let work = info.rcWork;
    let work_width = work.right - work.left;
    let work_height = work.bottom - work.top;
    let frame_width = bounds.right - bounds.left - client.right;
    let frame_height = bounds.bottom - bounds.top - client.bottom;
    let [client_width, client_height] = fit_client_size(
        [width, height],
        [work_width - frame_width, work_height - frame_height],
    );
    let width = (client_width + frame_width).clamp(1, work_width);
    let height = (client_height + frame_height).clamp(1, work_height);
    let left = bounds.left.clamp(work.left, work.right - width);
    let top = bounds.top.clamp(work.top, work.bottom - height);
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            left,
            top,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_FRAMECHANGED,
        )
    }
    .map_err(io::Error::other)
}

/// ウィンドウの位置と大きさ。最大化や最小化を解いたときの値。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Placement {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub maximized: bool,
}

impl Placement {
    /// タイトルバーをつかめる位置にあるか。モニターを外した後などに、画面の外へ出さない。
    fn reachable(&self) -> bool {
        const EDGE: i32 = 60;
        const TITLE: i32 = 32;
        let size = [self.right, self.bottom]
            .into_iter()
            .zip([self.left, self.top])
            .all(|(end, start)| end.checked_sub(start).is_some_and(|size| size > 2 * EDGE));
        let title = RECT {
            left: self.left.saturating_add(EDGE),
            top: self.top,
            right: self.right.saturating_sub(EDGE),
            bottom: self.top.saturating_add(TITLE),
        };
        size && !unsafe { MonitorFromRect(&title, MONITOR_DEFAULTTONULL) }.is_invalid()
    }
}

fn placement(hwnd: HWND) -> Option<Placement> {
    let mut found = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut found) }.ok()?;
    let shown = found.showCmd as i32;
    let RECT {
        left,
        top,
        right,
        bottom,
    } = found.rcNormalPosition;
    Some(Placement {
        left,
        top,
        right,
        bottom,
        maximized: shown == SW_SHOWMAXIMIZED.0
            || shown == SW_SHOWMINIMIZED.0 && found.flags.contains(WPF_RESTORETOMAXIMIZED),
    })
}

/// 前の位置に戻す。今の画面の外なら何もしない。
pub fn restore_placement(window: &Window, saved: Placement) {
    if !saved.reachable() {
        return;
    }
    let hwnd = HWND(window.get_window_handle());
    let target = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        showCmd: if saved.maximized {
            SW_SHOWMAXIMIZED.0
        } else {
            SW_SHOWNORMAL.0
        } as u32,
        rcNormalPosition: RECT {
            left: saved.left,
            top: saved.top,
            right: saved.right,
            bottom: saved.bottom,
        },
        ..Default::default()
    };
    // 拡大率の違うモニターへ移ると大きさが変わることがあるので、移った後にもう一度合わせる。
    for _ in 0..2 {
        let _ = unsafe { SetWindowPlacement(hwnd, &target) };
        if placement(hwnd) == Some(saved) {
            break;
        }
    }
}

/// ウィンドウに合わせて縦横比を保ったときの、原寸に対する倍率 (%)。
fn scale_percent(client: [i32; 2], remote: [u16; 2]) -> Option<u32> {
    if client.iter().any(|&length| length <= 0) || remote.contains(&0) {
        return None;
    }
    let scale = (f64::from(client[0]) / f64::from(remote[0]))
        .min(f64::from(client[1]) / f64::from(remote[1]));
    Some((scale * 100.0).round() as u32)
}

fn fit_client_size(remote: [u16; 2], available: [i32; 2]) -> [i32; 2] {
    let [width, height] = remote.map(f64::from);
    let scale = (f64::from(available[0]) / width)
        .min(f64::from(available[1]) / height)
        .clamp(0.0, 1.0);
    [
        (width * scale).round() as i32,
        (height * scale).round() as i32,
    ]
}

pub fn sync_framebuffer_viewport(window: &Window) {
    let hwnd = HWND(window.get_window_handle());
    let mut client = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        return;
    }
    let (Ok(width), Ok(height)) = (u16::try_from(client.right), u16::try_from(client.bottom))
    else {
        return;
    };
    if width == 0 || height == 0 || window.get_size() == (usize::from(width), usize::from(height)) {
        return;
    }

    // minifb paints using its cached WM_SIZE dimensions. A menu can change
    // GetClientRect before that cache is updated.
    let dimensions = u32::from(width) | (u32::from(height) << 16);
    unsafe {
        SendMessageW(
            hwnd,
            WM_SIZE,
            Some(WPARAM(0)),
            Some(LPARAM(dimensions as isize)),
        )
    };
}

/// メニューバーの項目を描画用に登録する。項目のデータにメニューの ID を入れる。
fn owner_drawn(id: usize) -> PCWSTR {
    PCWSTR(std::ptr::without_provenance(id))
}

/// 仮想デスクトップの項目を出すか。一覧を送らない古いサーバーでも、キー操作で切り替えられる
/// よう出しておく。一覧が分かれば、デスクトップが 2 つ以上のときだけ出す。
fn shows_desktops(input_enabled: bool, desktops: Option<&VirtualDesktops>) -> bool {
    input_enabled && desktops.is_none_or(|list| list.names.len() >= 2)
}

/// `from` 番目から `to` 番目の仮想デスクトップへ移るキー操作 (Ctrl+Win+←/→ を繰り返す)。
fn desktop_switch_keys(from: usize, to: usize) -> Vec<Input> {
    if from == to {
        return Vec::new();
    }
    let arrow = if to > from { RIGHT } else { LEFT };
    let key = |keysym, down| Input::Key { keysym, down };
    let mut keys = vec![key(CONTROL, true), key(WIN, true)];
    for _ in 0..from.abs_diff(to) {
        keys.extend([key(arrow, true), key(arrow, false)]);
    }
    keys.extend([key(WIN, false), key(CONTROL, false)]);
    keys
}

/// サーバーが対応するときだけメニューに出す項目。
pub struct MenuItems {
    /// サーバ更新。
    pub updates: bool,
    /// ファイル転送モード。
    pub file_mode: bool,
    /// 音声に合わせる映像遅延。音声を受けるときだけ渡す。
    pub video_delay: Option<Arc<VideoDelay>>,
    /// AI 操作のオン/オフ。
    pub agent: Option<Arc<AtomicBool>>,
}

impl Controls {
    pub fn install(
        window: &Window,
        width: u16,
        height: u16,
        input_enabled: bool,
        items: MenuItems,
        clipboard: Option<Arc<AtomicBool>>,
        desktops: Option<Arc<VirtualDesktops>>,
    ) -> io::Result<Self> {
        let MenuItems {
            updates,
            file_mode,
            video_delay,
            agent,
        } = items;
        let hwnd = HWND(window.get_window_handle());
        let mut state = Box::new(State {
            width,
            height,
            original: false,
            topmost: false,
            pan: [0; 2],
            viewport: None,
            original_pixels: None,
            gpu_paint: false,
            needs_paint: false,
            keys: HashMap::new(),
            buttons: 0,
            last_position: (0, 0),
            scroll_delta: [0; 2],
            pending: Vec::new(),
            input_enabled,
            command: None,
            label: None,
            clipboard,
            desktops,
            file_mode: file_mode.then_some(false),
            video_delay,
            agent,
            popup: None,
            copy_held: false,
            paste_held: false,
            dragged_out: false,
            holding: false,
            fonts: None,
            tooltip: Tooltip::new(hwnd),
            tip_shown: None,
            tip_pending: None,
            last_placement: None,
        });
        let menu = unsafe { CreateMenu() }.map_err(io::Error::other)?;
        let setup = (|| -> windows::core::Result<()> {
            let mut items: Vec<usize> = (1..=COMMANDS.len()).filter(|_| input_enabled).collect();
            if shows_desktops(input_enabled, state.desktops.as_deref()) {
                items.push(VIRTUAL_DESKTOP_COMMAND);
            }
            items.extend([REFRESH_COMMAND, ORIGINAL_COMMAND, TOPMOST_COMMAND]);
            if state.clipboard.is_some() {
                items.push(CLIPBOARD_COMMAND);
            }
            if state.file_mode.is_some() {
                items.push(FILE_MODE_COMMAND);
            }
            if state.video_delay.is_some() {
                items.push(VIDEO_DELAY_COMMAND);
            }
            if state.agent.is_some() {
                items.push(AGENT_COMMAND);
            }
            if updates {
                items.push(UPDATE_COMMAND);
            }
            items.extend([STATUS_COMMAND, FILE_COMMAND, ABOUT_COMMAND]);
            for id in items {
                unsafe { AppendMenuW(menu, MF_OWNERDRAW, id, owner_drawn(id))? };
            }
            Ok(())
        })();
        if let Err(error) = setup {
            let _ = unsafe { DestroyMenu(menu) };
            return Err(io::Error::other(error));
        }
        if !unsafe {
            SetWindowSubclass(
                hwnd,
                Some(callback),
                SUBCLASS_ID,
                (&raw mut *state) as usize,
            )
        }
        .as_bool()
        {
            let _ = unsafe { DestroyMenu(menu) };
            return Err(io::Error::other(
                "could not attach the viewer input handler",
            ));
        }
        // 項目の幅は SetMenu のときに WM_MEASUREITEM で測られるので、受け取るサブクラスの後で付ける。
        if let Err(error) = unsafe { SetMenu(hwnd, Some(menu)) } {
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(callback), SUBCLASS_ID) };
            let _ = unsafe { DestroyMenu(menu) };
            return Err(io::Error::other(error));
        }
        *hook_state() = Some(HookState {
            hwnd: hwnd.0 as isize,
            enabled: unsafe { GetKeyState(i32::from(VK_SCROLL.0)) } & 1 != 0,
            scroll_held: false,
            swallowed: HashSet::new(),
        });
        let hook = if input_enabled {
            KeyboardHook::start().map(Some)
        } else {
            Ok(None)
        };
        let hook = match hook {
            Ok(hook) => hook,
            Err(error) => {
                *hook_state() = None;
                let _ = unsafe { RemoveWindowSubclass(hwnd, Some(callback), SUBCLASS_ID) };
                let _ = unsafe { SetMenu(hwnd, None) };
                let _ = unsafe { DestroyMenu(menu) };
                return Err(error);
            }
        };
        // ビューアのウィンドウから IME を外す。手元で日本語入力が始まらず、
        // キーがそのまま接続先へ届き、接続先の IME で変換できる (UltraVNC と同じ)。
        let ime = if input_enabled {
            unsafe { ImmAssociateContext(hwnd, HIMC::default()) }
        } else {
            HIMC::default()
        };
        let _ = unsafe { DrawMenuBar(hwnd) };
        Ok(Self {
            hwnd,
            menu,
            hook,
            ime,
            state,
            notices: Vec::new(),
        })
    }

    /// サーバーから届いた仮想デスクトップの一覧を反映し、項目を出し入れする。
    pub fn set_virtual_desktops(&mut self, desktops: Option<Arc<VirtualDesktops>>) {
        let same = match (&self.state.desktops, &desktops) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new) || old == new,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        let shown = shows_desktops(self.state.input_enabled, self.state.desktops.as_deref());
        self.state.desktops = desktops;
        let show = shows_desktops(self.state.input_enabled, self.state.desktops.as_deref());
        if shown == show {
            return;
        }
        self.state.hide_tip(self.hwnd);
        unsafe {
            if show {
                // キー操作の項目の後ろに入れる。
                let _ = InsertMenuW(
                    self.menu,
                    COMMANDS.len() as u32,
                    MF_BYPOSITION | MF_OWNERDRAW,
                    VIRTUAL_DESKTOP_COMMAND,
                    owner_drawn(VIRTUAL_DESKTOP_COMMAND),
                );
            } else {
                let _ = DeleteMenu(self.menu, VIRTUAL_DESKTOP_COMMAND as u32, MF_BYCOMMAND);
            }
            let _ = DrawMenuBar(self.hwnd);
        }
    }

    /// 前の接続の原寸表示と「最前面に固定」に戻す。
    pub fn restore_view(&mut self, original: bool, topmost: bool) {
        self.state.original = original;
        if topmost != self.state.topmost {
            self.state.toggle_topmost(self.hwnd);
        }
    }

    pub fn original(&self) -> bool {
        self.state.original
    }

    pub fn topmost(&self) -> bool {
        self.state.topmost
    }

    /// ウィンドウの位置。閉じた後は、閉じる直前の位置。
    pub fn placement(&self) -> Option<Placement> {
        placement(self.hwnd).or(self.state.last_placement)
    }

    pub fn take_command(&mut self) -> Option<Command> {
        self.state.command.take()
    }

    pub fn set_gpu_paint(&mut self, enabled: bool) {
        self.state.gpu_paint = enabled;
    }

    pub fn take_paint_request(&mut self) -> bool {
        std::mem::take(&mut self.state.needs_paint)
    }

    pub fn update_viewport(
        &mut self,
        pixels: &Arc<Vec<u32>>,
    ) -> io::Result<Option<OriginalViewport>> {
        self.state.update_original_label(self.hwnd);
        if !self.state.original && self.state.viewport.is_none() {
            return Ok(None);
        }
        let hwnd = self.hwnd;
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return Ok(None);
        }
        let remote = [
            usize::from(self.state.width),
            usize::from(self.state.height),
        ];
        let mut client = RECT::default();
        unsafe { GetClientRect(hwnd, &mut client) }.map_err(io::Error::other)?;
        let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
        let shown = [style & WS_HSCROLL.0 != 0, style & WS_VSCROLL.0 != 0];
        let mut bars = [false; 2];
        if self.state.original {
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            let bar_width = unsafe { GetSystemMetricsForDpi(SM_CXVSCROLL, dpi) };
            let bar_height = unsafe { GetSystemMetricsForDpi(SM_CYHSCROLL, dpi) };
            let full_width = client.right + if shown[1] { bar_width } else { 0 };
            let full_height = client.bottom + if shown[0] { bar_height } else { 0 };
            let [width, height] = remote.map(|length| length as i32);
            bars[0] = width > full_width || height > full_height && width > full_width - bar_width;
            bars[1] =
                height > full_height || width > full_width && height > full_height - bar_height;
        }
        let axes = [SB_HORZ, SB_VERT];
        for i in 0..2 {
            if shown[i] != bars[i] {
                unsafe { ShowScrollBar(hwnd, axes[i], bars[i]) }.map_err(io::Error::other)?;
            }
        }
        if shown != bars {
            unsafe { GetClientRect(hwnd, &mut client) }.map_err(io::Error::other)?;
        }
        let viewport = (self.state.original && client.right > 0 && client.bottom > 0).then(|| {
            OriginalViewport::new(
                [client.right as usize, client.bottom as usize],
                remote,
                self.state.pan,
            )
        });
        if let Some(viewport) = viewport {
            self.state.pan = viewport.pan;
            if self.state.viewport != Some(viewport) || shown != bars {
                for i in 0..2 {
                    if bars[i] {
                        let info = SCROLLINFO {
                            cbSize: size_of::<SCROLLINFO>() as u32,
                            fMask: SIF_RANGE | SIF_PAGE | SIF_POS | SIF_DISABLENOSCROLL,
                            nMax: remote[i] as i32 - 1,
                            nPage: viewport.visible[i] as u32,
                            nPos: viewport.pan[i] as i32,
                            ..Default::default()
                        };
                        unsafe { SetScrollInfo(hwnd, axes[i], &info, true) };
                    }
                }
            }
        }
        self.state.original_pixels = viewport
            .filter(|_| !self.state.gpu_paint)
            .map(|_| Arc::clone(pixels));
        self.state.viewport = viewport;
        Ok(viewport)
    }

    /// ウィンドウ全体 (枠とメニューを含む) を描き直す。
    pub fn repaint(&self) {
        unsafe {
            let _ = DrawMenuBar(self.hwnd);
            let _ = RedrawWindow(
                Some(self.hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
        }
    }

    /// 知らせを出す。閉じるのを待たず、その間も画面の表示を続ける。
    pub fn show_info(&mut self, title: &str, message: &str) {
        let title: Vec<_> = title.encode_utf16().chain(Some(0)).collect();
        let message: Vec<_> = message.encode_utf16().chain(Some(0)).collect();
        self.notices.retain(|notice| !notice.is_finished());
        let shown = DialogTask::spawn(self.hwnd, move |owner| unsafe {
            MessageBoxW(
                Some(owner),
                PCWSTR(message.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONINFORMATION,
            );
        });
        match shown {
            Ok(notice) => self.notices.push(notice),
            Err(error) => crate::log_error!("Viewer dialog: {error}"),
        }
    }

    /// ダイアログを別のスレッドで出す。結果は [`DialogTask::join`] で受け取る。
    /// ダイアログはビューアーを所有者にして、開いている間ビューアーを無効にすること。
    pub fn dialog<T: Send + 'static>(
        &self,
        show: impl FnOnce(HWND) -> T + Send + 'static,
    ) -> io::Result<DialogTask<T>> {
        DialogTask::spawn(self.hwnd, show)
    }

    /// 転送するファイルを選ぶ。
    pub fn choose_transfer(
        &self,
        peer: Arc<crate::transfer::FilePeer>,
        warning: super::SizeWarning,
        folders: Arc<Mutex<super::TransferFolders>>,
    ) -> io::Result<DialogTask<io::Result<Option<super::Transfer>>>> {
        self.dialog(move |owner| super::file_dialog::choose(owner, &peer, warning, &folders))
    }

    /// ファイル転送モードがオンか。
    pub fn file_mode(&self) -> bool {
        self.state.file_mode == Some(true)
    }

    pub fn set_file_mode(&mut self, on: bool) {
        if self.state.file_mode.is_some() {
            self.state.file_mode = Some(on);
            unsafe {
                DragAcceptFiles(self.hwnd, on);
                let _ = DrawMenuBar(self.hwnd);
            }
        }
    }

    /// 接続先へ Ctrl+V を送る (サーバーのクリップボードにファイルを入れた後)。
    pub fn send_paste(&mut self) {
        self.state.send_chord(&[CONTROL, u32::from(b'v')]);
    }

    /// 接続先の `position` をクリックする (ファイルを落とした場所を選ぶ)。
    pub fn click(&mut self, (x, y): (u16, u16)) {
        self.state.release();
        let position = (
            x.min(self.state.width.saturating_sub(1)),
            y.min(self.state.height.saturating_sub(1)),
        );
        self.state.last_position = position;
        for buttons in [0, 1, 0] {
            self.state.pointer(buttons);
        }
    }

    pub fn confirm_update(&self) -> io::Result<DialogTask<bool>> {
        self.dialog(|owner| unsafe {
            MessageBoxW(
                Some(owner),
                w!(
                    "署名付きのクライアントでサーバーを更新します。接続は一時切断されます。続けますか？"
                ),
                w!("サーバ更新"),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            ) == IDYES
        })
    }

    pub fn show_update_result(&self, result: &io::Result<()>) {
        let (message, flags) = match result {
            Ok(()) => (
                "サーバーが更新を受け付けました。待受再開後に再接続してください。".to_owned(),
                MB_ICONINFORMATION,
            ),
            Err(error) => (format!("更新できませんでした。\n{error}"), MB_ICONERROR),
        };
        let wide: Vec<_> = message.encode_utf16().chain(Some(0)).collect();
        unsafe {
            MessageBoxW(
                Some(self.hwnd),
                PCWSTR(wide.as_ptr()),
                w!("サーバ更新"),
                MB_OK | flags,
            );
        }
    }

    pub fn flush(&mut self, remote: &InputSender) -> io::Result<()> {
        for event in self.state.pending.drain(..) {
            remote.send(event)?;
        }
        Ok(())
    }

    pub fn resize(&mut self, remote: &InputSender, width: u16, height: u16) {
        self.release(remote);
        self.state.width = width;
        self.state.height = height;
        self.state.last_position = (0, 0);
    }

    /// 止めていた接続先の左ボタンの操作を、手元の状態に合わせる。
    pub fn end_drag_hold(&mut self) {
        if std::mem::take(&mut self.state.holding) {
            self.state.pointer(self.state.buttons);
        }
    }

    /// 接続先でのドラッグを手元に引き継ぐため、接続先の左ボタンを離す。
    pub fn take_over_drag(&mut self) {
        self.state.buttons = 0;
        self.end_drag_hold();
    }

    pub fn release(&mut self, remote: &InputSender) {
        self.end_drag_hold();
        self.state.release();
        let _ = self.flush(remote);
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        // 開いたままの知らせとメニューを、ビューアーより先に閉じる。
        self.notices.clear();
        self.state.popup = None;
        self.hook = None;
        *hook_state() = None;
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                if !self.ime.is_invalid() {
                    ImmAssociateContext(self.hwnd, self.ime);
                }
                let _ = RemoveWindowSubclass(self.hwnd, Some(callback), SUBCLASS_ID);
                let _ = SetMenu(self.hwnd, None);
            }
            let _ = DestroyMenu(self.menu);
        }
    }
}

impl State {
    fn key(&mut self, vk: VIRTUAL_KEY, scan: u32, extended: bool, down: bool) {
        if self.file_mode == Some(true) && self.file_mode_key(vk, down) {
            return;
        }
        if is_ime_key(vk) {
            // IME キーは切り替えるだけなので、押したときに離すところまで送る。半角/全角キーは
            // 離したときの仮想キーが押したときと違うことがあり、対応付けると離し損ねる。
            if down && let Some(keysym) = viewer_keysym(vk, scan, extended) {
                self.pending.push(Input::Key { keysym, down: true });
                self.pending.push(Input::Key {
                    keysym,
                    down: false,
                });
            }
            return;
        }
        let id = (vk.0, scan, extended);
        if down {
            let keysym = if let Some(&keysym) = self.keys.get(&id) {
                Some(keysym)
            } else {
                viewer_keysym(vk, scan, extended)
            };
            if let Some(keysym) = keysym {
                self.keys.insert(id, keysym);
                self.pending.push(Input::Key { keysym, down: true });
            }
        } else if let Some(keysym) = self.keys.remove(&id) {
            self.pending.push(Input::Key {
                keysym,
                down: false,
            });
        }
    }

    /// ファイル転送モードの Ctrl+C / Ctrl+X / Ctrl+V。キーを送らずに済ませたら true。
    fn file_mode_key(&mut self, vk: VIRTUAL_KEY, down: bool) -> bool {
        let control = unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0
            && unsafe { GetKeyState(i32::from(VK_MENU.0)) } >= 0;
        match vk.0 {
            0x43 | 0x58 => {
                // コピーは接続先で行う。キーはそのまま送り、届いた後にクリップボードを調べる。
                if down && control && !self.copy_held {
                    self.command = Some(Command::CopyFiles);
                }
                self.copy_held = down;
                false
            }
            0x56 if down && control && super::clipboard::clipboard_has_files() => {
                // 手元のファイルを送ってから、接続先へ Ctrl+V を送る。
                if !self.paste_held {
                    self.command = Some(Command::PasteFiles);
                }
                self.paste_held = true;
                true
            }
            0x56 if !down && std::mem::take(&mut self.paste_held) => true,
            _ => false,
        }
    }

    fn pointer(&mut self, buttons: u8) {
        let (x, y) = self.last_position;
        let buttons = buttons | u8::from(self.holding);
        self.pending.push(Input::Pointer { x, y, buttons });
    }

    fn move_pointer(&mut self, window: HWND, point: POINT, clamp: bool) -> bool {
        if let Some(viewport) = self.viewport {
            if let Some(position) = viewport.remote_point(point, clamp) {
                self.last_position = position;
                return true;
            }
            return false;
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(window, &mut client) }.is_err() {
            return false;
        }
        let scale = (f64::from(client.right) / f64::from(self.width))
            .min(f64::from(client.bottom) / f64::from(self.height));
        if scale <= 0.0 {
            return false;
        }
        let x = (f64::from(point.x)
            - (f64::from(client.right) - f64::from(self.width) * scale) / 2.0)
            / scale;
        let y = (f64::from(point.y)
            - (f64::from(client.bottom) - f64::from(self.height) * scale) / 2.0)
            / scale;
        if !clamp
            && (x < 0.0 || y < 0.0 || x >= f64::from(self.width) || y >= f64::from(self.height))
        {
            return false;
        }
        self.last_position = (
            x.clamp(0.0, f64::from(self.width - 1)) as u16,
            y.clamp(0.0, f64::from(self.height - 1)) as u16,
        );
        true
    }

    fn scroll(&mut self, hwnd: HWND, axis: usize, wparam: WPARAM) -> Option<SCROLLINFO> {
        let mut viewport = self.viewport?;
        let page = viewport.visible[axis] as i32;
        let limit = (viewport.remote[axis] - viewport.visible[axis]) as i32;
        let position = self.pan[axis] as i32;
        let next = match SCROLLBAR_COMMAND(i32::from(wparam.0 as u16)) {
            SB_LINEUP => position - 32,
            SB_LINEDOWN => position + 32,
            SB_PAGEUP => position - page,
            SB_PAGEDOWN => position + page,
            SB_TOP => 0,
            SB_BOTTOM => limit,
            SB_THUMBPOSITION => i32::from((wparam.0 >> 16) as u16),
            SB_THUMBTRACK => {
                let mut info = SCROLLINFO {
                    cbSize: size_of::<SCROLLINFO>() as u32,
                    fMask: SIF_TRACKPOS,
                    ..Default::default()
                };
                unsafe { GetScrollInfo(hwnd, [SB_HORZ, SB_VERT][axis], &mut info) }.ok()?;
                info.nTrackPos
            }
            _ => return None,
        };
        let next = next.clamp(0, limit);
        if next == position {
            return None;
        }
        self.pan[axis] = next as usize;
        viewport.pan = self.pan;
        self.viewport = Some(viewport);
        Some(SCROLLINFO {
            cbSize: size_of::<SCROLLINFO>() as u32,
            fMask: SIF_POS,
            nPos: next,
            ..Default::default()
        })
    }

    /// 原寸 (接続先の1ピクセルを手元の1ピクセル) に対する表示倍率。
    fn display_percent(&self, hwnd: HWND) -> Option<u32> {
        if self.original {
            return Some(100);
        }
        let mut client = RECT::default();
        unsafe { GetClientRect(hwnd, &mut client) }.ok()?;
        let percent = scale_percent([client.right, client.bottom], [self.width, self.height])?;
        Some(percent)
    }

    fn update_original_label(&mut self, hwnd: HWND) {
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return;
        }
        let Some(percent) = self.display_percent(hwnd) else {
            return;
        };
        let label = (self.original, percent);
        if self.label == Some(label) {
            return;
        }
        self.label = Some(label);
        let _ = unsafe { DrawMenuBar(hwnd) };
    }

    fn toggle_topmost(&mut self, hwnd: HWND) {
        let order = if self.topmost {
            HWND_NOTOPMOST
        } else {
            HWND_TOPMOST
        };
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        if unsafe { SetWindowPos(hwnd, Some(order), 0, 0, 0, 0, flags) }.is_ok() {
            self.topmost = !self.topmost;
            let _ = unsafe { DrawMenuBar(hwnd) };
        }
    }

    /// メニューバーの項目のアイコン、添える文字、見た目。
    fn item_look(&self, id: usize) -> Option<(char, Option<String>, Look)> {
        let toggle = |on: bool| if on { Look::On } else { Look::Off };
        Some(match id {
            1..=5 => (COMMANDS[id - 1].0, None, Look::Normal),
            VIRTUAL_DESKTOP_COMMAND => ('\u{E7C4}', None, Look::Normal),
            REFRESH_COMMAND => ('\u{E72C}', None, Look::Normal),
            ORIGINAL_COMMAND => (
                '\u{E8A3}',
                self.label.map(|(_, percent)| format!("{percent}%")),
                toggle(self.original),
            ),
            TOPMOST_COMMAND => (
                if self.topmost { '\u{E840}' } else { '\u{E718}' },
                None,
                toggle(self.topmost),
            ),
            CLIPBOARD_COMMAND => (
                '\u{E77F}',
                None,
                toggle(self.clipboard.as_ref()?.load(Ordering::Relaxed)),
            ),
            FILE_MODE_COMMAND => ('\u{E8C8}', None, toggle(self.file_mode?)),
            VIDEO_DELAY_COMMAND => (
                '\u{E916}',
                None,
                toggle(self.video_delay.as_ref()?.choice() != DelayChoice::Off),
            ),
            AGENT_COMMAND => (
                '\u{E99A}',
                None,
                toggle(self.agent.as_ref()?.load(Ordering::Relaxed)),
            ),
            UPDATE_COMMAND => ('\u{E777}', None, Look::Normal),
            STATUS_COMMAND => ('\u{E9D9}', None, Look::Normal),
            FILE_COMMAND => ('\u{E8B7}', None, Look::Normal),
            ABOUT_COMMAND => ('\u{E946}', None, Look::Normal),
            _ => return None,
        })
    }

    /// マウスを乗せた項目の説明。
    fn tip_text(&self, id: usize) -> Option<String> {
        let on_off = |on: bool| if on { "On" } else { "Off" };
        Some(match id {
            1..=5 => COMMANDS[id - 1].1.to_owned(),
            VIRTUAL_DESKTOP_COMMAND => match self.desktops.as_deref() {
                Some(list) => match list.current.and_then(|index| list.names.get(index)) {
                    Some(name) => format!("仮想デスクトップの切り替え (現在: {name})"),
                    None => "仮想デスクトップの切り替え".to_owned(),
                },
                None => "仮想デスクトップの切り替え (Ctrl+Win+←/→)".to_owned(),
            },
            REFRESH_COMMAND => "再表示 (画面全体を取り直す)".to_owned(),
            ORIGINAL_COMMAND => format!(
                "原寸表示 {}{}",
                on_off(self.original),
                self.label
                    .map(|(_, percent)| format!(" (表示倍率 {percent}%)"))
                    .unwrap_or_default()
            ),
            TOPMOST_COMMAND => format!(
                "最前面に固定 {} (ほかのウィンドウより常に手前に表示)",
                on_off(self.topmost)
            ),
            CLIPBOARD_COMMAND => format!(
                "クリップボード共有 {}",
                on_off(self.clipboard.as_ref()?.load(Ordering::Relaxed))
            ),
            FILE_MODE_COMMAND => format!(
                "ファイル転送モード {} (Ctrl+C / Ctrl+V でファイルを接続先とやり取り)",
                on_off(self.file_mode?)
            ),
            VIDEO_DELAY_COMMAND => {
                let delay = self.video_delay.as_ref()?;
                let text = match delay.choice() {
                    DelayChoice::Off => {
                        return Some("映像遅延 Off (音声に合わせて映像を遅らせる)".to_owned());
                    }
                    DelayChoice::Auto(bluetooth) => format!(
                        "映像遅延 {} (いま約 {} ms)",
                        bluetooth.label(),
                        delay.effective_ms()
                    ),
                    DelayChoice::Fixed(ms) => format!("映像遅延 {ms} ms"),
                };
                match (delay.media_only(), delay.waiting()) {
                    (false, _) => text,
                    (true, false) => format!("{text}・再生中のみ"),
                    (true, true) => format!("{text}・再生中のみ (再生していないため遅延なし)"),
                }
            }
            AGENT_COMMAND => format!(
                "AI 操作 {} (Claude や Codex などから MCP でこの接続を操作)",
                on_off(self.agent.as_ref()?.load(Ordering::Relaxed))
            ),
            UPDATE_COMMAND => "サーバ更新 (このクライアントの版をサーバーへ送る)".to_owned(),
            STATUS_COMMAND => "接続状態 (Status)".to_owned(),
            FILE_COMMAND => "ファイル転送 (File)".to_owned(),
            ABOUT_COMMAND => "バージョン情報 (About)".to_owned(),
            _ => return None,
        })
    }

    fn fonts(&mut self, hwnd: HWND) -> &Fonts {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        if self.fonts.as_ref().is_none_or(|fonts| fonts.dpi() != dpi) {
            self.fonts = Some(Fonts::new(dpi));
        }
        self.fonts.as_ref().unwrap()
    }

    /// メニューバー上のマウスの位置 (画面座標) に合わせて説明を出し入れする。
    fn hover(&mut self, hwnd: HWND, at: POINT) {
        let menu = unsafe { GetMenu(hwnd) };
        let index = unsafe { MenuItemFromPoint(Some(hwnd), menu, at) };
        let id = (index >= 0)
            .then(|| unsafe { GetMenuItemID(menu, index) } as usize)
            .filter(|&id| self.tip_text(id).is_some());
        let Some(id) = id else {
            self.hide_tip(hwnd);
            return;
        };
        if self.tip_shown == Some(id) || self.tip_pending == Some(id) {
            return;
        }
        if self.tip_shown.is_some() {
            // 説明を出している間は、隣の項目へ移ったらすぐ切り替える。
            self.show_tip(hwnd, id);
        } else {
            self.tip_pending = Some(id);
            unsafe { SetTimer(Some(hwnd), TIP_TIMER, TIP_DELAY_MS, None) };
        }
    }

    fn show_tip(&mut self, hwnd: HWND, id: usize) {
        self.tip_pending = None;
        let _ = unsafe { KillTimer(Some(hwnd), TIP_TIMER) };
        let Some(text) = self.tip_text(id) else {
            return;
        };
        let Some(rect) = menu_item_rect(hwnd, id) else {
            return;
        };
        if let Some(tooltip) = &mut self.tooltip {
            tooltip.show(rect, &text);
            self.tip_shown = Some(id);
        }
    }

    fn hide_tip(&mut self, hwnd: HWND) {
        if self.tip_pending.take().is_some() {
            let _ = unsafe { KillTimer(Some(hwnd), TIP_TIMER) };
        }
        if self.tip_shown.take().is_some()
            && let Some(tooltip) = &mut self.tooltip
        {
            tooltip.hide();
        }
    }

    /// 仮想デスクトップの一覧とキー操作を、メニューバーの項目の下に出す。
    fn choose_desktop(&mut self, hwnd: HWND) {
        let current = self.desktops.as_ref().and_then(|list| list.current);
        let mut items = Vec::new();
        if let Some(list) = self.desktops.as_deref() {
            for (index, name) in list.names.iter().enumerate() {
                items.push(PopupItem::Item {
                    id: DESKTOP_ITEMS + index,
                    text: format!("{}  {name}", index + 1),
                    checked: current == Some(index),
                    enabled: current.is_some(),
                });
            }
            items.push(PopupItem::Separator);
        }
        for (id, text) in [
            (PREVIOUS_DESKTOP, "前のデスクトップ\tCtrl+Win+←"),
            (NEXT_DESKTOP, "次のデスクトップ\tCtrl+Win+→"),
            (TASK_VIEW, "タスク ビュー\tWin+Tab"),
        ] {
            items.push(PopupItem::Item {
                id,
                text: text.to_owned(),
                checked: false,
                enabled: true,
            });
        }
        self.open_popup(hwnd, VIRTUAL_DESKTOP_COMMAND, items);
    }

    /// 映像遅延の選択肢を、メニューバーの項目の下に出す。
    fn choose_video_delay(&mut self, hwnd: HWND) {
        let Some(delay) = self.video_delay.clone() else {
            return;
        };
        let choice = delay.choice();
        let mut fixed = DELAY_CHOICES.to_vec();
        // 設定で選択肢にない量を指定していれば、それも並べる。
        if let DelayChoice::Fixed(ms) = choice
            && !fixed.contains(&ms)
        {
            fixed.push(ms);
            fixed.sort_unstable();
        }
        let item = |id, text, checked| PopupItem::Item {
            id,
            text,
            checked,
            enabled: true,
        };
        let mut items = vec![item(
            DELAY_OFF,
            "オフ".to_owned(),
            choice == DelayChoice::Off,
        )];
        for (index, bluetooth) in Bluetooth::ALL.into_iter().enumerate() {
            let selected = choice == DelayChoice::Auto(bluetooth);
            let detail = if selected {
                format!("いま約 {} ms", delay.effective_ms())
            } else if bluetooth == Bluetooth::None {
                "音声のバッファに合わせる".to_owned()
            } else {
                format!("+{} ms", bluetooth.offset_ms())
            };
            items.push(item(
                DELAY_AUTO + index,
                format!("{} ({detail})", bluetooth.label()),
                selected,
            ));
        }
        items.push(PopupItem::Separator);
        items.extend(fixed.into_iter().map(|ms| {
            item(
                DELAY_FIXED + ms as usize,
                format!("{ms} ms"),
                choice == DelayChoice::Fixed(ms),
            )
        }));
        items.push(PopupItem::Separator);
        items.push(item(
            DELAY_MEDIA_ONLY,
            "再生中のみ (接続先で動画や音楽を再生している間だけ遅らせる)".to_owned(),
            delay.media_only(),
        ));
        self.open_popup(hwnd, VIDEO_DELAY_COMMAND, items);
    }

    /// メニューバーの項目 `anchor` の下にメニューを出す。表示ループを止めないよう別の
    /// スレッドで出し、選ばれた項目は [`POPUP_CHOSEN`] で受け取る。
    fn open_popup(&mut self, hwnd: HWND, anchor: usize, items: Vec<PopupItem>) {
        if self
            .popup
            .as_ref()
            .is_some_and(|popup| !popup.is_finished())
        {
            return;
        }
        let Some(rect) = menu_item_rect(hwnd, anchor) else {
            return;
        };
        let at = POINT {
            x: rect.left,
            y: rect.bottom,
        };
        self.popup = popup_menu(hwnd, at, items, POPUP_CHOSEN)
            .inspect_err(|error| crate::log_error!("Viewer menu: {error}"))
            .ok();
    }

    /// ポップアップメニューで選ばれた項目を行う。
    fn popup_chosen(&mut self, hwnd: HWND, id: usize) {
        match id {
            PREVIOUS_DESKTOP => self.send_chord(&[CONTROL, WIN, LEFT]),
            NEXT_DESKTOP => self.send_chord(&[CONTROL, WIN, RIGHT]),
            TASK_VIEW => self.send_chord(&[WIN, TAB]),
            DELAY_OFF => self.set_video_delay(hwnd, DelayChoice::Off),
            DELAY_MEDIA_ONLY => {
                if let Some(delay) = &self.video_delay {
                    delay.set_media_only(!delay.media_only());
                }
            }
            id if (DELAY_AUTO..DELAY_AUTO + Bluetooth::ALL.len()).contains(&id) => {
                self.set_video_delay(hwnd, DelayChoice::Auto(Bluetooth::ALL[id - DELAY_AUTO]))
            }
            id if id > DELAY_FIXED => {
                self.set_video_delay(hwnd, DelayChoice::Fixed((id - DELAY_FIXED) as u32))
            }
            id if id >= DESKTOP_ITEMS => {
                let current = self.desktops.as_ref().and_then(|list| list.current);
                if let Some(from) = current {
                    self.release();
                    self.pending
                        .extend(desktop_switch_keys(from, id - DESKTOP_ITEMS));
                }
            }
            _ => (),
        }
    }

    fn set_video_delay(&mut self, hwnd: HWND, choice: DelayChoice) {
        if let Some(delay) = &self.video_delay {
            delay.set_choice(choice);
            let _ = unsafe { DrawMenuBar(hwnd) };
        }
    }

    fn release(&mut self) {
        for (_, keysym) in self.keys.drain() {
            self.pending.push(Input::Key {
                keysym,
                down: false,
            });
        }
        if self.buttons != 0 {
            self.buttons = 0;
            self.pointer(0);
        }
        self.scroll_delta = [0; 2];
    }

    fn send_chord(&mut self, keys: &[u32]) {
        self.release();
        self.pending
            .extend(keys.iter().map(|&keysym| Input::Key { keysym, down: true }));
        self.pending
            .extend(keys.iter().rev().map(|&keysym| Input::Key {
                keysym,
                down: false,
            }));
    }
}

/// メニューバーの項目の位置 (画面座標)。
fn menu_item_rect(hwnd: HWND, id: usize) -> Option<RECT> {
    let menu = unsafe { GetMenu(hwnd) };
    let count = unsafe { GetMenuItemCount(Some(menu)) };
    let index = (0..count).find(|&index| unsafe { GetMenuItemID(menu, index) } as usize == id)?;
    let mut rect = RECT::default();
    unsafe { GetMenuItemRect(Some(hwnd), menu, index as u32, &mut rect) }.ok()?;
    Some(rect)
}

/// クライアント座標の `point` が、枠を含むウィンドウの外か。
fn outside_window(hwnd: HWND, mut point: POINT) -> bool {
    let mut window = RECT::default();
    unsafe {
        ClientToScreen(hwnd, &mut point).as_bool()
            && GetWindowRect(hwnd, &mut window).is_ok()
            && !PtInRect(&window, point).as_bool()
    }
}

fn point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam.0 as i16 as i32,
        y: (lparam.0 >> 16) as i16 as i32,
    }
}

unsafe extern "system" fn callback(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    reference: usize,
) -> LRESULT {
    // Windows invokes this on the viewer's UI thread. The subclass is removed before State is freed.
    let state = unsafe { &mut *(reference as *mut State) };
    match message {
        // この後ウィンドウが破棄され、位置を調べられなくなる。
        WM_CLOSE => state.last_placement = placement(hwnd),
        WM_MEASUREITEM => {
            // Menus send the item through lparam and 0 in wparam.
            let item = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
            if wparam.0 == 0 && item.CtlType == ODT_MENU && state.item_look(item.itemData).is_some()
            {
                let labeled = item.itemData == ORIGINAL_COMMAND;
                let fonts = state.fonts(hwnd);
                item.itemWidth = menu_bar::measure(hwnd, fonts, labeled);
                item.itemHeight =
                    unsafe { GetSystemMetricsForDpi(SM_CYMENU, GetDpiForWindow(hwnd).max(96)) }
                        as u32;
                return LRESULT(1);
            }
        }
        WM_DRAWITEM => {
            let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
            if wparam.0 == 0
                && item.CtlType == ODT_MENU
                && let Some((glyph, label, look)) = state.item_look(item.itemData)
            {
                let fonts = state.fonts(hwnd);
                menu_bar::draw(item, fonts, glyph, label.as_deref(), look);
                return LRESULT(1);
            }
        }
        WM_NCMOUSEMOVE => {
            if wparam.0 == HTMENU as usize {
                state.hover(hwnd, point(lparam));
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = unsafe { TrackMouseEvent(&mut track) };
            } else {
                state.hide_tip(hwnd);
            }
        }
        WM_DROPFILES => {
            let drop = HDROP(wparam.0 as *mut _);
            let mut position = POINT::default();
            let inside = unsafe { DragQueryPoint(drop, &mut position) }.as_bool()
                && state.move_pointer(hwnd, position, false);
            let files = super::clipboard::dropped_files(drop);
            unsafe { DragFinish(drop) };
            if inside && state.file_mode == Some(true) && !files.is_empty() {
                state.command = Some(Command::DropFiles(files, state.last_position));
            }
            return LRESULT(0);
        }
        POPUP_CHOSEN => {
            state.popup_chosen(hwnd, wparam.0);
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIP_TIMER => {
            if let Some(id) = state.tip_pending {
                state.show_tip(hwnd, id);
            }
            return LRESULT(0);
        }
        WM_NCMOUSELEAVE | WM_MOUSEMOVE | WM_NCLBUTTONDOWN | WM_ENTERMENULOOP | WM_KILLFOCUS => {
            state.hide_tip(hwnd);
        }
        _ => (),
    }
    if message == WM_PAINT {
        if state.gpu_paint {
            let mut paint = PAINTSTRUCT::default();
            unsafe {
                BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
            }
            state.needs_paint = true;
            return LRESULT(0);
        }
        if let Some((viewport, pixels)) = state.viewport.zip(state.original_pixels.clone()) {
            viewport.paint(hwnd, &pixels);
            return LRESULT(0);
        }
    } else if message == WM_ERASEBKGND && (state.gpu_paint || state.viewport.is_some()) {
        // WM_PAINT draws every pixel, so erasing first would only cause flicker.
        return LRESULT(1);
    } else if message == WM_KILLFOCUS || message == WM_ENTERMENULOOP {
        state.release();
    } else if matches!(message, WM_HSCROLL | WM_VSCROLL) && lparam.0 == 0 {
        let axis = usize::from(message == WM_VSCROLL);
        if let Some(info) = state.scroll(hwnd, axis, wparam) {
            unsafe {
                SetScrollInfo(hwnd, [SB_HORZ, SB_VERT][axis], &info, true);
                let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_UPDATENOW);
            }
        }
        return LRESULT(0);
    } else if message == WM_COMMAND {
        if wparam.0 & 0xffff == ORIGINAL_COMMAND {
            state.original = !state.original;
            state.pan = [0; 2];
            state.update_original_label(hwnd);
            return LRESULT(0);
        }
        if wparam.0 & 0xffff == TOPMOST_COMMAND {
            state.toggle_topmost(hwnd);
            return LRESULT(0);
        }
        if wparam.0 & 0xffff == CLIPBOARD_COMMAND
            && let Some(sharing) = &state.clipboard
        {
            sharing.fetch_xor(true, Ordering::Relaxed);
            let _ = unsafe { DrawMenuBar(hwnd) };
            return LRESULT(0);
        }
        if wparam.0 & 0xffff == AGENT_COMMAND
            && let Some(agent) = &state.agent
        {
            agent.fetch_xor(true, Ordering::Relaxed);
            let _ = unsafe { DrawMenuBar(hwnd) };
            return LRESULT(0);
        }
        if wparam.0 & 0xffff == VIRTUAL_DESKTOP_COMMAND {
            state.choose_desktop(hwnd);
            return LRESULT(0);
        }
        if wparam.0 & 0xffff == VIDEO_DELAY_COMMAND {
            state.choose_video_delay(hwnd);
            return LRESULT(0);
        }
        if let Some(command) = match wparam.0 & 0xffff {
            UPDATE_COMMAND => Some(Command::Update),
            STATUS_COMMAND => Some(Command::Status),
            FILE_COMMAND => Some(Command::File),
            ABOUT_COMMAND => Some(Command::About),
            REFRESH_COMMAND => Some(Command::Refresh),
            FILE_MODE_COMMAND => Some(Command::FileMode),
            _ => None,
        } {
            state.command = Some(command);
            return LRESULT(0);
        }
        if let Some((_, _, chord)) = (wparam.0 & 0xffff)
            .checked_sub(1)
            .and_then(|id| COMMANDS.get(id))
        {
            state.send_chord(chord);
            return LRESULT(0);
        }
    } else if message == WM_CAPTURECHANGED && state.buttons != 0 {
        state.buttons = 0;
        state.pointer(0);
    } else if state.input_enabled
        && unsafe { GetForegroundWindow() } == hwnd
        && unsafe { GetMessageExtraInfo() }.0 as usize != INJECTION_MARKER
    {
        match message {
            WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | HOOKED_KEY => {
                let vk = VIRTUAL_KEY(wparam.0 as u16);
                let down = if message == HOOKED_KEY {
                    lparam.0 & (1 << 31) == 0
                } else {
                    matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN)
                };
                // Scroll Lock は特殊キー転送の切り替えに使うため送らない (フックで数える)。
                if vk != VK_SCROLL && (!matches!(vk, VK_LWIN | VK_RWIN) || message == HOOKED_KEY) {
                    state.key(
                        vk,
                        ((lparam.0 >> 16) & 0xff) as u32,
                        lparam.0 & (1 << 24) != 0,
                        down,
                    );
                }
                return LRESULT(0);
            }
            // Alt+Space などで手元のシステムメニューが開かないようにする。
            WM_SYSCHAR | WM_SYSDEADCHAR if special_keys_enabled() => return LRESULT(0),
            WM_MOUSEMOVE => {
                if state.move_pointer(hwnd, point(lparam), state.buttons != 0) {
                    state.pointer(state.buttons);
                }
                if state.file_mode == Some(true)
                    && state.buttons == 1
                    && !state.dragged_out
                    && outside_window(hwnd, point(lparam))
                {
                    state.dragged_out = true;
                    state.holding = true;
                    state.command = Some(Command::DragOut);
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_MBUTTONDOWN
            | WM_MBUTTONDBLCLK | WM_MBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONDBLCLK
            | WM_RBUTTONUP => {
                let (button, down) = match message {
                    WM_LBUTTONUP => (1, false),
                    WM_MBUTTONUP => (2, false),
                    WM_RBUTTONUP => (4, false),
                    WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => (1, true),
                    WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => (2, true),
                    _ => (4, true),
                };
                if state.move_pointer(hwnd, point(lparam), state.buttons != 0) {
                    if down {
                        state.dragged_out &= button != 1;
                        state.buttons |= button;
                    } else {
                        state.buttons &= !button;
                    }
                    state.pointer(state.buttons);
                    let release_capture = state.buttons == 0 && unsafe { GetCapture() } == hwnd;
                    if down {
                        // SetCapture can send a nested WM_CAPTURECHANGED to another window.
                        unsafe { SetCapture(hwnd) };
                    } else if release_capture {
                        let _ = unsafe { ReleaseCapture() };
                    }
                }
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                let mut position = point(lparam);
                if unsafe { ScreenToClient(hwnd, &mut position) }.as_bool()
                    && state.move_pointer(hwnd, position, false)
                {
                    let index = usize::from(message == WM_MOUSEHWHEEL);
                    state.scroll_delta[index] += ((wparam.0 >> 16) as i16) as i32;
                    let delta = state.scroll_delta[index];
                    state.scroll_delta[index] %= 120;
                    let button = match (index, delta > 0) {
                        (0, true) => 8,
                        (0, false) => 16,
                        (1, true) => 64,
                        _ => 32,
                    };
                    for _ in 0..(delta / 120).unsigned_abs() {
                        state.pointer(state.buttons | button);
                        state.pointer(state.buttons);
                    }
                    return LRESULT(0);
                }
            }
            _ => (),
        }
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // lparam is a KBDLLHOOKSTRUCT for HC_ACTION.
        let key = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if let Some(hook) = hook_state().as_mut()
            && hook.handle(key)
        {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

impl HookState {
    /// 手元の Windows に渡さず接続先へ送るキーなら true を返す。
    fn handle(&mut self, key: &KBDLLHOOKSTRUCT) -> bool {
        let released = key.flags.contains(LLKHF_UP);
        let vk = VIRTUAL_KEY(key.vkCode as u16);
        if vk == VK_SCROLL {
            // Windows は前面のウィンドウに関係なく、押すたびに Scroll Lock を切り替える。
            // ここで数えれば、ビューアが裏にあるときに押しても表示灯とずれない。
            if released {
                self.scroll_held = false;
            } else if !self.scroll_held {
                self.scroll_held = true;
                self.enabled = !self.enabled;
            }
            return false;
        }
        if key.flags.contains(LLKHF_INJECTED) {
            return false;
        }
        // Win+Shift+S などは Win だけを横取りすれば手元では発動しない。残りのキーは
        // 通常どおりウィンドウに届き、Win と一緒に接続先へ送られる。
        // Print Screen も手元の切り取りツールを開かないよう横取りする。
        let special = matches!(vk, VK_LWIN | VK_RWIN | VK_SNAPSHOT)
            || matches!(vk, VK_TAB | VK_ESCAPE) && key.flags.contains(LLKHF_ALTDOWN)
            || vk == VK_ESCAPE && unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } < 0;
        let hwnd = HWND(self.hwnd as *mut _);
        let active = unsafe { GetForegroundWindow() } == hwnd;
        // 半角/全角キーは押すたびに仮想キーが 0xF3 と 0xF4 で入れ替わり、離したときの
        // 仮想キーが押したときと違うことがある。物理キー (スキャンコード) で対応付ける。
        let id = key.scanCode | u32::from(key.flags.contains(LLKHF_EXTENDED)) << 8;
        if !self.grab(vk, id, released, special, active) {
            return false;
        }
        if active {
            let flags = (key.scanCode as isize) << 16
                | (if key.flags.contains(LLKHF_EXTENDED) {
                    1 << 24
                } else {
                    0
                })
                | (if released { 1 << 31 } else { 0 });
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd),
                    HOOKED_KEY,
                    WPARAM(key.vkCode as usize),
                    LPARAM(flags),
                )
            };
        }
        true
    }

    /// 手元に渡さず横取りするか。`id` は押したキーと離したキーを対応付ける値。
    fn grab(
        &mut self,
        vk: VIRTUAL_KEY,
        id: u32,
        released: bool,
        special: bool,
        active: bool,
    ) -> bool {
        if released {
            // 横取りしたキーを離したときだけ横取りする (押している間に前面が変わっても)。
            return self.swallowed.remove(&id);
        }
        // 半角/全角などの IME キーは手元の IME に渡すと日本語入力が始まってしまうため、
        // Scroll Lock に関係なく常に横取りして接続先へ送る。押したときはその時点の前面で
        // 決め、離した通知が届かずに残った記録で手元のキーを止めない。
        let grab = active && (is_ime_key(vk) || self.enabled && special);
        if grab {
            self.swallowed.insert(id);
        } else {
            self.swallowed.remove(&id);
        }
        grab
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CONTROL, HookState, Input, LEFT, OriginalViewport, POINT, RIGHT, VirtualDesktops, WIN,
        desktop_switch_keys, fit_client_size, scale_percent, shows_desktops,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_A, VK_DBE_DBCSCHAR, VK_DBE_SBCSCHAR};

    fn hook() -> HookState {
        HookState {
            hwnd: 0,
            enabled: false,
            scroll_held: false,
            swallowed: Default::default(),
        }
    }

    /// 半角/全角キー (スキャンコード 0x29) は押すたびに 0xF3 と 0xF4 が入れ替わり、
    /// 押したときと離したときで仮想キーが違うことがある。
    #[test]
    fn hankaku_zenkaku_returns_to_the_local_ime_after_the_viewer() {
        let mut hook = hook();
        // ビューアが前面: 接続先へ送るため横取りする。
        assert!(hook.grab(VK_DBE_SBCSCHAR, 0x29, false, false, true));
        assert!(hook.grab(VK_DBE_DBCSCHAR, 0x29, true, false, true));
        // 別のアプリが前面: 手元の IME に渡す。
        assert!(!hook.grab(VK_DBE_SBCSCHAR, 0x29, false, false, false));
        assert!(!hook.grab(VK_DBE_SBCSCHAR, 0x29, true, false, false));
    }

    #[test]
    fn a_lost_release_does_not_hold_the_key_back_from_other_windows() {
        let mut hook = hook();
        // 離した通知が届かなかった。
        assert!(hook.grab(VK_DBE_SBCSCHAR, 0x29, false, false, true));
        assert!(!hook.grab(VK_DBE_DBCSCHAR, 0x29, false, false, false));
        assert!(!hook.grab(VK_DBE_DBCSCHAR, 0x29, true, false, false));
    }

    #[test]
    fn a_key_grabbed_while_active_is_released_by_the_viewer() {
        let mut hook = hook();
        hook.enabled = true;
        assert!(hook.grab(VK_A, 0x1e, false, true, true));
        // 押している間にほかのウィンドウへ移っても、離したことは横取りして接続先へ送る。
        assert!(hook.grab(VK_A, 0x1e, true, true, false));
        assert!(!hook.grab(VK_A, 0x1e, false, false, false));
    }

    #[test]
    fn a_window_far_outside_the_screens_is_not_restored() {
        let at = |left, top| super::Placement {
            left,
            top,
            right: left + 800,
            bottom: top + 600,
            maximized: false,
        };
        assert!(at(0, 0).reachable());
        assert!(!at(1_000_000, 0).reachable());
        assert!(!at(0, -1_000_000).reachable());
    }

    #[test]
    fn scale_percent_uses_the_limiting_axis() {
        assert_eq!(scale_percent([960, 1080], [1920, 1080]), Some(50));
        assert_eq!(scale_percent([2304, 1296], [1920, 1080]), Some(120));
        assert_eq!(scale_percent([0, 600], [1920, 1080]), None);
    }

    #[test]
    fn initial_fit_uses_the_limiting_axis_and_keeps_native_size_when_possible() {
        assert_eq!(fit_client_size([3840, 2160], [1904, 980]), [1742, 980]);
        assert_eq!(fit_client_size([3840, 2160], [1200, 1500]), [1200, 675]);
        assert_eq!(fit_client_size([1024, 768], [1904, 980]), [1024, 768]);
    }

    #[test]
    fn original_viewport_maps_scrolled_pixels_and_ignores_letterboxing() {
        let viewport = OriginalViewport::new([400, 400], [800, 300], [600, 600]);
        assert_eq!(viewport.pan, [400, 0]);
        assert_eq!(
            viewport.remote_point(POINT { x: 0, y: 50 }, false),
            Some((400, 0))
        );
        assert_eq!(
            viewport.remote_point(POINT { x: 399, y: 349 }, false),
            Some((799, 299))
        );
        assert_eq!(viewport.remote_point(POINT { x: 0, y: 49 }, false), None);
        assert_eq!(
            viewport.remote_point(POINT { x: 400, y: 350 }, true),
            Some((799, 299))
        );
    }

    #[test]
    fn desktop_switch_repeats_the_arrow_between_ctrl_win() {
        let key = |keysym, down| Input::Key { keysym, down };
        assert_eq!(
            desktop_switch_keys(2, 0),
            [
                key(CONTROL, true),
                key(WIN, true),
                key(LEFT, true),
                key(LEFT, false),
                key(LEFT, true),
                key(LEFT, false),
                key(WIN, false),
                key(CONTROL, false),
            ]
        );
        assert_eq!(desktop_switch_keys(0, 1)[2], key(RIGHT, true));
        assert!(desktop_switch_keys(1, 1).is_empty());
    }

    #[test]
    fn desktop_item_needs_input_and_more_than_one_desktop() {
        let list = |count| VirtualDesktops {
            names: (0..count).map(|index| format!("{index}")).collect(),
            current: Some(0),
        };
        // 一覧を送らない古いサーバーでも、キー操作で切り替えられるよう出す。
        assert!(shows_desktops(true, None));
        assert!(shows_desktops(true, Some(&list(2))));
        assert!(!shows_desktops(true, Some(&list(1))));
        assert!(!shows_desktops(false, None));
    }
}
