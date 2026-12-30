//! Dr. Audiofile's version: the release commit's time in UTC, `yyyy.mm.ddhhmm` (docs/SPEC.md
//! §11). Cargo refuses a number with leading zeros, so `Cargo.toml` has `2026.1.50907` for what
//! everyone is shown as `2026.01.050907`.

use std::sync::LazyLock;

static SHOWN: LazyLock<String> = LazyLock::new(|| padded(env!("CARGO_PKG_VERSION")));

/// The version as people see it.
pub fn shown() -> &'static str {
    &SHOWN
}

/// Cargo's three numbers with their zeros back, or as they are if they aren't a release's time.
fn padded(cargo: &str) -> String {
    let numbers: Vec<u32> = cargo.split('.').filter_map(|n| n.parse().ok()).collect();
    match numbers[..] {
        [year, month, minute] if year >= 2026 => format!("{year}.{month:02}.{minute:06}"),
        _ => cargo.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::padded;

    #[test]
    fn a_release_s_time_gets_its_zeros_back() {
        assert_eq!(padded("2026.1.50907"), "2026.01.050907");
        assert_eq!(padded("2026.11.171430"), "2026.11.171430");
        // The first of the month, at midnight and at seven minutes past.
        assert_eq!(padded("2027.3.10000"), "2027.03.010000");
        assert_eq!(padded("2027.3.10007"), "2027.03.010007");
        assert_eq!(padded("0.1.0"), "0.1.0");
    }
}
