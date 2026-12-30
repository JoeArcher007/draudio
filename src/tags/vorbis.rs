//! Vorbis comments, which FLAC and everything in Ogg use.

use super::{Change, Stored};
use crate::values::RG_TAGS;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comments {
    vendor: Vec<u8>,
    /// Raw `KEY=value` entries, in order. Bytes we don't manage are never decoded.
    entries: Vec<Vec<u8>>,
}

fn key_of(entry: &[u8]) -> &[u8] {
    let end = entry.iter().position(|&b| b == b'=').unwrap_or(entry.len());
    &entry[..end]
}

fn value_of(entry: &[u8]) -> String {
    let start = key_of(entry).len() + 1;
    String::from_utf8_lossy(entry.get(start..).unwrap_or_default()).into_owned()
}

impl Comments {
    /// The comments at the start of `body`, and how many bytes they took up, since what follows
    /// them depends on the format. None if they don't add up.
    pub fn parse(body: &[u8]) -> Option<(Comments, usize)> {
        let mut at = 0usize;
        let mut next = |len: usize| -> Option<&[u8]> {
            let bytes = body.get(at..at.checked_add(len)?)?;
            at += len;
            Some(bytes)
        };
        let length = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap()) as usize;

        let vendor_len = length(next(4)?);
        let vendor = next(vendor_len)?.to_vec();
        let count = length(next(4)?);
        let mut entries = Vec::new();
        for _ in 0..count {
            let len = length(next(4)?);
            entries.push(next(len)?.to_vec());
        }
        Some((Comments { vendor, entries }, at))
    }

    pub fn field(&self, name: &str) -> String {
        self.entries
            .iter()
            .find(|entry| key_of(entry).eq_ignore_ascii_case(name.as_bytes()))
            .map(|entry| value_of(entry))
            .unwrap_or_default()
    }

    /// Every gain tag in the file, in any letter case.
    pub fn stored(&self) -> Vec<Stored> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let key = std::str::from_utf8(key_of(entry)).ok()?;
                RG_TAGS
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
                    .then(|| Stored {
                        key: key.to_string(),
                        value: value_of(entry),
                    })
            })
            .collect()
    }

    /// Add a comment if there isn't one with this key. True if it did.
    pub fn add(&mut self, key: &str, value: &str) -> bool {
        let held = |entry: &Vec<u8>| key_of(entry).eq_ignore_ascii_case(key.as_bytes());
        let add = !value.is_empty() && !self.entries.iter().any(held);
        if add {
            self.entries.push(format!("{key}={value}").into_bytes());
        }
        add
    }

    /// The comments as bytes, once `changes` are made.
    pub fn render(&self, changes: &[Change]) -> Vec<u8> {
        let changed = |entry: &&Vec<u8>| {
            changes
                .iter()
                .any(|change| key_of(entry).eq_ignore_ascii_case(change.name.as_bytes()))
        };
        let added = changes.iter().filter_map(|change| {
            let value = change.new.as_ref()?;
            Some(format!("{}={value}", change.name.to_ascii_uppercase()).into_bytes())
        });
        let entries: Vec<Vec<u8>> = self
            .entries
            .iter()
            .filter(|entry| !changed(entry))
            .cloned()
            .chain(added)
            .collect();

        let mut body = Vec::new();
        body.extend_from_slice(&(self.vendor.len() as u32).to_le_bytes());
        body.extend_from_slice(&self.vendor);
        body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for entry in entries {
            body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            body.extend_from_slice(&entry);
        }
        body
    }
}
