//! The words and numbers the listing shows: sizes, dates, counts.

use std::time::{Duration, SystemTime};

use jiff::ToSpan;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use trove_i18n::{tr, tr_mark, tr_n};

/// Decimal units, as GNOME Files and Finder count: "820 bytes", "1.6 kB", "12 MB".
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 6] =
        [tr_mark!("kB"), tr_mark!("MB"), tr_mark!("GB"), tr_mark!("TB"), tr_mark!("PB"), tr_mark!("EB")];
    if bytes < 1000 {
        return tr_n!(bytes, "{count} byte", "{count} bytes");
    }
    let mut value = bytes as f64 / 1000.;
    let mut unit = 0;
    while value >= 999.95 && unit < UNITS.len() - 1 {
        value /= 1000.;
        unit += 1;
    }
    let unit = trove_i18n::text(UNITS[unit]);
    if value < 9.95 { trove_i18n::decimal(format!("{value:.1} {unit}")) } else { format!("{value:.0} {unit}") }
}

/// "4.1 MB (4 100 000 bytes)", the exact count beside the rounded one past a kilobyte.
pub fn size_long(bytes: u64) -> String {
    if bytes < 1000 {
        size(bytes)
    } else {
        tr!("{size} ({count} bytes)", size = size(bytes), count = group(bytes as usize))
    }
}

pub fn items(n: usize) -> String {
    tr_n!(n, "{count} item", "{count} items")
}

/// Thousands grouped as the language writes them, so a 100k folder's count reads at a glance.
pub fn group(n: usize) -> String {
    trove_i18n::group(n as u64)
}

const MONTHS: [&str; 12] = [
    tr_mark!("Jan"),
    tr_mark!("Feb"),
    tr_mark!("Mar"),
    tr_mark!("Apr"),
    tr_mark!("May"),
    tr_mark!("Jun"),
    tr_mark!("Jul"),
    tr_mark!("Aug"),
    tr_mark!("Sep"),
    tr_mark!("Oct"),
    tr_mark!("Nov"),
    tr_mark!("Dec"),
];

fn month(z: &Zoned) -> &'static str {
    trove_i18n::text(MONTHS[usize::from(z.month().unsigned_abs()) - 1])
}

/// The local calendar day a listing's dates are read against, taken once per listing so a row
/// renders without asking the clock.
#[derive(Clone, Debug)]
pub struct Today {
    tz: TimeZone,
    date: Date,
}

impl Today {
    pub fn now() -> Self {
        let tz = TimeZone::system();
        let date = Timestamp::now().to_zoned(tz.clone()).date();
        Self { tz, date }
    }

    fn zoned(&self, t: SystemTime) -> Option<Zoned> {
        Timestamp::try_from(t).ok().map(|ts| ts.to_zoned(self.tz.clone()))
    }

    /// The first moment of today, of yesterday, of the week up to today and of the year.
    pub fn age_starts(&self) -> [SystemTime; 4] {
        let start = |date: Date| {
            date.to_zoned(self.tz.clone()).map_or(SystemTime::UNIX_EPOCH, |z| SystemTime::from(z.timestamp()))
        };
        [
            start(self.date),
            start(self.date.saturating_sub(1.day())),
            start(self.date.saturating_sub(7.days())),
            start(self.date.first_of_year()),
        ]
    }

    /// Finder's dates: "Today, 14:02", "Yesterday, 09:10", else "14 Mar 2026".
    pub fn modified(&self, t: SystemTime) -> String {
        let Some(z) = self.zoned(t) else { return String::new() };
        let day = z.date();
        if day == self.date {
            tr!("Today, {time}", time = z.strftime("%H:%M"))
        } else if self.date.yesterday().is_ok_and(|y| y == day) {
            tr!("Yesterday, {time}", time = z.strftime("%H:%M"))
        } else {
            tr!("{day} {month} {year}", day = z.day(), month = month(&z), year = z.year())
        }
    }

    /// The preview's form, with the time: "Today, 14:02", else "14 Mar 2026, 09:41".
    pub fn long(&self, t: SystemTime) -> String {
        let Some(z) = self.zoned(t) else { return String::new() };
        let day = z.date();
        if day == self.date || self.date.yesterday().is_ok_and(|y| y == day) {
            self.modified(t)
        } else {
            tr!(
                "{day} {month} {year}, {time}",
                day = z.day(),
                month = month(&z),
                year = z.year(),
                time = z.strftime("%H:%M")
            )
        }
    }
}

/// "rwxr-xr-x", with the set-id and sticky bits as `ls` writes them.
pub fn permissions(mode: u32) -> String {
    let bit = |mask: u32, ch: char| if mode & mask != 0 { ch } else { '-' };
    let exec = |x: u32, special: u32, on: char, off: char| match (mode & x != 0, mode & special != 0) {
        (true, true) => on,
        (false, true) => off,
        (true, false) => 'x',
        (false, false) => '-',
    };
    [
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        exec(0o100, 0o4000, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        exec(0o010, 0o2000, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        exec(0o001, 0o1000, 't', 'T'),
    ]
    .iter()
    .collect()
}

/// "3:07", or "1:02:09" from an hour on.
pub fn duration(d: Duration) -> String {
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(0), "0 bytes");
        assert_eq!(size(1), "1 byte");
        assert_eq!(size(999), "999 bytes");
        assert_eq!(size(1_600), "1.6 kB");
        assert_eq!(size(12_400), "12 kB");
        assert_eq!(size(999_999), "1.0 MB");
        assert_eq!(size(4_100_000), "4.1 MB");
        assert_eq!(size(120_000_000_000), "120 GB");
    }

    #[test]
    fn counts() {
        assert_eq!(items(1), "1 item");
        assert_eq!(items(23), "23 items");
        assert_eq!(group(100_000), "100\u{202f}000");
        assert_eq!(group(999), "999");
    }
}
