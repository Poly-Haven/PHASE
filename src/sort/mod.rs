//! Card ingest, part 2: sorting ingested photos into the To-do assets they belong to.
//!
//! Part 1 leaves each memory card as a verified dump in `{ingest_root}\{card}\`. This
//! groups those files the way they were shot (camera → session → configuration set →
//! bracket), matches the groups against Notion's To-do cards on the evidence the files and
//! cards actually carry, and finally moves each group into `{prod_root}\{type}\{slug}\raw\`.
//!
//! Nothing here assumes a particular camera. Bracket counts, exposure orders and file
//! naming all differ between bodies and between shoots, so everything is derived from the
//! shots themselves: when each was taken and how it was exposed.

#[cfg(test)]
mod eval;
pub mod group;
pub mod job;
pub mod matcher;
pub mod session;
pub mod shots;
pub mod slug;
pub mod solar;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ingest::exif::Shot;
use crate::ingest::manifest::Manifest;

/// A file, as sorting refers to it: which card folder it sits in, and its path within.
///
/// Stable across restarts and rebuilds, which is what connections, splits and merges are
/// remembered by.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileId {
    pub card: String,
    pub rel: String,
}

/// One ingested file still waiting to be sorted.
#[derive(Debug, Clone)]
pub struct SortFile {
    pub id: FileId,
    /// Where it sits now: `{ingest_root}\{card}\{rel}`.
    pub abs: PathBuf,
    /// Its 64 px thumbnail, if ingest made one.
    pub thumb: Option<PathBuf>,
    pub size: u64,
    pub mtime: i64,
    /// Verified at ingest; what a copy made while sorting is checked against.
    pub blake3: String,
    /// The camera as ingest recorded it, for when the header has nothing to say.
    pub camera: Option<String>,
    pub shot: Shot,
}

impl SortFile {
    pub fn name(&self) -> &str {
        self.id.rel.rsplit('/').next().unwrap_or(&self.id.rel)
    }

    /// UTC seconds since the epoch the frame was taken, and the zone the camera's clock
    /// was in, in seconds east of UTC.
    ///
    /// The camera's own wall clock is the source. Its zone comes from OffsetTimeOriginal
    /// where the camera records one; otherwise from how far that wall clock sits from the
    /// file's modification time, which the camera also stamped and which Windows reports
    /// in UTC; and failing both, from this PC's zone.
    pub fn capture_time(&self) -> (f64, i32) {
        let subsec = self
            .shot
            .subsec
            .as_deref()
            .and_then(|digits| format!("0.{}", digits.trim()).parse::<f64>().ok())
            .unwrap_or(0.0);
        let Some(wall) = self.shot.date_time_original.as_deref().and_then(parse_exif_datetime) else {
            return (self.mtime as f64, local_utc_offset_secs());
        };
        let offset = self
            .shot
            .offset
            .as_deref()
            .and_then(parse_utc_offset)
            .unwrap_or_else(|| round_to_quarter_hour(wall - self.mtime));
        ((wall - offset as i64) as f64 + subsec, offset)
    }
}

/// A card folder under the ingest root, and what its manifest says is in it.
#[derive(Debug, Clone)]
pub struct CardIngest {
    /// The folder name, e.g. `512GB_53852d`.
    pub name: String,
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl CardIngest {
    /// Entries still waiting to be sorted: not already moved and not set aside.
    pub fn unsorted(&self) -> impl Iterator<Item = (&String, &crate::ingest::manifest::Entry)> {
        self.manifest
            .entries
            .iter()
            .filter(|(_, entry)| entry.sorted_to.is_empty() && !entry.ignored)
    }
}

/// Every card folder under the ingest root that has a manifest.
pub fn discover(ingest_root: &Path) -> Vec<CardIngest> {
    let Ok(entries) = std::fs::read_dir(ingest_root) else {
        return Vec::new();
    };
    let mut cards: Vec<CardIngest> = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .filter_map(|entry| {
            let dir = entry.path();
            if !Manifest::path_in(&dir).exists() {
                return None;
            }
            Some(CardIngest {
                name: entry.file_name().to_string_lossy().to_string(),
                manifest: Manifest::load(&dir),
                dir,
            })
        })
        .collect();
    cards.sort_by(|a, b| a.name.cmp(&b.name));
    cards
}

/// How many ingested files are waiting to be sorted, across every card.
pub fn unsorted_count(cards: &[CardIngest]) -> usize {
    cards.iter().map(|card| card.unsorted().count()).sum()
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm), so
/// dates can be handled without a calendar crate.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = month as i64;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The inverse of [`days_from_civil`]: `(year, month, day)`.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// `YYYY:MM:DD HH:MM:SS` as seconds, taken to be UTC. EXIF writes wall-clock time with no
/// zone, so the caller decides what zone it was in.
pub fn parse_exif_datetime(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = text.split_once(' ')?;
    let mut date = date.split([':', '-']);
    let year: i64 = date.next()?.parse().ok()?;
    let month: u32 = date.next()?.parse().ok()?;
    let day: u32 = date.next()?.parse().ok()?;
    let mut time = time.split(':');
    let hour: i64 = time.next()?.trim().parse().ok()?;
    let minute: i64 = time.next()?.trim().parse().ok()?;
    let second: i64 = time.next().unwrap_or("0").trim().get(..2).unwrap_or("0").parse().ok()?;
    // Cameras with no clock set write zeros, and some write all-blank fields.
    if !(1990..=2200).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// An ISO 8601 UTC timestamp (`2026-09-18T18:04:00.000Z`) as seconds since the epoch.
pub fn parse_iso_utc(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once('T')?;
    let mut date = date.split('-');
    let year: i64 = date.next()?.parse().ok()?;
    let month: u32 = date.next()?.parse().ok()?;
    let day: u32 = date.next()?.parse().ok()?;
    let clock = rest.trim_end_matches('Z');
    let (clock, offset) = match clock.find(['+', '-']) {
        Some(at) => (&clock[..at], parse_utc_offset(&clock[at..]).unwrap_or(0)),
        None => (clock, 0),
    };
    let mut clock = clock.split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: f64 = clock.next().unwrap_or("0").parse().ok()?;
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second as i64 - offset as i64)
}

/// `+02:00` / `-0530` as seconds east of UTC.
pub fn parse_utc_offset(text: &str) -> Option<i32> {
    let text = text.trim();
    let sign = match text.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits: String = text[1..].chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() != 4 {
        return None;
    }
    let hours: i32 = digits[..2].parse().ok()?;
    let minutes: i32 = digits[2..].parse().ok()?;
    (hours <= 14 && minutes < 60).then_some(sign * (hours * 3600 + minutes * 60))
}

/// Zones sit on quarter hours, so a measured difference between two clocks is snapped to
/// the nearest one, and anything implausible for a zone is treated as none.
fn round_to_quarter_hour(seconds: i64) -> i32 {
    let quarter = 15 * 60;
    let rounded = ((seconds as f64) / quarter as f64).round() as i64 * quarter;
    if rounded.abs() > 14 * 3600 {
        0
    } else {
        rounded as i32
    }
}

/// This PC's current offset from UTC, in seconds east.
pub fn local_utc_offset_secs() -> i32 {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(lpSystemTime: *mut SystemTime);
        fn GetSystemTime(lpSystemTime: *mut SystemTime);
    }
    let mut local = SystemTime::default();
    let mut utc = SystemTime::default();
    // SAFETY: both write a SYSTEMTIME into a correctly laid-out struct we own.
    unsafe {
        GetLocalTime(&mut local);
        GetSystemTime(&mut utc);
    }
    let seconds = |t: &SystemTime| {
        days_from_civil(t.year as i64, t.month as u32, t.day as u32) * 86_400
            + t.hour as i64 * 3600
            + t.minute as i64 * 60
            + t.second as i64
    };
    round_to_quarter_hour(seconds(&local) - seconds(&utc))
}

/// `Tue 8 Sep`, for a day header or a card's creation date.
pub fn fmt_day(local_seconds: i64) -> String {
    let days = local_seconds.div_euclid(86_400);
    let (_, month, day) = civil_from_days(days);
    // 1970-01-01 was a Thursday.
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(month - 1) as usize];
    format!("{weekday} {day} {month}")
}

/// `06:24`.
pub fn fmt_clock(local_seconds: i64) -> String {
    let in_day = local_seconds.rem_euclid(86_400);
    format!("{:02}:{:02}", in_day / 3600, in_day % 3600 / 60)
}

/// Shutter speed the way a photographer writes it: `1/8000`, `1/2`, `4s`.
pub fn fmt_shutter(seconds: f64) -> String {
    if seconds <= 0.0 || !seconds.is_finite() {
        return "?".into();
    }
    if seconds < 0.3 {
        format!("1/{}", (1.0 / seconds).round() as u64)
    } else if seconds < 1.0 {
        // 0.5 → 1/2, 0.4 → 1/2.5 is not a real stop; 1/n reads right for the common ones.
        let reciprocal = 1.0 / seconds;
        if (reciprocal - reciprocal.round()).abs() < 0.05 {
            format!("1/{}", reciprocal.round() as u64)
        } else {
            format!("{seconds:.1}s")
        }
    } else if (seconds - seconds.round()).abs() < 0.05 {
        format!("{}s", seconds.round() as u64)
    } else {
        format!("{seconds:.1}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates_round_trip() {
        for days in [-1000, 0, 1, 59, 60, 365, 10_957, 20_708, 24_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(days_from_civil(2026, 9, 8)), (2026, 9, 8));
    }

    #[test]
    fn exif_times_parse_and_blank_clocks_do_not() {
        let t = parse_exif_datetime("2026:09:09 06:37:10").unwrap();
        assert_eq!(fmt_clock(t), "06:37");
        assert_eq!(fmt_day(t), "Wed 9 Sep");
        assert_eq!(parse_exif_datetime("0000:00:00 00:00:00"), None);
        assert_eq!(parse_exif_datetime("    :  :     :  :  "), None);
        assert_eq!(parse_exif_datetime(""), None);
    }

    #[test]
    fn notion_timestamps_parse_as_utc() {
        let t = parse_iso_utc("2026-09-18T18:04:00.000Z").unwrap();
        assert_eq!(fmt_clock(t), "18:04");
        assert_eq!(parse_iso_utc("2026-09-18T20:04:00+02:00"), Some(t));
    }

    #[test]
    fn utc_offsets_parse_in_both_spellings() {
        assert_eq!(parse_utc_offset("+02:00"), Some(7200));
        assert_eq!(parse_utc_offset("-0530"), Some(-19_800));
        assert_eq!(parse_utc_offset("02:00"), None);
        assert_eq!(parse_utc_offset("+99:00"), None);
    }

    fn file_with(dto: Option<&str>, offset: Option<&str>, mtime: i64) -> SortFile {
        SortFile {
            id: FileId { card: "c".into(), rel: "DCIM/A.NEF".into() },
            abs: PathBuf::from("A.NEF"),
            thumb: None,
            size: 1,
            mtime,
            blake3: String::new(),
            camera: None,
            shot: Shot {
                date_time_original: dto.map(Into::into),
                offset: offset.map(Into::into),
                subsec: Some("5".into()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn capture_time_uses_the_cameras_own_zone_when_it_has_one() {
        let wall = parse_exif_datetime("2026:09:09 06:37:10").unwrap();
        let (utc, zone) = file_with(Some("2026:09:09 06:37:10"), Some("+02:00"), 0).capture_time();
        assert_eq!(zone, 7200);
        assert_eq!(utc, (wall - 7200) as f64 + 0.5);
    }

    #[test]
    fn capture_time_infers_the_zone_from_the_file_timestamp_otherwise() {
        // The DJI drones write no zone, but stamp the file two hours behind their wall
        // clock, which is SAST seen from UTC.
        let wall = parse_exif_datetime("2026:09:08 10:52:32").unwrap();
        let (utc, zone) = file_with(Some("2026:09:08 10:52:32"), None, wall - 7200 + 1).capture_time();
        assert_eq!(zone, 7200);
        assert_eq!(utc, (wall - 7200) as f64 + 0.5);
    }

    #[test]
    fn a_frame_with_no_clock_falls_back_to_its_file_time() {
        let (utc, _) = file_with(None, None, 1_788_000_000).capture_time();
        assert_eq!(utc, 1_788_000_000.0);
    }

    #[test]
    fn shutter_speeds_read_like_a_camera_display() {
        assert_eq!(fmt_shutter(1.0 / 8000.0), "1/8000");
        assert_eq!(fmt_shutter(1.0 / 125.0), "1/125");
        assert_eq!(fmt_shutter(0.5), "1/2");
        assert_eq!(fmt_shutter(4.0), "4s");
        assert_eq!(fmt_shutter(30.0), "30s");
        assert_eq!(fmt_shutter(1.3), "1.3s");
    }

    #[test]
    fn the_local_offset_is_a_plausible_zone() {
        let offset = local_utc_offset_secs();
        assert!(offset.abs() <= 14 * 3600);
        assert_eq!(offset % 900, 0);
    }
}
