//! `/etc/td-svc.conf` — the unit table.
//!
//! Parsing collects diagnostics rather than aborting, exactly as td-init's
//! `parse_inittab` does: a machine that refuses to boot over one bad stanza
//! cannot be repaired from its own console. `td-svc check` is where a bad
//! table is meant to be fatal, and the image build runs it.

use std::time::Duration;
use td_alloc::{push_in, string_in, Alloc, Error};
use td_svc_model::values::Invalid;

pub use td_svc_model::backoff::{Kind, Restart};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    UnlessExists(String),
    Configuration(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    pub kind: Kind,
    pub argv: Vec<String>,
    /// A second daemon sharing a private stdin socket and one lifecycle.
    pub pair_argv: Option<Vec<String>>,
    /// Ordering only. A failed dependency does NOT skip these — see `requires`.
    pub after: Vec<String>,
    /// Strict dependency: a failure here skips this unit. Opt-in, and per
    /// DESIGN.md I5 never valid on a `tty=` unit.
    pub requires: Vec<String>,
    pub restart: Restart,
    /// The terminal this unit owns, if any.
    pub tty: Option<String>,
    /// Where this unit's output is captured, if anywhere.
    pub log: Option<String>,
    /// `console=yes`: copy captured lines to `/dev/console` as well. Only
    /// meaningful with `log=`, and refused without it.
    pub console: bool,
    pub timeout: Option<Duration>,
    pub ready: Vec<String>,
    pub ready_timeout: Duration,
    pub stop_timeout: Duration,
    /// Which cgroup this unit's processes are accounted in.
    pub cgroup: Cgroup,
    /// What a requested stop, restart or shutdown ends (DESIGN.md §4).
    pub stop: Stop,
    /// What this unit's own leaf bounds. Refused unless `cgroup=service`, so a
    /// limit is never written where the unit's processes will not be.
    pub limits: Limits,
    pub condition: Option<Condition>,
    /// The primary account can request another run of this daemon.
    pub activate_primary: bool,
}

use td_svc_model::values::{
    is_safe_component, name_syntax, parse_bool, parse_bytes, parse_count, parse_duration,
    parse_weight, DEFAULT_ONESHOT_TIMEOUT, DEFAULT_READY_TIMEOUT, MAX_LEAF_NAME,
};
pub use td_svc_model::values::{Cgroup, Limits, Stop, DEFAULT_STOP_TIMEOUT};
impl Unit {
    /// The path component this unit's leaf is named by, or `None` when it has
    /// no leaf of its own.
    ///
    /// The name is already `[A-Za-z0-9_-]` with no `.`, so
    /// what this returns is a single path component that cannot collide with a
    /// cgroup interface file. It is re-checked here anyway: this is the value
    /// that becomes a directory under `/sys/fs/cgroup`, and the check that
    /// matters is the one next to the use.
    pub fn cgroup_leaf_name(&self) -> Option<&str> {
        if self.cgroup != Cgroup::Service
            || !is_safe_component(&self.name)
            || self.name.contains('.')
            || self.name.len() > MAX_LEAF_NAME
        {
            return None;
        }
        Some(&self.name)
    }
}

impl Default for Unit {
    fn default() -> Self {
        Unit {
            name: String::new(),
            kind: Kind::Oneshot,
            argv: Vec::new(),
            pair_argv: None,
            after: Vec::new(),
            requires: Vec::new(),
            restart: Restart::Never,
            tty: None,
            log: None,
            console: false,
            timeout: None,
            ready: Vec::new(),
            ready_timeout: DEFAULT_READY_TIMEOUT,
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            cgroup: Cgroup::Service,
            stop: Stop::Group,
            limits: Limits::default(),
            condition: None,
            activate_primary: false,
        }
    }
}

impl Unit {
    /// A unit that provides a console is never skippable (DESIGN.md I5).
    pub fn is_console(&self) -> bool {
        self.tty.is_some()
    }
}

pub type Parsed = (Vec<Unit>, Vec<String>);

/// Syntax errors belong to the table. Failure to finish building it
/// (including any of its diagnostics) invalidates the entire read.
pub fn read(path: &str, admission: &Alloc) -> std::io::Result<Parsed> {
    let mut buf = Vec::new();
    let file = std::fs::File::open(path)?;
    let text = crate::control::read_text(file, &mut buf, admission)?;
    parse_in(text, admission).map_err(|_| std::io::ErrorKind::OutOfMemory.into())
}

#[derive(Debug)]
enum Rejected<'a> {
    Storage,
    Message(&'static str),
    Scalar(Invalid<'a>),
    Unknown(&'static str, &'a str, &'static str),
}

impl From<Error> for Rejected<'_> {
    fn from(_: Error) -> Self {
        Self::Storage
    }
}

impl From<&'static str> for Rejected<'_> {
    fn from(reason: &'static str) -> Self {
        Self::Message(reason)
    }
}

struct Problems<'a> {
    admission: &'a Alloc,
    messages: Vec<String>,
}

impl Problems<'_> {
    fn record(&mut self, args: std::fmt::Arguments<'_>) -> Result<(), Error> {
        let text = td_alloc::format_in(self.admission, args).map_err(|_| Error)?;
        push_in(self.admission, &mut self.messages, text)
    }

    fn rejected(&mut self, line: usize, reason: Rejected<'_>) -> Result<(), Error> {
        match reason {
            Rejected::Storage => Err(Error),
            Rejected::Message(why) => self.record(format_args!("line {line}: {why}")),
            Rejected::Scalar(why) => self.record(format_args!("line {line}: {why}")),
            Rejected::Unknown(what, value, valid) => {
                self.record(format_args!("line {line}: unknown {what} '{value}'{valid}"))
            }
        }
    }
}

/// Split a command into argv. Whitespace separates; single quotes, double
/// quotes and backslash group.
///
/// This mirrors td-init's `split_argv_marked` minus the per-word "a shell
/// would have left this alone" marking, which exists only for `init
/// --dry-run`'s divergence note and has no meaning here. It is a COPY, not a
/// reuse: when it was written the build model gave each standalone target
/// crate a 1-package lock, so there was no shared library to put it in. The
/// gate now admits a sibling roster crate by path (AGENTS.md 'Rust code');
/// folding the copy into one is its own reviewed change. Drift between the
/// two is a real hazard and is covered by a test that runs the same cases
/// through both spellings.
fn split_argv_in(text: &str, admission: &Alloc) -> Result<Vec<String>, Rejected<'static>> {
    let append = |word: &mut String, c: char| {
        td_alloc::push_str_in(admission, word, c.encode_utf8(&mut [0; 4]))
    };
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut chars = text.chars();
    loop {
        let rest = chars.as_str();
        let Some(c) = chars.next() else {
            break;
        };
        match c {
            ' ' | '\t' => {
                if started {
                    push_in(admission, &mut out, std::mem::take(&mut word))?;
                    started = false;
                }
            }
            '\'' => {
                started = true;
                let (quoted, tail) = chars
                    .as_str()
                    .split_once('\'')
                    .ok_or("unterminated single quote")?;
                td_alloc::push_str_in(admission, &mut word, quoted)?;
                chars = tail.chars();
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        // POSIX: inside double quotes a backslash escapes only
                        // these four; before anything else it stays literal.
                        Some('\\') => match chars.next() {
                            Some(e) if matches!(e, '"' | '\\' | '$' | '`') => append(&mut word, e)?,
                            Some(e) => {
                                append(&mut word, '\\')?;
                                append(&mut word, e)?;
                            }
                            None => return Err("trailing backslash".into()),
                        },
                        Some(q) => append(&mut word, q)?,
                        None => return Err("unterminated double quote".into()),
                    }
                }
            }
            '\\' => {
                started = true;
                match chars.next() {
                    Some(e) => append(&mut word, e)?,
                    None => return Err("trailing backslash".into()),
                }
            }
            _ => {
                started = true;
                // Copy a plain span at once. Its first delimiter is
                // ASCII, hence always a UTF-8 boundary.
                let end = rest
                    .bytes()
                    .position(|b| matches!(b, b' ' | b'\t' | b'\'' | b'"' | b'\\'))
                    .unwrap_or(rest.len());
                let (plain, tail) = rest.split_at_checked(end).ok_or("invalid command word")?;
                td_alloc::push_str_in(admission, &mut word, plain)?;
                chars = tail.chars();
            }
        }
    }
    if started {
        push_in(admission, &mut out, word)?;
    }
    Ok(out)
}

fn parse_list(value: &str, admission: &Alloc) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    for name in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        push_in(admission, &mut out, string_in(admission, name)?)?;
    }
    Ok(out)
}

/// Parse the table. Returns every unit it understood and every complaint it
/// has; the two are independent, and a caller that wants to be strict checks
/// the complaints rather than the unit count.
fn parse_in(text: &str, admission: &Alloc) -> Result<Parsed, Error> {
    let mut units: Vec<Unit> = Vec::new();
    let mut problems = Problems {
        admission,
        messages: Vec::new(),
    };
    let mut current: Option<Unit> = None;
    let mut stanza = Stanza::default();
    // Set when a [section] header was REJECTED. Its key lines are then swallowed
    // rather than each reported as "before any [unit]": one bad header used to
    // produce a complaint per line after it, burying the one that mattered.
    let mut orphaned = false;

    for (index, raw) in text.lines().enumerate() {
        let number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            // Close the previous stanza FIRST, whatever this line turns out to
            // be. A malformed header used to leave `current` open, so every
            // following key silently rewrote the unit above it — the complaint
            // was logged and the wrong unit ran anyway.
            if let Some(unit) = current.take() {
                finish(unit, stanza, &mut units, &mut problems)?;
            }
            stanza = Stanza::default();
            orphaned = true;
            let Some(name) = rest.strip_suffix(']') else {
                problems.record(format_args!("line {number}: unterminated [section]"))?;
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                problems.record(format_args!("line {number}: empty unit name"))?;
                continue;
            }
            if !name_syntax(name) {
                problems.record(format_args!(
                    "line {number}: unit name '{name}' must be [A-Za-z0-9_-]"
                ))?;
                continue;
            }
            // `.` is not in that class, and dropping it is what makes a unit
            // name safe as a cgroup directory. Every cgroup interface file is
            // spelled `<controller>.<attribute>` — `cgroup.procs`, `memory.max`
            // — and a child directory shares that namespace, so a unit named
            // for one collides with a file the kernel put there first and the
            // leaf silently cannot be made. `.` and `..` are the same rule
            // rather than a second one. A blocklist of controller prefixes
            // would rot as the kernel adds controllers; refusing the separator
            // cannot.
            // The character class above is what refuses `.`, `..` and every
            // `<controller>.<attribute>`; by here only the length can still
            // fire. `is_safe_component` is kept as the check that travels with
            // the path, so narrowing the class later cannot silently un-refuse
            // a traversal.
            if !is_safe_component(name) || name.len() > MAX_LEAF_NAME {
                problems.record(format_args!(
                    "line {number}: unit name '{name}' cannot name a cgroup \
                     directory, and a unit's leaf is named after it"
                ))?;
                continue;
            }
            // A leading `-` is refused HERE rather than left to the CLI, which
            // reads any argument starting with `-` as a flag. Such a unit would
            // run and then be impossible to name: no `status`, `start`, `stop`
            // or `restart` could ever address it.
            if name.starts_with('-') {
                problems.record(format_args!(
                    "line {number}: unit name '{name}' may not begin with '-'; the \
                     control client would read it as an option and the unit could \
                     never be named"
                ))?;
                continue;
            }
            if units.iter().any(|u| u.name == name) {
                problems.record(format_args!("line {number}: duplicate unit '{name}'"))?;
                continue;
            }
            orphaned = false;
            current = Some(Unit {
                name: string_in(admission, name)?,
                ..Unit::default()
            });
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            problems.record(format_args!("line {number}: expected key=value or [unit]"))?;
            // Fails the stanza, exactly as a rejected key does. A line the
            // parser cannot read is a line whose INTENT is unknown, and
            // admitting the unit without it silently drops that intent —
            // `requires firewall` (no `=`) would start the service with no
            // strict dependency at all, complaint logged and ignored.
            if current.is_some() {
                stanza.had_error = true;
            }
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        let Some(unit) = current.as_mut() else {
            if !orphaned {
                problems.record(format_args!("line {number}: '{key}' before any [unit]"))?;
            }
            continue;
        };
        if let Err(reason) = apply(unit, key, value, &mut stanza, admission) {
            problems.rejected(number, reason)?;
            // A rejected key fails the WHOLE stanza rather than leaving the unit
            // admitted with that key's default. The default is never harmless: a
            // refused `type=` ran the unit as the wrong kind, and a refused
            // `timeout=` leaves a oneshot able to hang forever.
            stanza.had_error = true;
        }
    }
    if let Some(unit) = current.take() {
        finish(unit, stanza, &mut units, &mut problems)?;
    }
    // Two units sharing one `log=` is the exact race §7 forbids for restarts,
    // reached across units instead: two sinks, two writer threads, two size
    // counters and two rotators on one file — both rename, and one reopens a
    // file the other has already moved. Refused where duplicate unit names
    // already are, because this needs the whole table to see.
    let mut index = 0;
    while let Some(unit) = units.get(index) {
        if let Some(path) = &unit.log {
            let prior = units
                .get(..index)
                .and_then(|earlier| earlier.iter().find(|u| u.log.as_ref() == Some(path)));
            if let Some(first) = prior {
                problems.record(format_args!(
                    "{}: log={path} is already used by '{}'; two writers on one \
                     file rotate it out from under each other",
                    unit.name, first.name
                ))?;
                units.remove(index);
                continue;
            }
        }
        index += 1;
    }
    Ok((units, problems.messages))
}

/// What a stanza's key lines established, carried to the checks that can only
/// run once it closes.
#[derive(Debug, Clone, Copy, Default)]
struct Stanza {
    saw_type: bool,
    saw_restart: bool,
    saw_stop: bool,
    had_error: bool,
}

fn apply<'a>(
    unit: &mut Unit,
    key: &'a str,
    value: &'a str,
    stanza: &mut Stanza,
    admission: &Alloc,
) -> Result<(), Rejected<'a>> {
    match key {
        "type" => {
            // Set only on success. Marking it seen first would admit a unit
            // whose `type=` was REJECTED, silently running it as the default
            // kind — a daemon started once and never restarted, or worse.
            unit.kind = match value {
                "oneshot" => Kind::Oneshot,
                "daemon" => Kind::Daemon,
                other => return Err(Rejected::Unknown("type", other, " (oneshot, daemon)")),
            };
            stanza.saw_type = true;
        }
        "exec" => unit.argv = split_argv_in(value, admission)?,
        "pair-exec" => {
            if unit.pair_argv.is_some() {
                return Err("duplicate pair-exec=".into());
            }
            let argv = split_argv_in(value, admission)?;
            crate::pair::validate_command(&argv)?;
            unit.pair_argv = Some(argv);
        }
        "ready" => unit.ready = split_argv_in(value, admission)?,
        "after" => unit.after = parse_list(value, admission)?,
        "requires" => unit.requires = parse_list(value, admission)?,
        "restart" => {
            unit.restart = match value {
                "always" => Restart::Always,
                "on-failure" => Restart::OnFailure,
                "never" => Restart::Never,
                other => {
                    return Err(Rejected::Unknown(
                        "restart",
                        other,
                        " (always, on-failure, never)",
                    ))
                }
            };
            stanza.saw_restart = true;
        }
        "tty" => {
            if value.is_empty() {
                // `/dev/` + "" is a directory; opening it fails at spawn time,
                // where the only symptom is a console that never appears.
                return Err("tty= needs a terminal".into());
            }
            unit.tty = Some(string_in(admission, value)?);
        }
        "log" => {
            // An absolute path, because the value names a file the supervisor
            // opens: a relative one would resolve against whatever directory
            // PID 1 happened to leave td-svc in.
            if !value.starts_with('/') || crate::logs::reserved_path(value) {
                return Err(
                    "log= needs an absolute path without '..' outside the supervisor log and its rotations"
                        .into(),
                );
            }
            unit.log = Some(string_in(admission, value)?);
        }
        "cgroup" => {
            unit.cgroup = match value {
                "service" => Cgroup::Service,
                "session" => Cgroup::Session,
                other => {
                    return Err(Rejected::Unknown("cgroup", other, " (service, session)"));
                }
            };
        }
        "stop" => {
            unit.stop = match value {
                "group" => Stop::Group,
                "leaf" => Stop::Leaf,
                other => return Err(Rejected::Unknown("stop", other, " (group, leaf)")),
            };
            stanza.saw_stop = true;
        }
        "memory-max" => {
            unit.limits.memory_max = Some(parse_bytes(value).map_err(Rejected::Scalar)?)
        }
        "pids-max" => unit.limits.pids_max = Some(parse_count(value).map_err(Rejected::Scalar)?),
        "cpu-weight" => {
            unit.limits.cpu_weight = Some(parse_weight(value).map_err(Rejected::Scalar)?)
        }
        "console" => unit.console = parse_bool(value).map_err(Rejected::Scalar)?,
        "timeout" => unit.timeout = Some(parse_duration(value).map_err(Rejected::Scalar)?),
        "ready-timeout" => unit.ready_timeout = parse_duration(value).map_err(Rejected::Scalar)?,
        "stop-timeout" => unit.stop_timeout = parse_duration(value).map_err(Rejected::Scalar)?,
        "unless-exists" | "condition-path" => {
            // Absolute for the reason `log=` is: td-svc's directory is PID 1's.
            if unit.condition.is_some() || !value.starts_with('/') || value.contains('\0') {
                return Err("use one absolute path for unless-exists= or condition-path=".into());
            }
            unit.condition = Some(if key == "unless-exists" {
                Condition::UnlessExists(string_in(admission, value)?)
            } else {
                if !value.split('/').skip(1).all(is_safe_component) {
                    return Err("condition-path= needs a canonical absolute file path".into());
                }
                Condition::Configuration(string_in(admission, value)?)
            });
        }
        "activate" => {
            if value != "primary" || unit.activate_primary {
                return Err("expected a single activate=primary".into());
            }
            unit.activate_primary = true;
        }
        other => return Err(Rejected::Unknown("key", other, "")),
    }
    Ok(())
}

/// Per-unit checks that need the whole stanza, run as it closes.
fn finish(
    unit: Unit,
    stanza: Stanza,
    units: &mut Vec<Unit>,
    problems: &mut Problems<'_>,
) -> Result<(), Error> {
    let name = &unit.name;
    let mut ok = !stanza.had_error;
    if !stanza.saw_type {
        problems.record(format_args!("{name}: no type= (oneshot or daemon)"))?;
        ok = false;
    }
    if unit.argv.is_empty() {
        problems.record(format_args!("{name}: no exec="))?;
        ok = false;
    }
    if unit.pair_argv.is_some() {
        if unit.kind != Kind::Daemon || unit.is_console() || unit.cgroup != Cgroup::Service {
            problems.record(format_args!(
                "{name}: pair-exec= requires type=daemon, cgroup=service, and no tty="
            ))?;
            ok = false;
        }
        if unit.ready.is_empty() {
            problems.record(format_args!(
                "{name}: pair-exec= needs a ready= probe of both daemons"
            ))?;
            ok = false;
        }
        if let Err(why) = crate::pair::validate_command(&unit.argv) {
            problems.record(format_args!("{name}: paired exec: {why}"))?;
            ok = false;
        }
    }
    // DESIGN.md §4. The leaf is what a leaf stop kills, so the unit needs one
    // of its own, and a console's login tree is not the unit's to end. A pair
    // already stops through its leaf whatever it declares, so any `stop=` on
    // one would be accepted and ignored.
    if unit.stop == Stop::Leaf && (unit.cgroup != Cgroup::Service || unit.is_console()) {
        problems.record(format_args!(
            "{name}: stop=leaf requires cgroup=service and no tty="
        ))?;
        ok = false;
    }
    if unit.pair_argv.is_some() && stanza.saw_stop {
        problems.record(format_args!(
            "{name}: stop= is refused on a pair-exec= unit, which already stops its leaf"
        ))?;
        ok = false;
    }
    // DESIGN.md I5. `requires` is what makes a unit skippable, and a console
    // that can be skipped is a machine that cannot be repaired from itself.
    if unit.is_console() && !unit.requires.is_empty() {
        problems.record(format_args!(
            "{name}: a console unit (tty=) may not declare requires= — the console is never skippable"
        ))?;
        ok = false;
    }
    let primary_command = matches!(unit.argv.as_slice(), [login, action, separator, program, ..]
        if login == "/bin/td-login" && action == "exec-primary" && separator == "--"
        && program.strip_prefix("/bin/").is_some_and(is_safe_component));
    let conflict = if unit.is_console() && unit.condition.is_some() {
        Some("a console unit (tty=) is never skippable")
    } else if unit.activate_primary
        && (!primary_command
            || unit.kind != Kind::Daemon
            || unit.cgroup != Cgroup::Session
            || unit.restart != Restart::OnFailure
            || unit.is_console()
            || matches!(unit.condition, Some(Condition::UnlessExists(_)))
            || !unit.ready.is_empty()
            || unit.pair_argv.is_some())
    {
        Some("activate=primary requires a session daemon using /bin/td-login exec-primary -- /bin/PROGRAM, restart=on-failure and no tty, unless-exists, pair or probe")
    } else {
        None
    };
    if let Some(why) = conflict {
        problems.record(format_args!("{name}: {why}"))?;
        ok = false;
    }
    // DESIGN.md §3: nothing is accepted-and-ignored. A `cgroup=session` unit's
    // process is moved into the session leaf by td-login before it execs, so a
    // limit written into a leaf td-svc made would bound nothing at all. The
    // pair is refused rather than the limit silently dropped.
    if unit.cgroup == Cgroup::Session && !unit.limits.is_empty() {
        problems.record(format_args!(
            "{name}: cgroup=session and a limit are mutually exclusive — this unit's \
             processes are accounted in the session leaf, which this unit does not own"
        ))?;
        ok = false;
    }
    // DESIGN.md §7. A captured stream is a PIPE, and a pipe is not a terminal:
    // the shell behind a getty would lose job control, and the greeter would
    // come up subtly broken rather than obviously so.
    if unit.is_console() && unit.log.is_some() {
        problems.record(format_args!(
            "{name}: tty= and log= are mutually exclusive — a captured stream is a pipe, \
             and job control needs a terminal"
        ))?;
        ok = false;
    }
    // Without capture there is no line to copy, and a service that inherits
    // td-svc's stderr already reaches the console. Accepting this would be the
    // accepted-and-ignored key the table forbids.
    if unit.console && unit.log.is_none() {
        problems.record(format_args!(
            "{name}: console= needs log=; there is nothing to copy"
        ))?;
        ok = false;
    }
    // A unit cannot require itself: that is a cycle stated in one line, and
    // the graph would report it as one without saying which key caused it.
    if unit.after.contains(name) || unit.requires.contains(name) {
        problems.record(format_args!("{name}: depends on itself"))?;
        ok = false;
    }
    if unit.kind == Kind::Oneshot && !unit.ready.is_empty() {
        problems.record(format_args!(
            "{name}: ready= applies to daemons; a oneshot is ready when it exits 0"
        ))?;
        ok = false;
    }
    // A oneshot is never restarted — it runs to completion and its exit status
    // is the answer. `restart=always` on one was accepted and silently did
    // nothing, which reads in the table as a guarantee the supervisor does not
    // make.
    if unit.kind == Kind::Oneshot && stanza.saw_restart {
        problems.record(format_args!(
            "{name}: restart= applies to daemons; a oneshot runs once"
        ))?;
        ok = false;
    }
    if unit.kind == Kind::Daemon && unit.timeout.is_some() {
        problems.record(format_args!(
            "{name}: timeout= applies to oneshots; a daemon uses ready-timeout="
        ))?;
        ok = false;
    }
    let mut unit = unit;
    apply_defaults(&mut unit);
    if ok {
        push_in(problems.admission, units, unit)?;
    }
    Ok(())
}

/// Fill in what the table left unsaid. Separate from validation because these
/// are not diagnostics — a table without them is correct, just under-specified.
fn apply_defaults(unit: &mut Unit) {
    if unit.kind == Kind::Oneshot && unit.timeout.is_none() {
        unit.timeout = Some(DEFAULT_ONESHOT_TIMEOUT);
    }
}

#[cfg(test)]
pub fn parse(text: &str) -> Parsed {
    let admission = Alloc::UNLIMITED;
    parse_in(text, &admission).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split_argv(text: &str) -> Result<Vec<String>, Rejected<'static>> {
        let admission = Alloc::UNLIMITED;
        split_argv_in(text, &admission)
    }

    #[test]
    fn refused_diagnostics_never_publish_a_partial_table() {
        let text = "[console]\ntype=daemon\nexec=/bin/sh\ntty=tty1\n\
                  [pair]\ntype=daemon\nexec=/a 'héllo'\npair-exec=/b \"two words\"\n\
                  ready=/probe\nafter=one,two\nrequires=three\nunless-exists=/skip\nlog=/var/log/a\n\
                  [clash]\ntype=daemon\nexec=/clash\nlog=/var/log/a\n\
                  [bad]\ntype=bogus\nexec=/x 'unterminated\npids-max=invalid\n";
        let expected = parse(text);
        assert_eq!(expected.0.len(), 2);
        assert!(expected.1.iter().any(|line| line.contains("already used")));
        assert!(expected.1.iter().any(|line| line.contains("unterminated")));
        let mut complete = false;
        for attempts in 0..256 {
            match parse_in(text, &Alloc::new(attempts)) {
                Err(Error) => continue,
                Ok(parsed) => {
                    assert!(attempts > 0);
                    assert_eq!(parsed, expected);
                    complete = true;
                    break;
                }
            }
        }
        assert!(complete);
        assert_eq!(parse(text), expected);
    }

    #[test]
    fn paired_daemons_are_one_unit_with_two_literal_commands() {
        let (units, errors) = parse(
            "[trusted]\ntype=daemon\nexec=/bin/a 'two words'\npair-exec=/bin/b ''\nrestart=on-failure\nready=/bin/probe\n"
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].argv, ["/bin/a", "two words"]);
        assert_eq!(units[0].pair_argv.as_ref().unwrap(), &["/bin/b", ""]);
    }

    #[test]
    fn pair_configuration_cannot_silently_drop_its_contract() {
        for extra in [
            "type=oneshot",
            "tty=ttyS0",
            "cgroup=session",
            "pair-exec=/bin/c",
            "pair-exec=",
            "exec=relative",
            "pair-exec=relative",
            "ready=",
        ] {
            let (units, errors) = parse(&format!(
                "[trusted]\ntype=daemon\nexec=/bin/a\npair-exec=/bin/b\nready=/bin/probe\n{extra}\n"
            ));
            assert!(units.is_empty(), "admitted {extra}: {units:?}");
            assert!(!errors.is_empty());
        }
    }

    #[test]
    fn a_minimal_table_parses() {
        let (units, problems) = parse("[a]\ntype=oneshot\nexec=/bin/true\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].name, "a");
        assert_eq!(units[0].kind, Kind::Oneshot);
        assert_eq!(units[0].argv, ["/bin/true"]);
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let (units, problems) =
            parse("# a comment\n\n[a]\n# another\ntype=daemon\nexec=/bin/x\n\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(units.len(), 1);
    }

    #[test]
    fn every_key_round_trips() {
        let (units, problems) = parse(
            "[sshd]\n\
             type=daemon\n\
             exec=/bin/td-sshd -f /run/td-sshd.conf\n\
             after=netup, td-firstboot\n\
             restart=always\n\
             ready=/bin/td-netd reach 127.0.0.1 22\n\
             ready-timeout=45\n\
             stop-timeout=5\n\
             stop=leaf\n",
        );
        assert!(problems.is_empty(), "{problems:?}");
        let u = &units[0];
        assert_eq!(u.kind, Kind::Daemon);
        assert_eq!(u.argv, ["/bin/td-sshd", "-f", "/run/td-sshd.conf"]);
        assert_eq!(u.after, ["netup", "td-firstboot"]);
        assert_eq!(u.restart, Restart::Always);
        assert_eq!(u.ready, ["/bin/td-netd", "reach", "127.0.0.1", "22"]);
        assert_eq!(u.ready_timeout, Duration::from_secs(45));
        assert_eq!(u.stop_timeout, Duration::from_secs(5));
        assert_eq!(u.stop, Stop::Leaf);
    }

    /// `stop=` takes the two scopes, defaults to today's group stop, and a
    /// leaf stop needs a leaf the unit owns: not a session handoff, not a
    /// console, and not a pair, which already stops this way.
    #[test]
    fn a_leaf_stop_needs_a_service_leaf_and_no_console_or_pair() {
        let (units, problems) = parse("[d]\ntype=daemon\nexec=/x\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(units.first().map(|u| u.stop), Some(Stop::Group));
        for (value, wanted) in [("group", Stop::Group), ("leaf", Stop::Leaf)] {
            for kind in ["daemon", "oneshot"] {
                let (units, problems) = parse(&format!(
                    "[d]\ntype={kind}\nexec=/x\ncgroup=service\nstop={value}\n"
                ));
                assert!(problems.is_empty(), "{kind} stop={value}: {problems:?}");
                assert_eq!(units.first().map(|u| u.stop), Some(wanted));
            }
        }
        for value in ["", "Leaf", "session", "tree", "leaf "] {
            let (units, problems) = parse(&format!("[d]\ntype=daemon\nexec=/x\nstop={value}x\n"));
            assert!(units.is_empty(), "stop={value}x was admitted");
            assert!(
                problems.iter().any(|p| p.contains("unknown stop")),
                "{problems:?}"
            );
        }
        for extra in ["cgroup=session", "tty=ttyS0"] {
            let (units, problems) =
                parse(&format!("[d]\ntype=daemon\nexec=/x\nstop=leaf\n{extra}\n"));
            assert!(units.is_empty(), "stop=leaf admitted with {extra}");
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("stop=leaf requires cgroup=service and no tty=")),
                "{problems:?}"
            );
            // The same unit with the default stop is fine: the scope is what
            // conflicts, not the other key.
            let (units, problems) =
                parse(&format!("[d]\ntype=daemon\nexec=/x\nstop=group\n{extra}\n"));
            assert_eq!(units.len(), 1, "{extra}: {problems:?}");
        }
        // A pair stops its leaf whatever it says, so either spelling would be
        // accepted and ignored.
        let pair = "[d]\ntype=daemon\nexec=/x\npair-exec=/y\nready=/probe\n";
        let (units, problems) = parse(pair);
        assert_eq!(units.len(), 1, "{problems:?}");
        for value in ["leaf", "group"] {
            let (units, problems) = parse(&format!("{pair}stop={value}\n"));
            assert!(units.is_empty(), "a pair admitted stop={value}");
            assert!(
                problems
                    .iter()
                    .any(|p| p.contains("already stops its leaf")),
                "{problems:?}"
            );
        }
    }

    /// A bad stanza must not take the good ones with it — that is the whole
    /// reason parsing collects rather than aborts.
    #[test]
    fn a_rejected_unit_does_not_stop_the_others() {
        let (units, problems) = parse(
            "[good]\ntype=oneshot\nexec=/bin/true\n\
             [bad]\ntype=nonsense\nexec=/bin/true\n\
             [alsogood]\ntype=daemon\nexec=/bin/x\n",
        );
        let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["good", "alsogood"]);
        assert!(problems.iter().any(|p| p.contains("unknown type")));
    }

    #[test]
    fn the_console_may_not_be_made_skippable() {
        let (units, problems) =
            parse("[greeter]\ntype=daemon\nexec=/etc/tty-session\ntty=ttyS0\nrequires=netup\n");
        assert!(units.is_empty());
        assert!(
            problems.iter().any(|p| p.contains("never skippable")),
            "{problems:?}"
        );
    }

    #[test]
    fn a_console_unit_may_still_declare_ordering() {
        let (units, problems) =
            parse("[greeter]\ntype=daemon\nexec=/etc/tty-session\ntty=ttyS0\nafter=netup\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert!(units[0].is_console());
        assert_eq!(units[0].after, ["netup"]);
    }

    /// `log=` names where output is captured, and `console=` copies it.
    #[test]
    fn a_unit_can_declare_where_its_output_goes() {
        let (units, problems) =
            parse("[g]\ntype=daemon\nexec=/x\nlog=/var/log/svc/g.log\nconsole=yes\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            units.first().and_then(|u| u.log.as_deref()),
            Some("/var/log/svc/g.log")
        );
        assert_eq!(units.first().map(|u| u.console), Some(true));
    }

    #[test]
    fn supervisor_owns_its_log_and_rotations() {
        for path in [
            "/var/log/svc/td-svc.log",
            "/var//log/svc/./td-svc.log.1",
            "/var/log/svc/../svc/td-svc.log",
            "/var/log/../log/svc/td-svc.log.2",
            "/var/log/svc/td-svc.log.4",
        ] {
            let (units, problems) = parse(&format!("[a]\ntype=daemon\nexec=/x\nlog={path}\n"));
            assert!(units.is_empty());
            assert!(problems.iter().any(|p| p.contains("supervisor log")));
        }
        let (units, problems) = parse("[a]\ntype=daemon\nexec=/x\nlog=/var/log/td-svc.log\n");
        assert_eq!(units.len(), 1, "{problems:?}");
    }

    /// A relative `log=` would resolve against whatever directory PID 1 left
    /// td-svc in, which is not a place a table can name.
    #[test]
    fn a_relative_log_path_is_refused() {
        let (units, problems) = parse("[g]\ntype=daemon\nexec=/x\nlog=var/g.log\n");
        assert!(units.is_empty(), "a relative log path was admitted");
        assert!(
            problems.iter().any(|p| p.contains("absolute")),
            "{problems:?}"
        );
    }

    /// `unless-exists=` names a path, absolutely, and never on a console:
    /// a console is never skippable (DESIGN.md I5).
    #[test]
    fn unless_exists_is_an_absolute_path_and_never_on_a_console() {
        let (units, problems) =
            parse("[w]\ntype=daemon\nexec=/x\nrestart=always\nunless-exists=/run/td-media\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            units.first().and_then(|u| u.condition.as_ref()),
            Some(&Condition::UnlessExists("/run/td-media".into()))
        );
        let (units, problems) = parse("[w]\ntype=oneshot\nexec=/x\nunless-exists=run/x\n");
        assert!(
            units.is_empty(),
            "a relative unless-exists path was admitted"
        );
        assert!(
            problems.iter().any(|p| p.contains("absolute")),
            "{problems:?}"
        );
        let (units, problems) =
            parse("[g]\ntype=daemon\nexec=/x\ntty=ttyS0\nunless-exists=/run/td-media\n");
        assert!(units.is_empty(), "a skippable console was admitted");
        assert!(
            problems.iter().any(|p| p.contains("never skippable")),
            "{problems:?}"
        );
    }

    #[test]
    fn one_file_condition_per_non_console_unit() {
        let stanza = "[w]\ntype=daemon\nexec=/bin/w\ncondition-path=";
        let (units, problems) = parse(&format!("{stanza}/var/lib/root-config\n"));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            units[0].condition,
            Some(Condition::Configuration("/var/lib/root-config".into()))
        );
        for value in [
            "/var/lib/data\nunless-exists=/another",
            "/var/lib/data\ncondition-path=/another",
            "/var/lib/data\ntty=ttyS0",
            "relative",
            "/x/../data",
            "/x/./data",
            "/x//data",
            "/",
            "/x/",
            "/x\0y",
        ] {
            let (units, problems) = parse(&format!("{stanza}{value}\n"));
            assert!(units.is_empty() && !problems.is_empty(), "{value:?}");
        }
    }

    #[test]
    fn only_a_session_daemon_dropping_to_the_primary_user_can_offer_activation() {
        let stanza = "[w]\ntype=daemon\ncgroup=session\nrestart=on-failure\n\
            exec=/bin/td-login exec-primary -- /bin/worker serve\nactivate=primary\n";
        let (units, problems) = parse(stanza);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(units[0].activate_primary);
        let (units, problems) = parse(&format!("{stanza}condition-path=/run/start\n"));
        assert!(problems.is_empty(), "{problems:?}");
        assert!(units[0].activate_primary && units[0].condition.is_some());
        for (from, to) in [
            ("exec-primary", "exec-as root"),
            ("/bin/td-login", "/bin/other"),
            ("/bin/worker", "/bin/../worker"),
            (" -- ", " "),
            ("on-failure", "always"),
            ("session", "service"),
            ("primary\n", "other\n"),
            ("", "activate=primary"),
            ("", "ready=/bin/root-probe"),
            ("", "tty=tty2"),
            ("", "unless-exists=/run/skip"),
        ] {
            let input = if from.is_empty() {
                format!("{stanza}{to}\n")
            } else {
                stanza.replace(from, to)
            };
            let (units, problems) = parse(&input);
            assert!(units.is_empty() && !problems.is_empty(), "{input}");
        }
    }

    /// The limit keys, and the units they produce.
    #[test]
    fn a_unit_declares_its_own_bounds() {
        let (units, problems) =
            parse("[g]\ntype=daemon\nexec=/x\nmemory-max=64M\npids-max=32\ncpu-weight=200\n");
        assert!(problems.is_empty(), "{problems:?}");
        let g = units.first().expect("one unit");
        assert_eq!(g.limits.memory_max, Some(64 * 1024 * 1024));
        assert_eq!(g.limits.pids_max, Some(32));
        assert_eq!(g.limits.cpu_weight, Some(200));
        assert_eq!(g.cgroup, Cgroup::Service);
        assert_eq!(g.cgroup_leaf_name(), Some("g"));
    }

    /// A unit with nothing to say about its bounds says nothing, and gets the
    /// kernel's own default rather than a number this table invented.
    #[test]
    fn an_undeclared_limit_is_unbounded_not_defaulted() {
        let (units, problems) = parse("[g]\ntype=daemon\nexec=/x\n");
        assert!(problems.is_empty(), "{problems:?}");
        let g = units.first().expect("one unit");
        assert!(g.limits.is_empty());
        assert_eq!(g.limits.memory_max, None);
    }

    /// `cgroup=` takes the two placements and no third spelling.
    #[test]
    fn cgroup_takes_only_service_or_session() {
        let (units, problems) = parse("[g]\ntype=daemon\nexec=/x\ncgroup=session\n");
        assert!(problems.is_empty(), "{problems:?}");
        let g = units.first().expect("one unit");
        assert_eq!(g.cgroup, Cgroup::Session);
        assert_eq!(
            g.cgroup_leaf_name(),
            None,
            "a session unit owns no leaf, so it names none"
        );
        for value in ["yes", "own", "system", ""] {
            let (units, problems) = parse(&format!("[g]\ntype=daemon\nexec=/x\ncgroup={value}\n"));
            assert!(units.is_empty(), "cgroup={value} was admitted");
            assert!(
                problems.iter().any(|p| p.contains("unknown cgroup")),
                "{problems:?}"
            );
        }
    }

    /// A limit on a unit whose processes are accounted elsewhere would bound
    /// nothing. Refused as a pair, the way `tty=` with `log=` is.
    #[test]
    fn a_session_unit_may_not_declare_a_limit_it_cannot_hold() {
        let (units, problems) =
            parse("[g]\ntype=daemon\nexec=/x\ncgroup=session\nmemory-max=64M\n");
        assert!(units.is_empty(), "a limit was admitted on a session unit");
        assert!(
            problems.iter().any(|p| p.contains("mutually exclusive")),
            "{problems:?}"
        );
        // The same unit without the limit is fine: the placement is not the
        // problem, the unenforceable promise is.
        let (units, problems) = parse("[g]\ntype=daemon\nexec=/x\ncgroup=session\n");
        assert_eq!(units.len(), 1, "{problems:?}");
    }

    /// A unit name becomes a directory under `/sys/fs/cgroup`, and a cgroup
    /// directory shares its namespace with the kernel's own interface files.
    /// Every one of those is `<controller>.<attribute>`, so refusing the
    /// separator refuses the whole class at once — `.` and `..` included, and
    /// controllers the kernel has not added yet.
    #[test]
    fn a_unit_may_not_be_named_for_a_cgroup_file() {
        // `.` and `..` traverse; the rest are real interface files that exist
        // in every cgroup directory before td-svc creates anything.
        for name in [
            ".",
            "..",
            "cgroup.procs",
            "memory.max",
            "pids.max",
            "cpu.weight",
        ] {
            let (units, problems) = parse(&format!("[{name}]\ntype=daemon\nexec=/x\n"));
            assert!(units.is_empty(), "a unit named '{name}' was admitted");
            assert!(
                problems.iter().any(|p| p.contains(name)),
                "{name}: {problems:?}"
            );
        }
        // Length is the other way a legal name stops being a legal directory.
        let long = "a".repeat(MAX_LEAF_NAME + 1);
        let (units, problems) = parse(&format!("[{long}]\ntype=daemon\nexec=/x\n"));
        assert!(units.is_empty(), "a {}-byte name was admitted", long.len());
        assert!(
            problems.iter().any(|p| p.contains("cannot name a cgroup")),
            "{problems:?}"
        );
        // The longest name that still fits is not refused.
        let longest = "a".repeat(MAX_LEAF_NAME);
        let (units, problems) = parse(&format!("[{longest}]\ntype=daemon\nexec=/x\n"));
        assert_eq!(units.len(), 1, "{problems:?}");
        assert!(!is_safe_component("a/b"));
        assert!(!is_safe_component(""));
    }

    /// `console=` takes yes or no, and says so when it does not get one.
    #[test]
    fn console_takes_only_yes_or_no() {
        for value in ["true", "1", "on", ""] {
            let (units, problems) = parse(&format!(
                "[g]\ntype=daemon\nexec=/x\nlog=/var/g.log\nconsole={value}\n"
            ));
            assert!(units.is_empty(), "console={value} was admitted");
            assert!(
                problems.iter().any(|p| p.contains("expected yes or no")),
                "console={value}: {problems:?}"
            );
        }
    }

    /// Two units may not share one `log=`.
    ///
    /// The same race the module refuses for restarts, reached across units
    /// instead: two sinks, two writer threads, two size counters and two
    /// rotators on one file.
    #[test]
    fn two_units_may_not_write_to_the_same_log() {
        let (units, problems) = parse(
            "[a]\ntype=daemon\nexec=/x\nlog=/var/log/one.log\n\n\
             [b]\ntype=daemon\nexec=/y\nlog=/var/log/one.log\n",
        );
        assert!(
            !units.iter().any(|u| u.name == "b"),
            "the second claimant on one log file was admitted"
        );
        assert!(
            problems.iter().any(|p| p.contains("already used by")),
            "{problems:?}"
        );

        // Different paths are of course fine.
        let (units, problems) = parse(
            "[a]\ntype=daemon\nexec=/x\nlog=/var/log/one.log\n\n\
             [b]\ntype=daemon\nexec=/y\nlog=/var/log/two.log\n",
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(units.len(), 2);
    }

    /// DESIGN.md §7: a captured stream is a pipe, and job control needs a
    /// terminal. Accepting both would produce a greeter that comes up subtly
    /// broken instead of obviously so.
    #[test]
    fn a_console_unit_may_not_also_be_captured() {
        let (units, problems) = parse("[g]\ntype=daemon\nexec=/x\ntty=ttyS0\nlog=/var/log/g.log\n");
        assert!(units.is_empty(), "tty= and log= were admitted together");
        assert!(
            problems.iter().any(|p| p.contains("mutually exclusive")),
            "{problems:?}"
        );
    }

    /// `console=yes` with nothing captured is the accepted-and-ignored key the
    /// table forbids: there is no line to copy, and inheriting td-svc's stderr
    /// already reaches the console.
    #[test]
    fn copying_to_the_console_needs_something_to_copy() {
        let (units, problems) = parse("[g]\ntype=daemon\nexec=/x\nconsole=yes\n");
        assert!(units.is_empty(), "console= without log= was admitted");
        assert!(
            problems.iter().any(|p| p.contains("needs log=")),
            "{problems:?}"
        );
    }

    /// `/dev/` + "" is a directory. Left to spawn time the only symptom is a
    /// console that never appears.
    #[test]
    fn an_empty_terminal_name_is_refused() {
        let (units, problems) = parse("[g]\ntype=daemon\nexec=/x\ntty=\n");
        assert!(units.is_empty());
        assert!(
            problems.iter().any(|p| p.contains("needs a terminal")),
            "{problems:?}"
        );
    }

    /// A line the parser cannot read has an UNKNOWN intent, so it fails its
    /// stanza like a rejected key. `requires firewall` (no `=`) used to be
    /// logged and then ignored, starting the service with no strict dependency.
    #[test]
    fn a_line_that_is_not_key_value_fails_its_stanza() {
        let (units, problems) = parse("[svc]\ntype=daemon\nexec=/x\nrequires firewall\n");
        assert!(
            units.is_empty(),
            "a unit whose intent was not parsed must not run"
        );
        assert!(problems.iter().any(|p| p.contains("expected key=value")));
    }

    #[test]
    fn missing_required_keys_are_reported_by_name() {
        let (units, problems) = parse("[a]\nexec=/bin/true\n");
        assert!(units.is_empty());
        assert!(problems.iter().any(|p| p.contains("no type=")));

        let (units, problems) = parse("[a]\ntype=oneshot\n");
        assert!(units.is_empty());
        assert!(problems.iter().any(|p| p.contains("no exec=")));
    }

    #[test]
    fn structural_errors_name_their_line() {
        let (_, problems) = parse("type=oneshot\n");
        assert!(problems[0].starts_with("line 1:"));
        assert!(problems[0].contains("before any [unit]"));

        let (_, problems) = parse("[a\ntype=oneshot\n");
        assert!(problems[0].contains("unterminated"));

        let (_, problems) = parse("[a]\ntype=oneshot\nexec=/x\nnonsense\n");
        assert!(problems.iter().any(|p| p.contains("line 4")));
    }

    #[test]
    fn duplicate_units_are_rejected_rather_than_silently_merged() {
        let (units, problems) = parse("[a]\ntype=oneshot\nexec=/x\n[a]\ntype=oneshot\nexec=/y\n");
        assert_eq!(units.len(), 1);
        assert!(problems.iter().any(|p| p.contains("duplicate")));
    }

    /// A malformed header must not leave the previous stanza open — the keys
    /// after it would silently rewrite the unit above, which then RUNS despite
    /// the logged complaint.
    #[test]
    fn a_malformed_section_header_closes_the_stanza_above_it() {
        let (units, problems) = parse(
            "[good]\ntype=oneshot\nexec=/bin/true\n\
             [broken\nexec=/bin/evil\ntype=daemon\n",
        );
        assert!(problems.iter().any(|p| p.contains("unterminated")));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].name, "good");
        assert_eq!(
            units[0].argv,
            ["/bin/true"],
            "the stanza above was rewritten"
        );
        assert_eq!(units[0].kind, Kind::Oneshot);
    }

    /// An unbounded deadline reaches `Instant + Duration`, which panics on
    /// overflow — and `panic=abort` makes that the end of the supervisor.
    #[test]
    fn an_absurd_duration_is_refused_rather_than_carried_to_an_overflow() {
        let (units, problems) = parse(&format!(
            "[a]\ntype=oneshot\nexec=/x\ntimeout={}\n",
            u64::MAX
        ));
        assert!(units.is_empty());
        assert!(
            problems.iter().any(|p| p.contains("ceiling")),
            "{problems:?}"
        );
        let (_, problems) = parse("[a]\ntype=oneshot\nexec=/x\ntimeout=3600\n");
        assert!(problems.is_empty(), "the ceiling itself must be accepted");
    }

    #[test]
    fn a_self_dependency_is_named_by_the_key_that_caused_it() {
        let (units, problems) = parse("[a]\ntype=oneshot\nexec=/x\nafter=a\n");
        assert!(units.is_empty());
        assert!(problems.iter().any(|p| p.contains("depends on itself")));
    }

    /// A oneshot with no `timeout=` HANGING is how the console gets stranded
    /// from a table `check` calls clean: it never settles, so everything
    /// ordered after it waits forever. Every oneshot therefore carries a
    /// deadline whether or not the table names one.
    #[test]
    fn every_oneshot_gets_a_deadline_even_when_the_table_omits_one() {
        let (units, problems) = parse("[a]\ntype=oneshot\nexec=/x\n");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(units[0].timeout, Some(DEFAULT_ONESHOT_TIMEOUT));
        // An explicit one still wins.
        let (units, _) = parse("[a]\ntype=oneshot\nexec=/x\ntimeout=5\n");
        assert_eq!(units[0].timeout, Some(Duration::from_secs(5)));
        // A daemon has no timeout= at all; `ready-timeout` bounds it instead.
        let (units, _) = parse("[a]\ntype=daemon\nexec=/x\n");
        assert_eq!(units[0].timeout, None);
    }

    #[test]
    fn readiness_and_timeout_belong_to_the_right_kind() {
        let (_, problems) = parse("[a]\ntype=oneshot\nexec=/x\nready=/bin/true\n");
        assert!(problems
            .iter()
            .any(|p| p.contains("ready= applies to daemons")));
        let (_, problems) = parse("[a]\ntype=daemon\nexec=/x\ntimeout=5\n");
        assert!(problems
            .iter()
            .any(|p| p.contains("timeout= applies to oneshots")));
    }

    /// `restart=` on a oneshot was accepted and then ignored — the table said
    /// the supervisor would restart it and the supervisor never would.
    #[test]
    fn restart_belongs_to_daemons_only() {
        let (units, problems) = parse("[a]\ntype=oneshot\nexec=/x\nrestart=always\n");
        assert!(units.is_empty());
        assert!(
            problems
                .iter()
                .any(|p| p.contains("restart= applies to daemons")),
            "{problems:?}"
        );
        // Including the one that matches the default: it still reads as a
        // promise, and the point is that the key has no meaning here.
        let (_, problems) = parse("[a]\ntype=oneshot\nexec=/x\nrestart=never\n");
        assert!(problems
            .iter()
            .any(|p| p.contains("restart= applies to daemons")));
        let (_, problems) = parse("[a]\ntype=daemon\nexec=/x\nrestart=always\n");
        assert!(problems.is_empty(), "{problems:?}");
    }

    /// One bad header used to produce a complaint for every key line beneath
    /// it, burying the one complaint that explained the whole stanza.
    #[test]
    fn a_rejected_header_does_not_cascade_a_complaint_per_key() {
        let (units, problems) =
            parse("[a\ntype=daemon\nexec=/x\nafter=b\nrestart=always\nready=/bin/true\n");
        assert!(units.is_empty());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("unterminated"));

        // A key genuinely before ANY header is still reported — that is a
        // different mistake and the only complaint that can explain it.
        let (_, problems) = parse("type=oneshot\n[a]\ntype=oneshot\nexec=/x\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("before any [unit]"));
    }

    #[test]
    fn argv_splitting_handles_quotes_and_escapes() {
        assert_eq!(split_argv("a b c").unwrap(), ["a", "b", "c"]);
        assert_eq!(split_argv("a  \t b").unwrap(), ["a", "b"]);
        assert_eq!(split_argv("'one word'").unwrap(), ["one word"]);
        assert_eq!(split_argv("\"one word\"").unwrap(), ["one word"]);
        assert_eq!(split_argv(r"a\ b").unwrap(), ["a b"]);
        assert_eq!(split_argv(r#""a\"b""#).unwrap(), [r#"a"b"#]);
        // Only the POSIX four are escapes inside double quotes.
        assert_eq!(split_argv(r#""a\nb""#).unwrap(), [r"a\nb"]);
        assert_eq!(split_argv("").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn unterminated_quoting_is_an_error_not_a_truncation() {
        assert!(split_argv("'unclosed").is_err());
        assert!(split_argv("\"unclosed").is_err());
        assert!(split_argv("trailing\\").is_err());
        let (_, problems) = parse("[a]\ntype=oneshot\nexec=/bin/x 'oops\n");
        assert!(problems
            .iter()
            .any(|p| p.contains("unterminated single quote")));
    }

    /// The splitter is a COPY of td-init's, so these are the cases that would
    /// diverge first if one side were edited alone.
    #[test]
    fn the_splitter_matches_td_inits_documented_behaviour() {
        // Quoted whitespace groups; adjacent quoting concatenates.
        assert_eq!(split_argv("sh -c 'a; b'").unwrap(), ["sh", "-c", "a; b"]);
        assert_eq!(split_argv("a'b'c").unwrap(), ["abc"]);
        // A metacharacter is passed through literally — td execs directly, it
        // does not run a shell.
        assert_eq!(split_argv("cmd>/dev/log").unwrap(), ["cmd>/dev/log"]);
        assert_eq!(split_argv("$HOME").unwrap(), ["$HOME"]);
    }

    /// A unit the control client could never name is refused at parse time.
    ///
    /// `route()` reads any argument beginning with `-` as an option, so a
    /// `[-greeter]` would start on boot and then be unreachable by every verb
    /// the socket offers. The parser is where that is knowable.
    #[test]
    fn a_unit_name_may_not_begin_with_a_dash() {
        let (units, problems) = parse("[-greeter]\ntype=daemon\nexec=/bin/sh\n");
        assert!(
            units.is_empty(),
            "a unit no verb could ever address was admitted"
        );
        assert!(
            problems.iter().any(|p| p.contains("may not begin with")),
            "{problems:?}"
        );

        // A dash elsewhere is still fine — the rule is about the FIRST
        // character, not the character.
        let (units, problems) = parse("[tty-greeter]\ntype=daemon\nexec=/bin/sh\n");
        assert_eq!(units.len(), 1, "{problems:?}");
    }
}
