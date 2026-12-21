//! 映像の表示を遅らせて、遅れて鳴る音声に合わせる。
//!
//! 音声はジッターバッファと再生デバイスにためてから鳴るため、受け取ってすぐ表示する映像より
//! 遅れる。ビューアーは受け取った画面をすぐ復号し、表示だけをこの量だけ遅らせる。

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// ツールバーで選べる固定の遅延 (ms)。100〜800 ms を 50 ms 刻みで。
pub const DELAY_CHOICES: [u32; 15] = [
    100, 150, 200, 250, 300, 350, 400, 450, 500, 550, 600, 650, 700, 750, 800,
];
/// 設定で指定できる固定の遅延の上限 (ms)。
pub const MAX_DELAY_MS: u32 = 1000;
/// 自動で合わせるときの上限 (ms)。音声のバッファの上限 (400 ms + 余裕) と再生デバイスの分。
const AUTO_LIMIT_MS: f64 = 600.0;
/// 自動の測定値をならす時定数。パケットごとの 20 ms の揺れを追わない。
const AUTO_SMOOTHING: Duration = Duration::from_secs(2);
/// 自動の遅延が 1 秒に変わる量の上限 (ms)。大きく飛ぶと映像が止まったり飛んだりする。
const AUTO_RATE_MS: f64 = 50.0;
/// ならした値との差がこれ未満なら、遅延を動かさない (ms)。
const AUTO_DEADBAND_MS: f64 = 15.0;

/// 映像遅延の選び方。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DelayChoice {
    #[default]
    Off,
    /// 音声のバッファ量に合わせる。
    Auto,
    /// 決まった量 (ms) だけ遅らせる。
    Fixed(u32),
}

impl DelayChoice {
    const AUTO: u32 = u32::MAX;

    fn encode(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::Auto => Self::AUTO,
            Self::Fixed(ms) => ms.min(MAX_DELAY_MS),
        }
    }

    fn decode(value: u32) -> Self {
        match value {
            0 => Self::Off,
            Self::AUTO => Self::Auto,
            ms => Self::Fixed(ms),
        }
    }
}

impl std::str::FromStr for DelayChoice {
    type Err = String;

    /// `off`、`auto`、または 0〜1000 の ms。
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            number => match number.trim_end_matches("ms").trim().parse::<u32>() {
                Ok(0) => Ok(Self::Off),
                Ok(ms) if ms <= MAX_DELAY_MS => Ok(Self::Fixed(ms)),
                _ => Err(format!(
                    "video_delay must be off, auto, or 0–{MAX_DELAY_MS} ms: {text}"
                )),
            },
        }
    }
}

/// ツールバーと表示ループで共有する映像遅延の状態。
#[derive(Debug, Default)]
pub struct VideoDelay {
    choice: AtomicU32,
    /// いま実際に遅らせている量 (ms)。ツールバーの説明に出す。
    effective: AtomicU32,
}

impl VideoDelay {
    pub fn new(choice: DelayChoice) -> Self {
        Self {
            choice: AtomicU32::new(choice.encode()),
            effective: AtomicU32::new(0),
        }
    }

    pub fn choice(&self) -> DelayChoice {
        DelayChoice::decode(self.choice.load(Ordering::Relaxed))
    }

    pub fn set_choice(&self, choice: DelayChoice) {
        self.choice.store(choice.encode(), Ordering::Relaxed);
    }

    pub fn effective_ms(&self) -> u32 {
        self.effective.load(Ordering::Relaxed)
    }

    pub fn set_effective_ms(&self, ms: u32) {
        self.effective.store(ms, Ordering::Relaxed);
    }
}

/// 自動の遅延を、音声の遅れ (ms) にゆっくり追従させる。
#[derive(Debug, Default)]
pub struct AutoDelay {
    /// ならした音声の遅れ。まだ測っていなければ `None`。
    smoothed: Option<f64>,
    /// いまの遅延 (ms)。
    current: f64,
}

impl AutoDelay {
    /// `elapsed` だけ経ったときの遅延 (ms) を返す。`audio_ms` は音声の遅れの測定値で、
    /// 音声が鳴っていなければ 0。
    pub fn follow(&mut self, audio_ms: u32, elapsed: Duration) -> u32 {
        let measured = f64::from(audio_ms).min(AUTO_LIMIT_MS);
        let seconds = elapsed.as_secs_f64();
        let smoothed = match self.smoothed {
            None => {
                // 初めて測ったときは、映像を一度止めてでもすぐ合わせる。
                self.current = measured;
                measured
            }
            Some(previous) => {
                let weight = (seconds / AUTO_SMOOTHING.as_secs_f64()).min(1.0);
                previous + (measured - previous) * weight
            }
        };
        self.smoothed = Some(smoothed);
        let gap = smoothed - self.current;
        if gap.abs() >= AUTO_DEADBAND_MS {
            let step = AUTO_RATE_MS * seconds;
            self.current += gap.clamp(-step, step);
        }
        self.current.round() as u32
    }

    /// 自動以外へ切り替えたとき。次に自動にしたら、その時点の音声の遅れから始める。
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_round_trip_through_the_shared_state() {
        let delay = VideoDelay::new(DelayChoice::Auto);
        assert_eq!(delay.choice(), DelayChoice::Auto);
        delay.set_choice(DelayChoice::Fixed(200));
        assert_eq!(delay.choice(), DelayChoice::Fixed(200));
        delay.set_choice(DelayChoice::Fixed(5000));
        assert_eq!(delay.choice(), DelayChoice::Fixed(MAX_DELAY_MS));
        delay.set_choice(DelayChoice::Off);
        assert_eq!(delay.choice(), DelayChoice::Off);
    }

    #[test]
    fn settings_parse_off_auto_and_milliseconds() {
        assert_eq!("off".parse(), Ok(DelayChoice::Off));
        assert_eq!("Auto".parse(), Ok(DelayChoice::Auto));
        assert_eq!("0".parse(), Ok(DelayChoice::Off));
        assert_eq!("250".parse(), Ok(DelayChoice::Fixed(250)));
        assert_eq!("400ms".parse(), Ok(DelayChoice::Fixed(400)));
        assert!("1001".parse::<DelayChoice>().is_err());
        assert!("soon".parse::<DelayChoice>().is_err());
    }

    #[test]
    fn auto_starts_at_the_first_measurement_and_stays_within_the_limit() {
        let mut auto = AutoDelay::default();
        assert_eq!(auto.follow(240, Duration::ZERO), 240);
        let mut auto = AutoDelay::default();
        assert_eq!(auto.follow(2000, Duration::ZERO), 600);
    }

    #[test]
    fn auto_ignores_small_wobble_and_moves_slowly_toward_a_new_level() {
        let tick = Duration::from_millis(50);
        let mut auto = AutoDelay::default();
        auto.follow(200, Duration::ZERO);
        // 20 ms 刻みの揺れでは動かない。
        for index in 0..100 {
            let wobble = if index % 2 == 0 { 190 } else { 210 };
            assert_eq!(auto.follow(wobble, tick), 200);
        }
        // バッファが 300 ms に増えると、1 秒に 50 ms までの速さで追う。
        let mut previous = 200;
        for _ in 0..20 {
            let next = auto.follow(300, tick);
            assert!(
                next >= previous && next - previous <= 3,
                "{previous} -> {next}"
            );
            previous = next;
        }
        for _ in 0..200 {
            previous = auto.follow(300, tick);
        }
        assert!((285..=300).contains(&previous), "{previous}");
    }

    #[test]
    fn reset_starts_over_from_the_next_measurement() {
        let mut auto = AutoDelay::default();
        auto.follow(400, Duration::ZERO);
        auto.reset();
        assert_eq!(auto.follow(120, Duration::ZERO), 120);
    }
}
