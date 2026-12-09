//! Jalali (Solar Hijri) to Gregorian conversion, built in so the rule tier needs no new dependency.
//!
//! The arithmetic is the standard break-year algorithm used by `jalaali-js`: the Jalali calendar is defined
//! against the March equinox, and the 33-year cycles between the tabulated break years decide which Esfands
//! have 30 days. Only the forward direction is needed: a form gives a Jalali date, the profile stores ISO
//! Gregorian, and nothing ever converts back.

/// A Gregorian date `(year, month, day)`.
pub type Gregorian = (i32, u32, u32);

struct JalCal {
    /// Years since the last leap year in the current cycle; `0` means this year is leap.
    leap: i32,
    /// Gregorian year of the Jalali new year.
    gy: i32,
    /// Gregorian day of March on which the Jalali year starts.
    march: i32,
}

/// The first day of each Jalali cycle. A year outside the table cannot be converted.
const BREAKS: [i32; 20] = [
    -61, 9, 38, 199, 426, 686, 756, 818, 1111, 1181, 1210, 1635, 2060, 2097, 2192, 2262, 2324, 2394, 2456, 3178,
];

/// Whether `jy` is a leap Jalali year, so its Esfand has 30 days.
pub fn is_leap_year(jy: i32) -> bool {
    jal_cal(jy).is_some_and(|cal| cal.leap == 0)
}

/// How many days month `jm` of year `jy` has, or `None` when the year or month is out of range.
pub fn month_length(jy: i32, jm: u32) -> Option<u32> {
    let cal = jal_cal(jy)?;
    Some(match jm {
        1..=6 => 31,
        7..=11 => 30,
        12 if cal.leap == 0 => 30,
        12 => 29,
        _ => return None,
    })
}

/// The Gregorian date of a Jalali `(year, month, day)`, or `None` when the date does not exist.
pub fn to_gregorian(jy: i32, jm: u32, jd: u32) -> Option<Gregorian> {
    let cal = jal_cal(jy)?;
    if jd < 1 || jd > month_length(jy, jm)? {
        return None;
    }
    let (jm, jd) = (jm as i32, jd as i32);
    let day_number = g2d(cal.gy, 3, cal.march) + (jm - 1) * 31 - div(jm, 7) * (jm - 7) + jd - 1;
    Some(d2g(day_number))
}

/// Whether a Gregorian date exists. Used to reject impossible ISO input.
pub fn is_valid_gregorian(gy: i32, gm: u32, gd: u32) -> bool {
    if !(1..=12).contains(&gm) || gd < 1 {
        return false;
    }
    let leap = (gy % 4 == 0 && gy % 100 != 0) || gy % 400 == 0;
    let days = match gm {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    gd <= days
}

/// The Gregorian date of a Jalali `(year, month, day)` as ISO `YYYY-MM-DD`, or `None` for an impossible date.
pub fn jalali_to_iso(jy: i32, jm: u32, jd: u32) -> Option<String> {
    let (gy, gm, gd) = to_gregorian(jy, jm, jd)?;
    Some(iso(gy, gm, gd))
}

fn iso(gy: i32, gm: u32, gd: u32) -> String {
    format!("{gy:04}-{gm:02}-{gd:02}")
}

/// Convert a Gregorian date back to Jalali. Needed only to show a typed date in both calendars.
pub fn to_jalali(gy: i32, gm: u32, gd: u32) -> Option<(i32, u32, u32)> {
    if !is_valid_gregorian(gy, gm, gd) {
        return None;
    }
    let mut jy = gy - 621;
    let cal = jal_cal(jy)?;
    let mut k = g2d(gy, gm as i32, gd as i32) - g2d(cal.gy, 3, cal.march);
    if k >= 0 {
        if k <= 185 {
            return Some((jy, (1 + div(k, 31)) as u32, (k.rem_euclid(31) + 1) as u32));
        }
        k -= 186;
    } else {
        jy -= 1;
        k += 179;
        if is_leap_year(jy) {
            k += 1;
        }
    }
    Some((jy, (7 + div(k, 30)) as u32, (k.rem_euclid(30) + 1) as u32))
}

const JALALI_MONTHS: [&str; 12] = [
    "فروردین", "اردیبهشت", "خرداد", "تیر", "مرداد", "شهریور", "مهر", "آبان", "آذر", "دی", "بهمن", "اسفند",
];
const GREGORIAN_MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December",
];

/// One way a typed date can be read. `iso` is what gets stored; the two display strings label the clarifying buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateCandidate {
    pub iso: String,
    pub jalali: String,
    pub gregorian: String,
}

/// The outcome of reading a typed date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateParse {
    /// One plausible reading.
    Single(DateCandidate),
    /// More than one plausible reading: the person must pick one.
    Ambiguous(Vec<DateCandidate>),
    /// Nothing plausible.
    Invalid,
}

fn persian_digits(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '0'..='9' => char::from_u32('۰' as u32 + (c as u32 - '0' as u32)).unwrap_or(c),
            _ => c,
        })
        .collect()
}

fn candidate(gy: i32, gm: u32, gd: u32) -> Option<DateCandidate> {
    if !is_valid_gregorian(gy, gm, gd) {
        return None;
    }
    let (jy, jm, jd) = to_jalali(gy, gm, gd)?;
    let jalali = format!(
        "{} {} {}",
        persian_digits(&jd.to_string()),
        JALALI_MONTHS.get(jm as usize - 1).copied().unwrap_or(""),
        persian_digits(&jy.to_string())
    );
    let gregorian = format!(
        "{} {} {}",
        gd,
        GREGORIAN_MONTHS.get(gm as usize - 1).copied().unwrap_or(""),
        gy
    );
    Some(DateCandidate { iso: iso(gy, gm, gd), jalali, gregorian })
}

fn candidate_from_jalali(jy: i32, jm: u32, jd: u32) -> Option<DateCandidate> {
    let (gy, gm, gd) = to_gregorian(jy, jm, jd)?;
    candidate(gy, gm, gd)
}

fn month_name(token: &str) -> Option<(u32, bool)> {
    let t = token.trim().to_lowercase();
    if let Some(i) = JALALI_MONTHS.iter().position(|m| *m == token.trim()) {
        return Some((i as u32 + 1, true));
    }
    if let Some(i) = GREGORIAN_MONTHS.iter().position(|m| m.to_lowercase() == t) {
        return Some((i as u32 + 1, false));
    }
    None
}

fn digits_only(token: &str) -> Option<i32> {
    let t: String = token.chars().filter(|c| c.is_ascii_digit()).collect();
    if t.is_empty() {
        return None;
    }
    t.parse().ok()
}

fn normalize_date_text(text: &str) -> String {
    text.chars()
        .filter_map(|ch| match ch {
            '۰'..='۹' => char::from_digit(ch as u32 - '۰' as u32, 10),
            '٠'..='٩' => char::from_digit(ch as u32 - '٠' as u32, 10),
            '/' | '-' | '.' | '،' | '٫' | ',' => Some(' '),
            other => Some(other),
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn plausible_two_digit(c: &DateCandidate) -> bool {
    crate::profile::age_from_date(&c.iso).is_some_and(|age| (18..=80).contains(&age))
}

fn dedup(mut list: Vec<DateCandidate>) -> Vec<DateCandidate> {
    let mut seen = std::collections::BTreeSet::new();
    list.retain(|c| seen.insert(c.iso.clone()));
    list
}

/// Read a typed date into one or more plausible readings.
///
/// Jalali is the default prompt language, so a four-digit year in 1300–1420 is Jalali and one in 1900–2015 is
/// Gregorian. A year-first date is Y-M-D; a year-last date is D-M-Y. Two-digit years are tried as both orders and
/// as 13YY/14YY Jalali and 19YY/20YY Gregorian, keeping only real past dates that imply an adult age.
pub fn parse_date(raw: &str) -> DateParse {
    let text = normalize_date_text(raw.trim());
    let tokens: Vec<&str> = text.split(' ').filter(|t| !t.is_empty()).collect();
    if tokens.len() != 3 {
        return DateParse::Invalid;
    }

    // A named month fixes the calendar and its position.
    if let Some((month, jalali)) = tokens.iter().find_map(|t| month_name(t)) {
        let others: Vec<&str> = tokens.iter().copied().filter(|t| month_name(t).is_none()).collect();
        if others.len() != 2 {
            return DateParse::Invalid;
        }
        let (a, b) = (digits_only(others[0]), digits_only(others[1]));
        let (Some(a), Some(b)) = (a, b) else { return DateParse::Invalid };
        // The year is the larger value (or the one written with four digits); the other is the day.
        let (year, day) = if a.abs() >= 32 || others[0].chars().filter(|c| c.is_ascii_digit()).count() == 4 {
            (a, b)
        } else {
            (b, a)
        };
        let found = if jalali {
            candidate_from_jalali(year, month, day.max(0) as u32)
        } else {
            candidate(year, month, day.max(0) as u32)
        };
        return found.map(DateParse::Single).unwrap_or(DateParse::Invalid);
    }

    let nums: Vec<i32> = tokens.iter().filter_map(|t| digits_only(t)).collect();
    if nums.len() != 3 {
        return DateParse::Invalid;
    }
    let four = |v: i32| (1000..=9999).contains(&v);

    if four(nums[0]) || four(nums[2]) {
        // Year first is Y-M-D; year last is D-M-Y.
        let (year, month, day) = if four(nums[0]) { (nums[0], nums[1], nums[2]) } else { (nums[2], nums[1], nums[0]) };
        if !(1..=12).contains(&month) || day < 1 {
            return DateParse::Invalid;
        }
        let month = month as u32;
        let day = day as u32;
        if (1300..=1420).contains(&year) {
            return candidate_from_jalali(year, month, day).map(DateParse::Single).unwrap_or(DateParse::Invalid);
        }
        if (1900..=2015).contains(&year) {
            let day_first = candidate(year, month, day);
            // A Gregorian D-M-Y where both parts fit a month is genuinely ambiguous.
            if !four(nums[0]) && day <= 12 && month <= 12 && day != month {
                let month_first = candidate(year, day, month);
                let mut list = dedup(day_first.clone().into_iter().chain(month_first).collect());
                if list.len() == 1 {
                    return DateParse::Single(list.remove(0));
                }
                if list.len() > 1 {
                    return DateParse::Ambiguous(list);
                }
            }
            return day_first.map(DateParse::Single).unwrap_or(DateParse::Invalid);
        }
        return DateParse::Invalid;
    }

    // Two-digit years: try both orders, each as 13YY/14YY Jalali and 19YY/20YY Gregorian.
    let mut found = vec![];
    for (yy, m, d) in [(nums[0], nums[1], nums[2]), (nums[2], nums[1], nums[0])] {
        if yy < 0 || !(1..=12).contains(&m) || d < 1 {
            continue;
        }
        let (m, d) = (m as u32, d as u32);
        for jy in [1300 + yy, 1400 + yy] {
            if let Some(c) = candidate_from_jalali(jy, m, d) {
                if plausible_two_digit(&c) {
                    found.push(c);
                }
            }
        }
        for gy in [1900 + yy, 2000 + yy] {
            if let Some(c) = candidate(gy, m, d) {
                if plausible_two_digit(&c) {
                    found.push(c);
                }
            }
        }
    }
    let found = dedup(found);
    match found.len() {
        0 => DateParse::Invalid,
        1 => DateParse::Single(found.into_iter().next().unwrap()),
        _ => DateParse::Ambiguous(found),
    }
}

/// Parse a typed date into canonical ISO Gregorian `YYYY-MM-DD`, when there is exactly one reading.
pub fn parse_date_input(raw: &str) -> Option<String> {
    match parse_date(raw) {
        DateParse::Single(c) => Some(c.iso),
        _ => None,
    }
}

fn jal_cal(jy: i32) -> Option<JalCal> {
    if jy < BREAKS[0] || jy >= *BREAKS.last()? {
        return None;
    }
    let mut leap_j = -14;
    let mut jp = BREAKS[0];
    let mut jump = 0;
    for jm in BREAKS.iter().copied().skip(1) {
        jump = jm - jp;
        if jy < jm {
            break;
        }
        leap_j += div(jump, 33) * 8 + div(jump % 33, 4);
        jp = jm;
    }
    let mut n = jy - jp;
    leap_j += div(n, 33) * 8 + div(n % 33 + 3, 4);
    if jump % 33 == 4 && jump - n == 4 {
        leap_j += 1;
    }
    let gy = jy + 621;
    let leap_g = div(gy, 4) - div((div(gy, 100) + 1) * 3, 4) - 150;
    let march = 20 + leap_j - leap_g;
    if jump - n < 6 {
        n = n - jump + div(jump + 4, 33) * 33;
    }
    let mut leap = (n + 1) % 33 - 1;
    leap %= 4;
    if leap == -1 {
        leap = 4;
    }
    Some(JalCal { leap, gy, march })
}

/// Truncating division, matching the reference implementation for negative years too.
fn div(a: i32, b: i32) -> i32 {
    a / b
}

/// Days since the Gregorian epoch.
fn g2d(gy: i32, gm: i32, gd: i32) -> i32 {
    let d = div((gy + div(gm - 8, 6) + 100100) * 1461, 4) + div(153 * (gm + 9).rem_euclid(12) + 2, 5) + gd - 34840408;
    d - div(div(gy + 100100 + div(gm - 8, 6), 100) * 3, 4) + 752
}

fn d2g(jdn: i32) -> Gregorian {
    let mut j = 4 * jdn + 139361631;
    j += div(div(4 * jdn + 183187720, 146097) * 3, 4) * 4 - 3908;
    let i = div(j % 1461, 4) * 5 + 308;
    let gd = div(i % 153, 5) + 1;
    let gm = div(i, 153) % 12 + 1;
    let gy = div(j, 1461) - 100100 + div(8 - gm, 6);
    (gy, gm as u32, gd as u32)
}

#[cfg(test)]
mod tests {
    use super::{is_leap_year, month_length, parse_date, to_gregorian, to_jalali, DateParse};

    fn single(raw: &str) -> String {
        match parse_date(raw) {
            DateParse::Single(c) => c.iso,
            other => panic!("{raw} was not a single date: {other:?}"),
        }
    }

    #[test]
    fn known_dates_convert() {
        assert_eq!(to_gregorian(1368, 1, 1), Some((1989, 3, 21)));
        assert_eq!(to_gregorian(1399, 12, 30), Some((2021, 3, 20)));
        assert_eq!(to_gregorian(1403, 12, 30), Some((2025, 3, 20)));
        assert_eq!(to_gregorian(1400, 1, 1), Some((2021, 3, 21)));
        assert_eq!(to_gregorian(1367, 11, 29), Some((1989, 2, 18)));
    }

    #[test]
    fn leap_years_decide_whether_esfand_has_thirty_days() {
        assert!(is_leap_year(1399));
        assert!(is_leap_year(1403));
        assert!(!is_leap_year(1402));
        assert_eq!(month_length(1403, 12), Some(30));
        assert_eq!(month_length(1402, 12), Some(29));
        assert_eq!(month_length(1402, 6), Some(31));
        assert_eq!(month_length(1402, 7), Some(30));
    }

    #[test]
    fn impossible_dates_are_rejected() {
        assert_eq!(to_gregorian(1402, 12, 30), None);
        assert_eq!(to_gregorian(1402, 13, 1), None);
        assert_eq!(to_gregorian(1402, 7, 31), None);
        assert_eq!(to_gregorian(1402, 1, 32), None);
        assert_eq!(to_gregorian(-70, 1, 1), None);
    }

    #[test]
    fn gregorian_converts_back_to_jalali() {
        assert_eq!(to_jalali(1992, 1, 2), Some((1370, 10, 12)));
        assert_eq!(to_jalali(1991, 7, 27), Some((1370, 5, 5)));
        assert_eq!(to_jalali(2021, 3, 21), Some((1400, 1, 1)));
    }

    #[test]
    fn export_dates_parse() {
        assert_eq!(single("13-5-98"), "1998-05-13");
        assert_eq!(single("31-5-1998"), "1998-05-31");
        assert_eq!(single("31-05-1998"), "1998-05-31");
        assert_eq!(single("1998-5-31"), "1998-05-31");
        assert_eq!(single("۱۳۷۰/۵/۵"), "1991-07-27");
        assert_eq!(single("1370/10/12"), "1992-01-02");
        assert_eq!(single("1991-12-31"), "1991-12-31");
        assert_eq!(single("5 May 1970"), "1970-05-05");
        assert_eq!(single("۵ مرداد ۱۳۷۰"), "1991-07-27");
    }

    #[test]
    fn ambiguous_dates_offer_choices() {
        match parse_date("۷۰/۵/۵") {
            DateParse::Ambiguous(list) => {
                let isos: Vec<&str> = list.iter().map(|c| c.iso.as_str()).collect();
                assert!(isos.contains(&"1991-07-27"), "{isos:?}");
                assert!(isos.contains(&"1970-05-05"), "{isos:?}");
            }
            other => panic!("expected ambiguity, got {other:?}"),
        }
        match parse_date("05/06/1998") {
            DateParse::Ambiguous(list) => {
                let isos: Vec<&str> = list.iter().map(|c| c.iso.as_str()).collect();
                assert!(isos.contains(&"1998-05-06") && isos.contains(&"1998-06-05"), "{isos:?}");
            }
            other => panic!("expected ambiguity, got {other:?}"),
        }
    }

    #[test]
    fn implausible_dates_are_invalid() {
        assert_eq!(parse_date("1402/13/40"), DateParse::Invalid);
        assert_eq!(parse_date("not-a-date"), DateParse::Invalid);
        // An impossible month is rejected in every reading.
        assert_eq!(parse_date("1-13-98"), DateParse::Invalid);
        // 30 Esfand in a non-leap year does not exist.
        assert_eq!(parse_date("1402/12/30"), DateParse::Invalid);
    }
}
