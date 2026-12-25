//! The little calendar arithmetic needed here (all UTC).

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month, day) of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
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

/// Unix seconds of a `YYYY-MM-DD` date (midnight UTC).
pub fn parse_date(s: &str) -> Option<u64> {
    let mut it = s.get(..10)?.split('-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    u64::try_from(days_from_civil(y, m, d) * 86_400).ok()
}

/// RFC 2822 date, as RSS wants it.
pub fn rfc2822(unix: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {d:02} {} {y} {:02}:{:02}:{:02} +0000",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(m - 1) as usize],
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// Unix seconds of an RFC 2822 date (`Sun, 20 Jan 2008 00:00:00 +0100`).
pub fn parse_rfc2822(s: &str) -> Option<u64> {
    const MONTHS: &str = "janfebmaraprmayjunjulaugsepoctnovdec";
    let s = s.split_once(',').map_or(s, |(_, rest)| rest);
    let mut it = s.split_whitespace();
    let d = it.next()?.parse().ok()?;
    let month = it.next()?.get(..3)?.to_ascii_lowercase();
    let m = MONTHS.find(&month).filter(|i| i % 3 == 0)? as u32 / 3 + 1;
    let y = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|n| n.parse::<i64>().ok());
    let secs = hms.next()?? * 3600 + hms.next()?? * 60 + hms.next().flatten().unwrap_or(0);
    // `+0130`; names (`GMT`) count as UTC.
    let zone = it.next().and_then(|z| z.parse::<i64>().ok()).unwrap_or(0);
    let offset = (zone / 100) * 3600 + (zone % 100) * 60;
    u64::try_from(days_from_civil(y, m, d) * 86_400 + secs - offset).ok()
}

/// `YYYY-MM-DD` of a unix time.
pub fn iso_date(unix: u64) -> String {
    let (y, m, d) = civil_from_days((unix / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2008-01-20"), Some(1_200_787_200));
        assert_eq!(rfc2822(1_200_787_200), "Sun, 20 Jan 2008 00:00:00 +0000");
        assert_eq!(rfc2822(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(parse_rfc2822(&rfc2822(1_200_787_263)), Some(1_200_787_263));
        assert_eq!(
            parse_rfc2822("Sun, 20 Jan 2008 01:30:00 +0130"),
            Some(1_200_787_200)
        );
        assert_eq!(
            parse_rfc2822("20 Jan 2008 00:00:00 GMT"),
            Some(1_200_787_200)
        );
        assert_eq!(parse_rfc2822("nonsense"), None);
        let d = days_from_civil(2026, 12, 21);
        assert_eq!(civil_from_days(d), (2026, 12, 21));
        assert_eq!(parse_date("bad"), None);
        assert_eq!(iso_date(1_200_787_200), "2008-01-20");
    }
}
