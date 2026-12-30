//! Lossy copies compared packet for packet (`docs/SPEC.md` §9). A lossy copy is never the samples
//! it came from, so two copies of one encoding can only be told alike by their packets: each frame
//! of an MP3, AAC, Opus or Vorbis stream as it's stored, which FFmpeg hands over without decoding
//! (`-c copy`) and hashes (`framemd5`). Tags aren't packets, so a copy tagged again, or kept in
//! another container, has the same packets; an encode of its own, or a copy edited in place, as
//! MP3Gain edits every frame's gain, has none alike.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A lossy file's packets.
#[derive(Debug, Clone)]
pub struct Packets {
    pub path: PathBuf,
    /// FFmpeg's name for its codec: `mp3`, `aac`, `opus`, `vorbis`.
    pub codec: String,
    pub rate: u32,
    /// Each packet's hash, and how long it plays, in frames at `rate`.
    pub packets: Vec<(u128, u64)>,
}

impl Packets {
    pub fn frames(&self) -> u64 {
        self.packets.iter().map(|&(_, frames)| frames).sum()
    }

    /// The codec as people name it.
    pub fn kind(&self) -> String {
        match self.codec.as_str() {
            "mp3" => "MP3".to_string(),
            "mp2" => "MP2".to_string(),
            "aac" => "AAC".to_string(),
            "opus" => "Opus".to_string(),
            "vorbis" => "Vorbis".to_string(),
            "speex" => "Speex".to_string(),
            "wmav2" | "wmav1" | "wmapro" => "WMA".to_string(),
            "musepack7" | "musepack8" => "Musepack".to_string(),
            other => other.to_string(),
        }
    }
}

/// `path`'s packets, as FFmpeg reads them from its first audio stream, or why they can't be.
pub fn read(path: &Path, ffmpeg: &str) -> Result<Packets, String> {
    // Without the prefix, a colon in the path would make it a URL.
    let mut url = OsString::from("file:");
    url.push(path);
    let output = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
        .arg(url)
        .args(["-map", "0:a:0", "-c", "copy", "-f", "framemd5", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("FFmpeg can't be run: {error}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.lines().last().unwrap_or("").trim();
        return Err(format!(
            "FFmpeg can't read its packets{}",
            if said.is_empty() {
                String::new()
            } else {
                format!(": {}", crate::text::printable(said))
            }
        ));
    }
    parse(path, &String::from_utf8_lossy(&output.stdout))
}

/// True of FFmpeg's name for a lossless codec an Ogg or MP4 can hold. Two encodes of the same
/// samples by one of these have packets of their own, so packets can't tell whether they're alike.
fn is_lossless(codec: &str) -> bool {
    matches!(
        codec,
        "flac" | "alac" | "truehd" | "mlp" | "tta" | "wavpack"
    ) || codec.starts_with("pcm_")
}

/// Packets from `framemd5`'s lines: a header of `#key 0: value` lines, then a packet a line, its
/// stream, times, duration, size and hash, and any side data after.
fn parse(path: &Path, text: &str) -> Result<Packets, String> {
    let mut codec = None;
    let mut rate = None;
    let mut base = None;
    let mut packets = Vec::new();
    for line in text.lines() {
        if let Some(header) = line.strip_prefix('#') {
            let Some((key, value)) = header.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "codec_id 0" => codec = Some(value.to_string()),
                "sample_rate 0" => rate = value.parse::<u32>().ok(),
                "tb 0" => {
                    base = value.split_once('/').and_then(|(num, den)| {
                        Some((
                            num.trim().parse::<u64>().ok()?,
                            den.trim().parse::<u64>().ok()?,
                        ))
                    })
                }
                _ => {}
            }
            continue;
        }
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        if fields.len() < 6 || fields[0] != "0" {
            continue;
        }
        let (Some(rate), Some((num, den))) = (rate, base) else {
            return Err("FFmpeg didn't say its sample rate or time base".to_string());
        };
        let duration: u64 = fields[3]
            .parse()
            .map_err(|_| "FFmpeg gave a packet no duration".to_string())?;
        let hash = u128::from_str_radix(fields[5], 16)
            .map_err(|_| "FFmpeg gave a packet no hash".to_string())?;
        let frames = (u128::from(duration) * u128::from(num) * u128::from(rate)
            / u128::from(den.max(1))) as u64;
        packets.push((hash, frames));
    }
    let codec = codec.ok_or_else(|| "it has no audio".to_string())?;
    if packets.is_empty() {
        return Err("it has no audio packets".to_string());
    }
    if is_lossless(&codec) {
        return Err(format!(
            "it holds {}, which is lossless, so different packets can hold the same audio, and \
             its samples can't be compared in this container",
            crate::text::printable(&codec.to_uppercase())
        ));
    }
    Ok(Packets {
        path: path.to_path_buf(),
        codec,
        rate: rate.unwrap_or(0),
        packets,
    })
}

/// A side's lossy files, read, and those whose packets can't be.
#[derive(Debug, Clone, Default)]
pub struct PacketSide {
    pub path: PathBuf,
    pub files: Vec<Packets>,
    pub left_out: Vec<(PathBuf, String)>,
}

impl PacketSide {
    pub fn read(path: &Path, lossy: &[PathBuf], ffmpeg: &str) -> PacketSide {
        let mut side = PacketSide {
            path: path.to_path_buf(),
            ..PacketSide::default()
        };
        for file in lossy {
            match read(file, ffmpeg) {
                Ok(packets) => side.files.push(packets),
                Err(why) => side.left_out.push((file.clone(), why)),
            }
        }
        side
    }

    fn hashes(&self) -> Vec<u128> {
        self.files
            .iter()
            .flat_map(|file| file.packets.iter().map(|&(hash, _)| hash))
            .collect()
    }

    /// Which file each packet is in, in order, across its files.
    fn file_of(&self) -> Vec<usize> {
        self.files
            .iter()
            .enumerate()
            .flat_map(|(index, file)| std::iter::repeat_n(index, file.packets.len()))
            .collect()
    }

    /// Every packet's length, in order, across its files.
    fn lengths(&self) -> Vec<u64> {
        self.files
            .iter()
            .flat_map(|file| file.packets.iter().map(|&(_, frames)| frames))
            .collect()
    }

    pub fn frames(&self) -> u64 {
        self.files.iter().map(Packets::frames).sum()
    }

    pub fn count(&self) -> usize {
        self.files.iter().map(|file| file.packets.len()).sum()
    }

    /// The kinds of audio it holds, each once, as people name them.
    pub fn kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = Vec::new();
        for kind in self.files.iter().map(Packets::kind) {
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds
    }

    /// The first file's rate, which every time is given at.
    pub fn rate(&self) -> u32 {
        self.files.first().map_or(44_100, |file| file.rate.max(1))
    }

    /// Where packets `start..end` are, file by file: (file, its first frame there, its last).
    pub fn whereabouts(&self, start: usize, end: usize) -> Vec<(usize, u64, u64, bool)> {
        let mut out = Vec::new();
        let mut first = 0;
        for (index, file) in self.files.iter().enumerate() {
            let last = first + file.packets.len();
            if start < last && end > first {
                let (from, to) = (start.max(first) - first, end.min(last) - first);
                let frames = |packets: usize| -> u64 {
                    file.packets[..packets]
                        .iter()
                        .map(|&(_, frames)| frames)
                        .sum()
                };
                out.push((
                    index,
                    frames(from),
                    frames(to),
                    from == 0 && to == file.packets.len(),
                ));
            }
            first = last;
        }
        out
    }
}

/// What two sides' packets have alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketVerdict {
    /// Every packet of each, in the same order.
    Same,
    /// Every packet of each, in another order.
    Reordered,
    /// Every packet of A is in B, which has more.
    AInB,
    /// Every packet of B is in A, which has more.
    BInA,
    Partly,
    /// No packet alike.
    Unlike,
    /// A side has no packets to compare.
    Nothing,
}

/// A stretch of packets only one side has: `start..end` of its packets in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Only {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone)]
pub struct PacketReport {
    pub a: PacketSide,
    pub b: PacketSide,
    pub verdict: PacketVerdict,
    /// A's and B's packets the other has, and how long they play.
    pub a_alike: (usize, u64),
    pub b_alike: (usize, u64),
    /// The runs of packets alike, as (A's first, B's first, how many).
    pub runs: Vec<(usize, usize, usize)>,
    pub a_only: Vec<Only>,
    pub b_only: Vec<Only>,
}

/// How many packets a side has once a run needs. Digital silence encodes to the same packet each
/// time, whatever the bitrate, and two encodes can share the odd frame between music and silence,
/// so a run of silence alike holds one or two such packets; a copy of the same encoding holds
/// thousands. Eight is a fifth of a second of MP3 or AAC.
const TELLING: usize = 8;

/// Lines up two sides' packets. A packet each side has once starts a run, then one only one side
/// has once, at the other's first copy not yet taken, as a track one side has twice. A run grows
/// both ways while the packets are alike and not yet taken, and counts only if it holds `TELLING`
/// packets a side has once. Where it stopped at packets that weren't alike, the packets both sides
/// have again and again at its ends, silence, are given back, since they could as well be the
/// neighbouring run's, and any left free are taken by the run beside them at the end.
pub fn compare(a: PacketSide, b: PacketSide) -> PacketReport {
    let (ha, hb) = (a.hashes(), b.hashes());
    let places = |hashes: &[u128]| {
        let mut places: HashMap<u128, Vec<usize>> = HashMap::new();
        for (index, &hash) in hashes.iter().enumerate() {
            places.entry(hash).or_default().push(index);
        }
        places
    };
    let (in_a, in_b) = (places(&ha), places(&hb));
    let once = |hash: &u128| {
        in_a.get(hash).is_some_and(|at| at.len() == 1)
            || in_b.get(hash).is_some_and(|at| at.len() == 1)
    };
    let mut a_in = vec![false; ha.len()];
    let mut b_taken = vec![false; hb.len()];
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for both in [true, false] {
        for i in 0..ha.len() {
            if a_in[i] {
                continue;
            }
            let (Some(here), Some(there)) = (in_a.get(&ha[i]), in_b.get(&ha[i])) else {
                continue;
            };
            let j = match (both, here.len() == 1, there.len() == 1) {
                (true, true, true) | (false, false, true) => there[0],
                (false, true, false) => match there.iter().find(|&&j| !b_taken[j]) {
                    Some(&j) => j,
                    None => continue,
                },
                _ => continue,
            };
            if b_taken[j] {
                continue;
            }
            let (mut first_a, mut first_b) = (i, j);
            while first_a > 0
                && first_b > 0
                && !a_in[first_a - 1]
                && !b_taken[first_b - 1]
                && ha[first_a - 1] == hb[first_b - 1]
            {
                first_a -= 1;
                first_b -= 1;
            }
            let mut n = i - first_a + 1;
            while first_a + n < ha.len()
                && first_b + n < hb.len()
                && !a_in[first_a + n]
                && !b_taken[first_b + n]
                && ha[first_a + n] == hb[first_b + n]
            {
                n += 1;
            }
            // Silence at an end that met something else goes back.
            while n > 1
                && first_a + n < ha.len()
                && first_b + n < hb.len()
                && !once(&ha[first_a + n - 1])
            {
                n -= 1;
            }
            while n > 1 && first_a > 0 && first_b > 0 && !once(&ha[first_a]) {
                first_a += 1;
                first_b += 1;
                n -= 1;
            }
            if ha[first_a..first_a + n]
                .iter()
                .filter(|hash| once(hash))
                .count()
                < TELLING
            {
                continue;
            }
            a_in[first_a..first_a + n].fill(true);
            b_taken[first_b..first_b + n].fill(true);
            runs.push((first_a, first_b, n));
        }
    }
    // What's free beside a run, and alike, is its, if it's in the same file on each side as the
    // run's packet beside it: a track's silence is its own, not the track's before or after.
    let (file_a, file_b) = (a.file_of(), b.file_of());
    runs.sort_unstable();
    for run in &mut runs {
        while run.0 > 0
            && run.1 > 0
            && !a_in[run.0 - 1]
            && !b_taken[run.1 - 1]
            && ha[run.0 - 1] == hb[run.1 - 1]
            && file_a[run.0 - 1] == file_a[run.0]
            && file_b[run.1 - 1] == file_b[run.1]
        {
            run.0 -= 1;
            run.1 -= 1;
            run.2 += 1;
            a_in[run.0] = true;
            b_taken[run.1] = true;
        }
    }
    for run in &mut runs {
        loop {
            let (next_a, next_b) = (run.0 + run.2, run.1 + run.2);
            if next_a >= ha.len()
                || next_b >= hb.len()
                || a_in[next_a]
                || b_taken[next_b]
                || ha[next_a] != hb[next_b]
                || file_a[next_a] != file_a[next_a - 1]
                || file_b[next_b] != file_b[next_b - 1]
            {
                break;
            }
            a_in[next_a] = true;
            b_taken[next_b] = true;
            run.2 += 1;
        }
    }
    runs.sort_unstable();
    // Runs that meet on both sides are one.
    let mut joined: Vec<(usize, usize, usize)> = Vec::new();
    for run in runs {
        match joined.last_mut() {
            Some(last) if last.0 + last.2 == run.0 && last.1 + last.2 == run.1 => last.2 += run.2,
            _ => joined.push(run),
        }
    }
    let runs = joined;
    let (la, lb) = (a.lengths(), b.lengths());
    let alike = |taken: &[bool], lengths: &[u64]| {
        taken
            .iter()
            .zip(lengths)
            .filter(|(taken, _)| **taken)
            .fold((0, 0), |(count, frames), (_, length)| {
                (count + 1, frames + length)
            })
    };
    let (a_alike, b_alike) = (alike(&a_in, &la), alike(&b_taken, &lb));
    // In order: each run starts in B after the one before it ends.
    let in_order = runs
        .windows(2)
        .all(|pair| pair[0].1 + pair[0].2 <= pair[1].1);
    let verdict = if ha.is_empty() || hb.is_empty() {
        PacketVerdict::Nothing
    } else if ha == hb {
        PacketVerdict::Same
    } else if a_alike.0 == 0 {
        PacketVerdict::Unlike
    } else if a_alike.0 == ha.len() && b_alike.0 == hb.len() {
        PacketVerdict::Reordered
    } else if a_alike.0 == ha.len() && in_order {
        PacketVerdict::AInB
    } else if b_alike.0 == hb.len() && in_order {
        PacketVerdict::BInA
    } else {
        PacketVerdict::Partly
    };
    PacketReport {
        a_only: stretches(&a_in),
        b_only: stretches(&b_taken),
        a,
        b,
        verdict,
        a_alike,
        b_alike,
        runs,
    }
}

/// The stretches not taken.
fn stretches(taken: &[bool]) -> Vec<Only> {
    let mut out = Vec::new();
    let mut start = None;
    for (index, &taken) in taken.iter().chain([true].iter()).enumerate() {
        match (taken, start) {
            (false, None) => start = Some(index),
            (true, Some(from)) => {
                out.push(Only {
                    start: from,
                    end: index,
                });
                start = None;
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(files: &[&[u128]]) -> PacketSide {
        PacketSide {
            path: PathBuf::from("side"),
            files: files
                .iter()
                .enumerate()
                .map(|(index, hashes)| Packets {
                    path: PathBuf::from(format!("{index}.mp3")),
                    codec: "mp3".to_string(),
                    rate: 44_100,
                    packets: hashes.iter().map(|&hash| (hash, 1152)).collect(),
                })
                .collect(),
            left_out: Vec::new(),
        }
    }

    #[test]
    fn reads_framemd5() {
        let text = "#format: frame checksums\n#version: 2\n#hash: MD5\n#tb 0: 1/14112000\n\
                    #media_type 0: audio\n#codec_id 0: mp3\n#sample_rate 0: 44100\n\
                    #stream#, dts, pts, duration, size, hash\n\
                    0, -353604, -353604, 368640, 626, 32ba396226c0aee8faa4ba7f028136c9, S=1, 10, \
                    bc0f147f9fc5068d641f24be006b677b\n\
                    0, 15036, 15036, 368640, 627, 8130304537bf1b6a0bee8d0938e30865\n";
        let packets = parse(Path::new("x.mp3"), text).unwrap();
        assert_eq!(packets.kind(), "MP3");
        assert_eq!(packets.rate, 44_100);
        assert_eq!(
            packets.packets,
            vec![
                (0x32ba396226c0aee8faa4ba7f028136c9, 1152),
                (0x8130304537bf1b6a0bee8d0938e30865, 1152)
            ]
        );
        assert!(parse(Path::new("x.mp3"), "#codec_id 0: mp3\n").is_err());
        // Two encodes of the same samples by a lossless codec have different packets.
        let flac = text.replace("codec_id 0: mp3", "codec_id 0: flac");
        let why = parse(Path::new("x.oga"), &flac).unwrap_err();
        assert!(why.contains("FLAC, which is lossless"), "{why}");
    }

    /// A track of `n` packets alike to no other track's, numbered from `from`.
    fn track(from: u128, n: u128) -> Vec<u128> {
        (from..from + n).collect()
    }

    #[test]
    fn lines_up_packets_however_the_files_are_split() {
        let (t1, t2, t3) = (track(100, 30), track(200, 30), track(300, 30));
        let whole: Vec<u128> = [t1.clone(), t2.clone(), t3.clone()].concat();
        let same = compare(side(&[&t1, &t2, &t3]), side(&[&whole]));
        assert_eq!(same.verdict, PacketVerdict::Same);
        let more = compare(side(&[&t2]), side(&[&t1, &t2, &t3]));
        assert_eq!(more.verdict, PacketVerdict::AInB);
        assert_eq!(more.b_alike, (30, 30 * 1152));
        assert_eq!(
            more.b_only,
            vec![Only { start: 0, end: 30 }, Only { start: 60, end: 90 }]
        );
        let fewer = compare(side(&[&t1, &t2, &t3]), side(&[&t1, &t3]));
        assert_eq!(fewer.verdict, PacketVerdict::BInA);
        assert_eq!(fewer.a_only, vec![Only { start: 30, end: 60 }]);
        let mut edited = whole.clone();
        edited[45] = 9;
        let edited = compare(side(&[&edited]), side(&[&whole]));
        assert_eq!(edited.verdict, PacketVerdict::Partly);
        assert_eq!(edited.a_only, vec![Only { start: 45, end: 46 }]);
        assert_eq!(edited.a_alike.0, 89);
        let unlike = compare(side(&[&t1]), side(&[&t2]));
        assert_eq!(unlike.verdict, PacketVerdict::Unlike);
        let reordered = compare(side(&[&t1, &t2]), side(&[&t2, &t1]));
        assert_eq!(reordered.verdict, PacketVerdict::Reordered);
    }

    #[test]
    fn silence_carries_a_run_on_but_starts_none() {
        // Each track starts with the same silent packet, 7: a track missing from B leaves its own
        // in A, however alike it is to the others'.
        let with_silence = |from| [vec![7], track(from, 20)].concat();
        let (t1, t2, t3) = (with_silence(100), with_silence(200), with_silence(300));
        let short = compare(side(&[&t1, &t2, &t3]), side(&[&t1, &t3]));
        assert_eq!(short.verdict, PacketVerdict::BInA);
        assert_eq!(short.a_only, vec![Only { start: 21, end: 42 }]);
        assert_eq!(short.b_alike.0, 42);
        // Two encodes alike only in their silence, and a frame between it and the music, have
        // nothing alike.
        let a = [track(100, 20), vec![50], vec![7; 80]].concat();
        let b = [track(200, 20), vec![50], vec![7; 80]].concat();
        assert_eq!(
            compare(side(&[&a]), side(&[&b])).verdict,
            PacketVerdict::Unlike
        );
        // A track twice in A has its second copy left over.
        let t = track(100, 20);
        let twice = compare(side(&[&t, &t]), side(&[&t]));
        assert_eq!(twice.verdict, PacketVerdict::BInA);
        assert_eq!(twice.a_only, vec![Only { start: 20, end: 40 }]);
        // But a packet one side has once and the other again and again, alike for a moment, is
        // chance.
        let chance = compare(side(&[&[7, 1, 2]]), side(&[&[7, 7, 3, 7]]));
        assert_eq!(chance.verdict, PacketVerdict::Unlike);
    }
}
