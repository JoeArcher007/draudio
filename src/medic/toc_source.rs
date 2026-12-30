//! Where a bad split's tracks start when its log has no table of contents (docs/SPEC.md §10): a
//! TOC given by hand, the disc IDs MusicBrainz has for the release the tracks' tags name, or for
//! the releases its search by the tracks' lengths finds, and AccurateRip's checksums of each track,
//! to check a TOC by. Nothing goes online unless asked, and only through curl.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::cue::{self, Spot};
use super::cut;
use crate::riplog::{self, FRAMES_PER_SECTOR, Toc};

/// MusicBrainz asks for no more than one request a second.
const MUSICBRAINZ_PACE: Duration = Duration::from_millis(1100);

/// How long to wait before asking MusicBrainz again after it answers that it's busy, each time.
const MUSICBRAINZ_BUSY: [Duration; 2] = [Duration::from_secs(3), Duration::from_secs(8)];

/// How long a request may take.
const PATIENCE: &str = "30";

/// The largest answer read: a release's disc IDs, or a disc's AccurateRip checksums.
const LARGEST: usize = 4 << 20;

/// A disc's layout, from somewhere other than its log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// Where it's from, as a report says it.
    pub source: String,
    /// Each audio track's number and first sector.
    pub starts: Vec<(u32, u32)>,
    /// Where the audio ends, the sector after the last. A CUE sheet doesn't say, so the image's
    /// end is taken.
    pub leadout: Option<u32>,
    /// True if its sectors count from the disc's first, as MusicBrainz's do: a sheet's count
    /// from the image's start.
    pub on_disc: bool,
    /// The releases MusicBrainz has the disc on, and the medium of each it is: those its search
    /// found it on, or the release asked about. Empty for a layout given.
    pub releases: Vec<(u64, Release)>,
}

/// A release on MusicBrainz, as a tagger such as Picard would need to tell it from its other
/// editions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub id: String,
    pub artist: String,
    pub title: String,
    pub disambiguation: String,
    pub country: String,
    pub date: String,
    /// Each label with its catalogue number.
    pub labels: Vec<String>,
    pub barcode: String,
}

impl Release {
    /// What MusicBrainz's JSON says of a release, if its ID is shaped like one.
    fn from_json(json: &serde_json::Value) -> Option<Release> {
        let id = json["id"].as_str()?.to_ascii_lowercase();
        if !looks_like_release(&id) {
            return None;
        }
        let text = |value: &serde_json::Value| value.as_str().unwrap_or("").trim().to_string();
        let each = |key: &str| json[key].as_array().map_or(&[][..], Vec::as_slice);
        // Each name with the words joining it to the next, spaces and all: " & ", " feat. ".
        let artist = each("artist-credit")
            .iter()
            .map(|credit| {
                let joining = credit["joinphrase"].as_str().unwrap_or("");
                format!("{}{joining}", text(&credit["name"]))
            })
            .collect::<String>()
            .trim()
            .to_string();
        let mut labels: Vec<String> = Vec::new();
        for info in each("label-info") {
            let label = [text(&info["label"]["name"]), text(&info["catalog-number"])]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !label.is_empty() && !labels.contains(&label) {
                labels.push(label);
            }
        }
        Some(Release {
            id,
            artist,
            title: text(&json["title"]),
            disambiguation: text(&json["disambiguation"]),
            country: text(&json["country"]),
            date: text(&json["date"]),
            labels,
            barcode: text(&json["barcode"]),
        })
    }

    /// Its page on MusicBrainz, then what tells it from its other editions:
    /// `https://musicbrainz.org/release/<id> (artist, title, country date, label number, ...)`.
    fn described(&self, site: &str) -> String {
        let when = [self.country.as_str(), self.date.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let barcode = if self.barcode.is_empty() {
            String::new()
        } else {
            format!("barcode {}", self.barcode)
        };
        let about = [
            self.artist.clone(),
            self.title.clone(),
            self.disambiguation.clone(),
            when,
            self.labels.join("; "),
            barcode,
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
        let link = format!("{site}/release/{}", self.id);
        crate::text::printable(&if about.is_empty() {
            link
        } else {
            format!("{link} ({about})")
        })
    }
}

/// What MusicBrainz's search by a disc's track lengths found: each disc ID laid out, and every
/// release it named.
#[derive(Debug, Clone, Default)]
pub struct Searched {
    pub layouts: Vec<Layout>,
    pub releases: Vec<Release>,
}

/// What the tracks' tags and the sources asked gave: each layout, what kept any from being had,
/// and the MusicBrainz release IDs the tags name.
#[derive(Debug, Default)]
pub struct Found {
    pub layouts: Vec<Layout>,
    pub trouble: Vec<String>,
    pub tagged: Vec<String>,
}

impl Layout {
    /// As a log's table of contents, for audio `sectors` long joined up, with where in the disc
    /// that audio starts: the disc's first sector, or track 1's when the pregap isn't in it. None
    /// if it can't be that audio's.
    pub fn toc(&self, sectors: u64) -> Option<(Vec<Toc>, u32)> {
        let first = self.starts.first()?.1;
        let leadout = match self.leadout {
            Some(leadout) => leadout,
            None => u32::try_from(sectors).ok()?,
        };
        let base = if u64::from(leadout) == sectors {
            0
        } else if u64::from(leadout.checked_sub(first)?) == sectors {
            first
        } else {
            return None;
        };
        let mut toc = Vec::new();
        for (index, &(number, start)) in self.starts.iter().enumerate() {
            let end = self
                .starts
                .get(index + 1)
                .map_or(leadout, |&(_, next)| next);
            toc.push(Toc {
                number,
                start,
                sectors: end.checked_sub(start).filter(|&length| length > 0)?,
            });
        }
        Some((toc, base))
    }
}

/// A TOC given with `--toc`: a CUE sheet of the image, or the numbers MusicBrainz shows for a disc
/// ID, `1 12 251982 150 17565 ...`: the first track, the last, where the audio ends, and where
/// each track starts, each 150 sectors on from the disc's first.
pub fn given(toc: &OsStr) -> Result<Layout, String> {
    let path = Path::new(toc);
    let named = crate::text::shown(path);
    if path.is_file() {
        let bytes = fs::read(path).map_err(|error| format!("{named} can't be read: {error}"))?;
        let sheet =
            cue::parse(&riplog::text_of(&bytes)).map_err(|why| format!("{named}: {why}"))?;
        return sheet_layout(&sheet).map_err(|why| format!("{named}: {why}"));
    }
    let toc = toc
        .to_str()
        .ok_or_else(|| format!("{named} is no file, nor a table of contents"))?;
    let numbers: Vec<u32> = toc
        .split(|c: char| c.is_whitespace() || c == '+')
        .filter(|word| !word.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| {
            format!(
                "{toc} is no file, nor a table of contents as MusicBrainz gives one: the first \
                 track, the last, where the audio ends, and where each track starts"
            )
        })?;
    let layout = numbers_layout(&numbers, "the table of contents given".to_string())
        .ok_or_else(|| format!("{toc} isn't a table of contents MusicBrainz would give"))?;
    Ok(layout)
}

/// A table of contents in MusicBrainz's numbers, each 150 sectors on from the disc's first.
fn numbers_layout(numbers: &[u32], source: String) -> Option<Layout> {
    let [first, last, leadout, offsets @ ..] = numbers else {
        return None;
    };
    let count = last.checked_sub(*first)? as usize + 1;
    if *first == 0 || offsets.len() != count || offsets.windows(2).any(|pair| pair[0] >= pair[1]) {
        return None;
    }
    let lba = |offset: u32| offset.checked_sub(150);
    let starts = (*first..)
        .zip(offsets)
        .map(|(number, &offset)| Some((number, lba(offset)?)))
        .collect::<Option<Vec<_>>>()?;
    let last = starts.last()?.1;
    let leadout = lba(*leadout).filter(|&end| end > last)?;
    Some(Layout {
        source,
        starts,
        leadout: Some(leadout),
        on_disc: true,
        releases: Vec::new(),
    })
}

/// Where each audio track of a sheet of one image starts.
fn sheet_layout(sheet: &cue::Sheet) -> Result<Layout, String> {
    if sheet.files.len() != 1 {
        return Err("it's no sheet of one image".to_string());
    }
    let mut starts = Vec::new();
    for track in sheet.tracks.iter().filter(|track| track.audio) {
        let spot = track
            .indexes
            .iter()
            .find(|(number, _)| *number == 1)
            .map(|(_, spot)| *spot)
            .ok_or_else(|| format!("its track {} has no INDEX 01", track.number))?;
        let sector = match spot {
            Spot::Frames(frames) => Some(frames),
            Spot::Samples(samples) => {
                (samples % FRAMES_PER_SECTOR == 0).then_some(samples / FRAMES_PER_SECTOR)
            }
        }
        .and_then(|sector| u32::try_from(sector).ok())
        .ok_or_else(|| format!("its track {} doesn't start on a sector", track.number))?;
        starts.push((track.number, sector));
    }
    if starts.is_empty() || starts.windows(2).any(|pair| pair[0].1 >= pair[1].1) {
        return Err("its tracks aren't in order on the disc".to_string());
    }
    Ok(Layout {
        source: "the CUE sheet given".to_string(),
        starts,
        leadout: None,
        on_disc: false,
        releases: Vec::new(),
    })
}

/// AccurateRip's checksums of one pressing of a disc, a track at a time: how many rips agreed,
/// and the checksum.
pub type Pressing = Vec<(u8, u32)>;

/// What AccurateRip has for a disc, by the IDs of its layout.
#[derive(Debug, Clone)]
pub struct Agreed {
    pub id: String,
    pub pressings: Vec<Pressing>,
}

impl Agreed {
    /// The most rips that agree with a track whose v1 and v2 are these, the `index`th of the
    /// disc, or None if none does.
    pub fn confidence(&self, index: usize, (v1, v2): (u32, u32)) -> Option<u32> {
        self.pressings
            .iter()
            .filter_map(|pressing| pressing.get(index))
            .filter(|&&(confidence, crc)| confidence > 0 && crc != 0 && (crc == v1 || crc == v2))
            .map(|&(confidence, _)| u32::from(confidence))
            .max()
    }
}

/// The sources asked, and what they said, kept for every album of a run.
pub struct Sources {
    pub given: Option<Layout>,
    pub musicbrainz: bool,
    pub accuraterip: bool,
    musicbrainz_url: String,
    accuraterip_url: String,
    last_musicbrainz: Mutex<Option<Instant>>,
    releases: Mutex<HashMap<String, Result<Vec<Layout>, String>>>,
    discs: Mutex<HashMap<String, Result<Option<Agreed>, String>>>,
}

impl Sources {
    pub fn new(given: Option<Layout>, musicbrainz: bool, accuraterip: bool) -> Sources {
        let url = |variable: &str, default: &str| {
            std::env::var(variable)
                .ok()
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| default.to_string())
                .trim_end_matches('/')
                .to_string()
        };
        Sources {
            given,
            musicbrainz,
            accuraterip,
            musicbrainz_url: url("DRAUDIO_MUSICBRAINZ_URL", "https://musicbrainz.org"),
            accuraterip_url: url("DRAUDIO_ACCURATERIP_URL", "http://www.accuraterip.com"),
            last_musicbrainz: Mutex::new(None),
            releases: Mutex::new(HashMap::new()),
            discs: Mutex::new(HashMap::new()),
        }
    }

    /// No sources at all: nothing given, and nothing to ask.
    pub fn none() -> Sources {
        Sources::new(None, false, false)
    }

    /// True if anything could say where a track starts.
    pub fn any(&self) -> bool {
        self.given.is_some() || self.musicbrainz
    }

    /// Every layout there is for the disc `files` are, with what kept any from being had: the one
    /// given, and with `--musicbrainz`, each disc ID of the releases their tags name.
    pub fn layouts(&self, files: &[PathBuf]) -> Found {
        let mut found = Found {
            layouts: self.given.iter().cloned().collect(),
            ..Found::default()
        };
        if !self.musicbrainz {
            return found;
        }
        let Found {
            layouts,
            trouble,
            tagged: releases,
        } = &mut found;
        for file in files {
            if let Some(release) = release_of(file)
                && !releases.contains(&release)
            {
                releases.push(release);
            }
        }
        if releases.is_empty() {
            trouble.push("no track has a MusicBrainz release ID to ask MusicBrainz by".to_string());
        }
        for release in releases.clone() {
            let known = self.releases.lock().unwrap().get(&release).cloned();
            let found = known.unwrap_or_else(|| {
                let found = self.ask_musicbrainz(&release);
                self.releases
                    .lock()
                    .unwrap()
                    .insert(release.clone(), found.clone());
                found
            });
            match found {
                Ok(found) if found.is_empty() => {
                    trouble.push(format!("MusicBrainz has no disc ID for release {release}"))
                }
                Ok(found) => layouts.extend(found),
                Err(why) => trouble.push(why),
            }
        }
        found
    }

    /// The body MusicBrainz answers `url` with, or None if it has nothing there: no more than one
    /// request a second, as it asks, and asked again, twice, after a wait, if it's busy.
    fn ask(&self, url: &str) -> Result<Option<Vec<u8>>, String> {
        let mut waits = MUSICBRAINZ_BUSY.iter();
        loop {
            {
                let mut last = self.last_musicbrainz.lock().unwrap();
                if let Some(last) = *last {
                    let since = last.elapsed();
                    if since < MUSICBRAINZ_PACE {
                        std::thread::sleep(MUSICBRAINZ_PACE - since);
                    }
                }
                *last = Some(Instant::now());
            }
            match fetch_answer(url)? {
                Answer::Busy => match waits.next() {
                    Some(wait) => std::thread::sleep(*wait),
                    None => return Err("it was busy, three times".to_string()),
                },
                answer => return answer.body(),
            }
        }
    }

    fn ask_musicbrainz(&self, release: &str) -> Result<Vec<Layout>, String> {
        let url = format!(
            "{}/ws/2/release/{release}?inc=discids&fmt=json",
            self.musicbrainz_url
        );
        let body = self
            .ask(&url)
            .map_err(|why| format!("MusicBrainz couldn't be asked about release {release}: {why}"))?
            .ok_or_else(|| format!("MusicBrainz has no release {release}"))?;
        let json: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|_| format!("MusicBrainz's answer about release {release} can't be read"))?;
        Ok(release_layouts(&json, release))
    }

    /// MusicBrainz's search by track lengths, for a disc whose tracks seem to start at `starts`
    /// and end at `sectors`, from the disc's first sector: every disc ID of every release it
    /// finds, with what tells those releases apart. Only those numbers go into the request.
    pub fn search(&self, starts: &[u32], sectors: u32) -> Result<Searched, String> {
        let mut toc = vec![1, starts.len() as u32, sectors + 150];
        toc.extend(starts.iter().map(|start| start + 150));
        let toc: Vec<String> = toc.iter().map(u32::to_string).collect();
        let url = format!(
            "{}/ws/2/discid/-?toc={}&cdstubs=no&inc=labels+artist-credits&fmt=json",
            self.musicbrainz_url,
            toc.join("+")
        );
        let what = "MusicBrainz's search by the tracks' lengths";
        let body = self
            .ask(&url)
            .map_err(|why| format!("{what} couldn't be made: {why}"))?;
        let Some(body) = body else {
            return Ok(Searched::default());
        };
        let json: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|_| format!("the answer to {what} can't be read"))?;
        Ok(searched(&json))
    }

    /// What to say of the releases the discs of `layouts`, which cut the tracks alike, are of,
    /// when MusicBrainz's search found them and none is one of `tagged`, the releases the
    /// tracks' tags name: so a tagger can tag them as the edition they were ripped from. `known`
    /// describes the tagged ones, when the search found those too.
    pub fn release_notes(
        &self,
        layouts: &[&Layout],
        tagged: &[String],
        known: &[Release],
    ) -> Vec<String> {
        let mut releases: Vec<(u64, Release)> = Vec::new();
        for layout in layouts {
            if layout.releases.is_empty() {
                return Vec::new();
            }
            for (medium, release) in &layout.releases {
                if tagged.contains(&release.id) {
                    return Vec::new();
                }
                if !releases
                    .iter()
                    .any(|(at, known)| at == medium && known.id == release.id)
                {
                    releases.push((*medium, release.clone()));
                }
            }
        }
        if layouts.is_empty() {
            return Vec::new();
        }
        let site = &self.musicbrainz_url;
        // Each disc ID, from the start of its layout's source: `MusicBrainz's disc ID <id>, ...`.
        let ids: Vec<&str> = layouts
            .iter()
            .filter_map(|layout| layout.source.split(',').next())
            .filter_map(|named| named.strip_prefix("MusicBrainz's disc ID "))
            .collect();
        let discs = match &ids[..] {
            [id] => format!("the disc that fits, MusicBrainz's disc ID {id}, is"),
            _ => format!(
                "the discs that fit, MusicBrainz's disc IDs {}, which cut the tracks alike, are",
                ids.join(" and ")
            ),
        };
        let which = if releases.len() == 1 {
            "of the release below. To tag the tracks as it".to_string()
        } else {
            format!(
                "of the {} releases below, one of which was ripped. To tag the tracks as that one",
                releases.len()
            )
        };
        let tagged_as = tagged
            .iter()
            .map(|id| match known.iter().find(|release| release.id == *id) {
                Some(release) => release.described(site),
                None => format!("{site}/release/{id}"),
            })
            .collect::<Vec<_>>()
            .join(" and ");
        let theirs = if tagged.len() == 1 { "its" } else { "their" };
        let opening = if tagged.is_empty() {
            format!(
                "the tracks have no MusicBrainz release ID, and {discs} {which}, look it up in a \
                 tagger such as Picard by its link"
            )
        } else {
            format!(
                "the tracks are tagged as {tagged_as}, but none of {theirs} discs is laid out as \
                 the tracks are, so they were most likely tagged as another edition than the one \
                 ripped: {discs} {which}, look it up in a tagger such as Picard by its link"
            )
        };
        let mut notes = vec![crate::text::printable(&opening)];
        notes.extend(
            releases
                .iter()
                .map(|(medium, release)| format!("medium {medium} of {}", release.described(site))),
        );
        notes
    }

    /// What AccurateRip has for the disc of `layout`'s sectors, if it has it, or why it couldn't
    /// be asked.
    pub fn accuraterip(&self, starts: &[u32], leadout: u32) -> Result<Option<Agreed>, String> {
        let Some((id, path)) = accuraterip_id(starts, leadout) else {
            return Ok(None);
        };
        if let Some(known) = self.discs.lock().unwrap().get(&id) {
            return known.clone();
        }
        let url = format!("{}/accuraterip/{path}", self.accuraterip_url);
        let found = match fetch(&url) {
            Ok(Some(body)) => parse_accuraterip(&body, starts.len())
                .map(|pressings| {
                    Some(Agreed {
                        id: id.clone(),
                        pressings,
                    })
                })
                .ok_or_else(|| format!("AccurateRip's answer for {id} can't be read")),
            Ok(None) => Ok(None),
            Err(why) => Err(format!("AccurateRip couldn't be asked about {id}: {why}")),
        };
        self.discs.lock().unwrap().insert(id, found.clone());
        found
    }
}

/// A FLAC's MusicBrainz release ID, if it has one that looks like one.
fn release_of(path: &Path) -> Option<String> {
    let (comments, _) = cut::tags_of(path).ok()?;
    comments.iter().find_map(|entry| {
        let text = std::str::from_utf8(entry).ok()?;
        let (key, value) = text.split_once('=')?;
        let value = value.trim().to_ascii_lowercase();
        (key.eq_ignore_ascii_case("MUSICBRAINZ_ALBUMID") && looks_like_release(&value))
            .then_some(value)
    })
}

/// True for a MusicBrainz ID, `1e7c755a-7f9b-47ef-b4a9-ca68eb00be31`, and nothing else that
/// could go into a URL.
fn looks_like_release(value: &str) -> bool {
    value.len() == 36
        && value.chars().enumerate().all(|(at, c)| {
            if matches!(at, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// Every disc ID of every medium of a release, as MusicBrainz's JSON gives them.
fn release_layouts(json: &serde_json::Value, release: &str) -> Vec<Layout> {
    let mut layouts = Vec::new();
    for (position, disc) in discs_of(json) {
        if let Some((id, mut layout)) = disc_layout(disc) {
            layout.source =
                format!("MusicBrainz's disc ID {id}, of medium {position} of release {release}");
            let asked = Release {
                id: release.to_string(),
                artist: String::new(),
                title: String::new(),
                disambiguation: String::new(),
                country: String::new(),
                date: String::new(),
                labels: Vec::new(),
                barcode: String::new(),
            };
            layout.releases.push((position, asked));
            layouts.push(layout);
        }
    }
    layouts
}

/// Each disc of each medium of a release in MusicBrainz's JSON, with the medium's number.
fn discs_of(release: &serde_json::Value) -> Vec<(u64, &serde_json::Value)> {
    let mut discs = Vec::new();
    for medium in release["media"].as_array().map_or(&[][..], Vec::as_slice) {
        let position = medium["position"].as_u64().unwrap_or(0);
        for disc in medium["discs"].as_array().map_or(&[][..], Vec::as_slice) {
            discs.push((position, disc));
        }
    }
    discs
}

/// A disc ID's layout, and the ID with nothing in it but what one has.
fn disc_layout(disc: &serde_json::Value) -> Option<(String, Layout)> {
    let offsets = disc["offsets"].as_array()?;
    let sectors = u32::try_from(disc["sectors"].as_u64()?).ok()?;
    let offsets: Vec<u32> = offsets
        .iter()
        .map(|offset| offset.as_u64().and_then(|o| u32::try_from(o).ok()))
        .collect::<Option<_>>()?;
    let last = u32::try_from(offsets.len()).ok()?;
    let mut numbers = vec![1, last, sectors];
    numbers.extend(offsets);
    let id: String = disc["id"]
        .as_str()?
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    Some((id, numbers_layout(&numbers, String::new())?))
}

/// What MusicBrainz's search by track lengths answered: each disc ID once, with every release
/// and medium it's on, and each release.
fn searched(json: &serde_json::Value) -> Searched {
    let mut found = Searched::default();
    let mut ids: Vec<String> = Vec::new();
    for json in json["releases"].as_array().map_or(&[][..], Vec::as_slice) {
        let Some(release) = Release::from_json(json) else {
            continue;
        };
        for (position, disc) in discs_of(json) {
            let Some((id, layout)) = disc_layout(disc) else {
                continue;
            };
            let at = match ids.iter().position(|known| *known == id) {
                Some(at) => at,
                None => {
                    ids.push(id);
                    found.layouts.push(layout);
                    found.layouts.len() - 1
                }
            };
            found.layouts[at].releases.push((position, release.clone()));
        }
        found.releases.push(release);
    }
    for (layout, id) in found.layouts.iter_mut().zip(&ids) {
        let (position, first) = &layout.releases[0];
        let more = match layout.releases.len() - 1 {
            0 => String::new(),
            1 => " and 1 more".to_string(),
            more => format!(" and {more} more"),
        };
        layout.source = format!(
            "MusicBrainz's disc ID {id}, found by the tracks' lengths, of medium {position} of \
             release {}{more}",
            first.id
        );
    }
    found
}

/// AccurateRip's name for a disc of audio tracks starting at `starts` and ending at `leadout`, in
/// sectors from the disc's first, and the path of its file in AccurateRip's database.
pub fn accuraterip_id(starts: &[u32], leadout: u32) -> Option<(String, String)> {
    let count = u32::try_from(starts.len())
        .ok()
        .filter(|&n| n > 0 && n < 100)?;
    let mut id1 = leadout;
    let mut id2 = leadout.wrapping_mul(count + 1);
    for (number, &start) in (1u32..).zip(starts) {
        id1 = id1.wrapping_add(start);
        id2 = id2.wrapping_add(start.max(1).wrapping_mul(number));
    }
    let digits = |mut n: u32| {
        let mut sum = 0;
        while n > 0 {
            sum += n % 10;
            n /= 10;
        }
        sum
    };
    let sums: u32 = starts.iter().map(|&start| digits((start + 150) / 75)).sum();
    let seconds = (leadout + 150) / 75 - (starts[0] + 150) / 75;
    let cddb = ((sums % 255) << 24) | (seconds << 8) | count;
    let id = format!("dBAR-{count:03}-{id1:08x}-{id2:08x}-{cddb:08x}");
    let path = format!(
        "{:x}/{:x}/{:x}/{id}.bin",
        id1 & 0xf,
        (id1 >> 4) & 0xf,
        (id1 >> 8) & 0xf
    );
    Some((id, path))
}

/// The pressings in AccurateRip's file for a disc of `count` tracks. Each is its count of tracks,
/// three IDs, and for each track how many rips agreed, its checksum, and one of its frame 450.
fn parse_accuraterip(body: &[u8], count: usize) -> Option<Vec<Pressing>> {
    let mut pressings = Vec::new();
    let mut at = 0;
    while at < body.len() {
        let tracks = usize::from(*body.get(at)?);
        let end = at + 13 + tracks * 9;
        let chunk = body.get(at..end)?;
        if tracks == count {
            pressings.push(
                chunk[13..]
                    .as_chunks::<9>()
                    .0
                    .iter()
                    .map(|entry| {
                        let crc = u32::from_le_bytes(entry[1..5].try_into().expect("4 bytes"));
                        (entry[0], crc)
                    })
                    .collect(),
            );
        }
        at = end;
    }
    Some(pressings)
}

/// What a server answered.
enum Answer {
    Body(Vec<u8>),
    Missing,
    Busy,
    Other(String),
}

impl Answer {
    fn body(self) -> Result<Option<Vec<u8>>, String> {
        match self {
            Answer::Body(body) => Ok(Some(body)),
            Answer::Missing => Ok(None),
            Answer::Busy => Err("it answered 503, busy".to_string()),
            Answer::Other(code) => Err(format!("it answered {code}")),
        }
    }
}

/// The body of `url`, or None if it isn't there, through curl.
fn fetch(url: &str) -> Result<Option<Vec<u8>>, String> {
    fetch_answer(url)?.body()
}

/// What the server at `url` answers, through curl.
fn fetch_answer(url: &str) -> Result<Answer, String> {
    let output = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            PATIENCE,
            "--max-filesize",
            &LARGEST.to_string(),
            // MusicBrainz asks every program to name itself.
            "--user-agent",
            &format!("draudio/{}", crate::version::shown()),
            "--write-out",
            "\n%{http_code}",
            "--",
            url,
        ])
        .output()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => "curl isn't installed".to_string(),
            _ => format!("curl couldn't be run: {error}"),
        })?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim().trim_start_matches("curl: ");
        return Err(crate::text::printable(said));
    }
    let body = output.stdout;
    let split = body.iter().rposition(|&byte| byte == b'\n').unwrap_or(0);
    let code = std::str::from_utf8(&body[split..]).unwrap_or("").trim();
    Ok(match code {
        "200" => Answer::Body(body[..split].to_vec()),
        "404" => Answer::Missing,
        "503" => Answer::Busy,
        code => Answer::Other(code.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_table_of_contents_as_musicbrainz_gives_one() {
        let layout = given(OsStr::new("1 3 1350 150 450 900")).unwrap();
        assert_eq!(layout.starts, [(1, 0), (2, 300), (3, 750)]);
        assert_eq!(layout.leadout, Some(1200));
        let (toc, base) = layout.toc(1200).unwrap();
        assert_eq!(base, 0);
        assert_eq!(
            toc.iter().map(|t| (t.start, t.sectors)).collect::<Vec<_>>(),
            [(0, 300), (300, 450), (750, 450)]
        );
        assert!(layout.toc(1199).is_none(), "audio of another length");
        assert!(
            given(OsStr::new("1 3 1350 150 900 450")).is_err(),
            "tracks out of order"
        );
        assert!(
            given(OsStr::new("1 3 1350 150 450")).is_err(),
            "a track missing"
        );
        assert!(given(OsStr::new("nonsense")).is_err());
    }

    #[test]
    fn a_pregap_left_out_starts_the_audio_at_track_one() {
        let layout = given(OsStr::new("1 2 1000 182 500")).unwrap();
        assert_eq!(layout.starts, [(1, 32), (2, 350)]);
        let (toc, base) = layout.toc(850 - 32).unwrap();
        assert_eq!(base, 32);
        assert_eq!(toc[1].sectors, 850 - 350);
        assert_eq!(
            layout.toc(850).unwrap().1,
            0,
            "and kept, at the disc's first sector"
        );
    }

    #[test]
    fn reads_a_sheet_of_an_image() {
        let sheet = cue::parse(
            "FILE \"x.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    \
             INDEX 00 00:03:00\n    INDEX 01 00:04:00\n",
        )
        .unwrap();
        let layout = sheet_layout(&sheet).unwrap();
        assert_eq!(layout.starts, [(1, 0), (2, 300)]);
        let (toc, _) = layout.toc(500).unwrap();
        assert_eq!(toc[1].sectors, 200);
    }

    #[test]
    fn reads_a_release_s_disc_ids() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"media": [{"position": 2, "discs": [
                {"id": "abc_def-", "offsets": [150, 450, 900], "sectors": 1350},
                {"id": "bad", "offsets": [150], "sectors": 100}]}]}"#,
        )
        .unwrap();
        let layouts = release_layouts(&json, "r");
        assert_eq!(layouts.len(), 1);
        assert_eq!(layouts[0].starts, [(1, 0), (2, 300), (3, 750)]);
        assert_eq!(
            layouts[0].source,
            "MusicBrainz's disc ID abc_def-, of medium 2 of release r"
        );
        assert_eq!(layouts[0].releases.len(), 1);
        assert_eq!(layouts[0].releases[0].0, 2);
        assert_eq!(layouts[0].releases[0].1.id, "r", "the release asked about");
    }

    const CLUB: &str = "00000000-0000-4000-8000-00000000c1ab";
    const RETAIL: &str = "00000000-0000-4000-8000-0000000e7a11";

    /// A search's answer: a club edition with one disc, and the retail release with that disc and
    /// another, as MusicBrainz gives them.
    fn search_answer() -> serde_json::Value {
        let release = |id: &str, extra: &str, discs: &str| {
            format!(
                r#"{{"id": "{id}", "title": "Far Shore", "artist-credit": [{{"name": "Paper Lanterns",
                "joinphrase": " & "}}, {{"name": "Night Train"}}], {extra}
                "media": [{{"position": 1, "discs": [{discs}]}}]}}"#
            )
        };
        let shared = r#"{"id": "Shared_disc-id", "offsets": [150, 450, 900], "sectors": 1350}"#;
        let retail = r#"{"id": "Retail_disc-id", "offsets": [150, 460, 900], "sectors": 1350}"#;
        let text = format!(
            r#"{{"releases": [{}, {}, {{"id": "../not-an-id", "media": []}}]}}"#,
            release(
                CLUB,
                r#""disambiguation": "club edition", "country": "US", "date": "1994","#,
                shared
            ),
            release(
                RETAIL,
                r#""country": "US", "date": "1994-04-26", "barcode": "000000000042",
                "label-info": [{"catalog-number": "PL-0042", "label": {"name": "Paper Lanterns Records"}},
                {"catalog-number": "PL-0042", "label": {"name": "Paper Lanterns Records"}}],"#,
                &format!("{shared}, {retail}")
            ),
        );
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn reads_a_search_by_track_lengths_each_disc_once() {
        let found = searched(&search_answer());
        assert_eq!(
            found.releases.len(),
            2,
            "an ID not shaped like one is passed over"
        );
        assert_eq!(found.layouts.len(), 2);
        let shared = &found.layouts[0];
        assert_eq!(shared.starts, [(1, 0), (2, 300), (3, 750)]);
        assert_eq!(
            shared.source,
            format!(
                "MusicBrainz's disc ID Shared_disc-id, found by the tracks' lengths, of medium 1 of \
                 release {CLUB} and 1 more"
            )
        );
        let on: Vec<&str> = shared
            .releases
            .iter()
            .map(|(_, release)| release.id.as_str())
            .collect();
        assert_eq!(on, [CLUB, RETAIL]);
        assert_eq!(found.layouts[1].releases.len(), 1);
        let retail = &found.releases[1];
        assert_eq!(retail.artist, "Paper Lanterns & Night Train");
        assert_eq!(
            retail.labels,
            ["Paper Lanterns Records PL-0042"],
            "said once"
        );
        assert_eq!(
            retail.described("https://mb.example"),
            format!(
                "https://mb.example/release/{RETAIL} (Paper Lanterns & Night Train, Far Shore, US \
                 1994-04-26, Paper Lanterns Records PL-0042, barcode 000000000042)"
            )
        );
        assert_eq!(
            found.releases[0].described("https://mb.example"),
            format!(
                "https://mb.example/release/{CLUB} (Paper Lanterns & Night Train, Far Shore, club \
                 edition, US 1994)"
            )
        );
    }

    #[test]
    fn names_the_edition_ripped_only_when_the_tags_name_another() {
        let sources = Sources::none();
        let site = &sources.musicbrainz_url;
        let found = searched(&search_answer());
        let retail = &found.layouts[1];
        let notes = sources.release_notes(&[retail], &[CLUB.to_string()], &found.releases);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes[0].starts_with(&format!(
                "the tracks are tagged as {site}/release/{CLUB} (Paper Lanterns & Night Train, Far \
                 Shore, club edition, US 1994), but none of its discs is laid out as the tracks are"
            )),
            "{notes:?}"
        );
        assert!(
            notes[0].contains(
                "the disc that fits, MusicBrainz's disc ID Retail_disc-id, is of the release below. \
                 To tag the tracks as it, look it up in a tagger such as Picard by its link"
            ),
            "{notes:?}"
        );
        assert!(notes[1].starts_with(&format!("medium 1 of {site}/release/{RETAIL} (")));

        let untagged = sources.release_notes(&[retail, &found.layouts[0]], &[], &found.releases);
        assert!(
            untagged[0].starts_with(
                "the tracks have no MusicBrainz release ID, and the discs that fit, MusicBrainz's \
                 disc IDs Retail_disc-id and Shared_disc-id, which cut the tracks alike, are of the 2 \
                 releases below, one of which was ripped"
            ),
            "{untagged:?}"
        );
        assert_eq!(untagged.len(), 3, "each release once");

        assert!(
            sources
                .release_notes(&[&found.layouts[0]], &[CLUB.to_string()], &found.releases)
                .is_empty(),
            "the disc is on the release tagged"
        );
        let given = given(OsStr::new("1 3 1350 150 450 900")).unwrap();
        assert!(
            sources
                .release_notes(&[retail, &given], &[], &found.releases)
                .is_empty(),
            "a layout given says nothing of a release"
        );
    }

    #[test]
    fn names_a_disc_as_accuraterip_does() {
        // Made up, and named by another implementation, which gives CUETools' own name for a
        // real disc.
        let starts = [
            0, 17415, 36632, 55710, 73590, 93055, 108450, 126555, 145315, 161910, 181095, 200015,
        ];
        let (id, path) = accuraterip_id(&starts, 222100).unwrap();
        assert_eq!(id, "dBAR-012-0015b212-00ca8359-af0b910c");
        assert_eq!(path, "2/1/2/dBAR-012-0015b212-00ca8359-af0b910c.bin");
    }

    #[test]
    fn reads_accuraterip_s_pressings() {
        let mut body = Vec::new();
        for (tracks, crc) in [(2u8, 0x1111_1111u32), (3, 7), (2, 0x2222_2222)] {
            body.push(tracks);
            body.extend([0u8; 12]);
            for track in 0..tracks {
                body.push(5 + track);
                body.extend((crc + u32::from(track)).to_le_bytes());
                body.extend([0u8; 4]);
            }
        }
        let pressings = parse_accuraterip(&body, 2).unwrap();
        assert_eq!(
            pressings.len(),
            2,
            "the pressing of three tracks is another disc"
        );
        let agreed = Agreed {
            id: String::new(),
            pressings,
        };
        assert_eq!(agreed.confidence(1, (0x1111_1112, 9)), Some(6));
        assert_eq!(agreed.confidence(0, (9, 0x2222_2222)), Some(5), "by v2");
        assert_eq!(agreed.confidence(0, (9, 9)), None);
        assert!(parse_accuraterip(&body[..20], 2).is_none(), "cut short");
    }

    #[test]
    fn only_a_release_id_shaped_like_one_is_asked_about() {
        assert!(looks_like_release("1e7c755a-7f9b-47ef-b4a9-ca68eb00be31"));
        assert!(!looks_like_release("1e7c755a-7f9b-47ef-b4a9-ca68eb00be3"));
        assert!(!looks_like_release("1e7c755a-7f9b-47ef-b4a9-ca68eb00be3/"));
        assert!(!looks_like_release("../../../../../etc/passwd?x=aaaaaaaa"));
        assert!(!looks_like_release("1e7c755a07f9b047ef0b4a90ca68eb00be31"));
    }
}
