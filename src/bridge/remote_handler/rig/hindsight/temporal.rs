//! 事件时间只从已确认文本的明确公历日期提取。未标注时使用确认时间，旧记录不猜测。
use regex::Regex;
use std::sync::OnceLock;

pub(super) const DAY: u64 = 86_400;

fn midnight(year: u64, month: usize, day: u64) -> Option<u64> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = [
        31,
        28 + u64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if day == 0 || day > days[month - 1] {
        return None;
    }
    let leaps = |y: u64| y / 4 - y / 100 + y / 400;
    let offset = (year - 1970) * 365 + leaps(year - 1) - leaps(1969)
        + days[..month - 1].iter().sum::<u64>()
        + day
        - 1;
    Some(offset * DAY)
}

pub(super) fn date(text: &str) -> Option<u64> {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();
    let pattern = PATTERN
        .get_or_init(|| {
            Regex::new(
                r"(?:^|[^0-9])([0-9]{4})([-/年])([0-9]{1,2})([-/月])([0-9]{1,2})(?:$|[^0-9])",
            )
            .ok()
        })
        .as_ref()?;
    let caps = pattern.captures(text)?;
    if !matches!((&caps[2], &caps[4]), ("-", "-") | ("/", "/") | ("年", "月")) {
        return None;
    }
    midnight(
        caps[1].parse().ok()?,
        caps[3].parse().ok()?,
        caps[5].parse().ok()?,
    )
}

// 接收 ISO 日期或精确到秒的时间和时区偏移。无时区按 UTC，非整秒向下取整。
pub(super) fn timestamp(text: &str) -> Option<u64> {
    static STAMP: OnceLock<Option<Regex>> = OnceLock::new();
    let re=STAMP.get_or_init(||Regex::new(
        r"^([0-9]{4})-([0-9]{2})-([0-9]{2})(?:[T ]([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.[0-9]+)?(?:Z|([+-])([0-9]{2}):([0-9]{2}))?)?$"
    ).ok()).as_ref()?;
    let c = re.captures(text)?;
    let part = |i: usize| c.get(i).map_or(Some(0), |m| m.as_str().parse::<u64>().ok());
    let day = midnight(part(1)?, part(2)? as usize, part(3)?)?;
    let (h, m, s, oh, om) = (part(4)?, part(5)?, part(6)?, part(8)?, part(9)?);
    if h >= 24 || m >= 60 || s >= 60 || oh >= 24 || om >= 60 {
        return None;
    }
    let local = day + h * 3600 + m * 60 + s;
    let offset = oh * 3600 + om * 60;
    if c.get(7).is_some_and(|m| m.as_str() == "-") {
        Some(local + offset)
    } else {
        local.checked_sub(offset)
    }
}

pub(super) fn query_day(query: &str, now: u64) -> Option<u64> {
    let today = now / DAY * DAY;
    let lower = query.to_ascii_lowercase();
    if lower.contains("昨天") || super::contains_phrase(&lower, "yesterday") {
        today.checked_sub(DAY)
    } else if lower.contains("今天") || super::contains_phrase(&lower, "today") {
        Some(today)
    } else {
        date(query)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates_are_validated() {
        assert_eq!(date("1970年1月1日"), Some(0));
        assert_eq!(date("测试 2024-02-29"), Some(1709164800));
        assert!(date("2025-02-29").is_none());
        assert!(date("2025-11-31").is_none());
        assert_eq!(query_day("昨天", DAY * 3 + 1), Some(DAY * 2));
    }
}
