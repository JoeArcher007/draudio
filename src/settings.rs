//! Settings: what they are, where they live, and how a file of them is written and changed.
//! Defaults follow the specifications in `docs/SPEC.md`. Files are found where the XDG Base
//! Directory Specification says, and importing from Picard's config is a convenience for people
//! moving over.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::grouping::DiscsApart;
use crate::sound::graph;
use crate::text::{printable, shown};
use crate::xdg;

const PLUGIN_SECTION: &str = "plugin.74807b76-c451-419f-bbd4-42a78e2444a6";

const FILE_NAME: &str = "config.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipMode {
    Disabled,
    Positive,
    Always,
}

impl ClipMode {
    pub fn flag(self) -> &'static str {
        match self {
            ClipMode::Disabled => "n",
            ClipMode::Positive => "p",
            ClipMode::Always => "a",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            ClipMode::Disabled => "off",
            ClipMode::Positive => "positive gain only",
            ClipMode::Always => "always",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpusMode {
    Standard,
    R128,
    Both,
}

/// What a run leaves alone when a file's audio is damaged (`docs/SPEC.md` §9). rsgain only hears
/// the audio that's left, so a damaged file's gain isn't its song's, and it pulls its album's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkipDamaged {
    /// The damaged file, which its album is then measured without.
    File,
    /// The damaged file's whole album.
    Album,
    /// Nothing: a damaged file is tagged like any other.
    Nothing,
}

/// What a run does with a file that has more than one name: hard links to it, which a torrent
/// client or a library manager may have made (`docs/SPEC.md` §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HardLinks {
    /// Its whole album, which isn't measured or written, so no album is half tagged.
    Leave,
    /// Every name stays on the one file, which every name then sees written.
    Keep,
    /// The name being written gets a new file of its own, and the others keep the old one.
    Split,
}

/// What CUE Medic does with old audio once the tracks that replace it are proved
/// (`docs/SPEC.md` §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Replaced {
    /// The freedesktop.org Trash, or `Wounded audio` where there's no trash to use.
    Trash,
    /// A `Wounded audio` folder in the album, each name ending `.woundedaudio`.
    Folder,
    Delete,
}

/// How hard `flac` works at making CUE Medic's tracks small. Every level gives the same audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// `flac`'s `-0` to `-8`.
    Level(u8),
    /// The most `flac` does within the Subset every player plays: `-8` with an exhaustive model
    /// search, a search of the coefficients' precision, Rice partitions to order 8 and more
    /// windows. About 70 times `-8`'s work, for 0.15% less on real music.
    Max,
}

impl Compression {
    /// What `flac` is told.
    pub fn flags(self) -> Vec<String> {
        match self {
            Compression::Level(level) => vec![format!("-{level}")],
            Compression::Max => ["-8", "-e", "-p", "-r", "8", "-A", "subdivide_tukey(5)"]
                .map(str::to_string)
                .to_vec(),
        }
    }
}

impl Serialize for Compression {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Compression::Level(level) => serializer.serialize_u8(*level),
            Compression::Max => serializer.serialize_str("max"),
        }
    }
}

impl<'de> Deserialize<'de> for Compression {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Compression;
            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a level from 0 to 8, or \"max\"")
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Compression, E> {
                u8::try_from(value)
                    .map(Compression::Level)
                    .map_err(|_| E::custom(format!("{value} isn't a level from 0 to 8")))
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Compression, E> {
                self.visit_i64(i64::try_from(value).unwrap_or(i64::MAX))
            }
            // Text, as the settings screen and `settings set` give a choice.
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Compression, E> {
                match value {
                    "max" => Ok(Compression::Max),
                    digits => digits.parse::<u8>().map(Compression::Level).map_err(|_| {
                        E::custom(format!("{value:?} isn't a level from 0 to 8, or \"max\""))
                    }),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// CUE Medic's own group of settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CueMedicSettings {
    pub replaced: Replaced,
    pub compression_level: Compression,
}

impl Default for CueMedicSettings {
    fn default() -> Self {
        CueMedicSettings {
            // The Trash, as a file manager would use, wherever there is one (`docs/SPEC.md` §10).
            replaced: Replaced::Trash,
            // The most `flac` does within the Subset. Any level gives the same audio, and `-j`
            // keeps it quick.
            compression_level: Compression::Max,
        }
    }
}

impl CueMedicSettings {
    fn is_default(&self) -> bool {
        *self == CueMedicSettings::default()
    }
}

/// The two kinds of gain tag. Each has its own reference level and options, so each gets its
/// own rsgain run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    ReplayGain,
    R128,
}

/// Opus's own group of settings. The defaults are RFC 7845 to the letter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpusSettings {
    pub mode: OpusMode,
    // These apply to R128 tags. REPLAYGAIN_* tags in an Opus file use the main options, so they
    // match every other file.
    pub target_loudness: f64,
    pub clip_mode: ClipMode,
    pub max_peak: f64,
}

impl Default for OpusSettings {
    fn default() -> Self {
        OpusSettings {
            mode: OpusMode::R128,
            target_loudness: -23.0,
            // The tags MUST correctly represent the normalization gain, and there's no peak tag.
            clip_mode: ClipMode::Disabled,
            max_peak: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub rsgain_command: String,
    pub album_tags: bool,
    pub album_aes77: bool,
    pub true_peak: bool,
    pub reference_loudness: bool,
    pub target_loudness: f64,
    pub clip_mode: ClipMode,
    pub max_peak: f64,
    pub preserve_timestamps: bool,
    pub check_health: bool,
    /// Needs `check_health`, since nothing else finds damage.
    pub skip_damaged: SkipDamaged,
    /// What to do with a file that has other names.
    pub hard_links: HardLinks,
    /// Check each file again after writing it, and put it back if it got worse.
    pub prove_writes: bool,
    /// Lay out each file the way an edit would leave it, even if its tags are already right.
    pub force_tidy: bool,
    /// Let `force_tidy` move audio, into a new file, where there's no room to tidy in place.
    pub tidy_moves_audio: bool,
    /// Releases whose discs are each an album of their own, by MusicBrainz release ID. Left out
    /// of the text while empty, so that it can't change `fingerprint`, which earlier runs'
    /// records hold.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub discs_apart: Vec<String>,
    pub flac_command: String,
    pub ffmpeg_command: String,
    /// Albums to analyze in parallel. None: one per CPU.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jobs: Option<usize>,
    pub opus: OpusSettings,
    /// The size of the pictures `--graphs` draws.
    pub graphs: graph::Size,
    /// Left out of the text while at its defaults, so that it can't change `fingerprint`, which
    /// earlier runs' records hold.
    #[serde(skip_serializing_if = "CueMedicSettings::is_default")]
    pub cue_medic: CueMedicSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            rsgain_command: "rsgain".to_string(),
            album_tags: true,
            album_aes77: false,
            true_peak: false,
            reference_loudness: false,
            target_loudness: -18.0,
            clip_mode: ClipMode::Positive,
            max_peak: 0.0,
            preserve_timestamps: false,
            check_health: true,
            // Better a re-rip than an album tagged without every track counted.
            skip_damaged: SkipDamaged::Album,
            // Whatever made the other names may need the old file as it is.
            hard_links: HardLinks::Leave,
            prove_writes: true,
            force_tidy: false,
            tidy_moves_audio: false,
            // A release is one album, all discs, as ReplayGain's album is.
            discs_apart: Vec::new(),
            flac_command: "flac".to_string(),
            ffmpeg_command: "ffmpeg".to_string(),
            jobs: None,
            opus: OpusSettings::default(),
            graphs: graph::Size::default(),
            cue_medic: CueMedicSettings::default(),
        }
    }
}

impl Settings {
    /// The kinds of gain tag a file gets.
    pub fn families(&self, is_opus: bool) -> &'static [Family] {
        match (is_opus, self.opus.mode) {
            (false, _) | (true, OpusMode::Standard) => &[Family::ReplayGain],
            (true, OpusMode::R128) => &[Family::R128],
            (true, OpusMode::Both) => &[Family::ReplayGain, Family::R128],
        }
    }

    /// rsgain options for an analysis that never writes tags itself.
    pub fn rsgain_args(&self, family: Family) -> Vec<String> {
        let (target, clip_mode, max_peak) = match family {
            Family::ReplayGain => (self.target_loudness, self.clip_mode, self.max_peak),
            Family::R128 => (
                self.opus.target_loudness,
                self.opus.clip_mode,
                self.opus.max_peak,
            ),
        };
        let mut args: Vec<String> = ["custom", "-O", "-s", "s"].map(String::from).into();
        if self.album_tags {
            args.push("-a".to_string());
        }
        if self.album_aes77 {
            args.push("-e".to_string());
        }
        // Only clipping protection uses the peak of an R128 scan, and true peak is slower.
        if self.true_peak && (family == Family::ReplayGain || clip_mode != ClipMode::Disabled) {
            args.push("-t".to_string());
        }
        args.extend(["-l".to_string(), target.to_string()]);
        args.extend(["-c".to_string(), clip_mode.flag().to_string()]);
        args.extend(["-m".to_string(), max_peak.to_string()]);
        args
    }

    /// The releases whose discs are albums of their own, as grouping compares them.
    pub fn discs_apart(&self) -> DiscsApart {
        DiscsApart::new(&self.discs_apart)
    }

    pub fn effective_jobs(&self) -> usize {
        self.jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from))
    }

    pub fn describe(&self) -> String {
        let mut parts = vec![
            format!("target {} LUFS", self.target_loudness),
            (if self.true_peak {
                "true peak"
            } else {
                "sample peak"
            })
            .to_string(),
            format!(
                "clipping protection {} (max peak {} dB)",
                self.clip_mode.describe(),
                self.max_peak
            ),
        ];
        parts.push(
            match (self.album_tags, self.album_aes77) {
                (true, true) => "album gain (AES77: loudest track)",
                (true, false) => "album gain",
                (false, _) => "no album gain",
            }
            .to_string(),
        );
        if self.reference_loudness {
            parts.push("reference loudness tag".to_string());
        }
        let opus = &self.opus;
        let target = opus.target_loudness;
        parts.push(match opus.mode {
            OpusMode::Standard => "Opus: standard tags".to_string(),
            OpusMode::R128 => format!("Opus: R128 tags at {target} LUFS"),
            OpusMode::Both => format!("Opus: standard + R128 tags at {target} LUFS"),
        });
        if opus.mode != OpusMode::Standard && opus.clip_mode != ClipMode::Disabled {
            parts.push(format!(
                "R128 clipping protection {} (max peak {} dB)",
                opus.clip_mode.describe(),
                opus.max_peak
            ));
        }
        parts.join(", ")
    }

    /// Refuses what rsgain would reject or silently change.
    pub fn validate(&self) -> Result<(), String> {
        let target = |name, value| {
            if valid_target(value) {
                Ok(())
            } else {
                Err(format!(
                    "{name} must be a whole number from -30 to -5, not {value}"
                ))
            }
        };
        let max_peak = |name, value| {
            if valid_max_peak(value) {
                Ok(())
            } else {
                Err(format!("{name} must be from -5 to 0, not {value}"))
            }
        };
        target("target_loudness", self.target_loudness)?;
        max_peak("max_peak", self.max_peak)?;
        target("opus.target_loudness", self.opus.target_loudness)?;
        max_peak("opus.max_peak", self.opus.max_peak)?;
        if self.jobs == Some(0) {
            return Err("jobs must be at least 1".to_string());
        }
        if self.tidy_moves_audio && !(self.check_health && self.prove_writes) {
            return Err(
                "tidy_moves_audio needs check_health and prove_writes, since audio may \
                        only move when the move is proved"
                    .to_string(),
            );
        }
        for (name, command) in [
            ("rsgain_command", &self.rsgain_command),
            ("flac_command", &self.flac_command),
            ("ffmpeg_command", &self.ffmpeg_command),
        ] {
            if command.trim().is_empty() {
                return Err(format!("{name} can't be empty"));
            }
        }
        if let Some(wrong) = self.discs_apart.iter().find(|id| !is_release_id(id)) {
            return Err(format!(
                "discs_apart holds MusicBrainz release IDs, like \
                 \"0a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d\", and {wrong:?} isn't one"
            ));
        }
        if let Compression::Level(level) = self.cue_medic.compression_level
            && level > 8
        {
            return Err(format!(
                "cue_medic.compression_level must be from 0 to 8, or \"max\", not {level}"
            ));
        }
        self.graphs.validate()
    }

    /// One settings file, on top of the defaults.
    pub fn load(path: &Path) -> io::Result<Settings> {
        let bytes = fs::read(path)?;
        parse(&bytes)
            .map(|(settings, _)| settings)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))
    }

    /// The settings as text, without `jobs`, which only changes how fast a run goes, where rsgain
    /// is, because the version that matters is recorded next to these, or the size of graphs,
    /// which touches nothing in a file.
    pub fn fingerprint(&self) -> io::Result<String> {
        let settings = Settings {
            jobs: None,
            rsgain_command: String::new(),
            graphs: graph::Size::default(),
            // CUE Medic writes no tags, so its settings can't make an album's tags stale.
            cue_medic: CueMedicSettings::default(),
            // Which files are an album changes only the albums it names, and a run's record
            // knows each album by its files, so `--resume` measures one again once they differ.
            discs_apart: Vec::new(),
            ..self.clone()
        };
        toml::to_string(&settings).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// The settings as a TOML table, which is how they're compared and looked up by name.
    pub fn to_table(&self) -> Table {
        let mut table = match Value::try_from(self) {
            Ok(Value::Table(table)) => table,
            _ => unreachable!("settings are a table of plain values"),
        };
        // Left out of the text at its defaults, but every setting has a value here.
        if !table.contains_key("cue_medic")
            && let Ok(value) = Value::try_from(&self.cue_medic)
        {
            table.insert("cue_medic".to_string(), value);
        }
        table
            .entry("discs_apart")
            .or_insert_with(|| Value::Array(Vec::new()));
        table
    }

    /// One setting's value, by a name like `clip_mode` or `opus.mode`.
    pub fn value_of(&self, key: &str) -> Option<Value> {
        lookup(&self.to_table(), key).cloned()
    }

    /// Settings from the text of a Picard.ini. Anything missing or unreadable keeps its default.
    pub fn from_picard_ini(text: &str) -> Settings {
        let mut table = Settings::default().to_table();
        for (key, value) in picard_values(text) {
            set_in(&mut table, key, value);
        }
        Value::Table(table).try_into().unwrap_or_default()
    }
}

/// rsgain refuses anything outside this range and silently drops a fraction.
fn valid_target(value: f64) -> bool {
    (-30.0..=-5.0).contains(&value) && value.fract() == 0.0
}

fn valid_max_peak(value: f64) -> bool {
    (-5.0..=0.0).contains(&value)
}

/// Whether `id` is a MusicBrainz ID: a UUID, 32 hex digits in groups of 8, 4, 4, 4 and 12.
pub fn is_release_id(id: &str) -> bool {
    let groups: Vec<&str> = id.trim().split('-').collect();
    groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|group| group.chars().all(|c| c.is_ascii_hexdigit()))
}

// Where settings live.

/// `$XDG_CONFIG_HOME/draudio/config.toml`: the user's own settings, which come before any others,
/// and the file `draudio settings` changes.
pub fn config_path() -> Option<PathBuf> {
    Some(xdg::config_home()?.join(xdg::APP).join(FILE_NAME))
}

/// Every settings file to look for, most important first: the user's own, then one in each of
/// `$XDG_CONFIG_DIRS`, which is where settings for everyone on a computer go.
pub fn config_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = config_path().into_iter().collect();
    for dir in xdg::config_dirs() {
        let path = dir.join(xdg::APP).join(FILE_NAME);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Settings put together from files, each one's over those of every file after it.
#[derive(Debug, Default)]
pub struct Layers {
    pub settings: Settings,
    /// The files that were read, most important first, with what each one sets.
    pub files: Vec<(PathBuf, Table)>,
    /// Files that are there but can't be opened, and why.
    pub skipped: Vec<(PathBuf, io::Error)>,
}

impl Layers {
    /// Settings from `paths`, most important first, taken one setting at a time, so a file can
    /// change one thing and leave the rest to the files below it. A file that isn't there is
    /// passed over, and so, as the XDG spec asks, is one that can't be opened. One that opens
    /// but is wrong in any way is an error that names it, because a mistake shouldn't quietly
    /// become a default.
    pub fn load(paths: &[PathBuf]) -> Result<Layers, String> {
        let mut layers = Layers::default();
        for path in paths {
            match fs::read(path) {
                Ok(bytes) => {
                    let (_, table) = parse(&bytes).map_err(|e| format!("{}: {e}", shown(path)))?;
                    layers.files.push((path.clone(), table));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => layers.skipped.push((path.clone(), error)),
            }
        }
        let mut merged = Table::new();
        for (_, table) in layers.files.iter().rev() {
            merge(&mut merged, table);
        }
        layers.settings = Value::Table(merged)
            .try_into()
            .map_err(|e: toml::de::Error| e.message().to_string())?;
        layers.settings.validate()?;
        Ok(layers)
    }

    /// Settings from just the one file someone named, which has to be there.
    pub fn load_named(path: &Path) -> Result<Layers, String> {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", shown(path)))?;
        let (settings, table) = parse(&bytes).map_err(|e| format!("{}: {e}", shown(path)))?;
        Ok(Layers {
            settings,
            files: vec![(path.to_path_buf(), table)],
            skipped: Vec::new(),
        })
    }

    /// The file a setting comes from, or None if it's at its default.
    pub fn source(&self, key: &str) -> Option<&Path> {
        self.files
            .iter()
            .find(|(_, table)| lookup(table, key).is_some())
            .map(|(path, _)| path.as_path())
    }

    /// The settings in effect, as TOML, with a note beside each one a file sets saying which.
    pub fn in_effect(&self) -> String {
        let values = self.settings.to_table();
        let defaults = Settings::default().to_table();
        let mut text = String::new();
        for group in GROUPS {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("# {}\n", group.heading));
            if let Some(table) = group.table {
                text.push_str(&format!("[{table}]\n"));
            }
            for option in group.options {
                let key = option.key(group);
                let Some(value) = lookup(&values, &key) else {
                    let unset = option.unset.unwrap_or("not set");
                    text.push_str(&format!("# {} isn't set: {unset}\n", option.name));
                    continue;
                };
                text.push_str(&format!("{} = {}", option.name, written(value)));
                if let Some(path) = self.source(&key) {
                    // Escaped now, since a name can hold a line break, and this is split into lines.
                    text.push_str(&format!("  # from {}", printable(&shown(path))));
                    if let Some(default) = lookup(&defaults, &key).filter(|d| !same(d, value)) {
                        text.push_str(&format!(", default {}", written(default)));
                    }
                }
                text.push('\n');
            }
        }
        text
    }
}

/// A settings file's contents, checked: TOML, which has to be UTF-8, holding only settings
/// draudio knows, each in range.
fn parse(bytes: &[u8]) -> Result<(Settings, Table), String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "isn't UTF-8 text, which TOML has to be")?;
    let settings: Settings = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
    settings.validate()?;
    let table = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
    Ok((settings, table))
}

/// A TOML mistake on one line, saying where it is.
fn toml_error(text: &str, error: &toml::de::Error) -> String {
    let message = error.message().trim_end();
    match error.span().and_then(|span| text.get(..span.start)) {
        Some(before) => format!("line {}: {message}", before.matches('\n').count() + 1),
        None => message.to_string(),
    }
}

/// Puts `top`'s settings over `under`'s, going into tables, so `[opus] mode` in one file leaves
/// another's `[opus] target_loudness` alone.
fn merge(under: &mut Table, top: &Table) {
    for (key, value) in top {
        match (under.get_mut(key), value) {
            (Some(Value::Table(below)), Value::Table(above)) => merge(below, above),
            _ => {
                under.insert(key.clone(), value.clone());
            }
        }
    }
}

/// A setting by name, like `clip_mode` or `opus.mode`.
fn lookup<'a>(table: &'a Table, key: &str) -> Option<&'a Value> {
    match key.split_once('.') {
        Some((outer, inner)) => table.get(outer)?.as_table()?.get(inner),
        None => table.get(key),
    }
}

fn set_in(table: &mut Table, key: &str, value: Value) {
    match key.split_once('.') {
        Some((outer, inner)) => {
            let entry = table
                .entry(outer)
                .or_insert_with(|| Value::Table(Table::new()));
            if let Value::Table(inner_table) = entry {
                inner_table.insert(inner.to_string(), value);
            }
        }
        None => {
            table.insert(key.to_string(), value);
        }
    }
}

fn remove_in(table: &mut Table, key: &str) {
    match key.split_once('.') {
        Some((outer, inner)) => {
            if let Some(Value::Table(inner_table)) = table.get_mut(outer) {
                inner_table.remove(inner);
            }
        }
        None => {
            table.remove(key);
        }
    }
}

/// Whether two values are the same setting: a whole number is the same written -18 or -18.0.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Integer(x), Value::Float(y)) | (Value::Float(y), Value::Integer(x)) => {
            *x as f64 == *y
        }
        (Value::Table(x), Value::Table(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, value)| y.get(key).is_some_and(|other| same(value, other)))
        }
        _ => a == b,
    }
}

/// A value as it's written in a settings file. A whole number has no `.0`, the way people write
/// a loudness.
pub fn written(value: &Value) -> String {
    match value {
        Value::Float(n) if n.fract() == 0.0 && n.abs() < 1e15 => format!("{}", *n as i64),
        other => other.to_string(),
    }
}

// What each setting is.

/// The kind of value a setting takes, which is how text typed for it is read.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    Text,
    Switch,
    Number,
    Whole,
    Choice(&'static [&'static str]),
    /// MusicBrainz release IDs.
    Releases,
}

/// One setting, with what it does.
pub struct Described {
    pub name: &'static str,
    pub kind: Kind,
    about: &'static str,
    /// What having no value means, for a setting that needn't have one.
    unset: Option<&'static str>,
}

const fn option(name: &'static str, kind: Kind, about: &'static str) -> Described {
    Described {
        name,
        kind,
        about,
        unset: None,
    }
}

impl Described {
    /// What it does, as the settings file explains it.
    pub fn about(&self) -> &'static str {
        self.about
    }

    /// What having no value means, for a setting that needn't have one.
    pub fn unset(&self) -> Option<&'static str> {
        self.unset
    }

    pub fn key(&self, group: &Group) -> String {
        match group.table {
            Some(table) => format!("{table}.{}", self.name),
            None => self.name.to_string(),
        }
    }
}

/// Settings that belong together, in the order the settings file has them. A file's top-level
/// settings have to come before its first table.
pub struct Group {
    pub table: Option<&'static str>,
    heading: &'static str,
    pub options: &'static [Described],
}

impl Group {
    pub fn heading(&self) -> &'static str {
        self.heading
    }
}

const CLIP_MODES: &[&str] = &["disabled", "positive", "always"];
const SKIP_DAMAGED: &[&str] = &["file", "album", "nothing"];
const HARD_LINKS: &[&str] = &["leave", "keep", "split"];

pub const GROUPS: &[Group] = &[
    Group {
        table: None,
        heading: "All formats",
        options: &[
            option(
                "rsgain_command",
                Kind::Text,
                "The rsgain that measures loudness. \"rsgain\" means the newest copy on $PATH, in \
                 ~/.local/bin, or in a folder named rsgain* in /opt or ~/programs. Anything else, \
                 such as a full path, is used as given.",
            ),
            option(
                "album_tags",
                Kind::Switch,
                "Write album gain and album peak, as well as each track's.",
            ),
            option(
                "album_aes77",
                Kind::Switch,
                "Take an album's loudness from its loudest track (AES77), not from all its tracks \
                 played together. ReplayGain uses all of them together, so turning this on departs \
                 from it. Needs a newer rsgain than 3.6.",
            ),
            option(
                "true_peak",
                Kind::Switch,
                "Measure peaks between samples (true peak). ReplayGain's text says the highest \
                 sample value, and true peak is slower.",
            ),
            option(
                "preserve_timestamps",
                Kind::Switch,
                "Keep each file's modification time. A new one is how backups and media servers \
                 notice a change, so this is off.",
            ),
            option(
                "check_health",
                Kind::Switch,
                "Check that each file's audio is whole before writing to it. This reads and \
                 decodes every file once more.",
            ),
            option(
                "skip_damaged",
                Kind::Choice(SKIP_DAMAGED),
                "What to leave alone when a file's audio is damaged. rsgain only hears the audio \
                 that's left, so a damaged file's gain isn't its song's, and it pulls its album's \
                 gain too. \"album\" leaves its whole album as it is, so that no album gets tags \
                 that don't count every track, \"file\" leaves just the file and measures its \
                 album without it, and \"nothing\" tags it like any other file. Either way each \
                 damaged file is listed, and the run's record says what was done with it. The \
                 real fix is a better copy. Needs check_health.",
            ),
            option(
                "discs_apart",
                Kind::Releases,
                "Releases whose discs are each an album of their own, by MusicBrainz release ID, \
                 for a box set of albums that first came out apart. Otherwise every disc of a \
                 release is one album, which gets one album gain, as ReplayGain's album is all \
                 the tracks meant to be played together. Tags can't tell a box set from a double \
                 album, so it's up to you: draudio settings discs-apart FOLDER adds the releases \
                 in a folder, and discs-together takes them out. In the TUI, B does either for \
                 the album under the cursor.",
            ),
            option(
                "hard_links",
                Kind::Choice(HARD_LINKS),
                "What to do with a file that has more than one name (hard links), as a torrent \
                 client or a library manager may make. \"leave\" leaves its whole album as it \
                 is, since whatever made the other names may need the old file. \"keep\" writes \
                 it, and every name stays on the one file, so they all see the new tags. \
                 \"split\" gives the name being written a new file of its own, and the other \
                 names keep the old one untouched: the run's record has the old file's inode \
                 number, to find them and link them again if you want.",
            ),
            option(
                "prove_writes",
                Kind::Switch,
                "Check each file again after writing to it, and put it back if it got worse.",
            ),
            option(
                "force_tidy",
                Kind::Switch,
                "Tidy each file even if its tags are already right: in a FLAC, padding goes right \
                 after the tags, and elsewhere the gain tags go last, the way any edit that \
                 changes their size leaves a file, so that later edits touch as little as possible. \
                 Nothing moves the audio, so a FLAC with no padding and an Ogg file wait for an \
                 edit that has to. Off, a file is only tidied when its tags change size.",
            ),
            option(
                "tidy_moves_audio",
                Kind::Switch,
                "Let force_tidy tidy those too: a FLAC with no padding gets 4 KiB right after its \
                 tags, and an Ogg file room after its comments, in a new copy of the file. The copy \
                 only takes the file's place if every byte of its audio and every tag but the gain \
                 tags are the same, and it decodes as well as before. Needs check_health and \
                 prove_writes.",
            ),
            option(
                "flac_command",
                Kind::Text,
                "The flac that decodes FLACs for the health check: a name on $PATH, or a full \
                 path.",
            ),
            option(
                "ffmpeg_command",
                Kind::Text,
                "The FFmpeg that decodes every other format, and listens for silence and lossy \
                 audio: a name on $PATH, or a full path.",
            ),
            Described {
                name: "jobs",
                kind: Kind::Whole,
                about: "Albums to measure at once. Unset, it's one per CPU. --jobs changes it for \
                        one run.",
                unset: Some("one per CPU"),
            },
        ],
    },
    Group {
        table: None,
        heading: "REPLAYGAIN_* tags",
        options: &[
            option(
                "target_loudness",
                Kind::Number,
                "The loudness to level to, in LUFS: a whole number from -30 to -5. -18 is \
                 ReplayGain's reference, so any other value departs from it.",
            ),
            option(
                "clip_mode",
                Kind::Choice(CLIP_MODES),
                "Clipping protection lowers a gain that would push the peak past max_peak: \
                 \"disabled\", \"positive\" (only when the gain is above 0 dB) or \"always\". \
                 \"positive\" is rsgain's own default, and a quiet track can still be turned up \
                 at the amplifier. ReplayGain leaves clipping to the player, which has the peak \
                 tag, so \"disabled\" is the strict reading.",
            ),
            option(
                "max_peak",
                Kind::Number,
                "The highest peak clipping protection allows, in dB: from -5 to 0, decimals \
                 allowed.",
            ),
            option(
                "reference_loudness",
                Kind::Switch,
                "Write REPLAYGAIN_REFERENCE_LOUDNESS. The ReplayGain page calls this tag harmful, \
                 since there's only one reference, so it's removed while this is off.",
            ),
        ],
    },
    Group {
        table: Some("opus"),
        heading: "Opus files, whose defaults are RFC 7845's",
        options: &[
            option(
                "mode",
                Kind::Choice(&["r128", "standard", "both"]),
                "Which tags Opus files get: \"r128\" (R128_* tags only, as RFC 7845 asks), \
                 \"standard\" (REPLAYGAIN_* tags only) or \"both\". REPLAYGAIN_* tags in an Opus \
                 file follow the settings above, so they match every other file.",
            ),
            option(
                "target_loudness",
                Kind::Number,
                "The loudness R128_* tags level to, in LUFS: a whole number from -30 to -5. RFC \
                 7845 requires -23, the EBU R128 reference.",
            ),
            option(
                "clip_mode",
                Kind::Choice(CLIP_MODES),
                "Clipping protection for R128_* tags: \"disabled\", \"positive\" or \"always\". \
                 RFC 7845 needs the true gain, so it's off.",
            ),
            option(
                "max_peak",
                Kind::Number,
                "The highest peak it allows, in dB: from -5 to 0.",
            ),
        ],
    },
    Group {
        table: Some("cue_medic"),
        heading: "CUE Medic, which cuts disc images into tracks and heals tracks cut wrongly",
        options: &[
            option(
                "replaced",
                Kind::Choice(&["trash", "folder", "delete"]),
                "What becomes of the old audio, an image and its CUE sheet or tracks that were cut \
                 wrongly, once every track that replaces it is proved. \"trash\" puts it in the \
                 trash, as a file manager would, or where there's no trash to use, does what \
                 \"folder\" does: puts it in a \"Wounded audio\" folder in the album, each name \
                 ending .woundedaudio, so that no player or tagger takes it for music. \"delete\" \
                 deletes it, and then draudio undo can't bring it back.",
            ),
            option(
                "compression_level",
                Kind::Choice(&["max", "8", "7", "6", "5", "4", "3", "2", "1", "0"]),
                "How hard flac works at making the new tracks small: a level from 0 to 8, or \
                 \"max\", the most flac does within the Subset every player plays, which takes \
                 about 70 times the work of 8 to save about 0.15% more. Every level gives the \
                 same audio, bit for bit, so this only costs time.",
            ),
        ],
    },
    Group {
        table: Some("graphs"),
        heading: "The pictures inspect --graphs and scan --graphs draw",
        options: &[
            option(
                "width",
                Kind::Whole,
                "Width in pixels, margins included: 640 to 16384. Wider shows shorter moments.",
            ),
            option(
                "height",
                Kind::Whole,
                "Height in pixels, margins included: 240 to 16384. Taller shows closer \
                 frequencies.",
            ),
        ],
    },
];

/// Every setting's name, like `opus.mode`, in the settings file's order.
pub fn keys() -> Vec<String> {
    GROUPS
        .iter()
        .flat_map(|group| group.options.iter().map(|option| option.key(group)))
        .collect()
}

fn described(key: &str) -> Option<(&'static Group, &'static Described)> {
    GROUPS.iter().find_map(|group| {
        group
            .options
            .iter()
            .find(|option| option.key(group) == key)
            .map(|option| (group, option))
    })
}

fn unknown(key: &str) -> String {
    format!(
        "no setting is called {key}. These are: {}",
        keys().join(", ")
    )
}

/// Text typed for a setting, as the value it stands for. Whether it's in range is for
/// `Settings::validate` to say.
pub fn value_from_text(key: &str, text: &str) -> Result<Value, String> {
    let (_, option) = described(key).ok_or_else(|| unknown(key))?;
    match option.kind {
        Kind::Text => Ok(Value::String(text.to_string())),
        Kind::Choice(choices) => choices
            .contains(&text)
            .then(|| Value::String(text.to_string()))
            .ok_or_else(|| format!("{key} can be {}, not {text}", choices.join(", "))),
        Kind::Switch => match text {
            "true" => Ok(Value::Boolean(true)),
            "false" => Ok(Value::Boolean(false)),
            _ => Err(format!("{key} is true or false, not {text}")),
        },
        Kind::Number => text
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(Value::Float)
            .ok_or_else(|| format!("{key} is a number, not {text}")),
        Kind::Whole => text
            .parse::<i64>()
            .ok()
            .filter(|&n| n >= 0)
            .map(Value::Integer)
            .ok_or_else(|| format!("{key} is a whole number, not {text}")),
        Kind::Releases => releases_from_text(text)
            .map(|ids| Value::Array(ids.into_iter().map(Value::String).collect()))
            .ok_or_else(|| {
                format!(
                    "{key} is MusicBrainz release IDs, between commas or spaces, or as a TOML \
                     list, not {text}"
                )
            }),
    }
}

/// Release IDs typed as a TOML list, the way the settings file and the settings screen show them,
/// or between commas or spaces. Whether each is an ID is for `Settings::validate` to say.
fn releases_from_text(text: &str) -> Option<Vec<String>> {
    let text = text.trim();
    let ids: Vec<String> = if text.starts_with('[') {
        let table: Table = toml::from_str(&format!("ids = {text}")).ok()?;
        table
            .get("ids")?
            .as_array()?
            .iter()
            .map(|id| id.as_str().map(str::to_string))
            .collect::<Option<_>>()?
    } else {
        text.split(|c: char| c == ',' || c.is_whitespace())
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect()
    };
    Some(ids.iter().map(|id| id.trim().to_lowercase()).collect())
}

/// What a setting is when nothing sets it.
pub fn default_of(key: &str) -> Option<Value> {
    lookup(&Settings::default().to_table(), key).cloned()
}

// Writing a settings file.

const WIDTH: usize = 100;

const INTRODUCTION: &str = "\
# Dr. Audiofile settings
#
# This file is TOML (https://toml.io): text goes in double quotes, and true, false and numbers
# take none. Each setting is shown at its default after a \"#\", which keeps it from counting. To
# change one, take away its \"#\" and edit the value, or run: draudio settings set NAME VALUE
# \"draudio settings\" shows what's in effect, and which file each value comes from.
#
# The defaults follow the published standards, and a note says where one doesn't.
";

/// A settings file holding `values`, with every setting explained. Those at their defaults are
/// left as comments, so a later version's defaults still reach them.
pub fn starter(values: &Settings) -> String {
    let values = values.to_table();
    let defaults = Settings::default().to_table();
    let mut text = INTRODUCTION.to_string();
    for group in GROUPS {
        text.push_str(&format!("\n## {}\n", group.heading));
        if let Some(table) = group.table {
            text.push_str(&format!("[{table}]\n"));
        }
        for option in group.options {
            let key = option.key(group);
            text.push('\n');
            comment(option.about, &mut text);
            let default = lookup(&defaults, &key);
            let line = match (lookup(&values, &key), default) {
                (Some(value), _) if default.is_none_or(|d| !same(d, value)) => {
                    format!("{} = {}", option.name, written(value))
                }
                (_, Some(default)) => format!("# {} = {}", option.name, written(default)),
                (_, None) => format!("# {} = 4", option.name),
            };
            text.push_str(&line);
            text.push('\n');
        }
    }
    text
}

/// `about` as comment lines no wider than `WIDTH`.
fn comment(about: &str, text: &mut String) {
    let mut line = String::from("#");
    for word in about.split_whitespace() {
        if line.len() + 1 + word.len() > WIDTH && line.len() > 1 {
            text.push_str(&line);
            text.push('\n');
            line = String::from("#");
        }
        line.push(' ');
        line.push_str(word);
    }
    text.push_str(&line);
    text.push('\n');
}

/// The settings file `text` with `key` set to `value`, or with None, back to its default.
/// Everything else stays as it was, comments and all: a setting that's commented out gets its
/// "#" taken away, and one put back gets it again. The result is read back to prove that only
/// `key` changed, and an error says why if it can't be.
pub fn edit(text: &str, key: &str, value: Option<&Value>) -> Result<String, String> {
    let (group, option) = described(key).ok_or_else(|| unknown(key))?;
    let before: Table = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
    let name = option.name;
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();

    // Where the setting is, and where its table is.
    let mut section: Option<String> = None;
    let (mut active, mut commented, mut header, mut last, mut first_header) =
        (None, None, None, None, None);
    for (at, line) in lines.iter().enumerate() {
        let content = line.trim_end_matches(['\n', '\r']);
        if let Some(table) = header_name(content) {
            first_header.get_or_insert(at);
            section = Some(table.to_string());
            if group.table == Some(table) {
                header = Some(at);
            }
            continue;
        }
        if section.as_deref() != group.table {
            continue;
        }
        let trimmed = content.trim_start();
        if assigns(content, name) {
            active = Some(at);
        } else if commented.is_none()
            && trimmed
                .strip_prefix('#')
                .is_some_and(|rest| assigns(rest, name))
        {
            commented = Some(at);
        }
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            last = Some(at);
        }
    }

    let indent = |line: &str| line[..line.len() - line.trim_start().len()].to_string();
    let ending = |line: &str| line[line.trim_end_matches(['\n', '\r']).len()..].to_string();
    match value {
        Some(value) => {
            let new = format!("{name} = {}", written(value));
            if let Some(at) = active {
                let line = &lines[at];
                let content = line.trim_end_matches(['\n', '\r']);
                let rest = content.split_once('=').map_or("", |(_, rest)| rest);
                lines[at] = format!("{}{new}{}{}", indent(line), after_value(rest), ending(line));
            } else if let Some(at) = commented {
                lines[at] = format!("{}{new}{}", indent(&lines[at]), ending(&lines[at]));
            } else if let Some(at) = last.or(header) {
                end_line(&mut lines[at]);
                lines.insert(at + 1, format!("{new}\n"));
            } else if group.table.is_none() {
                // A top-level setting goes above the first table, and above whatever leads up to it.
                let mut at = first_header.unwrap_or(lines.len());
                while at > 0 && is_blank_or_comment(&lines[at - 1]) {
                    at -= 1;
                }
                if let Some(previous) = at.checked_sub(1) {
                    end_line(&mut lines[previous]);
                }
                lines.insert(at, format!("{new}\n"));
            } else {
                let table = group.table.unwrap_or_default();
                match lines.last_mut() {
                    Some(previous) => {
                        end_line(previous);
                        lines.push(format!("\n[{table}]\n{new}\n"));
                    }
                    None => lines.push(format!("[{table}]\n{new}\n")),
                }
            }
        }
        None => {
            let Some(at) = active else {
                return Ok(text.to_string());
            };
            if commented.is_some() {
                lines.remove(at);
            } else {
                let default = default_of(key).map_or("4".to_string(), |d| written(&d));
                let line = &lines[at];
                lines[at] = format!("{}# {name} = {default}{}", indent(line), ending(line));
            }
        }
    }

    let edited = lines.concat();
    let mut expected = before;
    match value {
        Some(value) => set_in(&mut expected, key, value.clone()),
        None => remove_in(&mut expected, key),
    }
    let after: Option<Table> = toml::from_str(&edited).ok();
    if !after.is_some_and(|after| same(&Value::Table(after), &Value::Table(expected))) {
        return Err(format!(
            "this file is laid out in a way that can't be changed safely without a person, so \
             change {key} in it by hand"
        ));
    }
    parse(edited.as_bytes())?;
    Ok(edited)
}

/// The table a `[name]` line starts.
fn header_name(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('[')?;
    let (name, after) = rest.split_once(']')?;
    let after = after.trim_start();
    (after.is_empty() || after.starts_with('#')).then(|| name.trim())
}

/// Whether `line` gives `name` a value.
fn assigns(line: &str, name: &str) -> bool {
    line.trim_start()
        .strip_prefix(name)
        .is_some_and(|rest| rest.trim_start().starts_with('='))
}

fn is_blank_or_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn end_line(line: &mut String) {
    if !line.ends_with('\n') {
        line.push('\n');
    }
}

/// What follows a value on its line, which is a comment or nothing. A `#` can be inside a
/// quoted value, so the value ends at the first one that leaves valid TOML before it.
fn after_value(rest: &str) -> &str {
    for (at, _) in rest.match_indices('#') {
        if toml::from_str::<Table>(&format!("v ={}", &rest[..at])).is_ok() {
            return &rest[rest[..at].trim_end().len()..];
        }
    }
    ""
}

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

/// Writes `text` beside `path` and then puts it in place all at once, so a crash leaves the old
/// settings or the new ones, never half of each. With `fresh`, there mustn't be a file there yet,
/// and none is ever replaced. Otherwise a link stays a link, so a settings file kept with other
/// dotfiles stays there, and the file keeps its permissions. A folder that has to be made is
/// private, as the XDG spec asks.
pub fn write_file(path: &Path, text: &str, fresh: bool) -> io::Result<()> {
    let target = if fresh {
        path.to_path_buf()
    } else {
        fs::canonicalize(path)?
    };
    let dir = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    xdg::create_dir(dir)?;
    // Not built from the file's name, which may already be as long as the disk allows.
    let number = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".draudio-{}-{number}", std::process::id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        if !fresh {
            file.set_permissions(fs::metadata(&target)?.permissions())?;
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        if fresh {
            // A link can't be made over a file, so one that appeared meanwhile is never lost.
            match fs::hard_link(&temp, &target) {
                Ok(()) => {
                    let _ = fs::remove_file(&temp);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(error),
                // Some filesystems have no links.
                Err(_) if fs::symlink_metadata(&target).is_err() => fs::rename(&temp, &target)?,
                Err(error) => return Err(error),
            }
        } else {
            fs::rename(&temp, &target)?;
        }
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

// Picard.

/// Where Picard keeps its settings, most likely first: its folder in the desktop's
/// `$XDG_CONFIG_HOME`, then the ones Flatpak and Snap give it.
pub fn picard_ini_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    paths.extend(xdg::desktop_config_home().map(|dir| dir.join("MusicBrainz").join("Picard.ini")));
    if let Some(home) = xdg::home() {
        paths.push(home.join(".var/app/org.musicbrainz.Picard/config/MusicBrainz/Picard.ini"));
        paths.push(home.join("snap/picard/current/.config/MusicBrainz/Picard.ini"));
    }
    paths
}

/// The settings a Picard.ini holds, by draudio's names. Anything missing or unreadable is left
/// out. Only `preserve_timestamps` is Picard's own; the rest belong to its ReplayGain 2.0 plugin.
pub fn picard_values(text: &str) -> Vec<(&'static str, Value)> {
    let ini = parse_ini(text);
    let empty = HashMap::new();
    let general = ini.get("setting").unwrap_or(&empty);
    // Picard 3 keeps plugin options in their own section; Picard 2 kept them with the rest.
    let plugin = ini.get(PLUGIN_SECTION).unwrap_or(general);

    let mut values = Vec::new();
    let mut add = |key, value: Option<Value>| values.extend(value.map(|value| (key, value)));
    add(
        "rsgain_command",
        string(plugin.get("rsgain_command")).map(Value::String),
    );
    for key in [
        "album_tags",
        "album_aes77",
        "true_peak",
        "reference_loudness",
    ] {
        add(key, boolean(plugin.get(key)).map(Value::Boolean));
    }
    let target = number(plugin.get("target_loudness")).filter(|&n| valid_target(n));
    add("target_loudness", target.map(Value::Float));
    // Picard 2 stored an index.
    let clip_mode = match string(plugin.get("clip_mode")).as_deref() {
        Some("n" | "0") => Some("disabled"),
        Some("p" | "1") => Some("positive"),
        Some("a" | "2") => Some("always"),
        _ => None,
    };
    add(
        "clip_mode",
        clip_mode.map(|mode| Value::String(mode.into())),
    );
    let max_peak = number(plugin.get("max_peak")).filter(|&n| valid_max_peak(n));
    add("max_peak", max_peak.map(Value::Float));
    let mode = match number(plugin.get("opus_mode")).map(|n| n as i64) {
        Some(0) => Some("standard"),
        Some(1) => Some("r128"),
        Some(2) => Some("both"),
        _ => None,
    };
    add("opus.mode", mode.map(|mode| Value::String(mode.into())));
    // The plugin has one target: R128 tags either follow it or sit at -23.
    let r128 = match boolean(plugin.get("opus_m23")) {
        Some(true) => Some(OpusSettings::default().target_loudness),
        Some(false) => Some(target.unwrap_or(Settings::default().target_loudness)),
        None => None,
    };
    add("opus.target_loudness", r128.map(Value::Float));
    add(
        "preserve_timestamps",
        boolean(general.get("preserve_timestamps")).map(Value::Boolean),
    );
    values
}

/// Section name -> key -> raw value. Picard.ini is full of Qt variants we don't care about,
/// so this only needs to find `key=value` lines and must never fail.
fn parse_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut current = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            sections.entry(name.to_string()).or_default();
            current = Some(name.to_string());
        } else if let (Some(section), Some((key, value))) = (&current, line.split_once('=')) {
            let values = sections.entry(section.clone()).or_default();
            values.insert(key.trim().to_lowercase(), value.trim().to_string());
        }
    }
    sections
}

// Qt writes its INI values in a few flavours; these read the plain ones Picard uses for these
// options, and nothing else.

fn string(value: Option<&String>) -> Option<String> {
    let value = value.filter(|v| !v.starts_with('@'))?.trim();
    let unquoted = match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => inner.replace("\\\"", "\"").replace("\\\\", "\\"),
        None => value.to_string(),
    };
    Some(unquoted).filter(|text| !text.is_empty())
}

fn boolean(value: Option<&String>) -> Option<bool> {
    match value?.trim().to_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn number(value: Option<&String>) -> Option<f64> {
    value?
        .trim()
        .trim_matches('"')
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PICARD3_INI: &str = "\
[application]
version=3.0.2

[plugin.74807b76-c451-419f-bbd4-42a78e2444a6]
album_aes77=true
album_tags=true
clip_mode=p
max_peak=0
opus_m23=false
opus_mode=2
reference_loudness=true
rsgain_command=/opt/rsgain
target_loudness=-18
true_peak=true

[setting]
id3v2_encoding=utf-8
preserve_timestamps=true
";

    fn user_settings() -> Settings {
        Settings {
            rsgain_command: "/opt/rsgain".to_string(),
            album_aes77: true,
            true_peak: true,
            reference_loudness: true,
            preserve_timestamps: true,
            opus: OpusSettings {
                mode: OpusMode::Both,
                target_loudness: -18.0,
                ..OpusSettings::default()
            },
            ..Settings::default()
        }
    }

    #[test]
    fn defaults_follow_the_standards() {
        let settings = Settings::default();
        assert_eq!(settings.target_loudness, -18.0);
        assert_eq!(settings.opus.mode, OpusMode::R128);
        assert_eq!(settings.opus.target_loudness, -23.0);
        assert_eq!(settings.opus.clip_mode, ClipMode::Disabled);
    }

    #[test]
    fn each_family_scans_with_its_own_settings() {
        let settings = Settings::default();
        let common = ["custom", "-O", "-s", "s", "-a"];
        assert_eq!(
            settings.rsgain_args(Family::ReplayGain),
            [&common[..], &["-l", "-18", "-c", "p", "-m", "0"]].concat()
        );
        assert_eq!(
            settings.rsgain_args(Family::R128),
            [&common[..], &["-l", "-23", "-c", "n", "-m", "0"]].concat()
        );
    }

    #[test]
    fn opus_settings_can_be_customized() {
        let settings = Settings {
            opus: OpusSettings {
                target_loudness: -16.0,
                clip_mode: ClipMode::Always,
                max_peak: -1.0,
                ..OpusSettings::default()
            },
            ..Settings::default()
        };
        let args = settings.rsgain_args(Family::R128);
        assert_eq!(args[args.len() - 6..], ["-l", "-16", "-c", "a", "-m", "-1"]);
        // The main group doesn't move with it.
        let args = settings.rsgain_args(Family::ReplayGain);
        assert_eq!(args[args.len() - 6..], ["-l", "-18", "-c", "p", "-m", "0"]);
    }

    #[test]
    fn families_follow_the_opus_mode() {
        let with_mode = |mode| Settings {
            opus: OpusSettings {
                mode,
                ..OpusSettings::default()
            },
            ..Settings::default()
        };
        let flac_only = [Family::ReplayGain];
        assert_eq!(with_mode(OpusMode::R128).families(false), flac_only);
        assert_eq!(with_mode(OpusMode::Both).families(false), flac_only);
        assert_eq!(with_mode(OpusMode::R128).families(true), [Family::R128]);
        assert_eq!(with_mode(OpusMode::Standard).families(true), flac_only);
        assert_eq!(
            with_mode(OpusMode::Both).families(true),
            [Family::ReplayGain, Family::R128]
        );
    }

    #[test]
    fn true_peak_is_skipped_when_nothing_uses_it() {
        let mut settings = Settings {
            true_peak: true,
            ..Settings::default()
        };
        let has_true_peak = |args: Vec<String>| args.iter().any(|arg| arg == "-t");
        assert!(has_true_peak(settings.rsgain_args(Family::ReplayGain)));
        assert!(!has_true_peak(settings.rsgain_args(Family::R128)));
        settings.opus.clip_mode = ClipMode::Positive;
        assert!(has_true_peak(settings.rsgain_args(Family::R128)));
    }

    #[test]
    fn picard_m23_sets_the_r128_target() {
        let with = |m23: &str| {
            Settings::from_picard_ini(&format!("[setting]\ntarget_loudness=-16\nopus_m23={m23}\n"))
        };
        assert_eq!(with("true").opus.target_loudness, -23.0);
        assert_eq!(with("false").opus.target_loudness, -16.0);
    }

    #[test]
    fn picard3_config() {
        let loaded = Settings::from_picard_ini(PICARD3_INI);
        assert_eq!(loaded, user_settings());
        // Exactly the command line the plugin's build_options() produces.
        assert_eq!(
            loaded.rsgain_args(Family::ReplayGain),
            [
                "custom", "-O", "-s", "s", "-a", "-e", "-t", "-l", "-18", "-c", "p", "-m", "0"
            ]
        );
    }

    #[test]
    fn picard2_config() {
        let loaded = Settings::from_picard_ini(
            "[setting]\nalbum_tags=true\nclip_mode=1\ntrue_peak=false\nreference_loudness=true\n",
        );
        assert_eq!(loaded.clip_mode, ClipMode::Positive);
        assert!(!loaded.album_aes77);
        assert_eq!(
            loaded.rsgain_args(Family::ReplayGain),
            [
                "custom", "-O", "-s", "s", "-a", "-l", "-18", "-c", "p", "-m", "0"
            ]
        );
    }

    #[test]
    fn empty_config_uses_defaults() {
        assert_eq!(Settings::from_picard_ini(""), Settings::default());
        assert!(picard_values("").is_empty());
    }

    #[test]
    fn qt_value_flavours() {
        let loaded = Settings::from_picard_ini(concat!(
            "[setting]\n",
            "rsgain_command=\"/opt/my \\\"rs\\\"gain\"\n",
            "target_loudness=\"-20\"\n",
            "max_peak=@Variant(\\0\\0\\0\\x87)\n",
            "true_peak=TRUE\n",
            "album_tags=maybe\n",
            "clip_mode=z\n",
            "binary=@ByteArray(a=b)\n",
            "[broken line\n",
        ));
        assert_eq!(loaded.rsgain_command, "/opt/my \"rs\"gain");
        assert_eq!(loaded.target_loudness, -20.0);
        assert_eq!(loaded.max_peak, 0.0);
        assert!(loaded.true_peak);
        assert!(loaded.album_tags);
        assert_eq!(loaded.clip_mode, ClipMode::Positive);
    }

    #[test]
    fn picard_values_hold_only_what_the_ini_says() {
        let values = picard_values("[setting]\ntrue_peak=true\nalbum_tags=maybe\nopus_m23=true\n");
        assert_eq!(
            values,
            [
                ("true_peak", Value::Boolean(true)),
                ("opus.target_loudness", Value::Float(-23.0)),
            ]
        );
    }

    #[test]
    fn numbers_reach_rsgain_without_a_trailing_zero() {
        let settings = Settings {
            max_peak: -1.5,
            ..Settings::default()
        };
        let args = settings.rsgain_args(Family::ReplayGain);
        assert_eq!(args[args.len() - 5..], ["-18", "-c", "p", "-m", "-1.5"]);
    }

    /// A folder of its own for one test, gone when it's dropped.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let dir = std::env::temp_dir()
                .join(format!("draudio-settings-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }

        fn file(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn load_toml(name: &str, text: &str) -> Result<Settings, String> {
        let folder = Folder::new(name);
        Settings::load(&folder.file("config.toml", text)).map_err(|e| e.to_string())
    }

    #[test]
    fn a_partial_config_keeps_the_other_defaults() {
        let loaded = load_toml(
            "partial",
            "target_loudness = -16\n[opus]\nmode = \"both\"\n",
        )
        .unwrap();
        assert_eq!(loaded.target_loudness, -16.0);
        assert_eq!(loaded.clip_mode, ClipMode::Positive);
        assert_eq!(loaded.opus.mode, OpusMode::Both);
        assert_eq!(loaded.opus.target_loudness, -23.0);
    }

    #[test]
    fn a_graph_size_can_be_given_one_side_at_a_time() {
        let loaded = load_toml("graph-size", "[graphs]\nheight = 1080\n").unwrap();
        assert_eq!(loaded.graphs.height, 1080);
        assert_eq!(loaded.graphs.width, graph::Size::default().width);
    }

    #[test]
    fn a_misspelled_setting_is_an_error_not_a_default() {
        let error = load_toml("typo", "targt_loudness = -20\n").unwrap_err();
        assert!(error.contains("targt_loudness"), "{error}");
        let error = load_toml("typo-opus", "[opus]\nmod = \"r128\"\n").unwrap_err();
        assert!(error.contains("mod"), "{error}");
        let error = load_toml("typo-graphs", "[graphs]\nwide = 1920\n").unwrap_err();
        assert!(error.contains("wide"), "{error}");
    }

    #[test]
    fn a_mistake_is_one_line_that_says_where_it_is() {
        let error = load_toml("where", "# mine\n\n[opus]\nmod = \"r128\"\n").unwrap_err();
        assert!(error.starts_with("line 4: unknown field `mod`"), "{error}");
        assert!(!error.contains('\n'), "{error}");
        let error = load_toml("not-text", "max_peak = \"\u{e9}\"\n").map(|_| ());
        assert!(error.is_err());
        let folder = Folder::new("bytes");
        let path = folder.0.join("config.toml");
        fs::write(&path, b"rsgain_command = \"caf\xe9\"\n").unwrap();
        let error = Settings::load(&path).unwrap_err().to_string();
        assert!(error.contains("UTF-8"), "{error}");
    }

    #[test]
    fn values_rsgain_would_refuse_or_change_are_errors() {
        for (name, text, expected) in [
            ("low", "target_loudness = -31\n", "target_loudness must be"),
            ("high", "target_loudness = -4\n", "target_loudness must be"),
            ("fraction", "target_loudness = -18.5\n", "whole number"),
            ("peak", "max_peak = 1\n", "max_peak must be"),
            (
                "opus",
                "[opus]\ntarget_loudness = -500\n",
                "opus.target_loudness",
            ),
            ("opus-peak", "[opus]\nmax_peak = -6\n", "opus.max_peak"),
            ("jobs", "jobs = 0\n", "jobs must be"),
            ("command", "rsgain_command = \" \"\n", "rsgain_command"),
            ("flac", "flac_command = \"\"\n", "flac_command"),
            (
                "graph-width",
                "[graphs]\nwidth = 100\n",
                "graphs.width must be",
            ),
            (
                "graph-height",
                "[graphs]\nheight = 99999\n",
                "graphs.height must be",
            ),
        ] {
            let error = load_toml(name, text).unwrap_err();
            assert!(error.contains(expected), "{name}: {error}");
        }
    }

    #[test]
    fn a_picard_value_out_of_range_keeps_the_default() {
        let loaded = Settings::from_picard_ini("[setting]\ntarget_loudness=-500\nmax_peak=3\n");
        assert_eq!(loaded, Settings::default());
    }

    #[test]
    fn toml_round_trip() {
        let settings = Settings {
            jobs: Some(4),
            ..user_settings()
        };
        let text = toml::to_string_pretty(&settings).unwrap();
        assert!(text.contains("[opus]"), "{text}");
        assert_eq!(toml::from_str::<Settings>(&text).unwrap(), settings);
        assert_eq!(toml::from_str::<Settings>("").unwrap(), Settings::default());
    }

    #[test]
    fn moving_audio_needs_its_proof() {
        let moving = Settings {
            tidy_moves_audio: true,
            ..Settings::default()
        };
        assert_eq!(moving.validate(), Ok(()));
        for (check_health, prove_writes) in [(false, true), (true, false)] {
            let unproved = Settings {
                check_health,
                prove_writes,
                ..moving.clone()
            };
            assert!(unproved.validate().unwrap_err().contains("prove_writes"));
        }
    }

    #[test]
    fn describes_the_settings() {
        assert_eq!(
            user_settings().describe(),
            "target -18 LUFS, true peak, clipping protection positive gain only (max peak 0 dB), \
             album gain (AES77: loudest track), reference loudness tag, \
             Opus: standard + R128 tags at -18 LUFS"
        );
        assert!(
            Settings::default()
                .describe()
                .ends_with("Opus: R128 tags at -23 LUFS")
        );
    }

    // Where settings come from.

    #[test]
    fn a_file_above_wins_one_setting_at_a_time() {
        let folder = Folder::new("layers");
        let mine = folder.file(
            "home/config.toml",
            "target_loudness = -16\n[opus]\nmode = \"both\"\n",
        );
        let system = folder.file(
            "etc/config.toml",
            "target_loudness = -20\njobs = 4\n[opus]\ntarget_loudness = -18\n",
        );
        let missing = folder.0.join("nowhere/config.toml");
        let layers = Layers::load(&[mine.clone(), missing, system.clone()]).unwrap();
        let settings = &layers.settings;
        assert_eq!(settings.target_loudness, -16.0);
        assert_eq!(settings.jobs, Some(4));
        assert_eq!(settings.opus.mode, OpusMode::Both);
        assert_eq!(settings.opus.target_loudness, -18.0);
        assert_eq!(settings.clip_mode, ClipMode::Positive);
        assert_eq!(layers.source("target_loudness"), Some(mine.as_path()));
        assert_eq!(layers.source("opus.mode"), Some(mine.as_path()));
        assert_eq!(
            layers.source("opus.target_loudness"),
            Some(system.as_path())
        );
        assert_eq!(layers.source("clip_mode"), None);
        assert_eq!(layers.files.len(), 2);
        assert!(layers.skipped.is_empty());
    }

    #[test]
    fn a_file_that_cant_be_opened_is_skipped_and_a_wrong_one_named() {
        let folder = Folder::new("skipped");
        // A folder where a file should be can't be read, whoever runs the tests.
        let unreadable = folder.0.join("dir/config.toml");
        fs::create_dir_all(&unreadable).unwrap();
        let fine = folder.file("fine/config.toml", "jobs = 2\n");
        let layers = Layers::load(&[unreadable.clone(), fine]).unwrap();
        assert_eq!(layers.settings.jobs, Some(2));
        assert_eq!(layers.skipped.len(), 1);
        assert_eq!(layers.skipped[0].0, unreadable);

        let wrong = folder.file("wrong/config.toml", "jobs = 0\n");
        let error = Layers::load(std::slice::from_ref(&wrong)).unwrap_err();
        assert!(error.starts_with(&shown(&wrong)), "{error}");
    }

    #[test]
    fn a_named_file_has_to_be_there() {
        let folder = Folder::new("named");
        assert!(Layers::load_named(&folder.0.join("config.toml")).is_err());
        let path = folder.file("config.toml", "jobs = 3\n");
        assert_eq!(Layers::load_named(&path).unwrap().settings.jobs, Some(3));
    }

    #[test]
    fn what_is_in_effect_says_where_each_value_comes_from() {
        let folder = Folder::new("in-effect");
        let mine = folder.file("config.toml", "clip_mode = \"disabled\"\nmax_peak = 0\n");
        let shown_text = Layers::load(std::slice::from_ref(&mine))
            .unwrap()
            .in_effect();
        let from = format!("from {}", shown(&mine));
        assert!(
            shown_text.contains(&format!(
                "clip_mode = \"disabled\"  # {from}, default \"positive\"\n"
            )),
            "{shown_text}"
        );
        assert!(
            shown_text.contains(&format!("max_peak = 0  # {from}\n")),
            "{shown_text}"
        );
        assert!(
            shown_text.contains("\ntarget_loudness = -18\n"),
            "{shown_text}"
        );
        assert!(
            shown_text.contains("# jobs isn't set: one per CPU\n"),
            "{shown_text}"
        );
        // It's TOML, and says the same as the settings.
        let read: Settings = toml::from_str(&shown_text).unwrap();
        assert_eq!(read.clip_mode, ClipMode::Disabled);
    }

    // What each setting is.

    #[test]
    fn every_setting_is_described_once() {
        let all = Settings {
            jobs: Some(4),
            ..Settings::default()
        }
        .to_table();
        let mut found = Vec::new();
        for (key, value) in &all {
            match value {
                Value::Table(inner) => {
                    found.extend(inner.keys().map(|name| format!("{key}.{name}")))
                }
                _ => found.push(key.clone()),
            }
        }
        found.sort();
        let mut described = keys();
        described.sort();
        assert_eq!(found, described);
        for group in GROUPS {
            for option in group.options {
                if let Kind::Choice(choices) = option.kind {
                    for choice in choices {
                        let mut table = Table::new();
                        set_in(
                            &mut table,
                            &option.key(group),
                            Value::String(choice.to_string()),
                        );
                        let read: Result<Settings, _> = Value::Table(table).try_into();
                        assert!(read.is_ok(), "{choice}");
                    }
                }
            }
        }
    }

    #[test]
    fn typed_text_becomes_the_right_kind_of_value() {
        assert_eq!(
            value_from_text("target_loudness", "-16"),
            Ok(Value::Float(-16.0))
        );
        assert_eq!(
            value_from_text("true_peak", "true"),
            Ok(Value::Boolean(true))
        );
        assert_eq!(value_from_text("jobs", "4"), Ok(Value::Integer(4)));
        assert_eq!(
            value_from_text("rsgain_command", "/opt/my rsgain/rsgain"),
            Ok(Value::String("/opt/my rsgain/rsgain".to_string()))
        );
        // A command named like a number is still a name.
        assert_eq!(
            value_from_text("flac_command", "2"),
            Ok(Value::String("2".to_string()))
        );
        assert_eq!(
            value_from_text("opus.mode", "both"),
            Ok(Value::String("both".to_string()))
        );
        for (key, text, expected) in [
            (
                "opus.mode",
                "loud",
                "opus.mode can be r128, standard, both, not loud",
            ),
            ("true_peak", "yes", "true_peak is true or false, not yes"),
            ("max_peak", "high", "max_peak is a number, not high"),
            ("max_peak", "NaN", "max_peak is a number, not NaN"),
            ("jobs", "-1", "jobs is a whole number, not -1"),
        ] {
            assert_eq!(value_from_text(key, text), Err(expected.to_string()));
        }
        let error = value_from_text("loudness", "-16").unwrap_err();
        assert!(error.starts_with("no setting is called loudness. These are: rsgain_command, "));
    }

    #[test]
    fn releases_whose_discs_are_apart_are_named_by_id() {
        // Made up, in the form MusicBrainz gives.
        const BOX: &str = "5d3a4f0e-1c2b-4a5d-9e8f-00000000b0c5";
        const DOUBLE: &str = "5d3a4f0e-1c2b-4a5d-9e8f-0000000d0b1e";
        let list = |ids: &[&str]| {
            Value::Array(ids.iter().map(|id| Value::String(id.to_string())).collect())
        };
        // As the settings file and the settings screen show them, or as a person might type them.
        let typed = format!("[\"{}\", \"{DOUBLE}\"]", BOX.to_uppercase());
        assert_eq!(
            value_from_text("discs_apart", &typed),
            Ok(list(&[BOX, DOUBLE]))
        );
        assert_eq!(
            value_from_text("discs_apart", &format!(" {BOX},{DOUBLE}  ")),
            Ok(list(&[BOX, DOUBLE]))
        );
        assert_eq!(value_from_text("discs_apart", ""), Ok(list(&[])));
        assert!(value_from_text("discs_apart", "[1, 2]").is_err());

        // Each has to be an ID, and any case will do.
        let loaded = load_toml(
            "apart.toml",
            &format!("discs_apart = [\"{}\"]\n", BOX.to_uppercase()),
        )
        .unwrap();
        assert!(loaded.discs_apart().contains(BOX));
        assert!(!loaded.discs_apart().contains(DOUBLE));
        for wrong in ["box set", "5d3a4f0e1c2b4a5d9e8f00000000b0c5", &BOX[1..]] {
            let error = load_toml("wrong.toml", &format!("discs_apart = [{wrong:?}]\n"));
            assert!(
                error.as_ref().is_err_and(|e| e.contains("discs_apart")),
                "{wrong}: {error:?}"
            );
        }

        // A run's record holds the settings' fingerprint, and which files are an album isn't in
        // it, so a record made before there was this setting still matches.
        let apart = Settings {
            discs_apart: vec![BOX.to_string()],
            ..Settings::default()
        };
        let fingerprint = Settings::default().fingerprint().unwrap();
        assert!(!fingerprint.contains("discs_apart"), "{fingerprint}");
        assert_eq!(apart.fingerprint().unwrap(), fingerprint);

        // In a file, it's one line, which goes back to its comment when it's taken out.
        let text = starter(&Settings::default());
        assert!(text.contains("\n# discs_apart = []\n"), "{text}");
        let set = edit(&text, "discs_apart", Some(&list(&[BOX, DOUBLE]))).unwrap();
        assert_eq!(
            set,
            text.replace(
                "\n# discs_apart = []\n",
                &format!("\ndiscs_apart = [\"{BOX}\", \"{DOUBLE}\"]\n")
            )
        );
        assert_eq!(parse(set.as_bytes()).unwrap().0.discs_apart, [BOX, DOUBLE]);
        assert_eq!(edit(&set, "discs_apart", None).unwrap(), text);
    }

    // Writing a settings file.

    /// Every commented-out setting in `text` brought back.
    fn uncommented(text: &str) -> String {
        text.lines()
            .map(|line| match line.strip_prefix("# ") {
                Some(rest) if rest.contains(" = ") => rest,
                _ => line,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_new_file_explains_every_setting_and_changes_none() {
        let text = starter(&Settings::default());
        let (settings, table) = parse(text.as_bytes()).unwrap();
        assert_eq!(settings, Settings::default());
        // Only the tables' names count.
        assert_eq!(table.len(), 3, "{table:?}");
        // Its commented lines are the defaults, all of them, and nothing else.
        let all = uncommented(&text);
        let settings: Settings = toml::from_str(&all).unwrap();
        assert_eq!(
            settings,
            Settings {
                jobs: Some(4),
                ..Settings::default()
            }
        );
        for line in text.lines() {
            assert!(line.len() <= WIDTH, "{line}");
        }
        // Each setting has exactly one line to take its "#" from.
        for key in keys() {
            let (group, option) = described(&key).unwrap();
            let mut section = None;
            let mut found = 0;
            for line in text.lines() {
                if let Some(name) = header_name(line) {
                    section = Some(name);
                } else if section == group.table
                    && line
                        .strip_prefix('#')
                        .is_some_and(|rest| assigns(rest, option.name))
                {
                    found += 1;
                }
            }
            assert_eq!(found, 1, "{key}");
        }
    }

    #[test]
    fn a_file_with_changes_shows_them_and_loads_back() {
        let settings = Settings {
            jobs: Some(4),
            rsgain_command: "/opt/my \"rs\"gain\\x".to_string(),
            graphs: graph::Size {
                width: 3840,
                height: 2160,
            },
            ..user_settings()
        };
        let text = starter(&settings);
        assert!(text.contains("\nalbum_aes77 = true\n"), "{text}");
        assert!(text.contains("\n# album_tags = true\n"), "{text}");
        assert!(text.contains("\nwidth = 3840\n"), "{text}");
        assert!(text.contains("\njobs = 4\n"), "{text}");
        assert_eq!(parse(text.as_bytes()).unwrap().0, settings);
    }

    #[test]
    fn a_setting_is_changed_where_it_is() {
        let text = starter(&Settings::default());
        let set = |text: &str, key, value: Value| edit(text, key, Some(&value)).unwrap();

        let changed = set(&text, "clip_mode", Value::String("disabled".into()));
        assert_eq!(
            changed,
            text.replace(
                "\n# clip_mode = \"positive\"\n",
                "\nclip_mode = \"disabled\"\n"
            )
        );
        let changed = set(&changed, "opus.mode", Value::String("both".into()));
        assert!(changed.contains("[opus]\n"));
        assert_eq!(
            parse(changed.as_bytes()).unwrap().0.opus.mode,
            OpusMode::Both
        );
        assert_eq!(
            parse(changed.as_bytes()).unwrap().0.clip_mode,
            ClipMode::Disabled
        );

        // Changing it again keeps a note written after it.
        let noted = changed.replace(
            "clip_mode = \"disabled\"\n",
            "clip_mode = \"disabled\"   # my choice, see \"#4\"\n",
        );
        let again = set(&noted, "clip_mode", Value::String("always".into()));
        assert!(
            again.contains("\nclip_mode = \"always\"   # my choice, see \"#4\"\n"),
            "{again}"
        );

        // Putting each back gives the file as it was.
        let back = edit(&changed, "clip_mode", None).unwrap();
        let back = edit(&back, "opus.mode", None).unwrap();
        assert_eq!(back, text);
        // And one that's already at its default is left alone.
        assert_eq!(edit(&text, "clip_mode", None).unwrap(), text);
    }

    #[test]
    fn a_setting_a_file_lacks_goes_where_it_belongs() {
        let set = |text: &str, key, value: Value| edit(text, key, Some(&value)).unwrap();
        assert_eq!(set("", "jobs", Value::Integer(2)), "jobs = 2\n");
        assert_eq!(
            set("", "graphs.width", Value::Integer(2560)),
            "[graphs]\nwidth = 2560\n"
        );
        let mine = "# mine\njobs = 2\n\n# pictures\n[graphs]\nheight = 1440";
        assert_eq!(
            set(mine, "true_peak", Value::Boolean(true)),
            "# mine\njobs = 2\ntrue_peak = true\n\n# pictures\n[graphs]\nheight = 1440"
        );
        assert_eq!(
            set(mine, "graphs.width", Value::Integer(2560)),
            "# mine\njobs = 2\n\n# pictures\n[graphs]\nheight = 1440\nwidth = 2560\n"
        );
        let tables_only = "# pictures\n[graphs]\nheight = 1440\n";
        assert_eq!(
            set(tables_only, "jobs", Value::Integer(2)),
            "jobs = 2\n# pictures\n[graphs]\nheight = 1440\n"
        );
        // Taking away a setting with no line to go back to leaves its default as a comment.
        assert_eq!(
            edit(mine, "jobs", None).unwrap(),
            mine.replace("jobs = 2", "# jobs = 4")
        );
        assert_eq!(
            edit("max_peak = -1\r\n", "max_peak", None).unwrap(),
            "# max_peak = 0\r\n"
        );
    }

    #[test]
    fn an_edit_that_cant_be_proved_changes_nothing() {
        // Written as a dotted key, the setting isn't where a line-by-line edit looks.
        let dotted = "opus.mode = \"both\"\n";
        let error = edit(dotted, "opus.mode", Some(&Value::String("r128".into()))).unwrap_err();
        assert!(error.contains("by hand"), "{error}");
        // A value out of range is refused, with the reason.
        let error = edit("", "target_loudness", Some(&Value::Float(-40.0))).unwrap_err();
        assert!(
            error.contains("target_loudness must be a whole number"),
            "{error}"
        );
        assert!(edit("", "nonsense", Some(&Value::Boolean(true))).is_err());
        assert!(edit("[[broken", "jobs", Some(&Value::Integer(2))).is_err());
    }

    #[test]
    fn a_new_file_is_never_written_over_and_an_old_one_keeps_its_link_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let folder = Folder::new("write");
        let path = folder.0.join("new/draudio/config.toml");
        write_file(&path, "jobs = 2\n", true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "jobs = 2\n");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let error = write_file(&path, "jobs = 3\n", true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&path).unwrap(), "jobs = 2\n");

        let kept = folder.file("dotfiles/draudio.toml", "jobs = 2\n");
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o640)).unwrap();
        let link = folder.0.join("link.toml");
        symlink(&kept, &link).unwrap();
        write_file(&link, "jobs = 5\n", false).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&kept).unwrap(), "jobs = 5\n");
        assert_eq!(mode(&kept), 0o640);
        // Nothing is left behind.
        let left: Vec<_> = fs::read_dir(kept.parent().unwrap()).unwrap().collect();
        assert_eq!(left.len(), 1);
    }
}
