//! What a file really holds, told from its bytes rather than its name. A picture or a video can
//! carry an audio file's extension, like a DVD's jacket pictures, which are MPEG-2 video stills
//! named `.MP2`. Dr. Audiofile is for audio, so those are left alone (`docs/SPEC.md` §6).

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::tags::mp4::{Atom, children, read_moov};

/// An MPEG transport stream is made of packets this long, each starting with 0x47.
const TS_PACKET: usize = 188;

/// Enough of the start of a file to know it by: three transport stream packets' first bytes.
const HEAD_LEN: u64 = 2 * TS_PACKET as u64 + 1;

/// Sample formats a `vide` track can have and still belong to audio, like an audiobook's chapter
/// pictures.
const STILL_FORMATS: [[u8; 4]; 2] = [*b"jpeg", *b"png "];

/// What `path` holds instead of audio, like "a JPEG picture", or None if it holds audio, or might.
/// Only a sure sign of something else counts, so that a damaged audio file is never taken for one
/// that isn't audio, and still gets checked.
pub fn not_audio(path: &Path) -> io::Result<Option<&'static str>> {
    let mut file = File::open(path)?;
    let mut head = Vec::new();
    file.by_ref().take(HEAD_LEN).read_to_end(&mut head)?;
    if let Some(kind) = by_signature(&head, file.metadata()?.len()) {
        return Ok(Some(kind));
    }
    if head.get(4..8) == Some(b"ftyp") {
        return iso_media(&mut file, &head);
    }
    Ok(None)
}

/// Pictures and videos that say what they are in their first bytes.
fn by_signature(head: &[u8], file_len: u64) -> Option<&'static str> {
    let at = |offset: usize, bytes: &[u8]| head.get(offset..offset + bytes.len()) == Some(bytes);
    let bmp_len = head
        .get(2..6)
        .map(|len| u64::from(u32::from_le_bytes(len.try_into().unwrap())));
    if at(0, &[0xFF, 0xD8, 0xFF]) {
        Some("a JPEG picture")
    } else if at(0, b"\x89PNG\r\n\x1a\n") {
        Some("a PNG picture")
    } else if at(0, b"GIF87a") || at(0, b"GIF89a") {
        Some("a GIF picture")
    } else if at(0, b"RIFF") && at(8, b"WEBP") {
        Some("a WebP picture")
    } else if at(0, b"II*\0") || at(0, b"MM\0*") {
        Some("a TIFF picture")
    // Two letters could start anything, so the length after them has to be the file's.
    } else if at(0, b"BM") && bmp_len == Some(file_len) {
        Some("a BMP picture")
    // A pack header, as DVDs and .mpg files start with, or a video sequence header.
    } else if at(0, &[0, 0, 1, 0xBA]) || at(0, &[0, 0, 1, 0xB3]) {
        Some("an MPEG video")
    } else if [0, TS_PACKET, 2 * TS_PACKET]
        .iter()
        .all(|&at| head.get(at) == Some(&0x47))
    {
        Some("an MPEG transport stream, as video uses")
    } else if at(0, b"RIFF") && at(8, b"AVI ") {
        Some("an AVI video")
    } else {
        None
    }
}

/// The box format of MP4 and M4A (ISO/IEC 14496-12), which pictures and videos use too. A video
/// track makes a file a video, even if it has sound as well.
fn iso_media(file: &mut File, head: &[u8]) -> io::Result<Option<&'static str>> {
    match head.get(8..12) {
        Some(b"avif" | b"avis") => return Ok(Some("an AVIF picture")),
        Some(b"heic" | b"heix" | b"mif1" | b"msf1") => return Ok(Some("a HEIF picture")),
        _ => {}
    }
    let Some((moov, _)) = read_moov(file)? else {
        return Ok(None);
    };
    let tracks = tracks(&moov);
    let video = tracks
        .iter()
        .any(|(handler, format)| handler == b"vide" && !STILL_FORMATS.contains(format));
    Ok(if video {
        Some("a video")
    } else if !tracks.is_empty() && tracks.iter().all(|(handler, _)| handler != b"soun") {
        Some("an MP4 with no sound track")
    } else {
        None
    })
}

/// Each track's handler, like `soun` or `vide`, and the format of its first sample entry, for the
/// tracks that can be read.
fn tracks(moov: &[u8]) -> Vec<([u8; 4], [u8; 4])> {
    let inside = |atom: &Atom| children(moov, atom.body, atom.end).unwrap_or_default();
    let find = |atoms: Vec<Atom>, kind: &[u8; 4]| atoms.into_iter().find(|a| &a.kind == kind);
    let track = |trak: &Atom| {
        let mdia = find(inside(trak), b"mdia")?;
        let handler = find(inside(&mdia), b"hdlr")?;
        let handler: [u8; 4] = moov
            .get(handler.body + 8..handler.body + 12)?
            .try_into()
            .ok()?;
        // A track with no sample table still says what it is.
        let format = find(inside(&mdia), b"minf")
            .and_then(|minf| find(inside(&minf), b"stbl"))
            .and_then(|stbl| find(inside(&stbl), b"stsd"))
            // Version and flags, the entry count, then the first entry's size and its format.
            .and_then(|stsd| moov.get(stsd.body + 12..stsd.body + 16)?.try_into().ok())
            .unwrap_or([0; 4]);
        Some((handler, format))
    };
    let Some(top) = children(moov, 0, moov.len()) else {
        return Vec::new();
    };
    top.first()
        .map(inside)
        .unwrap_or_default()
        .iter()
        .filter(|atom| &atom.kind == b"trak")
        .filter_map(track)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    /// Tests run side by side, and some use the same names.
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn judged(name: &str, data: &[u8]) -> Option<&'static str> {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "draudio-content-{}-{number}-{name}",
            std::process::id()
        ));
        fs::write(&path, data).unwrap();
        let _temp = Temp(path.clone());
        not_audio(&path).unwrap()
    }

    fn atom(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
        let len = 8 + parts.iter().map(|part| part.len()).sum::<usize>();
        let mut out = (len as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        for part in parts {
            out.extend_from_slice(part);
        }
        out
    }

    fn track(handler: &[u8; 4], format: &[u8; 4]) -> Vec<u8> {
        let hdlr = atom(b"hdlr", &[&[0; 8], handler, &[0; 13]]);
        let entry = [&36u32.to_be_bytes()[..], format, &[0; 28]].concat();
        let stsd = atom(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 1], &entry]);
        let stbl = atom(b"stbl", &[&stsd]);
        let minf = atom(b"minf", &[&stbl]);
        let mdia = atom(b"mdia", &[&hdlr, &minf]);
        atom(b"trak", &[&mdia])
    }

    fn mp4(brand: &[u8; 4], tracks: &[Vec<u8>]) -> Vec<u8> {
        let ftyp = atom(b"ftyp", &[brand, &[0; 4]]);
        let parts: Vec<&[u8]> = tracks.iter().map(Vec::as_slice).collect();
        let moov = atom(b"moov", &parts);
        let mdat = atom(b"mdat", &[&[0; 64]]);
        [ftyp, moov, mdat].concat()
    }

    #[test]
    fn audio_is_audio() {
        let mut mp3 = b"ID3\x04\0\0\0\0\0\x0a".to_vec();
        mp3.extend([0; 10]);
        mp3.extend([0xFF, 0xFB, 0x90, 0x64]);
        mp3.extend([0; 400]);
        assert_eq!(judged("tagged.mp3", &mp3), None);
        assert_eq!(
            judged(
                "bare.mp3",
                &[[0xFF, 0xFB, 0x90, 0x64].as_slice(), &[0; 400]].concat()
            ),
            None
        );
        assert_eq!(
            judged("a.flac", &[b"fLaC".as_slice(), &[0; 100]].concat()),
            None
        );
        assert_eq!(
            judged(
                "a.wav",
                &[b"RIFF\0\0\0\0WAVEfmt ".as_slice(), &[0; 100]].concat()
            ),
            None
        );
        assert_eq!(
            judged("a.ogg", &[b"OggS".as_slice(), &[0; 100]].concat()),
            None
        );
        assert_eq!(judged("short.mp3", b"\xFF"), None);
        assert_eq!(judged("empty.mp3", b""), None);
    }

    #[test]
    fn pictures_and_videos_by_their_first_bytes() {
        // The first bytes of a DVD's jacket picture, an MPEG-2 still named .MP2.
        let dvd = [
            &[0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 1, 0x89, 0xC3, 0xF8][..],
            &[0; 400],
        ]
        .concat();
        assert_eq!(judged("J00___6L.MP2", &dvd), Some("an MPEG video"));
        assert_eq!(
            judged("v.mp3", &[&[0, 0, 1, 0xB3][..], &[0; 100]].concat()),
            Some("an MPEG video")
        );
        assert_eq!(
            judged(
                "a.flac",
                &[&[0xFF, 0xD8, 0xFF, 0xE0][..], &[0; 100]].concat()
            ),
            Some("a JPEG picture")
        );
        assert_eq!(
            judged("a.mp3", &[&b"\x89PNG\r\n\x1a\n"[..], &[0; 100]].concat()),
            Some("a PNG picture")
        );
        assert_eq!(
            judged("a.ogg", b"GIF89a and the rest"),
            Some("a GIF picture")
        );
        assert_eq!(
            judged("a.wav", b"RIFF\0\0\0\0WEBPVP8 "),
            Some("a WebP picture")
        );
        assert_eq!(
            judged("b.wav", b"RIFF\0\0\0\0AVI LIST"),
            Some("an AVI video")
        );
        assert_eq!(judged("a.aiff", b"MM\0*\0\0\0\x08"), Some("a TIFF picture"));
        let mut ts = vec![0; 3 * TS_PACKET];
        for packet in 0..3 {
            ts[packet * TS_PACKET] = 0x47;
        }
        assert_eq!(
            judged("a.mp2", &ts),
            Some("an MPEG transport stream, as video uses")
        );
        ts[TS_PACKET] = 0;
        assert_eq!(judged("b.mp2", &ts), None);
    }

    #[test]
    fn a_bmp_needs_its_own_length() {
        let mut bmp = b"BM".to_vec();
        bmp.extend(64u32.to_le_bytes());
        bmp.resize(64, 0);
        assert_eq!(judged("a.wv", &bmp), Some("a BMP picture"));
        bmp.push(0);
        assert_eq!(judged("b.wv", &bmp), None);
    }

    #[test]
    fn mp4s_by_their_tracks() {
        let sound = track(b"soun", b"mp4a");
        let alac = track(b"soun", b"alac");
        let video = track(b"vide", b"avc1");
        let chapters = track(b"vide", b"jpeg");
        let text = track(b"text", b"text");
        assert_eq!(judged("a.m4a", &mp4(b"M4A ", &[alac])), None);
        assert_eq!(
            judged(
                "b.m4a",
                &mp4(b"M4A ", &[sound.clone(), chapters, text.clone()])
            ),
            None
        );
        // Like a music video: sound, and a picture that moves.
        assert_eq!(
            judged("a.mp4", &mp4(b"mp42", &[video.clone(), sound])),
            Some("a video")
        );
        assert_eq!(judged("b.mp4", &mp4(b"isom", &[video])), Some("a video"));
        assert_eq!(
            judged("c.mp4", &mp4(b"isom", &[text])),
            Some("an MP4 with no sound track")
        );
        assert_eq!(judged("a.heic", &mp4(b"heic", &[])), Some("a HEIF picture"));
        assert_eq!(judged("b.m4a", &mp4(b"avif", &[])), Some("an AVIF picture"));
    }

    #[test]
    fn a_damaged_mp4_is_left_to_the_health_check() {
        // No tracks to go on, or no moov at all: there's no sure sign it isn't audio.
        assert_eq!(judged("a.m4a", &mp4(b"M4A ", &[])), None);
        let ftyp = atom(b"ftyp", &[b"M4A ", &[0; 4]]);
        assert_eq!(
            judged(
                "b.m4a",
                &[ftyp.clone(), atom(b"mdat", &[&[0; 64]])].concat()
            ),
            None
        );
        let cut = mp4(b"M4A ", &[track(b"soun", b"alac")]);
        assert_eq!(judged("c.m4a", &cut[..cut.len() - 80]), None);
    }
}
