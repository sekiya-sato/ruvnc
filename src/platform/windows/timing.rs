//! 待ち時間を短く保つための部品。

use std::{io, time::Duration};

use windows::Win32::{
    Foundation::HANDLE,
    Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod},
    System::Threading::{CreateEventW, SetEvent},
    UI::WindowsAndMessaging::{
        MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS, MsgWaitForMultipleObjectsEx, QS_ALLINPUT,
    },
};

use super::process::Handle;

/// 生きている間、Windows のタイマーの刻みを 1 ms にする。
///
/// 既定の刻みは約 15.6 ms で、`recv_timeout(5ms)` なども約 16 ms 待つ。画面の変化を
/// 数 ms ごとに調べる間だけ使う。
pub struct FineTimer(bool);

impl FineTimer {
    pub fn start() -> Self {
        Self(unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR)
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        if self.0 {
            unsafe { timeEndPeriod(1) };
        }
    }
}

/// 別のスレッドからウィンドウのスレッドを起こす合図。
pub struct Wake(Handle);

// イベントのハンドルは、どのスレッドから使ってもよい。
unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}

impl Wake {
    pub fn new() -> io::Result<Self> {
        let event = unsafe { CreateEventW(None, false, false, None) }.map_err(io::Error::other)?;
        Ok(Self(Handle(event)))
    }

    pub fn set(&self) {
        let _ = unsafe { SetEvent(self.0.0) };
    }

    /// 合図かウィンドウのメッセージが来るまで、長くても `timeout` だけ待つ。
    pub fn wait_or_message(&self, timeout: Duration) {
        let events: [HANDLE; 1] = [self.0.0];
        unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&events),
                timeout.as_millis() as u32,
                QS_ALLINPUT,
                MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS(0),
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Instant};

    #[test]
    fn a_signal_ends_the_wait_early() {
        let wake = Arc::new(Wake::new().unwrap());
        // 待つ前の合図も失わない。
        wake.set();
        let started = Instant::now();
        wake.wait_or_message(Duration::from_secs(5));
        let other = wake.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            other.set();
        });
        wake.wait_or_message(Duration::from_secs(5));
        thread.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
