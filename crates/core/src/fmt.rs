//! Display formatting, per the design system's content rules: base-1024 sizes with
//! Explorer's labels, and relative dates within a week.

use std::fmt::Write;

/// `4.2 MB`, `84 KB`, `282 B` — base 1024 so numbers match Windows Explorer.
pub fn size(bytes: u64, out: &mut String) {
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 1024 {
        let _ = write!(out, "{bytes} B");
        return;
    }
    let mut v = bytes as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v < 10.0 {
        let _ = write!(out, "{v:.1} {}", UNITS[u]);
    } else {
        let _ = write!(out, "{v:.0} {}", UNITS[u]);
    }
}

/// `1,284` (zero heap allocation via stack buffer).
pub fn count(mut n: usize, out: &mut String) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut digits = [0u8; 32];
    let mut len = 0;
    while n > 0 {
        digits[len] = b'0' + (n % 10) as u8;
        n /= 10;
        len += 1;
    }
    for i in (0..len).rev() {
        out.push(digits[i] as char);
        if i > 0 && i.is_multiple_of(3) {
            out.push(',');
        }
    }
}

/// Howard Hinnant's branchless civil-from-days algorithm (0 = 1970-01-01).
/// Returns `(year, month_0_based, day_1_based)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    (year, (m - 1) as u32, d as u32)
}

fn local_gmtoff(secs: i64) -> i64 {
    let t: libc::time_t = secs;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes into our stack `tm` and reads only `t`.
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if ok { tm.tm_gmtoff as i64 } else { 0 }
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Formats dates relative to `now`: `Today 18:22`, `Yesterday`, `14 Sep`, `14 Sep 2025`.
/// Uses cached local UTC offset + branchless civil arithmetic (zero `localtime_r` calls per row).
pub struct DateFormatter {
    gmtoff: i64,
    today_day: i64,
    now_year: i32,
}

impl DateFormatter {
    pub fn new() -> Self {
        let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let gmtoff = local_gmtoff(now_secs);
        let local_secs = now_secs.saturating_add(gmtoff);
        let today_day = local_secs.div_euclid(86_400);
        let (now_year, _, _) = civil_from_days(today_day);
        Self { gmtoff, today_day, now_year }
    }

    pub fn format(&self, secs: i64, out: &mut String) {
        let local_secs = secs.saturating_add(self.gmtoff);
        let day_num = local_secs.div_euclid(86_400);
        if day_num == self.today_day {
            let sod = local_secs.rem_euclid(86_400);
            let hour = sod / 3600;
            let min = (sod % 3600) / 60;
            let _ = write!(out, "Today {:02}:{:02}", hour, min);
        } else if day_num == self.today_day - 1 {
            out.push_str("Yesterday");
        } else {
            let (year, month, day) = civil_from_days(day_num);
            if year == self.now_year {
                let _ = write!(out, "{} {}", day, MONTHS[month as usize]);
            } else {
                let _ = write!(out, "{} {} {}", day, MONTHS[month as usize], year);
            }
        }
    }
}

impl Default for DateFormatter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        let f = |b| {
            let mut s = String::new();
            size(b, &mut s);
            s
        };
        assert_eq!(f(282), "282 B");
        assert_eq!(f(86_016), "84 KB");
        assert_eq!(f(4_404_019), "4.2 MB");
        assert_eq!(f(2_576_980_378), "2.4 GB");
    }

    #[test]
    fn counts() {
        let mut s = String::new();
        count(1_284, &mut s);
        assert_eq!(s, "1,284");
    }
}
