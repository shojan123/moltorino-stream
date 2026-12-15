//! Zero-dependency local time & ISO-8601 UTC helpers (replaces `chrono` + `iana-time-zone` + `num-traits`).

use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// Stack-allocated `"HH:MM"` local timestamp (5 bytes inline, zero heap allocations!).
#[inline]
pub fn local_hhmm() -> [u8; 5] {
    let st = unsafe { GetLocalTime() };
    format_st_hhmm(&st)
}

#[inline]
fn format_st_hhmm(st: &SYSTEMTIME) -> [u8; 5] {
    let h = (st.wHour % 24) as u8;
    let m = (st.wMinute % 60) as u8;
    [
        b'0' + (h / 10),
        b'0' + (h % 10),
        b':',
        b'0' + (m / 10),
        b'0' + (m % 60 % 10),
    ]
}

/// Converts a Unix epoch millisecond timestamp (e.g. Twitch `tmi-sent-ts` / `rm-received-ts`)
/// to DST-accurate local `"HH:MM"` using kernel32 `FileTimeToLocalFileTime`.
pub fn epoch_ms_to_local_hhmm(epoch_ms: u64) -> [u8; 5] {
    // Windows FILETIME epoch is 1601-01-01 (11,644,473,600s before Unix epoch), in 100ns ticks
    const UNIX_TO_WIN_100NS: u64 = 116_444_736_000_000_000;
    let ft100 = epoch_ms
        .saturating_mul(10_000)
        .saturating_add(UNIX_TO_WIN_100NS);
    let utc_ft = FILETIME {
        dwLowDateTime: (ft100 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ft100 >> 32) as u32,
    };
    let mut utc_st = SYSTEMTIME::default();
    let mut local_st = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&utc_ft, &mut utc_st).is_ok()
            && SystemTimeToTzSpecificLocalTime(None, &utc_st, &mut local_st).is_ok()
        {
            return format_st_hhmm(&local_st);
        }
    }
    local_hhmm()
}

#[inline]
pub fn hhmm_as_str(ts: &[u8; 5]) -> &str {
    std::str::from_utf8(ts).unwrap_or("00:00")
}

/// Parses RFC3339 / ISO-8601 UTC timestamps (`YYYY-MM-DDTHH:MM:SS[.fff]Z`) into Unix epoch milliseconds.
pub fn parse_iso8601_utc_ms(s: &str) -> Option<u64> {
    let s = s.trim().strip_suffix('Z')?;
    let (date_part, time_part) = s.split_once('T')?;
    let mut d = date_part.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (hms, frac) = match time_part.split_once('.') {
        Some((a, b)) => (a, b),
        None => (time_part, "0"),
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    let ms: u64 = match frac.len() {
        0 => 0,
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        _ => frac[..3].parse::<u64>().ok()?,
    };

    // Howard Hinnant's civil-from-days inverse algorithm (exact across all Gregorian leap years)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m_adj = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + hour * 3600 + min * 60 + sec;
    if secs < 0 {
        return None;
    }
    Some((secs as u64) * 1000 + ms)
}

pub fn format_uptime(started_at: &str) -> String {
    let Some(start_ms) = parse_iso8601_utc_ms(started_at) else {
        return String::new();
    };
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return String::new();
    };
    let secs = (now.as_millis() as u64).saturating_sub(start_ms) / 1000;
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_hhmm_is_valid_ascii_clock() {
        let ts = local_hhmm();
        let s = hhmm_as_str(&ts);
        assert_eq!(s.len(), 5);
        assert_eq!(ts[2], b':');
        let h: u8 = s[0..2].parse().unwrap();
        let m: u8 = s[3..5].parse().unwrap();
        assert!(h < 24 && m < 60);
    }

    #[test]
    fn iso8601_epoch_and_leap_year() {
        assert_eq!(parse_iso8601_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_utc_ms("1970-01-01T00:00:01.25Z"), Some(1250));
        assert_eq!(parse_iso8601_utc_ms("2024-02-29T12:30:00Z"), Some(1_709_209_800_000));
        assert_eq!(parse_iso8601_utc_ms("bad-date"), None);
    }

    #[test]
    fn format_uptime_invalid_and_empty() {
        assert_eq!(format_uptime(""), "");
        assert_eq!(format_uptime("not-a-date"), "");
    }

    #[test]
    fn epoch_ms_converts_to_valid_hhmm() {
        let ts = epoch_ms_to_local_hhmm(1_709_209_800_000);
        let s = hhmm_as_str(&ts);
        assert_eq!(s.len(), 5);
        assert_eq!(ts[2], b':');
        let h: u8 = s[0..2].parse().unwrap();
        let m: u8 = s[3..5].parse().unwrap();
        assert!(h < 24 && m < 60);
    }
}
