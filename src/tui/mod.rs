//! The TUI (`docs/SPEC.md` §7): pick albums, *Calculate*, review old → new values, *Save*. It runs
//! the same two stages as `scan`, `prepare` and then `commit`, so what it shows is what gets written,
//! with the same journal, proof and run record.

mod app;
mod compared;
mod graph_view;
mod graphics;
mod heard;
mod runs;
mod settings_screen;
mod view;
mod work;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use draudio::health::Decoders;
use draudio::rsgain;
use draudio::settings::{Layers, Settings};
use draudio::text::shown;
use draudio::xdg;

use crate::{Note, find_decoders, load_layers_noting, ready_journal};

/// Everything the settings decide: what's in effect, where it came from, and the tools they name.
pub struct Env {
    pub config: Option<PathBuf>,
    pub layers: Layers,
    /// In effect, with `rsgain_command` chosen the way `scan` chooses it.
    pub settings: Settings,
    /// rsgain's version, or why it can't be used.
    pub rsgain: Result<String, String>,
    pub decoders: Decoders,
    /// What was found of rsgain and the decoders, and what that means, a line each.
    pub tools: Vec<String>,
}

impl Env {
    /// The settings and tools. `note` hears of settings files that can't be read; what's found
    /// of the tools is kept in `tools`.
    pub fn load(config: Option<&Path>, note: Note) -> Result<Env, String> {
        let layers = load_layers_noting(config, note)?;
        let settings = Settings {
            rsgain_command: rsgain::choose(&layers.settings.rsgain_command),
            ..layers.settings.clone()
        };
        let rsgain = rsgain::check(&settings).map_err(|error| error.to_string());
        let mut tools = vec![match &rsgain {
            Ok(version) => format!(
                "Using {version} ({})",
                shown(Path::new(&settings.rsgain_command))
            ),
            Err(error) => format!("Can't calculate: {error}"),
        }];
        let decoders = if settings.check_health {
            find_decoders(&settings, false, &mut |line| tools.push(line))
        } else {
            tools.push(
                "check_health is off, so files aren't checked before they're written".to_string(),
            );
            Decoders::default()
        };
        Ok(Env {
            config: config.map(Path::to_path_buf),
            layers,
            settings,
            rsgain,
            decoders,
            tools,
        })
    }
}

/// Asks the terminal to report clicks and the wheel, in SGR's form, which has no limit on where.
/// Movement isn't asked for: it would only wake the screen to draw it again.
const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1000l";

/// Gives the terminal back as it was: the mouse its own again, then the screen.
pub fn restore() {
    let mut out = io::stdout();
    let _ = out.write_all(MOUSE_OFF);
    let _ = out.flush();
    ratatui::restore();
}

/// Opens the TUI on `paths`, or on the user's Music folder if there are none.
pub fn run(paths: Vec<PathBuf>, config: Option<&Path>) -> ExitCode {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        complain!("draudio: the TUI needs a terminal. For unattended runs, use `draudio scan`");
        return ExitCode::from(2);
    }
    let paths = if paths.is_empty() {
        match xdg::music_dir() {
            Some(music) => vec![music],
            None => {
                complain!("draudio: there's no Music folder to open, so name a folder of music");
                return ExitCode::FAILURE;
            }
        }
    } else {
        paths
    };

    // Everything that has to be right before the screen opens, said again in its log.
    let mut notes = Vec::new();
    let env = match Env::load(config, &mut |line| notes.push(line)) {
        Ok(env) => env,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    notes.extend(env.tools.iter().cloned());
    let journal = match ready_journal(&mut |line| notes.push(line)) {
        Ok(journal) => Arc::new(journal),
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(error) => {
            complain!("draudio: the terminal can't be set up: {error}");
            return ExitCode::FAILURE;
        }
    };
    // Asked with the screen in raw mode, so that the answers aren't shown, and before anything
    // reads keys, so that nothing takes them for keys.
    let graphics = graphics::Graphics::detect();
    // After that, so that no click is taken for an answer. A panic gives the mouse back too,
    // before ratatui's own hook gives back the screen.
    let screen_back = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = io::stdout().write_all(MOUSE_OFF);
        screen_back(info);
    }));
    let mut out = io::stdout();
    if let Err(error) = out.write_all(MOUSE_ON).and_then(|()| out.flush()) {
        notes.push(format!("The mouse can't be used: {error}"));
    }
    let mut app = app::App::new(env, journal, paths, notes, graphics);
    let result = app.run(&mut terminal);
    restore();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain!("draudio: {error}");
            ExitCode::FAILURE
        }
    }
}
