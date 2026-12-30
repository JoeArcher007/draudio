//! The graph viewer (`p`): a spectrogram of each file of an album, drawn to fit the screen by the
//! same code as the graphs `scan --graphs` saves. It's a picture where the terminal can show one,
//! through Sixel or kitty's protocol, and coloured blocks where it can't (`docs/SPEC.md` §7).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use draudio::sound::graph::{Colour, SMALLEST};
use draudio::text::printable;
use ratatui::Frame;
use ratatui::buffer::CellDiffOption;
use ratatui::crossterm::terminal::WindowSize;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use super::app::App;
use super::graphics::{Graphics, Protocol};
use super::heard::Heard;
use super::view;

/// Lines kept under the graph for what listening found. The graph's size can't depend on how
/// much is said, or it would have to be drawn again once the file had been heard.
const REPORT_ROWS: u16 = 6;
/// Columns left of a plot in blocks, for its frequencies.
const GUTTER: u16 = 5;
/// Drawings kept, so that going back to a file is instant. A screenful of Sixel can be 10 MB.
const KEPT: usize = 4;

pub struct GraphView {
    pub album: usize,
    pub files: Vec<PathBuf>,
    pub at: usize,
    /// Blocks even where pictures can be shown, because they were asked for.
    pub blocks: bool,
    /// What the grapher was last asked for, so that it isn't asked again while it works.
    pub asked: Option<Wanted>,
    /// What's come back, the newest last.
    drawn: VecDeque<Graphed>,
}

/// A drawing of a file, at a size and in a way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub path: PathBuf,
    pub how: How,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// A whole graph, `width` by `height` pixels, to fill `columns` by `rows` cells.
    Picture {
        protocol: Protocol,
        width: usize,
        height: usize,
        columns: u16,
        rows: u16,
    },
    /// The plot alone, in `columns` by `rows` cells of two pixels each, one above the other.
    Blocks { columns: u16, rows: u16 },
}

pub enum Drawing {
    /// What to send the terminal, once the cursor is where the picture's top left corner goes.
    Escapes(Vec<u8>),
    Blocks {
        /// Twice as many rows as there are cells, from the top.
        colours: Vec<Colour>,
        seconds: f64,
        top_hz: f64,
    },
}

pub struct Graphed {
    pub wanted: Wanted,
    pub drawing: Result<Drawing, String>,
    /// What listening found while the audio was decoded for the drawing.
    pub heard: Option<Heard>,
}

/// Where everything on the viewer's screen goes.
pub struct Areas {
    pub header: Rect,
    pub pane: Rect,
    /// Inside the pane's border, which the graph fills.
    pub inside: Rect,
    pub report: Rect,
    pub progress: Rect,
    pub keys: Rect,
}

/// The viewer's screen. Room for the progress of a job is always kept, so that one starting or
/// ending doesn't change the graph's size.
pub fn areas(area: Rect) -> Areas {
    let [header, pane, report, progress, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(REPORT_ROWS),
        Constraint::Length(2),
        Constraint::Length(1),
    ])
    .areas(area);
    Areas {
        header,
        pane,
        inside: pane.inner(ratatui::layout::Margin::new(1, 1)),
        report,
        progress,
        keys,
    }
}

/// The plot within the graph's area, when it's in blocks: room is left for its frequencies on the
/// left, and its times below.
fn plot_area(inside: Rect) -> Rect {
    Rect {
        x: inside.x + GUTTER.min(inside.width),
        y: inside.y,
        width: inside.width.saturating_sub(GUTTER),
        height: inside.height.saturating_sub(1),
    }
}

/// A cell's size in pixels: from the window's size where the terminal gives it, which stays right
/// when the font changes, or else from what it said at the start.
pub fn cell_pixels(window: Option<WindowSize>, graphics: &Graphics) -> Option<(u16, u16)> {
    let measured = window
        .filter(|window| {
            window.columns > 0 && window.rows > 0 && window.width > 0 && window.height > 0
        })
        .map(|window| (window.width / window.columns, window.height / window.rows))
        .filter(|&(width, height)| width > 0 && height > 0);
    measured.or(graphics.cell)
}

impl GraphView {
    pub fn new(album: usize, files: Vec<PathBuf>) -> GraphView {
        GraphView {
            album,
            files,
            at: 0,
            blocks: false,
            asked: None,
            drawn: VecDeque::new(),
        }
    }

    pub fn current(&self) -> &Path {
        &self.files[self.at]
    }

    /// Goes to another album's files, keeping what's been drawn of the last one.
    pub fn show_album(&mut self, album: usize, files: Vec<PathBuf>) {
        self.album = album;
        self.files = files;
        self.at = 0;
    }

    /// How the graph should be drawn in `inside` on this terminal: as a picture if one can be
    /// shown there and is big enough for a graph's labels, or else in blocks.
    pub fn how(&self, inside: Rect, graphics: &Graphics, cell: Option<(u16, u16)>) -> How {
        if let (false, Some((width, height))) = (self.blocks, cell)
            && graphics.protocol != Protocol::Blocks
        {
            let pixels_wide = usize::from(inside.width) * usize::from(width);
            let mut pixels_high = usize::from(inside.height) * usize::from(height);
            if graphics.protocol == Protocol::Sixel {
                // Sixel goes six rows at a time, and a picture a little short is better than one
                // that runs into the border.
                pixels_high -= pixels_high % 6;
            }
            if pixels_wide >= SMALLEST.width && pixels_high >= SMALLEST.height {
                return How::Picture {
                    protocol: graphics.protocol,
                    width: pixels_wide,
                    height: pixels_high,
                    columns: inside.width,
                    rows: inside.height,
                };
            }
        }
        let plot = plot_area(inside);
        How::Blocks {
            columns: plot.width,
            rows: plot.height,
        }
    }

    pub fn wanted(&self, how: How) -> Wanted {
        Wanted {
            path: self.current().to_path_buf(),
            how,
        }
    }

    /// The next file drawn the same way, so that it's ready when it's wanted.
    pub fn after(&self, how: How) -> Option<Wanted> {
        self.files.get(self.at + 1).map(|path| Wanted {
            path: path.clone(),
            how,
        })
    }

    pub fn drawing(&self, wanted: &Wanted) -> Option<&Result<Drawing, String>> {
        self.drawn
            .iter()
            .find(|graphed| graphed.wanted == *wanted)
            .map(|graphed| &graphed.drawing)
    }

    pub fn keep(&mut self, graphed: Graphed) {
        self.drawn.retain(|kept| kept.wanted != graphed.wanted);
        self.drawn.push_back(graphed);
        while self.drawn.len() > KEPT {
            self.drawn.pop_front();
        }
    }
}

fn quiet() -> Style {
    Style::new().fg(Color::DarkGray)
}

pub fn draw(frame: &mut Frame, app: &App, graph: &GraphView) {
    let areas = areas(frame.area());
    view::draw_header(frame, app, areas.header);
    let name = view::path_text(Path::new(graph.current().file_name().unwrap_or_default()));
    let wanted = app
        .graph_wanted
        .as_ref()
        .filter(|wanted| wanted.path == graph.current());
    let drawing = wanted.and_then(|wanted| graph.drawing(wanted));
    let how = match wanted.map(|wanted| wanted.how) {
        Some(How::Picture { protocol, .. }) => protocol.name(),
        _ => Protocol::Blocks.name(),
    };
    let state = if drawing.is_none() {
        " · drawing…"
    } else {
        ""
    };
    let title = format!(
        " Graph {} of {} · {} · {name} ",
        graph.at + 1,
        graph.files.len(),
        app.name(graph.album)
    );
    let block = Block::bordered()
        .title(view::fit(
            &title,
            usize::from(areas.pane.width.saturating_sub(4)),
        ))
        .title_bottom(Line::from(format!(" {how}{state} ")).right_aligned())
        .border_style(Style::new().fg(Color::Cyan));
    frame.render_widget(block, areas.pane);
    let inside = areas.inside;
    match drawing {
        Some(Ok(Drawing::Escapes(_))) => {
            // The picture is sent after the frame, so nothing should be drawn underneath it.
            for y in inside.top()..inside.bottom() {
                for x in inside.left()..inside.right() {
                    frame.buffer_mut()[(x, y)].set_diff_option(CellDiffOption::Skip);
                }
            }
        }
        Some(Ok(Drawing::Blocks {
            colours,
            seconds,
            top_hz,
        })) => draw_blocks(frame, inside, colours, *seconds, *top_hz),
        Some(Err(error)) => {
            let text = Paragraph::new(format!("No graph: {}", printable(error)))
                .style(Style::new().fg(Color::Red))
                .wrap(Wrap { trim: false });
            frame.render_widget(text, inside);
        }
        None => {
            let [middle] = Layout::vertical([Constraint::Length(1)])
                .flex(ratatui::layout::Flex::Center)
                .areas(inside);
            let text = Line::styled(format!("Drawing the graph of {name}…"), quiet()).centered();
            frame.render_widget(text, middle);
        }
    }
    draw_report(frame, app, graph, areas.report);
    if app.job.is_some() {
        view::draw_progress(frame, app, areas.progress);
    }
    draw_keys(frame, app, areas.keys);
}

/// The plot in blocks: each cell two pixels, the top one in front and the bottom one behind a `▀`.
fn draw_blocks(frame: &mut Frame, inside: Rect, colours: &[Colour], seconds: f64, top_hz: f64) {
    let plot = plot_area(inside);
    let (columns, rows) = (usize::from(plot.width), usize::from(plot.height));
    if colours.len() < columns * rows * 2 || columns == 0 || rows == 0 {
        return;
    }
    let rgb = |[r, g, b]: Colour| Color::Rgb(r, g, b);
    let buffer = frame.buffer_mut();
    for row in 0..rows {
        for column in 0..columns {
            let top = colours[row * 2 * columns + column];
            let bottom = colours[(row * 2 + 1) * columns + column];
            let cell = &mut buffer[(plot.x + column as u16, plot.y + row as u16)];
            cell.set_symbol("▀").set_fg(rgb(top)).set_bg(rgb(bottom));
        }
    }
    // Frequencies, as far apart as there's room for.
    let rows_per_khz = rows as f64 / (top_hz / 1000.0);
    let step = [1u32, 2, 5, 10, 20, 50]
        .into_iter()
        .find(|&step| f64::from(step) * rows_per_khz >= 2.0)
        .unwrap_or(100);
    let mut khz = 0;
    while f64::from(khz) * 1000.0 <= top_hz {
        let up = (f64::from(khz) * 1000.0 / top_hz * rows as f64) as usize;
        let row = rows - 1 - up.min(rows - 1);
        let label = format!("{khz:>3} ┤");
        buffer.set_string(
            inside.x,
            plot.y + row as u16,
            view::fit(&label, usize::from(GUTTER)),
            quiet(),
        );
        khz += step;
    }
    let bottom = inside.y + inside.height.saturating_sub(1);
    buffer.set_string(inside.x, bottom, "kHz", quiet());
    // Times, at least eight columns apart, each starting where its moment is.
    if seconds > 0.0 {
        const STEPS: [f64; 12] = [
            1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0,
        ];
        let step = STEPS
            .into_iter()
            .find(|step| seconds / step <= (columns / 8).max(1) as f64)
            .unwrap_or(7200.0);
        let mut time = 0.0;
        let mut free_from = 0;
        while time <= seconds {
            let column = (time / seconds * columns as f64) as usize;
            let whole = time as u64;
            let label = format!("{}:{:02}", whole / 60, whole % 60);
            if column >= free_from && column + label.len() <= columns {
                buffer.set_string(plot.x + column as u16, bottom, &label, quiet());
                free_from = column + label.len() + 1;
            }
            time += step;
        }
    }
}

/// What listening found in the file, under its graph.
fn draw_report(frame: &mut Frame, app: &App, graph: &GraphView, area: Rect) {
    let width = usize::from(area.width);
    let mut lines = Vec::new();
    match app.albums[graph.album].heard.get(graph.current()) {
        Some(heard) => {
            let shown: Vec<_> = if app.whole_report {
                heard.lines.iter().collect()
            } else {
                heard.standing_out().collect()
            };
            if shown.is_empty() {
                lines.push(Line::styled(
                    "Nothing stands out. v shows the whole report",
                    quiet(),
                ));
            }
            for (said, line) in shown {
                for part in view::wrapped(line, " ", width) {
                    lines.push(Line::styled(part, view::said_tone(*said)));
                }
            }
        }
        None => lines.push(Line::styled(" Listening…", quiet())),
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_keys(frame: &mut Frame, app: &App, area: Rect) {
    let mut keys = vec![("← →", "file"), ("↑ ↓", "album"), ("v", "report")];
    if app.graphics.protocol != Protocol::Blocks {
        keys.push(("b", "blocks or picture"));
    }
    keys.push(("esc", "back"));
    let mut spans = Vec::new();
    for (key, what) in keys {
        spans.push(Span::styled(format!(" {key} "), Style::new().reversed()));
        spans.push(Span::raw(format!(" {what}  ")));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Said;
    use crate::tui::app::Overlay;
    use crate::tui::app::tests::{app, press};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::KeyCode;

    /// The frame as drawn. The terminal's copy wouldn't do: cells left for a picture never
    /// reach it, which is the point of them.
    fn drawn(app: &App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| view::draw(frame, app))
            .unwrap()
            .buffer
            .clone()
    }

    fn text_of(buffer: &Buffer) -> String {
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    /// The TUI with the viewer open on Brackish's album, and a drawing of its first file made.
    fn viewing(how: impl Fn(&GraphView, Rect) -> How, drawing: Drawing) -> App {
        let mut app = app();
        app.env.decoders.ffmpeg = Some("ffmpeg".to_string());
        press(&mut app, KeyCode::Char('p'));
        let Overlay::Graph(graph) = &mut app.overlay else {
            panic!()
        };
        let wanted = graph.wanted(how(graph, areas(Rect::new(0, 0, 100, 40)).inside));
        graph.keep(Graphed {
            wanted: wanted.clone(),
            drawing: Ok(drawing),
            heard: None,
        });
        app.graph_wanted = Some(wanted);
        let album = graph.album;
        let path = graph.current().to_path_buf();
        let heard = Heard {
            lines: vec![
                (
                    Said::Measured,
                    "44.1 kHz, 2 channels, 2:05 of audio".to_string(),
                ),
                (
                    Said::Finding,
                    "lossy: frequencies stop at 16.1 kHz".to_string(),
                ),
            ],
            marks: vec!["lossy"],
        };
        app.albums[album].heard.insert(path, heard);
        app
    }

    #[test]
    fn blocks_are_two_pixels_a_cell_with_their_frequencies_and_times() {
        let blocks = |graph: &GraphView, inside: Rect| graph.how(inside, &Graphics::blocks(), None);
        let How::Blocks { columns, rows } =
            blocks(&view(1), areas(Rect::new(0, 0, 100, 40)).inside)
        else {
            panic!()
        };
        let (columns, rows) = (usize::from(columns), usize::from(rows));
        // Red above and blue below in every cell.
        let colours = (0..rows * 2)
            .flat_map(|row| {
                std::iter::repeat_n(
                    if row % 2 == 0 {
                        [255, 0, 0]
                    } else {
                        [0, 0, 255]
                    },
                    columns,
                )
            })
            .collect();
        let app = viewing(
            blocks,
            Drawing::Blocks {
                colours,
                seconds: 125.0,
                top_hz: 22050.0,
            },
        );
        let buffer = drawn(&app, 100, 40);
        let text = text_of(&buffer);
        assert!(
            text.contains("Graph 1 of 2 · Brackish · Lowlands · 01.flac"),
            "{text}"
        );
        assert!(text.contains(" blocks "));
        let inside = areas(buffer.area).inside;
        let cell = &buffer[(inside.x + GUTTER + 3, inside.y + 2)];
        assert_eq!(
            (cell.symbol(), cell.fg, cell.bg),
            ("▀", Color::Rgb(255, 0, 0), Color::Rgb(0, 0, 255))
        );
        assert!(text.contains(" 20 ┤") && text.contains("  0 ┤"), "{text}");
        assert!(
            text.contains("kHz") && text.contains("0:00") && text.contains("2:00"),
            "{text}"
        );
        assert!(text.contains("lossy: frequencies stop at 16.1 kHz"));
        assert!(
            text.contains("44.1 kHz, 2 channels"),
            "the whole report is shown"
        );
        assert!(text.contains("← →"));
    }

    #[test]
    fn a_picture_has_its_cells_left_alone_for_it() {
        let sixel = Graphics {
            protocol: Protocol::Sixel,
            cell: Some((10, 20)),
        };
        let picture = |graph: &GraphView, inside: Rect| graph.how(inside, &sixel, sixel.cell);
        let mut app = viewing(picture, Drawing::Escapes(b"\x1bPq\x1b\\".to_vec()));
        app.graphics = sixel;
        let buffer = drawn(&app, 100, 40);
        let inside = areas(buffer.area).inside;
        for (x, y) in [
            (inside.x, inside.y),
            (inside.right() - 1, inside.bottom() - 1),
        ] {
            assert_eq!(buffer[(x, y)].diff_option, CellDiffOption::Skip);
        }
        assert_eq!(
            buffer[(inside.x - 1, inside.y)].diff_option,
            CellDiffOption::None,
            "the border is drawn"
        );
        let text = text_of(&buffer);
        assert!(text.contains(" sixel "));
        assert!(text.contains(" b  blocks or picture"));
        // With the rest of the report hidden, only what stands out is left.
        press(&mut app, KeyCode::Char('v'));
        let text = text_of(&drawn(&app, 100, 40));
        assert!(text.contains("lossy: frequencies") && !text.contains("2 channels"));
    }

    #[test]
    fn until_the_drawing_comes_it_says_so() {
        let mut app = app();
        app.env.decoders.ffmpeg = Some("ffmpeg".to_string());
        press(&mut app, KeyCode::Char('p'));
        let Overlay::Graph(graph) = &app.overlay else {
            panic!()
        };
        app.graph_wanted = Some(graph.wanted(How::Blocks {
            columns: 10,
            rows: 4,
        }));
        let text = text_of(&drawn(&app, 100, 40));
        assert!(text.contains("Drawing the graph of 01.flac…"), "{text}");
        assert!(text.contains("blocks · drawing…"));
        assert!(text.contains("Listening…"));
    }

    fn view(files: usize) -> GraphView {
        GraphView::new(
            0,
            (0..files)
                .map(|n| PathBuf::from(format!("{n:02}.flac")))
                .collect(),
        )
    }

    #[test]
    fn a_picture_fills_the_cells_and_sixel_keeps_to_whole_bands() {
        let inside = Rect::new(1, 2, 100, 40);
        let sixel = Graphics {
            protocol: Protocol::Sixel,
            cell: Some((10, 21)),
        };
        assert_eq!(
            view(2).how(inside, &sixel, sixel.cell),
            How::Picture {
                protocol: Protocol::Sixel,
                width: 1000,
                height: 840,
                columns: 100,
                rows: 40,
            }
        );
        let kitty = Graphics {
            protocol: Protocol::Kitty,
            cell: Some((9, 19)),
        };
        assert!(matches!(
            view(2).how(inside, &kitty, kitty.cell),
            How::Picture {
                width: 900,
                height: 760,
                ..
            }
        ));
    }

    #[test]
    fn blocks_are_drawn_where_a_picture_cant_be_or_isnt_wanted() {
        let inside = Rect::new(1, 2, 100, 40);
        let blocks = How::Blocks {
            columns: 95,
            rows: 39,
        };
        assert_eq!(
            view(1).how(inside, &Graphics::blocks(), Some((10, 20))),
            blocks
        );
        let sixel = Graphics {
            protocol: Protocol::Sixel,
            cell: None,
        };
        // No size in pixels, so nothing to draw a picture to.
        assert_eq!(view(1).how(inside, &sixel, None), blocks);
        // Too small for a graph's labels.
        assert_eq!(
            view(1).how(Rect::new(0, 0, 60, 10), &sixel, Some((10, 20))),
            How::Blocks {
                columns: 55,
                rows: 9
            }
        );
        let mut asked = view(1);
        asked.blocks = true;
        assert_eq!(asked.how(inside, &sixel, Some((10, 20))), blocks);
    }

    #[test]
    fn the_window_size_beats_what_was_said_at_the_start() {
        let graphics = Graphics {
            protocol: Protocol::Sixel,
            cell: Some((8, 16)),
        };
        let window = WindowSize {
            rows: 50,
            columns: 200,
            width: 2000,
            height: 1100,
        };
        let unknown = WindowSize {
            width: 0,
            height: 0,
            ..window
        };
        assert_eq!(cell_pixels(Some(window), &graphics), Some((10, 22)));
        assert_eq!(cell_pixels(Some(unknown), &graphics), Some((8, 16)));
        assert_eq!(cell_pixels(None, &Graphics::blocks()), None);
    }

    #[test]
    fn drawings_are_kept_a_few_at_a_time_and_found_again() {
        let mut graph = view(8);
        let how = How::Blocks {
            columns: 10,
            rows: 5,
        };
        for at in 0..6 {
            graph.at = at;
            let wanted = graph.wanted(how);
            graph.keep(Graphed {
                wanted,
                drawing: Err(format!("{at}")),
                heard: None,
            });
        }
        graph.at = 5;
        assert!(matches!(graph.drawing(&graph.wanted(how)), Some(Err(said)) if said == "5"));
        graph.at = 1;
        assert!(
            graph.drawing(&graph.wanted(how)).is_none(),
            "only {KEPT} are kept"
        );
        assert_eq!(
            graph.after(how).map(|next| next.path),
            Some(PathBuf::from("02.flac"))
        );
        graph.at = 7;
        assert_eq!(graph.after(how), None);
    }
}
