//! 接続先と手元の間でファイルのドラッグを引き継ぐ。
//!
//! 接続先では、ドラッグ中のカーソルの下に見えない受け取り窓を出し、ドラッグしているファイルの
//! 名前だけを読む。受け取り窓は落とすことを認めないので、そこでボタンを離しても何も起きない。
//! 手元では、受け取るファイルの名前で新しいドラッグを始め、離したときに受信が終わるのを待ってから
//! 落とす。

use std::cell::{Cell, RefCell};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{
        COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM,
        LRESULT, POINT, POINTL, S_OK, WPARAM,
    },
    System::{
        Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL},
        LibraryLoader::GetModuleHandleW,
        Ole::{
            DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource,
            IDropSource_Impl, IDropTarget, IDropTarget_Impl, OleInitialize, OleUninitialize,
            RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
        },
        SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyState, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE,
            MOUSEINPUT, SendInput, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
        },
        Shell::{DragAcceptFiles, HDROP, SHCreateDataObject},
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
            HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SWP_NOACTIVATE,
            SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetWindowPos, SetWindowTextW, WNDCLASSW,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        },
    },
};
use windows::core::{BOOL, HRESULT, PCWSTR, Ref, implement, w};

use super::clipboard::{CF_HDROP, dropped_files, files_memory};
use super::process::wide;

/// 受け取り窓の一辺 (ピクセル)。カーソルを中心に置く。
const TARGET_SIZE: i32 = 40;
/// 名前を読んだ後、ドラッグが終わるまで受け取り窓を残す上限。
const TARGET_LINGER: Duration = Duration::from_secs(5);
const STEP: Duration = Duration::from_millis(10);

/// 受け取り窓に入ったドラッグ。
#[derive(Default)]
struct Entered {
    /// ドラッグしているファイル。ファイルでなければ空。
    files: Option<Vec<PathBuf>>,
    left: bool,
}

/// ファイルの名前だけを読み、落とすことは認めない受け取り側。
#[implement(IDropTarget)]
struct Probe(Rc<RefCell<Entered>>);

impl IDropTarget_Impl for Probe_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        let files = data.as_ref().map(object_files).unwrap_or_default();
        let mut entered = self.0.borrow_mut();
        entered.files.get_or_insert(files);
        entered.left = false;
        Ok(())
    }

    fn DragOver(
        &self,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.0.borrow_mut().left = true;
        Ok(())
    }

    fn Drop(
        &self,
        _data: Ref<IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        self.0.borrow_mut().left = true;
        Ok(())
    }
}

fn hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP as u16,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn object_files(data: &IDataObject) -> Vec<PathBuf> {
    let Ok(mut medium) = (unsafe { data.GetData(&hdrop_format()) }) else {
        return Vec::new();
    };
    let files = dropped_files(HDROP(unsafe { medium.u.hGlobal }.0));
    unsafe { ReleaseStgMedium(&mut medium) };
    files
}

struct Ole;

impl Ole {
    fn new() -> io::Result<Self> {
        unsafe { OleInitialize(None) }.map_err(io::Error::other)?;
        Ok(Self)
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

/// いまカーソルでドラッグしているファイルを `timeout` まで待って調べる。なければ空。
/// 戻った後も、ドラッグが終わるまで受け取り窓が残り、離したファイルがどこかへ落ちるのを防ぐ。
pub fn dragged_files(timeout: Duration) -> io::Result<Vec<PathBuf>> {
    let (found, files) = mpsc::channel();
    std::thread::Builder::new()
        .name("ruvnc-drag".into())
        .spawn(move || {
            if let Err(error) = probe(timeout, &found) {
                let _ = found.send(Err(error));
            }
        })?;
    files
        .recv()
        .map_err(|_| io::Error::other("drag thread stopped"))?
}

fn button_down() -> bool {
    // GetAsyncKeyState は左右を入れ替える設定を考えない物理ボタンを返す。
    [VK_LBUTTON, VK_RBUTTON]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
}

fn probe(timeout: Duration, found: &mpsc::Sender<io::Result<Vec<PathBuf>>>) -> io::Result<()> {
    if !button_down() {
        let _ = found.send(Ok(Vec::new()));
        return Ok(());
    }
    let _ole = Ole::new()?;
    let window = TargetWindow::new()?;
    let start = Instant::now();
    let mut nudge = 1;
    loop {
        window.pump();
        if window.entered.borrow().files.is_some() {
            break;
        }
        if start.elapsed() >= timeout || !button_down() {
            let _ = found.send(Ok(Vec::new()));
            return Ok(());
        }
        // ビューアーから届くカーソルの移動に合わせる。ドラッグ元はマウスが動いたときに
        // カーソルの下のウィンドウを調べ直すので、わずかに動かす。
        window.follow_cursor();
        nudge_cursor(nudge);
        nudge = -nudge;
        std::thread::sleep(STEP);
    }
    let files = window.entered.borrow_mut().files.take().unwrap_or_default();
    let empty = files.is_empty();
    let _ = found.send(Ok(files));
    let start = Instant::now();
    while !empty && !window.entered.borrow().left && start.elapsed() < TARGET_LINGER {
        window.follow_cursor();
        std::thread::sleep(STEP);
        window.pump();
    }
    Ok(())
}

fn nudge_cursor(dx: i32) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dwFlags: MOUSEEVENTF_MOVE,
                ..Default::default()
            },
        },
    };
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

/// カーソルの下に出す、ほぼ透明な受け取り窓。
struct TargetWindow {
    hwnd: HWND,
    entered: Rc<RefCell<Entered>>,
}

unsafe extern "system" fn target_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

impl TargetWindow {
    fn new() -> io::Result<Self> {
        let instance = unsafe { GetModuleHandleW(None) }.map_err(io::Error::other)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(target_proc),
            hInstance: instance.into(),
            lpszClassName: w!("ruVNC.DragTarget"),
            ..Default::default()
        };
        // 2 回目からは登録済みで失敗する。
        unsafe { RegisterClassW(&class) };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                w!("ruVNC.DragTarget"),
                w!("ruVNC drag"),
                WS_POPUP,
                0,
                0,
                TARGET_SIZE,
                TARGET_SIZE,
                None,
                None,
                Some(instance.into()),
                None,
            )
        }
        .map_err(io::Error::other)?;
        let window = Self {
            hwnd,
            entered: Rc::default(),
        };
        let target: IDropTarget = Probe(window.entered.clone()).into();
        unsafe {
            // 完全に透明だとカーソルの下のウィンドウとして扱われない。
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA)
                .map_err(io::Error::other)?;
            RegisterDragDrop(hwnd, &target).map_err(io::Error::other)?;
        }
        window.follow_cursor();
        Ok(window)
    }

    fn follow_cursor(&self) {
        let mut cursor = POINT::default();
        unsafe {
            if GetCursorPos(&mut cursor).is_ok() {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    cursor.x - TARGET_SIZE / 2,
                    cursor.y - TARGET_SIZE / 2,
                    TARGET_SIZE,
                    TARGET_SIZE,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    fn pump(&self) {
        pump(None);
    }
}

impl Drop for TargetWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = RevokeDragDrop(self.hwnd);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn pump(hwnd: Option<HWND>) {
    let mut message = MSG::default();
    while unsafe { PeekMessageW(&mut message, hwnd, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe { DispatchMessageW(&message) };
    }
}

/// 手元のドラッグ元。離したとき、`ready` が結果を返すまで落とすのを待つ。
#[implement(IDropSource)]
struct Source {
    viewer: HWND,
    /// 受信が終わったか。成功なら Some(true)、失敗なら Some(false)。
    ready: Box<dyn Fn() -> Option<bool>>,
    /// カーソルの下の受け取り側が最後に示した結果。受け取り側がなければ NONE。
    offered: Rc<Cell<DROPEFFECT>>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || (self.ready)() == Some(false) {
            return DRAGDROP_S_CANCEL;
        }
        if keys.contains(MK_LBUTTON) {
            return S_OK;
        }
        loop {
            match (self.ready)() {
                Some(true) => return DRAGDROP_S_DROP,
                Some(false) => return DRAGDROP_S_CANCEL,
                None => (),
            }
            if unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE.0)) } < 0 {
                return DRAGDROP_S_CANCEL;
            }
            // 待つ間に「応答なし」とみなされないよう、ビューアーのメッセージだけを処理する。
            pump(Some(self.viewer));
            std::thread::sleep(STEP);
        }
    }

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        self.offered.set(effect);
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

fn file_object(paths: &[PathBuf]) -> io::Result<IDataObject> {
    let data: IDataObject = unsafe { SHCreateDataObject(None, None, None::<&IDataObject>) }
        .map_err(io::Error::other)?;
    let mut medium = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 {
            hGlobal: files_memory(paths)?,
        },
        ..Default::default()
    };
    if let Err(error) = unsafe { data.SetData(&hdrop_format(), &medium, true) } {
        unsafe { ReleaseStgMedium(&mut medium) };
        return Err(io::Error::other(error));
    }
    Ok(data)
}

/// 左ボタンを押しているか (最後に処理したメッセージの時点)。
pub fn left_button_down() -> bool {
    let state = unsafe { GetKeyState(i32::from(VK_LBUTTON.0)) };
    state < 0
}

/// `paths` を手元でドラッグする。ボタンを離すか取り消すまで戻らない。落としたら true。
/// `paths` は `ready` が Some(true) を返すまでに用意すればよい。
pub fn drag_files(
    viewer: HWND,
    paths: &[PathBuf],
    ready: impl Fn() -> Option<bool> + 'static,
) -> io::Result<bool> {
    let _ole = Ole::new()?;
    let data = file_object(paths)?;
    let offered = Rc::new(Cell::new(DROPEFFECT_NONE));
    let source: IDropSource = Source {
        viewer,
        ready: Box::new(ready),
        offered: offered.clone(),
    }
    .into();
    let mut effect = DROPEFFECT_NONE;
    // 接続先から持ち出したファイルを、ビューアーへ落として送り返さない。
    unsafe { DragAcceptFiles(viewer, false) };
    let result = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    unsafe { DragAcceptFiles(viewer, true) };
    if result == DRAGDROP_S_DROP {
        // 受け取り側のない所で離すと、`effect` は書き換えられないことがある。
        Ok(effect != DROPEFFECT_NONE && offered.get() != DROPEFFECT_NONE)
    } else if result == DRAGDROP_S_CANCEL {
        Ok(false)
    } else {
        Err(io::Error::other(windows::core::Error::from_hresult(result)))
    }
}

/// ドラッグの間はビューアーの主ループが止まるため、タイトルを直接書き換える。
pub fn set_title(viewer: HWND, title: &str) {
    let title = wide(title);
    let _ = unsafe { SetWindowTextW(viewer, PCWSTR(title.as_ptr())) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, PostMessageW, WM_LBUTTONUP, WM_MOUSEMOVE,
    };

    fn source(ready: impl Fn() -> Option<bool> + 'static) -> IDropSource {
        Source {
            viewer: HWND::default(),
            ready: Box::new(ready),
            offered: Rc::default(),
        }
        .into()
    }

    /// 離しても受信が終わるまで落とさず、失敗したら取り消す。
    #[test]
    fn drop_waits_until_files_are_ready() {
        let left = Cell::new(3);
        let waiting = source(move || {
            left.set(left.get() - 1);
            (left.get() <= 0).then_some(true)
        });
        unsafe {
            assert_eq!(waiting.QueryContinueDrag(false, MK_LBUTTON), S_OK);
            assert_eq!(
                waiting.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0)),
                DRAGDROP_S_DROP
            );
            assert_eq!(
                waiting.QueryContinueDrag(true, MK_LBUTTON),
                DRAGDROP_S_CANCEL
            );
            let failed = source(|| Some(false));
            assert_eq!(
                failed.QueryContinueDrag(false, MK_LBUTTON),
                DRAGDROP_S_CANCEL
            );
        }
    }

    /// 受け取り窓はファイルの名前を読み、落とすことは認めない。
    #[test]
    fn probe_reads_names_and_refuses_drop() {
        let _ole = Ole::new().unwrap();
        let paths = [PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\日本語")];
        let data = file_object(&paths).unwrap();
        let entered = Rc::new(RefCell::new(Entered::default()));
        let target: IDropTarget = Probe(entered.clone()).into();
        let mut effect = DROPEFFECT_COPY;
        unsafe {
            target
                .DragEnter(&data, MK_LBUTTON, POINTL::default(), &mut effect)
                .unwrap();
        }
        assert_eq!(effect, DROPEFFECT_NONE);
        assert_eq!(entered.borrow().files.as_deref(), Some(&paths[..]));
        assert!(!entered.borrow().left);
        unsafe { target.DragLeave().unwrap() };
        assert!(entered.borrow().left);
    }

    /// 決まった回数だけボタンを押したままにして、離すドラッグ元。
    #[implement(IDropSource)]
    struct HeldSource(Cell<u32>);

    impl IDropSource_Impl for HeldSource_Impl {
        fn QueryContinueDrag(&self, _escape: BOOL, _keys: MODIFIERKEYS_FLAGS) -> HRESULT {
            match self.0.get() {
                0 => DRAGDROP_S_DROP,
                left => {
                    self.0.set(left - 1);
                    S_OK
                }
            }
        }

        fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    /// OLE を通した本物のドラッグでも、受け取り窓が名前を読み、どこにも落ちない。
    #[test]
    #[ignore = "needs a desktop whose cursor is not in use"]
    fn drag_over_probe_window_drops_nothing() {
        let (ready, started) = mpsc::channel();
        let (stop, stopped) = mpsc::channel::<()>();
        let target = std::thread::spawn(move || {
            let _ole = Ole::new().unwrap();
            let window = TargetWindow::new().unwrap();
            ready.send(()).unwrap();
            while stopped.try_recv().is_err() {
                window.follow_cursor();
                window.pump();
                std::thread::sleep(STEP);
            }
            let entered = window.entered.borrow();
            (entered.files.clone(), entered.left)
        });
        started.recv().unwrap();
        let paths = [PathBuf::from(r"C:\a.txt")];
        // 本物のマウスの代わりに、ドラッグ元が捕まえているウィンドウへ移動と離す操作を送る。
        let dragging = unsafe { GetCurrentThreadId() };
        std::thread::spawn(move || {
            for step in 0..200 {
                std::thread::sleep(STEP);
                let mut info = GUITHREADINFO {
                    cbSize: size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if unsafe { GetGUIThreadInfo(dragging, &mut info) }.is_ok()
                    && !info.hwndCapture.is_invalid()
                {
                    let message = if step < 50 {
                        WM_MOUSEMOVE
                    } else {
                        WM_LBUTTONUP
                    };
                    let mut at = POINT::default();
                    unsafe {
                        GetCursorPos(&mut at).unwrap();
                        let _ = ScreenToClient(info.hwndCapture, &mut at);
                        let at = LPARAM(((at.y as isize) << 16) | (at.x as isize & 0xffff));
                        let _ = PostMessageW(Some(info.hwndCapture), message, WPARAM(1), at);
                    }
                }
            }
        });
        let _ole = Ole::new().unwrap();
        let data = file_object(&paths).unwrap();
        let source: IDropSource = HeldSource(Cell::new(10)).into();
        let mut effect = DROPEFFECT_NONE;
        let result = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
        stop.send(()).unwrap();
        let (files, left) = target.join().unwrap();
        assert_eq!((result, effect), (DRAGDROP_S_DROP, DROPEFFECT_NONE));
        assert_eq!(files.as_deref(), Some(&paths[..]));
        assert!(left);
    }
}
