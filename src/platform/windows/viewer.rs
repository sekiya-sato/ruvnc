use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;

use minifb::Window;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, COLOR_GRAYTEXT,
        COLOR_HIGHLIGHTTEXT, COLOR_MENUBAR, COLOR_MENUHILIGHT, COLOR_MENUTEXT, CreateFontIndirectW,
        DIB_RGB_COLORS, DT_CENTER, DT_HIDEPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject,
        DrawTextW, EndPaint, ExcludeClipRect, FillRect, GetDC, GetMonitorInfoW, GetStockObject,
        GetSysColor, GetSysColorBrush, GetTextExtentPoint32W, HALFTONE, HBRUSH, HDC, HFONT,
        HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PAINTSTRUCT,
        RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, ReleaseDC, SRCCOPY, ScreenToClient,
        SelectObject, SetBkMode, SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchDIBits,
        TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Controls::{
            DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_HOTLIGHT, ODS_NOACCEL, ODS_SELECTED, ODT_MENU,
            SetScrollInfo, ShowScrollBar,
        },
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi, SystemParametersInfoForDpi},
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetCapture, GetKeyState, ReleaseCapture, SetCapture, VIRTUAL_KEY,
            VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_RWIN, VK_SCROLL, VK_TAB,
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};
use windows::core::{PCWSTR, w};

use crate::rfb::{Input, InputSender};

use super::input::{ALT, CONTROL, DELETE, ESCAPE, INJECTION_MARKER, TAB, WIN, viewer_keysym};

const SUBCLASS_ID: usize = 1;
const HOOKED_KEY: u32 = WM_APP + 1;
const UPDATE_COMMAND: usize = 100;
const STATUS_COMMAND: usize = 101;
const FILE_COMMAND: usize = 102;
const ABOUT_COMMAND: usize = 103;
const ORIGINAL_COMMAND: usize = 104;
const ORIGINAL_LABEL: &str = "原寸表示 (100%)";

pub enum Command {
    Update,
    Status,
    File,
    About,
}
const COMMANDS: &[(PCWSTR, &[u32])] = &[
    (w!("Ctrl+Alt+Del"), &[CONTROL, ALT, DELETE]),
    (w!("Win"), &[WIN]),
    (w!("Alt+Tab"), &[ALT, TAB]),
    (w!("Win+D"), &[WIN, b'd' as u32]),
    (w!("Ctrl+Esc"), &[CONTROL, ESCAPE]),
];

thread_local! {
    static HOOK: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

struct HookState {
    hwnd: HWND,
    enabled: bool,
    swallowed: HashSet<u32>,
}

pub struct Controls {
    hwnd: HWND,
    menu: HMENU,
    hook: HHOOK,
    state: Box<State>,
}

struct State {
    width: u16,
    height: u16,
    original: bool,
    pan: [usize; 2],
    viewport: Option<OriginalViewport>,
    original_pixels: Option<Arc<Vec<u32>>>,
    scroll_lock: bool,
    keys: HashMap<(u16, u32, bool), u32>,
    buttons: u8,
    last_position: (u16, u16),
    scroll_delta: [i32; 2],
    pending: Vec<Input>,
    input_enabled: bool,
    command: Option<Command>,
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

impl Controls {
    pub fn install(
        window: &Window,
        width: u16,
        height: u16,
        input_enabled: bool,
        updates: bool,
    ) -> io::Result<Self> {
        let hwnd = HWND(window.get_window_handle());
        let mut state = Box::new(State {
            width,
            height,
            original: false,
            pan: [0; 2],
            viewport: None,
            original_pixels: None,
            scroll_lock: unsafe { GetKeyState(i32::from(VK_SCROLL.0)) } & 1 != 0,
            keys: HashMap::new(),
            buttons: 0,
            last_position: (0, 0),
            scroll_delta: [0; 2],
            pending: Vec::new(),
            input_enabled,
            command: None,
        });
        let menu = unsafe { CreateMenu() }.map_err(io::Error::other)?;
        let setup = (|| -> windows::core::Result<()> {
            for (index, (label, _)) in COMMANDS.iter().enumerate().filter(|_| input_enabled) {
                unsafe {
                    AppendMenuW(menu, MF_STRING, index + 1, *label)?;
                }
            }
            unsafe {
                // メニューバーの項目にはチェック印が表示されないため、自前で描き、
                // 原寸表示が無効なときは灰色の文字にする (クリックはできる)。
                AppendMenuW(menu, MF_OWNERDRAW, ORIGINAL_COMMAND, PCWSTR::null())?;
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
        let module = unsafe { GetModuleHandleW(PCWSTR::null()) };
        let hook = if input_enabled {
            module.and_then(|module| unsafe {
                SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(keyboard_hook),
                    Some(HINSTANCE(module.0)),
                    0,
                )
            })
        } else {
            Ok(HHOOK::default())
        };
        let hook = match hook {
            Ok(hook) => hook,
            Err(error) => {
                let _ = unsafe { RemoveWindowSubclass(hwnd, Some(callback), SUBCLASS_ID) };
                let _ = unsafe { SetMenu(hwnd, None) };
                let _ = unsafe { DestroyMenu(menu) };
                return Err(io::Error::other(error));
            }
        };
        HOOK.with_borrow_mut(|hook| {
            *hook = Some(HookState {
                hwnd,
                enabled: state.scroll_lock,
                swallowed: HashSet::new(),
            });
        });
        let _ = unsafe { DrawMenuBar(hwnd) };
        Ok(Self {
            hwnd,
            menu,
            hook,
            state,
        })
    }

    pub fn take_command(&mut self) -> Option<Command> {
        self.state.command.take()
    }

    pub fn update_viewport(
        &mut self,
        pixels: &Arc<Vec<u32>>,
    ) -> io::Result<Option<OriginalViewport>> {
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
        self.state.original_pixels = viewport.map(|_| Arc::clone(pixels));
        self.state.viewport = viewport;
        Ok(viewport)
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
        HOOK.with_borrow_mut(|state| *state = None);
        unsafe {
            if !self.hook.is_invalid() {
                let _ = UnhookWindowsHookEx(self.hook);
            }
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = RemoveWindowSubclass(self.hwnd, Some(callback), SUBCLASS_ID);
                let _ = SetMenu(self.hwnd, None);
            }
            let _ = DestroyMenu(self.menu);
        }
    }
}

impl State {
    fn key(&mut self, vk: VIRTUAL_KEY, scan: u32, extended: bool, down: bool) {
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

/// メニューバーと同じ文字の大きさで描くため、ウィンドウの DPI に合わせたメニューフォントを作る。
fn menu_font(hwnd: HWND) -> Option<HFONT> {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&raw mut metrics).cast()),
            0,
            GetDpiForWindow(hwnd),
        )
    }
    .ok()?;
    let font = unsafe { CreateFontIndirectW(&metrics.lfMenuFont) };
    (!font.is_invalid()).then_some(font)
}

fn with_menu_font<T>(hwnd: HWND, dc: HDC, draw: impl FnOnce() -> T) -> T {
    let font = menu_font(hwnd);
    let previous = font.map(|font| unsafe { SelectObject(dc, HGDIOBJ(font.0)) });
    let result = draw();
    if let (Some(font), Some(previous)) = (font, previous) {
        unsafe {
            SelectObject(dc, previous);
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }
    result
}

fn measure_original_item(hwnd: HWND, item: &mut MEASUREITEMSTRUCT) {
    let text: Vec<u16> = ORIGINAL_LABEL.encode_utf16().collect();
    let dc = unsafe { GetDC(Some(hwnd)) };
    let mut size = windows::Win32::Foundation::SIZE::default();
    with_menu_font(hwnd, dc, || {
        let _ = unsafe { GetTextExtentPoint32W(dc, &text, &mut size) };
    });
    unsafe { ReleaseDC(Some(hwnd), dc) };
    // 標準のメニューバー項目と同じく、左右に文字の高さの半分ずつ余白を取る。
    item.itemWidth = (size.cx + size.cy).max(1) as u32;
    item.itemHeight = size.cy.max(1) as u32;
}

fn draw_original_item(hwnd: HWND, item: &DRAWITEMSTRUCT, enabled: bool) {
    let dc = item.hDC;
    let mut rect = item.rcItem;
    let active = item.itemState.0 & (ODS_SELECTED.0 | ODS_HOTLIGHT.0) != 0;
    let (background, color) = if active {
        (COLOR_MENUHILIGHT, COLOR_HIGHLIGHTTEXT)
    } else if enabled {
        (COLOR_MENUBAR, COLOR_MENUTEXT)
    } else {
        (COLOR_MENUBAR, COLOR_GRAYTEXT)
    };
    let mut text: Vec<u16> = ORIGINAL_LABEL.encode_utf16().collect();
    let mut format = DT_CENTER | DT_VCENTER | DT_SINGLELINE;
    if item.itemState.0 & ODS_NOACCEL.0 != 0 {
        format |= DT_HIDEPREFIX;
    }
    unsafe {
        FillRect(dc, &rect, GetSysColorBrush(background));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, windows::Win32::Foundation::COLORREF(GetSysColor(color)));
    }
    with_menu_font(hwnd, dc, || unsafe {
        DrawTextW(dc, &mut text, &mut rect, format);
    });
}

#[cfg(test)]
mod tests {
    use super::{OriginalViewport, POINT, fit_client_size};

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
        if let Some((viewport, pixels)) = state.viewport.zip(state.original_pixels.clone()) {
            viewport.paint(hwnd, &pixels);
            return LRESULT(0);
        }
    } else if message == WM_ERASEBKGND && state.viewport.is_some() {
        // WM_PAINT draws every pixel, so erasing first would only cause flicker.
        return LRESULT(1);
    } else if message == WM_MEASUREITEM && wparam.0 == 0 {
        let item = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
        if item.CtlType == ODT_MENU && item.itemID as usize == ORIGINAL_COMMAND {
            measure_original_item(hwnd, item);
            return LRESULT(1);
        }
    } else if message == WM_DRAWITEM && wparam.0 == 0 {
        let item = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
        if item.CtlType == ODT_MENU && item.itemID as usize == ORIGINAL_COMMAND {
            draw_original_item(hwnd, item, state.original);
            return LRESULT(1);
        }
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
            let _ = unsafe { DrawMenuBar(hwnd) };
            return LRESULT(0);
        }
        if let Some(command) = match wparam.0 & 0xffff {
            UPDATE_COMMAND => Some(Command::Update),
            STATUS_COMMAND => Some(Command::Status),
            FILE_COMMAND => Some(Command::File),
            ABOUT_COMMAND => Some(Command::About),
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
                if vk == VK_SCROLL {
                    if down && lparam.0 & (1 << 30) == 0 {
                        state.scroll_lock = !state.scroll_lock;
                        HOOK.with_borrow_mut(|hook| {
                            if let Some(hook) = hook {
                                hook.enabled = state.scroll_lock;
                            }
                        });
                    }
                } else if !matches!(vk, VK_LWIN | VK_RWIN) || message == HOOKED_KEY {
                    state.key(
                        vk,
                        ((lparam.0 >> 16) & 0xff) as u32,
                        lparam.0 & (1 << 24) != 0,
                        down,
                    );
                }
                return LRESULT(0);
            }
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
        if !key.flags.contains(LLKHF_INJECTED) {
            let swallowed = HOOK.with_borrow_mut(|hook| {
                let Some(hook) = hook else { return false };
                let released = key.flags.contains(LLKHF_UP);
                let was_swallowed = if released {
                    hook.swallowed.remove(&key.vkCode)
                } else {
                    hook.swallowed.contains(&key.vkCode)
                };
                let vk = VIRTUAL_KEY(key.vkCode as u16);
                let special = matches!(vk, VK_LWIN | VK_RWIN)
                    || matches!(vk, VK_TAB | VK_ESCAPE) && key.flags.contains(LLKHF_ALTDOWN)
                    || vk == VK_ESCAPE && unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } < 0;
                let active = unsafe { GetForegroundWindow() } == hook.hwnd;
                if !was_swallowed && (released || !hook.enabled || !active || !special) {
                    return false;
                }
                if !released {
                    hook.swallowed.insert(key.vkCode);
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
                            Some(hook.hwnd),
                            HOOKED_KEY,
                            WPARAM(key.vkCode as usize),
                            LPARAM(flags),
                        )
                    };
                }
                true
            });
            if swallowed {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
