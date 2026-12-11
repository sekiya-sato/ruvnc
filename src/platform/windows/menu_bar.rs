//! ビューアーのメニューバーをアイコンで描き、マウスを乗せた項目の説明を出す。
//!
//! アイコンは Windows 標準のアイコンフォント (Windows 11 は Segoe Fluent Icons、
//! Windows 10 は Segoe MDL2 Assets。字形の番号は共通) で描く。

use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM},
    Graphics::Gdi::{
        CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_GRAYTEXT, COLOR_HIGHLIGHT,
        COLOR_HIGHLIGHTTEXT, COLOR_MENUBAR, COLOR_MENUHILIGHT, COLOR_MENUTEXT, CreateFontIndirectW,
        CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DT_CENTER, DT_LEFT, DT_NOPREFIX,
        DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FF_DONTCARE, FW_NORMAL, FillRect,
        GetDC, GetSysColor, GetSysColorBrush, GetTextExtentPoint32W, GetTextFaceW, HDC, HFONT,
        HGDIOBJ, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    },
    UI::{
        Controls::{
            DRAWITEMSTRUCT, ICC_BAR_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
            ODS_HOTLIGHT, ODS_SELECTED, TOOLTIPS_CLASSW, TTF_ABSOLUTE, TTF_TRACK, TTM_ADDTOOLW,
            TTM_SETMAXTIPWIDTH, TTM_TRACKACTIVATE, TTM_TRACKPOSITION, TTM_UPDATETIPTEXTW,
            TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
        },
        HiDpi::SystemParametersInfoForDpi,
        WindowsAndMessaging::{
            CW_USEDEFAULT, CreateWindowExW, DestroyWindow, NONCLIENTMETRICSW,
            SPI_GETNONCLIENTMETRICS, SendMessageW, WINDOW_STYLE, WS_EX_TOPMOST, WS_POPUP,
        },
    },
};
use windows::core::{PCWSTR, PWSTR, w};

/// 項目の見た目。切り替え式の項目はオンなら色を付け、オフなら薄くする。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Look {
    Normal,
    On,
    Off,
}

/// DPI ごとのフォント。
pub(super) struct Fonts {
    dpi: u32,
    glyph: HFONT,
    text: HFONT,
}

impl Fonts {
    pub(super) fn new(dpi: u32) -> Self {
        let size = -(16 * dpi as i32 / 96);
        let glyph = [w!("Segoe Fluent Icons"), w!("Segoe MDL2 Assets")]
            .into_iter()
            .map(|face| (face, icon_font(face, size)))
            .find(|&(face, font)| has_face(font, face))
            .map_or_else(
                || icon_font(w!("Segoe MDL2 Assets"), size),
                |(_, font)| font,
            );
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        let text = unsafe {
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                metrics.cbSize,
                Some((&raw mut metrics).cast()),
                0,
                dpi,
            )
        }
        .ok()
        .map(|()| unsafe { CreateFontIndirectW(&metrics.lfMenuFont) })
        .unwrap_or_default();
        Self { dpi, glyph, text }
    }

    pub(super) fn dpi(&self) -> u32 {
        self.dpi
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for font in [self.glyph, self.text] {
            if !font.is_invalid() {
                let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
            }
        }
    }
}

fn icon_font(face: PCWSTR, size: i32) -> HFONT {
    unsafe {
        CreateFontW(
            size,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            FF_DONTCARE.0 as u32,
            face,
        )
    }
}

/// GDI は無いフォントを黙って別のフォントに置き換えるため、選ばれた書体名で確かめる。
fn has_face(font: HFONT, face: PCWSTR) -> bool {
    if font.is_invalid() {
        return false;
    }
    let dc = unsafe { GetDC(None) };
    let previous = unsafe { SelectObject(dc, HGDIOBJ(font.0)) };
    let mut name = [0_u16; 64];
    let length = unsafe { GetTextFaceW(dc, Some(&mut name)) };
    unsafe {
        SelectObject(dc, previous);
        ReleaseDC(None, dc);
    }
    let expected = unsafe { face.as_wide() };
    let found = name[..(length.max(1) as usize - 1).min(name.len())]
        .split(|&unit| unit == 0)
        .next()
        .unwrap_or_default();
    let matches = found == expected;
    if !matches {
        let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
    }
    matches
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn text_width(dc: HDC, font: HFONT, text: &[u16]) -> i32 {
    let previous = unsafe { SelectObject(dc, HGDIOBJ(font.0)) };
    let mut size = Default::default();
    let _ = unsafe { GetTextExtentPoint32W(dc, text, &mut size) };
    unsafe { SelectObject(dc, previous) };
    size.cx
}

/// メニューバーの項目の幅 (アイコンと、文字を添えるなら倍率 "000%" の幅)。
/// 文字が変わるたびに測り直さなくてよいよう、文字の幅は固定で取る。
pub(super) fn measure(hwnd: HWND, fonts: &Fonts, labeled: bool) -> u32 {
    let scale = |value: i32| value * fonts.dpi as i32 / 96;
    let mut width = scale(34);
    if labeled {
        let dc = unsafe { GetDC(Some(hwnd)) };
        width += text_width(dc, fonts.text, &wide("000%")) + scale(4);
        unsafe { ReleaseDC(Some(hwnd), dc) };
    }
    width as u32
}

pub(super) fn draw(
    item: &DRAWITEMSTRUCT,
    fonts: &Fonts,
    glyph: char,
    label: Option<&str>,
    look: Look,
) {
    let dc = item.hDC;
    let rect = item.rcItem;
    let hot = item.itemState.0 & (ODS_SELECTED.0 | ODS_HOTLIGHT.0) != 0;
    unsafe {
        if hot {
            FillRect(dc, &rect, GetSysColorBrush(COLOR_MENUHILIGHT));
        } else {
            FillRect(dc, &rect, GetSysColorBrush(COLOR_MENUBAR));
            if look == Look::On {
                // 選択色を薄めた地でオンを示す。
                let tint = CreateSolidBrush(COLORREF(blend(
                    GetSysColor(COLOR_MENUBAR),
                    GetSysColor(COLOR_HIGHLIGHT),
                    0.3,
                )));
                let inset = (2 * fonts.dpi / 96) as i32;
                let inner = RECT {
                    left: rect.left + inset,
                    top: rect.top + inset,
                    right: rect.right - inset,
                    bottom: rect.bottom - inset,
                };
                FillRect(dc, &inner, tint);
                let _ = DeleteObject(HGDIOBJ(tint.0));
            }
        }
        let color = if hot {
            GetSysColor(COLOR_HIGHLIGHTTEXT)
        } else if look == Look::Off {
            GetSysColor(COLOR_GRAYTEXT)
        } else {
            GetSysColor(COLOR_MENUTEXT)
        };
        SetTextColor(dc, COLORREF(color));
        SetBkMode(dc, TRANSPARENT);
        let icon_width = (34 * fonts.dpi / 96) as i32;
        let mut icon = RECT {
            right: rect.left + icon_width,
            ..rect
        };
        let previous = SelectObject(dc, HGDIOBJ(fonts.glyph.0));
        let mut symbol = [0_u16; 2];
        DrawTextW(
            dc,
            glyph.encode_utf16(&mut symbol),
            &mut icon,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        if let Some(label) = label {
            SelectObject(dc, HGDIOBJ(fonts.text.0));
            let mut area = RECT {
                left: icon.right - (4 * fonts.dpi / 96) as i32,
                ..rect
            };
            DrawTextW(
                dc,
                &mut wide(label),
                &mut area,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        SelectObject(dc, previous);
    }
}

fn blend(base: u32, accent: u32, amount: f32) -> u32 {
    let channel = |shift: u32| {
        let [a, b] = [base, accent].map(|color| ((color >> shift) & 0xff) as f32);
        ((a + (b - a) * amount).round() as u32) << shift
    };
    channel(0) | channel(8) | channel(16)
}

/// メニューバーの項目の説明。マウスの位置に合わせて手動で出し入れする。
pub(super) struct Tooltip {
    window: HWND,
    owner: HWND,
    text: Vec<u16>,
}

impl Tooltip {
    pub(super) fn new(owner: HWND) -> Option<Self> {
        // ツールチップのウィンドウクラスはコモンコントロールの初期化で登録される。
        let controls = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES,
        };
        let _ = unsafe { InitCommonControlsEx(&controls) };
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST,
                TOOLTIPS_CLASSW,
                None,
                WS_POPUP | WINDOW_STYLE(TTS_NOPREFIX | TTS_ALWAYSTIP),
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                Some(owner),
                None,
                None,
                None,
            )
        }
        .ok()?;
        let mut tooltip = Self {
            window,
            owner,
            text: vec![0],
        };
        let info = tooltip.info();
        unsafe {
            SendMessageW(
                window,
                TTM_ADDTOOLW,
                None,
                Some(LPARAM((&raw const info) as isize)),
            );
            SendMessageW(window, TTM_SETMAXTIPWIDTH, None, Some(LPARAM(480)));
        }
        Some(tooltip)
    }

    fn info(&mut self) -> TTTOOLINFOW {
        TTTOOLINFOW {
            cbSize: size_of::<TTTOOLINFOW>() as u32,
            uFlags: TTF_TRACK | TTF_ABSOLUTE,
            hwnd: self.owner,
            uId: 1,
            lpszText: PWSTR(self.text.as_mut_ptr()),
            ..Default::default()
        }
    }

    /// `item` (画面座標) の下に `text` を出す。
    pub(super) fn show(&mut self, item: RECT, text: &str) {
        self.text = text.encode_utf16().chain(Some(0)).collect();
        let info = self.info();
        let position = (item.left as u16 as u32) | ((item.bottom + 2) as u16 as u32) << 16;
        unsafe {
            SendMessageW(
                self.window,
                TTM_UPDATETIPTEXTW,
                None,
                Some(LPARAM((&raw const info) as isize)),
            );
            SendMessageW(
                self.window,
                TTM_TRACKPOSITION,
                None,
                Some(LPARAM(position as isize)),
            );
            SendMessageW(
                self.window,
                TTM_TRACKACTIVATE,
                Some(WPARAM(1)),
                Some(LPARAM((&raw const info) as isize)),
            );
        }
    }

    pub(super) fn hide(&mut self) {
        let info = self.info();
        unsafe {
            SendMessageW(
                self.window,
                TTM_TRACKACTIVATE,
                Some(WPARAM(0)),
                Some(LPARAM((&raw const info) as isize)),
            );
        }
    }
}

impl Drop for Tooltip {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

#[cfg(test)]
mod tests {
    use super::blend;

    #[test]
    fn blend_mixes_each_channel() {
        assert_eq!(blend(0x00ff_ffff, 0x0000_0000, 0.5), 0x0080_8080);
        assert_eq!(blend(0x0010_2030, 0x0010_2030, 0.3), 0x0010_2030);
    }
}
