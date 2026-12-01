use std::io;
use std::sync::Arc;

use minifb::Window;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, HGDIOBJ,
    },
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            CreateIconIndirect, DestroyCursor, GetCursorPos, HCURSOR, HTCLIENT, ICONINFO, IsWindow,
            SetCursor, WM_SETCURSOR, WindowFromPoint,
        },
    },
};
use windows::core::BOOL;

use crate::rfb::CursorShape;

const SUBCLASS_ID: usize = 2;

pub struct RemoteCursor {
    hwnd: HWND,
    state: Box<State>,
}

#[derive(Default)]
struct State {
    shape: Option<Arc<CursorShape>>,
    cursor: Option<HCURSOR>,
}

impl RemoteCursor {
    pub fn install(window: &Window) -> io::Result<Self> {
        let hwnd = HWND(window.get_window_handle());
        let mut state = Box::<State>::default();
        if !unsafe {
            SetWindowSubclass(
                hwnd,
                Some(cursor_message),
                SUBCLASS_ID,
                (&raw mut *state) as usize,
            )
        }
        .as_bool()
        {
            return Err(io::Error::other("could not attach the cursor handler"));
        }
        Ok(Self { hwnd, state })
    }

    pub fn show(&mut self, shape: Option<Arc<CursorShape>>) -> io::Result<()> {
        if let Some(shape) = shape
            && self
                .state
                .shape
                .as_ref()
                .is_none_or(|old| !Arc::ptr_eq(old, &shape))
        {
            let cursor = if shape.width == 0 {
                None
            } else {
                Some(make_cursor(&shape)?)
            };
            let old = std::mem::replace(&mut self.state.cursor, cursor);
            self.state.shape = Some(shape);
            let mut point = POINT::default();
            if unsafe { GetCursorPos(&mut point) }.is_ok()
                && unsafe { WindowFromPoint(point) } == self.hwnd
            {
                unsafe { SetCursor(cursor) };
            }
            if let Some(old) = old {
                let _ = unsafe { DestroyCursor(old) };
            }
        }
        Ok(())
    }
}

impl Drop for RemoteCursor {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = RemoveWindowSubclass(self.hwnd, Some(cursor_message), SUBCLASS_ID);
            }
            if let Some(cursor) = self.state.cursor {
                let _ = DestroyCursor(cursor);
            }
        }
    }
}

unsafe extern "system" fn cursor_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    reference: usize,
) -> LRESULT {
    let state = unsafe { &*(reference as *const State) };
    if message == WM_SETCURSOR && lparam.0 as u16 as u32 == HTCLIENT && state.shape.is_some() {
        unsafe { SetCursor(state.cursor) };
        return LRESULT(1);
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn make_cursor(shape: &CursorShape) -> io::Result<HCURSOR> {
    let w = usize::from(shape.width);
    let h = usize::from(shape.height);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut data = std::ptr::null_mut();
    let color = unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut data, None, 0) }
        .map_err(io::Error::other)?;
    let mask_stride = w.div_ceil(16) * 2;
    let mut mask = vec![0xff; h * mask_stride];
    let pixels = unsafe { std::slice::from_raw_parts_mut(data.cast::<u32>(), w * h) };
    for (i, pixel) in pixels.iter_mut().enumerate() {
        let (x, y) = (i % w, i / w);
        *pixel = if shape.visible_at(x, y) {
            mask[y * mask_stride + x / 8] &= !(128 >> (x % 8));
            shape.pixels[i] | 0xff00_0000
        } else {
            0
        };
    }
    let mono = unsafe { CreateBitmap(w as i32, h as i32, 1, 1, Some(mask.as_ptr().cast())) };
    let result = if mono.0.is_null() {
        Err(io::Error::last_os_error())
    } else {
        let info = ICONINFO {
            fIcon: BOOL(0),
            xHotspot: u32::from(shape.hot_x),
            yHotspot: u32::from(shape.hot_y),
            hbmMask: mono,
            hbmColor: color,
        };
        unsafe { CreateIconIndirect(&info) }
            .map(|icon| HCURSOR(icon.0))
            .map_err(io::Error::other)
    };
    unsafe {
        if !mono.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(mono.0));
        }
        let _ = DeleteObject(HGDIOBJ(color.0));
    }
    result
}
