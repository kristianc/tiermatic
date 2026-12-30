//! Local clock times, as the system's time zone has them.

use anyhow::{Context, Result};
use std::time::{SystemTime, UNIX_EPOCH};

/// A time of day, such as 02:30.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeOfDay {
    hour: i32,
    minute: i32,
}

impl std::str::FromStr for TimeOfDay {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let number = |part: &str| part.parse::<i32>().ok().filter(|_| part.len() <= 2 && !part.starts_with(['+', '-']));
        let parts = text.split_once(':').filter(|(_, minute)| minute.len() == 2);
        match parts.and_then(|(hour, minute)| Some((number(hour)?, number(minute)?))) {
            Some((hour @ 0..=23, minute @ 0..=59)) => Ok(Self { hour, minute }),
            _ => Err("use the 24-hour clock, such as 02:00 or 18:30".into()),
        }
    }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

fn local(time: i64) -> Result<libc::tm> {
    let time = time as libc::time_t;
    // SAFETY: both pointers are valid for the call, and `tm` is plain data.
    unsafe {
        let mut parts: libc::tm = std::mem::zeroed();
        (!libc::localtime_r(&time, &mut parts).is_null()).then_some(parts).context("Couldn't read the local time")
    }
}

/// The first of these times after `now`, today or tomorrow. Follows clock changes.
pub fn next(times: &[TimeOfDay], now: i64) -> Result<i64> {
    let mut soonest: Option<i64> = None;
    for time in times {
        for days in 0..=1 {
            let mut parts = local(now)?;
            parts.tm_mday += days;
            (parts.tm_hour, parts.tm_min, parts.tm_sec) = (time.hour, time.minute, 0);
            parts.tm_isdst = -1;
            // SAFETY: `parts` is a valid tm that mktime may normalise.
            let at = unsafe { libc::mktime(&mut parts) } as i64;
            if at > now {
                soonest = Some(soonest.map_or(at, |other| other.min(at)));
                break;
            }
        }
    }
    soonest.context("Couldn't work out when to wake")
}

/// Such as "Thu 24 Dec, 02:00".
pub fn text(time: i64) -> Result<String> {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = local(time)?;
    let (day, month) = (DAYS[t.tm_wday as usize], MONTHS[t.tm_mon as usize]);
    Ok(format!("{day} {} {month}, {:02}:{:02}", t.tm_mday, t.tm_hour, t.tm_min))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_times_and_refuses_the_rest() {
        assert_eq!("2:05".parse(), Ok(TimeOfDay { hour: 2, minute: 5 }));
        assert_eq!("23:59".parse(), Ok(TimeOfDay { hour: 23, minute: 59 }));
        for bad in ["", "2", "24:00", "02:60", "02:5", "+2:00", "2am", "02:00:00"] {
            assert!(bad.parse::<TimeOfDay>().is_err(), "{bad}");
        }
    }

    #[test]
    fn finds_the_next_time_today_or_tomorrow() {
        let times: Vec<TimeOfDay> = ["02:00", "18:30"].map(|t| t.parse().unwrap()).to_vec();
        // Every hour for 400 days, so any clock changes here are included.
        for hour in 0..400 * 24 {
            let now = 1_790_000_000 + hour * 3600;
            let at = next(&times, now).unwrap();
            assert!(at > now && at - now <= 17 * 3600 + 1800 + 3600, "{now} to {at}");
            let t = local(at).unwrap();
            assert!([(2, 0), (18, 30)].contains(&(t.tm_hour, t.tm_min)) || t.tm_hour <= 3, "{}", text(at).unwrap());
        }
        let first = next(&times[..1], 1_790_000_000).unwrap();
        assert!(next(&times[..1], first).unwrap() > first, "it would wake again at once");
    }
}
