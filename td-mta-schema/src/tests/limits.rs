//! LIMITS.md's ratchet. Every query and command of statements.tdb
//! holding an integer literal, every constant of fit.rs and write.rs,
//! the operation expiry and every td-db limit here name exactly one row
//! in its first column, and that row's second column states exactly its
//! values, read from the sources themselves: a new number or limit
//! cannot land unlisted, and a changed number cannot leave its row
//! stale.
//!
//! The first column lists a row's names in backticks; the second their
//! values in the same order, separated by `; `, a name's several
//! numbers by ` / ` in source order, `-` for none. A number is decimal,
//! thousands separated by commas or not, or whole `KiB`, `MiB` or
//! `GiB`; a `Duration` is stated in ms.

const LIMITS: &str = include_str!("../../LIMITS.md");
const STATEMENTS: &str = include_str!("../../statements.tdb");
const FIT: &str = include_str!("../fit.rs");
const WRITE: &str = include_str!("../write.rs");
const CONFIG: &str = include_str!("../../../td-db-server/src/config.rs");

/// The td-db limits a td-mta request can reach: a module path as
/// LIMITS.md names it, its source, and the constants it defines there.
const TD_DB: &[(&str, &str, &[&str])] = &[
    (
        "td_db_types",
        include_str!("../../../td-db-types/src/lib.rs"),
        &["KEY_MAX", "ROW_MAX"],
    ),
    (
        "td_db::txn",
        include_str!("../../../td-db/src/txn.rs"),
        &["MAX_VISITS", "MAX_READS", "MAX_ROW_WRITES", "MAX_CURSORS"],
    ),
    (
        "td_db::engine",
        include_str!("../../../td-db/src/engine.rs"),
        &["MAX_TXN_OPS", "RESERVE_MAX"],
    ),
    (
        "td_db::log",
        include_str!("../../../td-db/src/log.rs"),
        &["MAX_TXN_PAYLOAD", "MAX_PAYLOAD", "MAX_RESULT", "MAX_COUNT"],
    ),
    (
        "td_db::blob",
        include_str!("../../../td-db/src/blob.rs"),
        &[
            "MAX_BLOB_CHANGES",
            "MAX_RUNS",
            "MAX_UPLOADS",
            "MAX_RESERVED",
            "DEFAULT_BLOB_MAX",
            "BLOB_MAX_CEILING",
            "MAX_READ",
            "MAX_UPLOAD_MS",
        ],
    ),
    (
        "td_db::freeset",
        include_str!("../../../td-db/src/freeset.rs"),
        &["RELEASE_RUNS", "GROUP_ALLOCS"],
    ),
    (
        "td_db::receipt",
        include_str!("../../../td-db/src/receipt.rs"),
        &[
            "MAX_STATEMENTS",
            "DAY_MS",
            "GRACE_MS",
            "MAINTENANCE_RECEIPTS",
        ],
    ),
    (
        "td_db::cache",
        include_str!("../../../td-db/src/cache.rs"),
        &["MIN_FRAMES", "DEFAULT_FRAMES"],
    ),
    (
        "td_db::db",
        include_str!("../../../td-db/src/db.rs"),
        &["DEFAULT_SNAPSHOT_MAX_MS", "MAX_READERS"],
    ),
    (
        "td_db::layout",
        include_str!("../../../td-db/src/layout.rs"),
        &["DEFAULT_STORE", "MAX_STORE", "DEFAULT_LOG"],
    ),
    (
        "td_db_plan",
        include_str!("../../../td-db-plan/src/lib.rs"),
        &[
            "VISITS_MAX",
            "ROW_WRITES_MAX",
            "TREE_OPS_MAX",
            "LOG_MAX",
            "BLOB_CHANGES_MAX",
            "QUERY_READS",
            "WORK_MAX",
            "PROBES_MAX",
            "TRIGRAM_MERGE_ABOVE",
            "TRIGRAM_PENDING_CAP",
        ],
    ),
    (
        "td_db_client::wire",
        include_str!("../../../td-db-client/src/wire/mod.rs"),
        &[
            "FRAME_MAX",
            "RESULT_MAX",
            "CALLS_MAX",
            "BLOB_DATA_MAX",
            "BLOB_MAX",
            "SNAPSHOT_AGE_MAX_MS",
            "STATEMENT_DEADLINE_MAX_MS",
            "TXN_DEADLINE_MAX_MS",
            "UPLOAD_TIMEOUT_MAX_MS",
            "WAIT_MAX_MS",
            "ROWS_MAX",
            "TXN_PAGES_MAX",
        ],
    ),
    (
        "td_db_client::schema",
        include_str!("../../../td-db-client/src/schema/mod.rs"),
        &[
            "ARRAY_MAX",
            "LIMIT_MAX",
            "LET_ROWS",
            "SCAN_MAX",
            "CASCADE_MAX",
            "PARAMS",
        ],
    ),
    (
        "td_db_server::config",
        CONFIG,
        &[
            "CONNECTIONS_MAX",
            "EXECUTORS_DEFAULT",
            "UPLOADS_PER_CONNECTION",
            "UPLOADS_PER_ROLE",
            "MAX_SIZE_DEFAULT",
            "GROW_STEP_DEFAULT",
        ],
    ),
    (
        "td_db_server::server",
        include_str!("../../../td-db-server/src/server/mod.rs"),
        &["SNAPSHOT_IDLE", "HANDLES", "EXEC_WAIT"],
    ),
    (
        "td_db_server::server::conn",
        include_str!("../../../td-db-server/src/server/conn.rs"),
        &["HELD_WRITE"],
    ),
    (
        "td_db_server::server::writer",
        include_str!("../../../td-db-server/src/server/writer.rs"),
        &["GROUP"],
    ),
    (
        "td_db_server::server::serve",
        include_str!("../../../td-db-server/src/server/serve.rs"),
        &["READERS_PER_SLOT"],
    ),
    (
        "td_db_server::exec",
        include_str!("../../../td-db-server/src/exec/mod.rs"),
        &["FK_CHECKS", "FK_BYTES"],
    ),
    (
        "td_db_server::exec::write",
        include_str!("../../../td-db-server/src/exec/write.rs"),
        &["TRIGRAMS_MAX"],
    ),
];

/// td-db-server's defaults that are fields, not constants: a path as
/// LIMITS.md names it (`PATH.field`), the text that opens the struct
/// literal in config.rs, and its fields.
const DEFAULTS: &[(&str, &str, &[&str])] = &[
    (
        "td_db_server::config::Config",
        "impl Default for Config",
        &[
            "connections",
            "cache_frames",
            "snapshot_max_ms",
            "statement_deadline_ms",
            "blob_max",
            "upload_timeout_ms",
            "write_timeout_ms",
        ],
    ),
    (
        "td_db_server::config::Role",
        "let mut r = Role {",
        &["idle_ms"],
    ),
];

/// A source's lines without `--` or `//` comments.
fn code<'a>(source: &'a str, comment: &'a str) -> impl Iterator<Item = &'a str> {
    source
        .lines()
        .map(move |l| l.split(comment).next().unwrap_or_default())
}

/// Every integer literal of a statement's text but 0 and 1, in source
/// order and repeats kept, whatever precedes it: bounds, array lengths,
/// type widths and codes alike. A digit inside a name is not one.
fn bounds(text: &str) -> Vec<u128> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    text.split(|c: char| !word(c))
        .filter(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|w| w.parse::<u128>().ok())
        .filter(|&n| n > 1)
        .collect()
}

/// Every query and command of `source` holding a number, by name, with
/// its numbers: a statement runs from its `command` or `query` line to
/// the next line that starts in column 1 with anything but `}`.
fn statements(source: &str) -> Vec<(String, Vec<u128>)> {
    let mut out = Vec::new();
    let mut open: Option<(&str, String)> = None;
    for line in code(source, "--") {
        let header = line
            .strip_prefix("command ")
            .or_else(|| line.strip_prefix("query "));
        let top = !line.is_empty() && !line.starts_with(char::is_whitespace);
        if header.is_some() || (top && !line.starts_with('}')) {
            if let Some((name, text)) = open.take() {
                out.push((name.to_string(), bounds(&text)));
            }
        }
        if let Some(rest) = header {
            let name = rest.split('(').next().unwrap_or_default().trim();
            open = Some((name, String::new()));
        }
        if let Some((_, text)) = open.as_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    if let Some((name, text)) = open {
        out.push((name.to_string(), bounds(&text)));
    }
    out.retain(|(_, b)| !b.is_empty());
    out
}

/// An integer constant's initializer: a literal, or literals joined by
/// `<<`, `+` and `*` at Rust's precedence, or a `Duration::from_secs`
/// or `from_millis` of one, in ms. `None` for anything else, so a named
/// constant must stay one LIMITS.md can state.
fn eval(expr: &str) -> Option<u128> {
    let expr = expr.trim();
    let duration = [
        ("Duration::from_secs(", 1_000),
        ("Duration::from_millis(", 1),
    ];
    for (call, ms) in duration {
        if let Some(arg) = expr.strip_prefix(call) {
            return eval(arg.strip_suffix(')')?)?.checked_mul(ms);
        }
    }
    let int = |s: &str| s.trim().replace('_', "").parse::<u128>().ok();
    let product = |s: &str| s.split('*').try_fold(1u128, |p, f| p.checked_mul(int(f)?));
    let sum = |s: &str| {
        s.split('+')
            .try_fold(0u128, |a, t| a.checked_add(product(t)?))
    };
    let mut parts = expr.split("<<");
    let mut v = sum(parts.next()?)?;
    for shift in parts {
        v = v.checked_shl(u32::try_from(sum(shift)?).ok()?)?;
    }
    Some(v)
}

/// `name`'s value in a Rust `source`, from its `const NAME: T = ..;`
/// line, comments skipped.
fn constant(source: &str, name: &str) -> Result<u128, String> {
    let prefix = format!("{name}:");
    let mut definitions = code(source, "//").flat_map(|line| {
        line.split("const ")
            .skip(1)
            .filter(|rest| rest.starts_with(&prefix))
    });
    let line = definitions
        .next()
        .ok_or_else(|| format!("no `const {name}`"))?;
    if definitions.next().is_some() {
        return Err(format!("more than one `const {name}`"));
    }
    let expr = line
        .split_once('=')
        .and_then(|(_, r)| r.split_once(';'))
        .map(|(expr, _)| expr)
        .ok_or_else(|| format!("`{line}` is not one line"))?;
    eval(expr).ok_or_else(|| format!("`{name} ={expr}` is not a literal LIMITS.md can state"))
}

/// Field `name`'s literal in the block `source` opens with `opening`:
/// comments dropped from the whole source first, then from the first
/// `{` at or after `opening` to the brace that closes it, so neither a
/// comment naming `opening` nor a later literal is read.
fn field(source: &str, opening: &str, name: &str) -> Result<u128, String> {
    let source: String = code(source, "//").flat_map(|l| [l, "\n"]).collect();
    let at = source
        .find(opening)
        .ok_or_else(|| format!("no `{opening}`"))?;
    let rest = source.get(at..).unwrap_or_default();
    let open = rest
        .find('{')
        .ok_or_else(|| format!("no `{{` after `{opening}`"))?;
    let mut depth = 0usize;
    let mut close = None;
    for (i, c) in rest.char_indices().skip_while(|&(i, _)| i < open) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let block = close
        .and_then(|c| rest.get(..c))
        .ok_or_else(|| format!("`{opening}` does not close"))?;
    let expr = block
        .lines()
        .find_map(|l| l.trim().strip_prefix(&format!("{name}:")))
        .and_then(|r| r.strip_suffix(','))
        .ok_or_else(|| format!("no `{name}:` in `{opening}`"))?;
    eval(expr).ok_or_else(|| format!("`{name}:{expr}` is not a literal LIMITS.md can state"))
}

/// Every name the ratchet holds and its values: the statements with
/// numbers, the constants of fit.rs and write.rs, the operation expiry
/// and td-db's named constants and defaults. Unreadable sources go in
/// `missing`.
fn sources(missing: &mut Vec<String>) -> Vec<(String, Vec<u128>)> {
    let mut out = statements(STATEMENTS);
    out.push((
        "td_mta_schema::OPERATION_EXPIRY_MS".into(),
        vec![u128::from(crate::OPERATION_EXPIRY_MS)],
    ));
    for (module, source) in [("fit", FIT), ("write", WRITE)] {
        for line in code(source, "//") {
            let rest = line.split("const ").nth(1);
            let Some(rest) = rest.filter(|rest| !rest.starts_with("fn ")) else {
                continue;
            };
            let name = rest.split(':').next().unwrap_or_default().trim();
            let label = format!("{module}::{name}");
            match constant(line, name) {
                Ok(v) => out.push((label, vec![v])),
                Err(e) => missing.push(format!("{label}: {e}")),
            }
        }
    }
    for (module, source, names) in TD_DB {
        for name in *names {
            let label = format!("{module}::{name}");
            match constant(source, name) {
                Ok(v) => out.push((label, vec![v])),
                Err(e) => missing.push(format!("{label}: {e}")),
            }
        }
    }
    for (path, opening, names) in DEFAULTS {
        for name in *names {
            let label = format!("{path}.{name}");
            match field(CONFIG, opening, name) {
                Ok(v) => out.push((label, vec![v])),
                Err(e) => missing.push(format!("{label}: {e}")),
            }
        }
    }
    missing.extend(repeated(&out));
    out
}

/// The labels `sources` read more than once, one line each repeat.
fn repeated(sources: &[(String, Vec<u128>)]) -> Vec<String> {
    let mut out = Vec::new();
    for (k, (label, _)) in sources.iter().enumerate() {
        let before = sources.get(..k).unwrap_or_default();
        if before.iter().any(|(l, _)| l == label) {
            out.push(format!("{label}: read twice from the sources"));
        }
    }
    out
}

/// One number of a value cell: decimal with optional thousands
/// commas, or whole KiB, MiB or GiB.
fn number(text: &str) -> Option<u128> {
    let text = text.trim();
    let units = [(" KiB", 10), (" MiB", 20), (" GiB", 30)];
    let (text, shift) = units
        .iter()
        .find_map(|&(unit, shift)| text.strip_suffix(unit).map(|n| (n, shift)))
        .unwrap_or((text, 0));
    let digits = text.replace(',', "");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u128>().ok()?.checked_shl(shift)
}

/// A table row naming sources: its first column's backticked names and
/// its second column's values, one list a name in source order. Rows
/// naming none are prose and are not read.
struct Row {
    line: usize,
    names: Vec<String>,
    values: Result<Vec<Vec<u128>>, String>,
}

fn rows(limits: &str) -> Vec<Row> {
    let mut out = Vec::new();
    for (i, line) in limits.lines().enumerate() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        let (Some(first), Some(second)) = (cells.get(1), cells.get(2)) else {
            continue;
        };
        if !line.starts_with('|') {
            continue;
        }
        let names: Vec<String> = first
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect();
        if names.is_empty() {
            continue;
        }
        let twice = names
            .iter()
            .enumerate()
            .find(|(k, n)| names.get(..*k).unwrap_or_default().contains(n));
        let values = second
            .split("; ")
            .map(|item| {
                if item.trim() == "-" {
                    return Ok(Vec::new());
                }
                item.split(" / ")
                    .map(|n| number(n).ok_or_else(|| format!("`{n}` is not a number")))
                    .collect::<Result<Vec<u128>, String>>()
            })
            .collect::<Result<Vec<_>, String>>()
            .and_then(|v| match twice {
                Some((_, n)) => Err(format!("`{n}` is named twice")),
                None if v.len() == names.len() => Ok(v),
                None => Err(format!("{} names, {} values", names.len(), v.len())),
            });
        out.push(Row {
            line: i + 1,
            names,
            values,
        });
    }
    out
}

/// Where `rows` and `sources` disagree, one line each.
fn stale(rows: &[Row], sources: &[(String, Vec<u128>)]) -> Vec<String> {
    let mut out = Vec::new();
    for row in rows {
        if let Err(e) = &row.values {
            out.push(format!("LIMITS.md:{}: {e}", row.line));
        }
    }
    for (label, want) in sources {
        let named: Vec<&Row> = rows.iter().filter(|r| r.names.contains(label)).collect();
        let [row] = named.as_slice() else {
            out.push(format!("{label}: named by {} rows, not one", named.len()));
            continue;
        };
        let Ok(values) = &row.values else {
            continue;
        };
        let at = row.names.iter().position(|n| n == label);
        let got = at.and_then(|i| values.get(i));
        if got != Some(want) {
            out.push(format!(
                "{label}: LIMITS.md:{} states {got:?}, the source {want:?}",
                row.line
            ));
        }
    }
    for row in rows {
        for name in &row.names {
            if !sources.iter().any(|(l, _)| l == name) {
                out.push(format!("LIMITS.md:{}: `{name}` names no source", row.line));
            }
        }
    }
    out
}

#[test]
fn every_limit_is_one_row_stating_its_value() {
    let mut missing = Vec::new();
    let sources = sources(&mut missing);
    assert!(sources.iter().any(|(l, _)| l.starts_with("fit::")));
    assert!(sources.iter().any(|(l, _)| l == "attempt_reserve"));
    missing.extend(stale(&rows(LIMITS), &sources));
    assert!(
        missing.is_empty(),
        "LIMITS.md is not its sources:\n{}",
        missing.join("\n")
    );
}

#[test]
fn the_ratchet_reads_its_sources() {
    assert_eq!(eval(" 4 << 20"), Some(4 << 20));
    assert_eq!(eval(" 1 + 4 + 1 + 1"), Some(7));
    assert_eq!(eval(" 4 * 256"), Some(1_024));
    assert_eq!(eval(" FRAME_MAX - 4"), None);
    assert_eq!(eval(" Duration::from_secs(10)"), Some(10_000));
    assert_eq!(eval(" Duration::from_millis(100)"), Some(100));
    assert_eq!(eval(" Duration::from_nanos(100)"), None);
    assert_eq!(number("2 GiB"), Some(2 << 30));
    assert_eq!(number("18,446,744,073,709,551,615"), Some(u64::MAX.into()));
    assert_eq!(number("1,024 rows"), None);
    assert_eq!(number(""), None);
    assert_eq!(number("1 KiB KiB"), None);
    assert_eq!(constant("const A: u64 = 1 << 10;\n", "A"), Ok(1_024));
    assert!(constant("const A: u64 = 1_024\n    + 512;\n", "A").is_err());
    assert_eq!(
        bounds("x < now() - 60000 limit 1024 scan 1025 and kind = 3 and y + 1 and 1024 > k1"),
        [60_000, 1_024, 1_025, 3, 1_024]
    );
    assert_eq!(
        bounds("command f(a [bytes(16); 64], b text(..256))"),
        [16, 64, 256]
    );
    assert!(constant("const A: u64 = 1;\nconst A: u64 = 2;\n", "A").is_err());
    let tdb = "abort capacity 6\n\
        query a(x u64) {\n  select 1 limit 7;\n}\n\
        command b() {\n  -- limit 9\n  require none t where n < 1024 else capacity;\n}\n\
        command c() {\n  delete from t;\n}\n\
        role r {\n  limit 5\n}\n";
    assert_eq!(
        statements(tdb),
        [("a".to_string(), vec![7]), ("b".to_string(), vec![1_024])]
    );
    let all = statements(STATEMENTS);
    let reserve = all.iter().find(|(n, _)| n == "attempt_reserve").unwrap();
    assert_eq!(reserve.1, [16, 16, 400, 3_600_000, 64]);
    let config = "A {\n    x: 1,\n}\nB {\n    y: 2,\n}\n";
    assert_eq!(field(config, "A {", "x"), Ok(1));
    assert!(field(config, "A {", "y").is_err());
    let commented = "A {\n    // }\n    x: 1,\n}\n";
    assert_eq!(field(commented, "A {", "x"), Ok(1));
    assert_eq!(
        field("// A { x: 9, }\nA {\n    x: 1,\n}\n", "A {", "x"),
        Ok(1)
    );
    let read = [("a".to_string(), vec![2]), ("a".to_string(), vec![2])];
    assert_eq!(repeated(&read), ["a: read twice from the sources"]);
    assert_eq!(field(CONFIG, "let mut r = Role {", "idle_ms"), Ok(60_000));
    let doubled = "| `fit::A`, `fit::A` | 10; 999 |\n";
    let [row] = rows(doubled).try_into().ok().unwrap();
    assert!(row.values.is_err());
    let src = [("a".to_string(), vec![1_024, 1_025, 1_024])];
    assert!(stale(&rows("| `a` | 1,024 / 1,025 / 1,024 |\n"), &src).is_empty());
    assert!(!stale(&rows("| `a` | 1,024 / 1,025 |\n"), &src).is_empty());
    assert!(!stale(&rows("| `a` | 1,025 / 1,024 / 1,024 |\n"), &src).is_empty());
}

/// The rows of LIMITS.md's list of what can fill: what each keeps, and the
/// statements that refuse when it is full.
fn fills(limits: &str) -> Vec<(Vec<&str>, Vec<&str>)> {
    let section = limits.split("\n## What can fill\n").nth(1).unwrap();
    let section = section.split("\n## ").next().unwrap();
    let table = section.split("\n| What is kept |").nth(1).unwrap();
    let rows = table
        .lines()
        .skip(2)
        .take_while(|line| line.starts_with('|'));
    rows.map(|row| {
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        let named = cells[2].split('`').skip(1).step_by(2).collect();
        (cells[1].split(", ").collect(), named)
    })
    .collect()
}

/// Every statement that may refuse because something is full.
fn guarded(tdb: &str) -> Vec<&str> {
    let mut name = "";
    let mut found = Vec::new();
    for line in tdb.lines() {
        let line = line.split("--").next().unwrap();
        if let Some(rest) = line.strip_prefix("command ") {
            name = rest.split('(').next().unwrap();
        }
        let full = ["quota", "capacity", "busy", "rate_limited"];
        let refuses = |code: &&str| line.contains(&format!("else {code};"));
        if full.iter().any(|code| refuses(&code)) && !found.contains(&name) {
            found.push(name);
        }
    }
    found.sort();
    found
}

#[test]
fn everything_that_can_fill_says_what_empties_it() {
    let rows = fills(LIMITS);
    let mut listed: Vec<_> = rows.iter().flat_map(|row| row.0.clone()).collect();
    listed.sort();
    let mut tables: Vec<_> = include_str!("../../mail.tdb")
        .lines()
        .filter_map(|line| line.strip_prefix("table ")?.split(' ').next())
        .collect();
    tables.sort();
    assert!(tables.len() > 30);
    assert_eq!(listed, tables);
    let mut named: Vec<_> = rows.iter().flat_map(|row| row.1.clone()).collect();
    named.sort();
    named.dedup();
    assert_eq!(named, guarded(STATEMENTS));
    let tdb = "command a() {\n  x\n        else quota;\n}\ncommand b() {\n  -- else busy;\n}\n";
    assert_eq!(guarded(tdb), ["a"]);
}

/// Every command that looks through rows, and how many each time.
fn scans(tdb: &str) -> Vec<(&str, Vec<u128>)> {
    let mut found: Vec<(&str, Vec<u128>)> = Vec::new();
    let mut name = None;
    for line in code(tdb, "--") {
        if line.starts_with("query ") {
            name = None;
        }
        if let Some(rest) = line.strip_prefix("command ") {
            name = rest.split('(').next();
        }
        let Some(name) = name else { continue };
        for after in line.split(" scan ").skip(1) {
            let scan = bounds(after)[0];
            match found.last_mut() {
                Some((last, scans)) if *last == name => scans.push(scan),
                _ => found.push((name, vec![scan])),
            }
        }
    }
    found.sort();
    found
}

#[test]
fn every_scan_of_a_command_says_what_holds_it() {
    let section = LIMITS.split("\n## What holds each scan\n").nth(1).unwrap();
    let section = section.split("\n## ").next().unwrap();
    let rows = section.lines().filter(|line| line.starts_with('|')).skip(2);
    let mut listed: Vec<_> = rows
        .map(|row| {
            let cells: Vec<&str> = row.split('|').map(str::trim).collect();
            assert!(!cells[3].is_empty(), "{row}");
            let scans = cells[2].split(" / ").map(|n| number(n).unwrap());
            (cells[1], scans.collect())
        })
        .collect();
    listed.sort();
    assert!(listed.len() > 10);
    assert_eq!(listed, scans(STATEMENTS));
    let tdb = "query q() {\n  limit 1 scan 9\n}\ncommand c() {\n  limit 2 scan 7;\n  -- scan 5\n        scan 6);\n}\n";
    assert_eq!(scans(tdb), [("c", vec![7, 6])]);
}
