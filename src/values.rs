//! Tag values: what a file should hold once it has been analyzed (`docs/SPEC.md` §2).

use std::fmt;

use crate::rsgain::{AlbumScans, Measurement, Scan};
use crate::settings::{Family, Settings};

/// Every tag draudio manages. Each file ends up with the ones that apply; the rest are removed.
pub const RG_TAGS: [&str; 13] = [
    "replaygain_album_gain",
    "replaygain_album_minmax",
    "replaygain_album_peak",
    "replaygain_album_range",
    "replaygain_algorithm",
    "replaygain_reference_algorithm",
    "replaygain_reference_loudness",
    "replaygain_track_gain",
    "replaygain_track_minmax",
    "replaygain_track_peak",
    "replaygain_track_range",
    "r128_album_gain",
    "r128_track_gain",
];

const REFERENCE_LOUDNESS: &str = "replaygain_reference_loudness";

/// RFC 7845 §5.2.1: R128 gains MUST be in this range.
const R128_RANGE: std::ops::RangeInclusive<i64> = -32768..=32767;

/// The state a file should end up in: for each of RG_TAGS, a value, or None to remove it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted(Vec<(&'static str, Option<String>)>);

impl Wanted {
    fn cleared() -> Wanted {
        Wanted(RG_TAGS.iter().map(|&name| (name, None)).collect())
    }

    fn set(&mut self, name: &str, value: String) {
        let entry = self
            .0
            .iter_mut()
            .find(|(n, _)| *n == name)
            .expect("not a managed tag");
        entry.1 = Some(value);
    }

    /// Every managed tag at the value `value_of` gives it, as `undo` puts a run's old values back.
    pub fn from_fn(mut value_of: impl FnMut(&'static str) -> Option<String>) -> Wanted {
        Wanted(RG_TAGS.iter().map(|&name| (name, value_of(name))).collect())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, value)| value.as_deref())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'static str, Option<&str>)> + '_ {
        self.0.iter().map(|(name, value)| (*name, value.as_deref()))
    }
}

/// A gain no tag can hold, such as a silent album's `inf`. The album fails instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadGain(pub String);

impl fmt::Display for BadGain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "gain {:?} can't be written as a tag", self.0)
    }
}

impl std::error::Error for BadGain {}

/// The tags for the file at `index` of an album. Standalone tracks use their track result
/// as the album result, so a player in album mode treats them like any other track.
pub fn wanted_tags(
    settings: &Settings,
    scans: &AlbumScans,
    index: usize,
    is_opus: bool,
    standalone: bool,
) -> Result<Wanted, BadGain> {
    let mut want = Wanted::cleared();
    for &family in settings.families(is_opus) {
        let scan = scans
            .get(family)
            .expect("scan_album covers every family its files need");
        let track = &scan.tracks[index];
        let album = if standalone {
            settings.album_tags.then_some(track)
        } else {
            scan.album.as_ref()
        };
        finite_gain(track)?;
        album.map(finite_gain).transpose()?;

        match family {
            Family::R128 => {
                want.set("r128_track_gain", format_r128(track)?);
                if let Some(album) = album {
                    want.set("r128_album_gain", format_r128(album)?);
                }
            }
            Family::ReplayGain => {
                want.set("replaygain_track_gain", format!("{} dB", track.gain));
                want.set("replaygain_track_peak", track.peak.clone());
                if let Some(album) = album {
                    want.set("replaygain_album_gain", format!("{} dB", album.gain));
                    want.set("replaygain_album_peak", album.peak.clone());
                }
                if settings.reference_loudness {
                    want.set(REFERENCE_LOUDNESS, reference_loudness(settings));
                }
            }
        }
    }
    Ok(want)
}

/// Tags a fully processed file must have; a value is given where it doesn't depend on the audio.
pub fn expected_tags(settings: &Settings, is_opus: bool) -> Vec<(&'static str, Option<String>)> {
    let dummy = Measurement {
        gain: "0.00".to_string(),
        peak: "1.000000".to_string(),
    };
    let scan = Scan {
        tracks: vec![dummy.clone()],
        album: settings.album_tags.then_some(dummy),
    };
    let scans = AlbumScans {
        replaygain: Some(scan.clone()),
        r128: Some(scan),
    };
    let want = wanted_tags(settings, &scans, 0, is_opus, false).expect("the dummy gain is finite");
    want.iter()
        .filter_map(|(name, value)| {
            let value = value?;
            Some((
                name,
                (name == REFERENCE_LOUDNESS).then(|| value.to_string()),
            ))
        })
        .collect()
}

pub fn reference_loudness(settings: &Settings) -> String {
    format!("{:.2} LUFS", settings.target_loudness)
}

fn finite_gain(result: &Measurement) -> Result<f64, BadGain> {
    result
        .gain
        .parse::<f64>()
        .ok()
        .filter(|gain| gain.is_finite())
        .ok_or_else(|| BadGain(result.gain.clone()))
}

fn format_r128(result: &Measurement) -> Result<String, BadGain> {
    let value = q7_8(finite_gain(result)?);
    if !R128_RANGE.contains(&value) {
        return Err(BadGain(result.gain.clone()));
    }
    Ok(value.to_string())
}

/// Q7.8 fixed point per RFC 7845, rounding half to even.
fn q7_8(gain: f64) -> i64 {
    (gain * 256.0).round_ties_even() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{OpusMode, OpusSettings};

    fn measurement(gain: &str, peak: &str) -> Measurement {
        Measurement {
            gain: gain.to_string(),
            peak: peak.to_string(),
        }
    }

    fn scan(track: Measurement, album: Option<Measurement>) -> Scan {
        Scan {
            tracks: vec![track],
            album,
        }
    }

    /// As rsgain would report them: the R128 scan comes out 5 dB lower at -23 LUFS.
    fn scans() -> AlbumScans {
        AlbumScans {
            replaygain: Some(scan(
                measurement("-6.54", "0.988553"),
                Some(measurement("-7.10", "1.020000")),
            )),
            r128: Some(scan(
                measurement("-11.54", "0.988553"),
                Some(measurement("-12.10", "1.020000")),
            )),
        }
    }

    fn with_opus_mode(mode: OpusMode) -> Settings {
        Settings {
            opus: OpusSettings {
                mode,
                ..OpusSettings::default()
            },
            ..Settings::default()
        }
    }

    fn user_settings() -> Settings {
        Settings {
            album_aes77: true,
            true_peak: true,
            reference_loudness: true,
            preserve_timestamps: true,
            ..with_opus_mode(OpusMode::Both)
        }
    }

    #[test]
    fn standard() {
        let want = wanted_tags(&user_settings(), &scans(), 0, false, false).unwrap();
        assert_eq!(want.get("replaygain_track_gain"), Some("-6.54 dB"));
        assert_eq!(want.get("replaygain_track_peak"), Some("0.988553"));
        assert_eq!(want.get("replaygain_album_gain"), Some("-7.10 dB"));
        assert_eq!(want.get("replaygain_album_peak"), Some("1.020000"));
        assert_eq!(
            want.get("replaygain_reference_loudness"),
            Some("-18.00 LUFS")
        );
        for name in [
            "replaygain_track_range",
            "replaygain_album_range",
            "r128_track_gain",
            "r128_album_gain",
        ] {
            assert_eq!(want.get(name), None);
        }
    }

    #[test]
    fn every_managed_tag_is_listed_in_order() {
        let want = wanted_tags(&Settings::default(), &scans(), 0, false, false).unwrap();
        assert_eq!(
            want.iter().map(|(name, _)| name).collect::<Vec<_>>(),
            RG_TAGS
        );
    }

    #[test]
    fn default_opus_tags_follow_rfc_7845() {
        // R128 tags only, from the -23 LUFS scan: -11.54 * 256 and -12.10 * 256.
        let settings = Settings {
            reference_loudness: true,
            ..Settings::default()
        };
        let want = wanted_tags(&settings, &scans(), 0, true, false).unwrap();
        assert_eq!(want.get("r128_track_gain"), Some("-2954"));
        assert_eq!(want.get("r128_album_gain"), Some("-3098"));
        let others: Vec<_> = want
            .iter()
            .filter(|(name, value)| value.is_some() && !name.starts_with("r128_"))
            .collect();
        assert_eq!(others, []);
    }

    #[test]
    fn opus_modes_take_each_tag_from_its_own_scan() {
        let both = wanted_tags(&user_settings(), &scans(), 0, true, false).unwrap();
        assert_eq!(both.get("r128_track_gain"), Some("-2954"));
        assert_eq!(both.get("replaygain_track_gain"), Some("-6.54 dB"));

        let settings = with_opus_mode(OpusMode::Standard);
        let only = wanted_tags(&settings, &scans(), 0, true, false).unwrap();
        assert_eq!(only.get("r128_track_gain"), None);
        assert_eq!(only.get("replaygain_track_gain"), Some("-6.54 dB"));
    }

    #[test]
    fn opus_mode_only_applies_to_opus() {
        let want = wanted_tags(&Settings::default(), &scans(), 0, false, false).unwrap();
        assert_eq!(want.get("r128_track_gain"), None);
        assert_eq!(want.get("replaygain_track_gain"), Some("-6.54 dB"));
    }

    #[test]
    fn standalone_tracks_use_their_own_gain_as_the_album_gain() {
        let want = wanted_tags(&Settings::default(), &scans(), 0, false, true).unwrap();
        assert_eq!(want.get("replaygain_album_gain"), Some("-6.54 dB"));
        assert_eq!(want.get("replaygain_album_peak"), Some("0.988553"));

        let want = wanted_tags(&Settings::default(), &scans(), 0, true, true).unwrap();
        assert_eq!(want.get("r128_album_gain"), Some("-2954"));
    }

    #[test]
    fn no_album_tags() {
        let settings = Settings {
            album_tags: false,
            reference_loudness: false,
            ..user_settings()
        };
        let scans = AlbumScans {
            replaygain: Some(scan(measurement("-6.54", "0.988553"), None)),
            r128: None,
        };
        for standalone in [false, true] {
            let want = wanted_tags(&settings, &scans, 0, false, standalone).unwrap();
            assert_eq!(want.get("replaygain_album_gain"), None);
            assert_eq!(want.get("replaygain_reference_loudness"), None);
        }
        let expected: Vec<_> = expected_tags(&settings, false)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(expected, ["replaygain_track_gain", "replaygain_track_peak"]);
    }

    #[test]
    fn expected_tags_pin_only_the_reference_loudness() {
        let expected = expected_tags(&user_settings(), false);
        assert_eq!(expected.len(), 5);
        for (name, value) in expected {
            let pinned = (name == REFERENCE_LOUDNESS).then(|| "-18.00 LUFS".to_string());
            assert_eq!(value, pinned, "{name}");
        }
    }

    #[test]
    fn reference_loudness_format() {
        assert_eq!(reference_loudness(&Settings::default()), "-18.00 LUFS");
        let settings = Settings {
            target_loudness: -16.0,
            ..Settings::default()
        };
        assert_eq!(reference_loudness(&settings), "-16.00 LUFS");
    }

    #[test]
    fn q7_8_rounds_half_to_even() {
        assert_eq!(q7_8(0.5 / 256.0), 0);
        assert_eq!(q7_8(1.5 / 256.0), 2);
        assert_eq!(q7_8(2.5 / 256.0), 2);
        assert_eq!(q7_8(-0.5 / 256.0), 0);
        assert_eq!(q7_8(-1.5 / 256.0), -2);
    }

    #[test]
    fn a_silent_album_writes_nothing() {
        let silent = scan(
            measurement("0.00", "0.000000"),
            Some(measurement("inf", "0.000000")),
        );
        let scans = AlbumScans {
            replaygain: Some(silent.clone()),
            r128: Some(silent),
        };
        for is_opus in [false, true] {
            let result = wanted_tags(&Settings::default(), &scans, 0, is_opus, false);
            assert_eq!(result, Err(BadGain("inf".to_string())), "opus: {is_opus}");
        }
    }

    #[test]
    fn unreadable_gain_is_an_error_not_zero() {
        let odd = scan(measurement("n/a", "0.000000"), None);
        let scans = AlbumScans {
            replaygain: Some(odd.clone()),
            r128: Some(odd),
        };
        assert!(wanted_tags(&Settings::default(), &scans, 0, false, false).is_err());
        assert!(wanted_tags(&Settings::default(), &scans, 0, true, false).is_err());
    }

    #[test]
    fn r128_values_stay_inside_the_rfc_range() {
        let tag = |gain: &str| {
            let scans = AlbumScans {
                replaygain: None,
                r128: Some(scan(measurement(gain, "1.000000"), None)),
            };
            wanted_tags(&Settings::default(), &scans, 0, true, false)
                .map(|want| want.get("r128_track_gain").map(str::to_string))
        };
        assert_eq!(tag("-128.00"), Ok(Some("-32768".to_string())));
        assert_eq!(tag("127.99"), Ok(Some("32765".to_string())));
        assert_eq!(tag("128.00"), Err(BadGain("128.00".to_string())));
        assert_eq!(tag("-128.01"), Err(BadGain("-128.01".to_string())));
    }
}
