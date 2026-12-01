use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io;

use minifb::Window;
use windows::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, ScreenToClient,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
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
    scroll_lock: bool,
    keys: HashMap<(u16, u32, bool), u32>,
    buttons: u8,
    last_position: (u16, u16),
    scroll_delta: [i32; 2],
    pending: Vec<Input>,
    input_enabled: bool,
    command: Option<Command>,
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
pub fn fit_to_work_area(window: &Window) -> io::Result<()> {
    let hwnd = HWND(window.get_window_handle());
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut bounds) }.map_err(io::Error::other)?;
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return Err(io::Error::last_os_error());
    }
    let work = info.rcWork;
    let width = (bounds.right - bounds.left).min(work.right - work.left);
    let height = (bounds.bottom - bounds.top).min(work.bottom - work.top);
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
    if message == WM_KILLFOCUS || message == WM_ENTERMENULOOP {
        state.release();
    } else if message == WM_COMMAND {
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
