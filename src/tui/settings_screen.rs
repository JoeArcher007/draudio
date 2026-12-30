//! The settings screen: every setting in its group, with its value and where that value comes
//! from. A change goes through the same code as `draudio settings set`, so it edits one line of the
//! user's own file, is read back to prove it, and is put back if the settings then don't load.

use draudio::settings::{self, Described, GROUPS, Group, Kind, written};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use toml::Value;

use super::Env;
use crate::{change_setting, import_picard, restore_defaults};

pub enum Outcome {
    Stay,
    Close,
    /// The settings file changed, and these lines say how.
    Changed(Vec<String>),
}

pub struct Entry {
    pub group: &'static Group,
    pub option: &'static Described,
    pub key: String,
}

pub struct SettingsScreen {
    pub entries: Vec<Entry>,
    pub cursor: usize,
    /// Text being typed for the setting under the cursor.
    pub input: Option<String>,
    /// What the last change said, or why it couldn't be made.
    pub message: Vec<String>,
    pub confirming_defaults: bool,
}

impl SettingsScreen {
    pub fn new(_env: &Env) -> SettingsScreen {
        let entries = GROUPS
            .iter()
            .flat_map(|group| {
                group.options.iter().map(move |option| Entry {
                    group,
                    option,
                    key: option.key(group),
                })
            })
            .collect();
        SettingsScreen {
            entries,
            cursor: 0,
            input: None,
            message: Vec::new(),
            confirming_defaults: false,
        }
    }

    pub fn current(&self) -> &Entry {
        &self.entries[self.cursor]
    }

    /// Moves the cursor `by` settings, as the wheel does.
    pub fn step(&mut self, by: isize) {
        let last = self.entries.len().saturating_sub(1) as isize;
        self.cursor = (self.cursor as isize + by).clamp(0, last) as usize;
    }

    pub fn key(&mut self, key: KeyEvent, env: &Env) -> Outcome {
        if self.confirming_defaults {
            self.confirming_defaults = false;
            if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                return self.change(env, |config, note| restore_defaults(config, note));
            }
            self.message = vec!["Nothing was changed".to_string()];
            return Outcome::Stay;
        }
        if let Some(input) = &mut self.input {
            match key.code {
                KeyCode::Esc => self.input = None,
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) => input.push(c),
                KeyCode::Enter => {
                    let text = self.input.take().unwrap_or_default();
                    let entry = self.current();
                    let key = entry.key.clone();
                    let value = if text.trim().is_empty() && entry.option.unset().is_some() {
                        None
                    } else {
                        match settings::value_from_text(&key, text.trim()) {
                            Ok(value) => Some(value),
                            Err(error) => {
                                self.message = vec![error];
                                return Outcome::Stay;
                            }
                        }
                    };
                    return self.change(env, |config, note| {
                        change_setting(config, &key, value.as_ref(), note)
                    });
                }
                _ => {}
            }
            return Outcome::Stay;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 's') => return Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(self.entries.len() - 1)
            }
            KeyCode::Home | KeyCode::Char('g') => self.cursor = 0,
            KeyCode::End | KeyCode::Char('G') => self.cursor = self.entries.len() - 1,
            KeyCode::Enter | KeyCode::Char(' ') => return self.edit(env),
            KeyCode::Char('r') => {
                let key = self.current().key.clone();
                return self.change(env, |config, note| change_setting(config, &key, None, note));
            }
            KeyCode::Char('D') => {
                self.confirming_defaults = true;
                self.message = vec![
                    "Put every setting back to its default? Your settings file keeps its \
                     comments. y to do it, anything else to leave them"
                        .to_string(),
                ];
            }
            KeyCode::Char('p') => {
                return self.change(env, |config, note| import_picard(config, None, note));
            }
            _ => {}
        }
        Outcome::Stay
    }

    /// Enter on a setting: a switch turns over, a choice moves to the next one, and anything
    /// else is typed.
    fn edit(&mut self, env: &Env) -> Outcome {
        let entry = self.current();
        let key = entry.key.clone();
        let now = env.layers.settings.value_of(&key);
        let next = match (entry.option.kind, &now) {
            (Kind::Switch, Some(Value::Boolean(on))) => Value::Boolean(!on),
            (Kind::Choice(choices), Some(Value::String(chosen))) => {
                let at = choices
                    .iter()
                    .position(|choice| choice == chosen)
                    .unwrap_or(0);
                Value::String(choices[(at + 1) % choices.len()].to_string())
            }
            _ => {
                self.input = Some(match &now {
                    Some(Value::String(text)) => text.clone(),
                    Some(value) => written(value),
                    None => String::new(),
                });
                return Outcome::Stay;
            }
        };
        self.change(env, |config, note| {
            change_setting(config, &key, Some(&next), note)
        })
    }

    fn change(
        &mut self,
        env: &Env,
        how: impl FnOnce(Option<&std::path::Path>, crate::Note) -> Result<(), String>,
    ) -> Outcome {
        let mut notes = Vec::new();
        let result = how(env.config.as_deref(), &mut |line| notes.push(line));
        match result {
            Ok(()) => {
                self.message = notes.clone();
                Outcome::Changed(notes)
            }
            Err(error) => {
                notes.push(error);
                self.message = notes;
                Outcome::Stay
            }
        }
    }
}

/// A setting's value as the screen shows it.
pub fn shown_value(env: &Env, entry: &Entry) -> String {
    match env.layers.settings.value_of(&entry.key) {
        Some(Value::String(text)) => text,
        Some(value) => written(&value),
        None => entry.option.unset().unwrap_or("unset").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::tests::env;

    #[test]
    fn every_setting_is_listed_once_in_the_files_order() {
        let screen = SettingsScreen::new(&env());
        let keys: Vec<&str> = screen
            .entries
            .iter()
            .map(|entry| entry.key.as_str())
            .collect();
        assert_eq!(keys.first(), Some(&"rsgain_command"));
        assert!(keys.contains(&"opus.mode"));
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), keys.len());
        let count: usize = GROUPS.iter().map(|group| group.options.len()).sum();
        assert_eq!(keys.len(), count);
    }

    #[test]
    fn values_show_as_the_file_would_have_them() {
        let env = env();
        let screen = SettingsScreen::new(&env);
        let value = |key: &str| {
            let entry = screen
                .entries
                .iter()
                .find(|entry| entry.key == key)
                .unwrap();
            shown_value(&env, entry)
        };
        assert_eq!(value("album_tags"), "true");
        assert_eq!(value("skip_damaged"), "album");
        assert_eq!(value("target_loudness"), "-18");
        assert_eq!(value("rsgain_command"), "rsgain");
    }
}
