//! Drawing the TUI. Everything from a file, its name or its tags, went through `printable` or
//! `shown` before it got here, so nothing in it can move the cursor or show as a box.

use std::path::Path;

use draudio::scan::{Kind, Left, Links, kind_of};
use draudio::settings::HardLinks;
use draudio::tags::Change;
use draudio::text::{printable, shown};
use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::app::{Album, App, Focus, Hit, JobKind, Overlay, Row, Stage, Tone, plural};
use super::compared::CompareScreen;
use super::graph_view;
use super::runs::{Run, RunsScreen};
use super::settings_screen::{SettingsScreen, shown_value};
use crate::Said;

/// Width of the tag column in the review pane.
const TAG_WIDTH: usize = 30;

/// A path as the screen can show it. `shown` keeps a name exactly, for records too, so what would
/// steer the terminal, like an escape or a newline, is spelled out here.
pub fn path_text(path: &Path) -> String {
    printable(&shown(path))
}

fn tone(tone: Tone) -> Style {
    match tone {
        Tone::Plain => Style::new(),
        Tone::Quiet => Style::new().fg(Color::DarkGray),
        Tone::Good => Style::new().fg(Color::Green),
        Tone::Busy => Style::new().fg(Color::Cyan),
        Tone::Changes => Style::new().fg(Color::Yellow),
        Tone::Bad => Style::new().fg(Color::Red),
    }
}

fn quiet() -> Style {
    tone(Tone::Quiet)
}

/// Says what a click or the wheel acts on in `area`, over anything said before.
fn clickable(app: &App, area: Rect, hit: Hit) {
    if !area.is_empty() {
        app.clickable.borrow_mut().push((area, hit));
    }
}

/// The first of `count` one-line rows a list `height` rows high shows, with row `cursor` in sight:
/// the place ratatui scrolls to, worked out here so a click finds the row it's on.
fn first_shown(cursor: usize, height: usize) -> usize {
    (cursor + 1).saturating_sub(height.max(1))
}

pub fn draw(frame: &mut Frame, app: &App) {
    app.clickable.borrow_mut().clear();
    if let Overlay::Graph(graph) = &app.overlay {
        graph_view::draw(frame, app, graph);
        return;
    }
    let job = if app.job.is_some() { 2 } else { 0 };
    let [header, main, progress, log, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(6),
        Constraint::Length(job),
        Constraint::Length(8),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    draw_header(frame, app, header);
    let [library, review] =
        Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)]).areas(main);
    clickable(app, library, Hit::Library);
    clickable(app, review, Hit::Review);
    draw_library(frame, app, library);
    draw_review(frame, app, review);
    if job > 0 {
        draw_progress(frame, app, progress);
    }
    draw_log(frame, app, log);
    draw_keys(frame, app, keys);
    match &app.overlay {
        Overlay::None => {}
        Overlay::Help => draw_help(frame, app),
        Overlay::ConfirmSave { albums, files } => draw_confirm(frame, app, *albums, *files),
        Overlay::ConfirmGraphs { albums, files } => {
            draw_confirm_graphs(frame, app, albums.len(), *files)
        }
        Overlay::ConfirmUndo(run) => draw_confirm_undo(frame, app, run),
        Overlay::Settings(screen) => draw_settings(frame, app, screen),
        Overlay::Runs(screen) => draw_runs(frame, app, screen),
        Overlay::Compare(screen) => draw_compare(frame, app, screen),
        Overlay::Graph(_) => {}
    }
}

pub fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let paths: Vec<String> = app.paths.iter().map(|path| path_text(path)).collect();
    let measuring = match &app.env.rsgain {
        Ok(version) => Span::styled(
            format!("{version} · {}", app.env.settings.describe()),
            quiet(),
        ),
        Err(_) => Span::styled("rsgain can't be used: press s", tone(Tone::Bad)),
    };
    let line = Line::from(vec![
        Span::styled(
            " Dr. Audiofile ",
            Style::new().add_modifier(Modifier::BOLD).reversed(),
        ),
        Span::raw(" "),
        Span::raw(paths.join(", ")),
        Span::raw("  "),
        measuring,
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn pane(title: String, focused: bool) -> Block<'static> {
    let style = if focused {
        Style::new().fg(Color::Cyan)
    } else {
        quiet()
    };
    Block::bordered().title(title).border_style(style)
}

fn draw_library(frame: &mut Frame, app: &App, area: Rect) {
    let selected = app.selected_count();
    let mut title = format!(" Library: {} ", plural(app.albums.len(), "album"));
    if selected > 0 {
        title = format!(
            " Library: {selected} of {} selected ",
            plural(app.albums.len(), "album")
        );
    }
    if app.editing_filter || !app.filter.is_empty() {
        let cursor = if app.editing_filter { "_" } else { "" };
        title = format!("{title}· filter: {}{cursor} ", printable(&app.filter));
    }
    let block = pane(title, app.focus == Focus::Library);
    if app.loading {
        let reading = match app.reading {
            Some((done, total)) => format!("Reading tags: {done} of {}", plural(total, "file")),
            None => "Looking for music…".to_string(),
        };
        let text = Paragraph::new(reading).style(quiet()).block(block);
        frame.render_widget(text, area);
        return;
    }
    if app.rows.is_empty() {
        let text = if app.albums.is_empty() {
            "No music found here"
        } else {
            "Nothing matches the filter. Esc clears it"
        };
        frame.render_widget(Paragraph::new(text).style(quiet()).block(block), area);
        return;
    }
    let width = usize::from(area.width.saturating_sub(2));
    let inside = block.inner(area);
    let first = first_shown(app.cursor, usize::from(inside.height));
    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|row| library_row(app, *row, width))
        .collect();
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default()
        .with_selected(Some(app.cursor))
        .with_offset(first);
    frame.render_stateful_widget(list, area, &mut state);
    let shown = app.rows.iter().enumerate().skip(first);
    for ((at, row), y) in shown.zip(inside.top()..inside.bottom()) {
        clickable(app, Rect::new(inside.x, y, inside.width, 1), Hit::Row(at));
        if let Row::Album(_) = row {
            // "  [x] ": the box.
            let check = Rect::new(inside.x + 2, y, 3, 1).intersection(inside);
            clickable(app, check, Hit::Check(at));
        }
    }
}

/// `text` cut to `width` columns, with `…` where it was cut, never inside a character a person sees
/// as one.
pub fn fit(text: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    if text.width() <= width {
        return text.to_string();
    }
    let mut kept = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let wide = grapheme.width();
        if used + wide + 1 > width {
            break;
        }
        kept.push_str(grapheme);
        used += wide;
    }
    if width > 0 {
        kept.push('…');
    }
    kept
}

fn library_row(app: &App, row: Row, width: usize) -> ListItem<'static> {
    match row {
        Row::Artist(index) => {
            let artist = &app.artists[index];
            let marker = if artist.expanded || !app.filter.is_empty() {
                "▾"
            } else {
                "▸"
            };
            let chosen = artist
                .albums
                .iter()
                .filter(|&&a| app.albums[a].selected)
                .count();
            let check = match chosen {
                0 => "",
                n if n == artist.albums.len() => "[x] ",
                _ => "[-] ",
            };
            ListItem::new(Line::from(vec![
                Span::raw(format!("{marker} {check}")),
                Span::styled(
                    artist.name.clone(),
                    Style::new().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  {}", plural(artist.albums.len(), "album")),
                    quiet(),
                ),
            ]))
        }
        Row::Album(index) => {
            let album = &app.albums[index];
            let check = if album.selected { "[x]" } else { "[ ]" };
            use unicode_width::UnicodeWidthStr;
            let (status, how) = app.status(index);
            // What it is goes at the right, where it's always seen, and the name has the rest.
            let size = format!("{} {}", album.files, album.formats);
            let (marks, marked) = match app.marks(index) {
                Some((marks, how)) => (format!("{marks}  "), how),
                None => (String::new(), Tone::Plain),
            };
            let status = fit(&status, width.saturating_sub(size.width() + 10).max(12));
            let marks = fit(
                &marks,
                width.saturating_sub(size.width() + status.width() + 16),
            );
            let right = size.width() + 2 + marks.width() + status.width();
            let room = width.saturating_sub(right + 2 + check.len() + 3);
            // What tells it apart from its namesakes keeps up to half the room.
            let edition = album
                .edition
                .as_ref()
                .map(|edition| format!(" ({edition})"))
                .unwrap_or_default();
            let title = fit(
                &album.title,
                room.saturating_sub(edition.width().min(room / 2)),
            );
            let edition = fit(&edition, room.saturating_sub(title.width()));
            let used = 2 + check.len() + 1 + title.width() + edition.width();
            let gap = width.saturating_sub(used + right).max(2);
            ListItem::new(Line::from(vec![
                Span::raw(format!("  {check} ")),
                Span::raw(title),
                Span::styled(edition, Style::new().fg(Color::Blue)),
                Span::raw(" ".repeat(gap)),
                Span::styled(size, quiet()),
                Span::raw("  "),
                Span::styled(marks, tone(marked)),
                Span::styled(status, tone(how)),
            ]))
        }
    }
}

fn kind_word(change: &Change) -> &'static str {
    match kind_of(change) {
        Kind::Added => "added",
        Kind::Changed => "changed",
        Kind::Reformatted => "reformatted",
        Kind::Tidied => "tidied",
        Kind::Removed => "removed",
        Kind::Upgraded => "upgraded",
        Kind::OldTags => "old tags off",
        Kind::Layout => "laid out",
    }
}

/// A tag's name as files hold it: `REPLAYGAIN_TRACK_GAIN`, `R128_TRACK_GAIN`. Anything else, like
/// the layout of a file, is a word.
fn tag_name(change: &Change) -> String {
    if change.name.starts_with("replaygain_") || change.name.starts_with("r128_") {
        change.name.to_ascii_uppercase()
    } else {
        change.name.to_string()
    }
}

/// Why a file is left alone, as a line of its review.
fn left_alone(
    left: Option<Left>,
    links: Option<Links>,
    read_only: bool,
    sounds_whole: bool,
) -> String {
    match (left, links) {
        (Some(Left::ReadOnly), _) if read_only => {
            "    left alone, with its album: it's read-only".to_string()
        }
        (Some(Left::ReadOnly), _) => {
            "    left alone, for a read-only file in its album".to_string()
        }
        (Some(Left::Links), Some(links)) => {
            format!("    left alone, for its {} (hard links)", links.others())
        }
        (Some(Left::Links), None) => "    left alone, for hard links in its album".to_string(),
        (Some(Left::Damage), _) if sounds_whole => {
            "    left alone, for damaged audio in its album".to_string()
        }
        _ => "    left alone".to_string(),
    }
}

/// What `hard_links` does to a file with other names that's written, before or after *Save*.
fn links_line(links: Option<Links>, hard_links: HardLinks, saved: bool) -> Option<String> {
    let links = links?;
    let others = links.others();
    let keep = links.others_keep();
    Some(match (hard_links, saved) {
        (HardLinks::Split, false) => {
            format!("    Save splits it from its {others} (hard links), which {keep} the old file")
        }
        (HardLinks::Split, true) => format!(
            "    split from its {others} (hard links), which {keep} the old file: inode {}",
            links.inode
        ),
        (HardLinks::Keep, false) => {
            format!("    its {others} (hard links) stay on it, and see the new tags too")
        }
        (HardLinks::Keep, true) => format!("    its {others} (hard links) see the new tags too"),
        (HardLinks::Leave, _) => return None,
    })
}

fn change_line(change: &Change) -> Line<'static> {
    let old = change.old.as_deref().map(printable);
    let new = change.new.as_deref().map(printable);
    let (new_text, new_style) = match &new {
        Some(new) => (
            new.clone(),
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ),
        None => ("removed".to_string(), Style::new().fg(Color::Red)),
    };
    Line::from(vec![
        Span::raw(format!("    {:TAG_WIDTH$} ", tag_name(change))),
        match old {
            Some(old) => Span::raw(old),
            None => Span::styled("none", quiet()),
        },
        Span::styled(" → ", quiet()),
        Span::styled(new_text, new_style),
        Span::styled(r128_decibels(change), quiet()),
        Span::styled(format!("  {}", kind_word(change)), quiet()),
    ])
}

/// An R128 gain in decibels. RFC 7845 stores it in 256ths of a dB, which says little to a person.
fn r128_decibels(change: &Change) -> String {
    let steps = change
        .new
        .as_deref()
        .and_then(|new| new.trim().parse::<i32>().ok());
    match steps {
        Some(steps) if change.name.starts_with("r128_") => {
            format!(" ({:+.2} dB)", f64::from(steps) / 256.0)
        }
        _ => String::new(),
    }
}

fn file_title(path: &Path) -> Span<'static> {
    let name = path_text(Path::new(path.file_name().unwrap_or_default()));
    Span::styled(name, Style::new().add_modifier(Modifier::BOLD))
}

pub fn said_tone(said: Said) -> Style {
    match said {
        Said::Measured => Style::new(),
        Said::Whole => tone(Tone::Good),
        Said::Damaged => tone(Tone::Bad),
        Said::Finding => tone(Tone::Changes),
    }
}

/// `text` in lines of at most `width` columns, broken between words where it can be, each after
/// `indent`, so that a long line of a report stays in line with the rest of it.
pub fn wrapped(text: &str, indent: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let room = width.saturating_sub(indent.width()).max(8);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split(' ') {
        if !line.is_empty() && line.width() + 1 + word.width() > room {
            lines.push(format!("{indent}{line}"));
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        // A word too long for a line of its own is cut where it has to be.
        let mut word = word.to_string();
        while word.width() > room {
            let part = fit(&word, room + 1).trim_end_matches('…').to_string();
            if part.is_empty() {
                break;
            }
            word = word[part.len()..].to_string();
            lines.push(format!("{indent}{line}{part}"));
            line.clear();
        }
        line.push_str(&word);
    }
    lines.push(format!("{indent}{line}"));
    lines
}

/// What listening to the file found, under its name: all of it, or only what stands out. False if
/// it hasn't been listened to.
fn heard_lines(
    app: &App,
    album: &Album,
    path: &Path,
    lines: &mut Vec<Line<'static>>,
    width: usize,
) -> bool {
    let Some(heard) = album.heard.get(path) else {
        return false;
    };
    let shown: Vec<&(Said, String)> = if app.whole_report {
        heard.lines.iter().collect()
    } else {
        heard.standing_out().collect()
    };
    for (said, line) in shown {
        for part in wrapped(line, "    ", width) {
            lines.push(Line::styled(part, said_tone(*said)));
        }
    }
    true
}

/// What the review pane says about the album under the cursor.
fn review_text(app: &App, index: usize, width: usize) -> Text<'static> {
    let album = &app.albums[index];
    let group = &app.groups[index];
    let (status, how) = app.status(index);
    let mut lines = vec![
        Line::from(Span::styled(
            app.name(index),
            Style::new().add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(path_text(&album.folder), quiet())),
        Line::from(Span::styled(status, tone(how))),
    ];
    if let Some((marks, how)) = app.marks(index) {
        lines.push(Line::styled(format!("Listening found {marks}"), tone(how)));
    }
    match &album.stage {
        Stage::Calculated(prepared) => {
            if let (Some(gain), false) = (&prepared.album_gain, prepared.standalone) {
                lines.push(Line::from(format!("Album gain {} dB", printable(gain))));
            }
            for file in prepared.files() {
                lines.push(Line::default());
                lines.push(Line::from(file_title(file.path())));
                if !heard_lines(app, album, file.path(), &mut lines, width) {
                    for problem in file.problems() {
                        lines.push(Line::styled(
                            format!("    damaged: {problem}"),
                            tone(Tone::Bad),
                        ));
                    }
                }
                match file.planned() {
                    None => lines.push(Line::styled(
                        left_alone(
                            file.left(),
                            file.links(),
                            file.read_only(),
                            file.problems().is_empty(),
                        ),
                        tone(Tone::Bad),
                    )),
                    Some(Err(error)) => {
                        lines.push(Line::styled(
                            format!("    can't be written: {}", printable(&error)),
                            tone(Tone::Bad),
                        ));
                    }
                    Some(Ok([])) => lines.push(Line::styled("    up to date", tone(Tone::Good))),
                    Some(Ok(changes)) => {
                        lines.extend(changes.iter().map(change_line));
                        let links = links_line(file.links(), prepared.hard_links(), false);
                        if let Some(line) = links {
                            lines.push(Line::styled(line, tone(Tone::Changes)));
                        }
                    }
                }
            }
        }
        Stage::Saved(report) => {
            for file in &report.files {
                lines.push(Line::default());
                lines.push(Line::from(file_title(&file.path)));
                heard_lines(app, album, &file.path, &mut lines, width);
                if let Some(error) = &file.error {
                    lines.push(Line::styled(
                        format!("    failed: {}", printable(error)),
                        tone(Tone::Bad),
                    ));
                } else if file.left.is_some() {
                    lines.push(Line::styled(
                        left_alone(
                            file.left,
                            file.links,
                            file.read_only,
                            file.problems.is_empty(),
                        ),
                        tone(Tone::Bad),
                    ));
                } else if file.changes.is_empty() {
                    lines.push(Line::styled("    up to date", tone(Tone::Good)));
                } else {
                    lines.extend(file.changes.iter().map(change_line));
                    if file.proved {
                        lines.push(Line::styled(
                            "    written, and as healthy as before",
                            tone(Tone::Good),
                        ));
                    } else {
                        lines.push(Line::styled("    written", tone(Tone::Good)));
                    }
                    if let Some(line) = links_line(file.links, report.hard_links, true) {
                        lines.push(Line::styled(line, tone(Tone::Changes)));
                    }
                }
            }
        }
        _ => {
            lines.push(Line::styled(
                "Gain tags now. c calculates what they should be, i listens to the files, and p shows their graphs",
                quiet(),
            ));
            for file in &group.files {
                lines.push(Line::default());
                lines.push(Line::from(file_title(&file.identity().path)));
                heard_lines(app, album, &file.identity().path, &mut lines, width);
                if file.stored().is_empty() {
                    lines.push(Line::styled("    no gain tags", quiet()));
                }
                for tag in file.stored() {
                    lines.push(Line::from(vec![
                        Span::raw(format!("    {:TAG_WIDTH$} ", printable(&tag.key))),
                        Span::raw(printable(&tag.value)),
                    ]));
                }
            }
        }
    }
    Text::from(lines)
}

fn draw_review(frame: &mut Frame, app: &App, area: Rect) {
    let block = pane(" Review ".to_string(), app.focus == Focus::Review);
    let Some(index) = app.current_album() else {
        frame.render_widget(Paragraph::new("").block(block), area);
        return;
    };
    let text = review_text(app, index, usize::from(area.width.saturating_sub(2)));
    let most = text.lines.len().saturating_sub(1);
    let scroll = u16::try_from(app.review_scroll.min(most)).unwrap_or(u16::MAX);
    let paragraph = Paragraph::new(text)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    frame.render_widget(paragraph, area);
}

pub fn draw_progress(frame: &mut Frame, app: &App, area: Rect) {
    let Some(job) = &app.job else { return };
    let [bar, running] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let verb = match job.kind {
        JobKind::Calculate => "Calculating",
        JobKind::Inspect => "Listening to",
        JobKind::Graphs => "Drawing graphs of",
        JobKind::Save => "Saving",
        JobKind::Undo => "Putting back",
        JobKind::Compare => "Comparing",
    };
    let left = match job.left() {
        Some(left) => format!(
            ", about {}m {:02}s left",
            left.as_secs() / 60,
            left.as_secs() % 60
        ),
        None => String::new(),
    };
    let stopping = if job.stop.load(std::sync::atomic::Ordering::Relaxed) {
        ", stopping"
    } else {
        ""
    };
    let label = format!(
        "{verb} {} of {}{left}{stopping}",
        job.done,
        plural(job.total, job.kind.unit())
    );
    let ratio = if job.total == 0 {
        0.0
    } else {
        job.done as f64 / job.total as f64
    };
    frame.render_widget(
        Gauge::default()
            .ratio(ratio.min(1.0))
            .label(label)
            .gauge_style(Color::Cyan),
        bar,
    );
    // Inspect has several files of one album going at once, and the album is named once.
    let mut albums = job.running.clone();
    albums.sort_unstable();
    albums.dedup();
    // An undo goes through its record's albums, which are known by their folders.
    let names: Vec<String> = match &job.undo {
        Some(undo) => albums
            .iter()
            .filter_map(|&index| undo.albums.get(index))
            .map(|label| path_text(Path::new(label)))
            .collect(),
        None => albums.iter().map(|&index| app.name(index)).collect(),
    };
    let now = Line::from(vec![
        Span::styled(" Now: ", quiet()),
        Span::raw(names.join(" | ")),
    ]);
    frame.render_widget(Paragraph::new(now), running);
}

fn draw_log(frame: &mut Frame, app: &App, area: Rect) {
    let inside = usize::from(area.height.saturating_sub(2));
    let skip = app.log.len().saturating_sub(inside);
    let lines: Vec<Line> = app
        .log
        .iter()
        .skip(skip)
        .map(|line| Line::raw(line.clone()))
        .collect();
    let block = Block::bordered().title(" Log ").border_style(quiet());
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// A key the bar shows: its label, what it does, and the key each part of the label stands for.
/// A label of several keys, like `a/m/r/n` or `↑↓`, has a part for each, and so does what it
/// does, if it's said in as many parts.
type BarKey = (&'static str, &'static str, &'static [KeyCode]);

fn bar(app: &App) -> &'static [BarKey] {
    use KeyCode::{Char, Down, Enter, Esc, Up};
    match &app.overlay {
        Overlay::Settings(_) => &[
            ("↑↓", "move", &[Up, Down]),
            ("enter", "change", &[Enter]),
            ("r", "reset", &[Char('r')]),
            ("D", "all defaults", &[Char('D')]),
            ("p", "import Picard", &[Char('p')]),
            ("esc", "back", &[Esc]),
        ],
        Overlay::Runs(_) => &[
            ("↑↓", "move", &[Up, Down]),
            ("enter", "undo it", &[Enter]),
            ("esc", "back", &[Esc]),
        ],
        Overlay::Compare(_) => &[
            ("↑↓", "scroll", &[Up, Down]),
            ("v", "all or less", &[Char('v')]),
            ("esc", "back", &[Esc]),
        ],
        _ if app.editing_filter => &[
            ("type", "to filter", &[]),
            ("enter", "keep", &[Enter]),
            ("esc", "clear", &[Esc]),
        ],
        _ => &[
            ("space", "select", &[Char(' ')]),
            (
                "a/m/r/n",
                "all/missing/unfinished/none",
                &[Char('a'), Char('m'), Char('r'), Char('n')],
            ),
            ("c", "calculate", &[Char('c')]),
            ("i", "inspect", &[Char('i')]),
            ("p", "graphs", &[Char('p')]),
            ("w", "save", &[Char('w')]),
            ("u", "undo", &[Char('u')]),
            ("/", "filter", &[Char('/')]),
            ("s", "settings", &[Char('s')]),
            ("?", "help", &[Char('?')]),
            ("q", "quit", &[Char('q')]),
        ],
    }
}

/// `text` in the parts that stand for `keys`, each with how far into `text` it starts: split at
/// each `/`, or into its characters if it has none, or whole for one key.
fn key_parts(text: &str, keys: usize) -> Vec<(u16, &str)> {
    let parts: Vec<&str> = if text.contains('/') {
        text.split('/').collect()
    } else if keys > 1 {
        text.char_indices()
            .map(|(at, c)| &text[at..at + c.len_utf8()])
            .collect()
    } else {
        vec![text]
    };
    let mut starts = Vec::new();
    let mut x = 0u16;
    for part in parts {
        starts.push((x, part));
        x += part.width() as u16 + u16::from(text.contains('/'));
    }
    starts
}

fn draw_keys(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();
    let mut x = area.x;
    for (key, what, codes) in bar(app) {
        spans.push(Span::styled(format!(" {key} "), Style::new().reversed()));
        spans.push(Span::raw(format!(" {what}  ")));
        let (label, said) = (key.width() as u16, what.width() as u16);
        let whole = Rect::new(x, area.y, label + 2 + said + 3, 1);
        match codes {
            [] => {}
            [code] => clickable(app, whole.intersection(area), Hit::Key(*code)),
            codes => {
                // Each part of the label, and of what it does if that's in as many parts.
                let mut places = key_parts(key, codes.len())
                    .into_iter()
                    .map(|(at, part)| (x + 1 + at, part))
                    .collect::<Vec<_>>();
                let words = key_parts(what, codes.len());
                if words.len() == codes.len() {
                    let start = x + label + 3;
                    places.extend(words.into_iter().map(|(at, part)| (start + at, part)));
                }
                for (at, (start, part)) in places.into_iter().enumerate() {
                    let rect = Rect::new(start, area.y, part.width() as u16, 1);
                    clickable(
                        app,
                        rect.intersection(area),
                        Hit::Key(codes[at % codes.len()]),
                    );
                }
            }
        }
        x = x.saturating_add(label + 2 + said + 3);
    }
    if app.auto_save {
        spans.push(Span::styled("auto-save on", tone(Tone::Changes)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// A box in the middle of the screen, cleared for a popup.
fn popup(frame: &mut Frame, width: u16, height: u16) -> Rect {
    let area = frame.area();
    let [row] = Layout::vertical([Constraint::Length(height.min(area.height))])
        .flex(Flex::Center)
        .areas(area);
    let [middle] = Layout::horizontal([Constraint::Length(width.min(area.width))])
        .flex(Flex::Center)
        .areas(row);
    frame.render_widget(Clear, middle);
    middle
}

/// A popup's last line: `y` to go ahead, and anything else to leave it, either clicked.
fn buttons(frame: &mut Frame, app: &App, area: Rect, verb: &str) {
    let go = format!(" {verb}   ");
    let line = Line::from(vec![
        Span::styled(" y ", Style::new().reversed()),
        Span::raw(go.clone()),
        Span::styled(" any other key ", Style::new().reversed()),
        Span::raw(" cancel"),
    ]);
    frame.render_widget(Paragraph::new(line), area);
    let yes = 3 + go.width() as u16;
    let no = 15 + 7;
    clickable(
        app,
        Rect::new(area.x, area.y, yes, 1).intersection(area),
        Hit::Key(KeyCode::Char('y')),
    );
    let cancel = Rect::new(area.x.saturating_add(yes), area.y, no, 1).intersection(area);
    clickable(app, cancel, Hit::Key(KeyCode::Esc));
}

/// A popup asking whether to go ahead: its text, then its buttons on the last line inside.
fn confirm(
    frame: &mut Frame,
    app: &App,
    (title, verb): (&str, &str),
    lines: Vec<Line>,
    width: u16,
) {
    let height = lines.len() as u16 + 4;
    let area = popup(frame, width, height);
    clickable(app, area, Hit::Popup);
    let block = Block::bordered()
        .title(format!(" {title} "))
        .border_style(Style::new().fg(Color::Yellow));
    let inside = block.inner(area);
    frame.render_widget(block, area);
    let [text, _, foot] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inside);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), text);
    buttons(frame, app, foot, verb);
}

const HELP: &[(&str, &str)] = &[
    ("↑ ↓  j k", "move; PgUp PgDn, Home End too"),
    ("← →  h l", "fold or open an artist; enter does either"),
    ("space", "select an album, or all of an artist's"),
    ("a", "select every album shown"),
    (
        "m",
        "select every album shown that's missing gain tags, as scan --missing-only measures them",
    ),
    (
        "r",
        "select every album shown that no earlier run finished, as scan --resume measures them",
    ),
    ("n", "select none"),
    ("/", "filter by artist, album or folder; esc clears it"),
    (
        "c",
        "calculate the selected albums, or the one under the cursor. Nothing is written",
    ),
    (
        "i",
        "inspect them: listen to every file, as draudio inspect does. Needs no rsgain",
    ),
    (
        "v",
        "show all of each file's report in the review, or only what stands out",
    ),
    (
        "p",
        "look at the graph of each file of the album, drawn to fit the screen",
    ),
    (
        "d",
        "draw graphs beside the files of the selected albums, after asking",
    ),
    (
        "w",
        "save every calculated album that would change, after asking",
    ),
    (
        "u",
        "undo a run: the runs on record, newest first, as draudio undo --list shows them",
    ),
    (
        "C",
        "compare the two albums selected, as draudio compare compares two folders: whether they \
         hold the same audio, sample for sample, or packet for packet if both are lossy. Nothing \
         is written",
    ),
    ("A", "save by itself after calculating"),
    (
        "B",
        "box set: each disc of this album's release an album of its own, or one again",
    ),
    ("tab", "move between the library and the review"),
    ("s", "settings"),
    ("q", "quit; albums being written are finished first"),
    (
        "ctrl-c twice",
        "quit at once; the journal puts back any edit cut short",
    ),
    (
        "mouse",
        "click a row, an album's box or a key below; the wheel scrolls. Shift and drag selects text",
    ),
];

fn draw_help(frame: &mut Frame, app: &App) {
    const KEY: usize = 14;
    let width = frame.area().width.min(100);
    // Each key's line wraps under what it does, so the box is as tall as what's in it.
    let inside = usize::from(width.saturating_sub(2));
    let indent = " ".repeat(KEY + 2);
    let mut lines = vec![
        Line::from("Pick albums, calculate them, look over what would change, then save."),
        Line::from("Every write is journaled and proved, and u or `draudio undo` puts it back."),
        Line::default(),
    ];
    for (key, what) in HELP {
        for (at, part) in wrapped(what, &indent, inside).into_iter().enumerate() {
            let key = if at == 0 { *key } else { "" };
            lines.push(Line::from(vec![
                Span::styled(format!("{key:>KEY$}  "), Style::new().fg(Color::Cyan)),
                Span::raw(part[indent.len()..].to_string()),
            ]));
        }
    }
    lines.push(Line::default());
    lines.push(Line::styled("Any key or click closes this", quiet()));
    let area = popup(frame, width, lines.len() as u16 + 2);
    clickable(app, area, Hit::Popup);
    let block = Block::bordered().title(" Help ");
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_confirm(frame: &mut Frame, app: &App, albums: usize, files: usize) {
    let lines = vec![
        Line::from(format!(
            "Write gain tags to {} in {}?",
            plural(files, "file"),
            plural(albums, "album")
        )),
        Line::default(),
        Line::styled(
            "Each write is journaled and proved, and u or `draudio undo` can put the old values \
             back.",
            quiet(),
        ),
    ];
    confirm(frame, app, ("Save", "save"), lines, 72);
}

fn draw_confirm_graphs(frame: &mut Frame, app: &App, albums: usize, files: usize) {
    let size = app.env.settings.graphs;
    let lines = vec![
        Line::from(format!(
            "Draw a graph beside each of {} in {}?",
            plural(files, "file"),
            plural(albums, "album")
        )),
        Line::default(),
        Line::styled(
            format!(
                "Each is <name>-spectrograph.png, {}x{}, in place of any graph of that name, as \
                 draudio scan --graphs draws them. The music isn't touched.",
                size.width, size.height
            ),
            quiet(),
        ),
    ];
    confirm(frame, app, ("Graphs", "draw"), lines, 72);
}

fn draw_confirm_undo(frame: &mut Frame, app: &App, run: &Run) {
    let mut lines = vec![Line::from(format!(
        "Put back what {} changed, in {} in {}?",
        run.name,
        plural(run.files, "file"),
        plural(run.albums, "album")
    ))];
    if let Some(of) = &run.undoes {
        lines.push(Line::from(format!(
            "That was an undo of {of}, so this puts that run's values back on."
        )));
    }
    lines.push(Line::default());
    lines.push(Line::styled(
        "Only files that still hold what it wrote are put back. Each write is journaled and \
         proved, and this undo keeps a record of its own, so it can be undone too.",
        quiet(),
    ));
    confirm(frame, app, ("Undo", "undo"), lines, 76);
}

/// A path with the home folder as `~`, as people write it.
fn home_shortened(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    match home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) => format!("~/{}", path_text(rest)),
        None => path_text(path),
    }
}

fn draw_settings(frame: &mut Frame, app: &App, screen: &SettingsScreen) {
    let full = frame.area();
    let area = popup(
        frame,
        full.width.saturating_sub(4),
        full.height.saturating_sub(4),
    );
    clickable(app, area, Hit::Popup);
    let block = Block::bordered()
        .title(" Settings ")
        .border_style(Style::new().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let env = &app.env;
    let tools = env.tools.len() as u16;
    let [top, list, about] = Layout::vertical([
        Constraint::Length(tools),
        Constraint::Min(4),
        Constraint::Length(11),
    ])
    .areas(inner);
    let found: Vec<Line> = env
        .tools
        .iter()
        .enumerate()
        .map(|(at, line)| {
            let bad = at == 0 && env.rsgain.is_err();
            Line::styled(printable(line), if bad { tone(Tone::Bad) } else { quiet() })
        })
        .collect();
    frame.render_widget(Paragraph::new(found), top);

    let width = screen
        .entries
        .iter()
        .map(|entry| entry.key.len())
        .max()
        .unwrap_or(0);
    let values: Vec<String> = screen
        .entries
        .iter()
        .map(|entry| printable(&shown_value(env, entry)))
        .collect();
    let value_width = values
        .iter()
        .map(|value| value.chars().count())
        .max()
        .unwrap_or(0)
        .min(28);
    let mut items = Vec::new();
    // The setting each row is, or None for a group's heading.
    let mut rows = Vec::new();
    let mut selected = 0;
    let mut heading = None;
    for (at, entry) in screen.entries.iter().enumerate() {
        if heading != Some(entry.group.heading()) {
            heading = Some(entry.group.heading());
            items.push(ListItem::new(Line::styled(
                entry.group.heading().to_string(),
                Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )));
            rows.push(None);
        }
        if at == screen.cursor {
            selected = items.len();
        }
        rows.push(Some(at));
        let source = match env.layers.source(&entry.key) {
            Some(path) => home_shortened(path),
            None => "default".to_string(),
        };
        let value = match (&screen.input, at == screen.cursor) {
            (Some(input), true) => format!("{}_", printable(input)),
            _ => values[at].clone(),
        };
        items.push(ListItem::new(Line::from(vec![
            Span::raw(format!("  {:width$}  ", entry.key)),
            Span::styled(
                format!("{value:value_width$}"),
                Style::new().fg(Color::Yellow),
            ),
            Span::styled(format!("  {source}"), quiet()),
        ])));
    }
    let list_widget =
        List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    let first = first_shown(selected, usize::from(list.height));
    let mut state = ListState::default()
        .with_selected(Some(selected))
        .with_offset(first);
    frame.render_stateful_widget(list_widget, list, &mut state);
    for (row, y) in rows.iter().skip(first).zip(list.top()..list.bottom()) {
        if let Some(entry) = row {
            clickable(
                app,
                Rect::new(list.x, y, list.width, 1),
                Hit::Setting(*entry),
            );
        }
    }

    let entry = screen.current();
    let mut lines = vec![Line::styled(
        entry.key.clone(),
        Style::new().add_modifier(Modifier::BOLD),
    )];
    lines.push(Line::from(entry.option.about()));
    if screen.input.is_some() {
        let blank = match entry.option.unset() {
            Some(unset) => format!(" Leave it empty for {unset}."),
            None => String::new(),
        };
        lines.push(Line::styled(
            format!("Type a value, enter to save it, esc to leave it.{blank}"),
            quiet(),
        ));
    }
    for message in &screen.message {
        lines.push(Line::styled(printable(message), tone(Tone::Changes)));
    }
    let about_block = Block::bordered().border_style(quiet());
    frame.render_widget(
        Paragraph::new(lines)
            .block(about_block)
            .wrap(Wrap { trim: false }),
        about,
    );
}

fn draw_runs(frame: &mut Frame, app: &App, screen: &RunsScreen) {
    let full = frame.area();
    let area = popup(
        frame,
        full.width.saturating_sub(4),
        full.height.saturating_sub(4),
    );
    clickable(app, area, Hit::Popup);
    let block = Block::bordered()
        .title(" Undo a run ")
        .border_style(Style::new().fg(Color::Cyan));
    let inside = block.inner(area);
    frame.render_widget(block, area);
    let [top, list, about] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(9),
    ])
    .areas(inside);
    let dir = home_shortened(&screen.dir);
    let said = if screen.runs.is_empty() {
        format!("No runs on record in {dir}")
    } else {
        format!("Runs on record in {dir}, newest first, as draudio undo --list shows them")
    };
    frame.render_widget(Paragraph::new(Line::styled(said, quiet())), top);

    let width = screen
        .runs
        .iter()
        .map(|run| run.name.width())
        .max()
        .unwrap_or(0);
    let items: Vec<ListItem> = screen
        .runs
        .iter()
        .map(|run| {
            let mut spans = vec![
                Span::raw(format!("  {:width$}  ", printable(&run.name))),
                Span::raw(printable(&run.what)),
            ];
            if !run.undone_by.is_empty() {
                spans.push(Span::styled("  · undone", tone(Tone::Quiet)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let first = first_shown(screen.cursor, usize::from(list.height));
    let mut state = ListState::default()
        .with_selected(Some(screen.cursor))
        .with_offset(first);
    let runs = List::new(items).highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(runs, list, &mut state);
    for (at, y) in (first..screen.runs.len()).zip(list.top()..list.bottom()) {
        clickable(app, Rect::new(list.x, y, list.width, 1), Hit::Run(at));
    }

    let mut lines = Vec::new();
    if let Some(run) = screen.current() {
        lines.push(Line::styled(
            printable(&run.name),
            Style::new().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(format!("Started {}", printable(&run.started))));
        lines.push(Line::from(printable(&run.what)));
        for undo in &run.undone_by {
            lines.push(Line::styled(
                format!("Undone by {}", printable(undo)),
                quiet(),
            ));
        }
        lines.push(Line::styled(
            "Enter undoes it, after asking: only files that still hold what it wrote are put back",
            quiet(),
        ));
    }
    if let Some(message) = &screen.message {
        lines.push(Line::styled(printable(message), tone(Tone::Changes)));
    }
    let about_block = Block::bordered().border_style(quiet());
    frame.render_widget(
        Paragraph::new(lines)
            .block(about_block)
            .wrap(Wrap { trim: false }),
        about,
    );
}

/// Two albums compared: the report `draudio compare` prints, or what's being compared until it's
/// done.
fn draw_compare(frame: &mut Frame, app: &App, screen: &CompareScreen) {
    let full = frame.area();
    let area = popup(
        frame,
        full.width.saturating_sub(4),
        full.height.saturating_sub(4),
    );
    clickable(app, area, Hit::Popup);
    let block = Block::bordered()
        .title(" Compare ")
        .border_style(Style::new().fg(Color::Cyan));
    let Some(result) = &screen.result else {
        let lines = vec![
            Line::from(format!("Comparing A, {}", printable(&screen.a))),
            Line::from(format!("     with B, {}", printable(&screen.b))),
            Line::default(),
            Line::styled(
                "Every file's audio is read, in the order they play, as draudio compare reads two \
                 folders. Nothing is written. The report opens here when it's done",
                quiet(),
            ),
        ];
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    };
    // The verdict stands out, in the colour of how it came out.
    let verdict = match result.code {
        0 => tone(Tone::Good),
        1 => tone(Tone::Changes),
        _ => tone(Tone::Bad),
    }
    .add_modifier(Modifier::BOLD);
    let shown = screen.lines();
    let at = shown
        .iter()
        .position(String::is_empty)
        .map(|blank| blank + 1);
    let mut lines: Vec<Line> = shown
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if Some(index) == at {
                Line::styled(printable(line), verdict)
            } else {
                Line::from(printable(line))
            }
        })
        .collect();
    if let Some(error) = &result.error {
        lines.push(Line::styled(printable(error), tone(Tone::Bad)));
    }
    let more = if screen.whole {
        "v shows less"
    } else {
        "v shows all of it, as draudio compare -v does"
    };
    lines.push(Line::default());
    lines.push(Line::styled(more, quiet()));
    let inside = block.inner(area);
    let report = Paragraph::new(lines).wrap(Wrap { trim: false });
    let rows = report.line_count(inside.width);
    screen
        .last
        .set(rows.saturating_sub(usize::from(inside.height)));
    let scroll = u16::try_from(screen.scroll.min(screen.last.get())).unwrap_or(u16::MAX);
    frame.render_widget(report.block(block).scroll((scroll, 0)), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::tests::{app, press};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;

    fn screen(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn a_comparison_shows_what_draudio_compare_prints() {
        use super::super::compared::CompareScreen;
        use crate::compare_command::Compared;
        let mut app = app();
        let mut compare = CompareScreen::new(
            "Paper Lanterns · Second Wind".to_string(),
            "Paper Lanterns · Second Wind Again".to_string(),
        );
        app.overlay = Overlay::Compare(Box::new(CompareScreen::new(
            compare.a.clone(),
            compare.b.clone(),
        )));
        let waiting = screen(&app, 100, 30);
        assert!(
            waiting.contains("Comparing A, Paper Lanterns · Second Wind "),
            "{waiting}"
        );
        assert!(waiting.contains("Nothing is written"), "{waiting}");

        compare.result = Some(Compared {
            lines: [
                "A: /m/one",
                "   1 file",
                "B: /m/two",
                "   1 file",
                "",
                "Not the same samples",
            ]
            .map(str::to_string)
            .to_vec(),
            whole: Vec::new(),
            error: None,
            code: 1,
        });
        app.overlay = Overlay::Compare(Box::new(compare));
        let shown = screen(&app, 100, 30);
        assert!(shown.contains(" Compare "), "{shown}");
        assert!(shown.contains("Not the same samples"), "{shown}");
        assert!(
            shown.contains("v shows all of it, as draudio compare -v does"),
            "{shown}"
        );
        assert!(shown.contains("v  all or less"), "{shown}");
    }

    #[test]
    fn a_comparison_scrolls_to_its_end_however_its_lines_wrap() {
        use super::super::compared::CompareScreen;
        use crate::compare_command::Compared;
        let mut app = app();
        let mut compare = CompareScreen::new("one".to_string(), "two".to_string());
        let lines: Vec<String> = (0..40)
            .map(|at| format!("Line {at} of a report, {}", "with a lot to say ".repeat(8)))
            .collect();
        compare.result = Some(Compared {
            lines: lines.clone(),
            whole: lines,
            error: None,
            code: 1,
        });
        app.overlay = Overlay::Compare(Box::new(compare));
        assert!(!screen(&app, 80, 24).contains("v shows all of it"));
        press(&mut app, KeyCode::End);
        let shown = screen(&app, 80, 24);
        assert!(shown.contains("Line 39 of a report"), "{shown}");
        assert!(shown.contains("v shows all of it"), "{shown}");
    }

    /// Where `text` first shows on the screen, as column and row.
    fn place(shown: &str, text: &str) -> (u16, u16) {
        for (row, line) in shown.lines().enumerate() {
            if let Some(at) = line.find(text) {
                let column = line[..at].chars().count();
                return (column as u16, row as u16);
            }
        }
        panic!("{text} isn't on the screen:\n{shown}");
    }

    fn mouse(app: &mut App, kind: MouseEventKind, (column, row): (u16, u16)) {
        app.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn click(app: &mut App, at: (u16, u16)) {
        mouse(app, MouseEventKind::Down(MouseButton::Left), at);
    }

    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    #[test]
    fn a_click_goes_to_a_row_its_box_selects_it_and_an_artist_folds() {
        let mut app = app();
        // The review names the album under the cursor too, so the library's row is found by its box.
        let shown = screen(&app, 160, 40);
        let (left, row) = place(&shown, "[ ] Spare Parts");
        click(&mut app, (left + 6, row));
        let index = app.current_album().unwrap();
        assert_eq!(app.albums[index].title, "Spare Parts");
        assert!(
            !app.albums[index].selected,
            "a click on its name only goes there"
        );

        let shown = screen(&app, 160, 40);
        let (left, row) = place(&shown, "[ ] Spare Parts");
        click(&mut app, (left + 1, row));
        assert!(app.albums[index].selected);
        assert_eq!(app.current_album(), Some(index), "and the cursor stays");
        let shown = screen(&app, 160, 40);
        let (left, row) = place(&shown, "[x] Spare Parts");
        click(&mut app, (left, row));
        assert!(!app.albums[index].selected, "and again takes it off");

        let shown = screen(&app, 160, 40);
        click(&mut app, place(&shown, "▾ Cog"));
        let shown = screen(&app, 160, 40);
        assert!(!shown.contains("[ ] Spare Parts"), "{shown}");
        click(&mut app, place(&shown, "▸ Cog"));
        let shown = screen(&app, 160, 40);
        assert!(shown.contains("[ ] Spare Parts"), "{shown}");
    }

    #[test]
    fn the_wheel_moves_through_the_pane_its_over() {
        let mut app = app();
        let shown = screen(&app, 160, 40);
        mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            place(&shown, "Brackish"),
        );
        assert_eq!(app.cursor, 3);
        mouse(
            &mut app,
            MouseEventKind::ScrollUp,
            place(&shown, "Brackish"),
        );
        assert_eq!(app.cursor, 0);
        mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            place(&shown, "Review"),
        );
        assert_eq!(app.review_scroll, 3);
        assert_eq!(app.cursor, 0, "the library stays");
        assert_eq!(app.focus, Focus::Library, "and so does where keys go");
    }

    #[test]
    fn a_click_on_a_key_below_presses_it() {
        let mut app = app();
        let shown = screen(&app, 220, 40);
        click(&mut app, place(&shown, " calculate  "));
        assert!(
            app.log.back().unwrap().contains("Can't calculate"),
            "{:?}",
            app.log
        );
        let shown = screen(&app, 220, 40);
        let (slash, row) = place(&shown, "/missing/");
        click(&mut app, (slash + 1, row));
        assert_eq!(app.selected_count(), 3, "every album missing a gain tag");
        let shown = screen(&app, 220, 40);
        // Each part of a label of several keys is its own key.
        let (left, row) = place(&shown, " a/m/r/n ");
        click(&mut app, (left + 7, row));
        assert_eq!(app.selected_count(), 0, "n");
        click(&mut app, (left + 5, row));
        assert!(
            app.log.back().unwrap().contains("rsgain can't be used"),
            "r"
        );
        click(&mut app, place(&shown, " help  "));
        assert!(matches!(app.overlay, Overlay::Help));
        let shown = screen(&app, 220, 40);
        click(&mut app, place(&shown, "Brackish"));
        assert!(
            matches!(app.overlay, Overlay::None),
            "any click closes help"
        );
        assert_eq!(app.cursor, 0, "and does nothing else");
    }

    #[test]
    fn a_popup_takes_clicks_for_its_buttons_and_any_other_leaves_it() {
        use crate::tui::runs::Run;
        let run = Run {
            path: std::path::PathBuf::from("/runs/a.jsonl"),
            name: "a.jsonl".to_string(),
            started: String::new(),
            what: String::new(),
            undone_by: Vec::new(),
            undoes: None,
            files: 3,
            albums: 1,
            medic: true,
        };
        let mut app = app();
        app.overlay = Overlay::ConfirmUndo(Box::new(run.clone()));
        let shown = screen(&app, 160, 40);
        assert!(
            shown.contains("Put back what a.jsonl changed, in 3 files in 1 album?"),
            "{shown}"
        );
        click(&mut app, place(&shown, "Only files"));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.log.back().unwrap(), "Nothing was put back");

        app.overlay = Overlay::ConfirmUndo(Box::new(run));
        let shown = screen(&app, 160, 40);
        click(&mut app, place(&shown, " y "));
        // A run of CUE Medic, which is left to the command line: it got as far as asking.
        assert!(
            app.log.back().unwrap().contains("is a run of CUE Medic"),
            "{:?}",
            app.log
        );
        assert!(app.job.is_none());
    }

    #[test]
    fn a_click_or_the_wheel_moves_through_the_settings() {
        let mut app = app();
        press(&mut app, KeyCode::Char('s'));
        let shown = screen(&app, 160, 50);
        click(&mut app, place(&shown, "skip_damaged"));
        let Overlay::Settings(screen_now) = &app.overlay else {
            panic!("the settings stay open")
        };
        assert_eq!(screen_now.current().key, "skip_damaged");
        let at = screen_now.cursor;
        mouse(&mut app, MouseEventKind::ScrollDown, (10, 10));
        let Overlay::Settings(screen_now) = &app.overlay else {
            unreachable!()
        };
        assert_eq!(screen_now.cursor, at + 3);
        // A click on the library behind, beside the popup, does nothing to it, and one on a key
        // below presses it.
        assert!(app.rows.len() > 2 && app.cursor != 2);
        let (cursor, focus) = (app.cursor, app.focus);
        click(&mut app, (1, 4));
        assert!(matches!(app.overlay, Overlay::Settings(_)));
        assert_eq!((app.cursor, app.focus), (cursor, focus));
        let shown = screen(&app, 160, 50);
        click(&mut app, place(&shown, "esc  back"));
        assert!(matches!(app.overlay, Overlay::None), "esc closed them");
    }

    #[test]
    fn the_runs_screen_shows_each_run_as_undo_list_does() {
        use crate::tui::runs::{Run, RunsScreen};
        let run = |name: &str, what: &str, undone: &[&str]| Run {
            path: std::path::PathBuf::from(format!("/runs/{name}")),
            name: name.to_string(),
            started: "2026-12-13T10:00:00Z".to_string(),
            what: what.to_string(),
            undone_by: undone.iter().map(|name| name.to_string()).collect(),
            undoes: None,
            files: 2,
            albums: 1,
            medic: false,
        };
        let mut app = app();
        app.overlay = Overlay::Runs(Box::new(RunsScreen {
            dir: std::path::PathBuf::from("/state/draudio/runs"),
            runs: vec![
                run("b.jsonl", "2 files written in 1 albums, from /music", &[]),
                run(
                    "a.jsonl",
                    "5 files written in 2 albums, from /music",
                    &["c.jsonl"],
                ),
            ],
            cursor: 0,
            message: None,
        }));
        let shown = screen(&app, 160, 40);
        assert!(
            shown.contains("Runs on record in /state/draudio/runs, newest first"),
            "{shown}"
        );
        assert!(
            shown.contains("b.jsonl  2 files written in 1 albums"),
            "{shown}"
        );
        assert!(
            shown.contains("5 files written in 2 albums, from /music  · undone"),
            "{shown}"
        );
        click(&mut app, place(&shown, "a.jsonl  5 files"));
        let shown = screen(&app, 160, 40);
        assert!(shown.contains("Undone by c.jsonl"), "{shown}");
        assert!(shown.contains("enter"), "{shown}");
    }

    #[test]
    fn the_library_and_review_show_what_the_tags_hold() {
        let app = app();
        let shown = screen(&app, 140, 30);
        assert!(shown.contains("Dr. Audiofile"));
        assert!(shown.contains("Library: 4 albums"));
        assert!(shown.contains("Brackish"));
        assert!(shown.contains("Lowlands"));
        assert!(shown.contains("no gain tags"));
        assert!(shown.contains("rsgain can't be used"));
        assert!(shown.contains("Review"));
    }

    #[test]
    fn a_saved_album_says_what_its_save_did_to_hard_links_whatever_the_settings_say_now() {
        use draudio::scan::{AlbumReport, FileReport};
        let mut app = app();
        press(&mut app, KeyCode::Down);
        let index = app.current_album().unwrap();
        let path = app.groups[index].files[0].identity().path.clone();
        let file = FileReport {
            path,
            changes: vec![Change {
                name: "REPLAYGAIN_TRACK_GAIN",
                old: None,
                new: Some("-6.54 dB".to_string()),
            }],
            problems: Vec::new(),
            findings: Vec::new(),
            error: None,
            proved: false,
            undone: false,
            unfinished: false,
            left: None,
            links: Some(Links {
                names: 2,
                device: 1,
                inode: 4242,
            }),
            read_only: false,
            examined: None,
            graph: None,
        };
        app.albums[index].stage = Stage::Saved(Box::new(AlbumReport {
            label: app.albums[index].folder.clone(),
            standalone: false,
            disc: None,
            album_gain: None,
            files: vec![file],
            error: None,
            unrecorded: None,
            hard_links: HardLinks::Split,
            heal_reports: Vec::new(),
        }));
        app.env.settings.hard_links = HardLinks::Keep;
        let shown = screen(&app, 160, 30);
        assert!(shown.contains("split from its other name"), "{shown}");
        assert!(shown.contains("inode 4242"), "{shown}");
        assert!(!shown.contains("see the new tags too"), "{shown}");
    }

    #[test]
    fn an_album_found_read_only_as_it_was_saved_says_so() {
        use draudio::scan::{AlbumReport, FileReport, Left};
        let mut app = app();
        press(&mut app, KeyCode::Down);
        let index = app.current_album().unwrap();
        let files = app.groups[index].files.iter().enumerate();
        let files = files.map(|(number, file)| FileReport {
            path: file.identity().path.clone(),
            changes: Vec::new(),
            problems: Vec::new(),
            findings: Vec::new(),
            error: None,
            proved: false,
            undone: false,
            unfinished: false,
            left: Some(Left::ReadOnly),
            links: None,
            read_only: number == 0,
            examined: None,
            graph: None,
        });
        app.albums[index].stage = Stage::Saved(Box::new(AlbumReport {
            label: app.albums[index].folder.clone(),
            standalone: false,
            disc: None,
            album_gain: None,
            files: files.collect(),
            error: None,
            unrecorded: None,
            hard_links: HardLinks::Leave,
            heal_reports: Vec::new(),
        }));
        let shown = screen(&app, 160, 40);
        assert!(shown.contains("left alone: read-only"), "{shown}");
        assert!(
            shown.contains("left alone, with its album: it's read-only"),
            "{shown}"
        );
        assert!(
            shown.contains("left alone, for a read-only file in its album"),
            "{shown}"
        );
        assert!(!shown.contains("failed"), "{shown}");
    }

    #[test]
    fn the_review_shows_the_album_under_the_cursor() {
        let mut app = app();
        // Bright Harbor's second album, which has a gain tag.
        for _ in 0..4 {
            press(&mut app, KeyCode::Down);
        }
        let shown = screen(&app, 140, 30);
        assert!(shown.contains("Where the Tide Goes Out"), "{shown}");
        assert!(shown.contains("REPLAYGAIN_TRACK_GAIN"), "{shown}");
        assert!(shown.contains("-6.54 dB"), "{shown}");
    }

    #[test]
    fn the_review_shows_each_files_report_or_only_what_stands_out() {
        use crate::tui::heard::Heard;
        let mut app = app();
        press(&mut app, KeyCode::Down);
        let index = app.current_album().unwrap();
        let path = app.groups[index].files[0].identity().path.clone();
        let heard = Heard {
            lines: vec![
                (
                    Said::Measured,
                    "44.1 kHz, 2 channels, 3:12 of audio".to_string(),
                ),
                (
                    Said::Finding,
                    "lossy: the mark of a lossy encoder at 16.0 kHz".to_string(),
                ),
            ],
            marks: vec!["lossy"],
        };
        app.albums[index].heard.insert(path, heard);
        let all = screen(&app, 160, 30);
        assert!(all.contains("44.1 kHz, 2 channels"), "{all}");
        assert!(all.contains("lossy: the mark"), "{all}");
        assert!(all.contains("Listening found 1 lossy"), "{all}");
        press(&mut app, KeyCode::Char('v'));
        let some = screen(&app, 160, 30);
        assert!(!some.contains("44.1 kHz, 2 channels"), "{some}");
        assert!(some.contains("lossy: the mark"), "{some}");
    }

    #[test]
    fn popups_draw_over_the_screen() {
        let mut app = app();
        press(&mut app, KeyCode::Char('?'));
        let help = screen(&app, 120, 34);
        assert!(help.contains("Help"));
        assert!(help.contains("calculate the selected albums"));
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Char('s'));
        let settings = screen(&app, 120, 50);
        assert!(settings.contains("Settings"));
        assert!(settings.contains("rsgain_command"));
        assert!(settings.contains("default"));
    }

    #[test]
    fn a_tiny_terminal_doesnt_panic() {
        let mut app = app();
        for (width, height) in [(1, 1), (10, 5), (30, 12), (200, 3)] {
            screen(&app, width, height);
        }
        press(&mut app, KeyCode::Char('s'));
        for (width, height) in [(1, 1), (10, 5), (30, 12)] {
            screen(&app, width, height);
        }
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('?'));
        screen(&app, 5, 5);
    }

    #[test]
    fn text_is_cut_to_fit_without_splitting_what_shows_as_one() {
        assert_eq!(fit("Lowlands", 20), "Lowlands");
        assert_eq!(fit("Lowlands", 5), "Lowl…");
        assert_eq!(fit("残酷な天使", 7), "残酷な…");
        assert_eq!(fit("Mötley", 3), "Mö…");
        assert_eq!(
            fit("e\u{301}e\u{301}e\u{301}", 3),
            "e\u{301}e\u{301}e\u{301}",
            "accents take no room"
        );
        assert_eq!(
            fit("e\u{301}e\u{301}e\u{301}", 2),
            "e\u{301}…",
            "and stay with their letter"
        );
        assert_eq!(fit("👨‍👩‍👧‍👦👨‍👩‍👧‍👦", 3), "👨‍👩‍👧‍👦…");
        assert_eq!(fit("anything", 0), "");
    }

    #[test]
    fn long_lines_wrap_between_words_and_keep_their_indent() {
        let text = "lossy: stops dead at 20.0 kHz, and the top drops out";
        assert_eq!(
            wrapped(text, "    ", 30),
            [
                "    lossy: stops dead at 20.0",
                "    kHz, and the top drops out"
            ]
        );
        assert_eq!(wrapped("short", "    ", 30), ["    short"]);
        assert_eq!(
            wrapped("残酷な天使のテーゼ", "  ", 10),
            ["  残酷な天", "  使のテー", "  ゼ"]
        );
        for line in wrapped(&"word ".repeat(50), "    ", 23) {
            assert!(
                unicode_width::UnicodeWidthStr::width(line.as_str()) <= 23,
                "{line}"
            );
        }
    }

    #[test]
    fn r128_gains_are_shown_in_decibels_too() {
        let change = |name, new: &str| Change {
            name,
            old: None,
            new: Some(new.to_string()),
        };
        assert_eq!(
            r128_decibels(&change("r128_album_gain", "-3418")),
            " (-13.35 dB)"
        );
        assert_eq!(
            r128_decibels(&change("r128_track_gain", "256")),
            " (+1.00 dB)"
        );
        assert_eq!(
            r128_decibels(&change("replaygain_track_gain", "-6.54 dB")),
            ""
        );
    }

    #[test]
    fn names_that_arent_safe_text_are_escaped() {
        let mut app = app();
        app.albums[0].title = printable("Evil\u{1b}[2JTitle");
        let shown = screen(&app, 160, 30);
        assert!(shown.contains("\\u{1b}"), "{shown}");
        assert!(!shown.contains('\u{1b}'));
    }

    #[test]
    fn paths_are_spelled_out_where_shown_keeps_them_exact() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(
            b"/m/Art\x1b[2Jist\xff/Al\nbum \xe2\x80\xae",
        ));
        assert_eq!(
            path_text(path),
            "/m/Art\\u{1b}[2Jist\\xFF/Al\\u{a}bum \\u{202e}"
        );
        assert!(
            shown(path).contains('\u{1b}'),
            "records still get the name exactly"
        );
    }
}
