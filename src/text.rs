//! Text on its way to a person.

use std::fmt::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// `path` as text. A name needn't be text at all, and bytes that aren't show as `\xE9`, which is
/// what's really there, rather than the same box for all of them.
pub fn shown(path: &Path) -> String {
    let mut text = String::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        text.push_str(chunk.valid());
        for byte in chunk.invalid() {
            let _ = write!(text, "\\x{byte:02X}");
        }
    }
    text
}

/// `text` with any replacement character spelled out. Decoding left it there in place of bytes that
/// weren't text, and it would only ever show as a box.
pub fn without_boxes(text: &str) -> String {
    text.replace(char::REPLACEMENT_CHARACTER, "\\u{fffd}")
}

/// True for what shouldn't reach a terminal as it stands: controls, which can clear a screen or
/// start a new line, what can turn the rest of a line around so that it reads as something else,
/// and the replacement character, which is only ever a box.
fn is_a_command(c: char) -> bool {
    c.is_control()
        || c == char::REPLACEMENT_CHARACTER
        || matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `text` as it's safe to print. A file's name can hold anything but a slash, and all of that would
/// otherwise reach the terminal as it stands. Those characters show as escapes, like `\u{1b}`.
pub fn printable(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if is_a_command(c) {
            shown.extend(c.escape_unicode());
        } else {
            shown.push(c);
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_script_prints_as_it_is() {
        for text in [
            "Motörhead",
            "残酷な天使",
            "Катюша",
            "قارئة",
            "😀 👨‍👩‍👧‍👦",
            "a\u{301}",
            "$(id) `x` \\ %d",
        ] {
            assert_eq!(printable(text), text);
        }
    }

    #[test]
    fn a_name_cant_reach_the_terminal_as_a_command() {
        assert_eq!(printable("a\u{1b}[2Jb"), "a\\u{1b}[2Jb");
        assert_eq!(printable("new\nline"), "new\\u{a}line");
        assert_eq!(printable("bell\u{7}"), "bell\\u{7}");
        assert_eq!(printable("c1\u{9b}"), "c1\\u{9b}");
        assert_eq!(printable("rtl\u{202e}"), "rtl\\u{202e}");
    }

    #[test]
    fn bytes_that_arent_text_show_as_what_they_are() {
        use std::ffi::OsStr;
        let shown = |bytes: &[u8]| shown(Path::new(OsStr::from_bytes(bytes)));
        assert_eq!(shown(b"caf\xe9.flac"), "caf\\xE9.flac");
        assert_eq!(shown(b"\xff\xfe"), "\\xFF\\xFE");
        assert_eq!(shown(b"\xed\xa0\x80"), "\\xED\\xA0\\x80");
        assert_eq!(shown("日本語.flac".as_bytes()), "日本語.flac");
    }

    #[test]
    fn a_replacement_character_can_be_spelled_out() {
        assert_eq!(without_boxes("a\u{fffd}b"), "a\\u{fffd}b");
    }

    #[test]
    fn a_replacement_character_never_prints() {
        assert_eq!(printable("a\u{fffd}b"), "a\\u{fffd}b");
    }

    #[test]
    fn nothing_that_can_be_acted_on_gets_through() {
        for c in (0..=0x10ffff)
            .filter_map(char::from_u32)
            .filter(|&c| is_a_command(c))
        {
            let shown = printable(&c.to_string());
            assert!(shown.starts_with("\\u{"), "{shown}");
            assert!(!shown.chars().any(is_a_command));
        }
    }
}
