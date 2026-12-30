//! Dr. Audiofile (`draudio`): checks that music files are whole and genuine, and writes their
//! ReplayGain tags by each format's standard, with rsgain doing the measuring.
//! `docs/SPEC.md` is the contract.

pub mod attributes;
pub mod compare;
pub mod content;
pub mod grouping;
pub mod health;
pub mod journal;
pub mod library;
pub mod medic;
pub mod record;
pub mod riplog;
pub mod rsgain;
pub mod scan;
pub mod settings;
pub mod sound;
pub mod tags;
pub mod text;
pub mod tools;
pub mod undo;
pub mod values;
pub mod version;
pub mod xdg;
