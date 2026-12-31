//! 入力デスクトップ (Default / UAC の Winlogon) に追従する画面取得。
//!
//! LocalSystem の補助プロセスからのみ Winlogon デスクトップを開ける。デスクトップが切り替わったら
//! 画面取得を止めて最後の画面を保持し、切り替え先で取得を開き直してから全画面を再描画する。
//! 取得できない間も接続は維持し、静止画のまま復帰を待つ。

use std::{
    cell::RefCell,
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::{HANDLE, RECT},
    System::{
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop,
            GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
        },
        Threading::GetCurrentThreadId,
    },
};

use super::Capture;
use super::capture::{GDI_OPEN_WAIT, is_desktop_access_lost, output_bounds, output_size};
use super::input::{Injector, KEEP_AWAKE, wake_display};
use crate::rfb::{CursorShape, Damage, Desktop, Input};

const GENERIC_ALL: u32 = 0x1000_0000;
const CHECK_INTERVAL: Duration = Duration::from_millis(100);
const RETRY_INTERVAL: Duration = Duration::from_millis(250);

struct ThreadDesktop {
    handle: HDESK,
    name: String,
}

thread_local! {
    static CURRENT: RefCell<Option<ThreadDesktop>> = const { RefCell::new(None) };
}

fn desktop_name(desktop: HDESK) -> Option<String> {
    let mut buffer = [0u16; 128];
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * 2) as u32,
            None,
        )
    }
    .ok()?;
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

fn thread_desktop_name() -> Option<String> {
    CURRENT
        .with(|current| current.borrow().as_ref().map(|d| d.name.clone()))
        .or_else(|| {
            unsafe { GetThreadDesktop(GetCurrentThreadId()) }
                .ok()
                .and_then(desktop_name)
        })
}

/// 呼び出しスレッドを現在の入力デスクトップへ移す。切り替えたときは新しい名前を返す。
fn follow_input_desktop() -> Option<String> {
    let input = unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(GENERIC_ALL),
        )
    }
    .ok()?;
    let name = desktop_name(input);
    if name.is_none() || name == thread_desktop_name() {
        let _ = unsafe { CloseDesktop(input) };
        return None;
    }
    let name = name.unwrap();
    if let Err(error) = unsafe { SetThreadDesktop(input) } {
        crate::log_error!("UAC: SetThreadDesktop({name}): {error}");
        let _ = unsafe { CloseDesktop(input) };
        return None;
    }
    CURRENT.with(|current| {
        if let Some(old) = current.borrow_mut().replace(ThreadDesktop {
            handle: input,
            name: name.clone(),
        }) {
            let _ = unsafe { CloseDesktop(old.handle) };
        }
    });
    Some(name)
}

pub struct SecureCapture {
    capture: Option<Capture>,
    view_only: bool,
    allow_sas: bool,
    display: Option<u32>,
    size: (u16, u16),
    frozen: Vec<u32>,
    cursor: Option<Arc<CursorShape>>,
    next_check: Instant,
    next_open: Instant,
    /// 最後に記録した開き直しの失敗。同じログを繰り返さないために使う。
    open_error: String,
    /// 今のデスクトップで取り込めなくなった時刻。続くときは GDI に切り替える。
    stopped: Instant,
    desktop: String,
    /// 画面を取り込めない間に入力を送る。消灯中の画面を操作で起こすために使う。
    fallback: Option<Injector>,
    desktops: super::DesktopList,
}

impl SecureCapture {
    pub fn open(view_only: bool, allow_sas: bool, display: Option<u32>) -> io::Result<Self> {
        follow_input_desktop();
        let desktop = thread_desktop_name().unwrap_or_else(|| "Default".into());
        let (capture, size, frozen) =
            match Capture::open_waking(view_only, allow_sas, display, true) {
                Ok(capture) => {
                    let size = capture.size();
                    (Some(capture), size, Vec::new())
                }
                // 接続開始時に UAC やロック画面で取得できない場合も、接続を切らずに黒画面で復帰を待つ。
                Err(error) if is_desktop_access_lost(&error) => {
                    let size = output_size(display)?;
                    crate::log_error!("UAC: capture unavailable on {desktop}: {error}; waiting");
                    let black = vec![0; usize::from(size.0) * usize::from(size.1)];
                    (None, size, black)
                }
                Err(error) => return Err(error),
            };
        Ok(Self {
            size,
            capture,
            view_only,
            allow_sas,
            display,
            frozen,
            cursor: None,
            next_check: Instant::now() + CHECK_INTERVAL,
            next_open: Instant::now(),
            open_error: String::new(),
            stopped: Instant::now(),
            desktop,
            fallback: None,
            desktops: super::DesktopList::default(),
        })
    }

    fn fallback_injector(&mut self) -> Option<&mut Injector> {
        if self.view_only {
            return None;
        }
        if self.fallback.is_none() {
            self.fallback = output_bounds(self.display)
                .and_then(|bounds: RECT| Injector::new(bounds, self.allow_sas))
                .ok();
        }
        self.fallback.as_mut()
    }

    fn check_desktop(&mut self) {
        let now = Instant::now();
        if now < self.next_check {
            return;
        }
        self.next_check = now + CHECK_INTERVAL;
        if let Some(name) = follow_input_desktop() {
            crate::log_error!(
                "UAC: input desktop {} -> {name}; pausing capture",
                self.desktop
            );
            self.desktop = name;
            self.pause(now);
        }
    }

    fn pause(&mut self, resume_at: Instant) {
        if let Some(capture) = self.capture.take() {
            if !capture.pixels().is_empty() {
                self.frozen = capture.pixels().to_vec();
                self.size = capture.size();
            }
            if let Some(cursor) = capture.cursor() {
                self.cursor = Some(cursor.clone());
            }
        }
        self.next_open = resume_at;
        self.stopped = Instant::now();
    }
}

impl Desktop for SecureCapture {
    fn release_input(&mut self) {
        if let Some(capture) = &mut self.capture {
            capture.release_input();
        }
        if let Some(fallback) = &mut self.fallback {
            fallback.release();
        }
    }

    fn size(&self) -> (u16, u16) {
        // 取り込み中は解像度の変更に追従する。サーバーが DesktopSize で相手に知らせる。
        self.capture.as_ref().map_or(self.size, Capture::size)
    }

    fn name(&self) -> &str {
        concat!("ruVNC Desktop ", env!("CARGO_PKG_VERSION"))
    }

    fn pixels(&self) -> &[u32] {
        match &self.capture {
            Some(capture) if !capture.pixels().is_empty() => capture.pixels(),
            _ => &self.frozen,
        }
    }

    fn damage(&self) -> Option<&Damage> {
        self.capture.as_ref().and_then(Capture::damage)
    }

    fn cursor(&self) -> Option<&Arc<CursorShape>> {
        self.capture
            .as_ref()
            .and_then(Capture::cursor)
            .or(self.cursor.as_ref())
    }

    fn refresh(&mut self) -> io::Result<bool> {
        self.check_desktop();
        if self.capture.is_none() {
            wake_display(KEEP_AWAKE);
            let now = Instant::now();
            if now < self.next_open {
                return Ok(false);
            }
            // DXGI に拒否され続けても、GDI では画面を読めることがある (UltraVNC で映る状態)。
            let opened = match Capture::open(self.view_only, self.allow_sas, self.display) {
                Err(error) if now.duration_since(self.stopped) >= GDI_OPEN_WAIT => {
                    Capture::open_gdi(self.view_only, self.allow_sas, self.display, &error)
                        .map_err(|gdi| io::Error::other(format!("{error}; GDI: {gdi}")))
                }
                opened => opened,
            };
            match opened {
                Ok(capture) => {
                    crate::log_error!("UAC: capture resumed on {}", self.desktop);
                    if capture.size() != self.size {
                        // 停止中に解像度が変わった。古い画像は新しい大きさに合わないので捨てる。
                        let (width, height) = capture.size();
                        crate::log_error!("UAC: desktop size is now {width}x{height}");
                        self.size = (width, height);
                        self.frozen = vec![0; usize::from(width) * usize::from(height)];
                    }
                    self.fallback = None;
                    self.open_error.clear();
                    self.capture = Some(capture);
                }
                Err(error) => {
                    let error = error.to_string();
                    if self.open_error != error {
                        crate::log_error!(
                            "UAC: capture unavailable on {}: {error}; retrying",
                            self.desktop
                        );
                        self.open_error = error;
                    }
                    self.next_open = now + RETRY_INTERVAL;
                    return Ok(false);
                }
            }
        }
        match self.capture.as_mut().unwrap().refresh() {
            Ok(changed) => Ok(changed),
            Err(error) => {
                crate::log_error!("UAC: capture error on {}: {error}; reopening", self.desktop);
                self.pause(Instant::now() + Duration::from_millis(100));
                Ok(false)
            }
        }
    }

    fn resync(&mut self) -> bool {
        match &mut self.capture {
            Some(capture) => capture.resync(),
            None => {
                // UAC などで止めている間は、次の取り込みで開き直しをすぐ試す。
                self.next_open = Instant::now();
                false
            }
        }
    }

    fn clipboard(&self) -> Option<crate::rfb::ClipboardAccess> {
        Some(crate::rfb::ClipboardAccess {
            local: super::clipboard_hub()?,
            writable: !self.view_only,
        })
    }

    fn virtual_desktops(&mut self) -> Option<crate::rfb::VirtualDesktops> {
        (!self.view_only).then(|| self.desktops.read()).flatten()
    }

    fn input(&mut self, event: Input) -> io::Result<()> {
        self.check_desktop();
        if let Some(capture) = &mut self.capture {
            if let Err(error) = capture.input(event) {
                // 切り替え直後の拒否では接続を切らない。
                crate::log_error!("UAC: input rejected on {}: {error}", self.desktop);
            }
        } else if let Some(fallback) = self.fallback_injector() {
            // 取り込めない間も入力は送る。消灯やロックの画面を操作で起こすため。
            let _ = fallback.apply(event);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DXGI に拒否される PC でも画面が届くことを、実機で確かめる。
    #[test]
    #[ignore = "ログオン中のデスクトップが必要"]
    fn a_visible_desktop_is_captured() {
        let started = Instant::now();
        let mut capture = SecureCapture::open(true, false, None).unwrap();
        while started.elapsed() < Duration::from_secs(10) {
            capture.refresh().unwrap();
            let visible = capture.pixels().iter().filter(|&&pixel| pixel != 0).count();
            if visible > 0 {
                println!(
                    "{visible} visible pixels of {:?} after {:?}",
                    capture.size(),
                    started.elapsed()
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        panic!("the screen stayed black");
    }
}
