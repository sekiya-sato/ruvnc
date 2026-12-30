//! GDI による画面の取り込み。DXGI が画像を返さないときの予備に使う。
//!
//! モニターが 1 台もつながっていない (電源を切った、信号が切れた) と、Desktop Duplication は
//! 開けてもフレームを返さないことがある。その間も GDI では画面を読める。

use std::io;

use windows::Win32::{Foundation::RECT, Graphics::Gdi::*};

/// デスクトップの `bounds` の範囲を 0x00RRGGBB で読む。カーソルは含まない。
///
/// DC は持ち越さない。UAC の画面へ移ると、前のデスクトップの DC は使えなくなるため。
pub(super) fn grab(bounds: RECT) -> io::Result<Vec<u32>> {
    let (width, height) = (bounds.right - bounds.left, bounds.bottom - bounds.top);
    if width <= 0 || height <= 0 {
        return Err(io::Error::other("empty screen area"));
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // 上の行から並べる。
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err(io::Error::other("GetDC failed"));
        }
        let memory = CreateCompatibleDC(Some(screen));
        let mut bits = std::ptr::null_mut();
        let result = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .and_then(|bitmap| {
                let previous = SelectObject(memory, bitmap.into());
                let copied = BitBlt(
                    memory,
                    0,
                    0,
                    width,
                    height,
                    Some(screen),
                    bounds.left,
                    bounds.top,
                    SRCCOPY | CAPTUREBLT,
                );
                let _ = GdiFlush();
                // DIB の画素は、ビットマップを消すまで有効。
                let pixels = copied.map(|()| {
                    std::slice::from_raw_parts(bits.cast::<u32>(), (width * height) as usize)
                        .iter()
                        .map(|pixel| pixel & 0x00ff_ffff)
                        .collect()
                });
                SelectObject(memory, previous);
                let _ = DeleteObject(bitmap.into());
                pixels
            });
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        result.map_err(io::Error::other)
    }
}
