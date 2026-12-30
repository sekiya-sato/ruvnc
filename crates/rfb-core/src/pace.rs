//! 回線の推定、更新を要求する間隔、JPEG の画質の自動調整。時刻は呼び出し側が渡す
//! (`now` は任意の起点からの経過時間)。exe のビューアと Web クライアントで共有する。

use std::time::Duration;

/// Screen updates may use this share of the measured link speed. The rest stays free,
/// so audio and input are not queued behind a frame in the router.
pub const LINK_SHARE: f64 = 0.75;
/// Links measured faster than this are not paced: a LAN frame is limited by capture and
/// encoding, which the measurement cannot tell apart from the network.
pub const PACE_BELOW_KBPS: f64 = 50_000.0;
/// Updates smaller than this arrive in one read and say nothing about the link.
pub const MEASURE_MIN_BYTES: u64 = 32 * 1024;
/// The adaptive JPEG quality changes at most this often.
pub const QUALITY_HOLD: Duration = Duration::from_secs(10);
/// Request intervals the pacer chooses from: 60, 30, 25, 20, 15, 12, 10, 8, 6, 5, 4, 3, 2.5,
/// 2, 1.5 and 1 updates/s. A steady rate looks smoother than one that follows each frame's
/// size.
pub const PACE_STEPS_MS: [u64; 16] = [
    16, 33, 40, 50, 66, 83, 100, 125, 166, 200, 250, 333, 400, 500, 666, 1000,
];
/// A faster rate is taken only when the average frame fits in this share of its interval.
pub const PACE_HEADROOM: f64 = 0.9;
/// A faster rate must fit this long before it is taken; slower rates apply at once.
pub const PACE_RAISE_AFTER: Duration = Duration::from_secs(1);

/// 更新の間隔がこれより長い回線では、要求を先行させない。
pub const OVERLAP_MAX_INTERVAL: Duration = Duration::from_millis(66);

/// Link speed estimated from the time spent waiting for update data, smoothed like the
/// UltraVNC viewer (ClientConnection, avg_kbitsPerSecond).
#[derive(Default)]
pub struct LinkSpeed {
    pub kbps: Option<f64>,
    pub samples: u32,
}

impl LinkSpeed {
    pub fn record(&mut self, bytes: u64, waited: Duration) {
        if bytes < MEASURE_MIN_BYTES {
            return;
        }
        // At most 1 Gbit/s, so an update read entirely from buffers stays finite.
        let seconds = waited.as_secs_f64().max(bytes as f64 * 8.0 / 1e9);
        let sample = bytes as f64 * 0.008 / seconds;
        self.kbps = Some(match self.kbps {
            None => sample,
            Some(average) if sample >= average / 2.0 && sample <= average * 1.5 => {
                (average + sample) / 2.0
            }
            Some(average) => (average * 3.0 + sample) / 4.0,
        });
        self.samples += 1;
    }
}

/// Chooses a steady update rate that the measured link can carry. Updates in between are
/// skipped: the server always answers with the screen as it is when the request arrives.
#[derive(Default)]
pub struct FramePacer {
    /// Average update size in bytes.
    pub frame_bytes: Option<f64>,
    /// Index into PACE_STEPS_MS; None while the link is fast or not measured yet.
    pub step: Option<usize>,
    /// Since when a faster step has fitted.
    faster_since: Option<Duration>,
    /// 直前の更新のバイト数。
    last_bytes: f64,
    /// 直近の更新が平均よりずっと小さいときの、そのバイト量に見合う間隔。
    light: Option<Duration>,
}

impl FramePacer {
    /// Records an update and returns the interval between requests, if pacing applies.
    pub fn record(&mut self, bytes: u64, kbps: Option<f64>, now: Duration) -> Option<Duration> {
        let bytes = bytes as f64;
        let recent = bytes.max(std::mem::replace(&mut self.last_bytes, bytes));
        self.light = None;
        // Sizes rise quickly, so a scene change slows down at once, and fall slowly.
        self.frame_bytes = Some(match self.frame_bytes {
            None => bytes,
            Some(average) if bytes > average => (average + bytes) / 2.0,
            Some(average) => (average * 3.0 + bytes) / 4.0,
        });
        let Some(kbps) = kbps.filter(|&kbps| kbps < PACE_BELOW_KBPS) else {
            (self.step, self.faster_since) = (None, None);
            return None;
        };
        let carry_ms = |bytes: f64| bytes * 8.0 / (kbps * LINK_SHARE);
        let ideal_ms = carry_ms(self.frame_bytes.unwrap_or(bytes));
        let fit = |ms: f64| {
            PACE_STEPS_MS
                .iter()
                .position(|&step| step as f64 >= ms)
                .unwrap_or(PACE_STEPS_MS.len() - 1)
        };
        let slower = fit(ideal_ms);
        let faster = fit(ideal_ms / PACE_HEADROOM);
        match self.step {
            Some(current) if slower > current => {
                self.step = Some(slower);
                self.faster_since = None;
            }
            Some(current) if faster < current => {
                let since = *self.faster_since.get_or_insert(now);
                if now.saturating_sub(since) >= PACE_RAISE_AFTER {
                    self.step = Some(faster);
                    self.faster_since = None;
                }
            }
            Some(_) => self.faster_since = None,
            None => self.step = Some(slower),
        }
        // 画面全体の後の文字入力などは、平均が下がるまで待たせない。続いた 2 回分が小さければ、
        // そのバイト量を送れる間隔まで縮める。半分より近い差では、間隔をそろえるほうを優先する。
        let light = PACE_STEPS_MS[fit(carry_ms(recent))];
        self.light = self
            .step
            .filter(|&step| light * 2 <= PACE_STEPS_MS[step])
            .map(|_| Duration::from_millis(light));
        self.interval()
    }

    pub fn interval(&self) -> Option<Duration> {
        self.light.or_else(|| {
            self.step
                .map(|step| Duration::from_millis(PACE_STEPS_MS[step]))
        })
    }
}

/// 先に出しておく差分要求の数。`counted` は、サーバーが要求を 1 件ずつ数えること。
///
/// 2 件目は往復の待ちを埋める。更新 1 回に時間のかかる遅い回線では、古い画面が 1 枚分
/// 余計に並んで操作への反応が遅れるので、1 件に戻す。
pub fn request_window(counted: bool, kbps: Option<f64>, interval: Option<Duration>) -> u8 {
    let quick = interval.is_none_or(|interval| interval <= OVERLAP_MAX_INTERVAL);
    if counted && kbps.is_some() && quick {
        2
    } else {
        1
    }
}

/// JPEG quality level for the measured link, never above the configured one nor below the
/// floor. The bands follow the UltraVNC viewer's automatic mode, which also steps down below
/// 10 Mbit/s.
pub fn quality_for(kbps: f64, configured: u8, floor: u8) -> u8 {
    let limit = match kbps {
        k if k >= 20_000.0 => 9,
        k if k >= 8_000.0 => 5,
        k if k >= 3_000.0 => 3,
        _ => 1,
    };
    limit.max(floor).min(configured)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_speed_ignores_small_updates_and_smooths_like_ultravnc() {
        let mut link = LinkSpeed::default();
        link.record(1000, Duration::from_millis(100));
        assert_eq!(link.kbps, None);
        link.record(100_000, Duration::from_millis(100)); // 8,000 kbit/s
        assert_eq!(link.kbps, Some(8000.0));
        link.record(100_000, Duration::from_millis(80)); // 10,000: within range
        assert_eq!(link.kbps, Some(9000.0));
        link.record(100_000, Duration::from_millis(10)); // 80,000: an outlier
        assert_eq!(link.kbps, Some(26750.0));
    }

    #[test]
    fn requests_overlap_only_on_counting_servers_and_quick_links() {
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(request_window(true, Some(100_000.0), None), 2);
        assert_eq!(request_window(true, Some(10_000.0), ms(40)), 2);
        assert_eq!(request_window(true, Some(512.0), ms(500)), 1);
        assert_eq!(request_window(true, None, None), 1);
        assert_eq!(request_window(false, Some(100_000.0), None), 1);
    }

    #[test]
    fn slow_links_get_a_steady_rate_and_fast_links_none() {
        let now = Duration::ZERO;
        let mut pacer = FramePacer::default();
        assert_eq!(pacer.record(100_000, None, now), None);
        assert_eq!(pacer.record(100_000, Some(100_000.0), now), None);
        // 100 KB at 75% of 6 Mbit/s takes 177.8 ms: 5 updates/s.
        let mut pacer = FramePacer::default();
        let interval = pacer.record(100_000, Some(6000.0), now);
        assert_eq!(interval, Some(Duration::from_millis(200)));
        // Tiny updates on a slow link still stop at 60 updates/s.
        let mut pacer = FramePacer::default();
        assert_eq!(
            pacer.record(100, Some(6000.0), now),
            Some(Duration::from_millis(16))
        );
        // Links too slow even for 1 update/s still get one.
        let mut pacer = FramePacer::default();
        assert_eq!(
            pacer.record(1_000_000, Some(500.0), now),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn the_rate_drops_at_once_and_rises_only_after_it_fits_for_a_while() {
        let now = Duration::ZERO;
        let mut pacer = FramePacer::default();
        assert_eq!(
            pacer.record(40_000, Some(6000.0), now),
            Some(Duration::from_millis(83))
        );
        // A scene change: the average jumps to 120 KB and the rate drops right away.
        let slow = pacer.record(200_000, Some(6000.0), now);
        assert_eq!(slow, Some(Duration::from_millis(250)));
        // Somewhat smaller frames: the rate stays until the faster one has fitted for a second.
        for _ in 0..10 {
            assert_eq!(pacer.record(80_000, Some(6000.0), now), slow);
        }
        let later = now + PACE_RAISE_AFTER;
        let fast = pacer.record(80_000, Some(6000.0), later).unwrap();
        assert!(fast < Duration::from_millis(200), "{fast:?}");
    }

    #[test]
    fn small_updates_after_a_large_one_wait_only_for_their_own_bytes() {
        let now = Duration::ZERO;
        let mut pacer = FramePacer::default();
        let full = pacer.record(300_000, Some(1000.0), now);
        assert_eq!(full, Some(Duration::from_secs(1)));
        // 1 回だけ小さくても、交互に大小が続く画面かもしれないので縮めない。
        assert_eq!(pacer.record(300, Some(1000.0), now), full);
        let typing = pacer.record(300, Some(1000.0), now);
        assert_eq!(typing, Some(Duration::from_millis(16)));
        // 大きな更新に戻れば、すぐ元の間隔に戻る。
        assert_eq!(pacer.record(300_000, Some(1000.0), now), full);
    }

    #[test]
    fn instant_reads_stay_finite() {
        let mut link = LinkSpeed::default();
        link.record(MEASURE_MIN_BYTES, Duration::ZERO);
        assert_eq!(link.kbps, Some(1_000_000.0));
    }

    #[test]
    fn quality_follows_the_link_but_never_exceeds_the_setting() {
        assert_eq!(quality_for(100_000.0, 6, 1), 6);
        assert_eq!(quality_for(10_000.0, 6, 1), 5);
        assert_eq!(quality_for(10_000.0, 2, 1), 2);
        assert_eq!(quality_for(4_000.0, 6, 1), 3);
        assert_eq!(quality_for(500.0, 6, 1), 1);
        assert_eq!(quality_for(500.0, 6, 4), 4);
        assert_eq!(quality_for(500.0, 3, 4), 3);
    }
}
