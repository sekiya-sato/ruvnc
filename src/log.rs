//! ログ出力。各行の先頭に現地時刻 (ミリ秒まで) を付ける。
//!
//! サービスではワーカーの標準出力・標準エラーが `service.log` に、UAC 補助プロセスでは
//! `uac.log` に書かれるため、ここで付けた時刻がそのままログに残る。

/// `2026-12-02 08:48:33.123` 形式の現地時刻。
#[cfg(windows)]
pub fn timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// Windows 以外では UTC (末尾に `Z`) を使う。
#[cfg(not(windows))]
pub fn timestamp() -> String {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = elapsed.as_secs();
    let (days, rest) = ((seconds / 86_400) as i64, seconds % 86_400);
    // Howard Hinnant の civil_from_days。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60,
        elapsed.subsec_millis()
    )
}

/// `set_file` で指定したログファイル。未指定なら標準出力・標準エラーに書く。
static FILE: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

/// 以後のログを `path` に追記する。GUI として起動したクライアントは標準エラーを持たないため。
pub fn set_file(path: &std::path::Path) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| {
            std::io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        })?;
    *FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(file);
    Ok(())
}

/// ログをファイルに書いている。
pub fn to_file() -> bool {
    FILE.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_some()
}

/// ログを 1 行書く。ファイルへの書き込みに失敗しても処理は止めない。
#[doc(hidden)]
pub fn write(error: bool, message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let line = format!("{} {message}", timestamp());
    let mut file = FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match file.as_mut() {
        Some(file) => {
            let _ = writeln!(file, "{}{line}", if error { "ERROR " } else { "" });
        }
        // println! と eprintln! は、書き込みに失敗すると panic する (ディスクが満杯のときなど)。
        None if error => {
            let _ = writeln!(std::io::stderr(), "{line}");
        }
        None => {
            let _ = writeln!(std::io::stdout(), "{line}");
        }
    }
}

/// 時刻付きで標準出力 (またはログファイル) に書く。
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::log::write(false, format_args!($($arg)*))
    };
}

/// 時刻付きで標準エラー (またはログファイル) に書く。
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::log::write(true, format_args!($($arg)*))
    };
}

/// 接続 1 本の識別表示 `接続元 -> 自分側`。
pub fn endpoints(peer: std::net::SocketAddr, local: Option<std::net::SocketAddr>) -> String {
    match local {
        Some(local) => format!("{peer} -> {local}"),
        None => peer.to_string(),
    }
}

/// 接続 1 本の終了をログに残す。相手からの切断はエラーにしない。
pub fn closed(who: &str, channel: &str, started: std::time::Instant, result: &std::io::Result<()>) {
    use std::io::ErrorKind;
    let elapsed = started.elapsed().as_secs_f64();
    match result {
        Ok(()) => crate::log_info!("{who}: {channel} closed ({elapsed:.1}s)"),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
            ) =>
        {
            crate::log_info!("{who}: {channel} closed by peer ({elapsed:.1}s)")
        }
        Err(error) => crate::log_error!("{who}: {channel} failed ({elapsed:.1}s): {error}"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn timestamp_has_date_time_and_milliseconds() {
        let value = super::timestamp();
        let bytes = value.as_bytes();
        assert!(value.len() >= 23, "{value}");
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[7], b'-');
        assert_eq!(bytes[10], b' ');
        assert_eq!(bytes[13], b':');
        assert_eq!(bytes[16], b':');
        assert_eq!(bytes[19], b'.');
    }
}
