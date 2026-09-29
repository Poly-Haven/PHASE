//! Where the sun was, for checking a card's "sunrise" or "dusk" against when a set was shot.
//!
//! Wall-clock hours only work for one season in one country: sunrise in Cape Town moves by
//! more than an hour across the year, and a shoot abroad moves it arbitrarily. The sun's
//! elevation at the place and moment of the shoot means the same thing everywhere. This is
//! the usual low-precision solar position (good to a fraction of a degree), which is far
//! more than a word like "dawn" can distinguish.

/// The sun's elevation above the horizon in degrees, and whether it is still rising
/// (morning) rather than setting, at `utc_seconds` for a place in decimal degrees.
pub fn position(latitude: f64, longitude: f64, utc_seconds: f64) -> (f64, bool) {
    let days = utc_seconds / 86_400.0 + 2_440_587.5 - 2_451_545.0;
    let mean_longitude = (280.460 + 0.985_647_4 * days).rem_euclid(360.0);
    let anomaly = (357.528 + 0.985_600_3 * days).rem_euclid(360.0).to_radians();
    let ecliptic = (mean_longitude + 1.915 * anomaly.sin() + 0.020 * (2.0 * anomaly).sin()).to_radians();
    let obliquity = (23.439 - 0.000_000_4 * days).to_radians();
    let right_ascension = (obliquity.cos() * ecliptic.sin()).atan2(ecliptic.cos());
    let declination = (obliquity.sin() * ecliptic.sin()).asin();
    let sidereal_hours = (18.697_374_558 + 24.065_709_824_419_08 * days).rem_euclid(24.0);
    let local_sidereal = (sidereal_hours * 15.0 + longitude).to_radians();
    let mut hour_angle = (local_sidereal - right_ascension).to_degrees().rem_euclid(360.0);
    if hour_angle > 180.0 {
        hour_angle -= 360.0;
    }
    let lat = latitude.to_radians();
    let elevation = (lat.sin() * declination.sin()
        + lat.cos() * declination.cos() * hour_angle.to_radians().cos())
    .asin()
    .to_degrees();
    (elevation, hour_angle < 0.0)
}

/// A word in a card's name that says when it was shot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeWord {
    Dawn,
    Sunrise,
    Morning,
    Midday,
    Afternoon,
    GoldenHour,
    Sunset,
    Dusk,
    Night,
}

impl TimeWord {
    /// The words photographers actually used, including the misspellings in the first
    /// trip's pre-sort.
    pub fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "dawn" | "daybreak" => TimeWord::Dawn,
            "sunrise" | "surise" => TimeWord::Sunrise,
            "morning" | "mornig" => TimeWord::Morning,
            "midday" | "miday" | "noon" => TimeWord::Midday,
            "afternoon" => TimeWord::Afternoon,
            "goldenhour" | "golden" => TimeWord::GoldenHour,
            "sunset" | "suset" => TimeWord::Sunset,
            "dusk" | "twilight" => TimeWord::Dusk,
            "night" | "stars" | "moonrise" => TimeWord::Night,
            _ => return None,
        })
    }

    /// Whether the sun at this elevation, rising or not, fits the word. Generous on
    /// purpose: a word is a hint from memory, so only a clear contradiction should count.
    pub fn fits(self, elevation: f64, rising: bool) -> bool {
        match self {
            TimeWord::Dawn => rising && (-14.0..=4.0).contains(&elevation),
            TimeWord::Sunrise => rising && (-6.0..=14.0).contains(&elevation),
            TimeWord::Morning => rising && (-2.0..=60.0).contains(&elevation),
            TimeWord::Midday => elevation >= 25.0,
            TimeWord::Afternoon => !rising && (0.0..=65.0).contains(&elevation),
            TimeWord::GoldenHour => (-4.0..=15.0).contains(&elevation),
            TimeWord::Sunset => !rising && (-6.0..=14.0).contains(&elevation),
            TimeWord::Dusk => !rising && (-14.0..=4.0).contains(&elevation),
            TimeWord::Night => elevation <= -8.0,
        }
    }
}

/// Fallback when nothing says where a shoot was: the same check against local wall-clock
/// hours, as it stood on the day (roughly a southern-African spring, where this was tuned).
pub fn fits_wall_clock(word: TimeWord, local_hour: f64) -> bool {
    let (from, to) = match word {
        TimeWord::Dawn => (4.5, 7.0),
        TimeWord::Sunrise => (5.3, 7.6),
        TimeWord::Morning => (6.0, 11.0),
        TimeWord::Midday => (10.5, 14.5),
        TimeWord::Afternoon => (12.5, 17.8),
        TimeWord::GoldenHour => (16.3, 18.8),
        TimeWord::Sunset => (16.8, 19.2),
        TimeWord::Dusk => (17.8, 20.0),
        TimeWord::Night => (19.0, 29.0),
    };
    let hour = local_hour.rem_euclid(24.0);
    (from..=to).contains(&hour) || (from..=to).contains(&(hour + 24.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::parse_iso_utc;

    fn at(iso: &str) -> f64 {
        parse_iso_utc(iso).unwrap() as f64
    }

    #[test]
    fn the_sun_is_where_the_almanac_says() {
        // Pendoorn, -32.35, 18.99. Sunrise there on 13 Sep 2026 is about 06:44 SAST
        // (04:44 UTC) and solar noon about 12:36 SAST.
        let (lat, lon) = (-32.35, 18.99);
        let (sunrise, rising) = position(lat, lon, at("2026-09-13T04:44:00Z"));
        assert!(sunrise.abs() < 1.5, "elevation at sunrise was {sunrise}");
        assert!(rising);
        let (noon, _) = position(lat, lon, at("2026-09-13T10:36:00Z"));
        // 90 - (32.35 + declination): the sun is still about 3.5 degrees north of the
        // equator in mid September, so it stands lower at a southern noon.
        assert!((noon - 54.2).abs() < 1.5, "noon elevation was {noon}");
        let (_, rising) = position(lat, lon, at("2026-09-13T14:00:00Z"));
        assert!(!rising);
        let (midnight, _) = position(lat, lon, at("2026-09-13T22:00:00Z"));
        assert!(midnight < -40.0);
    }

    #[test]
    fn shoots_from_the_first_trip_fit_their_names() {
        // Whispering Hope, about -30.6, 25.9.
        let (lat, lon) = (-30.6, 25.9);
        let fits = |word: TimeWord, iso: &str| {
            let (elevation, rising) = position(lat, lon, at(iso));
            word.fits(elevation, rising)
        };
        assert!(fits(TimeWord::Sunrise, "2026-09-09T04:40:00Z"));
        assert!(fits(TimeWord::Sunset, "2026-09-08T16:04:00Z"));
        assert!(fits(TimeWord::Dusk, "2026-09-09T16:10:00Z"));
        assert!(fits(TimeWord::Night, "2026-09-09T20:00:00Z"));
        assert!(!fits(TimeWord::Sunrise, "2026-09-08T16:04:00Z"), "a sunset is not a sunrise");
        assert!(!fits(TimeWord::Morning, "2026-09-13T15:53:00Z"));
    }

    #[test]
    fn misspelt_words_still_count() {
        assert_eq!(TimeWord::parse("mornig"), Some(TimeWord::Morning));
        assert_eq!(TimeWord::parse("surise"), Some(TimeWord::Sunrise));
        assert_eq!(TimeWord::parse("overcast"), None);
    }

    #[test]
    fn the_wall_clock_fallback_wraps_past_midnight() {
        assert!(fits_wall_clock(TimeWord::Night, 23.0));
        assert!(fits_wall_clock(TimeWord::Night, 2.0));
        assert!(!fits_wall_clock(TimeWord::Night, 12.0));
    }
}
