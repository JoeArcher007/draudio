//! Pictures in the terminal (`docs/SPEC.md` §7): Sixel, the kitty graphics protocol, or coloured
//! half blocks where neither can be drawn. Which one a terminal takes is asked of it once, before
//! the screen starts, because the answers come back as input that nothing else should read.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use draudio::sound::graph::Picture;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// The kitty graphics protocol: kitty, Ghostty, WezTerm, Konsole.
    Kitty,
    /// foot, xterm, WezTerm, mlterm, Konsole, Windows Terminal, and tmux built with it.
    Sixel,
    /// Two coloured squares a cell, which any terminal with true colour can show.
    Blocks,
}

impl Protocol {
    fn named(name: &str) -> Option<Protocol> {
        match name.trim().to_ascii_lowercase().as_str() {
            "kitty" => Some(Protocol::Kitty),
            "sixel" => Some(Protocol::Sixel),
            "blocks" => Some(Protocol::Blocks),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Protocol::Kitty => "kitty",
            Protocol::Sixel => "sixel",
            Protocol::Blocks => "blocks",
        }
    }
}

/// What the terminal can draw, and how big its cells are in pixels if it said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Graphics {
    pub protocol: Protocol,
    /// Width and height. The window's size says this too, and it's asked again before each
    /// picture, since a font can be made bigger while the TUI runs; this is for terminals that
    /// don't give the window's size in pixels.
    pub cell: Option<(u16, u16)>,
}

/// A 1x1 picture that kitty's protocol answers `OK` to, without showing it.
const KITTY_QUERY: &str = "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\";
/// The size of a cell in pixels.
const CELL_QUERY: &str = "\x1b[16t";
/// Primary device attributes. Every terminal answers this, so it comes last: once its answer is
/// in, so is any other.
const ATTRIBUTES_QUERY: &str = "\x1b[c";
/// Longer than any terminal on the same machine takes, and short enough not to be noticed.
const PATIENCE: Duration = Duration::from_millis(800);

impl Graphics {
    /// Asks the terminal what it can draw. `DRAUDIO_GRAPHICS`, set to `sixel`, `kitty` or
    /// `blocks`, says instead, for a terminal that answers wrongly.
    pub fn detect() -> Graphics {
        let mut found = understand(&ask());
        if let Some(chosen) = std::env::var("DRAUDIO_GRAPHICS")
            .ok()
            .as_deref()
            .and_then(Protocol::named)
        {
            found.protocol = chosen;
        }
        found
    }

    /// Blocks only, for tests and for anywhere that can't be asked.
    pub fn blocks() -> Graphics {
        Graphics {
            protocol: Protocol::Blocks,
            cell: None,
        }
    }
}

/// Sends the questions and gathers the answers, until the device attributes come back or it's
/// clear they won't. The terminal is opened again without blocking, so that nothing is left
/// waiting to read keys meant for the screen.
fn ask() -> Vec<u8> {
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open("/dev/tty");
    let Ok(mut tty) = tty else {
        return Vec::new();
    };
    let questions = format!("{KITTY_QUERY}{CELL_QUERY}{ATTRIBUTES_QUERY}");
    if tty
        .write_all(questions.as_bytes())
        .and_then(|()| tty.flush())
        .is_err()
    {
        return Vec::new();
    }
    let deadline = Instant::now() + PATIENCE;
    let mut answer = Vec::new();
    let mut buffer = [0u8; 512];
    while attributes(&answer).is_none() && Instant::now() < deadline {
        match tty.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => answer.extend_from_slice(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(4));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    answer
}

/// What the answers say. kitty's protocol is preferred where both are there, because it sends a
/// PNG, which is smaller, and its pictures can be taken away without redrawing the screen.
fn understand(answer: &[u8]) -> Graphics {
    let kitty = find(answer, b"\x1b_Gi=31;OK").is_some();
    let sixel = attributes(answer).is_some_and(|attributes| attributes.contains(&4));
    let protocol = if kitty {
        Protocol::Kitty
    } else if sixel {
        Protocol::Sixel
    } else {
        Protocol::Blocks
    };
    Graphics {
        protocol,
        cell: cell_size(answer),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The numbers in the first answer that starts with `start` and ends with `end`, like the device
/// attributes in `ESC [ ? 62 ; 4 ; 22 c`.
fn numbers_between(answer: &[u8], start: &[u8], end: u8) -> Option<Vec<u32>> {
    let from = find(answer, start)? + start.len();
    let rest = &answer[from..];
    let length = rest
        .iter()
        .position(|&byte| !(byte.is_ascii_digit() || byte == b';'))?;
    (rest[length] == end).then(|| {
        String::from_utf8_lossy(&rest[..length])
            .split(';')
            .filter_map(|number| number.parse().ok())
            .collect()
    })
}

/// The device attributes, once they've come back. 4 among them means Sixel.
fn attributes(answer: &[u8]) -> Option<Vec<u32>> {
    numbers_between(answer, b"\x1b[?", b'c')
}

/// A cell's width and height in pixels, from `ESC [ 6 ; height ; width t`.
fn cell_size(answer: &[u8]) -> Option<(u16, u16)> {
    let numbers = numbers_between(answer, b"\x1b[6;", b't')?;
    match numbers[..] {
        [height, width] if height > 0 && width > 0 => {
            Some((u16::try_from(width).ok()?, u16::try_from(height).ok()?))
        }
        _ => None,
    }
}

/// A picture as Sixel, starting where the cursor is. Its colours are already a palette of no more
/// than 256, so it goes across as it is, except that Sixel gives red, green and blue in hundredths.
/// Six rows at a time are sent once for each colour in them, and runs of the same thing are sent
/// as a count.
pub fn sixel(picture: &Picture) -> Vec<u8> {
    let size = picture.size();
    let (width, height) = (size.width, size.height);
    let (indexed, palette) = picture.indexed();
    let colours = palette.len() / 3;
    // Aspect 1:1 in both the old way and the raster attributes, and pixels left alone stay as
    // they were, though every one is drawn.
    let mut out = format!("\x1bP9;1q\"1;1;{width};{height}").into_bytes();
    for (number, rgb) in palette.chunks(3).enumerate() {
        let hundredths = |value: u8| (u32::from(value) * 100 + 127) / 255;
        let (r, g, b) = (hundredths(rgb[0]), hundredths(rgb[1]), hundredths(rgb[2]));
        out.extend_from_slice(format!("#{number};2;{r};{g};{b}").as_bytes());
    }
    let mut bits = vec![0u8; colours * width];
    let mut seen = vec![false; colours];
    let mut in_band = Vec::with_capacity(colours);
    for band in (0..height).step_by(6) {
        for row in 0..(height - band).min(6) {
            let line = &indexed[(band + row) * width..(band + row + 1) * width];
            for (x, &colour) in line.iter().enumerate() {
                let colour = usize::from(colour);
                if !seen[colour] {
                    seen[colour] = true;
                    in_band.push(colour);
                }
                bits[colour * width + x] |= 1 << row;
            }
        }
        for (place, &colour) in in_band.iter().enumerate() {
            if place > 0 {
                // Back to the start of the same six rows.
                out.push(b'$');
            }
            out.extend_from_slice(format!("#{colour}").as_bytes());
            let line = &mut bits[colour * width..(colour + 1) * width];
            let end = line
                .iter()
                .rposition(|&set| set != 0)
                .map_or(0, |last| last + 1);
            run_length(&line[..end], &mut out);
            line.fill(0);
            seen[colour] = false;
        }
        in_band.clear();
        // On to the next six rows, except after the last, which would move the cursor past them.
        if band + 6 < height {
            out.push(b'-');
        }
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

/// One colour's six rows: each column as a character, from `?` for none of them to `~` for all.
fn run_length(line: &[u8], out: &mut Vec<u8>) {
    let mut at = 0;
    while at < line.len() {
        let bits = line[at];
        let run = line[at..]
            .iter()
            .take_while(|&&other| other == bits)
            .count();
        let character = 63 + bits;
        if run > 3 {
            out.extend_from_slice(format!("!{run}").as_bytes());
            out.push(character);
        } else {
            out.extend(std::iter::repeat_n(character, run));
        }
        at += run;
    }
}

/// How much of a picture each message of kitty's protocol may carry.
const KITTY_CHUNK: usize = 4096;

/// A PNG through kitty's protocol, filling `columns` by `rows` cells from where the cursor is,
/// without moving it.
pub fn kitty(png: &[u8], columns: u16, rows: u16) -> Vec<u8> {
    let data = base64(png);
    let chunks: Vec<&[u8]> = data.chunks(KITTY_CHUNK).collect();
    let mut out = Vec::with_capacity(data.len() + chunks.len() * 40);
    for (place, chunk) in chunks.iter().enumerate() {
        let more = u8::from(place + 1 < chunks.len());
        let keys = if place == 0 {
            format!("a=T,f=100,q=2,C=1,c={columns},r={rows},m={more}")
        } else {
            format!("q=2,m={more}")
        };
        out.extend_from_slice(format!("\x1b_G{keys};").as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// Takes away every picture kitty's protocol has put up. Text doesn't cover them, so they have
/// to be.
pub const KITTY_CLEAR: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";

fn base64(bytes: &[u8]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let value = group.iter().enumerate().fold(0u32, |value, (at, &byte)| {
            value | u32::from(byte) << (16 - 8 * at)
        });
        for at in 0..4 {
            if at <= group.len() {
                out.push(ALPHABET[(value >> (18 - 6 * at) & 63) as usize]);
            } else {
                out.push(b'=');
            }
        }
    }
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use draudio::health::{Depth, Examined, Problem};
    use draudio::sound::Listener;
    use draudio::sound::graph::Size;

    /// Half a second of a tone, with the file saying there should be a second, so that a graph of
    /// it has every kind of colour a graph has: levels, stripes for what's missing, and ink.
    pub fn tone() -> Examined {
        let audio: Vec<f32> = (0..22050).map(|at| (at as f32 * 0.3).sin() * 0.5).collect();
        let mut listener = Listener::new(44100, 1);
        listener.hear(&audio);
        Examined {
            health: (vec![Problem::EndsEarly { seconds: 0.5 }], Depth::Decoded),
            sound: Some(listener.finish()),
            audio: draudio::sound::graph::Audio::all(audio),
            lossless: true,
        }
    }

    #[test]
    fn answers_from_real_terminals_are_understood() {
        // foot 1.27: no kitty protocol, Sixel among its attributes, and its cell size.
        let foot = b"\x1b[6;20;10t\x1b[?62;4;22;28c";
        assert_eq!(
            understand(foot),
            Graphics {
                protocol: Protocol::Sixel,
                cell: Some((10, 20)),
            }
        );
        // Ghostty answers kitty's query, and has no Sixel.
        let ghostty = b"\x1b_Gi=31;OK\x1b\\\x1b[6;17;8t\x1b[?62;22c";
        assert_eq!(understand(ghostty).protocol, Protocol::Kitty);
        assert_eq!(understand(ghostty).cell, Some((8, 17)));
        // tmux without Sixel, and a terminal that answers nothing at all.
        assert_eq!(understand(b"\x1b[?1;2c").protocol, Protocol::Blocks);
        assert_eq!(understand(b""), Graphics::blocks());
        // Half an answer isn't one.
        assert_eq!(attributes(b"\x1b[?62;4"), None);
        assert_eq!(cell_size(b"\x1b[6;0;0t"), None);
    }

    #[test]
    fn a_protocol_can_be_named() {
        assert_eq!(Protocol::named(" Sixel "), Some(Protocol::Sixel));
        assert_eq!(Protocol::named("kitty"), Some(Protocol::Kitty));
        assert_eq!(Protocol::named("blocks"), Some(Protocol::Blocks));
        assert_eq!(Protocol::named("iterm"), None);
    }

    #[test]
    fn base64_is_the_standard_one() {
        assert_eq!(base64(b""), b"");
        assert_eq!(base64(b"f"), b"Zg==");
        assert_eq!(base64(b"fo"), b"Zm8=");
        assert_eq!(base64(b"foo"), b"Zm9v");
        assert_eq!(base64(b"foobar"), b"Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe, 0x00]), b"//4A");
    }

    #[test]
    fn kitty_pictures_go_in_chunks_that_add_up_to_the_png() {
        let png: Vec<u8> = (0..10_000u32).map(|n| (n * 7 % 251) as u8).collect();
        let out = kitty(&png, 80, 24);
        let text = String::from_utf8(out).unwrap();
        let messages: Vec<&str> = text
            .split("\x1b\\")
            .filter(|part| !part.is_empty())
            .collect();
        assert!(messages[0].starts_with("\x1b_Ga=T,f=100,q=2,C=1,c=80,r=24,m=1;"));
        let mut data = String::new();
        for (place, message) in messages.iter().enumerate() {
            let (keys, chunk) = message
                .trim_start_matches("\x1b_G")
                .split_once(';')
                .unwrap();
            let last = place + 1 == messages.len();
            assert!(keys.ends_with(if last { "m=0" } else { "m=1" }), "{keys}");
            assert!(chunk.len() <= KITTY_CHUNK);
            data.push_str(chunk);
        }
        assert_eq!(data.as_bytes(), base64(&png));
    }

    /// Reads Sixel back into pixels, as a terminal would, in hundredths for each colour.
    fn read_sixel(data: &[u8]) -> (usize, usize, Vec<[u32; 3]>) {
        let text = std::str::from_utf8(data).unwrap();
        let body = text
            .strip_prefix("\x1bP9;1q")
            .unwrap()
            .strip_suffix("\x1b\\")
            .unwrap();
        let mut chars = body.chars().peekable();
        let number = |chars: &mut std::iter::Peekable<std::str::Chars>| {
            let mut value = 0usize;
            while let Some(digit) = chars.peek().and_then(|c| c.to_digit(10)) {
                value = value * 10 + digit as usize;
                chars.next();
            }
            value
        };
        assert_eq!(chars.next(), Some('"'));
        let attributes: Vec<usize> = (0..4)
            .map(|_| {
                let value = number(&mut chars);
                if chars.peek() == Some(&';') {
                    chars.next();
                }
                value
            })
            .collect();
        let (width, height) = (attributes[2], attributes[3]);
        let mut palette = std::collections::HashMap::new();
        let mut pixels = vec![[999; 3]; width * height];
        let (mut x, mut band, mut colour) = (0, 0, 0);
        while let Some(c) = chars.next() {
            match c {
                '#' => {
                    colour = number(&mut chars);
                    if chars.peek() == Some(&';') {
                        let mut values = Vec::new();
                        for _ in 0..4 {
                            chars.next();
                            values.push(number(&mut chars) as u32);
                        }
                        assert_eq!(values[0], 2, "colours are given as RGB");
                        palette.insert(colour, [values[1], values[2], values[3]]);
                    }
                }
                '$' => x = 0,
                '-' => {
                    x = 0;
                    band += 6;
                }
                '!' => {
                    let run = number(&mut chars);
                    let bits = chars.next().unwrap() as u32 - 63;
                    for _ in 0..run {
                        for row in 0..6 {
                            if bits & 1 << row != 0 && band + row < height {
                                pixels[(band + row) * width + x] = palette[&colour];
                            }
                        }
                        x += 1;
                    }
                }
                '?'..='~' => {
                    let bits = c as u32 - 63;
                    for row in 0..6 {
                        if bits & 1 << row != 0 && band + row < height {
                            pixels[(band + row) * width + x] = palette[&colour];
                        }
                    }
                    x += 1;
                }
                other => panic!("{other:?} isn't Sixel"),
            }
        }
        (width, height, pixels)
    }

    fn picture(size: Size) -> Picture {
        tone().graph(std::path::Path::new("Tone ♪.flac"), size)
    }

    #[test]
    fn sixel_draws_every_pixel_of_a_graph_as_its_colour() {
        // 245 rows isn't a multiple of six, so the last band is short.
        let picture = picture(Size {
            width: 641,
            height: 245,
        });
        let (width, height, pixels) = read_sixel(&sixel(&picture));
        assert_eq!((width, height), (641, 245));
        let (indexed, palette) = picture.indexed();
        let hundredths = |value: u8| (u32::from(value) * 100 + 127) / 255;
        for (at, &colour) in indexed.iter().enumerate() {
            let rgb = &palette[usize::from(colour) * 3..usize::from(colour) * 3 + 3];
            let want = [hundredths(rgb[0]), hundredths(rgb[1]), hundredths(rgb[2])];
            assert_eq!(
                pixels[at],
                want,
                "pixel {} across, {} down",
                at % width,
                at / width
            );
        }
    }

    #[test]
    fn sixel_never_moves_past_the_picture_or_sends_empty_ends() {
        let picture = picture(Size {
            width: 700,
            height: 300,
        });
        let out = sixel(&picture);
        // Fifty bands of six rows, with a line break between each and none after the last.
        assert_eq!(out.iter().filter(|&&byte| byte == b'-').count(), 49);
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.contains("?$") && !text.contains("?-"),
            "empty columns at the end of a line are left off"
        );
    }
}
