//! Report thresholds and cleanup hints. The caller checks trash locations and tags.
use crate::tree::{Kind, Measure};
/// The most entries one section may list.
pub const MAX_TOP: usize = 10_000;

const DAY: i64 = 24 * 60 * 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Options {
    /// Entries per section.
    pub top: usize,
    /// A file unmodified for this many days is stale.
    pub stale_days: u64,
    /// The smallest file the file sections list.
    pub min_size: u64,
    pub measure: Measure,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            top: 20,
            stale_days: 365,
            min_size: 1024 * 1024,
            measure: Measure::Allocated,
        }
    }
}

/// Why a directory is a cleanup candidate: each names content its owner
/// usually recreates or has already discarded. They are heuristics, by
/// name or tag, for a reader to check before deleting.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Reason {
    /// Holds a `CACHEDIR.TAG` with the standard signature (Cargo's
    /// `target`, pytest's and mypy's caches, ccache among others).
    CacheTag,
    NodeModules,
    PyCache,
    /// A directory named `.cache` at any depth, the XDG cache home among
    /// them.
    CacheDir,
    /// The XDG trash at its default place, `.local/share/Trash`.
    Trash,
}

impl Reason {
    pub fn key(self) -> &'static str {
        match self {
            Reason::CacheTag => "cachedir-tag",
            Reason::NodeModules => "node-modules",
            Reason::PyCache => "pycache",
            Reason::CacheDir => "cache-dir",
            Reason::Trash => "trash",
        }
    }

    pub fn why(self) -> &'static str {
        match self {
            Reason::CacheTag => "marked a cache by CACHEDIR.TAG; its owner rebuilds it",
            Reason::NodeModules => "npm packages; an install recreates them unless vendored",
            Reason::PyCache => "Python bytecode; Python recreates it",
            Reason::CacheDir => "named .cache; programs usually refill it",
            Reason::Trash => "the desktop trash; already discarded",
        }
    }
}

/// A size argument: a whole number of bytes, or of KiB, MiB, GiB or TiB
/// with the suffix `K`, `M`, `G` or `T`.
pub fn parse_size(text: &str) -> Option<u64> {
    let (digits, shift) = match text.char_indices().last()? {
        (at, 'K' | 'k') => (text.get(..at)?, 10),
        (at, 'M' | 'm') => (text.get(..at)?, 20),
        (at, 'G' | 'g') => (text.get(..at)?, 30),
        (at, 'T' | 't') => (text.get(..at)?, 40),
        _ => (text, 0),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(1u64 << shift)
}

pub fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::File => "file",
        Kind::Dir => "directory",
        Kind::Symlink => "symlink",
        Kind::Other => "other",
        Kind::Mount => "mount",
    }
}

pub fn measure_name(measure: Measure) -> &'static str {
    match measure {
        Measure::Allocated => "allocated",
        Measure::Apparent => "apparent",
    }
}

impl Options {
    pub fn stale_before(self, now: i64) -> i64 {
        now.saturating_sub(
            i64::try_from(self.stale_days)
                .unwrap_or(i64::MAX)
                .saturating_mul(DAY),
        )
    }
}

pub fn named(name: &[u8]) -> Option<Reason> {
    match name {
        b"node_modules" => Some(Reason::NodeModules),
        b"__pycache__" => Some(Reason::PyCache),
        b".cache" => Some(Reason::CacheDir),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_names_and_extreme_thresholds() {
        assert_eq!(named(b".cache"), Some(Reason::CacheDir));
        assert_eq!(named(b".cache\xff"), None);
        assert_eq!(parse_size("16t"), Some(16 << 40));
        assert_eq!(parse_size("16777216T"), None);
        let options = Options {
            stale_days: u64::MAX,
            ..Options::default()
        };
        assert_eq!(options.stale_before(-10), i64::MIN);
    }
}
