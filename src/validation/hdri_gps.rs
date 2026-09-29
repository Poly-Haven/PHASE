//! Compare the Notion location with a small, spread-out sample of camera RAW headers.
//! Pixel data is never read. A per-file revision cache avoids repeated NAS header reads
//! when the watcher revalidates an unchanged asset.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use rand::seq::SliceRandom;
use rand::SeedableRng;
use walkdir::WalkDir;

use crate::ingest::{exif, is_raw_extension};
use crate::ui::AssetType;
use crate::validation::{Finding, FindingAction, Severity, ValidationContext};

const SAMPLE_LIMIT: usize = 12;
const MAX_DISTANCE_M: f64 = 100.0;

type GpsCache = Mutex<HashMap<PathBuf, (SystemTime, u64, Option<(f64, f64)>)>>;

fn gps_cache() -> &'static GpsCache {
    static CACHE: OnceLock<GpsCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn raw_files(root: &Path) -> Vec<PathBuf> {
    let raw = root.join("raw");
    if !raw.is_dir() {
        return Vec::new();
    }
    // A processed HDRI may keep unrelated shoots in raw/extra. The pano
    // frames are the ones whose location belongs to this asset.
    let pano = raw.join("pano");
    let pano_files = collect_raw_files(&pano);
    if !pano_files.is_empty() {
        return pano_files;
    }
    collect_raw_files(&raw)
}

fn collect_raw_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = WalkDir::new(dir)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| {
            entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| is_raw_extension(&ext.to_ascii_lowercase()))
        })
        .map(|entry| entry.into_path())
        .collect();
    files.sort_unstable();
    files
}

fn gps(path: &Path) -> Option<(f64, f64)> {
    let meta = std::fs::metadata(path).ok()?;
    let revision = (meta.modified().ok()?, meta.len());
    if let Some((_, _, result)) = gps_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(path)
        .filter(|(mtime, size, _)| (*mtime, *size) == revision)
    {
        return *result;
    }

    let result = exif::read_shot(path)
        .ok()
        .and_then(|shot| shot.latitude.zip(shot.longitude));
    gps_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(path.to_path_buf(), (revision.0, revision.1, result));
    result
}

fn sampled_gps(files: &[PathBuf], seed: &str) -> Option<(f64, f64)> {
    // The first RAW tells us whether this camera recorded a fix at all. Most
    // cameras do not, so they cost just one small header read.
    let first = gps(files.first()?)?;
    let mut positions = vec![first];
    let mut remainder: Vec<_> = files.iter().skip(1).collect();
    let mut rng = rand::rngs::StdRng::from_seed(*blake3::hash(seed.as_bytes()).as_bytes());
    remainder.shuffle(&mut rng);
    for path in remainder.into_iter().take(SAMPLE_LIMIT - 1) {
        if let Some(position) = gps(path) {
            positions.push(position);
        }
    }
    let median = |mut values: Vec<f64>| {
        values.sort_by(f64::total_cmp);
        let middle = values.len() / 2;
        if values.len() % 2 == 0 {
            (values[middle - 1] + values[middle]) / 2.0
        } else {
            values[middle]
        }
    };
    Some((
        median(positions.iter().map(|position| position.0).collect()),
        median(positions.iter().map(|position| position.1).collect()),
    ))
}

fn distance_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (lat1, lon1, lat2, lon2) = (
        a.0.to_radians(),
        a.1.to_radians(),
        b.0.to_radians(),
        b.1.to_radians(),
    );
    let h = ((lat2 - lat1) / 2.0).sin().powi(2)
        + lat1.cos() * lat2.cos() * ((lon2 - lon1) / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * h.sqrt().min(1.0).asin()
}

fn format_distance(distance: f64) -> String {
    if distance > 1000.0 {
        format!("{:.1}km", distance / 1000.0)
    } else {
        format!("{:.0}m", distance.ceil())
    }
}

fn parse_notion_gps(text: &str) -> Option<(f64, f64)> {
    let numbers: Vec<f64> = text
        .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .filter(|part| !part.is_empty() && *part != "-" && *part != ".")
        .filter_map(|part| part.parse().ok())
        .collect();
    let (lat, lon) = if text.contains('°') && numbers.len() >= 6 {
        let degrees = |d: f64, m: f64, s: f64| d.abs() + m / 60.0 + s / 3600.0;
        let mut lat = degrees(numbers[0], numbers[1], numbers[2]);
        let mut lon = degrees(numbers[3], numbers[4], numbers[5]);
        let hemispheres: Vec<_> = text
            .to_uppercase()
            .chars()
            .filter(|c| matches!(c, 'N' | 'S' | 'E' | 'W'))
            .collect();
        if hemispheres.first() == Some(&'S') {
            lat = -lat;
        }
        if hemispheres.get(1) == Some(&'W') {
            lon = -lon;
        }
        (lat, lon)
    } else if numbers.len() >= 2 {
        (numbers[0], numbers[1])
    } else {
        return None;
    };
    (lat.abs() <= 90.0 && lon.abs() <= 180.0).then_some((lat, lon))
}

pub(crate) fn run(ctx: &ValidationContext) -> Vec<Finding> {
    if ctx.key.asset_type != AssetType::Hdris {
        return Vec::new();
    }
    let files = [&ctx.prod_root, &ctx.local_root]
        .into_iter()
        .chain(ctx.archive_root.as_ref())
        .map(|root| raw_files(root))
        .find(|files| !files.is_empty());
    let Some(files) = files else {
        return Vec::new();
    };
    let Some(raw) = sampled_gps(&files, &ctx.key.slug) else {
        return Vec::new();
    };
    let notion = ctx
        .notion_gps
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match notion {
        None => vec![Finding {
            severity: Severity::Warning,
            text: "GPS in raw files,".into(),
            dismiss_id: None,
            action: Some(FindingAction::AddGps(format!("{:.6}, {:.6}", raw.0, raw.1))),
        }],
        Some(text) => match parse_notion_gps(text).map(|notion| distance_m(raw, notion)) {
            Some(distance) if distance > MAX_DISTANCE_M => vec![Finding {
                severity: Severity::Warning,
                text: format!(
                    "Raw GPS differs from Notion by {} ({:.6}, {:.6})",
                    format_distance(distance),
                    raw.0,
                    raw.1
                ),
                dismiss_id: Some("hdri-gps-mismatch"),
                action: None,
            }],
            _ => Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::RowKey;

    fn tiff_with_gps(latitude: f64, longitude: f64) -> Vec<u8> {
        let mut bytes = vec![0; 248];
        bytes[..8].copy_from_slice(b"II\x2a\x00\x08\x00\x00\x00");
        bytes[8..10].copy_from_slice(&1u16.to_le_bytes());
        bytes[10..12].copy_from_slice(&0x8825u16.to_le_bytes());
        bytes[12..14].copy_from_slice(&4u16.to_le_bytes());
        bytes[14..18].copy_from_slice(&1u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&100u32.to_le_bytes());
        bytes[100..102].copy_from_slice(&4u16.to_le_bytes());
        let mut entry = |index: usize, tag: u16, kind: u16, count: u32, value: [u8; 4]| {
            let at = 102 + 12 * index;
            bytes[at..at + 2].copy_from_slice(&tag.to_le_bytes());
            bytes[at + 2..at + 4].copy_from_slice(&kind.to_le_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&count.to_le_bytes());
            bytes[at + 8..at + 12].copy_from_slice(&value);
        };
        entry(
            0,
            1,
            2,
            2,
            [if latitude < 0.0 { b'S' } else { b'N' }, 0, 0, 0],
        );
        entry(1, 2, 5, 3, 200u32.to_le_bytes());
        entry(
            2,
            3,
            2,
            2,
            [if longitude < 0.0 { b'W' } else { b'E' }, 0, 0, 0],
        );
        entry(3, 4, 5, 3, 224u32.to_le_bytes());
        for (offset, coordinate) in [(200, latitude), (224, longitude)] {
            let value = coordinate.abs();
            let degrees = value.floor() as u32;
            let minutes = ((value - degrees as f64) * 60.0).floor() as u32;
            let seconds = ((value - degrees as f64 - minutes as f64 / 60.0) * 3600.0 * 100_000.0)
                .round() as u32;
            for (index, (numerator, denominator)) in
                [(degrees, 1u32), (minutes, 1u32), (seconds, 100_000u32)]
                    .into_iter()
                    .enumerate()
            {
                let at = offset + 8 * index;
                bytes[at..at + 4].copy_from_slice(&numerator.to_le_bytes());
                bytes[at + 4..at + 8].copy_from_slice(&denominator.to_le_bytes());
            }
        }
        bytes
    }

    fn context(root: &Path, notion_gps: Option<&str>) -> ValidationContext {
        ValidationContext {
            key: RowKey {
                asset_type: AssetType::Hdris,
                slug: "location".into(),
            },
            status: None,
            status_options: Vec::new(),
            notion_gps: notion_gps.map(str::to_owned),
            local_root: root.join("local"),
            prod_root: root.join("prod"),
            archive_root: Some(root.join("archive")),
        }
    }

    #[test]
    fn gps_is_read_from_multiple_tiff_based_raw_extensions() {
        let temp = tempfile::tempdir().unwrap();
        for ext in ["DNG", "NEF", "ARW", "CR2"] {
            let path = temp.path().join(format!("frame.{ext}"));
            std::fs::write(&path, tiff_with_gps(-34.323298, 21.507299)).unwrap();
            let position = gps(&path).unwrap();
            assert!((position.0 + 34.323298).abs() < 1e-6);
            assert!((position.1 - 21.507299).abs() < 1e-6);
        }
    }

    #[test]
    fn only_samples_when_first_raw_has_gps_and_reads_at_most_twelve() {
        let temp = tempfile::tempdir().unwrap();
        let raw = temp.path().join("prod/raw/pano");
        std::fs::create_dir_all(&raw).unwrap();
        std::fs::write(raw.join("000.DNG"), b"not a camera file").unwrap();
        for index in 1..30 {
            std::fs::write(
                raw.join(format!("{index:03}.NEF")),
                tiff_with_gps(-34.0, 21.0),
            )
            .unwrap();
        }
        let ctx = context(temp.path(), None);
        assert!(run(&ctx).is_empty());

        std::fs::write(raw.join("000.DNG"), tiff_with_gps(-34.0, 21.0)).unwrap();
        let findings = run(&ctx);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].text, "GPS in raw files,");
        assert_eq!(
            findings[0].action,
            Some(FindingAction::AddGps("-34.000000, 21.000000".into()))
        );
        let read_count = gps_cache()
            .lock()
            .unwrap()
            .keys()
            .filter(|path| path.starts_with(temp.path()))
            .count();
        assert_eq!(read_count, SAMPLE_LIMIT);
    }

    #[test]
    fn median_is_compared_to_notion_with_a_strict_hundred_metre_threshold() {
        let temp = tempfile::tempdir().unwrap();
        let raw = temp.path().join("prod/raw");
        std::fs::create_dir_all(&raw).unwrap();
        for index in 0..12 {
            let latitude = if index == 0 { -33.0 } else { -34.323298 };
            std::fs::write(
                raw.join(format!("{index:03}.DNG")),
                tiff_with_gps(latitude, 21.507299),
            )
            .unwrap();
        }
        assert!(run(&context(temp.path(), Some("-34.324188, 21.507299"))).is_empty());
        assert_eq!(
            run(&context(temp.path(), Some("-34.324208, 21.507299")))[0].text,
            "Raw GPS differs from Notion by 102m (-34.323298, 21.507299)"
        );
        let findings = run(&context(temp.path(), Some("-34.391473, 21.429295")));
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Warning);
        assert!(findings[0]
            .text
            .starts_with("Raw GPS differs from Notion by "));
        assert!(findings[0].text.ends_with("km (-34.323298, 21.507299)"));
    }

    #[test]
    fn pano_gps_is_used_when_extra_contains_shots_from_elsewhere() {
        let temp = tempfile::tempdir().unwrap();
        let raw = temp.path().join("prod/raw");
        std::fs::create_dir_all(raw.join("extra")).unwrap();
        std::fs::create_dir_all(raw.join("pano")).unwrap();
        for index in 0..24 {
            std::fs::write(
                raw.join("extra").join(format!("{index:03}.DNG")),
                tiff_with_gps(-34.30, 20.59),
            )
            .unwrap();
        }
        for index in 0..12 {
            std::fs::write(
                raw.join("pano").join(format!("{index:03}.DNG")),
                tiff_with_gps(-34.397484, 21.727674),
            )
            .unwrap();
        }

        let files = raw_files(&temp.path().join("prod"));
        assert_eq!(files.len(), 12);
        assert!(files.iter().all(|path| path.starts_with(raw.join("pano"))));
        assert!(run(&context(
            temp.path(),
            Some("-34.39748361111111 21.727673777777778")
        ))
        .is_empty());
    }

    #[test]
    fn distance_label_switches_to_kilometres_above_one_thousand_metres() {
        assert_eq!(format_distance(100.01), "101m");
        assert_eq!(format_distance(1000.0), "1000m");
        assert_eq!(format_distance(1000.01), "1.0km");
        assert_eq!(format_distance(12_345.0), "12.3km");
    }

    #[test]
    fn archived_raws_are_checked_when_prod_has_none() {
        let temp = tempfile::tempdir().unwrap();
        let raw = temp.path().join("archive/raw");
        std::fs::create_dir_all(&raw).unwrap();
        std::fs::write(raw.join("frame.DNG"), tiff_with_gps(-34.0, 21.0)).unwrap();
        let findings = run(&context(temp.path(), None));
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].action,
            Some(FindingAction::AddGps("-34.000000, 21.000000".into()))
        );
    }

    #[test]
    #[ignore = "set PHASE_GPS_SAMPLE to a camera RAW on an accessible drive"]
    fn reads_gps_from_a_real_raw_header() {
        let path = std::env::var_os("PHASE_GPS_SAMPLE").expect("PHASE_GPS_SAMPLE");
        let position = gps(Path::new(&path)).expect("RAW header should contain GPS");
        println!("GPS: {:.6}, {:.6}", position.0, position.1);
    }
}
