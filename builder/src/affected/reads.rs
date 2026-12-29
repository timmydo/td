//! What each roster crate's legs read of the tree (CHECKS.md, "What a
//! crate's legs read"): a change selects the legs whose build or tests it can
//! alter, and a step's key holds what can alter it (`step_keys`).
//!
//! A crate is two things a change can alter. Its product is what a crate
//! that links it is built from; its legs are the product's and its tests'.
//! A crate that links another is built from its product and never sees its
//! tests. One graph over both answers both questions, so what selects a
//! step is in the step's key.

use super::*;
use std::borrow::Cow;
use td_engine::embed_scan::{
    blank_literals, char_literal_len, has_unresolved_modules, normalize_join, production_code,
    string_literal_span, strip_comments,
};

/// Directories outside the crates whose files alter only the crates that
/// name them. None is above a crate, where Cargo, rustc, rustfmt and Clippy
/// look for their settings.
const NAMED: &[&str] = &[
    "LICENSES",
    "applications",
    "ci",
    "engine",
    "net",
    "recipes",
    "seed",
    "tests",
    "unsafe",
    "www",
];

/// Parents of a crate-named entry that is no source: directories of a
/// running system, of a home and of a build's output.
/// `no_source_lies_where_a_program_does` holds the tree to it.
const RUNTIME: &[&str] = &[
    ".cache",
    ".config",
    "XDG_CONFIG_HOME",
    "bin",
    "config",
    "etc",
    "home",
    "lib",
    "libexec",
    "nonexistent",
    "ns",
    "run",
    "share",
    "state",
];

/// What one path is to the crate steps.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Class {
    /// A file of the roster crate at this place.
    Crate(usize),
    Builder,
    /// Its readers' alone.
    Outside,
    /// Every step's.
    Shared,
    /// The debt inventory, which a guard reads before every run.
    Nothing,
}

pub(super) fn class(roster: &[GateCrate], path: &str) -> Class {
    let top = path.split('/').next().unwrap_or(path);
    if crate::allocation_guard::is_record(path) {
        Class::Nothing
    } else if path.contains("..") || judging::JUDGING_ENGINE.contains(&path) {
        Class::Shared
    } else if let Some(at) = roster.iter().position(|c| c.name == top && c.name != path) {
        Class::Crate(at)
    } else if top == "builder" {
        Class::Builder
    } else if outside_document(roster, path) || (NAMED.contains(&top) && top != path) {
        Class::Outside
    } else {
        Class::Shared
    }
}

fn refused<E>(_: E) -> String {
    String::new()
}

/// A refusal's text, empty where there is no room for it.
fn told(admission: &allocation::Alloc, text: std::fmt::Arguments<'_>) -> String {
    allocation::format_in(admission, text).unwrap_or_default()
}

fn under(root: &Path, path: impl AsRef<Path>) -> PathBuf {
    root.join(path)
}

fn keep<T: PartialEq>(
    admission: &allocation::Alloc,
    out: &mut Vec<T>,
    value: T,
) -> Result<bool, String> {
    if out.contains(&value) {
        return Ok(false);
    }
    allocation::push_in(admission, out, value).map_err(refused)?;
    Ok(true)
}

/// What some of a crate's sources read.
#[derive(Default, Debug)]
struct Part {
    /// Files read by their exact path, or paths that do not exist yet.
    files: Vec<String>,
    /// Crates of which anything may be read or run.
    crates: Vec<usize>,
    /// Starts of paths outside the crates, and whether a name is cut short.
    outside: Vec<(String, bool)>,
    /// The crate's own entries beside `src/` that are named.
    own: Vec<String>,
    /// It may read any path.
    any: bool,
}

impl Part {
    fn reads_outside(&self, path: &str) -> bool {
        let document = path.ends_with(".md");
        let name = path.rsplit('/').next().unwrap_or(path);
        self.any
            || self.outside.iter().any(|(start, cut)| {
                path.strip_prefix(start.as_str())
                    .is_some_and(|rest| *cut || rest.is_empty() || rest.starts_with('/'))
                    || (document && (start == name || matches!(start.as_str(), "md" | ".md")))
            })
    }
}

/// A run of path characters in a string literal.
struct Run<'a> {
    text: &'a str,
    /// The literal before it and after it.
    before: &'a str,
    after: &'a str,
}

impl Run<'_> {
    /// Whether a value filled in later may lengthen its last name.
    fn cut(&self) -> bool {
        !self.text.ends_with('/') && self.goes_on()
    }

    /// Whether a value filled in later follows it, or an escape that is left
    /// for another reader to undo.
    fn goes_on(&self) -> bool {
        let escape = self
            .after
            .strip_prefix('\\')
            .is_some_and(|rest| !rest.starts_with(['"', '\'', 'n', 'r', 't', '0']));
        escape
            || self
                .after
                .starts_with(['{', '*', '$', '?', '[', '+', '%', '~', '<'])
    }
}

/// Calls `found` for each run of `literal`. An escape ends one.
fn runs(literal: &str, mut found: impl FnMut(Run<'_>) -> Result<(), String>) -> Result<(), String> {
    let path = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'/');
    let mut at = 0usize;
    while let Some(rest) = literal.get(at..).filter(|rest| !rest.is_empty()) {
        let len = rest.bytes().take_while(path).count();
        if len > 0 {
            found(Run {
                text: rest.get(..len).unwrap_or(""),
                before: literal.get(..at).unwrap_or(""),
                after: rest.get(len..).unwrap_or(""),
            })?;
            at = at.saturating_add(len);
            continue;
        }
        let mut chars = rest.chars();
        let escaped = chars.next() == Some('\\');
        let next = chars.next().filter(|_| escaped).map_or(0, char::len_utf8);
        let first = rest.chars().next().map_or(1, char::len_utf8);
        at = at.saturating_add(first).saturating_add(next);
    }
    Ok(())
}

/// Where a text that names a path begins.
#[derive(Clone, Copy)]
enum Start {
    Here,
    /// The crate's own directory.
    Crate,
    /// Its build script's output.
    Out,
}

/// One crate's sources being read.
struct Scan<'a> {
    admission: &'a allocation::Alloc,
    root: &'a Path,
    roster: &'a [GateCrate],
    /// Whose sources they are.
    at: usize,
    /// Only what is compiled outside `#[cfg(test)]` modules counts.
    production: bool,
    /// The crate's own entries beside `src/`.
    entries: &'a [String],
    part: Part,
    pending: Vec<String>,
    /// Names that are a literal by themselves, and whether cut short: a
    /// directory each, if the sources climb out of their own.
    alone: Vec<(String, bool)>,
    climbs: bool,
    /// They name what reads more than itself.
    leads_on: bool,
}

impl Scan<'_> {
    fn text(&self, value: &str) -> Result<String, String> {
        allocation::string_in(self.admission, value).map_err(refused)
    }

    /// A refusal's text.
    fn told(&self, text: std::fmt::Arguments<'_>) -> String {
        told(self.admission, text)
    }

    fn place(&self, name: &str) -> Option<usize> {
        // Every crate of the roster is `td-` something.
        if !name.starts_with("td-") {
            return None;
        }
        self.roster.iter().position(|c| c.name == name)
    }

    fn whole(&mut self, at: usize) -> Result<(), String> {
        if at != self.at {
            keep(self.admission, &mut self.part.crates, at)?;
        }
        Ok(())
    }

    /// Anything beneath `start`, or all it may lengthen to.
    fn outside(&mut self, start: &str, cut: bool) -> Result<(), String> {
        let start = (self.text(start)?, cut);
        keep(self.admission, &mut self.part.outside, start)?;
        Ok(())
    }

    /// The whole of what holds `path`, which cannot be read exactly.
    fn owner(&mut self, path: &str) -> Result<(), String> {
        let top = path.split('/').next().unwrap_or(path);
        match self.place(top) {
            Some(at) => self.whole(at),
            None => self.outside(top, false),
        }
    }

    /// Every source beneath the crate's own directory `dir`.
    fn beside(&mut self, dir: &str) -> Result<(), String> {
        for file in source_files_under(&under(self.root, dir), true)? {
            let path = relative(self.admission, self.root, &file)?;
            self.read(Some(&path), true)?;
        }
        Ok(())
    }

    /// The one way from a path a source gives to a file read: `path` where
    /// its exact text is known and it is a plain file, or not there yet.
    /// Whatever else it is may be any path.
    fn read(&mut self, path: Option<&str>, compiled: bool) -> Result<(), String> {
        let found = path.map(|path| (path, found(self.root, path)));
        match found {
            Some((path, Found::File | Found::Missing)) => self.file(path, compiled),
            _ => {
                self.part.any = true;
                Ok(())
            }
        }
    }

    /// One file, and what it compiles in in turn where `compiled`. Only
    /// `read` may say that it is one.
    fn file(&mut self, path: &str, compiled: bool) -> Result<(), String> {
        let own = self.roster.get(self.at).map_or("", |c| c.name.as_str());
        if let Some(rest) = path.strip_prefix(own).and_then(|p| p.strip_prefix('/')) {
            self.own_entry(rest.split('/').next().unwrap_or(rest))?;
        }
        let path = self.text(path)?;
        if compiled {
            let next = self.text(&path)?;
            allocation::push_in(self.admission, &mut self.pending, next).map_err(refused)?;
        }
        keep(self.admission, &mut self.part.files, path)?;
        Ok(())
    }

    /// Follows every file `pending` and those they compile in.
    fn run(&mut self) -> Result<(), String> {
        let mut seen: Vec<String> = Vec::new();
        while let Some(file) = self.pending.pop() {
            if seen.contains(&file) {
                continue;
            }
            let own = file.split('/').next() == self.roster.get(self.at).map(|c| c.name.as_str());
            if let Some(code) = self.code(&file)? {
                let dir = file.rsplit_once('/').map_or("", |(dir, _)| dir);
                // A file's modules lie beneath its directory. The crate's
                // own walk has those of its usual directories.
                if has_unresolved_modules(&code) {
                    match own {
                        true if walked(&file) => {}
                        true => self.beside(dir)?,
                        false => self.owner(&file)?,
                    }
                }
                self.code_reads(&code, dir)?;
            } else if found(self.root, &file) == Found::Missing {
                self.owner(&file)?;
            } else {
                self.part.any = true;
            }
            allocation::push_in(self.admission, &mut seen, file).map_err(refused)?;
        }
        if self.climbs {
            self.part.any |= self.leads_on;
            for (name, cut) in std::mem::take(&mut self.alone) {
                self.directory(&name, cut)?;
            }
        }
        Ok(())
    }

    /// The code of a compiled file, or None where it is no plain one or no
    /// text.
    fn code(&self, file: &str) -> Result<Option<String>, String> {
        if found(self.root, file) != Found::File {
            return Ok(None);
        }
        let path = under(self.root, file);
        let bytes = std::fs::read(&path)
            .map_err(|e| self.told(format_args!("{} could not be read: {e}", path.display())))?;
        Ok(String::from_utf8(bytes).ok().map(|text| {
            if self.production {
                production_code(&text)
            } else {
                strip_comments(&text)
            }
        }))
    }

    fn code_reads(&mut self, code: &str, dir: &str) -> Result<(), String> {
        let climbs = climbs(self.admission, code, self.production)?;
        self.climbs |= climbs;
        let bare = blank_literals(code);
        // Where the arguments and calls are that are read here as a whole:
        // their parts name nothing.
        let mut known = Vec::new();
        self.embeds(code, &bare, dir, &mut known)?;
        self.made_up_text(code, &bare, dir, climbs, &mut known)?;
        for (at, _) in source_reads::string_literals(code) {
            if known.iter().any(|(from, to)| (*from..*to).contains(&at)) {
                continue;
            }
            let Some(literal) = spelled_out(self.admission, code.get(at..).unwrap_or(""))? else {
                self.part.any = true;
                continue;
            };
            let before = code.get(..at).unwrap_or("").trim_end();
            let before = before
                .strip_suffix("format!(")
                .map_or(before, str::trim_end);
            let bare = !before.ends_with("TempDir::new(")
                && !beneath(before)
                && (climbs || before.ends_with("join(") || before.ends_with("push("));
            self.literal(&literal.0, bare, false)?;
        }
        Ok(())
    }

    /// What the `concat!` calls beside the embeds' come to.
    fn made_up_text(
        &mut self,
        code: &str,
        bare: &str,
        dir: &str,
        climbs: bool,
        known: &mut Vec<(usize, usize)>,
    ) -> Result<(), String> {
        for (at, _) in bare.match_indices("concat!") {
            let before = bare.get(..at).unwrap_or("").trim_end();
            // Text for a reader of the documentation, and an embed's path.
            if before.ends_with("#[doc =")
                || known.iter().any(|(from, to)| (*from..*to).contains(&at))
            {
                continue;
            }
            let Some((start, text, len)) = self.value(code.get(at..).unwrap_or(""), dir)? else {
                self.part.any = true;
                continue;
            };
            let span = (at, at.saturating_add(len));
            allocation::push_in(self.admission, known, span).map_err(refused)?;
            match start {
                Start::Here => self.literal(&text, climbs, false)?,
                Start::Crate => {
                    let text = allocation::format_in(self.admission, format_args!("\"{text}"));
                    self.literal(&text.map_err(refused)?, climbs, false)?;
                }
                Start::Out => self.part.any |= text.contains(".."),
            }
        }
        Ok(())
    }

    /// What the embeds and the `path` attributes name.
    fn embeds(
        &mut self,
        code: &str,
        bare: &str,
        dir: &str,
        known: &mut Vec<(usize, usize)>,
    ) -> Result<(), String> {
        for (marker, compiled) in [
            ("include!", true),
            ("include_str!", false),
            ("include_bytes!", false),
        ] {
            for (at, _) in bare.match_indices(marker) {
                let from = at.saturating_add(marker.len());
                let after = bare.get(from..).unwrap_or("").trim_start();
                let argument = after
                    .strip_prefix(['(', '[', '{'])
                    .map(|argument| bare.len().saturating_sub(argument.len()));
                self.argument(code, argument, dir, compiled, known)?;
            }
        }
        for (from, nested) in path_attributes(self.admission, bare)? {
            // A module within another lies in a directory of that one's.
            let argument = Some(from).filter(|_| !nested);
            self.argument(code, argument, dir, true, known)?;
        }
        Ok(())
    }

    /// The file that the argument at byte `from` of `code` comes to.
    fn argument(
        &mut self,
        code: &str,
        from: Option<usize>,
        dir: &str,
        compiled: bool,
        known: &mut Vec<(usize, usize)>,
    ) -> Result<(), String> {
        let argument = from.and_then(|from| code.get(from..)).map(str::trim_start);
        let value = match argument {
            Some(argument) => self.value(argument, dir)?,
            None => None,
        };
        if let (Some(argument), Some((_, _, len))) = (argument, &value) {
            let from = code.len().saturating_sub(argument.len());
            let span = (from, from.saturating_add(*len));
            allocation::push_in(self.admission, known, span).map_err(refused)?;
        }
        let path = match value {
            Some((Start::Here, text, _)) => normalize_join(dir, &text),
            Some((Start::Crate, text, _)) => {
                let own = self.roster.get(self.at).map_or("", |c| c.name.as_str());
                text.strip_prefix('/')
                    .and_then(|path| normalize_join(own, path))
            }
            // The build script's output is no file of the tree.
            Some((Start::Out, text, _)) if text.starts_with('/') && !text.contains("..") => {
                return Ok(());
            }
            _ => None,
        };
        self.read(path.as_deref(), compiled)
    }

    /// What the literal or macro call `code` begins with is as text, and its
    /// length; None where it is not known exactly.
    fn value(&self, code: &str, dir: &str) -> Result<Option<(Start, String, usize)>, String> {
        let known = |text: &str, len| Ok(Some((Start::Here, self.text(text)?, len)));
        if let Some((text, len)) = spelled_out(self.admission, code)? {
            return known(&text, len);
        }
        let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
        let len = code.bytes().take_while(word).count();
        let name = code.get(..len).unwrap_or("");
        let Some(rest) = code.get(len..).and_then(|rest| rest.strip_prefix('!')) else {
            let plain = name == "0" || !name.is_empty() && !name.starts_with('0');
            let number = plain && name.bytes().all(|b| b.is_ascii_digit());
            // `1.5` and `1u8` go on.
            let ends = !code.get(len..).unwrap_or("").starts_with('.');
            return match (number && ends) || matches!(name, "true" | "false") {
                true => known(name, len),
                false => Ok(None),
            };
        };
        let rest = rest.trim_start();
        let Some(mut rest) = rest.strip_prefix(['(', '[', '{']) else {
            return Ok(None);
        };
        let mut start = Start::Here;
        let mut out = String::new();
        let mut arguments = 0usize;
        loop {
            rest = rest.trim_start();
            if let Some(end) = rest.strip_prefix([')', ']', '}']) {
                let whole = code.len().saturating_sub(end.len());
                let one = arguments == 1 && matches!(start, Start::Here);
                return Ok(match name {
                    "concat" => Some((start, out, whole)),
                    "env" if one && out == "CARGO_MANIFEST_DIR" => {
                        Some((Start::Crate, String::new(), whole))
                    }
                    "env" if one && out == "OUT_DIR" => Some((Start::Out, String::new(), whole)),
                    "env" if one && out == "CARGO_PKG_NAME" => {
                        let name = self.roster.get(self.at).map_or("", |c| c.name.as_str());
                        Some((Start::Here, self.text(name)?, whole))
                    }
                    "env" if one && out == "CARGO_PKG_VERSION" => {
                        self.version()?.map(|text| (Start::Here, text, whole))
                    }
                    // The text of a file. The call is an embed by itself, so
                    // that whatever is no plain file is any path there.
                    "include_str" if one => normalize_join(dir, &out)
                        .and_then(|path| std::fs::read_to_string(under(self.root, path)).ok())
                        .map(|text| (Start::Here, text, whole)),
                    _ => None,
                });
            }
            let Some((begins, text, len)) = self.value(rest, dir)? else {
                return Ok(None);
            };
            match begins {
                Start::Here => {}
                _ if arguments == 0 => start = begins,
                _ => return Ok(None),
            }
            allocation::push_str_in(self.admission, &mut out, &text).map_err(refused)?;
            arguments = arguments.saturating_add(1);
            rest = rest.get(len..).unwrap_or("").trim_start();
            match rest.strip_prefix(',') {
                Some(next) => rest = next,
                None if rest.starts_with([')', ']', '}']) => {}
                None => return Ok(None),
            }
        }
    }

    /// The version the crate's manifest gives it.
    fn version(&self) -> Result<Option<String>, String> {
        let name = self.roster.get(self.at).map_or("", |c| c.name.as_str());
        let path = under(&under(self.root, name), "Cargo.toml");
        let Ok(manifest) = std::fs::read_to_string(path) else {
            return Ok(None);
        };
        let version = manifest.lines().find_map(|line| {
            let value = line
                .strip_prefix("version")?
                .trim_start()
                .strip_prefix('=')?;
            string_literal_span(value.trim_start()).map(|(text, _)| text)
        });
        version.map(|text| self.text(text)).transpose()
    }

    /// What one string literal names. `bare` counts a crate's name alone,
    /// which may be joined to the tree's root, and `whole` the owner of a file
    /// rather than the file.
    fn literal(&mut self, literal: &str, bare: bool, whole: bool) -> Result<(), String> {
        runs(literal, |run| {
            let mut from = 0usize;
            for name in run.text.split('/') {
                let start = from;
                from = from.saturating_add(name.len()).saturating_add(1);
                self.name(&run, start, name, bare, whole)?;
            }
            Ok(())
        })
    }

    /// One name of `run`, which starts at byte `at` of it.
    fn name(
        &mut self,
        run: &Run<'_>,
        at: usize,
        name: &str,
        bare: bool,
        whole: bool,
    ) -> Result<(), String> {
        let spelled = run.text.get(at..).unwrap_or("");
        let last = spelled.len() == name.len();
        if name.ends_with(".md") || (name == "md" && last) {
            self.outside(name, false)?;
            self.part.any |= found(self.root, name) == Found::Unclear;
        }
        self.own_entry(name)?;
        // `../{name}`, which may be anything.
        if last && at > 0 && ups(run.text) && run.text.contains("..") {
            self.part.any |= run.goes_on();
        }
        // `td-{name}`, which may be any crate's.
        let short = last && run.cut() && name.starts_with("td-");
        let place = self.place(name);
        if (place.is_none() && !short && !NAMED.contains(&name))
            || elsewhere(self.admission, run, at)?
        {
            return Ok(());
        }
        if found(self.root, spelled) == Found::Unclear {
            self.part.any = true;
        }
        if !last {
            return match place {
                None => self.outside_name(run, spelled),
                Some(at) => match exact(self.admission, self.root, run, spelled)? {
                    Some(file) if !whole => self.read(Some(&file), false),
                    _ => self.whole(at),
                },
            };
        }
        // `../NAME` is a directory of the tree, and `{root}/NAME` or a name
        // alone may be one where the sources can find the tree.
        let ahead = run.text.get(..at).unwrap_or("");
        let up = ups(ahead) && ahead.contains("..");
        let rooted = ups(ahead) && !run.before.is_empty();
        let alone = at == 0 && bare && run.before.is_empty() && (short || run.after.is_empty());
        if at > 0 && up {
            self.directory(name, run.cut())?;
        } else if alone || (at > 0 && rooted) {
            let name = (self.text(name)?, run.cut());
            keep(self.admission, &mut self.alone, name)?;
        }
        Ok(())
    }

    /// `name` of the crate's own directory, if it is there.
    fn own_entry(&mut self, name: &str) -> Result<(), String> {
        if self.production && self.entries.iter().any(|entry| entry == name) {
            let name = self.text(name)?;
            keep(self.admission, &mut self.part.own, name)?;
        }
        Ok(())
    }

    /// The directory `name`, or every one that starts so where it is cut.
    fn directory(&mut self, name: &str, cut: bool) -> Result<(), String> {
        for (at, krate) in self.roster.iter().enumerate() {
            if krate.name == name || (cut && krate.name.starts_with(name)) {
                self.whole(at)?;
            }
        }
        if NAMED.contains(&name) {
            self.outside(name, cut)?;
        }
        Ok(())
    }

    fn outside_name(&mut self, run: &Run<'_>, spelled: &str) -> Result<(), String> {
        // Cargo builds what a manifest links, and `..` leads anywhere.
        let manifest = spelled.split('/').any(|n| n == "Cargo.toml");
        self.part.any |= spelled.contains("..") || (manifest && run.text.contains(".."));
        self.leads_on |= manifest;
        // As the tree spells it, without `.` and empty names.
        match normalize_join("", spelled) {
            Some(path) => self.outside(&path, run.cut()),
            None => self.read(None, false),
        }
    }
}

/// What a path of the tree is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Found {
    File,
    Directory,
    /// It is not there, and is read once it appears.
    Missing,
    /// A link lies on the way, so that what is read has another path, or it
    /// is nothing a source can be.
    Unclear,
}

fn found(root: &Path, path: &str) -> Found {
    use std::io::ErrorKind::{InvalidFilename, NotADirectory, NotFound};
    let mut out = Found::Directory;
    let ends = path.match_indices('/').map(|(at, _)| at);
    for end in ends.chain([path.len()]).filter(|end| *end > 0) {
        let kind = match under(root, path.get(..end).unwrap_or(path)).symlink_metadata() {
            Ok(meta) => meta.file_type(),
            Err(e) if matches!(e.kind(), NotFound | NotADirectory | InvalidFilename) => {
                return Found::Missing;
            }
            Err(_) => return Found::Unclear,
        };
        out = match (kind.is_file(), kind.is_dir()) {
            (true, _) => Found::File,
            (_, true) => Found::Directory,
            _ => return Found::Unclear,
        };
    }
    out
}

/// The text of the string or character literal `code` begins with, and the
/// literal's length. None where it begins with none, or one that has an
/// escape which this does not know.
fn spelled_out<'a>(
    admission: &allocation::Alloc,
    code: &'a str,
) -> Result<Option<(Cow<'a, str>, usize)>, String> {
    let (body, len) = match string_literal_span(code) {
        Some(literal) => literal,
        None if code.starts_with('\'') => {
            let len = char_literal_len(code);
            match code.get(1..len.saturating_sub(1)).filter(|c| !c.is_empty()) {
                Some(body) => (body, len),
                None => return Ok(None),
            }
        }
        None => return Ok(None),
    };
    if code.starts_with('r') || !body.contains('\\') {
        return Ok(Some((Cow::Borrowed(body), len)));
    }
    let mut out = String::new();
    let mut rest = body;
    while let Some((plain, escape)) = rest.split_once('\\') {
        allocation::push_str_in(admission, &mut out, plain).map_err(refused)?;
        let mut after = escape.chars();
        let number = |digits: &str| u32::from_str_radix(digits, 16).ok();
        let (c, next) = match after.next() {
            Some('n') => (Some('\n'), after.as_str()),
            Some('r') => (Some('\r'), after.as_str()),
            Some('t') => (Some('\t'), after.as_str()),
            Some('0') => (Some('\0'), after.as_str()),
            Some(c @ ('\\' | '"' | '\'')) => (Some(c), after.as_str()),
            // The line goes on where the next one's text begins.
            Some('\n') => {
                rest = after.as_str().trim_start();
                continue;
            }
            Some('x') => {
                let digits = after.as_str().get(..2);
                (
                    digits.and_then(number).and_then(char::from_u32),
                    after.as_str().get(2..).unwrap_or(""),
                )
            }
            Some('u') => match after
                .as_str()
                .strip_prefix('{')
                .and_then(|r| r.split_once('}'))
            {
                Some((digits, next)) => (number(digits).and_then(char::from_u32), next),
                None => (None, ""),
            },
            _ => (None, ""),
        };
        let Some(c) = c else {
            return Ok(None);
        };
        let mut bytes = [0; 4];
        allocation::push_str_in(admission, &mut out, c.encode_utf8(&mut bytes)).map_err(refused)?;
        rest = next;
    }
    allocation::push_str_in(admission, &mut out, rest).map_err(refused)?;
    Ok(Some((Cow::Owned(out), len)))
}

/// Where the value of each `path = ` in an attribute of `bare` begins, and
/// whether the attribute lies within a block. A condition's or a nested
/// attribute's counts as well.
fn path_attributes(
    admission: &allocation::Alloc,
    bare: &str,
) -> Result<Vec<(usize, bool)>, String> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    // The depth outside the attribute that is being read.
    let mut attribute: Option<usize> = None;
    let mut word = 0usize;
    for (at, c) in bare.char_indices() {
        if c == '_' || c.is_alphanumeric() {
            continue;
        }
        let name = bare.get(word..at).unwrap_or("");
        word = at.saturating_add(c.len_utf8());
        if let (Some(outside), "path") = (attribute, name) {
            let after = bare.get(at..).unwrap_or("").trim_start();
            if let Some(value) = after.strip_prefix('=').filter(|v| !v.starts_with('=')) {
                let from = bare.len().saturating_sub(value.len());
                allocation::push_in(admission, &mut out, (from, outside > 0)).map_err(refused)?;
            }
        }
        match c {
            '(' | '[' | '{' => {
                let before = bare.get(..at).unwrap_or("").trim_end();
                let before = before.strip_suffix('!').map_or(before, str::trim_end);
                if c == '[' && attribute.is_none() && before.ends_with('#') {
                    attribute = Some(depth);
                }
                depth = depth.saturating_add(1);
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                attribute = attribute.filter(|outside| depth > *outside);
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Whether `file` of a crate lies where its walk goes (`crate_reader_files`).
fn walked(file: &str) -> bool {
    let dir = file.split('/').nth(1).unwrap_or("");
    matches!(dir, "src" | "tests" | "examples" | "benches")
}

/// The one file `spelled` can only be: a path that does not exist, so its
/// appearance counts, a document, or a path inside quoted source text.
fn exact(
    admission: &allocation::Alloc,
    root: &Path,
    run: &Run<'_>,
    spelled: &str,
) -> Result<Option<String>, String> {
    let mut path = String::new();
    let mut names = spelled.trim_end_matches('/').split('/').peekable();
    while let Some(name) = names.next() {
        if matches!(name, "" | "." | "..") || (names.peek().is_none() && run.cut()) {
            return Ok(None);
        }
        for part in [if path.is_empty() { "" } else { "/" }, name] {
            allocation::push_str_in(admission, &mut path, part).map_err(refused)?;
        }
        if std::fs::symlink_metadata(under(root, &path)).is_err() {
            // A sentence's full stop is no part of it.
            path.truncate(path.trim_end_matches('.').len());
            return Ok(Some(path).filter(|path| !path.ends_with('/')));
        }
    }
    let quoted = run.after.starts_with("\\\"") || run.after.starts_with('"');
    let one =
        path == spelled && (path.ends_with(".md") || quoted) && found(root, &path) == Found::File;
    Ok(one.then_some(path))
}

/// Calls that ask of a text whether it holds `..`, and open nothing.
const TEXT_CALLS: &[&str] = &[
    "contains(",
    "ends_with(",
    "split_once(",
    "starts_with(",
    "strip_prefix(",
    "write_str(",
];

/// Whether `code` leaves its crate's directory: from where Cargo or Git says
/// it is or, for a test, which Cargo starts there, by a path that only steps
/// up.
fn climbs(admission: &allocation::Alloc, code: &str, production: bool) -> Result<bool, String> {
    let own = code.contains("CARGO_MANIFEST_DIR") || code.contains("--show-toplevel");
    let steps = |at: usize, literal: &str| {
        // A step from a directory that is joined to is one from the crate's
        // only where the source has that.
        let before = code.get(..at).unwrap_or("").trim_end();
        let given = before.ends_with('(')
            && (own || !before.ends_with("join("))
            && !TEXT_CALLS.iter().any(|call| before.ends_with(call));
        literal.contains("..") && ups(literal) && (literal.contains('/') || given)
    };
    let started = |(at, _): (usize, &str)| {
        let rest = code.get(at..).unwrap_or("").lines().take(3);
        rest.flat_map(|line| line.split(';').next())
            .any(|line| line.contains("parent()"))
    };
    let above = [
        "parent()",
        "ancestors()",
        "pop()",
        "with_file_name(",
        "set_file_name(",
        "--show-toplevel",
    ];
    if (own && above.iter().any(|call| code.contains(call)))
        || (!production && code.match_indices("current_dir()").any(started))
    {
        return Ok(true);
    }
    for (at, _) in source_reads::string_literals(code).filter(|_| own || !production) {
        let literal = spelled_out(admission, code.get(at..).unwrap_or(""))?;
        if literal.is_some_and(|(text, _)| steps(at, &text)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `before` ends in a `join` onto a join of some other name, which is
/// no top of the tree: `sys.join("class").join(`.
fn beneath(before: &str) -> bool {
    before
        .strip_suffix("join(")
        .and_then(|rest| rest.trim_end().strip_suffix('.'))
        .and_then(|rest| rest.trim_end().strip_suffix("\")"))
        .and_then(|rest| rest.rsplit_once("join(\""))
        .is_some_and(|(_, name)| !ups(name) && !name.contains(['"', '\\']))
}

/// Whether `path` holds nothing but steps up.
fn ups(path: &str) -> bool {
    path.split('/').all(|name| matches!(name, "" | "." | ".."))
}

/// Whether the name at `at` of `run` is that of something installed, run or
/// kept in a home rather than of a source.
fn elsewhere(admission: &allocation::Alloc, run: &Run<'_>, at: usize) -> Result<bool, String> {
    let ahead = run.text.get(..at).unwrap_or("");
    let parent = ahead.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if at > 0 && RUNTIME.contains(&parent) {
        return Ok(true);
    }
    // An absolute path, unless its first name may be joined to the root.
    let absolute = run.before.is_empty() && run.text.starts_with('/') && at > 1;
    if absolute && !run.text.contains("..") {
        return Ok(true);
    }
    let prefix = allocation::format_in(admission, format_args!("{}{ahead}", run.before));
    Ok(source_reads::names_no_source(&prefix.map_err(refused)?))
}

/// Every crate's product, then every crate's legs.
pub(super) struct Reads {
    crates: usize,
    parts: Vec<Part>,
    /// The exact files of the parts, in order.
    files: Vec<(String, usize)>,
    /// A change to the first node is one to the second.
    edges: Vec<(usize, usize)>,
    /// A change to the first node's own files is one to the second; what the
    /// first is made of is not.
    alone: Vec<(usize, usize)>,
    /// The second's steps build what the first is a development dependency
    /// of. Cargo does not without it, but it alters nothing of what is built.
    needed: Vec<(usize, usize)>,
    /// Each crate's entries beside `src/`.
    entries: Vec<Vec<String>>,
}

fn product(at: usize) -> usize {
    at.saturating_mul(2)
}

fn legs(at: usize) -> usize {
    product(at).saturating_add(1)
}

/// The entries of a crate's directory that none but its product or its own
/// tests can name: all but `src/`, the manifests and the build script.
fn beside_sources(
    admission: &allocation::Alloc,
    root: &Path,
    krate: &GateCrate,
) -> Result<Vec<String>, String> {
    let dir = under(root, &krate.name);
    let mut out = Vec::new();
    let failed = |e: std::io::Error| {
        told(
            admission,
            format_args!("{} could not be listed: {e}", dir.display()),
        )
    };
    for entry in std::fs::read_dir(&dir).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name();
        let Some(name) = name.to_str() else { continue };
        if !matches!(name, "src" | "Cargo.toml" | "Cargo.lock" | "build.rs") {
            let name = allocation::string_in(admission, name).map_err(refused)?;
            allocation::push_in(admission, &mut out, name).map_err(refused)?;
        }
    }
    Ok(out)
}

impl Reads {
    pub(super) fn of(
        admission: &allocation::Alloc,
        root: &Path,
        roster: &[GateCrate],
    ) -> Result<Self, String> {
        let mut out = Self {
            crates: roster.len(),
            parts: Vec::new(),
            files: Vec::new(),
            edges: Vec::new(),
            alone: Vec::new(),
            needed: Vec::new(),
            entries: Vec::new(),
        };
        for (at, krate) in roster.iter().enumerate() {
            let entries = beside_sources(admission, root, krate)?;
            let (files, manifest) = crate_reader_files(root, krate)?;
            for production in [true, false] {
                let mut scan = Scan {
                    admission,
                    root,
                    roster,
                    at,
                    production,
                    entries: &entries,
                    part: Part::default(),
                    pending: Vec::new(),
                    alone: Vec::new(),
                    climbs: false,
                    leads_on: false,
                };
                for file in &files {
                    let path = relative(admission, root, file)?;
                    let own = path.strip_prefix(krate.name.as_str());
                    let test = own.is_some_and(|rest| {
                        ["/tests/", "/examples/", "/benches/"]
                            .iter()
                            .any(|dir| rest.starts_with(dir))
                    });
                    if !(production && test) {
                        scan.read(Some(&path), true)?;
                    }
                }
                for file in ["Cargo.toml", "Cargo.lock"] {
                    let path =
                        allocation::format_in(admission, format_args!("{}/{file}", krate.name));
                    scan.read(Some(&path.map_err(refused)?), false)?;
                }
                manifest_reads(&mut scan, &manifest)?;
                scan.run()?;
                if !production {
                    runner_reads(&mut scan, krate)?;
                }
                let node = if production { product(at) } else { legs(at) };
                for read in &scan.part.crates {
                    let edge = (legs(*read), node);
                    allocation::push_in(admission, &mut out.edges, edge).map_err(refused)?;
                }
                for file in &scan.part.files {
                    let file = allocation::string_in(admission, file).map_err(refused)?;
                    allocation::push_in(admission, &mut out.files, (file, node))
                        .map_err(refused)?;
                }
                allocation::push_in(admission, &mut out.parts, scan.part).map_err(refused)?;
            }
            let native = krate.native_compositor_tests && krate.name != "td-compositor";
            let native = native.then_some("td-compositor");
            let links = krate
                .path_dependencies
                .iter()
                .map(|name| (name, product(at)));
            let tests = krate
                .path_dev_dependencies
                .iter()
                .map(|name| (name, legs(at)));
            let named = links.chain(tests).map(|(name, node)| (name.as_str(), node));
            allocation::push_in(admission, &mut out.edges, (product(at), legs(at)))
                .map_err(refused)?;
            for (name, node) in named.chain(native.map(|name| (name, legs(at)))) {
                // What no roster names cannot be followed.
                match roster.iter().position(|c| c.name == name) {
                    Some(from) => {
                        allocation::push_in(admission, &mut out.edges, (product(from), node))
                            .map_err(refused)?;
                    }
                    None => {
                        if let Some(part) = out.parts.get_mut(node) {
                            part.any = true;
                        }
                    }
                }
            }
            for (from, read) in roster.iter().enumerate() {
                let edge = (product(from), legs(at));
                if mail_fixture(&krate.name, &read.name) {
                    allocation::push_in(admission, &mut out.edges, edge).map_err(refused)?;
                }
                let client = mail_client(&krate.name, &read.name);
                if client {
                    allocation::push_in(admission, &mut out.alone, edge).map_err(refused)?;
                }
                let built = client
                    || mail_fixture(&krate.name, &read.name)
                    || native == Some(read.name.as_str());
                for name in read.path_dev_dependencies.iter().filter(|_| built) {
                    match roster.iter().position(|c| c.name == *name) {
                        Some(from) => {
                            let edge = (product(from), legs(at));
                            allocation::push_in(admission, &mut out.needed, edge)
                                .map_err(refused)?;
                        }
                        None => {
                            if let Some(part) = out.parts.get_mut(legs(at)) {
                                part.any = true;
                            }
                        }
                    }
                }
            }
            allocation::push_in(admission, &mut out.entries, entries).map_err(refused)?;
        }
        out.files.sort_unstable();
        Ok(out)
    }

    /// Marks the nodes that read `path` themselves. `path` is of a crate or
    /// `Class::Outside`; every other class is the caller's.
    pub(super) fn mark(&self, roster: &[GateCrate], path: &str, nodes: &mut [bool]) {
        let mut set = |node: usize| {
            if let Some(node) = nodes.get_mut(node) {
                *node = true;
            }
        };
        match class(roster, path) {
            Class::Crate(at) => {
                set(legs(at));
                if let Some(reader) = generated_table_reader(path)
                    .and_then(|name| roster.iter().position(|krate| krate.name == name))
                {
                    set(legs(reader));
                }
                if self.of_product(roster, at, path) {
                    set(product(at));
                    for (_, reader) in self.alone.iter().filter(|(from, _)| *from == product(at)) {
                        set(*reader);
                    }
                }
            }
            Class::Outside => {
                for (node, part) in self.parts.iter().enumerate() {
                    if part.reads_outside(path) {
                        set(node);
                    }
                }
            }
            _ => {}
        }
        for (node, part) in self.parts.iter().enumerate() {
            if part.any {
                set(node);
            }
        }
        // The path, or a directory a reader names that did not exist.
        let mut start = Some(path);
        while let Some(name) = start {
            let from = self.files.partition_point(|(file, _)| file.as_str() < name);
            for (_, node) in self
                .files
                .iter()
                .skip(from)
                .take_while(|(file, _)| file == name)
            {
                set(*node);
            }
            start = name.rsplit_once('/').map(|(dir, _)| dir);
        }
    }

    /// Whether what links the crate at `at` may be built from `path`, one of
    /// its files: all under `src/`, what its product names, and any entry
    /// that is gone, which cannot be looked for by name.
    fn of_product(&self, roster: &[GateCrate], at: usize, path: &str) -> bool {
        let Some(rest) = roster
            .get(at)
            .and_then(|c| path.strip_prefix(c.name.as_str()))
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return true;
        };
        let entry = rest.split('/').next().unwrap_or(rest);
        let beside = self
            .entries
            .get(at)
            .is_some_and(|e| e.iter().any(|name| name == entry));
        !beside
            || self
                .parts
                .get(product(at))
                .is_none_or(|part| part.any || part.own.iter().any(|name| name == entry))
    }

    /// Adds every node a marked one alters.
    pub(super) fn spread(&self, nodes: &mut [bool]) {
        self.flow(nodes, [&[], &[]], |(from, to)| (*from, *to));
    }

    /// Marks what the legs of the crate at `at` are made of.
    pub(super) fn made_of(
        &self,
        admission: &allocation::Alloc,
        at: usize,
    ) -> Result<Vec<bool>, String> {
        let mut nodes = self.nodes(admission)?;
        *nodes.get_mut(legs(at)).ok_or("a crate out of place")? = true;
        let more = [self.alone.as_slice(), self.needed.as_slice()];
        self.flow(&mut nodes, more, |(from, to)| (*to, *from));
        Ok(nodes)
    }

    fn flow(
        &self,
        nodes: &mut [bool],
        more: [&[(usize, usize)]; 2],
        way: impl Fn(&(usize, usize)) -> (usize, usize),
    ) {
        loop {
            let mut grew = false;
            for edge in self.edges.iter().chain(more.into_iter().flatten()) {
                let (from, to) = way(edge);
                if nodes.get(from) == Some(&true) {
                    if let Some(to) = nodes.get_mut(to).filter(|to| !**to) {
                        *to = true;
                        grew = true;
                    }
                }
            }
            if !grew {
                return;
            }
        }
    }

    pub(super) fn nodes(&self, admission: &allocation::Alloc) -> Result<Vec<bool>, String> {
        allocation::filled_vec(admission, product(self.crates), false).map_err(refused)
    }

    /// Whether the legs of the crate at `at` are marked.
    pub(super) fn selects(nodes: &[bool], at: usize) -> bool {
        nodes.get(legs(at)) == Some(&true)
    }
}

/// `file` as the tree spells it, whatever `..` a manifest led it through.
fn relative(admission: &allocation::Alloc, root: &Path, file: &Path) -> Result<String, String> {
    file.strip_prefix(root)
        .ok()
        .and_then(Path::to_str)
        .and_then(|path| normalize_join("", path))
        .ok_or_else(|| {
            told(
                admission,
                format_args!("{} is outside the tree", file.display()),
            )
        })
}

/// What a manifest names outside its dependency tables, which the roster
/// holds, and its review metadata, which stages files for a reviewer. Cargo
/// refuses a manifest without a target it declares, whoever links the crate,
/// so the directory of a declared one is the product's.
fn manifest_reads(scan: &mut Scan<'_>, manifest: &str) -> Result<(), String> {
    let mut depends = false;
    for line in manifest.lines() {
        let line = manifest_line(line).trim();
        if line.starts_with('[') {
            depends = matches!(line, "[dependencies]" | "[dev-dependencies]");
            let dir = match line {
                "[[test]]" => "tests",
                "[[bench]]" => "benches",
                "[[example]]" => "examples",
                _ => "",
            };
            scan.own_entry(dir)?;
        }
        if depends || line.starts_with("source-inputs") {
            continue;
        }
        for (at, _) in source_reads::string_literals(line) {
            match spelled_out(scan.admission, line.get(at..).unwrap_or(""))? {
                Some((literal, _)) => scan.literal(&literal, false, true)?,
                None => scan.part.any = true,
            }
        }
        for literal in line.split('\'').skip(1).step_by(2) {
            scan.literal(literal, false, true)?;
        }
    }
    Ok(())
}

/// What td-builder reads of the tree itself to run a crate's legs: a crypto
/// leg is held to the pins of every crate it is built from, takes its vendor
/// from td-crypto's lock, and td-mta's tests run td-crypto's test program.
fn runner_reads(scan: &mut Scan<'_>, krate: &GateCrate) -> Result<(), String> {
    if !crate::crypto_policy::admitted(&krate.name) {
        return Ok(());
    }
    let Ok(engine) = crate::crypto_policy::engine(scan.root) else {
        // A tree on neither engine fails wherever td-builder asks.
        scan.part.any = true;
        return Ok(());
    };
    for name in crate::crypto_policy::sources(engine, &krate.name).chain(["td-crypto"]) {
        for file in ["Cargo.toml", "Cargo.lock", "build.rs"] {
            let path = allocation::format_in(scan.admission, format_args!("{name}/{file}"))
                .map_err(refused)?;
            scan.read(Some(&path), false)?;
        }
    }
    if krate.name == "td-mta" {
        if let Some(at) = scan.place("td-crypto") {
            scan.whole(at)?;
        }
    }
    Ok(())
}

#[cfg(test)]
impl Reads {
    /// Where the parts are held.
    pub(super) fn parts(&self) -> usize {
        self.parts.as_ptr() as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOC: allocation::Alloc = allocation::Alloc::UNLIMITED;

    fn krate(name: &str) -> GateCrate {
        GateCrate {
            name: name.to_string(),
            ..GateCrate::default()
        }
    }

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    /// The crates of `roster` whose legs `changed` alters, in its order.
    fn altered(root: &Path, roster: &[GateCrate], changed: &[&str]) -> Vec<String> {
        let reads = Reads::of(&ALLOC, root, roster).unwrap();
        let mut nodes = reads.nodes(&ALLOC).unwrap();
        for path in changed {
            assert!(!matches!(class(roster, path), Class::Shared), "{path}");
            reads.mark(roster, path, &mut nodes);
        }
        reads.spread(&mut nodes);
        let at = |(at, k): (usize, &GateCrate)| Reads::selects(&nodes, at).then(|| k.name.clone());
        roster.iter().enumerate().filter_map(at).collect()
    }

    /// td-aa, with a few files, and td-reader, whose `src/lib.rs` is asked.
    fn fixture() -> crate::test_temp::TempDir {
        let root = crate::test_temp::TempDir::new("td-crate-reads").unwrap();
        write(
            &root,
            &[
                ("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n"),
                ("td-aa/src/lib.rs", "pub fn value() {}\n"),
                ("td-aa/src/shared.rs", "pub fn value() {}\n"),
                ("td-aa/src/private.rs", "pub fn value() {}\n"),
                ("td-aa/src/child.rs", "pub fn value() {}\n"),
                ("td-reader/Cargo.toml", "[package]\nname = \"td-reader\"\n"),
                ("td-reader/src/lib.rs", ""),
                ("engine/src/lib.rs", "pub mod gpt;\n"),
                ("engine/src/gpt.rs", "pub fn value() {}\n"),
                ("NOTES.md", "\n"),
            ],
        );
        root
    }

    /// Whether td-reader, with `text` for its source, reads `changed`.
    fn reads(root: &Path, text: &str, changed: &str) -> bool {
        write(root, &[("td-reader/src/lib.rs", text)]);
        let roster = [krate("td-aa"), krate("td-reader")];
        altered(root, &roster, &[changed]).contains(&"td-reader".to_string())
    }

    #[test]
    fn an_embedded_file_is_read_and_its_neighbours_are_not() {
        let root = fixture();
        for text in [
            "#[path = \"../../td-aa/src/shared.rs\"]\nmod shared;",
            "include_str!(\n r#\"../../td-aa/src/shared.rs\"#\n);",
            "include!(\"../../td-aa/src/shared.rs\");",
            "#[cfg_attr(\nnot(feature = \"target\"),\npath = \"../../td-aa/src/shared.rs\"\n)]\nmod shared;",
            "const A: &str = \"#[path = \\\"../../td-aa/src/shared.rs\\\"]\";",
            "const A: &str = r#\"#[path = \"../../td-aa/src/shared.rs\"]\"#;",
        ] {
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
            assert!(reads(&root, text, "td-aa/src/shared.rs"), "{text}");
        }
    }

    /// What is compiled in is followed, through a cycle as well; bytes that
    /// are embedded are all a reader sees of them.
    #[test]
    fn compiled_files_are_followed_and_embedded_bytes_are_not() {
        let root = fixture();
        write(
            &root,
            &[
                (
                    "td-aa/src/shared.rs",
                    "#[path = \"child.rs\"]\npub(crate) mod child;\ninclude!(\"shared.rs\");\n",
                ),
                ("td-aa/src/child.rs", "include_str!(\"payload\");\n"),
                ("td-aa/src/payload", "payload"),
            ],
        );
        let compiled = "include!(\"../../td-aa/src/shared.rs\");";
        for file in ["shared.rs", "child.rs", "payload"] {
            let file = format!("td-aa/src/{file}");
            assert!(reads(&root, compiled, &file), "{file}");
        }
        assert!(!reads(&root, compiled, "td-aa/src/private.rs"));
        let bytes = "include_str!(\"../../td-aa/src/shared.rs\");";
        assert!(reads(&root, bytes, "td-aa/src/shared.rs"));
        assert!(!reads(&root, bytes, "td-aa/src/child.rs"));
    }

    #[test]
    fn an_uncertain_read_is_of_the_whole_crate() {
        let root = fixture();
        for text in [
            "root.join(\"td-aa/src\").join(file);",
            "root.join(\"td-aa/src/shared.rs\").with_file_name(\"private.rs\");",
            "include!(\"../../td-aa/src/shared.rs\"); read(\"../td-aa/src/shared.rs\");",
            "include!(\"../../td-aa/src/shared.rs\"); read(\"../../td-aa/src/shared.rs\");",
            "concat!(\"td-aa/\", \"src/shared.rs\");",
            "concat!(\"../td-\", \"aa/src/private.rs\");",
            "format!(\"td-aa/src/{file}.rs\");",
            "f(\"td-aa/src/shared.rs{suffix}\");",
            "f(\"td-aa/src/../src/shared.rs\");",
            "f(r\"td-aa/src/shared.rs\\x2fchild\");",
            "read_dir(\"../td-aa\");",
            "read_dir(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../td-aa\"));",
            "let root = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/..\"); format!(\"{root}/td-aa\");",
            "format!(\"../td-{name}/src\");",
            "let r = Path::new(env!(\"CARGO_MANIFEST_DIR\")).parent(); [\"td-aa\"].map(|n| r.join(n));",
            "let r = Path::new(env!(\"CARGO_MANIFEST_DIR\")).with_file_name(\"td-aa\");",
            "let r = git([\"rev-parse\", \"--show-toplevel\"]); r.join(\"td-aa\");",
            "let r = canonicalize(\"..\"); r.push(\"td-aa\");",
            "let r = env::current_dir().unwrap().parent(); r.join(\"td-aa\");",
            "let r = Path::new(\"..\"); [\"td-aa\"].map(|n| r.join(n));",
            "for p in \"x\\ntd-aa/src/private.rs\".lines() { read(p) }",
            "include_str!(concat!(\"../../td-aa/src/\", env!(\"NAME\")));",
            "include!(env!(\"NAME\"));",
            "include_str!(\"../../td-aa/src/private\\x2ers\");",
            "include_str!(\"../../../beyond/private.rs\");",
            "mod nested { #[path = \"extra.inc\"] pub mod extra; }",
            "mod nested { #[cfg_attr(test, path = \"extra.inc\")] pub mod extra; }",
            "mod nested { #[cfg_attr(test, doc = \")]\", path = \"extra.inc\")] pub mod extra; }",
            // Made up of what no source says.
            "include_str!(env!(\"FILE\"));",
            "include_bytes!(concat!(\"../../\", env!(\"FILE\")));",
            "include_str!(concat!(\"x/\", $name, \".txt\"));",
            "include_str!($name);",
            "read(concat!(\"td-aa/src/p\", env!(\"REST\")));",
            "read(concat!(\"td-aa/src/shared.rs\", env!(\"SUFFIX\")));",
            "read(concat!(\"td-\", env!(\"NAME\"), \"/src\"));",
            "read(concat!(\"../td-aa/src/\", $name, \".rs\"));",
            "read(concat!(\"../td-\", stringify!(aa), \"/src\"));",
            "read(concat!(env!(\"OUT_DIR\"), \"/../../td-aa\"));",
            // The start of a crate's name, wherever rustfmt wraps the call.
            "read_dir(format!(\"../td-{name}\"));",
            "read_dir(format!(\"../{name}\"));",
            "let r = env!(\"CARGO_MANIFEST_DIR\"); r.parent(); format!(\"{r}/td-{name}\");",
            "let r = Path::new(\n    \"..\"\n); r.join(format!(\"td-{name}\"));",
            "let r = Path::new(\"..\"); r.join(\n    format!(\n  \"td-a{rest}\"));",
            "let r = Path::new(\n    \"..\",\n); r.join(\n    \"td-aa\",\n);",
        ] {
            assert!(reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
        std::os::unix::fs::symlink("src/private.rs", root.join("td-aa/linked.md")).unwrap();
        let text = "read(\"../td-aa/linked.md\");";
        assert!(reads(&root, text, "td-aa/src/private.rs"));
        for body in [
            "mod child;",
            "include!(concat!(\"child\", env!(\"REST\")));",
            "#[cfg_attr(test, path = \"child.rs\")]\nmod child;",
        ] {
            write(&root, &[("td-aa/src/shared.rs", body)]);
            let text = "include!(\"../../td-aa/src/shared.rs\");";
            assert!(reads(&root, text, "td-aa/src/private.rs"), "{body}");
        }
        std::os::unix::fs::symlink("src/private.rs", root.join("td-aa/alias.rs")).unwrap();
        let text = "include!(\"../../td-aa/alias.rs\");";
        assert!(reads(&root, text, "td-aa/src/private.rs"));
    }

    /// What a macro call comes to where that is known is read exactly.
    #[test]
    fn a_made_up_path_is_put_together() {
        let root = fixture();
        write(
            &root,
            &[
                ("td-reader/part", "../td-aa/src/shared.rs"),
                ("td-aa/src/shared7.txt", ""),
            ],
        );
        let own = "[package]\nname = \"td-reader\"\nversion = \"0.7.0\"\n";
        write(&root, &[("td-reader/Cargo.toml", own)]);
        for text in [
            "include_str!(concat!(\"../../td-aa/\", \"src/shared.rs\"));",
            "include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../td-aa/src/shared.rs\"));",
            "include_str!(concat!(\"../../td-aa/src/\", concat!('s', \"hared\"), \".rs\",));",
        ] {
            assert!(reads(&root, text, "td-aa/src/shared.rs"), "{text}");
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
        let text = "include_str!(concat!(\"../../td-aa/src/shared\", 7, \".txt\"));";
        assert!(reads(&root, text, "td-aa/src/shared7.txt"));
        let text = "read(concat!(include_str!(\"../part\")));";
        assert!(reads(&root, text, "td-aa/src/shared.rs"));
        for text in [
            "const AGENT: &str = concat!(env!(\"CARGO_PKG_NAME\"), \"/\", env!(\"CARGO_PKG_VERSION\"));",
            "include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));",
            "#[doc = concat!(\"The value of \", $name)]",
            "const TEXT: &str = \"include_str!(concat!(\\\"x\\\", $name))\";",
        ] {
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
    }

    /// Asserts that td-reader with `text` reads td-aa's `shared.rs` and not
    /// `private.rs`, or that it may read any path.
    fn reads_shared(root: &Path, text: &str, exactly: bool) {
        assert!(reads(root, text, "td-aa/src/shared.rs"), "{text}");
        assert_eq!(
            !reads(root, text, "td-aa/src/private.rs"),
            exactly,
            "{text}"
        );
        assert_eq!(!reads(root, text, "engine/src/gpt.rs"), exactly, "{text}");
    }

    #[test]
    fn a_path_attribute_is_read_wherever_it_stands() {
        let root = fixture();
        for (value, exactly) in [
            ("\"../../td-aa/src/shared.rs\"", true),
            ("concat!(\"../../td-\", \"aa/src/shared.rs\")", true),
            ("r\"../../td-aa/src/shared.rs\"", true),
            ("env!(\"FILE\")", false),
            ("concat!(\"../../td-aa/src/\", env!(\"FILE\"))", false),
            ("$path", false),
        ] {
            for attribute in [
                format!("#[path = {value}]"),
                format!("#[path={value}]"),
                format!("# [ path = {value} ]"),
                format!("#[cfg_attr(not(test), path = {value})]"),
                format!("#[cfg_attr(\n    all(unix, not(test)),\n    path = {value}\n)]"),
                format!("#[cfg_attr(unix, cfg_attr(not(test), path = {value}))]"),
                format!("#[cfg_attr(unix, doc = \")]\", path = {value})]"),
            ] {
                reads_shared(&root, &format!("{attribute}\nmod shared;"), exactly);
                let nested = format!("mod nested {{ {attribute}\nmod shared; }}");
                reads_shared(&root, &nested, false);
            }
        }
        for text in [
            "#[cfg_attr(not(test), allow(unused))]\nfn f() { let path = env(); }",
            "fn f() { log!(\"{path}\", path = name); }",
            "mod nested { #[cfg_attr(test, allow(dead_code))] fn f() {} }",
            "#[doc = \"path = x\"]\nfn f() {}",
        ] {
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
    }

    /// What lies behind a link has a path that no source gives, and what is
    /// no text cannot be followed.
    #[test]
    fn only_a_plain_file_is_read_by_its_path() {
        use std::os::unix::fs::symlink;
        let root = fixture();
        write(
            &root,
            &[("td-reader/part", "x"), ("td-reader/kept/a.rs", "")],
        );
        symlink("../td-aa/src/shared.rs", root.join("td-reader/alias.rs")).unwrap();
        symlink("../td-aa/src", root.join("td-reader/linked")).unwrap();
        symlink("../td-bb/shared.rs", root.join("td-aa/alias.rs")).unwrap();
        symlink("../td-aa/src", root.join("engine/linked")).unwrap();
        symlink("part", root.join("td-reader/other")).unwrap();
        symlink("td-aa/src/shared.rs", root.join("LINKED.md")).unwrap();
        std::fs::write(root.join("td-aa/src/bytes.rs"), b"// \xff\n").unwrap();
        for text in [
            "include!(\"../alias.rs\");",
            "include_str!(\"../alias.rs\");",
            "#[path = \"../alias.rs\"]\nmod alias;",
            "include!(\"../linked/shared.rs\");",
            "include_bytes!(\"../linked/shared.rs\");",
            "include!(\"../../td-aa/alias.rs\");",
            "include_str!(\"../../td-aa/alias.rs\");",
            "read(\"../td-aa/alias.rs\");",
            "read(\"{root}/engine/linked/shared.rs\");",
            "read(\"../LINKED.md\");",
            "read(concat!(\"x/\", include_str!(\"../other\")));",
            "include!(\"../../td-aa/src/bytes.rs\");",
            "include!(\"../../td-aa/src\");",
            "include_str!(\"../../td-aa/src\");",
        ] {
            reads_shared(&root, text, false);
        }
        // Its bytes are all that is read of it, or there is none yet.
        for text in [
            "include_bytes!(\"../../td-aa/src/bytes.rs\");",
            "include!(\"../kept/a.rs\");",
            "include_str!(\"../kept/gone.rs\");",
        ] {
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
        assert!(reads(
            &root,
            "include_str!(\"../../td-aa/src/gone\");",
            "td-aa/src/gone"
        ));
    }

    /// `.` and an empty name stay where they are.
    #[test]
    fn a_name_that_stays_in_place_is_no_part_of_a_path() {
        let root = fixture();
        for text in [
            "read(\"../engine/src/./gpt.rs\");",
            "read(\"../engine//src/gpt.rs\");",
            "read(\".././engine/src/gpt.rs\");",
            "read(\"../engine/src/.\");",
            "read(\"../engine/./{name}\");",
        ] {
            assert!(reads(&root, text, "engine/src/gpt.rs"), "{text}");
            assert!(!reads(&root, text, "net/NET.md"), "{text}");
        }
    }

    /// Whatever may be filled in after the way up may be any path.
    #[test]
    fn a_way_up_that_goes_on_is_any_path() {
        let root = fixture();
        for text in [
            "format!(\"../{name}/Cargo.toml\");",
            "format!(\".././{name}/Cargo.toml\");",
            "format!(\"../.{name}\");",
            "sh(\"cat ../$crate/Cargo.toml\");",
            "sh(\"ls ../*\");",
            "sh(\"ls ../../?d-aa\");",
            "sh(\"ls ../[t]d-aa\");",
            "printf(r\"../\\x74d-aa/src/private.rs\");",
        ] {
            reads_shared(&root, text, false);
        }
        for text in ["say(\"go ../ or not\");", "say(\"../\\n\");"] {
            assert!(!reads(&root, text, "engine/src/gpt.rs"), "{text}");
        }
    }

    /// A quote within a raw literal of any kind does not end it.
    #[test]
    fn a_raw_literal_of_any_kind_is_one() {
        let root = fixture();
        for raw in ["r", "br", "cr"] {
            let text = format!("let a = {raw}#\"a\"b\"#; read(\"../td-aa/src/shared.rs\");");
            assert!(reads(&root, &text, "td-aa/src/shared.rs"), "{text}");
        }
    }

    /// An escape is undone, and one that is left for another reader cuts the
    /// name short.
    #[test]
    fn an_escape_is_undone_or_ends_what_is_known() {
        let root = fixture();
        for text in [
            "include_str!(\"../../td-aa/src/sh\\x61red.rs\");",
            "include_str!(\"../../td-aa/src/sh\\u{61}red.rs\");",
            "include_str!(\"../../td-aa/src/\\\n        shared.rs\");",
            "include_str!(concat!(\"../../td-aa/src/sh\", '\\x61', \"red.rs\"));",
            "#[cfg_attr(test, path = \"../../td-aa/src/sh\\x61red.rs\")]\nmod shared;",
        ] {
            reads_shared(&root, text, true);
        }
        let gone = "read(\"../td-aa/src/\\x67one\");";
        assert!(reads(&root, gone, "td-aa/src/gone"));
        assert!(!reads(&root, gone, "td-aa/src/private.rs"));
        for text in [
            "read(\"td-aa/src/pri\\x76ate.rs\");",
            "read(\"td-aa/src/pri\\\n    vate.rs\");",
            "read(\"\\x74d-aa/src/private.rs\");",
            "read(\"../td-\\\n    aa/src/private.rs\");",
            "let r = Path::new(\"\\x2e./\"); r.join(\"td-aa\");",
            "printf(r\"td-aa/src/pri\\x76ate.rs\");",
            "printf(\"td-aa/src/pri\\\\x76ate.rs\");",
            "read(\"td-aa/src/...\");",
            "read(\"\\q\");",
        ] {
            assert!(reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
        for text in [
            "read(\"engine/src/gp\\x74.rs\");",
            "read(\"engine/src/g\\\n    pt.rs\");",
            "printf(r\"engine/src/gp\\x74.rs\");",
        ] {
            assert!(reads(&root, text, "engine/src/gpt.rs"), "{text}");
        }
        for text in [
            "read(\"engine/src/\\x6cib.rs\");",
            "read(\"td-aa/src/...\");",
            "f(\"engine/src/g\\n\");",
        ] {
            assert!(!reads(&root, text, "engine/src/gpt.rs"), "{text}");
        }
    }

    /// A target that lies elsewhere has modules beside it, and what they
    /// read is read; a file the product mounts is the product's.
    #[test]
    fn a_module_is_followed_wherever_it_lies() {
        let root = fixture();
        let target =
            "[package]\nname = \"td-reader\"\n[[bin]]\nname = \"x\"\npath = \"bin/main.rs\"\n";
        write(
            &root,
            &[
                ("td-reader/Cargo.toml", target),
                ("td-reader/bin/main.rs", "mod near;\n"),
                ("td-reader/bin/near.rs", "mod deep;\n"),
                (
                    "td-reader/bin/near/deep.rs",
                    "#[path = \"../../../td-aa/src/shared.rs\"] mod s;",
                ),
            ],
        );
        assert!(reads(&root, "", "td-aa/src/shared.rs"));
        assert!(!reads(&root, "", "td-aa/src/private.rs"));

        write(
            &root,
            &[
                (
                    "td-aa/src/lib.rs",
                    "#[path = \"../extra/mod.rs\"] mod extra;",
                ),
                ("td-aa/extra/mod.rs", "pub mod child;"),
                ("td-aa/extra/child.rs", "include_str!(\"../../NOTES.md\");"),
                ("td-link/Cargo.toml", "[package]\nname = \"td-link\"\n"),
                ("td-link/src/lib.rs", ""),
            ],
        );
        let mut roster = ["td-aa", "td-link"].map(krate);
        roster[1].path_dependencies = vec!["td-aa".into()];
        for path in ["td-aa/extra/child.rs", "NOTES.md"] {
            assert_eq!(
                altered(&root, &roster, &[path]),
                ["td-aa", "td-link"],
                "{path}"
            );
        }
    }

    #[test]
    fn a_name_that_is_no_directory_of_the_tree_reads_nothing() {
        let root = fixture();
        for text in [
            "Path::new(\"/run/td-aa/1000/key\");",
            "format!(\"/home/{name}/src/td-aa/work\");",
            "home.join(\"src/td-aa/work\");",
            "f(\"0::/td-aa/pair\\n\");",
            "format!(\"refs/td-aa/start/{}\", id);",
            "f(\".config/td-aa/settings\"); f(\"/usr/bin/td-aa/x\");",
            "f(\"xtd-aa/src/private.rs\"); f(\"store-td-aa/src\");",
            "Command::new(\"td-aa\").arg(\"/run/state\");",
            "// ../td-aa/src/private.rs\n",
            "let r = env!(\"CARGO_MANIFEST_DIR\"); TempDir::new(\"td-aa\");",
            // Neither leaves the crate's own directory.
            "let r = Path::new(env!(\"CARGO_MANIFEST_DIR\")); r.join(\"td-aa\");",
            "assert!(matches!(name, \".\" | \"..\")); root.join(\"td-aa\");",
            "let r = Path::new(\"..\"); sys.join(\"class\").join(\"td-aa\");",
        ] {
            assert!(!reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
        for text in [
            "concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../td-aa/src\");",
            "format!(\"{root}/td-aa/src\");",
            "root.join(\"/run/../td-aa/src\");",
            "f(\"/run/x ../td-aa/src\");",
            "format!(\"/run/{dir}/td-aa/src/private.rs\");",
            "format!(\"src/{dir}/td-aa/src/private.rs\");",
            "format!(\"/home/{name}/{dir}/td-aa/src/private.rs\");",
            "format!(\"/home/{name}:{dir}/td-aa/src/private.rs\");",
            "format!(\"/home/{name} {dir}/td-aa/src/private.rs\");",
            "format!(\"/home/{name}x/td-aa/src/private.rs\");",
            "format!(\"/home/{name}:td-aa/src/private.rs\");",
            "f(\"/run/x:td-aa/src/private.rs\");",
            "f(\"src/x:td-aa/src/private.rs\");",
        ] {
            assert!(reads(&root, text, "td-aa/src/private.rs"), "{text}");
        }
    }

    /// A path that is not there is read by its appearing, alone or as the
    /// directory of what appears.
    #[test]
    fn a_missing_path_is_read_when_it_appears() {
        let root = fixture();
        let text = "Path::new(\"../td-aa/src/gone\").exists();";
        assert!(!reads(&root, text, "td-aa/src/private.rs"));
        write(&root, &[("td-reader/src/lib.rs", text)]);
        assert!(reads(&root, text, "td-aa/src/gone"));
        assert!(reads(&root, text, "td-aa/src/gone/deeper.rs"));
    }

    /// Files outside the crates: by their path, their directory or, for a
    /// document, any made-up name.
    #[test]
    fn an_outside_file_is_read_by_who_names_it() {
        let root = fixture();
        for text in [
            "include_str!(\"../../engine/src/gpt.rs\");",
            "concat!(\"../../en\", \"gine/src/g\", \"pt.rs\");",
            "Path::new(\"../../engine/src\").join(name);",
            "format!(\"../../engine/src/{name}.rs\");",
            "format!(\"../../engine/src/g{name}\");",
            "let r = Path::new(\"..\"); r.join(\"engine\").join(\"src\").join(name);",
            "read_dir(concat!(\"../en\", \"gine/src\"));",
            "const QUOTE: char = '\"'; read_dir(concat!(\"../en\", \"gine/src\"));",
            "#[path = \"../../engine/src/lib.rs\"] mod engine;",
            "build(\"../engine/Cargo.toml\");",
            "read(\"../engine/../anything\");",
        ] {
            assert!(reads(&root, text, "engine/src/gpt.rs"), "{text}");
        }
        for text in [
            "include_str!(\"../../engine/src/gpt.rs.txt\");",
            "include_str!(\"../../engine/src/other.rs\");",
            "include_str!(concat!(\"../../en\", \"gine/src/\", \"lib.rs\"));",
            "read(\"td-engine/src/gpt.rs\");",
            "// engine/src/gpt.rs\n",
        ] {
            assert!(!reads(&root, text, "engine/src/gpt.rs"), "{text}");
        }
        for text in [
            "include_str!(\"../../NOTES.md\");",
            "format!(\"{name}.md\");",
            "path.ends_with(\".md\");",
            "glob(\"*.md\");",
            "path.extension() == Some(\"md\".as_ref());",
            "let q = '\"'; concat!(\"NO\", \"TES.md\");",
            "concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../NO\", \"TES.md\");",
            "concat![\"x/NOTES.m\", \"d\"];",
            "concat!(env!(\"STEM\"), \".m\", \"d\");",
            "concat!(\"m\", \"d\");",
            "concat!(\"NO\", 'T', \"ES.md\");",
        ] {
            assert!(reads(&root, text, "NOTES.md"), "{text}");
        }
        for text in [
            "include_str!(\"../DESIGN.md\");",
            "read_dir(\"../net\");",
            "let command = 1;",
        ] {
            assert!(!reads(&root, text, "NOTES.md"), "{text}");
        }
        for text in ["read_dir(\"../net\");", "root.join(\"net/RELEASES.md\");"] {
            assert!(reads(&root, text, "net/RELEASES.md"), "{text}");
        }
        assert!(!reads(&root, "join(\"td-net/src\");", "net/RELEASES.md"));
    }

    /// A manifest's strings count, its dependencies, comments and review
    /// metadata aside.
    #[test]
    fn a_manifest_reads_what_it_names() {
        let root = fixture();
        let roster = [krate("td-aa"), krate("td-reader")];
        let reads = |line: &str, changed: &str| {
            let text = format!("[package]\nname = \"td-reader\"\n{line}\n");
            write(&root, &[("td-reader/Cargo.toml", &text)]);
            altered(&root, &roster, &[changed]).contains(&"td-reader".to_string())
        };
        for line in ["include = ['../NOTES.md']", "[lib]\npath = \"../NOTES.md\""] {
            assert!(reads(line, "NOTES.md"), "{line}");
        }
        assert!(reads(
            "[lib]\npath = \"../td-aa/src/lib.rs\"",
            "td-aa/src/lib.rs"
        ));
        for line in ["# NOTES.md", "source-inputs = [\"../engine\"]"] {
            assert!(!reads(line, "NOTES.md"), "{line}");
            assert!(!reads(line, "engine/src/gpt.rs"), "{line}");
        }
    }

    /// td-link links td-aa, td-dev tests with it, td-run runs a program of
    /// it, and td-far links td-dev.
    #[test]
    fn a_crate_s_tests_reach_only_who_reads_them() {
        let root = fixture();
        let link = "[dependencies]\ntd-aa = { path = \"../td-aa\" }\n";
        write(
            &root,
            &[
                ("td-aa/tests/a.rs", "fn main() {}\n"),
                ("td-aa/DESIGN.md", "\n"),
                ("td-aa/spec/table", "\n"),
                (
                    "td-aa/src/lib.rs",
                    "#[cfg(test)]\nmod tests { include_str!(\"../DESIGN.md\"); }\ninclude_str!(\"../spec/table\");\n",
                ),
                ("td-link/Cargo.toml", link),
                ("td-link/src/lib.rs", ""),
                ("td-dev/Cargo.toml", ""),
                ("td-dev/src/lib.rs", ""),
                ("td-run/Cargo.toml", ""),
                ("td-run/src/lib.rs", ""),
                ("td-run/tests/r.rs", "run(\"../td-aa/target/debug/td-aa\"); build(\"../td-aa/Cargo.toml\");"),
                ("td-far/Cargo.toml", ""),
                ("td-far/src/lib.rs", ""),
            ],
        );
        let mut roster = ["td-aa", "td-dev", "td-far", "td-link", "td-run"].map(krate);
        roster[1].path_dev_dependencies = vec!["td-aa".into()];
        roster[2].path_dependencies = vec!["td-dev".into()];
        roster[3].path_dependencies = vec!["td-aa".into()];
        for path in ["td-aa/tests/a.rs", "td-aa/DESIGN.md"] {
            assert_eq!(altered(&root, &roster, &[path]), ["td-aa", "td-run"]);
        }
        for path in [
            "td-aa/src/lib.rs",
            "td-aa/Cargo.toml",
            "td-aa/Cargo.lock",
            "td-aa/build.rs",
            "td-aa/spec/table",
            // Gone, so nothing can say who read it.
            "td-aa/assets/font",
        ] {
            assert_eq!(
                altered(&root, &roster, &[path]),
                ["td-aa", "td-dev", "td-link", "td-run"],
                "{path}"
            );
        }
        for declared in [
            "[[test]]\nname = \"a\"\n",
            "[[bin]]\nname = \"a\"\npath = \"tests/a.rs\"\n",
        ] {
            write(&root, &[("td-aa/Cargo.toml", declared)]);
            let linked = altered(&root, &roster, &["td-aa/tests/a.rs"]);
            assert_eq!(
                linked,
                ["td-aa", "td-dev", "td-link", "td-run"],
                "{declared}"
            );
        }
        assert_eq!(
            altered(&root, &roster, &["td-dev/src/lib.rs"]),
            ["td-dev", "td-far"]
        );
    }

    /// The first tracked path on which a name that `elsewhere` leaves out is
    /// a source after all.
    fn hidden<'a>(roster: &[GateCrate], files: impl Iterator<Item = &'a str>) -> Option<&'a str> {
        let source = |name| NAMED.contains(&name) || roster.iter().any(|c| c.name == name);
        files.into_iter().find(|file| {
            let names: Vec<&str> = file.split('/').collect();
            RUNTIME.contains(names.first().unwrap())
                || names
                    .windows(2)
                    .any(|pair| RUNTIME.contains(&pair[0]) && source(pair[1]))
        })
    }

    #[test]
    fn no_source_lies_where_a_program_does() {
        let some = [krate("td-aa")];
        for (path, clash) in [
            ("td-aa/src/lib.rs", false),
            ("td-aa/src/bin/tool.rs", false),
            ("tests/lib/td-ab/x", false),
            ("tests/lib/td-aa/x", true),
            ("recipes/share/engine", true),
            ("etc/passwd", true),
        ] {
            assert_eq!(hidden(&some, [path].into_iter()).is_some(), clash, "{path}");
        }
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            return;
        };
        let Some(files) = preflight_git(&root, &["ls-files"], None) else {
            eprintln!("SKIP: no git checkout");
            return;
        };
        let files = String::from_utf8(files).unwrap();
        assert!(files.lines().count() > roster.len());
        assert_eq!(hidden(&roster, files.lines()), None);
        for name in NAMED {
            assert!(root.join(name).is_dir(), "{name}");
        }
    }

    /// The modules `code` names behind `prefix`, singly or in braces.
    fn modules(code: &str, prefix: &str) -> Vec<String> {
        let word = |c: char| c == '_' || c.is_ascii_alphanumeric();
        let mut out = Vec::new();
        for rest in code.split(prefix).skip(1) {
            let end = match rest.starts_with('{') {
                true => rest.find(';').unwrap_or(rest.len()),
                false => rest.find(|c| !word(c)).unwrap_or(rest.len()),
            };
            out.extend(rest[..end].split(|c| !word(c)).map(str::to_string));
        }
        out
    }

    #[test]
    fn the_engine_that_judges_a_step_is_every_step_s() {
        assert_eq!(
            modules("use a::{b, c::d}; a::e::f()", "a::")[1..],
            ["b", "", "c", "", "d", "", "e"]
        );
        let root = repo_root();
        let read = |path: &str| production_code(&std::fs::read_to_string(root.join(path)).unwrap());
        let library = read("engine/src/lib.rs");
        let mounted = |name: &str| {
            let (before, _) = library.split_once(&format!("\npub mod {name};"))?;
            let mount = before.lines().rev().take_while(|l| l.starts_with('#'));
            let mut paths = mount.filter_map(|l| l.strip_prefix("#[path = \"../../"));
            paths
                .next()
                .map(|path| path.trim_end_matches("\"]").to_string())
        };
        // A module of the engine keeps its name where the builder passes it
        // on, as `use td_engine::sha256;` in `main.rs` does.
        let names = |path: &str| {
            let code = blank_literals(&read(path));
            let behind = ["crate::", "td_engine::", "super::"].map(|by| modules(&code, by));
            behind.concat()
        };
        let mut named: Vec<String> = Vec::new();
        for judge in crate::engine_set::STEP_JUDGES {
            named.extend(names(judge));
        }
        let mut judging = std::collections::BTreeSet::new();
        // What is named of `lib.rs` itself.
        let mut own = Vec::new();
        while let Some(name) = named.pop() {
            let path = mounted(&name).unwrap_or(format!("engine/src/{name}.rs"));
            if name.is_empty() || name == "lib" {
                continue;
            }
            if !root.join(&path).is_file() {
                own.push(name);
            } else if judging.insert(path.clone()) {
                named.extend(names(&path));
                assert!(!has_unresolved_modules(&read(&path)), "{path}");
            }
        }
        judging.insert("engine/Cargo.toml".to_string());
        assert!(judging.iter().eq(judging::JUDGING_ENGINE), "{judging:#?}");
        let declares = [
            "pub mod ",
            "mod ",
            "#[path = ",
            "#[cfg(test)]",
            "extern crate alloc ",
            "pub const ",
        ];
        for line in read("engine/src/lib.rs")
            .lines()
            .filter(|l| !l.trim().is_empty())
        {
            assert!(
                declares.iter().any(|d| line.starts_with(d)) && line.ends_with([';', ']']),
                "{line}"
            );
            if let Some(constant) = line.strip_prefix("pub const ") {
                let constant = constant.split(':').next().unwrap();
                assert!(!own.iter().any(|name| name == constant), "{line}");
            }
        }
        let roster = [krate("td-aa")];
        for path in judging::JUDGING_ENGINE {
            assert_eq!(class(&roster, path), Class::Shared, "{path}");
        }
    }

    /// Some of a crate's edges are not in its sources but in what td-builder
    /// does for it.
    #[test]
    fn a_crypto_crate_reads_what_its_driver_stages() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            return;
        };
        let reads = Reads::of(&ALLOC, &root, &roster).unwrap();
        for path in ["td-crypto/Cargo.lock"] {
            let mut nodes = reads.nodes(&ALLOC).unwrap();
            reads.mark(&roster, path, &mut nodes);
            reads.spread(&mut nodes);
            for (at, krate) in roster.iter().enumerate() {
                if crate::crypto_policy::admitted(&krate.name) {
                    assert!(Reads::selects(&nodes, at), "{path} {}", krate.name);
                }
            }
        }
    }

    /// Its tests run a store and a mail client that no source of it names.
    #[test]
    fn the_mail_tests_read_the_programs_built_for_them() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            return;
        };
        let legs = |path| altered(&root, &roster, &[path]);
        let mail = |path| legs(path).iter().any(|name| name == "td-mta");
        assert!(mail("td-db-server/src/main.rs"));
        assert!(mail("td-mail/src/main.rs"));
        // Its own tests answer for what it draws with.
        let drawn = legs("td-draw/src/lib.rs");
        assert!(drawn.iter().any(|name| name == "td-mail"), "{drawn:?}");
        assert!(!mail("td-draw/src/lib.rs"), "{drawn:?}");
        // Yet it is built from it, so the key and the view hold it.
        let place = |name| roster.iter().position(|c| c.name == name).unwrap();
        let reads = Reads::of(&ALLOC, &root, &roster).unwrap();
        // Whatever else of td-mta leads to the store.
        let server = (product(place("td-db-server")), super::legs(place("td-mta")));
        assert!(reads.edges.contains(&server));
        let made_of = reads.made_of(&ALLOC, place("td-mta")).unwrap();
        let mail = &roster[place("td-mail")];
        assert!(!mail.path_dev_dependencies.is_empty());
        let tests = mail.path_dev_dependencies.iter().map(String::as_str);
        for name in ["td-db-server", "td-mail", "td-draw"]
            .into_iter()
            .chain(tests)
        {
            assert!(made_of[product(place(name))], "{name}");
        }
    }

    fn repo_root() -> PathBuf {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        manifest.parent().unwrap().to_path_buf()
    }
}
