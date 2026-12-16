//! Report thresholds and cleanup hints. The caller checks trash locations and tags.
use crate::tree::{Arena, Kind, Measure, NodeId, ROOT};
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

/// Prefer a known cleanup name to path and cache tag probes. Only a regular
/// child can provide the tag. The host checks the path and tag contents.
pub fn candidate<N: Clone + Default + Eq>(
    arena: &Arena<N>,
    id: NodeId,
    bytes: impl Fn(&N) -> &[u8],
    trash: impl FnOnce() -> bool,
    tagged: impl FnOnce(NodeId) -> bool,
) -> Option<Reason> {
    let node = arena.get(id)?;
    if id == ROOT || node.kind != Kind::Dir {
        return None;
    }
    let name = bytes(&node.name);
    if let Some(reason) = named(name) {
        return Some(reason);
    }
    if name == b"Trash" && trash() {
        return Some(Reason::Trash);
    }
    let tag = node.children.iter().copied().find(|&child| {
        arena
            .get(child)
            .is_some_and(|c| c.kind == Kind::File && bytes(&c.name) == b"CACHEDIR.TAG")
    })?;
    tagged(tag).then_some(Reason::CacheTag)
}

#[derive(Default)]
pub struct Totals {
    pub directories: u64,
    pub unreadable_count: u64,
    pub mount_count: u64,
    pub candidate_bytes: u64,
    pub candidate_count: u64,
}

pub enum Section {
    Directory(Option<Reason>),
    File { stale: bool },
    Mount,
    Omit,
}

impl Totals {
    /// Count the whole scan, but only ask about candidates outside an existing one.
    pub fn observe<N>(
        &mut self,
        node: &crate::tree::Node<N>,
        inside: bool,
        options: Options,
        stale_before: i64,
        reason: impl FnOnce() -> Option<Reason>,
    ) -> Section {
        let bytes = node.total.get(options.measure);
        match node.kind {
            Kind::Dir => {
                self.directories = self.directories.saturating_add(1);
                self.unreadable_count = self
                    .unreadable_count
                    .saturating_add(u64::from(node.unreadable));
                let candidate = if inside { None } else { reason() };
                if candidate.is_some() {
                    self.candidate_bytes = self.candidate_bytes.saturating_add(bytes);
                    self.candidate_count = self.candidate_count.saturating_add(1);
                }
                Section::Directory(candidate)
            }
            Kind::Mount => {
                self.mount_count = self.mount_count.saturating_add(1);
                Section::Mount
            }
            Kind::File if !inside && bytes >= options.min_size => Section::File {
                stale: node.modified < stale_before,
            },
            _ => Section::Omit,
        }
    }
}

/// Larger entries rank higher. Break ties by ascending path using the caller's ordering.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct Rank<P>(u64, core::cmp::Reverse<P>);
impl<P> Rank<P> {
    pub fn new(bytes: u64, path: P) -> Self {
        Self(bytes, core::cmp::Reverse(path))
    }
    pub fn bytes(&self) -> u64 {
        self.0
    }
}

impl<P: Ord> Rank<P> {
    /// Avoid constructing a full path unless the offer can win. A tie at
    /// the cutoff replaces the least entry only for an earlier path.
    pub fn offer(
        bytes: u64,
        top: usize,
        kept: usize,
        least: Option<&Self>,
        path: impl FnOnce() -> Option<P>,
    ) -> Option<Self> {
        if top == 0 {
            return None;
        }
        if kept < top {
            return Some(Self::new(bytes, path()?));
        }
        let cutoff = least?;
        if bytes < cutoff.bytes() {
            return None;
        }
        let rank = Self::new(bytes, path()?);
        (rank > *cutoff).then_some(rank)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cutoff_avoids_losing_paths_and_orders_ties() {
        let least = Rank::new(4, "b");
        for (top, bytes) in [(0, 5), (1, 3)] {
            assert!(Rank::offer(bytes, top, 1, Some(&least), || panic!("unneeded path")).is_none());
        }
        assert!(Rank::offer(4, 1, 1, Some(&least), || Some("b")).is_none());
        assert!(Rank::offer(4, 1, 1, Some(&least), || Some("a")).is_some());
        assert!(Rank::offer(3, 2, 1, Some(&least), || Some("z")).is_some());
    }

    #[test]
    fn candidate_only_probes_tags_after_name_and_trash_checks() {
        use crate::tree::{Identity, Node, Size};
        let node = |name: &'static str, kind| {
            Node::new(name, kind, Size::default(), 0, Identity::default())
        };
        let mut arena = Arena::new(node(".cache", Kind::Dir));
        let trash = arena.push(ROOT, node("Trash", Kind::Dir)).unwrap();
        let tag = arena.push(trash, node("CACHEDIR.TAG", Kind::File)).unwrap();
        fn name<'a>(s: &'a &str) -> &'a [u8] {
            s.as_bytes()
        }
        assert_eq!(
            candidate(&arena, ROOT, name, || panic!(), |_| panic!()),
            None
        );
        assert_eq!(
            candidate(&arena, trash, name, || true, |_| panic!()),
            Some(Reason::Trash)
        );
        assert_eq!(
            candidate(&arena, trash, name, || false, |id| id == tag),
            Some(Reason::CacheTag)
        );
    }
    #[test]
    fn largest_first_and_path_ascending_on_ties() {
        assert!(Rank::new(5, "a") > Rank::new(5, "b"));
        assert!(Rank::new(6, "z") > Rank::new(5, "a"));
    }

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
