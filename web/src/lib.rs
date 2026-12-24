//! ruVNC Web クライアントの WebAssembly 部分。WebSocket と描画は JavaScript (worker.js) が受け持ち、
//! ここでは RFB の状態機械 (`ruvnc_rfb_core::session`) を動かす。
//!
//! JavaScript との受け渡しは C の関数呼び出しで行う。バイト列は `inbox` に書いてから長さを渡し、
//! 結果は `*_ptr` と `*_len` で WebAssembly のメモリーから読む。メモリーは呼び出しのたびに
//! 移動しうるため、JavaScript は読むたびにビューを作り直す。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;

use ruvnc_rfb_core::session::{ClientSession, Event, SessionOptions};
use ruvnc_rfb_core::{Password, Rect};

#[derive(Default)]
struct State {
    session: Option<ClientSession>,
    /// JavaScript から渡すバイト列 (受信データ、パスワード、文字列)。
    inbox: Vec<u8>,
    /// サーバーへ送るバイト列。
    output: Vec<u8>,
    events: VecDeque<Event>,
    /// 最後のイベントやエラーの文字列 (UTF-8)。
    text: Vec<u8>,
    /// 描き変わった範囲の RGBA。
    region: Vec<u8>,
    region_rect: Option<Rect>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with(|state| f(&mut state.borrow_mut()))
}

impl State {
    /// セッションの出力とイベントを集める。
    fn collect(&mut self) {
        if let Some(session) = &mut self.session {
            self.output.extend(session.take_output());
            self.events.extend(session.take_events());
        }
    }

    fn fail(&mut self, error: impl std::fmt::Display) -> i32 {
        self.text = error.to_string().into_bytes();
        -1
    }
}

/// `inbox` を `len` バイトにして、その先頭を返す。JavaScript はここへ書き込む。
#[unsafe(no_mangle)]
pub extern "C" fn inbox(len: usize) -> *mut u8 {
    with(|state| {
        state.inbox.clear();
        state.inbox.resize(len, 0);
        state.inbox.as_mut_ptr()
    })
}

fn millis(now: f64) -> Duration {
    Duration::from_secs_f64(now.max(0.0) / 1000.0)
}

/// 接続を始める。パスワードは `inbox` の先頭 `password_len` バイト、`quality` は 0～9 (負なら可逆)。
/// `adaptive` が 0 でなければ、回線に合わせて `quality` を上限に画質を下げる。
#[unsafe(no_mangle)]
pub extern "C" fn open(password_len: usize, quality: i32, adaptive: i32) -> i32 {
    with(|state| {
        let password = match Password::new(&state.inbox[..password_len.min(state.inbox.len())]) {
            Ok(password) => password,
            Err(error) => return state.fail(error),
        };
        state.inbox.fill(0);
        let quality = u8::try_from(quality).ok();
        let options = SessionOptions {
            quality,
            adaptive_quality: adaptive != 0 && quality.is_some(),
            ..SessionOptions::default()
        };
        match ClientSession::new(password, options) {
            Ok(session) => {
                *state = State {
                    session: Some(session),
                    ..State::default()
                };
                0
            }
            Err(error) => state.fail(error),
        }
    })
}

/// `inbox` の先頭 `len` バイトをサーバーから届いたデータとして処理する。失敗したら -1。
/// 1 なら処理の残りがある。`output` を送ってから、長さ 0 で呼び直す。
/// `now` は `performance.now()` (ミリ秒) で、回線の推定に使う。
#[unsafe(no_mangle)]
pub extern "C" fn receive(len: usize, now: f64) -> i32 {
    with(|state| {
        let Some(session) = &mut state.session else {
            return state.fail("not connected");
        };
        let result =
            session.receive_until_request(&state.inbox[..len.min(state.inbox.len())], millis(now));
        state.collect();
        match result {
            Ok(more) => i32::from(more),
            Err(error) => state.fail(error),
        }
    })
}

/// 描画を始める時刻 (`active` = 1) と、処理や描画を終えた時刻 (0) を知らせる。
/// 回線の推定に、この端末の処理の時間を含めないため。
#[unsafe(no_mangle)]
pub extern "C" fn busy(active: i32, now: f64) {
    with(|state| {
        if let Some(session) = &mut state.session {
            if active != 0 {
                session.busy(millis(now));
            } else {
                session.idle(millis(now));
            }
        }
    })
}

/// 間隔を空けていた更新の要求を、送ってよい時刻なら送る。まだなら待つミリ秒、なければ -1。
#[unsafe(no_mangle)]
pub extern "C" fn tick(now: f64) -> f64 {
    with(|state| {
        let wait = state.session.as_mut().and_then(|s| s.tick(millis(now)));
        state.collect();
        wait.map_or(-1.0, |wait| wait.as_secs_f64() * 1000.0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn close() {
    with(|state| *state = State::default());
}

#[unsafe(no_mangle)]
pub extern "C" fn output_ptr() -> *const u8 {
    with(|state| state.output.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn output_len() -> usize {
    with(|state| state.output.len())
}

#[unsafe(no_mangle)]
pub extern "C" fn output_clear() {
    with(|state| state.output.clear());
}

/// 次のイベント。0 なし、1 接続完了、2 大きさの変更、3 画面更新、4 カーソル、5 ベル、
/// 6 サーバーのクリップボード、7 仮想デスクトップの一覧 (名前を改行でつないだもの)、
/// 8 画質の自動調整。1、6、7 の文字列は `text_ptr` で読む。
#[unsafe(no_mangle)]
pub extern "C" fn next_event() -> i32 {
    with(|state| match state.events.pop_front() {
        None => 0,
        Some(Event::Connected { name, .. }) => {
            state.text = name.into_bytes();
            1
        }
        Some(Event::Resized { .. }) => 2,
        Some(Event::Frame) => 3,
        Some(Event::Cursor) => 4,
        Some(Event::Bell) => 5,
        Some(Event::ServerText(text)) => {
            state.text = text.into_bytes();
            6
        }
        Some(Event::Desktops) => {
            let names = state
                .session
                .as_ref()
                .and_then(|s| s.desktops())
                .map(|list| list.names.join("\n"))
                .unwrap_or_default();
            state.text = names.into_bytes();
            7
        }
        Some(Event::Quality(_)) => 8,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn text_ptr() -> *const u8 {
    with(|state| state.text.as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn text_len() -> usize {
    with(|state| state.text.len())
}

#[unsafe(no_mangle)]
pub extern "C" fn width() -> u32 {
    with(|state| state.session.as_ref().map_or(0, |s| u32::from(s.width())))
}

#[unsafe(no_mangle)]
pub extern "C" fn height() -> u32 {
    with(|state| state.session.as_ref().map_or(0, |s| u32::from(s.height())))
}

/// 前回から描き変わった範囲を RGBA にする。範囲がなければ 0、あれば 1。
#[unsafe(no_mangle)]
pub extern "C" fn take_region() -> i32 {
    with(|state| {
        let State {
            session,
            region,
            region_rect,
            ..
        } = state;
        let Some(session) = session else {
            return 0;
        };
        let Some(rect) = session.take_dirty() else {
            return 0;
        };
        let stride = usize::from(session.width());
        region.clear();
        region.reserve(rect.area() * 4);
        for row in rect.rows(stride, session.pixels()) {
            for &pixel in row {
                let [_, r, g, b] = pixel.to_be_bytes();
                region.extend_from_slice(&[r, g, b, 255]);
            }
        }
        *region_rect = Some(rect);
        1
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn region_ptr() -> *const u8 {
    with(|state| state.region.as_ptr())
}

/// `take_region` の範囲。0 x、1 y、2 幅、3 高さ。
#[unsafe(no_mangle)]
pub extern "C" fn region(index: u32) -> u32 {
    with(|state| {
        state.region_rect.map_or(0, |rect| {
            u32::from([rect.x, rect.y, rect.width, rect.height][index as usize % 4])
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cursor_ptr() -> *const u8 {
    with(|state| {
        state
            .session
            .as_ref()
            .map_or(std::ptr::null(), |s| s.cursor().rgba.as_ptr())
    })
}

/// カーソルの形。0 幅、1 高さ、2 ホットスポットの x、3 y。
#[unsafe(no_mangle)]
pub extern "C" fn cursor(index: u32) -> u32 {
    with(|state| {
        state.session.as_ref().map_or(0, |s| {
            let c = s.cursor();
            u32::from([c.width, c.height, c.hot_x, c.hot_y][index as usize % 4])
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn pointer(x: u32, y: u32, buttons: u32) {
    with(|state| {
        if let Some(session) = &mut state.session {
            let clamp = |value: u32| value.min(u32::from(u16::MAX)) as u16;
            session.pointer(clamp(x), clamp(y), buttons as u8);
        }
        state.collect();
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn key(keysym: u32, down: i32) {
    with(|state| {
        if let Some(session) = &mut state.session {
            session.key(keysym, down != 0);
        }
        state.collect();
    });
}

/// `inbox` の先頭 `len` バイト (UTF-8) をクリップボードとして送る。送れなければ 0。
#[unsafe(no_mangle)]
pub extern "C" fn cut_text(len: usize) -> i32 {
    with(|state| {
        let text = String::from_utf8_lossy(&state.inbox[..len.min(state.inbox.len())]).into_owned();
        let sent = state
            .session
            .as_mut()
            .is_some_and(|session| session.cut_text(&text));
        state.collect();
        i32::from(sent)
    })
}

/// 表示中の仮想デスクトップの番号。分からなければ -1。
#[unsafe(no_mangle)]
pub extern "C" fn desktop_current() -> i32 {
    with(|state| {
        state
            .session
            .as_ref()
            .and_then(|s| s.desktops())
            .and_then(|list| list.current)
            .map_or(-1, |index| index as i32)
    })
}

/// 仮想デスクトップを切り替える。切り替えのキーを送ったら 1。
#[unsafe(no_mangle)]
pub extern "C" fn switch_desktop(index: u32) -> i32 {
    with(|state| {
        let sent = state
            .session
            .as_mut()
            .is_some_and(|s| s.switch_desktop(index as usize));
        state.collect();
        i32::from(sent)
    })
}

/// 回線の推定 (kbit/s)。まだなければ -1。
#[unsafe(no_mangle)]
pub extern "C" fn link_kbps() -> f64 {
    with(|state| {
        state
            .session
            .as_ref()
            .and_then(|s| s.link_kbps())
            .unwrap_or(-1.0)
    })
}

/// 間引いている更新の頻度 (回/s)。間引いていなければ -1。
#[unsafe(no_mangle)]
pub extern "C" fn paced_rate() -> f64 {
    with(|state| {
        state
            .session
            .as_ref()
            .and_then(|s| s.paced_rate())
            .unwrap_or(-1.0)
    })
}

/// いま要求している JPEG の画質。可逆なら -1。
#[unsafe(no_mangle)]
pub extern "C" fn quality() -> i32 {
    with(|state| {
        state
            .session
            .as_ref()
            .and_then(|s| s.quality())
            .map_or(-1, i32::from)
    })
}

/// JPEG の画質 (自動調整では上限) を変える。負なら可逆圧縮だけ。
#[unsafe(no_mangle)]
pub extern "C" fn set_quality(quality: i32, adaptive: i32) -> i32 {
    with(|state| {
        let quality = u8::try_from(quality).ok();
        let result = match &mut state.session {
            Some(session) => session.set_quality(quality, adaptive != 0 && quality.is_some()),
            None => Ok(()),
        };
        state.collect();
        match result {
            Ok(()) => 0,
            Err(error) => state.fail(error),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn request_full_update() {
    with(|state| {
        if let Some(session) = &mut state.session {
            session.request_full_update();
        }
        state.collect();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(bytes: &[u8]) {
        let ptr = inbox(bytes.len());
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
    }

    fn take_output() -> Vec<u8> {
        let bytes = unsafe { std::slice::from_raw_parts(output_ptr(), output_len()) }.to_vec();
        output_clear();
        bytes
    }

    #[test]
    fn exports_drive_the_handshake() {
        write(b"testvnc");
        assert_eq!(open(7, 6, 1), 0);
        write(b"RFB 003.008\n");
        assert_eq!(receive(12, 0.0), 0);
        assert_eq!(take_output(), b"RFB 003.008\n");
        write(&[1, 1]);
        assert_eq!(receive(2, 1.0), -1);
        let message = unsafe { std::slice::from_raw_parts(text_ptr(), text_len()) };
        assert_eq!(message, b"server does not offer VNC Authentication");
        close();
        write(b"");
        assert_eq!(open(0, -1, 0), -1);
    }
}
