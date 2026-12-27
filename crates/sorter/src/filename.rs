use crate::types::{DateSource, ResolvedDate};
use jiff::civil::Date;
use regex::Regex;
use std::sync::LazyLock;

const MIN_VALID_YEAR: i16 = 1990;

static COMPACT_DATETIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Matches IMG_20261227_111500, VID_20261227_111500, PXL_20260714_183045123 (optional ms),
    // DSC_20261227_090000, Screenshot_20261227-111500, Screen_Recording_20261227_111500, etc.
    Regex::new(
        r"(?:^|[^0-9])(?P<y>(?:199|20[0-9])[0-9])(?P<m>0[1-9]|1[0-2])(?P<d>0[1-9]|[12][0-9]|3[01])[_-](?P<H>[01][0-9]|2[0-3])(?P<M>[0-5][0-9])(?P<S>[0-5][0-9])(?:\d{1,3})?(?:[^0-9]|$)",
    )
    .expect("valid compact datetime regex")
});

static WHATSAPP_OR_COMPACT_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Matches IMG-20261227-WA0001, VID-20261227-WA0002, PTT-20261227-WA0003,
    // AUD-20261227-WA0004, or standalone YYYYMMDD bounded by non-digits.
    Regex::new(
        r"(?:^|[^0-9])(?P<y>(?:199|20[0-9])[0-9])(?P<m>0[1-9]|1[0-2])(?P<d>0[1-9]|[12][0-9]|3[01])(?:[^0-9]|$)",
    )
    .expect("valid compact date regex")
});

static SEP_DATETIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Matches 2026-12-27_11-15-00, Screenshot 2026-12-27 11.15.00, 2026:12:27 11:15:00
    Regex::new(
        r"(?:^|[^0-9])(?P<y>(?:199|20[0-9])[0-9])[-_:](?P<m>0[1-9]|1[0-2])[-_:](?P<d>0[1-9]|[12][0-9]|3[01])[T _-]+(?P<H>[01][0-9]|2[0-3])[-_.:](?P<M>[0-5][0-9])[-_.:](?P<S>[0-5][0-9])(?:[^0-9]|$)",
    )
    .expect("valid separated datetime regex")
});

static SEP_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Matches 2026-12-27 or 2026_12_27 bounded by non-digits.
    Regex::new(
        r"(?:^|[^0-9])(?P<y>(?:199|20[0-9])[0-9])[-_](?P<m>0[1-9]|1[0-2])[-_](?P<d>0[1-9]|[12][0-9]|3[01])(?:[^0-9]|$)",
    )
    .expect("valid separated date regex")
});

/// Extracts and validates a capture date from a filename using known Android/camera patterns.
pub fn extract_date_from_filename(file_name: &str, max_year: i16) -> Option<ResolvedDate> {
    if let Some(caps) = SEP_DATETIME_RE.captures(file_name) {
        if let Some(dt) = build_validated_date(&caps, true, max_year, DateSource::Filename) {
            return Some(dt);
        }
    }
    if let Some(caps) = COMPACT_DATETIME_RE.captures(file_name) {
        if let Some(dt) = build_validated_date(&caps, true, max_year, DateSource::Filename) {
            return Some(dt);
        }
    }
    if let Some(caps) = SEP_DATE_RE.captures(file_name) {
        if let Some(dt) = build_validated_date(&caps, false, max_year, DateSource::Filename) {
            return Some(dt);
        }
    }
    if let Some(caps) = WHATSAPP_OR_COMPACT_DATE_RE.captures(file_name) {
        if let Some(dt) = build_validated_date(&caps, false, max_year, DateSource::Filename) {
            return Some(dt);
        }
    }
    None
}

fn build_validated_date(
    caps: &regex::Captures<'_>,
    has_time: bool,
    max_year: i16,
    source: DateSource,
) -> Option<ResolvedDate> {
    let year: i16 = caps.name("y")?.as_str().parse().ok()?;
    let month: u8 = caps.name("m")?.as_str().parse().ok()?;
    let day: u8 = caps.name("d")?.as_str().parse().ok()?;

    if !(MIN_VALID_YEAR..=max_year).contains(&year) {
        return None;
    }
    // Strict calendar validation (rejects e.g. Feb 30, Apr 31, non-leap Feb 29).
    let _ = Date::new(year, month as i8, day as i8).ok()?;

    let iso = if has_time {
        let hour = caps.name("H")?.as_str();
        let min = caps.name("M")?.as_str();
        let sec = caps.name("S")?.as_str();
        format!("{year:04}-{month:02}-{day:02}T{hour}:{min}:{sec}")
    } else {
        format!("{year:04}-{month:02}-{day:02}")
    };

    Some(ResolvedDate {
        year,
        month,
        day,
        iso,
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_android_and_whatsapp_patterns() {
        let cases = [
            (
                "IMG_20261227_111500.jpg",
                2026,
                12,
                27,
                "2026-12-27T11:15:00",
            ),
            (
                "DSC_20261227_090000.jpg",
                2026,
                12,
                27,
                "2026-12-27T09:00:00",
            ),
            (
                "PXL_20260714_183045123.jpg",
                2026,
                7,
                14,
                "2026-07-14T18:30:45",
            ),
            ("IMG-20261227-WA0001.jpg", 2026, 12, 27, "2026-12-27"),
            ("VID-20260103-WA0042.mp4", 2026, 1, 3, "2026-01-03"),
            ("PTT-20261227-WA0003.opus", 2026, 12, 27, "2026-12-27"),
            (
                "Screenshot_20261227-111500.png",
                2026,
                12,
                27,
                "2026-12-27T11:15:00",
            ),
            (
                "Screen_Recording_20261227_140000.mp4",
                2026,
                12,
                27,
                "2026-12-27T14:00:00",
            ),
            (
                "Screenshot 2026-12-27 11.15.00.png",
                2026,
                12,
                27,
                "2026-12-27T11:15:00",
            ),
            ("2024-02-29_trip.jpg", 2024, 2, 29, "2024-02-29"),
        ];
        for (name, y, m, d, expected_iso) in cases {
            let res = extract_date_from_filename(name, 2027)
                .unwrap_or_else(|| panic!("expected date from {name}"));
            assert_eq!((res.year, res.month, res.day), (y, m, d), "file={name}");
            assert_eq!(res.iso, expected_iso, "iso mismatch for {name}");
            assert_eq!(res.source, DateSource::Filename);
        }
    }

    #[test]
    fn rejects_invalid_calendar_and_out_of_range_dates() {
        assert!(extract_date_from_filename("IMG_20250229_120000.jpg", 2027).is_none());
        assert!(extract_date_from_filename("IMG_20260431_120000.jpg", 2027).is_none());
        assert!(extract_date_from_filename("IMG_19800101_000000.jpg", 2027).is_none());
        assert!(extract_date_from_filename("random_123456.jpg", 2027).is_none());
    }
}
