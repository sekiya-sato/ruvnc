use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;

use minifb::Window;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, DIB_RGB_COLORS, EndPaint,
        ExcludeClipRect, FillRect, GetDC, GetMonitorInfoW, GetStockObject, HALFTONE, HBRUSH,
        MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PAINTSTRUCT, RDW_ALLCHILDREN,
        RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, SRCCOPY, ScreenToClient,
        SetBrushOrgEx, SetStretchBltMode, StretchDIBits,
    },
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Controls::{SetScrollInfo, ShowScrollBar},
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        Input::Ime::{HIMC, ImmAssociateContext},
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetCapture, GetKeyState, ReleaseCapture, SetCapture, VIRTUAL_KEY,
            VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_RWIN, VK_SCROLL, VK_SNAPSHOT, VK_TAB,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};
use windows::core::{PCWSTR, w};

use crate::rfb::{Input, InputSender};

use super::input::{
    ALT, CONTROL, DELETE, ESCAPE, INJECTION_MARKER, TAB, WIN, is_ime_key, viewer_keysym,
};

const SUBCLASS_ID: usize = 1;
const HOOKED_KEY: u32 = WM_APP + 1;
const UPDATE_COMMAND: usize = 100;
const STATUS_COMMAND: usize = 101;
const FILE_COMMAND: usize = 102;
const ABOUT_COMMAND: usize = 103;
const ORIGINAL_COMMAND: usize = 104;
const CLIPBOARD_COMMAND: usize = 105;
const REFRESH_COMMAND: usize = 106;

pub enum Command {
    Update,
    Status,
    File,
    About,
    Refresh,
}
const COMMANDS: &[(PCWSTR, &[u32])] = &[
    (w!("Ct+Al+Del"), &[CONTROL, ALT, DELETE]),
    (w!("Win"), &[WIN]),
    (w!("Alt+Tab"), &[ALT, TAB]),
    (w!("Win+D"), &[WIN, b'd' as u32]),
    (w!("Ctrl+Esc"), &[CONTROL, ESCAPE]),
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
}

struct State {
    width: u16,
    height: u16,
    original: bool,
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

pub fn choose_connection(labels: &[String]) -> io::Result<Option<usize>> {
    const PAGE_SIZE: usize = 8;
    let pages = labels.len().div_ceil(PAGE_SIZE);
    let mut page = 0;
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
        let page_text = if pages > 1 {
            format!("{} / {}", page + 1, pages)
        } else {
            String::new()
        };
        let selected = super::file_dialog::command_dialog(
            HWND::default(),
            "ruVNC 接続先",
            "接続先を選択",
            &page_text,
            &buttons,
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

/// メニューバーの項目にはチェック印が出ないため、状態を文字で示す。
fn clipboard_label(enabled: bool) -> Vec<u16> {
    format!("クリップボード共有{}", if enabled { "On" } else { "Off" })
        .encode_utf16()
        .chain(Some(0))
        .collect()
}

impl Controls {
    pub fn install(
        window: &Window,
        width: u16,
        height: u16,
        input_enabled: bool,
        updates: bool,
        clipboard: Option<Arc<AtomicBool>>,
    ) -> io::Result<Self> {
        let hwnd = HWND(window.get_window_handle());
        let mut state = Box::new(State {
            width,
            height,
            original: false,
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
        });
        let menu = unsafe { CreateMenu() }.map_err(io::Error::other)?;
        let setup = (|| -> windows::core::Result<()> {
            for (index, (label, _)) in COMMANDS.iter().enumerate().filter(|_| input_enabled) {
                unsafe {
                    AppendMenuW(menu, MF_STRING, index + 1, *label)?;
                }
            }
            unsafe {
                AppendMenuW(menu, MF_STRING, REFRESH_COMMAND, w!("再表示"))?;
                // メニューバーの項目にはチェック印が出ないため、状態を文字で示す。
                AppendMenuW(menu, MF_STRING, ORIGINAL_COMMAND, w!("原寸表示Off"))?;
                if let Some(sharing) = &state.clipboard {
                    let label = clipboard_label(sharing.load(Ordering::Relaxed));
                    AppendMenuW(menu, MF_STRING, CLIPBOARD_COMMAND, PCWSTR(label.as_ptr()))?;
                }
                if updates {
                    AppendMenuW(menu, MF_STRING, UPDATE_COMMAND, w!("サーバ更新"))?;
                }
                AppendMenuW(menu, MF_STRING, STATUS_COMMAND, w!("Status"))?;
                AppendMenuW(menu, MF_STRING, FILE_COMMAND, w!("File"))?;
                AppendMenuW(menu, MF_STRING, ABOUT_COMMAND, w!("About"))?;
                SetMenu(hwnd, Some(menu))?;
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
            let _ = unsafe { SetMenu(hwnd, None) };
            let _ = unsafe { DestroyMenu(menu) };
            return Err(io::Error::other(
                "could not attach the viewer input handler",
            ));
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
        })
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

    pub fn show_info(&self, title: &str, message: &str) {
        let title: Vec<_> = title.encode_utf16().chain(Some(0)).collect();
        let message: Vec<_> = message.encode_utf16().chain(Some(0)).collect();
        unsafe {
            MessageBoxW(
                Some(self.hwnd),
                PCWSTR(message.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    pub fn choose_transfer(
        &self,
        peer: &crate::transfer::FilePeer,
    ) -> io::Result<Option<super::Transfer>> {
        super::file_dialog::choose(self.hwnd, peer)
    }

    pub fn confirm_update(&self) -> bool {
        unsafe {
            MessageBoxW(
                Some(self.hwnd),
                w!(
                    "署名付きのクライアントでサーバーを更新します。接続は一時切断されます。続けますか？"
                ),
                w!("サーバ更新"),
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            ) == IDYES
        }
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

    pub fn release(&mut self, remote: &InputSender) {
        self.state.release();
        let _ = self.flush(remote);
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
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

    fn pointer(&mut self, buttons: u8) {
        let (x, y) = self.last_position;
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
        let text: Vec<u16> = format!(
            "原寸表示{}  {percent}%",
            if self.original { "On" } else { "Off" }
        )
        .encode_utf16()
        .chain(Some(0))
        .collect();
        unsafe {
            let _ = ModifyMenuW(
                GetMenu(hwnd),
                ORIGINAL_COMMAND as u32,
                MF_BYCOMMAND | MF_STRING,
                ORIGINAL_COMMAND,
                PCWSTR(text.as_ptr()),
            );
            let _ = DrawMenuBar(hwnd);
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
        if wparam.0 & 0xffff == CLIPBOARD_COMMAND
            && let Some(sharing) = &state.clipboard
        {
            let enabled = !sharing.fetch_xor(true, Ordering::Relaxed);
            let label = clipboard_label(enabled);
            unsafe {
                let _ = ModifyMenuW(
                    GetMenu(hwnd),
                    CLIPBOARD_COMMAND as u32,
                    MF_BYCOMMAND | MF_STRING,
                    CLIPBOARD_COMMAND,
                    PCWSTR(label.as_ptr()),
                );
                let _ = DrawMenuBar(hwnd);
            }
            return LRESULT(0);
        }
        if let Some(command) = match wparam.0 & 0xffff {
            UPDATE_COMMAND => Some(Command::Update),
            STATUS_COMMAND => Some(Command::Status),
            FILE_COMMAND => Some(Command::File),
            ABOUT_COMMAND => Some(Command::About),
            REFRESH_COMMAND => Some(Command::Refresh),
            _ => None,
        } {
            state.command = Some(command);
            return LRESULT(0);
        }
        if let Some((_, chord)) = (wparam.0 & 0xffff)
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
    use super::{HookState, OriginalViewport, POINT, fit_client_size, scale_percent};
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
}
