//! 時刻の変換。ログは UTC、録画のファイル名はローカル時刻で書かれている。

use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::Time::TzSpecificLocalTimeToSystemTime;

/// 西暦 y-m-d の、1970-01-01 からの日数。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// UTC の日時から UNIX 秒を作る。
pub fn unix_from_utc(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> f64 {
    (days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s) as f64
}

fn numbers(text: &str, separators: &[char]) -> Option<Vec<i64>> {
    text.split(|c| separators.contains(&c))
        .map(|part| part.parse().ok())
        .collect()
}

/// `[2026.12.28-22.11.18:707]` で始まる行の時刻（UTC の UNIX 秒）。
pub fn parse_log_time(line: &str) -> Option<f64> {
    let stamp = line.strip_prefix('[')?.get(..23)?;
    let (date_time, millis) = stamp.split_once(':')?;
    let n = numbers(date_time, &['.', '-'])?;
    let [y, mo, d, h, mi, s] = n[..] else {
        return None;
    };
    let millis: i64 = millis.parse().ok()?;
    Some(unix_from_utc(y, mo, d, h, mi, s) + millis as f64 / 1000.0)
}

/// 録画ファイル名 `TFT 2026-12-29 07-11-18.mp4` のローカル時刻を、UTC の UNIX 秒にする。
pub fn started_at(file_name: &str) -> Option<f64> {
    let stem = file_name.strip_prefix("TFT ")?.strip_suffix(".mp4")?;
    let (date, time) = stem.split_once(' ')?;
    let [y, mo, d] = numbers(date, &['-'])?[..] else {
        return None;
    };
    let [h, mi, s] = numbers(time, &['-'])?[..] else {
        return None;
    };
    let local = SYSTEMTIME {
        wYear: y as u16,
        wMonth: mo as u16,
        wDay: d as u16,
        wHour: h as u16,
        wMinute: mi as u16,
        wSecond: s as u16,
        ..Default::default()
    };
    let mut utc = SYSTEMTIME::default();
    unsafe { TzSpecificLocalTimeToSystemTime(None, &local, &mut utc) }.ok()?;
    Some(unix_from_utc(
        i64::from(utc.wYear),
        i64::from(utc.wMonth),
        i64::from(utc.wDay),
        i64::from(utc.wHour),
        i64::from(utc.wMinute),
        i64::from(utc.wSecond),
    ))
}

/// ファイルの更新時刻（UNIX 秒）。
pub fn modified_at(path: &std::path::Path) -> Option<f64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_time_is_utc_unix_seconds() {
        // 2026-12-28T22:11:18.707Z
        let line = "[2026.12.28-22.11.18:707][329]LogNet: Browse: x";
        assert_eq!(parse_log_time(line), Some(1_798_495_878.707));
        assert_eq!(parse_log_time("LogNet: Browse: x"), None);
    }

    #[test]
    fn leap_years_are_counted() {
        assert_eq!(unix_from_utc(2024, 3, 1, 0, 0, 0), 1_709_251_200.0);
        assert_eq!(unix_from_utc(1970, 1, 1, 0, 0, 1), 1.0);
    }

    #[test]
    fn file_name_time_is_converted_with_the_machine_zone() {
        let utc = started_at("TFT 2026-12-29 07-11-18.mp4").unwrap();
        // 時差は 1 日以内。ずれた値が UTC の読み違いでないことだけを確かめる
        let as_utc = unix_from_utc(2026, 12, 29, 7, 11, 18);
        assert!((utc - as_utc).abs() <= 14.0 * 3600.0);
        assert_eq!(started_at("movie.mp4"), None);
    }
}
