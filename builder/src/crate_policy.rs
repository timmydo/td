//! Which crates and crate sources the tree may hold: the roster of `td-*`
//! crates, what a manifest may depend on, what a lock may list and what
//! Cargo's configuration may not redirect. Nothing else admits a crate;
//! `crypto_policy` names the only ones from outside. The tests hold the
//! committed tree to it, whoever else asks.

use std::path::Path;

/// What a guarded lock must list. The workspace root carries one `[[package]]`
/// per member. A standalone `td-*` crate carries exactly its own package plus
/// the roster crates its manifest depends on by path, transitively: never a
/// registry or git crate except the named Crypto policy. No path points
/// outside the roster, so the engine
/// workspace's members still reach a target crate only as shared source.
/// Names here are roster DIRECTORY names, for `own` and `allowed` alike. A
/// lock spells package names, so every roster crate's package name must equal
/// its directory; one that differed would red loudly on either side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LockMembers {
    Count(usize),
    Roster {
        own: String,
        allowed: Vec<String>,
    },
    Crypto {
        own: String,
        engine: crate::crypto_policy::Engine,
    },
}

/// The shared lock guard. Count/Roster require the exact local package set
/// and no registry source; Crypto requires what the tree's engine does.
pub(crate) fn assert_dependency_free(
    root: &Path,
    lock: &str,
    members: &LockMembers,
) -> Result<(), String> {
    // An unreadable lock is a failure, not a pass: a guard that answers OK when
    // it cannot see the file is a guard that has silently stopped guarding.
    let text = std::fs::read_to_string(root.join(lock))
        .map_err(|e| format!("{lock} could not be read: {e}"))?;
    dependency_free(lock, &text, members)
}

/// The check itself, over the lock's TEXT — no filesystem, so its cases are
/// literals in the test rather than a fixture tree.
fn dependency_free(lock: &str, text: &str, expected: &LockMembers) -> Result<(), String> {
    if let LockMembers::Crypto { own, engine } = expected {
        return crate::crypto_policy::lock_pin(*engine, own, text);
    }
    let names = lock_package_names(lock, text)?;
    match expected {
        LockMembers::Crypto { .. } => return Err("crypto lock was not dispatched".into()),
        LockMembers::Count(expected) => {
            let found = names.len();
            if found != *expected {
                return Err(format!(
                    "{lock} lists {found} packages, expected exactly {expected} (its own path \
                     members) — it must carry ZERO external crates (AGENTS.md 'Rust code'); \
                     adding one is a reviewed decision"
                ));
            }
        }
        LockMembers::Roster { own, allowed } => {
            if !names.contains(own) {
                return Err(format!("{lock} does not list its own package `{own}`"));
            }
            for name in &names {
                if name != own && !allowed.contains(name) {
                    return Err(format!(
                        "{lock} lists package `{name}`, which is neither `{own}` nor a `td-*` \
                         roster crate its manifest depends on by path — it must carry ZERO \
                         external crates (AGENTS.md 'Rust code'); a dependency outside the \
                         roster is a reviewed decision"
                    ));
                }
            }
            for dep in allowed {
                if !names.contains(dep) {
                    return Err(format!(
                        "{lock} does not list `{dep}`, which its manifest depends on by \
                         path — the committed lock is stale"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The `name` of every `[[package]]` in a lock's text, in order, refusing any
/// `source` line on the way. Headers are read as cargo reads them
/// (`normalize_header`) and values as TOML strings (`toml_string`), so a
/// spelling cargo accepts but never writes cannot read as silence. A
/// dependency-free lock has nothing but `[[package]]` tables — `[metadata]`
/// carries registry checksums and `[[patch.unused]]` a patch — so any other
/// table is refused. A package without a name, a second name in one block, or
/// a name listed twice is malformed rather than absent: a guard that reads
/// nothing out of a lock it cannot parse has stopped guarding.
pub(crate) fn lock_package_names(lock: &str, text: &str) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = Vec::new();
    let mut open = false;
    let mut named = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if open && !named {
                return Err(format!("{lock} has a [[package]] entry with no name"));
            }
            match normalize_header(line) {
                Some((header, true)) if header == "package" => {
                    open = true;
                    named = false;
                }
                Some((header, _)) => {
                    return Err(format!(
                        "{lock} carries a `[{header}]` table — a dependency-free lock lists \
                         only [[package]] entries (AGENTS.md 'Rust code')"
                    ));
                }
                None => return Err(format!("{lock}: `{line}` is not a table header")),
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        // A quoted key is the same key to TOML: `"source"` reds like `source`.
        // An escaped one spells a key the eye does not see (`"source"`
        // is `source`); cargo writes none, so it is refused unread.
        let key = key.trim();
        if key.contains('\\') {
            return Err(format!(
                "{lock}: `{line}` spells a key with an escape — a lock's keys are bare"
            ));
        }
        let key = key.trim_matches(['"', '\'']);
        if key == "source" {
            return Err(format!(
                "{lock} carries an external `source = ` — it must carry ZERO external crates \
                 (AGENTS.md 'Rust code'); adding one is a reviewed decision"
            ));
        }
        if !open || key != "name" {
            continue;
        }
        if named {
            return Err(format!("{lock} has a [[package]] entry with two names"));
        }
        let Some(name) = toml_string(value) else {
            return Err(format!("{lock}: `{line}` is not a quoted package name"));
        };
        if names.iter().any(|seen| seen == name) {
            return Err(format!("{lock} lists package `{name}` twice"));
        }
        names.push(name.to_string());
        named = true;
    }
    if open && !named {
        return Err(format!("{lock} has a [[package]] entry with no name"));
    }
    if names.is_empty() {
        return Err(format!("{lock} lists no packages"));
    }
    Ok(names)
}

/// A TOML basic or literal string as the value of a `key = value` line, with
/// a trailing comment dropped: `"td-ui"`, `'td-ui'`, `"td-ui" # note`. An
/// escape inside the quotes, or anything else after them, is not a string
/// this guard reads; it refuses rather than guesses.
pub(crate) fn toml_string(value: &str) -> Option<&str> {
    let value = value.trim();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = value.get(1..)?;
    let end = inner.find(quote)?;
    let rest = inner.get(end.checked_add(1)?..)?.trim();
    if !rest.is_empty() && !rest.starts_with('#') {
        return None;
    }
    inner
        .get(..end)
        .filter(|name| !name.is_empty() && !name.contains('\\'))
}

/// A standalone target crate the `cargo-test` preflight gates, discovered from
/// the tree rather than listed here.
///
/// Discovered, not tabled: a central table carrying a hardcoded array length
/// is the shape concurrent agents collide on, since every pair of agents
/// adding a crate would conflict on the row AND on the count. A crate joins the gate by EXISTING —
/// a `td-*/Cargo.toml` at the repo root — so adding one touches no file outside the new crate's own
/// directory.
///
/// The prefix is the whole of the discovery rule because it already describes
/// exactly the gated set: the three workspace members are compiled by
/// `--workspace`, `net` is the external-dependency tier whose lock is
/// deliberately NOT dependency-free, and none of them wears it. A crate that
/// wants the gate and cannot wear the prefix is an amendment here, which is the
/// same reviewed act that adding a row used to be.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct GateCrate {
    pub(crate) trusted_test_root: Option<&'static str>,
    pub(crate) native_compositor_tests: bool,
    pub(crate) native_fixture_feature: Option<String>,
    /// The directory name, which is also the crate name and the manifest path
    /// the commands are spelled with: `td-sh`.
    pub(crate) name: String,
    /// Sibling roster crates the manifest depends on by path under
    /// `[dependencies]`, in declaration order, each admitted only in the one
    /// spelling `manifest_path_dependencies` accepts. The lock cannot say
    /// where a path dependency came from, so this is where "no path outside
    /// the roster" is established.
    pub(crate) path_dependencies: Vec<String>,
    /// The same under `[dev-dependencies]`. Kept apart because cargo resolves
    /// a crate's own dev-dependencies into its lock but never a dependency's,
    /// so a closure that followed them would expect packages cargo refuses
    /// to write.
    pub(crate) path_dev_dependencies: Vec<String>,
    /// Whether clippy lints test and bench targets too. DECLARED rather than
    /// assumed in either direction: turning it on repo-wide is more lint
    /// coverage and a separate reviewed change, and defaulting it on would red
    /// crates never clean under it on a diff that did not touch the target that
    /// is unclean.
    pub(crate) clippy_all_targets: bool,
    /// Extra arguments after `cargo test`'s `--` separator. Declared for the
    /// same reason: `--include-ignored` runs a DIFFERENT suite rather than more
    /// of the same one, and inheriting it repo-wide would run every crate's
    /// deliberately-ignored tests.
    pub(crate) test_args: Option<String>,
    /// Additional cargo test suffix, including any libtest separator.
    /// Coalesce identical commands, keep distinct suites in the same group.
    pub(crate) gate_test_args: Option<String>,
}

/// The `td-*` directories under `root` carrying a `Cargo.toml`, alphabetically
/// so a rendered command list never depends on readdir order.
///
/// An unreadable root, an unreadable manifest, and a malformed declaration are
/// ERRORS rather than skips. This list decides which crates are compiled at
/// all, so a discovery that quietly returns fewer of them is the dispatcher
/// narrowing its own coverage — the exact failure `HOST_ONLY_ENGINE_SOURCES`
/// refuses to allow for `affected.rs` itself. An empty answer is refused for
/// the same reason: a preflight looping over nothing exits 0 having compiled
/// nothing.
pub(crate) fn discover_gate_crates(root: &Path) -> Result<Vec<GateCrate>, String> {
    let entries = std::fs::read_dir(root)
        .map_err(|e| format!("{} could not be read: {e}", root.display()))?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{} could not be walked: {e}", root.display()))?;
        let raw = entry.file_name();
        // Candidacy is decided on the lossy form: whether a name that is not
        // UTF-8 matters is answered below, once we know it is a crate at all.
        if !raw.to_string_lossy().starts_with("td-") {
            continue;
        }
        let path = entry.path();
        // Only a DIRECTORY holding a manifest is a gate member, and both
        // questions come BEFORE any judgement of the name. `read_dir` yields
        // plain files too, so asking about the name first makes a stray
        // `td-notes.txt` — or a `td-sh.orig` backup with no manifest in it —
        // red every check on the branch. `symlink_metadata` rather than
        // `is_dir()`, so "not a directory" and "could not tell" stay different
        // answers, and a linked directory is refused rather than followed: a
        // roster name is what a sibling `path = "../NAME"` dependency
        // resolves to, so a `td-*` link into another tree would put that
        // tree on the roster under a name the lock guard admits. A link to a
        // plain file is as stray as the file, and a dangling one is nothing;
        // a target that cannot be told apart is refused, as the entry itself
        // would be.
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => match std::fs::metadata(&path) {
                Ok(target) if target.is_dir() => {
                    return Err(format!(
                        "{}: a symlink cannot be a roster crate — a sibling dependency \
                         must resolve to a real directory in this tree",
                        path.display()
                    ));
                }
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(format!(
                        "{}: the symlink's target could not be inspected: {e}",
                        path.display()
                    ));
                }
            },
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} could not be inspected: {e}", path.display())),
        }
        // `is_file()` answers false for a permission error or a symlink loop as
        // readily as for a missing file, which would drop a real crate from the
        // roster without a word.
        let manifest = path.join("Cargo.toml");
        match std::fs::metadata(&manifest) {
            Ok(meta) if meta.is_file() => {}
            // A `td-*` directory that is not a crate is not a gate member.
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "{} could not be inspected: {e}",
                    manifest.display()
                ))
            }
        }
        // It IS a crate. Only now must its name be one a command can spell: the
        // name is interpolated into the same `sh -c` string as the declared
        // args, and into a `--manifest-path`. A crate-shaped directory under an
        // unusable name is refused rather than gated, because the alternative is
        // running cargo against a backup copy of a crate.
        let Some(name) = raw.to_str() else {
            return Err(format!(
                "{}: a crate directory whose name is not UTF-8 cannot be gated",
                path.display()
            ));
        };
        let bad = name
            .chars()
            .find(|c| !c.is_ascii_alphanumeric() && *c != '-' && *c != '_');
        if let Some(bad) = bad {
            return Err(format!(
                "{name}: a gated crate directory may not contain `{bad}` — rename \
                 it or move it out of the repo root"
            ));
        }
        names.push(name.to_string());
    }
    names.sort();
    let mut out: Vec<GateCrate> = Vec::new();
    for name in names {
        let manifest = root.join(&name).join("Cargo.toml");
        let text = std::fs::read_to_string(&manifest)
            .map_err(|e| format!("{} could not be read: {e}", manifest.display()))?;
        out.push(parse_gate_crate(&name, &text)?);
    }
    if out.is_empty() {
        return Err(format!(
            "no `td-*/Cargo.toml` under {} — the gate roster must not be empty",
            root.display()
        ));
    }
    Ok(out)
}

/// The roster crates a manifest depends on by path, in the one admitted
/// spelling: `NAME = { path = "../NAME" }` on its own line under
/// `[dependencies]` or `[dev-dependencies]`. Anything else in a dependency
/// table is an error rather than an unrelated line: a version, a git or
/// registry source, a feature list, a rename, a path that is not the sibling
/// directory of the same name, a `[build-dependencies]` or
/// `[workspace.dependencies]` table, or the multi-line `[dependencies.NAME]`
/// form. The manifest's shape is held narrow enough for a line reader to be
/// exact: headers are bare, so a quoted or escaped spelling cannot name the
/// admitted table another way; values stay on one line, so no multi-line
/// string can carry header-looking text; and `[target.…]`, `[patch]` and
/// `[replace]` tables, which place or redirect dependencies under keys this
/// reader never enters, are refused wherever they appear. The lock cannot
/// show where a path dependency came from — an outside copy under a roster
/// name resolves to the same `[[package]]` line — so the manifest is where
/// "no path outside the roster" is established, and the lock guard then
/// holds the lock to what the manifests declare. Whether the name is on the
/// roster is the caller's check; this reads one manifest.
fn manifest_path_dependencies(
    name: &str,
    manifest: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    if crate::crypto_policy::admitted(name) {
        crate::crypto_policy::manifest_pin(name, manifest)?;
    }
    let mut deps: Vec<String> = Vec::new();
    let mut dev: Vec<String> = Vec::new();
    let mut inside: Option<bool> = None;
    let mut seen_header = false;
    for raw in manifest.lines() {
        // A line reader cannot see through a multi-line string, inside which
        // a `[dependencies]` line is text rather than a table. Refuse the
        // form rather than guess; every roster manifest keeps values on one
        // line.
        if raw.contains("\"\"\"") || raw.contains("'''") {
            return Err(format!(
                "{name}: multi-line string `{}` — a roster manifest keeps every value on \
                 one line so its tables can be read line by line",
                raw.trim()
            ));
        }
        // A header is a bare dotted path. `normalize_header` folds quoted
        // segments for the gate table's near-miss check, so `[" dependencies "]`
        // — a different table to TOML — would read as the admitted one, and an
        // escape spells the admitted table unrecognisably: `["dependencies"]`
        // IS `[dependencies]`. The raw line is tested up to its first `]`,
        // before the comment strip below, since a `#` inside a quoted segment
        // would otherwise hide the rest of the header; a quoted segment opens
        // before any `]` it contains, and a comment after the header may say
        // what it likes. No roster manifest quotes a header.
        if let Some(rest) = raw.trim_start().strip_prefix('[') {
            let head = rest.split(']').next().unwrap_or(rest);
            if head.contains(['"', '\'', '\\']) {
                return Err(format!(
                    "{name}: header `{}` is quoted — a roster manifest's table headers \
                     are bare, so each can be read for what it is (AGENTS.md 'Rust code')",
                    raw.trim()
                ));
            }
        }
        let line = raw.split('#').next().unwrap_or(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            // A continued array element such as `[1, 2],` lands here too; the
            // gate-table reader over the same text refuses it as well.
            let Some((header, array)) = normalize_header(line) else {
                return Err(format!("{name}: `{line}` is not a section header"));
            };
            seen_header = true;
            inside = match header.as_str() {
                "dependencies" if !array => Some(false),
                "dev-dependencies" if !array => Some(true),
                _ => None,
            };
            if inside.is_none() && header.contains("dependencies") {
                return Err(format!(
                    "{name}: `{line}` is not an admitted dependency table — a roster \
                     crate depends on a sibling only as `NAME = {{ path = \"../NAME\" }}` \
                     under a bare [dependencies] or [dev-dependencies] header \
                     (AGENTS.md 'Rust code')"
                ));
            }
            // A `[target.…]` table exists to hold dependencies under a key of
            // its own (`dependencies = { … }` beneath it is that target's
            // dependency table), and `[patch]` and `[replace]` to redirect
            // what a name resolves to. None has a place in a roster manifest.
            let table = header.split('.').next().unwrap_or(&header);
            if matches!(table, "target" | "patch" | "replace") {
                return Err(format!(
                    "{name}: `{line}` places or redirects dependencies outside the \
                     admitted tables — a roster manifest carries no target, patch or \
                     replace table (AGENTS.md 'Rust code')"
                ));
            }
            continue;
        }
        if !seen_header {
            // A key before the first table is top level: `dependencies = { … }`
            // or `dependencies.NAME = { … }` there IS the dependency table in a
            // spelling this reader would otherwise never enter. Every roster
            // manifest opens with [package], so nothing legitimate is here.
            return Err(format!(
                "{name}: top-level key `{line}` precedes the first table — a roster \
                 manifest opens with [package] and declares dependencies only under \
                 a bare [dependencies] or [dev-dependencies] header"
            ));
        }
        let Some(is_dev) = inside else {
            // No other table may carry a dependency key of its own: under
            // `[workspace]`, `dependencies = { … }` is a table this reader
            // never enters. The target tables that would make one live are
            // refused above; this holds the remaining ones to the same line.
            // A continued value has no `=` and is passed over, and the key is
            // matched whole, so a `no-dependencies` feature is not one.
            if let Some((key, _)) = line.split_once('=') {
                let key = key.trim().trim_matches(['"', '\'']);
                let base = key
                    .split('.')
                    .next()
                    .unwrap_or(key)
                    .trim()
                    .trim_matches(['"', '\'']);
                if matches!(
                    base,
                    "dependencies" | "dev-dependencies" | "build-dependencies"
                ) {
                    return Err(format!(
                        "{name}: `{line}` names a dependency table outside the admitted \
                         headers — a roster crate declares dependencies only under a \
                         bare [dependencies] or [dev-dependencies] header (AGENTS.md \
                         'Rust code')"
                    ));
                }
            }
            continue;
        };
        if !is_dev
            && ((name == "td-crypto" && crate::crypto_policy::DEPENDENCIES.contains(&line))
                || (name == "td-tls-provider"
                    && crate::crypto_policy::TLS_PROVIDER_DEPENDENCIES.contains(&line)))
        {
            continue;
        }
        let admitted = line
            .split_once(" = ")
            .filter(|(key, _)| !key.is_empty() && key.chars().all(is_name_char))
            .filter(|(key, value)| *value == format!("{{ path = \"../{key}\" }}"))
            .map(|(key, _)| key);
        let Some(dep) = admitted else {
            return Err(format!(
                "{name}: dependency line `{line}` is not `NAME = {{ path = \"../NAME\" }}` — \
                 a roster crate may depend only on a sibling roster crate, by that exact \
                 spelling; anything else is a reviewed decision (AGENTS.md 'Rust code')"
            ));
        };
        if dep == name {
            return Err(format!("{name}: depends on itself"));
        }
        if deps.iter().chain(dev.iter()).any(|seen| seen == dep) {
            return Err(format!("{name}: names dependency `{dep}` twice"));
        }
        if is_dev { &mut dev } else { &mut deps }.push(dep.to_string());
    }
    Ok((deps, dev))
}

/// The crates td-fido/DESIGN.md ("Consumers") lets depend on td-fido.
const FIDO_DEPENDENTS: &[&str] = &[
    "td-web",
    "td-secret",
    "td-tpm",
    "td-protector",
    "td-boot",
    "td-install",
    "td-luks",
];

/// Refuses a direct td-fido dependency from any other roster crate: a new
/// dependent is an amendment to td-fido/DESIGN.md and this list.
fn refuse_fido_dependent(krate: &str, dep: &str) -> Result<(), String> {
    if dep == "td-fido" && !FIDO_DEPENDENTS.contains(&krate) {
        return Err(format!(
            "{krate}/Cargo.toml depends on td-fido, which only {} may \
             (td-fido/DESIGN.md, \"Consumers\")",
            FIDO_DEPENDENTS.join(", ")
        ));
    }
    Ok(())
}

/// A cargo config may not redirect a dependency behind the manifests' backs:
/// a `paths` override substitutes a directory for a dependency by name, and
/// `[patch]` or `[source]` tables replace what a name resolves to, all
/// without touching a manifest or writing a `source` line into a lock. The
/// repository config carries the test runner and nothing else, so any of
/// those keys is refused, not interpreted, under either file name cargo
/// reads and however the header is spelled. Cargo also walks up from the
/// working directory, so a roster crate may carry no `.cargo` directory of
/// its own: the repository's is the only one.
fn refuse_cargo_config_overrides(root: &Path, roster: &[GateCrate]) -> Result<(), String> {
    if roster
        .iter()
        .any(|k| crate::crypto_policy::admitted(&k.name))
    {
        crate::crypto_policy::cargo_config(root)?;
        for name in crate::crypto_policy::LOCAL_SOURCES {
            crate::crypto_policy::no_build_script(root, name)?;
        }
    }
    for krate in roster {
        let local = root.join(&krate.name).join(".cargo");
        match std::fs::symlink_metadata(&local) {
            Ok(_) => {
                return Err(format!(
                    "{}: a roster crate carries no .cargo directory — the repository's \
                     config is the only cargo config (AGENTS.md 'Rust code')",
                    local.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} could not be inspected: {e}", local.display())),
        }
    }
    for name in [".cargo/config.toml", ".cargo/config"] {
        let config = root.join(name);
        let text = match std::fs::read_to_string(&config) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} could not be read: {e}", config.display())),
        };
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.contains("\"\"\"") || line.contains("'''") {
                return Err(format!(
                    "{name}: multi-line string `{line}` — the cargo config keeps every \
                     value on one line so it can be read line by line"
                ));
            }
            // The first dotted segment of a header or key names the table:
            // `[ patch.crates-io ]`, `["patch".crates-io]`, `[[patch.unused]]`,
            // `[paths]`, `paths = […]` and `patch.crates-io.NAME = …` all
            // read as what they are. Comments are not stripped first, since
            // a `#` inside a quoted segment would hide the rest of a header.
            // A line that is neither — a value continued from an array's
            // opening line — is passed over: the key that opened it was read.
            let head = if line.starts_with('[') {
                line.trim_start_matches('[')
            } else if let Some((key, _)) = line.split_once('=') {
                key
            } else {
                continue;
            };
            let segment = head.split(['.', ']']).next().unwrap_or(head).trim();
            // An escape spells a table name the eye does not see:
            // `"paths"` is `paths`. No key here needs one.
            if head.contains('\\')
                || (segment.trim_matches(['"', '\'']) == "env" && line.contains('\\'))
            {
                return Err(format!(
                    "{name} spells a key with an escape (`{line}`) — the cargo \
                     config's keys are bare, so each can be read for what it is \
                     (AGENTS.md 'Rust code')"
                ));
            }
            // `include` loads further config files this guard would never
            // read; it is refused with the redirects.
            let table = segment.trim_matches(['"', '\'']).trim();
            if matches!(table, "paths" | "patch" | "source" | "include") {
                return Err(format!(
                    "{name} redirects dependency resolution (`{line}`) — the roster's \
                     manifests are the only place a dependency may point, and this \
                     file the only cargo config (AGENTS.md 'Rust code')"
                ));
            }
        }
    }
    Ok(())
}

/// Every roster crate `name`'s lock lists beyond itself, sorted: its own
/// dependencies and dev-dependencies, then transitively the dependencies —
/// never the dev-dependencies — of what those reach, which is what cargo
/// resolves. Cargo cannot resolve a cycle, and a name already collected is
/// not revisited here.
fn roster_closure(roster: &[GateCrate], name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut pending: Vec<String> = roster
        .iter()
        .find(|krate| krate.name == name)
        .map(|krate| {
            krate
                .path_dependencies
                .iter()
                .chain(krate.path_dev_dependencies.iter())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    while let Some(next) = pending.pop() {
        if next == name || out.contains(&next) {
            continue;
        }
        if let Some(krate) = roster.iter().find(|krate| krate.name == next) {
            pending.extend(krate.path_dependencies.iter().cloned());
        }
        out.push(next);
    }
    out.sort();
    out
}

/// The table a crate declares its gating in, normalized (no brackets).
const GATE_SECTION: &str = "package.metadata.td-gate";

/// A section header line reduced to the table it names: no trailing comment, no
/// brackets, no per-segment quoting, no incidental whitespace.
///
/// `[ package.metadata."td-gate" ] # note` and `[package.metadata.td-gate]` are
/// the same table to cargo, so they must be the same table here — otherwise the
/// spellings cargo accepts are exactly the ones that read as silence.
fn normalize_header(line: &str) -> Option<(String, bool)> {
    let head = line.split('#').next().unwrap_or(line).trim();
    let inner = head.strip_prefix('[')?.strip_suffix(']')?;
    // `[[x]]` is an array of tables, not the table. Unwrapping the second pair
    // lets the NEAR-MISS check below see it; `array` keeps it from being read
    // as a declaration.
    let (inner, array) = match inner.strip_prefix('[').and_then(|i| i.strip_suffix(']')) {
        Some(i) => (i, true),
        None => (inner, false),
    };
    let mut out = String::new();
    for seg in inner.split('.') {
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(seg.trim().trim_matches(['"', '\'']).trim());
    }
    Some((out, array))
}

/// Whether a normalized header is a NEAR MISS for the gate table: the same
/// block, misspelled. Case and `_`/`-` are folded because those are the typos a
/// manifest author actually makes.
fn resembles_gate_section(header: &str) -> bool {
    let relaxed = header.replace('_', "-").to_ascii_lowercase();
    if relaxed == GATE_SECTION {
        return true;
    }
    match relaxed.strip_prefix("package.metadata.") {
        Some(rest) => rest.starts_with("td"),
        None => false,
    }
}

/// Roster crates that exist only to test others: they assert and panic as a
/// test does, so a crate may name one under `[dev-dependencies]` and never
/// under `[dependencies]`, where it would link into a shipped binary.
const TEST_SUPPORT_CRATES: &[&str] = &["td-test-compositor"];

/// The optional `[package.metadata.td-gate]` block, over the manifest TEXT so
/// its cases are literals in the test rather than a fixture tree.
///
/// Cargo ignores `package.metadata`, which makes it the crate's own place to
/// say how it wants to be gated without a central table hearing about it.
/// Absent means the defaults, which is what most crates want and what makes
/// adding one a zero-central-edit act. An UNKNOWN key is an error rather than a
/// shrug: a mistyped `clippy-all-targets` that parsed as nothing would silently
/// drop lint coverage, which is the failure this whole roster exists to stop.
pub(crate) fn parse_gate_crate(name: &str, manifest: &str) -> Result<GateCrate, String> {
    let (path_dependencies, path_dev_dependencies) = manifest_path_dependencies(name, manifest)?;
    if let Some(support) = path_dependencies
        .iter()
        .find(|dependency| TEST_SUPPORT_CRATES.contains(&dependency.as_str()))
    {
        return Err(format!(
            "{name}: {support} is test support; name it under [dev-dependencies] only"
        ));
    }
    let mut out = GateCrate {
        trusted_test_root: None,
        native_compositor_tests: false,
        native_fixture_feature: None,
        name: name.to_string(),
        path_dependencies,
        path_dev_dependencies,
        clippy_all_targets: false,
        test_args: None,
        gate_test_args: None,
    };
    let mut inside = false;
    let mut in_metadata_root = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let Some((header, array)) = normalize_header(line) else {
                return Err(format!("{name}: `{line}` is not a section header"));
            };
            inside = !array && header == GATE_SECTION;
            in_metadata_root = !array && header == "package.metadata";
            // A NEAR MISS is an error rather than an unrelated table. The
            // per-key strictness below buys nothing if the block that NAMES
            // those keys can be misspelled into silence: `td_gate`, `td-gat`
            // and `TD-GATE` would each take every default and say nothing,
            // which is the exact failure the unknown-key refusal exists to
            // prevent. Anything else under `package.metadata.td*` is refused
            // too — a future unrelated `td-` table there is a reviewed rename,
            // which is cheaper than a silent default.
            if !inside && resembles_gate_section(&header) {
                // `[[package.metadata.td-gate]]` reaches here too: an array of
                // tables is not the table, and reading it as one would be a
                // guess about what its author meant.
                return Err(format!(
                    "{name}: `[{header}]` is not `[{GATE_SECTION}]` — fix the \
                     name or remove it, rather than leaving a block that \
                     declares nothing"
                ));
            }
            continue;
        }
        // Cargo also accepts the dotted (`td-gate.clippy-all-targets = …`) and
        // inline-table (`td-gate = { … }`) spellings of the same table. This
        // parser reads neither, so it REFUSES them rather than taking the
        // defaults and saying nothing.
        if in_metadata_root {
            if let Some((key, _)) = line.split_once('=') {
                // Folded the way the header is, and with every quote removed
                // rather than trimmed: `"td-gate".clippy-all-targets` leaves a
                // quote in the middle that a trim would keep.
                let key: String = key
                    .chars()
                    .filter(|c| *c != '"' && *c != '\'' && !c.is_whitespace())
                    .collect::<String>()
                    .replace('_', "-")
                    .to_ascii_lowercase();
                if key == "td-gate" || key.starts_with("td-gate.") {
                    return Err(format!(
                        "{name}: spell the gate block as `[{GATE_SECTION}]`, \
                         not as `{line}`"
                    ));
                }
            }
        }
        if !inside || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{name}: `{line}` is not `key = value`"));
        };
        match key.trim() {
            "native-compositor-fixture-feature" => {
                let feature = gate_string(name, key.trim(), value.trim())?;
                if feature.is_empty()
                    || !feature
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err(format!(
                        "{name}: native fixture feature must be one ASCII feature name"
                    ));
                }
                out.native_fixture_feature = Some(feature);
            }
            "native-compositor-tests" => {
                out.native_compositor_tests =
                    gate_bool(name, "native-compositor-tests", value.trim())?;
            }
            "trusted-test-root" => {
                out.trusted_test_root = match value.split('#').next().map(str::trim) {
                    Some("\"shell\"") => Some("shell"),
                    Some("\"private\"") => Some("private"),
                    _ => gate_bool(name, "trusted-test-root", value.trim())?.then_some("1"),
                };
            }
            "clippy-all-targets" => {
                out.clippy_all_targets = gate_bool(name, "clippy-all-targets", value.trim())?;
            }
            "test-args" => out.test_args = Some(gate_string(name, "test-args", value.trim())?),
            "gate-test-args" => {
                out.gate_test_args = Some(gate_string(name, "gate-test-args", value.trim())?)
            }
            other => {
                return Err(format!(
                    "{name}: unknown [package.metadata.td-gate] key `{other}`"
                ));
            }
        }
    }
    if out.native_fixture_feature.is_some() && !out.native_compositor_tests {
        return Err(format!(
            "{name}: native fixture feature requires native-compositor-tests"
        ));
    }
    Ok(out)
}

/// A declared boolean. The first word, so a trailing `# comment` is tolerated
/// the way the rest of these manifests write one.
fn gate_bool(krate: &str, key: &str, value: &str) -> Result<bool, String> {
    // Up to a trailing comment, which TOML does not require a space before.
    // `gate_string` gets the same tolerance for free by halting at its closing
    // quote, and the two should not disagree about what a comment is.
    match value.split('#').next().unwrap_or(value).trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!(
            "{krate}: `{key}` wants true or false, got `{value}`"
        )),
    }
}

/// A declared string, read to its closing quote so a trailing comment is
/// tolerated. Empty is refused: it would render a `--` separator with nothing
/// after it and change the command for no stated reason.
fn gate_string(krate: &str, key: &str, value: &str) -> Result<String, String> {
    let rest = value
        .strip_prefix('"')
        .ok_or_else(|| format!("{krate}: `{key}` wants a quoted string, got `{value}`"))?;
    let end = rest
        .find('"')
        .ok_or_else(|| format!("{krate}: `{key}` has no closing quote: `{value}`"))?;
    let inner = rest.get(..end).unwrap_or_default();
    if inner.trim().is_empty() {
        return Err(format!("{krate}: `{key}` is empty"));
    }
    // These args are interpolated into a command string that `run_shell` hands
    // to `sh -c`, so they are VALIDATED rather than quoted: quoting would
    // change the rendered command a reader is asked to trust, and no legitimate
    // cargo flag needs a shell metacharacter. Before this commit both halves of
    // that string were Rust consts; a manifest can now contribute to it.
    if let Some(bad) = inner.chars().find(|c| !is_shell_safe(*c)) {
        return Err(format!(
            "{krate}: `{key}` may not contain `{bad}` — it is interpolated \
             into a shell command"
        ));
    }
    // `--config` hands cargo a config file or key the lock guard never reads,
    // and `-Z` unlocks unstable behaviour of the same reach; neither is a
    // test argument. Tokens are matched whole, on either side of `--`.
    if inner.split(' ').any(|token| {
        token == "--config" || token.starts_with("--config=") || token.starts_with("-Z")
    }) {
        return Err(format!(
            "{krate}: `{key}` may not carry `--config` or `-Z` — the repository's \
             cargo config is the only one a gate command reads (AGENTS.md 'Rust code')"
        ));
    }
    Ok(inner.to_string())
}

/// The characters a declared value may contribute to a `sh -c` string: enough
/// for any cargo flag, and nothing a shell acts on.
fn is_shell_safe(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=' | ',' | '.' | '/' | '+' | ':' | ' ')
}

/// How many `[[package]]` entries the workspace lock must carry: one per
/// member, since the workspace is dependency-free. Read from the root manifest
/// so adding a member does not need a count changed here as well.
fn workspace_member_count(root: &Path) -> Result<usize, String> {
    Ok(workspace_members(root)?.len())
}

/// The workspace's member directories, as the root manifest's one-line
/// `members` array names them.
pub(crate) fn workspace_members(root: &Path) -> Result<Vec<String>, String> {
    let manifest = root.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|e| format!("{} could not be read: {e}", manifest.display()))?;
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("members") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('[') else {
            return Err("root Cargo.toml `members` is not an inline array".to_string());
        };
        let Some(end) = rest.find(']') else {
            return Err("root Cargo.toml `members` does not close on its line".to_string());
        };
        let members: Vec<String> = rest
            .get(..end)
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if members.is_empty() {
            return Err("root Cargo.toml lists no workspace members".to_string());
        }
        return Ok(members);
    }
    Err("root Cargo.toml has no `members =` line".to_string())
}

/// A manifest or lock stands only where something holds it to a policy: at
/// the root, in a roster crate's or workspace member's own directory, in
/// `net`, and a recipe's lock in `recipes/locks/NAME`. One anywhere else, a
/// directory inside a crate's included, could list any crate unseen.
fn refuse_stray_manifests(root: &Path, roster: &[GateCrate]) -> Result<(), String> {
    let members = workspace_members(root)?;
    each_manifest(root, &mut |path| {
        let held = path.rsplit_once('/').is_none_or(|(dir, file)| {
            dir == "net"
                || roster.iter().any(|krate| krate.name == dir)
                || (file == "Cargo.toml" && members.iter().any(|member| member == dir))
                || (file == "Cargo.lock"
                    && dir
                        .strip_prefix("recipes/locks/")
                        .is_some_and(|name| !name.contains('/')))
        });
        if held {
            return Ok(());
        }
        Err(format!(
            "{path}: no rule reads a crate here, so it could bring in code from outside \
             unseen. Give the crate a `td-*` directory of its own at the root; let a \
             test write the manifest it needs into a temporary directory; put a recipe's \
             lock at recipes/locks/NAME/Cargo.lock (DEVELOPMENT.md, \"Crate manifests \
             and locks\")"
        ))
    })
}

/// Hand `judge` each `Cargo.toml` and `Cargo.lock` git tracks, relative to
/// `root`: build output and scratch are not the source, and a tracked file
/// is, whatever its directory is called. A tree without `.git` holds only a
/// copy of the source and what was built in it, so there the tree is walked
/// past `target` and hidden directories.
fn each_manifest(
    root: &Path,
    judge: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    if !root
        .join(".git")
        .try_exists()
        .map_err(|e| format!("{}/.git: {e}", root.display()))?
    {
        return walk_manifests(root, root, judge);
    }
    let out = std::process::Command::new("git")
        .args(["ls-files", "-z", "--"])
        .args([":(glob)**/Cargo.toml", ":(glob)**/Cargo.lock"])
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let listed = std::str::from_utf8(&out.stdout)
        .map_err(|e| format!("a manifest's path is not UTF-8: {e}"))?;
    listed
        .split('\0')
        .filter(|path| !path.is_empty())
        .try_for_each(judge)
}

fn walk_manifests(
    root: &Path,
    dir: &Path,
    judge: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    let named = |e: std::io::Error| format!("{} could not be walked: {e}", dir.display());
    for entry in std::fs::read_dir(dir).map_err(named)? {
        let entry = entry.map_err(named)?;
        let (name, path) = (entry.file_name(), entry.path());
        if entry.file_type().map_err(named)?.is_dir() {
            if name != "target" && !name.to_string_lossy().starts_with('.') {
                walk_manifests(root, &path, judge)?;
            }
        } else if name == "Cargo.toml" || name == "Cargo.lock" {
            let path = path.strip_prefix(root).unwrap_or(&path);
            judge(
                path.to_str()
                    .ok_or_else(|| format!("{}: not UTF-8", path.display()))?,
            )?;
        }
    }
    Ok(())
}

/// Every lock this preflight answers for, and what it must carry: one
/// `[[package]]` per member for the workspace root; for a standalone crate,
/// exactly its own package plus the closure of roster crates its manifest
/// depends on by path. Both halves are derived, so a crate that gains a
/// sibling dependency edits no list here. A declared dependency that is not a
/// roster crate is refused before any lock is read: the manifests establish
/// where a path dependency points, the lock guard holds each lock to them, and
/// `--frozen` holds cargo to the lock.
///
/// Crypto uses exact reviewed pins, or on td-tls its exact local graph;
/// every other roster closure stays std-only. `--frozen` does not stand in: it
/// demands that the committed lock RESOLVE, not that it be empty.
pub(crate) fn dependency_free_locks(root: &Path) -> Result<Vec<(String, LockMembers)>, String> {
    let mut out = vec![(
        "Cargo.lock".to_string(),
        LockMembers::Count(workspace_member_count(root)?),
    )];
    let roster = discover_gate_crates(root)?;
    refuse_cargo_config_overrides(root, &roster)?;
    refuse_stray_manifests(root, &roster)?;
    for krate in &roster {
        for dep in krate
            .path_dependencies
            .iter()
            .chain(krate.path_dev_dependencies.iter())
        {
            if !roster.iter().any(|other| other.name == *dep) {
                return Err(format!(
                    "{}/Cargo.toml depends on `{dep}`, which is not a `td-*` roster crate — \
                     a roster crate may depend only on a sibling roster crate by path \
                     (AGENTS.md 'Rust code'); anything else is a reviewed decision",
                    krate.name
                ));
            }
            refuse_fido_dependent(&krate.name, dep)?;
        }
    }
    for krate in &roster {
        let closure = roster_closure(&roster, &krate.name);
        let members = if crate::crypto_policy::admitted(&krate.name) {
            LockMembers::Crypto {
                own: krate.name.clone(),
                engine: crate::crypto_policy::engine(root)?,
            }
        } else {
            if closure
                .iter()
                .any(|name| crate::crypto_policy::admitted(name))
                && crate::crypto_policy::engine(root)? == crate::crypto_policy::Engine::Rustls
            {
                return Err(format!(
                    "{} may not inherit the external crypto closure",
                    krate.name
                ));
            }
            LockMembers::Roster {
                own: krate.name.clone(),
                allowed: closure,
            }
        };
        out.push((format!("{}/Cargo.lock", krate.name), members));
    }
    Ok(out)
}

pub(crate) fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        // builder/ → repo root.
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    /// The lock roster's own first entry, asserted rather than used to skip.
    fn require_sibling_locks(root: &Path) {
        let locks = gate_locks();
        let Some((first, _)) = locks.first() else {
            panic!("the lock roster is empty");
        };
        assert!(
            root.join(first).is_file(),
            "{first} absent at {} — the lock roster's own first entry",
            root.display()
        );
    }

    fn gate_roster() -> Vec<GateCrate> {
        discover_gate_crates(&repo_root()).expect("gate roster")
    }

    fn gate_locks() -> Vec<(String, LockMembers)> {
        dependency_free_locks(&repo_root()).expect("lock roster")
    }

    /// The declaration parser, over manifest TEXT so its cases are literals
    /// rather than a fixture tree.
    #[test]
    fn a_crate_declares_how_it_is_gated_and_a_typo_reds() {
        // Absent block: the defaults, which is what most crates want and what
        // makes adding a crate a zero-central-edit act.
        let bare = "[package]\nname = \"td-x\"\n\n[workspace]\n";
        let got = parse_gate_crate("td-x", bare).expect("defaults");
        assert!(!got.clippy_all_targets);
        assert!(got.trusted_test_root.is_none());
        assert_eq!(got.test_args, None);
        assert_eq!(got.gate_test_args, None);

        // All three keys, with the trailing comments these manifests write.
        // `test-args` and `gate-test-args` are read INDEPENDENTLY: they land on
        // different argument planes (after `--` and before it) and feed
        // distinct test invocations when the resulting arguments differ.
        let full = "[package.metadata.td-gate]\n\
                    clippy-all-targets = true # lints test targets too\n\
                    test-args = \"--include-ignored\" # the host preflight's tier\n\
                    gate-test-args = \"--bins\" # the additional suite\n";
        let got = parse_gate_crate("td-x", full).expect("declared");
        assert!(got.clippy_all_targets);
        assert_eq!(got.test_args.as_deref(), Some("--include-ignored"));
        assert_eq!(got.gate_test_args.as_deref(), Some("--bins"));

        // Either alone leaves the other at its default.
        let only_gate = "[package.metadata.td-gate]\ngate-test-args = \"--bins\"\n";
        let got = parse_gate_crate("td-x", only_gate).expect("declared");
        assert_eq!(got.gate_test_args.as_deref(), Some("--bins"));
        assert_eq!(got.test_args, None);
        let only_host = "[package.metadata.td-gate]\ntest-args = \"--include-ignored\"\n";
        let got = parse_gate_crate("td-x", only_host).expect("declared");
        assert_eq!(got.test_args.as_deref(), Some("--include-ignored"));
        assert_eq!(got.gate_test_args, None);

        // Every spelling cargo accepts for the SAME table is the same table
        // here. Each of these was a silent default before review found it.
        for ok in [
            "[package.metadata.td-gate] # how this crate is gated\nclippy-all-targets = true\n",
            "[ package.metadata.td-gate ]\nclippy-all-targets = true\n",
        ] {
            assert!(
                parse_gate_crate("td-x", ok)
                    .expect("accepted spelling")
                    .clippy_all_targets,
                "{ok:?} declares the flag and must be read"
            );
        }
        // A quoted segment names the same table to cargo, and used to be
        // folded here for that reason. Roster manifests now keep headers
        // bare so the dependency reader can be exact, so the spelling reds by
        // name rather than being read or silently dropped.
        assert!(
            parse_gate_crate(
                "td-x",
                "[package.metadata.\"td-gate\"]\nclippy-all-targets = true\n"
            )
            .is_err_and(|e| e.contains("bare")),
            "a quoted header is refused, not folded"
        );
        // …and every NEAR MISS reds rather than declaring nothing, including the
        // dotted and inline-table spellings this parser does not read.
        for miss in [
            "[package.metadata.td-gat]\nclippy-all-targets = true\n",
            "[package.metadata.td-gate2]\nclippy-all-targets = true\n",
            "[package.metadata.td_gate]\nclippy-all-targets = true\n",
            "[package.metadata.TD-GATE]\nclippy-all-targets = true\n",
            "[package.metadata]\ntd-gate.clippy-all-targets = true\n",
            "[package.metadata]\ntd-gate = { clippy-all-targets = true }\n",
        ] {
            assert!(parse_gate_crate("td-x", miss).is_err(), "{miss:?} must red");
        }
        // The dotted and inline-table spellings are folded the same way the
        // header is — case, `_`, and quoting anywhere in the key.
        for miss in [
            "[package.metadata]\ntd_gate = { clippy-all-targets = true }\n",
            "[package.metadata]\ntd_gate.clippy-all-targets = true\n",
            "[package.metadata]\nTD-GATE = { clippy-all-targets = true }\n",
            "[package.metadata]\n\"td-gate\".clippy-all-targets = true\n",
            // TOML ignores whitespace around a dotted key's parts, and the
            // header path folds it, so this path must too.
            "[package.metadata]\ntd-gate . clippy-all-targets = true\n",
            "[[package.metadata.td-gate]]\nclippy-all-targets = true\n",
        ] {
            assert!(parse_gate_crate("td-x", miss).is_err(), "{miss:?} must red");
        }

        // An unrelated table under `[package.metadata]` is still nobody's
        // business but its owner's.
        let docs = "[package.metadata.docs.rs]\nall-features = true\n";
        assert!(parse_gate_crate("td-x", docs).is_ok(), "{docs:?}");

        // A declared value reaches a `sh -c` string, so a shell metacharacter
        // is refused rather than quoted.
        for evil in [
            "[package.metadata.td-gate]\ntest-args = \"--x; rm -rf /\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--x $(id)\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--x `id`\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--x && id\"\n",
        ] {
            assert!(parse_gate_crate("td-x", evil).is_err(), "{evil:?} must red");
        }
        // …and so is a cargo config or unstable flag, which would reach past
        // the lock guard from inside a gate command (the subagent's channel).
        for reach in [
            "[package.metadata.td-gate]\ntest-args = \"--config some/file.toml\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--config=paths.x\"\n",
            "[package.metadata.td-gate]\ngate-test-args = \"--bins -Zconfig-include\"\n",
            "[package.metadata.td-gate]\ngate-test-args = \"-Z unstable-options\"\n",
        ] {
            assert!(
                parse_gate_crate("td-x", reach).is_err_and(|e| e.contains("--config")),
                "{reach:?} must red"
            );
        }

        // A trailing comment on the HEADER does not hide the block…
        let commented = "[package.metadata.td-gate] # how this crate is gated\n\
                         clippy-all-targets = true\n";
        assert!(
            parse_gate_crate("td-x", commented)
                .expect("commented")
                .clippy_all_targets
        );
        // …a bool tolerates the comment a string already did, space or not…
        let tight = "[package.metadata.td-gate]\nclippy-all-targets = true#no space\n";
        assert!(
            parse_gate_crate("td-x", tight)
                .expect("tight")
                .clippy_all_targets
        );
        // …and a NEAR-MISS header reds rather than declaring nothing, which is
        // the one way the per-key strictness below could be talked out of.
        for miss in [
            "[package.metadata.td-gat]\nclippy-all-targets = true\n",
            "[package.metadata.td-gate2]\nclippy-all-targets = true\n",
        ] {
            assert!(parse_gate_crate("td-x", miss).is_err(), "{miss:?} must red");
        }

        // A later section ENDS the block, so a key below it is not ours…
        let after = "[package.metadata.td-gate]\nclippy-all-targets = true\n\
                     [profile.release]\nclippy-all-targets = false\n";
        assert!(
            parse_gate_crate("td-x", after)
                .expect("scoped")
                .clippy_all_targets
        );
        // …and neither is a different metadata table.
        let other = "[package.metadata.docs.rs]\nclippy-all-targets = true\n";
        assert!(
            !parse_gate_crate("td-x", other)
                .expect("other")
                .clippy_all_targets
        );

        // Every malformed shape REDS rather than reading as a default. A typo
        // that parsed as "no flag" would silently drop lint coverage, which is
        // the failure the whole roster exists to stop.
        for bad in [
            "[package.metadata.td-gate]\nclipy-all-targets = true\n",
            "[package.metadata.td-gate]\nclippy-all-targets = yes\n",
            "[package.metadata.td-gate]\nclippy-all-targets\n",
            "[package.metadata.td-gate]\ntest-args = --include-ignored\n",
            "[package.metadata.td-gate]\ntest-args = \"\"\n",
            "[package.metadata.td-gate]\ntest-args = \"unterminated\n",
        ] {
            assert!(parse_gate_crate("td-x", bad).is_err(), "{bad:?} must red");
        }
    }

    /// Discovery is over the TREE, so a crate joins the gate by existing — and
    /// a `td-*` directory that is not a crate does not join it by name alone.
    #[test]
    fn a_new_crate_joins_the_roster_by_existing() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-discover").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("td-new")).unwrap();
        std::fs::write(
            root.join("td-new/Cargo.toml"),
            "[package]\nname = \"td-new\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("td-loud")).unwrap();
        std::fs::write(
            root.join("td-loud/Cargo.toml"),
            "[package]\n[package.metadata.td-gate]\nclippy-all-targets = true\n",
        )
        .unwrap();
        // A `td-*` directory that is NOT a crate, and a crate that is not `td-*`
        // — `net` is the external-dependency tier and must never be gated here.
        std::fs::create_dir_all(root.join("td-notacrate")).unwrap();
        std::fs::create_dir_all(root.join("net")).unwrap();
        std::fs::write(
            root.join("net/Cargo.toml"),
            "[package]\nname = \"td-net\"\n",
        )
        .unwrap();

        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        let got = got.expect("discovery");
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["td-loud", "td-new"], "alphabetical, crates only");
        assert!(got
            .iter()
            .any(|c| c.name == "td-loud" && c.clippy_all_targets));
        assert!(got
            .iter()
            .any(|c| c.name == "td-new" && !c.clippy_all_targets));
    }

    /// A `td-`-prefixed thing that is NOT a crate leaves the roster alone.
    ///
    /// Discovery judges a name only after it knows the entry is a directory
    /// holding a manifest. Asking in the other order made a stray `td-notes.txt`
    /// — or a `td-sh.orig` backup — an error that reds every check on the
    /// branch, which is a new failure mode rather than a guard. Found in the
    /// confirmation pass.
    #[test]
    fn a_stray_td_entry_does_not_red_the_roster() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-stray").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("td-real")).unwrap();
        std::fs::write(root.join("td-real/Cargo.toml"), "[package]\n").unwrap();
        // A scratch FILE, and a backup DIRECTORY with no manifest in it. Both
        // carry a `.` that a crate directory may not, and neither is a crate.
        std::fs::write(root.join("td-notes.txt"), "scratch\n").unwrap();
        std::fs::create_dir_all(root.join("td-sh.orig")).unwrap();

        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        let got = got.expect("a stray td- entry must not red the roster");
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["td-real"]);
    }

    /// …but a crate-SHAPED directory under a name no command can spell is
    /// refused rather than gated: the alternative is running cargo against a
    /// backup copy of a crate.
    #[test]
    fn a_crate_under_an_unusable_name_is_refused() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-badname").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("td-real")).unwrap();
        std::fs::write(root.join("td-real/Cargo.toml"), "[package]\n").unwrap();
        std::fs::create_dir_all(root.join("td-sh.orig")).unwrap();
        std::fs::write(root.join("td-sh.orig/Cargo.toml"), "[package]\n").unwrap();

        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        assert!(
            got.is_err(),
            "a crate-shaped `td-sh.orig` must red: {got:?}"
        );
    }

    /// An EMPTY discovery is refused rather than returned: the preflight's loop
    /// over nothing exits 0 having compiled nothing at all.
    #[test]
    fn an_empty_gate_roster_is_an_error() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-empty").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        assert!(got.is_err(), "an empty roster must red: {got:?}");
    }

    /// A tree with every place a manifest may stand, and no `.git`.
    fn tree_of_manifests(root: &Path) {
        for (file, text) in [
            ("Cargo.toml", "[workspace]\nmembers = [\"builder\"]\n"),
            ("Cargo.lock", ""),
            ("builder/Cargo.toml", ""),
            ("net/Cargo.toml", ""),
            ("net/Cargo.lock", ""),
            ("recipes/locks/fd/Cargo.lock", ""),
            ("td-a/Cargo.toml", "[package]\nname = \"td-a\"\n"),
            ("td-a/Cargo.lock", ""),
        ] {
            put(root, file, text);
        }
    }

    fn put(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_crate_where_no_rule_reads_it_is_refused() {
        let temp = crate::test_temp::TempDir::new("td-stray-crate").unwrap();
        let root = temp.path();
        tree_of_manifests(root);
        // What a build leaves behind is not the source.
        put(root, "target/package/x/Cargo.toml", "");
        put(root, "td-a/target/x/Cargo.lock", "");
        put(root, ".td-build-cache/crate-vendor/x/Cargo.toml", "");
        dependency_free_locks(root).unwrap();
        for stray in [
            "outside/Cargo.toml",
            "outside/Cargo.lock",
            "td-a/vendor/x/Cargo.toml",
            "td-a/tests/fixture/Cargo.lock",
            "net/x/Cargo.toml",
            "builder/Cargo.lock",
            "recipes/locks/Cargo.lock",
            "recipes/locks/fd/Cargo.toml",
            "recipes/locks/fd/x/Cargo.lock",
            // No crate: a lock alone puts nothing on the roster.
            "td-b/Cargo.lock",
        ] {
            put(root, stray, "");
            let e = dependency_free_locks(root).expect_err(stray);
            assert!(e.starts_with(&format!("{stray}: no rule")), "{e}");
            std::fs::remove_file(root.join(stray)).unwrap();
        }
        dependency_free_locks(root).unwrap();
    }

    /// With git, what it tracks is the source: a build's output is not, and
    /// a tracked manifest is, also below a name that a walk passes over.
    #[test]
    fn a_tracked_manifest_is_judged_wherever_it_is() {
        let temp = crate::test_temp::TempDir::new("td-stray-tracked").unwrap();
        let root = temp.path();
        tree_of_manifests(root);
        let git = |args: &[&str]| {
            let done = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .status();
            assert!(done.unwrap().success(), "{args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        for stray in [
            "outside/Cargo.toml",
            "td-a/target/x/Cargo.lock",
            ".x/Cargo.toml",
        ] {
            put(root, stray, "");
            dependency_free_locks(root).unwrap();
            git(&["add", "-f", stray]);
            let e = dependency_free_locks(root).expect_err(stray);
            assert!(e.starts_with(&format!("{stray}: no rule")), "{e}");
            git(&["rm", "-q", "--cached", stray]);
        }
        // An index git cannot read is an error, not a tree without strays.
        std::fs::write(root.join(".git/index"), "broken").unwrap();
        assert!(dependency_free_locks(root).is_err());
    }

    /// The workspace lock's expected package count follows the members list
    /// rather than being a number written twice, and it must agree with the
    /// lock actually committed.
    #[test]
    fn the_workspace_lock_count_follows_the_members_list() {
        let root = repo_root();
        let members = workspace_member_count(&root).expect("members");
        let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock");
        let packages = lock.lines().filter(|l| l.trim() == "[[package]]").count();
        assert_eq!(
            members, packages,
            "the members list and the committed workspace lock disagree"
        );

        let _bad_cleanup = crate::test_temp::TempDir::new("td-gate-members").unwrap();
        let bad = _bad_cleanup.join("fixture");
        std::fs::remove_dir_all(&bad).ok();
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\n").unwrap();
        let got = workspace_member_count(&bad);
        std::fs::remove_dir_all(&bad).ok();
        assert!(got.is_err(), "a manifest with no members must red: {got:?}");
    }

    #[test]
    fn other_roster_consumers_cannot_inherit_crypto() {
        let source = repo_root();
        if !source.join("td-crypto/Cargo.toml").exists() {
            return;
        }
        let _temp_cleanup = crate::test_temp::TempDir::new("td-crypto-consumers").unwrap();
        let temp = _temp_cleanup.join("fixture");
        std::fs::create_dir(&temp).unwrap();
        std::fs::create_dir(temp.join(".cargo")).unwrap();
        std::fs::copy(
            source.join(".cargo/config.toml"),
            temp.join(".cargo/config.toml"),
        )
        .unwrap();
        std::fs::write(
            temp.join("Cargo.toml"),
            "[workspace]\nmembers = [\"builder\"]\n",
        )
        .unwrap();
        // The admitted sources and every sibling their manifests name, dev
        // ones included (td-primitives' td-source-scan), which the roster
        // check requires to exist though no admitted crate's selected graph
        // contains them.
        let mut pending: Vec<String> = crate::crypto_policy::LOCAL_SOURCES
            .iter()
            .map(|name| name.to_string())
            .collect();
        let mut copied: Vec<String> = Vec::new();
        while let Some(name) = pending.pop() {
            if copied.contains(&name) {
                continue;
            }
            let manifest = std::fs::read_to_string(source.join(&name).join("Cargo.toml")).unwrap();
            let (deps, dev) = manifest_path_dependencies(&name, &manifest).unwrap();
            pending.extend(deps.into_iter().chain(dev));
            std::fs::create_dir(temp.join(&name)).unwrap();
            std::fs::write(temp.join(&name).join("Cargo.toml"), manifest).unwrap();
            copied.push(name);
        }
        assert!(copied.iter().any(|name| name == "td-source-scan"));
        assert!(dependency_free_locks(&temp).is_ok());
        for (name, dep) in crate::crypto_policy::ADMITTED
            .iter()
            .map(|dep| ("td-reader", *dep))
            .chain([("td-indirect", "td-reader")])
        {
            std::fs::create_dir_all(temp.join(name)).unwrap();
            std::fs::write(temp.join(name).join("Cargo.toml"), format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{dep} = {{ path = \"../{dep}\" }}\n"
            )).unwrap();
            assert!(dependency_free_locks(&temp).is_err_and(|e| e.contains("crypto")));
        }
    }

    #[test]
    fn only_the_named_crates_may_depend_on_td_fido() {
        for krate in FIDO_DEPENDENTS {
            assert_eq!(refuse_fido_dependent(krate, "td-fido"), Ok(()));
        }
        assert!(refuse_fido_dependent("td-pass", "td-secret").is_ok());
        for krate in ["td-pass", "td-portal", "td-firstboot", "td-fidox"] {
            assert!(refuse_fido_dependent(krate, "td-fido")
                .is_err_and(|e| e.contains("td-fido/DESIGN.md")));
        }
        // The tree as committed passes.
        let root = repo_root();
        let roster = discover_gate_crates(&root).expect("the tree's gate roster");
        assert!(roster.iter().any(|krate| krate.name == "td-fido"));
        for krate in &roster {
            for dep in &krate.path_dependencies {
                assert_eq!(refuse_fido_dependent(&krate.name, dep), Ok(()));
            }
        }
    }

    /// Reject both forms of undeclared dependency.
    #[test]
    fn the_dependency_free_guard_reds_on_a_crate_and_on_a_source_line() {
        let lock = "td-review/Cargo.lock";
        let own = |allowed: &[&str]| LockMembers::Roster {
            own: "td-review".to_string(),
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
        };
        assert!(dependency_free(lock, "[[package]]\nname = \"td-review\"\n", &own(&[])).is_ok());
        let two = dependency_free(
            lock,
            "[[package]]\nname = \"td-review\"\n\n[[package]]\nname = \"ureq\"\n",
            &own(&["td-vm"]),
        );
        assert!(
            two.is_err_and(|e| e.contains("lists package `ureq`")),
            "a second crate must red"
        );
        // A path dependency on another roster crate is the one shape admitted
        // beyond the crate's own package, and only while that crate is on the
        // roster: the same text reds against a roster that lacks it.
        let sibling = "[[package]]\nname = \"td-review\"\nversion = \"0.1.0\"\n\
                       dependencies = [\n \"td-vm\",\n]\n\n\
                       [[package]]\nname = \"td-vm\"\nversion = \"0.1.0\"\n";
        assert!(dependency_free(lock, sibling, &own(&["td-vm"])).is_ok());
        assert!(dependency_free(lock, sibling, &own(&[])).is_err_and(|e| e.contains("`td-vm`")));
        // The engine workspace's members are shared SOURCE to a target crate,
        // never a package in its lock.
        let engine = "[[package]]\nname = \"td-engine\"\n\n[[package]]\nname = \"td-review\"\n";
        assert!(dependency_free(lock, engine, &own(&["td-vm"]))
            .is_err_and(|e| e.contains("`td-engine`")));
        let sourced = dependency_free(
            lock,
            "[[package]]\nname = \"ureq\"\nsource = \"registry+https://example.invalid\"\n",
            &own(&[]),
        );
        assert!(
            sourced.is_err_and(|e| e.contains("external `source = `")),
            "a registry crate must red on its source line, before any name check"
        );
        assert!(
            dependency_free(lock, "", &own(&[])).is_err(),
            "an empty lock is not a pass"
        );
        assert!(
            dependency_free(lock, "[[package]]\nname = \"td-vm\"\n", &own(&["td-vm"]))
                .is_err_and(|e| e.contains("its own package")),
            "a lock that omits the crate itself is not that crate's lock"
        );
        assert!(
            dependency_free(lock, "[[package]]\nversion = \"0.1.0\"\n", &own(&[])).is_err(),
            "a nameless package is malformed, not absent"
        );
        assert!(
            dependency_free(lock, "[[package]]\nname = \"\"\n", &LockMembers::Count(1))
                .is_err_and(|e| e.contains("not a quoted package name")),
            "an empty name is not a package"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-vm\"\n\"sou\\u0072ce\" = \"registry+https://x\"\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("escape")),
            "an escaped key is refused unread"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\n",
                &own(&["td-vm"])
            )
            .is_err_and(|e| e.contains("does not list `td-vm`")),
            "a lock missing a declared sibling is stale, not a pass"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\n[[package]]\nname = \"td-review\"\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("twice")),
            "a name listed twice is malformed"
        );
        // Spellings cargo accepts but never writes read the same as cargo's
        // own, rather than as silence.
        assert!(dependency_free(
            lock,
            "[[ package ]] # note\nname='td-review' # note\n",
            &own(&[])
        )
        .is_ok());
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\nsource='registry+x'\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("external `source = `")),
            "a literal-string source line is a source line"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\n\"source\" = \"registry+x\"\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("external `source = `")),
            "a quoted source key is a source key"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\nname = \"td-vm\"\n",
                &own(&["td-vm"])
            )
            .is_err_and(|e| e.contains("two names")),
            "a second name in one block is malformed, not a second package"
        );
        for table in ["[metadata]\n", "[[patch.unused]]\nname = \"td-vm\"\n"] {
            let text = format!("[[package]]\nname = \"td-review\"\n\n{table}");
            assert!(
                dependency_free(lock, &text, &own(&[])).is_err_and(|e| e.contains("table")),
                "a dependency-free lock has no `{table}`"
            );
        }
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\" trailing\n",
                &own(&[])
            )
            .is_err(),
            "a name line with trailing text is refused, not truncated"
        );
        // The workspace root carries three path members, and a fourth is the
        // shape that must red there.
        let three =
            "[[package]]\nname = \"a\"\n[[package]]\nname = \"b\"\n[[package]]\nname = \"c\"\n";
        assert!(dependency_free("Cargo.lock", three, &LockMembers::Count(3)).is_ok());
        assert!(dependency_free("Cargo.lock", three, &LockMembers::Count(1)).is_err());

        // Every roster entry against the real guard, including the read. This
        // is the enforcement of AGENTS.md's dependency-free rule over every td
        // crate's committed lock, and it shared the stranded marker above — so
        // its `cargo test` copy was skipping for the same six weeks.
        let root = repo_root();
        require_sibling_locks(&root);
        let roster: Vec<String> = gate_roster().into_iter().map(|k| k.name).collect();
        for (lock, members) in gate_locks() {
            assert!(
                assert_dependency_free(&root, &lock, &members).is_ok(),
                "the committed {lock} must pass its own guard"
            );
            // The derived expectation names only roster crates: never a
            // workspace member, td-net, or a name outside the tree.
            if let LockMembers::Roster { own, allowed } = &members {
                assert_eq!(lock, format!("{own}/Cargo.lock"));
                assert!(roster.contains(own), "{own} is off the roster");
                for dep in allowed {
                    assert!(roster.contains(dep), "{lock} expects off-roster `{dep}`");
                    assert!(
                        !matches!(
                            dep.as_str(),
                            "td-engine" | "td-net" | "td-builder" | "td-recipe"
                        ),
                        "{lock} expects the engine or net tier as a package"
                    );
                }
            }
        }
        assert!(
            assert_dependency_free(&root, "td-review/nope.lock", &own(&[])).is_err(),
            "an unreadable lock reds rather than passing"
        );
    }

    /// td-mta's PostgreSQL client is td-postgres, a sibling: it declares
    /// no external dependency, and none of td-crypto's is admitted to it.
    #[test]
    fn mail_declares_only_sibling_dependencies() {
        let admitted = include_str!("../../td-mta/Cargo.toml");
        let (paths, dev_paths) = manifest_path_dependencies("td-mta", admitted).unwrap();
        assert!(paths.iter().all(|name| name.starts_with("td-")));
        assert_eq!(dev_paths, ["td-calendar"]);
        for expected in [
            "td-db-client",
            "td-db-types",
            "td-mta-schema",
            "td-postgres",
        ] {
            assert!(paths.iter().any(|name| name == expected));
        }
        for line in [
            "tokio-postgres = { version = \"=0.7.18\", default-features = false }",
            crate::crypto_policy::DEPENDENCIES[0],
        ] {
            let manifest =
                admitted.replace("[dependencies]\n", &format!("[dependencies]\n{line}\n"));
            assert_ne!(manifest, admitted);
            assert!(manifest_path_dependencies("td-mta", &manifest).is_err());
        }
    }

    /// td-crypto's backend is td-primitives behind td-tls-provider, both
    /// normal edges; it names no test-only sibling.
    #[test]
    fn crypto_names_its_backend_as_normal_dependencies() {
        let admitted = include_str!("../../td-crypto/Cargo.toml");
        let (paths, dev_paths) = manifest_path_dependencies("td-crypto", admitted).unwrap();
        assert_eq!(paths, ["td-primitives", "td-tls-provider"]);
        assert!(dev_paths.is_empty(), "{dev_paths:?}");
    }

    #[test]
    fn tls_provider_rustls_is_its_own_private_production_pin() {
        let admitted = include_str!("../../td-tls-provider/Cargo.toml");
        let (paths, dev_paths) = manifest_path_dependencies("td-tls-provider", admitted).unwrap();
        assert_eq!(paths, ["td-primitives"]);
        assert!(dev_paths.is_empty());
        for line in crate::crypto_policy::TLS_PROVIDER_DEPENDENCIES {
            assert!(admitted.lines().any(|candidate| candidate == *line));
            // Only this case reaches the grammar: the line is no sibling path
            // for any other crate. The two below change td-tls-provider's
            // manifest, which its hash pin refuses before any line is read.
            let manifest = format!("[package]\nname = \"td-aa\"\n[dependencies]\n{line}\n");
            assert!(manifest_path_dependencies("td-aa", &manifest).is_err());
            let dev = format!(
                "{}\n[dev-dependencies]\n{line}\n",
                admitted.replace(line, "")
            );
            assert!(manifest_path_dependencies("td-tls-provider", &dev).is_err());
            let changed = admitted.replace(line, &line.replace("\"custom-provider\", ", ""));
            assert!(manifest_path_dependencies("td-tls-provider", &changed).is_err());
        }
    }

    /// The manifest grammar admits exactly one spelling of a sibling path
    /// dependency. Every other shape a dependency table can take is refused
    /// with a reason, because a lock cannot distinguish an outside copy under
    /// a roster name from the roster crate itself.
    #[test]
    fn a_manifest_admits_only_the_sibling_path_spelling() {
        let deps = |text: &str| manifest_path_dependencies("td-aa", text);
        assert_eq!(
            deps("[package]\nname = \"td-aa\"\n\n[workspace]\n").unwrap(),
            (Vec::<String>::new(), Vec::<String>::new())
        );
        assert_eq!(
            deps("[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[dev-dependencies]\ntd-cc = { path = \"../td-cc\" } # note\n").unwrap(),
            (vec!["td-bb".to_string()], vec!["td-cc".to_string()])
        );
        assert!(
            deps("[[dependencies]]\ntd-bb = { path = \"../td-bb\" }\n")
                .is_err_and(|e| e.contains("`[[dependencies]]`")),
            "an array-of-tables header is named as one"
        );
        // A crate's `parse_gate_crate` carries both lists; nothing else fills them.
        let parsed = parse_gate_crate("td-aa", "[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[dev-dependencies]\ntd-cc = { path = \"../td-cc\" }\n\n[workspace]\n").unwrap();
        assert_eq!(parsed.path_dependencies, ["td-bb"]);
        assert_eq!(parsed.path_dev_dependencies, ["td-cc"]);
        // Test support is admitted as a dev-dependency and refused as a
        // dependency, where it would link into a shipped binary.
        let harness = "td-test-compositor = { path = \"../td-test-compositor\" }\n";
        assert!(parse_gate_crate("td-aa", &format!("[dev-dependencies]\n{harness}")).is_ok());
        assert!(
            parse_gate_crate("td-aa", &format!("[dependencies]\n{harness}"))
                .is_err_and(|e| e.contains("[dev-dependencies] only"))
        );
        for (bad, why) in [
            ("[dependencies]\ntd-bb = { path = \"../vendor/td-bb\" }\n", "an outside copy under a roster name"),
            ("[dependencies]\ntd-bb = { path = \"../td-bb\", features = [\"x\"] }\n", "a feature list"),
            ("[dependencies]\ntd-bb = \"0.1\"\n", "a registry version"),
            ("[dependencies]\ntd-bb = { git = \"https://example.invalid\" }\n", "a git source"),
            ("[dependencies]\nbb = { package = \"td-bb\", path = \"../td-bb\" }\n", "a rename"),
            ("[dependencies]\ntd-aa = { path = \"../td-aa\" }\n", "a self dependency"),
            ("[dependencies]\ntd-bb = { path = \"../td-bb\" }\ntd-bb = { path = \"../td-bb\" }\n", "a duplicate"),
            ("[dependencies.td-bb]\npath = \"../td-bb\"\n", "the multi-line table form"),
            ("[build-dependencies]\ntd-bb = { path = \"../td-bb\" }\n", "a build dependency"),
            ("[target.'cfg(unix)'.dependencies]\ntd-bb = { path = \"../td-bb\" }\n", "a target-specific table"),
            ("[workspace.dependencies]\ntd-bb = { path = \"../td-bb\" }\n", "a workspace dependency table"),
            ("[\"dependencies\"]\ntd-bb = { path = \"../td-bb\" }\n", "a quoted header"),
            ("[\" dependencies \"]\ntd-bb = { path = \"../td-bb\" }\n", "a quoted header naming another table"),
            ("dependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n[package]\nname = \"td-aa\"\n", "a top-level inline dependency table"),
            ("dependencies.td-bb = { path = \"../vendor/td-bb\" }\n[package]\nname = \"td-aa\"\n", "a top-level dotted dependency key"),
            // Codex's decoy: the outside copy at top level, a roster-named
            // table under a quoted header the folded reading would admit.
            ("dependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n[package]\nname = \"td-aa\"\n[workspace]\n[\" dependencies \"]\ntd-bb = { path = \"../td-bb\" }\n", "a decoy table beside a top-level outside copy"),
            ("[package]\ndescription = \"\"\"\n[dependencies]\n\"\"\"\n", "a multi-line string a line reader cannot see through"),
            // Codex's second decoy: the real edge under a target table, as an
            // inline key this reader would never enter.
            ("[package]\nname = \"td-aa\"\n[target.'cfg(unix)']\ndependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n", "an inline dependency table under a target table"),
            ("[package]\nname = \"td-aa\"\n[target.x86_64-unknown-linux-gnu]\n", "a bare target table"),
            ("[package]\nname = \"td-aa\"\n[target.\"cfg(unix) # x\"]\ndependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n", "a target header hiding behind a comment mark"),
            ("[package]\nname = \"td-aa\"\n[\"dep\\u0065ndencies\"]\ntd-bb = { path = \"../vendor/td-bb\" }\n", "an escaped header spelling the admitted table"),
            ("[package]\nname = \"td-aa\"\n[patch.crates-io]\ntd-bb = { path = \"../vendor/td-bb\" }\n", "a patch table"),
            ("[package]\nname = \"td-aa\"\n[replace]\n\"td-bb:0.1.0\" = { path = \"../vendor/td-bb\" }\n", "a replace table"),
            ("[package]\nname = \"td-aa\"\n[workspace]\ndependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n", "a dependency key under another table"),
            ("[package]\nname = \"td-aa\"\n[workspace]\n\"dependencies\".td-bb = { path = \"../vendor/td-bb\" }\n", "a quoted dotted dependency key under another table"),
            ("[package]\nname = \"td-aa\"\nkeywords = [\n  [1, 2],\n]\n", "a continued array element the gate-table reader refuses too"),
        ] {
            assert!(deps(bad).is_err(), "{why} must red: {bad:?}");
        }
        // The same admitted table with a comment beside its header is fine,
        // whatever the comment quotes; so is a feature or continued value
        // that merely mentions dependencies under another table.
        assert_eq!(
            deps("[package] # don't edit the \"name\"\nname = \"td-aa\"\n[dependencies] # the crate's siblings\ntd-bb = { path = \"../td-bb\" }\n").unwrap(),
            (vec!["td-bb".to_string()], Vec::new())
        );
        assert_eq!(
            deps("[package]\nname = \"td-aa\"\n[features]\nno-dependencies = []\nall = [\n  \"no-dependencies\",\n]\n").unwrap(),
            (Vec::new(), Vec::new())
        );
        // The closure a lock must list follows declared edges transitively,
        // a crate's own dev-dependencies included and a dependency's own
        // dev-dependencies excluded, as cargo resolves them.
        let krate = |name: &str, deps: &[&str], dev: &[&str]| GateCrate {
            trusted_test_root: None,
            native_compositor_tests: false,
            native_fixture_feature: None,
            name: name.to_string(),
            path_dependencies: deps.iter().map(|d| d.to_string()).collect(),
            path_dev_dependencies: dev.iter().map(|d| d.to_string()).collect(),
            clippy_all_targets: false,
            test_args: None,
            gate_test_args: None,
        };
        let roster = [
            krate("td-aa", &["td-bb"], &["td-ee"]),
            krate("td-bb", &["td-cc"], &["td-dd"]),
            krate("td-cc", &[], &[]),
            krate("td-dd", &[], &[]),
            krate("td-ee", &[], &[]),
        ];
        assert_eq!(
            roster_closure(&roster, "td-aa"),
            ["td-bb", "td-cc", "td-ee"]
        );
        assert_eq!(roster_closure(&roster, "td-bb"), ["td-cc", "td-dd"]);
        assert!(roster_closure(&roster, "td-cc").is_empty());
    }

    /// Codex's review case, end to end over a fixture tree: a manifest that
    /// points a roster name at an outside copy is refused by the roster itself,
    /// before any lock is read, and a declared sibling's lock is held to the
    /// closure.
    #[test]
    fn an_outside_copy_under_a_roster_name_is_refused_by_the_roster() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-siblings").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        let write = |rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        };
        write("Cargo.toml", "[workspace]\nmembers = [\"engine\"]\n");
        write("Cargo.lock", "[[package]]\nname = \"td-engine\"\n");
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[workspace]\n");
        write("td-aa/Cargo.lock", "[[package]]\nname = \"td-aa\"\ndependencies = [\n \"td-bb\",\n]\n\n[[package]]\nname = \"td-bb\"\n");
        write(
            "td-bb/Cargo.toml",
            "[package]\nname = \"td-bb\"\n\n[workspace]\n",
        );
        write("td-bb/Cargo.lock", "[[package]]\nname = \"td-bb\"\n");
        let locks = dependency_free_locks(&root).expect("a sibling dependency is admitted");
        for (lock, members) in &locks {
            assert!(
                assert_dependency_free(&root, lock, members).is_ok(),
                "{lock}"
            );
        }
        assert!(locks.iter().any(|(lock, members)| {
            lock == "td-aa/Cargo.lock"
                && *members
                    == LockMembers::Roster {
                        own: "td-aa".into(),
                        allowed: vec!["td-bb".into()],
                    }
        }));
        // The same lock text, from a manifest that reaches an outside copy.
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-bb = { path = \"../vendor/td-bb\" }\n\n[workspace]\n");
        assert!(dependency_free_locks(&root)
            .is_err_and(|e| e.contains("td-aa") && e.contains("../vendor/td-bb")));
        // A declared name that is not on the roster at all.
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-zz = { path = \"../td-zz\" }\n\n[workspace]\n");
        assert!(dependency_free_locks(&root).is_err_and(|e| e.contains("`td-zz`")));
        // Back to the admitted manifest: the two side channels that could
        // redirect an admitted name are refused before any lock is read.
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[workspace]\n");
        assert!(dependency_free_locks(&root).is_ok());
        write(
            ".cargo/config.toml",
            "[target.x86_64-unknown-linux-gnu]\nrunner = [\"x\"]\n",
        );
        assert!(
            dependency_free_locks(&root).is_ok(),
            "the runner config is not a redirect"
        );
        for redirect in [
            "paths = [\"../vendor/td-bb\"]\n",
            "\"paths\" = [\"../vendor/td-bb\"]\n",
            "[paths]\n",
            "[patch.crates-io]\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "[ patch.crates-io ] # spaced\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "[\"patch\".crates-io]\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "[[patch.unused]]\nname = \"td-bb\"\n",
            "[patch.\"crates#io\"]\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "patch.crates-io.td-bb = { path = \"../vendor/td-bb\" }\n",
            "[source.crates-io]\nreplace-with = \"vendored\"\n",
            "include = [\"overrides.toml\"]\n",
        ] {
            for name in [".cargo/config.toml", ".cargo/config"] {
                write(name, redirect);
                assert!(
                    dependency_free_locks(&root).is_err_and(|e| e.contains("redirects")),
                    "{name} {redirect:?} must red"
                );
                std::fs::remove_file(root.join(name)).unwrap();
            }
        }
        for config in [
            "[env.\"RUSTC_BOOTSTR\\u0041P\"]\nvalue = \"1\"\n",
            "env = { \"RUSTC_BOOTSTR\\u0041P\" = \"1\" }\n",
        ] {
            for file in [".cargo/config.toml", ".cargo/config"] {
                write(file, config);
                assert!(dependency_free_locks(&root).is_err(), "{config:?}");
                std::fs::remove_file(root.join(file)).unwrap();
            }
        }
        // Codex's escape: `"paths"` is `paths` once TOML decodes it.
        write(
            ".cargo/config.toml",
            "\"pa\\u0074hs\" = [\"../vendor/td-bb\"]\n",
        );
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("escape")),
            "an escaped key is refused unread"
        );
        write(
            ".cargo/config.toml",
            "[build]\nrustdocflags = \"\"\"\npaths\n\"\"\"\n",
        );
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("multi-line")),
            "a multi-line string is refused unread"
        );
        // A continued array element that happens to say `paths` is a value.
        write(
            ".cargo/config.toml",
            "[build]\nrustflags = [\n  \"paths\",\n  \"source\",\n]\n",
        );
        assert!(
            dependency_free_locks(&root).is_ok(),
            "array items are not keys"
        );
        std::fs::remove_file(root.join(".cargo/config.toml")).unwrap();
        write("td-aa/.cargo/config.toml", "[build]\n");
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("no .cargo directory")),
            "a crate-local cargo config is refused"
        );
        std::fs::remove_dir_all(root.join("td-aa/.cargo")).unwrap();
        assert!(dependency_free_locks(&root).is_ok());
        // A linked FILE is as stray as a plain one, and a dangling link is
        // nothing; only a linked directory could be rostered, and only under
        // a roster name — a link elsewhere at the root is not looked at.
        write("notes.txt", "");
        write("vendor/keep", "");
        std::os::unix::fs::symlink("notes.txt", root.join("td-notes.txt")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("td-missing")).unwrap();
        std::os::unix::fs::symlink("vendor", root.join("scratch")).unwrap();
        assert!(
            root.join("scratch").is_dir(),
            "the outside link resolves to a directory"
        );
        assert!(
            dependency_free_locks(&root).is_ok(),
            "linked files are skipped"
        );
        // A link whose target cannot be told apart is refused, not skipped.
        std::os::unix::fs::symlink("td-loop", root.join("td-loop")).unwrap();
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("could not be inspected")),
            "a symlink loop is an error"
        );
        std::fs::remove_file(root.join("td-loop")).unwrap();
        write(
            "vendor/td-cc/Cargo.toml",
            "[package]\nname = \"td-cc\"\n\n[workspace]\n",
        );
        std::os::unix::fs::symlink("vendor/td-cc", root.join("td-cc")).unwrap();
        assert!(
            discover_gate_crates(&root).is_err_and(|e| e.contains("symlink")),
            "a linked td-* directory is refused, not rostered"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
