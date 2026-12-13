//! Time zones: this computer's offset from UTC at a given moment (daylight saving included) and its short name, on
//! Linux and macOS (`localtime_r`: the TZ variable or /etc/localtime) and Windows (the zone the system is set to).
//! The engine reports its own zone in `/api/state` (`clock`); the window shows times in its own zone or the engine's
//! (Settings > General > Times). Plus the plain calendar maths the window's clock text needs.
#![cfg_attr(not(feature = "ui"), allow(dead_code))]

/// A zone at one moment: seconds east of UTC and a short name (`IST`, `CET`, `UTC`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    pub offset: i64,
    pub name: String,
}

impl Zone {
    pub fn utc() -> Zone {
        Zone { offset: 0, name: "UTC".into() }
    }

    /// `IST (UTC+05:30)`, or just `UTC+05:30` when the name is that already.
    pub fn label(&self) -> String {
        let o = offset_text(self.offset);
        if self.name.is_empty() || self.name == o || (self.name == "UTC" && self.offset == 0) { o } else { format!("{} ({o})", self.name) }
    }
}

/// `UTC+05:30`, `UTC-08:00`, `UTC`.
pub fn offset_text(secs: i64) -> String {
    if secs == 0 {
        return "UTC".into();
    }
    let m = secs.abs() / 60;
    format!("UTC{}{:02}:{:02}", if secs < 0 { '-' } else { '+' }, m / 60, m % 60)
}

/// This computer's zone at `at_ms` (ms since epoch).
pub fn local_at(at_ms: i64) -> Zone {
    imp::local_at(at_ms)
}

/// This computer's zone now.
pub fn local_now() -> Zone {
    local_at(crate::store::now())
}

#[cfg(unix)]
mod imp {
    use super::Zone;

    pub fn local_at(at_ms: i64) -> Zone {
        let t = at_ms.div_euclid(1000) as libc::time_t;
        // SAFETY: localtime_r writes only into `tm`, a plain struct we own; tm_zone points at static zone data.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                return Zone::utc();
            }
            let name = if tm.tm_zone.is_null() { String::new() } else { std::ffi::CStr::from_ptr(tm.tm_zone).to_string_lossy().into_owned() };
            Zone { offset: tm.tm_gmtoff as i64, name }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::Zone;
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, GetTimeZoneInformation, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime, TIME_ZONE_ID_INVALID, TIME_ZONE_INFORMATION};

    /// 100 ns ticks between 1601-01-01 and 1970-01-01.
    const EPOCH_TICKS: i64 = 116_444_736_000_000_000;

    fn ft(ticks: i64) -> FILETIME {
        FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 }
    }

    fn ticks(f: &FILETIME) -> i64 {
        ((f.dwHighDateTime as i64) << 32) | f.dwLowDateTime as i64
    }

    pub fn local_at(at_ms: i64) -> Zone {
        let utc_ticks = at_ms.div_euclid(1000) * 10_000_000 + EPOCH_TICKS;
        // SAFETY: plain structs we own, passed by pointer to kernel32 time conversions.
        unsafe {
            let mut tzi: TIME_ZONE_INFORMATION = std::mem::zeroed();
            if GetTimeZoneInformation(&mut tzi) == TIME_ZONE_ID_INVALID {
                return Zone::utc();
            }
            let mut utc: SYSTEMTIME = std::mem::zeroed();
            let mut loc: SYSTEMTIME = std::mem::zeroed();
            let mut lft: FILETIME = std::mem::zeroed();
            let f = ft(utc_ticks);
            // The rules of the zone the system is set to, for that moment (so daylight saving is right for it).
            if FileTimeToSystemTime(&f, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut loc) == 0 || SystemTimeToFileTime(&loc, &mut lft) == 0 {
                return Zone { offset: -(tzi.Bias as i64) * 60, name: super::initials(&wide(&tzi.StandardName)) };
            }
            let offset = (ticks(&lft) - utc_ticks).div_euclid(10_000_000);
            let standard = -((tzi.Bias + tzi.StandardBias) as i64) * 60;
            let name = if offset != standard && tzi.DaylightDate.wMonth != 0 { wide(&tzi.DaylightName) } else { wide(&tzi.StandardName) };
            Zone { offset, name: super::initials(&name) }
        }
    }

    fn wide(w: &[u16]) -> String {
        let n = w.iter().position(|c| *c == 0).unwrap_or(w.len());
        String::from_utf16_lossy(&w[..n])
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    pub fn local_at(_at_ms: i64) -> super::Zone {
        super::Zone::utc()
    }
}

/// Windows names its zones in words ("India Standard Time"): their initials ("IST") read like the usual short names.
/// A name that is short already stays.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn initials(name: &str) -> String {
    let name = name.trim();
    if name.len() <= 6 || !name.contains(' ') {
        return name.to_string();
    }
    name.split_whitespace().filter_map(|w| w.chars().next()).filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_uppercase()).collect()
}

/// Days since 1970-01-01 -> (year, month, day) (Howard Hinnant's civil_from_days).
pub fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// A moment in a zone: (days since epoch there, seconds into that day).
pub fn split(at_ms: i64, offset: i64) -> (i64, i64) {
    let s = at_ms.div_euclid(1000) + offset;
    (s.div_euclid(86_400), s.rem_euclid(86_400))
}

/// The start of the day `at_ms` falls in, in a zone with this offset (ms since epoch).
pub fn midnight(at_ms: i64, offset: i64) -> i64 {
    let (day, _) = split(at_ms, offset);
    (day * 86_400 - offset) * 1000
}

/// `14:05:09`.
pub fn hms(at_ms: i64, offset: i64) -> String {
    let (_, s) = split(at_ms, offset);
    format!("{:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

/// `14:05`.
pub fn hm(at_ms: i64, offset: i64) -> String {
    let (_, s) = split(at_ms, offset);
    format!("{:02}:{:02}", s / 3600, s % 3600 / 60)
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `Dec 13, 2026 14:05`.
pub fn date_time(at_ms: i64, offset: i64) -> String {
    let (day, _) = split(at_ms, offset);
    let (y, m, d) = civil(day);
    format!("{} {d}, {y} {}", MONTHS[(m - 1) as usize], hm(at_ms, offset))
}

/// When something happened, as the window says it: "just now", "12 min ago" within the hour, then the clock time
/// in the zone: "today 14:05", "yesterday 09:12", "Dec 3 14:05", and the year when it isn't this one.
pub fn when(at_ms: i64, now_ms: i64, offset: i64) -> String {
    let secs = ((now_ms - at_ms) / 1000).max(0);
    if secs < 60 {
        return "just now".into();
    }
    if secs < 3600 {
        return format!("{} min ago", secs / 60);
    }
    let (day, _) = split(at_ms, offset);
    let (today, _) = split(now_ms, offset);
    let t = hm(at_ms, offset);
    match today - day {
        0 => format!("today {t}"),
        1 => format!("yesterday {t}"),
        _ => {
            let (y, m, d) = civil(day);
            let (ny, _, _) = civil(today);
            if y == ny { format!("{} {d} {t}", MONTHS[(m - 1) as usize]) } else { format!("{} {d}, {y}", MONTHS[(m - 1) as usize]) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-13 10:15:30 UTC.
    const T: i64 = 1_797_156_930_000;

    #[test]
    fn offsets_read_and_split_days_in_a_zone() {
        assert_eq!(offset_text(0), "UTC");
        assert_eq!(offset_text(19_800), "UTC+05:30");
        assert_eq!(offset_text(-8 * 3600), "UTC-08:00");
        assert_eq!(offset_text(-(9 * 3600 + 30 * 60)), "UTC-09:30");
        assert_eq!(Zone { offset: 19_800, name: "IST".into() }.label(), "IST (UTC+05:30)");
        assert_eq!(Zone::utc().label(), "UTC");
        assert_eq!(civil(split(T, 0).0), (2026, 12, 13));
        assert_eq!(hms(T, 0), "10:15:30");
        assert_eq!(hms(T, 19_800), "15:45:30");
        // West of UTC early in the UTC day is still the day before.
        assert_eq!(hms(T, -11 * 3600), "23:15:30");
        assert_eq!(civil(split(T, -11 * 3600).0), (2026, 12, 12));
        assert_eq!(date_time(T, 19_800), "Dec 13, 2026 15:45");
        // Midnight of the zone's day, in UTC ms.
        assert_eq!(hms(midnight(T, 19_800), 19_800), "00:00:00");
        assert_eq!(T - midnight(T, 19_800), (15 * 3600 + 45 * 60 + 30) * 1000);
        assert_eq!(hms(midnight(T, -11 * 3600), 0), "11:00:00", "the zone's midnight is 11:00 UTC");
        assert!(midnight(T, -11 * 3600) < T);
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(-1), (1969, 12, 31));
        assert_eq!(civil(19_782), (2024, 2, 29), "a leap day");
    }

    #[test]
    fn times_say_how_long_ago_then_the_clock() {
        let h = 3_600_000;
        assert_eq!(when(T - 5_000, T, 0), "just now");
        assert_eq!(when(T - 12 * 60_000, T, 0), "12 min ago");
        assert_eq!(when(T - 2 * h, T, 0), "today 08:15");
        assert_eq!(when(T - 2 * h, T, 19_800), "today 13:45");
        // The same moment is "yesterday" in a zone where today started later.
        assert_eq!(when(T - 9 * h, T, -3 * 3600), "yesterday 22:15");
        assert_eq!(when(T - 9 * h, T, 0), "today 01:15");
        assert_eq!(when(T - 10 * 24 * h, T, 0), "Dec 3 10:15");
        assert_eq!(when(T - 400 * 24 * h, T, 0), "Nov 8, 2025");
    }

    #[test]
    fn this_computers_zone_is_a_sane_offset() {
        let z = local_now();
        assert!(z.offset.abs() <= 14 * 3600 && z.offset % 60 == 0, "{z:?}");
        assert!(!z.label().is_empty());
        assert_eq!(initials("India Standard Time"), "IST");
        assert_eq!(initials("W. Europe Daylight Time"), "WEDT");
        assert_eq!(initials("CET"), "CET");
    }
}
