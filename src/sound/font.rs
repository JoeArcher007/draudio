//! Bitmap fonts for labelling graphs, so that drawing one needs no font on the system. Labels use a
//! small font of 7 rows of 5 pixels, with lower case drawn as upper case. Titles are names, which can
//! be in any script, so they use GNU Unifont, exactly as its makers publish it (`assets/unifont`).
//! Unifont draws a box for anything it has nothing to show for, and no box may reach a title, so
//! those are taken out as it's read in.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::OnceLock;

use flate2::read::GzDecoder;
use unicode_bidi::BidiInfo;
use unicode_normalization::UnicodeNormalization;

/// GNU Unifont, as a line of `code:rows in hex` for each character.
const UNIFONT: &[u8] = include_bytes!("../../assets/unifont/unifont_all-18.0.01.hex.gz");
/// How far back from the next letter each combining mark sits, as `code:-pixels`. It's 0 for
/// right-to-left scripts, where the next letter starts on the far side of the last one.
const MARKS: &str = include_str!("../../assets/unifont/unifont-combining-18.0.01.txt");

pub const WIDTH: usize = 5;
pub const HEIGHT: usize = 7;

const UNKNOWN: [u8; HEIGHT] = [0x0e, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04];

/// The rows of `c`, with the leftmost pixel in the fifth bit. Anything not here shows as `?`.
pub fn glyph(c: char) -> [u8; HEIGHT] {
    match c.to_ascii_uppercase() {
        ' ' => [0x00; HEIGHT],
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
        '3' => [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1c, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1c],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0a],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x11, 0x0a, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0c],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x0c, 0x04, 0x08],
        ':' => [0x00, 0x0c, 0x0c, 0x00, 0x0c, 0x0c, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1f, 0x04, 0x04, 0x00],
        '/' => [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '[' => [0x0e, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0e],
        ']' => [0x0e, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0e],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '\'' => [0x0c, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '&' => [0x0c, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0d],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1f],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '#' => [0x0a, 0x0a, 0x1f, 0x0a, 0x1f, 0x0a, 0x0a],
        '=' => [0x00, 0x00, 0x1f, 0x00, 0x1f, 0x00, 0x00],
        _ => UNKNOWN,
    }
}

/// A character of Unifont: 16 rows, 8 or 16 pixels wide, with the leftmost pixel in the top bit.
#[derive(Debug, PartialEq, Eq)]
pub struct Glyph {
    wide: bool,
    rows: [u16; 16],
}

impl Glyph {
    fn parse(hex: &str) -> Option<Glyph> {
        let digits = match hex.len() {
            32 => 2,
            64 => 4,
            _ => return None,
        };
        let mut rows = [0; 16];
        for (row, value) in rows.iter_mut().enumerate() {
            let text = hex.get(row * digits..(row + 1) * digits)?;
            *value = u16::from_str_radix(text, 16).ok()? << (16 - 4 * digits);
        }
        Some(Glyph {
            wide: digits == 4,
            rows,
        })
    }

    pub fn width(&self) -> usize {
        if self.wide { 16 } else { 8 }
    }

    pub fn is_set(&self, x: usize, y: usize) -> bool {
        self.rows[y] & (0x8000 >> x) != 0
    }

    /// A dashed box around a label, which is how Unifont shows what has no look of its own, like
    /// joiners and fillers. The letters of flags are drawn this way as well.
    fn is_dashed(&self) -> bool {
        self.rows[0] == 0xaaaa && self.rows[1] == 0x0001 && self.rows[15] == 0x5555
    }

    /// A frame around a character's code, which is how Unifont shows one that isn't assigned. ⬛
    /// and 🏧 happen to have the same outline, and they're real.
    fn is_code_in_a_box(&self, code: u32) -> bool {
        let frame = self.rows[1];
        matches!(frame, 0x7ffe | 0xffff)
            && [self.rows[7], self.rows[8], self.rows[14]] == [frame; 3]
            && [self.rows[0], self.rows[15]] == [0; 2]
            && !matches!(code, 0x2b1b | 0x1f3e7)
    }
}

/// True for the 66 code points that are never characters. Unifont fills those in solid.
fn is_noncharacter(code: u32) -> bool {
    code & 0xfffe == 0xfffe || (0xfdd0..=0xfdef).contains(&code)
}

struct Font {
    glyphs: HashMap<u32, Glyph>,
    /// What has nothing to show.
    blank: HashSet<u32>,
    /// How far back from the next letter each mark sits, in pixels, or 0 to sit right on the last.
    marks: HashMap<u32, usize>,
}

impl Font {
    fn load() -> Font {
        let mut text = String::new();
        let _ = GzDecoder::new(UNIFONT).read_to_string(&mut text);
        let mut font = Font {
            glyphs: HashMap::new(),
            blank: HashSet::new(),
            marks: HashMap::new(),
        };
        for line in text.lines() {
            let Some((code, hex)) = line.split_once(':') else {
                continue;
            };
            let (Ok(code), Some(glyph)) = (u32::from_str_radix(code, 16), Glyph::parse(hex)) else {
                continue;
            };
            if glyph.is_dashed() {
                font.blank.insert(code);
            } else if !glyph.is_code_in_a_box(code)
                && !is_noncharacter(code)
                && code != char::REPLACEMENT_CHARACTER as u32
            {
                font.glyphs.insert(code, glyph);
            }
        }
        for line in MARKS.lines() {
            if let Some((code, back)) = line.split_once(':')
                && let Ok(code) = u32::from_str_radix(code, 16)
                && let Ok(back) = back.trim().parse::<i32>()
                && back <= 0
            {
                font.marks.insert(code, back.unsigned_abs() as usize);
            }
        }
        font
    }
}

/// Reading it in takes a moment, so it's only done once, and only if a graph gets drawn.
fn font() -> &'static Font {
    static FONT: OnceLock<Font> = OnceLock::new();
    FONT.get_or_init(Font::load)
}

/// One place along a title: a character, and any marks that sit on it.
#[derive(Debug, PartialEq, Eq)]
pub struct Place {
    pub letter: char,
    pub marks: Vec<char>,
}

/// True for what shows nothing of its own: controls, joiners, selectors, the swatches that set an
/// emoji's skin tone, the tags in some flags, and the box a keycap emoji puts around its digit.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{20de}' | '\u{20e3}' | '\u{1f3fb}'..='\u{1f3ff}' | '\u{e0000}'..='\u{e0fff}')
        || font().blank.contains(&(c as u32))
}

fn places(text: &str) -> Vec<Place> {
    let marks = &font().marks;
    let mut places: Vec<Place> = Vec::new();
    for c in text.chars().filter(|&c| !is_invisible(c)) {
        match places.last_mut() {
            Some(place) if marks.contains_key(&(c as u32)) => place.marks.push(c),
            _ => places.push(Place {
                letter: c,
                marks: Vec::new(),
            }),
        }
    }
    places
}

/// The plain letter of a flag's letter: 🇨🇦 is two of these, and only a color font makes them a flag.
fn flag_letter(c: char) -> Option<char> {
    let letter = (c as u32)
        .checked_sub(0x1f1e6)
        .filter(|&letter| letter < 26)?;
    Some(char::from(b'A' + letter as u8))
}

/// Arabic letters joined up. U+063B to U+063F have no joined forms and would come back as nothing,
/// so the text is shaped around them.
fn shaped(text: &str) -> String {
    let is_unjoined = |c: char| ('\u{63b}'..='\u{63f}').contains(&c);
    let mut shaped = String::with_capacity(text.len());
    for piece in text.split_inclusive(is_unjoined) {
        let letter = piece.chars().last().filter(|&c| is_unjoined(c));
        let joined = &piece[..piece.len() - letter.map_or(0, char::len_utf8)];
        shaped.push_str(&unifont::i18n::preprocess_text(joined));
        shaped.extend(letter);
    }
    shaped
}

/// `title` as it's read on a page, left to right: composed where it can be, with Arabic letters
/// joined up and right-to-left runs turned around. A mark stays with its letter when they turn.
pub fn laid_out(title: &str) -> Vec<Place> {
    let composed: String = title.nfc().map(|c| flag_letter(c).unwrap_or(c)).collect();
    let shaped = shaped(&composed);
    let bidi = BidiInfo::new(&shaped, None);
    let mut line = Vec::new();
    for paragraph in &bidi.paragraphs {
        let (levels, runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
        for run in runs {
            let mut run_places = places(&shaped[run.clone()]);
            if levels[run.start].is_rtl() {
                run_places.reverse();
            }
            line.extend(run_places);
        }
    }
    line
}

/// What to draw for `c`: its glyph, or if no font here has one, its code as text. That says exactly
/// what's there, where a box would only look like a fault.
pub fn drawing(c: char) -> Vec<&'static Glyph> {
    let glyphs = &font().glyphs;
    if let Some(glyph) = glyphs.get(&(c as u32)) {
        return vec![glyph];
    }
    let text = if c == char::REPLACEMENT_CHARACTER {
        "?".to_string()
    } else {
        format!("U+{:04X}", c as u32)
    };
    text.chars()
        .filter_map(|c| glyphs.get(&(c as u32)))
        .collect()
}

/// The glyph of a combining mark, and how far back from the next letter it sits, given how wide
/// the last letter was.
pub fn mark(c: char, last_width: usize) -> Option<(&'static Glyph, usize)> {
    let code = c as u32;
    let back = *font().marks.get(&code)?;
    Some((
        font().glyphs.get(&code)?,
        if back == 0 { last_width } else { back },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letters(title: &str) -> String {
        laid_out(title).iter().map(|place| place.letter).collect()
    }

    fn is_one_glyph(c: char) -> bool {
        drawing(c).len() == 1 && font().glyphs.contains_key(&(c as u32))
    }

    /// What's drawn for `c`, as the plain text it spells out.
    fn spelled(c: char) -> String {
        let of = |letter: char| font().glyphs.get(&(letter as u32));
        drawing(c)
            .into_iter()
            .map(|glyph| {
                "?U+0123456789ABCDEF"
                    .chars()
                    .find(|&letter| of(letter) == Some(glyph))
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn a_title_keeps_its_case_and_its_accents() {
        assert_eq!(letters("Motörhead"), "Motörhead");
        assert_ne!(drawing('a'), drawing('A'));
        assert_ne!(drawing('ö'), drawing('o'));
    }

    #[test]
    fn every_way_of_writing_an_accent_looks_the_same() {
        assert_eq!(laid_out("Cafe\u{301}"), laid_out("Caf\u{e9}"));
    }

    #[test]
    fn every_modern_script_has_its_letters() {
        for c in "日あ한ЯΩשنहกაꦗߊ𞤀".chars() {
            assert!(is_one_glyph(c), "{c}");
        }
    }

    #[test]
    fn emoji_and_symbols_have_their_letters() {
        for c in "😀🎵🫨👍🏧⬛□♫𝄞𝔘🅰𩸽𪜶𨳒".chars() {
            assert!(is_one_glyph(c), "{c}");
        }
    }

    #[test]
    fn right_to_left_text_reads_the_right_way() {
        assert_eq!(letters("אבג"), "גבא");
        assert_eq!(letters("abc אב"), "abc בא");
    }

    #[test]
    fn a_mark_stays_on_its_letter_when_text_turns_around() {
        let line = laid_out("א\u{5b0}ב");
        assert_eq!(line[0].letter, 'ב');
        assert_eq!(line[1].letter, 'א');
        assert_eq!(line[1].marks, ['\u{5b0}']);
    }

    #[test]
    fn a_mark_sits_back_on_the_letter_before_it() {
        let (glyph, back) = mark('\u{301}', 16).unwrap();
        assert_eq!((glyph.width(), back), (8, 8));
        assert_eq!(laid_out("x\u{301}\u{302}")[0].marks.len(), 1 + 1);
        // Hebrew points go by the letter they're on, however wide.
        assert_eq!(mark('\u{5b0}', 8).unwrap().1, 8);
        assert_eq!(mark('\u{5b0}', 16).unwrap().1, 16);
    }

    #[test]
    fn arabic_letters_are_joined_up() {
        // Beh then alef: an initial beh and a final alef, drawn right to left.
        assert_eq!(letters("با"), "\u{fe8e}\u{fe91}");
    }

    #[test]
    fn arabic_letters_with_no_joined_form_stay_in_the_title() {
        for c in '\u{63b}'..='\u{63f}' {
            assert!(letters(&format!("ب{c}ب")).contains(c), "{c}");
        }
    }

    #[test]
    fn what_cant_be_seen_takes_no_room() {
        assert_eq!(letters("a\u{200d}b\u{fe0f}c\u{feff}\td\n\u{1b}"), "abcd");
        assert_eq!(letters("a\u{ad}b\u{34f}c\u{3164}d\u{2028}e"), "abcde");
        assert_eq!(letters("\u{fffc}x"), "x");
    }

    #[test]
    fn emoji_lose_what_only_a_color_font_can_show() {
        assert_eq!(letters("👍🏽"), "👍");
        assert_eq!(
            laid_out("1\u{fe0f}\u{20e3}"),
            [Place {
                letter: '1',
                marks: Vec::new()
            }]
        );
        assert_eq!(letters("👨\u{200d}👩\u{200d}👧"), "👨👩👧");
        assert_eq!(letters("🏴\u{e0067}\u{e0062}\u{e007f}"), "🏴");
    }

    #[test]
    fn a_flag_shows_its_letters() {
        assert_eq!(letters("🇨🇦"), "CA");
    }

    #[test]
    fn a_character_no_font_here_has_shows_as_its_code() {
        assert_eq!(spelled('𠮷'), "U+20BB7");
        assert_eq!(spelled('\u{12000}'), "U+12000");
        assert_eq!(spelled('\u{378}'), "U+0378");
        assert_eq!(spelled('\u{fdd0}'), "U+FDD0");
        assert_eq!(spelled('\u{fffff}'), "U+FFFFF");
        assert_eq!(spelled(char::REPLACEMENT_CHARACTER), "?");
    }

    #[test]
    fn the_font_holds_no_boxes_of_its_own() {
        let glyphs = &font().glyphs;
        assert!(glyphs.len() > 80_000, "{}", glyphs.len());
        for (&code, glyph) in glyphs {
            assert!(!glyph.is_dashed(), "{code:x}");
            assert!(!glyph.is_code_in_a_box(code), "{code:x}");
            assert!(!is_noncharacter(code), "{code:x}");
        }
        assert!(!glyphs.contains_key(&0xfffd) && !glyphs.contains_key(&0xfffc));
        assert_eq!(font().blank.len(), 214);
    }

    #[test]
    fn no_character_can_stop_a_title() {
        let every: Vec<char> = (0..=char::MAX as u32).filter_map(char::from_u32).collect();
        for chars in every.chunks(4096) {
            let text: String = chars.iter().collect();
            for place in laid_out(&text) {
                assert!(!drawing(place.letter).is_empty());
            }
        }
    }

    #[test]
    fn no_arabic_text_can_stop_a_title() {
        let letters: Vec<char> = ('\u{61f}'..='\u{64c}').chain([' ', 'a']).collect();
        for &a in &letters {
            for &b in &letters {
                for &c in &letters {
                    laid_out(&String::from_iter([a, b, c]));
                }
            }
        }
    }

    #[test]
    fn lower_case_is_drawn_as_upper_case() {
        assert_eq!(glyph('k'), glyph('K'));
    }

    #[test]
    fn a_character_with_no_glyph_shows_as_a_question_mark() {
        assert_eq!(glyph('∶'), UNKNOWN);
        assert_eq!(glyph('?'), UNKNOWN);
    }

    #[test]
    fn every_glyph_fits_its_width() {
        for c in (' '..='~').map(glyph) {
            assert!(c.iter().all(|&row| row < 1 << WIDTH));
        }
    }
}
