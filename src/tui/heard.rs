//! What listening to a file found: inspect's report on it (`docs/SPEC.md` §9), as the TUI shows
//! it. The wording is `inspect_report`'s, the same as `draudio inspect` prints.

use std::path::Path;

use draudio::health::Examined;
use draudio::text::printable;

use crate::{RIP_LOG, Said, inspect_report};

/// The mark of a file whose rip log says it isn't the audio that was ripped.
const NOT_AS_RIPPED: &str = "not as ripped";

pub struct Heard {
    /// The report, a line at a time, each with what it's about.
    pub lines: Vec<(Said, String)>,
    /// What stands out, a word each: "damaged", "lossy", "upsampled", "silent" or "unreadable".
    pub marks: Vec<&'static str>,
}

impl Heard {
    /// What was heard in a file, and where its graph was saved, if it was.
    pub fn of(path: &Path, examined: &Examined, graph: Option<&Path>) -> Heard {
        let lines = inspect_report(path, examined, graph, None)
            .into_iter()
            .map(|(said, line)| (said, printable(&line)))
            .collect();
        let mut marks = Vec::new();
        if !examined.health.0.is_empty() {
            marks.push("damaged");
        }
        for finding in examined.findings(path) {
            if let Some(label) = finding.label()
                && !marks.contains(&label)
            {
                marks.push(label);
            }
        }
        Heard { lines, marks }
    }

    /// Puts what the rip log beside the file says of it last, in place of anything said before.
    pub fn with_rip(&mut self, rip: Option<&(Said, String)>) {
        self.lines.retain(|(_, line)| !line.starts_with(RIP_LOG));
        self.marks.retain(|mark| *mark != NOT_AS_RIPPED);
        if let Some((said, line)) = rip {
            self.lines.push((*said, printable(line)));
            if *said == Said::Finding {
                self.marks.push(NOT_AS_RIPPED);
            }
        }
    }

    /// A format there's no decoder for here: Monkey's Audio, Musepack and TAK.
    pub fn not_covered() -> Heard {
        Heard {
            lines: vec![(
                Said::Measured,
                "Not covered yet: there's nothing here to decode this format".to_string(),
            )],
            marks: Vec::new(),
        }
    }

    pub fn unreadable(error: &str) -> Heard {
        Heard {
            lines: vec![(Said::Damaged, printable(&format!("unreadable: {error}")))],
            marks: vec!["unreadable"],
        }
    }

    /// The lines that stand out, which is all that's shown with the rest of the report hidden.
    pub fn standing_out(&self) -> impl Iterator<Item = &(Said, String)> {
        self.lines
            .iter()
            .filter(|(said, _)| matches!(said, Said::Damaged | Said::Finding))
    }
}

/// What stands out in a set of files, like "2 lossy, 1 damaged", with each file counted once for
/// each word, and whether any of it is damage.
pub fn summary<'a>(heard: impl Iterator<Item = &'a Heard>) -> Option<(String, bool)> {
    const ORDER: [&str; 6] = [
        "damaged",
        "unreadable",
        "silent",
        "lossy",
        "upsampled",
        NOT_AS_RIPPED,
    ];
    let mut counts = [0; ORDER.len()];
    for file in heard {
        for mark in &file.marks {
            if let Some(at) = ORDER.iter().position(|word| word == mark) {
                counts[at] += 1;
            }
        }
    }
    let said: Vec<String> = ORDER
        .iter()
        .zip(counts)
        .filter(|(_, count)| *count > 0)
        .map(|(word, count)| format!("{count} {word}"))
        .collect();
    let bad = counts[0] + counts[1] > 0;
    (!said.is_empty()).then(|| (said.join(", "), bad))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(marks: &[&'static str]) -> Heard {
        Heard {
            lines: Vec::new(),
            marks: marks.to_vec(),
        }
    }

    #[test]
    fn a_rip_log_s_line_comes_last_and_replaces_one_before() {
        let mut heard = Heard {
            lines: vec![(Said::Measured, "44.1 kHz".to_string())],
            marks: vec!["lossy"],
        };
        let not = (Said::Finding, "Rip log: not the rip".to_string());
        heard.with_rip(Some(&not));
        heard.with_rip(Some(&not));
        assert_eq!(heard.lines.len(), 2);
        assert_eq!(heard.marks, ["lossy", "not as ripped"]);
        let proved = (Said::Whole, "Rip log: bit for bit as ripped".to_string());
        heard.with_rip(Some(&proved));
        assert_eq!(heard.lines.last(), Some(&proved));
        assert_eq!(heard.lines.len(), 2);
        assert_eq!(heard.marks, ["lossy"]);
        heard.with_rip(None);
        assert_eq!(heard.lines.len(), 1);
    }

    #[test]
    fn a_summary_counts_each_file_once_a_word_with_damage_first() {
        let files = [
            marked(&["lossy"]),
            marked(&["damaged", "lossy"]),
            marked(&[]),
        ];
        assert_eq!(
            summary(files.iter()),
            Some(("1 damaged, 2 lossy".to_string(), true))
        );
        assert_eq!(
            summary([marked(&["upsampled"])].iter()),
            Some(("1 upsampled".to_string(), false))
        );
        assert_eq!(summary([marked(&[])].iter()), None);
    }

    #[test]
    fn only_damage_and_findings_stand_out() {
        let heard = Heard {
            lines: vec![
                (Said::Measured, "44.1 kHz".to_string()),
                (Said::Whole, "Whole".to_string()),
                (Said::Finding, "lossy: the mark".to_string()),
                (Said::Damaged, "damaged: a hole".to_string()),
            ],
            marks: vec!["damaged", "lossy"],
        };
        let out: Vec<&str> = heard
            .standing_out()
            .map(|(_, line)| line.as_str())
            .collect();
        assert_eq!(out, ["lossy: the mark", "damaged: a hole"]);
        assert_eq!(
            Heard::unreadable("gone\u{1b}").lines[0].1,
            "unreadable: gone\\u{1b}"
        );
    }
}
