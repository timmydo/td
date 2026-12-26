//! Read-only projection of td-profiler's published schema-2 overview.
use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read};
use std::mem::size_of;
use std::path::Path;
use std::sync::Arc;
use td_alloc::{filled_vec, push_in, with_capacity_in, Alloc};
use td_json::arena::{parse, ParseLimits, Token, Value};
use td_taskmgr::{
    budget::{Budget, Charge},
    format::Text,
};

const CAPTURES: &str = "/var/lib/td-profiler/captures";
const LIMIT: usize = 2 << 20;
const TOKENS: usize = 65536;
const ROWS: usize = 32;
const INVALID: &str = "Invalid or incomplete td-profiler report (schema 2 required)";
const MEMORY: &str = "Not enough memory to read this capture";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy)]
pub struct Target {
    pub at: Option<u64>,
    pub directory: Option<Text<4096>>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Ticks(u64),
    Fork(u64),
    Unknown,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Image {
    pub pid: u32,
    start: Start,
    pub generation: u64,
}
impl Image {
    pub fn known(self) -> bool {
        self.start != Start::Unknown
    }
}
pub struct Row {
    pub image: Image,
    pub label: Text<256>,
    pub object: Text<96>,
    pub samples: u64,
}
#[derive(Clone, Copy)]
pub struct Header {
    pub wall: u64,
    pub start: u64,
    pub end: u64,
    pub samples: u64,
    pub lost: u64,
    pub corrupt: u64,
    complete: u64,
    pub unresolved: u64,
    pub truncated: u64,
    pub omitted: u64,
}
pub struct Report {
    pub header: Header,
    pub processes: Vec<Row>,
    pub functions: Vec<Row>,
    _charge: Charge,
}
fn number(value: Value<'_>, key: &str) -> Result<u64> {
    value
        .get(key)
        .and_then(Value::as_number)
        .and_then(|s| s.parse().ok())
        .ok_or(INVALID)
}
fn string<'a>(value: Value<'a>, key: &str) -> Result<&'a str> {
    value.get(key).and_then(Value::as_str).ok_or(INVALID)
}
fn json<'a>(bytes: &'a mut [u8], tokens: &'a mut [Token]) -> Result<Value<'a>> {
    let limits = ParseLimits {
        max_depth: 8,
        max_bytes: LIMIT,
        max_tokens: tokens.len(),
    };
    let value = parse(bytes, tokens, limits).map_err(|_| INVALID)?.root();
    if number(value, "schema")? != 2 {
        return Err(INVALID);
    }
    Ok(value)
}
fn label<const N: usize>(name: &str) -> Text<N> {
    let mut out = Text::default();
    for c in Text::<N>::truncated(name).as_str().chars() {
        let _ = out.write_char(if c.is_ascii_graphic() || c == ' ' {
            c
        } else {
            '?'
        });
    }
    out
}
impl Row {
    fn parse(value: Value<'_>, function: bool) -> Result<Self> {
        let pid = u32::try_from(number(value, "pid")?).map_err(|_| INVALID)?;
        let start = number(value, "start_value")?;
        let start = match string(value, "start_kind")? {
            "proc-start-ticks" => Start::Ticks(start),
            "perf-fork-time-ns" => Start::Fork(start),
            "unknown" if start == 0 => Start::Unknown,
            _ => return Err(INVALID),
        };
        let image = Image {
            pid,
            start,
            generation: number(value, "generation")?,
        };
        let name = if function {
            if value
                .get("resolved")
                .and_then(Value::as_bool)
                .ok_or(INVALID)?
            {
                string(value, "function").unwrap_or("[long or non-UTF8 symbol]")
            } else {
                "[unresolved]"
            }
        } else {
            string(value, "comm").unwrap_or("[long or non-UTF8 name]")
        };
        let object = string(value, "object")
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("");
        Ok(Self {
            image,
            label: label(name),
            object: label(object),
            samples: number(value, "samples")?,
        })
    }
}
fn source(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::PermissionDenied => {
            "Access denied. This account needs read access (profiler-read on td)."
        }
        io::ErrorKind::NotFound => {
            "Capture unavailable. Check the directory or wait for td-profiler to publish."
        }
        _ => "Could not read the local profiler capture.",
    }
}
fn read<'a>(dir: &str, name: &str, buf: &'a mut [u8]) -> Result<&'a mut [u8]> {
    let mut path = Text::<4200>::default();
    write!(path, "{dir}/{name}").map_err(|_| INVALID)?;
    let path = Path::new(path.as_str());
    let (mut file, metadata) = td_fs::open_real_file(path, name).map_err(source)?;
    let len = usize::try_from(metadata.len()).map_err(|_| INVALID)?;
    let buf = buf
        .get_mut(..len)
        .ok_or("Capture metadata exceeds the 2 MiB reader limit")?;
    file.read_exact(buf).map_err(source)?;
    if file.read(&mut [0]).map_err(source)? != 0 {
        return Err(INVALID);
    }
    Ok(buf)
}
fn header(dir: &str, boot: Option<&str>, buf: &mut [u8], tokens: &mut [Token]) -> Result<Header> {
    // A trailing slash or /. would follow the leaf link even in lstat.
    let path = Path::new(dir).components().as_path();
    if !path.symlink_metadata().map_err(source)?.is_dir()
        || path.components().any(|part| {
            let name = part.as_os_str().as_encoded_bytes();
            name.ends_with(b".partial") || name.ends_with(b".quarantine")
        })
    {
        return Err(INVALID);
    }
    let value = json(read(dir, "manifest.json", buf)?, tokens)?;
    if value
        .get("report_incomplete")
        .is_some_and(|v| v.as_bool() != Some(false))
    {
        return Err(INVALID);
    }
    let id = string(value, "boot_id")?;
    if boot.is_some_and(|expected| expected != id) {
        return Err(INVALID);
    }
    let start = number(value, "monotonic_start_ns")?;
    let end = number(value, "monotonic_end_ns")?;
    let samples = number(value, "samples")?;
    let unresolved = number(value, "unresolved_stack_samples")?;
    let truncated = number(value, "truncated_stack_samples")?;
    let complete = number(value, "complete_stack_samples")?;
    if end < start
        || complete
            .checked_add(unresolved)
            .and_then(|n| n.checked_add(truncated))
            != Some(samples)
    {
        return Err(INVALID);
    }
    Ok(Header {
        start,
        end,
        wall: number(value, "wall_start_seconds")?,
        samples,
        complete,
        unresolved,
        truncated,
        omitted: number(value, "omitted_errors")?,
        lost: number(value, "lost")?,
        corrupt: number(value, "corrupt")?,
    })
}
fn discover(
    root: &str,
    boot: &str,
    at: Option<u64>,
    buf: &mut [u8],
    tokens: &mut [Token],
) -> Result<(Text<4096>, Header)> {
    let mut best: Option<(Text<4096>, Header)> = None;
    let mut issue = None;
    for (index, entry) in std::fs::read_dir(root).map_err(source)?.enumerate() {
        if index >= 64 {
            return Err("Too many entries in the profiler directory");
        }
        let name = entry.map_err(source)?.file_name();
        let Some(name) = name.to_str() else { continue };
        let mut fields = name.split('.');
        if fields.next() != Some(boot)
            || !(0..3).all(|_| fields.next().is_some_and(|s| s.parse::<u64>().is_ok()))
            || fields.next().is_some()
        {
            continue;
        }
        let mut dir = Text::default();
        write!(dir, "{root}/{name}").map_err(|_| INVALID)?;
        let h = match header(dir.as_str(), Some(boot), buf, tokens) {
            Ok(h) => h,
            Err(reason) => {
                issue = Some(reason);
                continue;
            }
        };
        // The wall timestamp has one-second precision. Never guess between overlapping captures.
        if let Some(at) = at {
            let duration = (h.end - h.start).div_ceil(1_000_000_000);
            if at < h.wall || at >= h.wall.saturating_add(duration) {
                continue;
            }
            if best.is_some() {
                return Err(
                    "More than one capture overlaps this second. Open a capture with --profile.",
                );
            }
        }
        if best.is_none_or(|(_, previous)| h.end > previous.end) {
            best = Some((dir, h))
        }
    }
    best.ok_or(issue.unwrap_or(if at.is_some() {
        "No published capture for this time. Wait for rotation and refresh, or return to Live."
    } else {
        "No published captures for this boot yet."
    }))
}
fn overview(
    header: Header,
    bytes: &mut [u8],
    tokens: &mut [Token],
    budget: &Arc<Budget>,
) -> Result<Report> {
    let mut charge = budget
        .charge(2 * ROWS * size_of::<Row>() + size_of::<Report>())
        .map_err(|_| MEMORY)?;
    let admission = Alloc::UNLIMITED;
    let mut processes = with_capacity_in(&admission, ROWS).map_err(|_| MEMORY)?;
    let mut functions = with_capacity_in(&admission, ROWS).map_err(|_| MEMORY)?;
    charge
        .additional((processes.capacity() + functions.capacity() - 2 * ROWS) * size_of::<Row>())
        .map_err(|_| MEMORY)?;
    let mut footer = false;
    let mut process_samples = 0u64;
    let mut function_samples = 0u64;
    if bytes.last() != Some(&b'\n') {
        return Err(INVALID);
    }
    let end = bytes.len().saturating_sub(1);
    let bytes = bytes.get_mut(..end).ok_or(INVALID)?;
    for (index, line) in bytes.split_mut(|b| *b == b'\n').enumerate() {
        if index >= 129 || footer {
            return Err(INVALID);
        }
        let value = json(line, tokens)?;
        let kind = string(value, "kind")?;
        let (list, total) = match kind {
            "process" => (&mut processes, &mut process_samples),
            "hotspot" => (&mut functions, &mut function_samples),
            "stack" | "line" => continue,
            "capture" => {
                if number(value, "samples")? != header.samples
                    || number(value, "lost")? != header.lost
                    || number(value, "corrupt")? != header.corrupt
                    || number(value, "complete_stack_samples")? != header.complete
                    || number(value, "unresolved_stack_samples")? != header.unresolved
                    || number(value, "truncated_stack_samples")? != header.truncated
                    || number(value, "omitted_errors")? != header.omitted
                    || number(value, "process_rows")?.min(ROWS as u64) != processes.len() as u64
                    || number(value, "hotspot_rows")?.min(ROWS as u64) != functions.len() as u64
                {
                    return Err(INVALID);
                }
                footer = true;
                continue;
            }
            _ => return Err(INVALID),
        };
        if list.len() >= ROWS || number(value, "rank")? != list.len() as u64 + 1 {
            return Err(INVALID);
        }
        let row = Row::parse(value, kind == "hotspot")?;
        *total = total
            .checked_add(row.samples)
            .filter(|n| *n <= header.samples)
            .ok_or(INVALID)?;
        push_in(&admission, list, row).map_err(|_| MEMORY)?;
    }
    if !footer {
        return Err(INVALID);
    }
    Ok(Report {
        header,
        processes,
        functions,
        _charge: charge,
    })
}
pub fn load(target: Target, budget: &Arc<Budget>) -> Result<Report> {
    let mut charge = budget
        .charge(LIMIT + TOKENS * size_of::<Token>())
        .map_err(|_| MEMORY)?;
    let admission = Alloc::UNLIMITED;
    let mut buf = filled_vec(&admission, LIMIT, 0u8).map_err(|_| MEMORY)?;
    let mut tokens = filled_vec(&admission, TOKENS, Token::EMPTY).map_err(|_| MEMORY)?;
    charge
        .additional(buf.capacity() - LIMIT + (tokens.capacity() - TOKENS) * size_of::<Token>())
        .map_err(|_| MEMORY)?;
    let (dir, h) = match target.directory {
        Some(dir) => (dir, header(dir.as_str(), None, &mut buf, &mut tokens)?),
        _ => {
            let mut id = [0; 37];
            File::open("/proc/sys/kernel/random/boot_id")
                .map_err(source)?
                .read_exact(&mut id)
                .map_err(source)?;
            let boot = std::str::from_utf8(&id).map_err(|_| INVALID)?.trim();
            let at = target.at;
            discover(CAPTURES, boot, at, &mut buf, &mut tokens)?
        }
    };
    overview(
        h,
        read(dir.as_str(), "overview.jsonl", &mut buf)?,
        &mut tokens,
        budget,
    )
}

#[cfg(test)]
pub mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs;
    use td_fs::TempDir;

    const OVERVIEW: &str = concat!(
        r#"{"schema":2,"kind":"process","rank":1,"pid":7,"start_kind":"proc-start-ticks","start_value":56,"generation":2,"comm":"movie\nplayer","samples":6}"#,
        "\n",
        r#"{"schema":2,"kind":"hotspot","rank":1,"pid":7,"start_kind":"proc-start-ticks","start_value":56,"generation":2,"object":"/td/store/movie","function":"render","resolved":true,"samples":6}"#,
        "\n",
        r#"{"schema":2,"kind":"hotspot","rank":2,"pid":7,"start_kind":"perf-fork-time-ns","start_value":56,"generation":2,"object":"/other","function":"fork","resolved":true,"samples":2}"#,
        "\n",
        r#"{"schema":2,"kind":"hotspot","rank":3,"pid":7,"start_kind":"proc-start-ticks","start_value":56,"generation":3,"resolved":false,"samples":2}"#,
        "\n",
        r#"{"schema":2,"kind":"capture","process_rows":1,"hotspot_rows":3,"complete_stack_samples":6,"unresolved_stack_samples":2,"truncated_stack_samples":2,"samples":10,"lost":1,"corrupt":0,"omitted_errors":0}"#,
        "\n"
    );
    fn write_capture(dir: &Path, wall: u64, end: u64) {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("manifest.json"),format!(r#"{{"schema":2,"boot_id":"boot","monotonic_start_ns":{},"monotonic_end_ns":{end},"wall_start_seconds":{wall},"samples":10,"lost":1,"corrupt":0,"complete_stack_samples":6,"unresolved_stack_samples":2,"truncated_stack_samples":2,"omitted_errors":0}}"#,end-10_000_000_000)).unwrap();
        fs::write(dir.join("overview.jsonl"), OVERVIEW).unwrap();
    }
    pub fn fixture(budget: &Arc<Budget>) -> Report {
        let root = TempDir::new("task-profile").unwrap();
        let path = root.join("boot.1.2.3");
        write_capture(&path, 100, 11_000_000_000);
        load(
            Target {
                at: None,
                directory: Some(Text::new(path.to_str().unwrap())),
            },
            budget,
        )
        .unwrap()
    }
    #[test]
    fn distinguishes_exec_and_fork_identity_and_preserves_coverage() {
        let budget = Budget::new(crate::LIMIT).unwrap();
        let before = budget.used();
        let r = fixture(&budget);
        assert_eq!(
            (r.header.unresolved, r.header.truncated, r.header.lost),
            (2, 2, 1)
        );
        let process = r.processes.first().unwrap();
        assert_eq!(process.label.as_str(), "movie?player");
        let mut hits = r.functions.iter().filter(|f| f.image == process.image);
        let function = hits.next().unwrap();
        assert_eq!(function.label.as_str(), "render");
        assert_eq!(function.object.as_str(), "movie");
        assert!(hits.next().is_none());
        assert_eq!(r.functions.last().unwrap().label.as_str(), "[unresolved]");
        drop(r);
        assert_eq!(before, budget.used());
    }
    #[test]
    fn discovery_excludes_unpublished_and_does_not_substitute_live_on_a_miss() {
        let root = TempDir::new("task-profile-order").unwrap();
        let newer = root.join("boot.1.2.7");
        let partial = root.join("boot.1.2.9.partial");
        write_capture(&root.join("boot.1.2.4"), 100, 11_000_000_000);
        write_capture(&newer, 111, 23_000_000_000);
        write_capture(&partial, 160, 45_000_000_000);
        write_capture(&root.join("boot.1.2.9.quarantine"), 160, 45_000_000_000);
        write_capture(&root.join("other.1.2.9"), 160, 45_000_000_000);
        let failed = root.join("boot.1.2.8");
        write_capture(&failed, 140, 33_000_000_000);
        let manifest = failed.join("manifest.json");
        let published = fs::read_to_string(&manifest).unwrap();
        fs::write(
            &manifest,
            published.replace(r#""schema":2"#, r#""schema":2,"report_incomplete":true"#),
        )
        .unwrap();
        let mut buf = [0; 4096];
        let mut tokens = [Token::EMPTY; 128];
        let mut find = |at| {
            discover(root.to_str().unwrap(), "boot", at, &mut buf, &mut tokens).map(|(_, h)| h.wall)
        };
        assert_eq!(find(None), Ok(111));
        assert_eq!(find(Some(102)), Ok(100));
        assert!(find(Some(110)).is_err());
        assert!(find(Some(143)).is_err());
        write_capture(&root.join("boot.1.2.5"), 101, 12_000_000_000);
        assert!(find(Some(102)).is_err());
        assert!(header(partial.to_str().unwrap(), None, &mut buf, &mut tokens).is_err());
        assert!(header(
            newer.to_str().unwrap(),
            Some("older"),
            &mut buf,
            &mut tokens
        )
        .is_err());
    }
    #[test]
    fn refuses_linked_directory_and_linked_files() {
        use std::os::unix::fs::symlink;
        let root = TempDir::new("task-profile-links").unwrap();
        let path = root.join("capture");
        write_capture(&path, 100, 11_000_000_000);
        let link = root.join("linked");
        symlink(&path, &link).unwrap();
        let mut buf = [0; 4096];
        let mut tokens = [Token::EMPTY; 128];
        for suffix in ["", "/", "/."] {
            let dir = format!("{}{suffix}", link.display());
            assert!(header(&dir, None, &mut buf, &mut tokens).is_err());
        }
        let overview = path.join("overview.jsonl");
        fs::rename(&overview, root.join("file")).unwrap();
        symlink(root.join("file"), &overview).unwrap();
        assert!(read(path.to_str().unwrap(), "overview.jsonl", &mut buf).is_err());
    }

    #[test]
    fn refuses_budget_loss_duplicate_keys_missing_footer_and_impossible_totals() {
        let target = Target {
            directory: None,
            at: None,
        };
        assert_eq!(
            load(target, &Budget::new(4096).unwrap()).err(),
            Some(MEMORY)
        );
        let budget = Budget::new(crate::LIMIT).unwrap();
        let header = fixture(&budget).header;
        let mut tokens = [Token::EMPTY; 128];
        for mut bytes in [
            OVERVIEW.trim_end().as_bytes().to_vec(),
            OVERVIEW
                .replace(r#""omitted_errors":0"#, r#""omitted_errors":1"#)
                .into_bytes(),
            OVERVIEW
                .replace(
                    r#""truncated_stack_samples":2"#,
                    r#""truncated_stack_samples":3"#,
                )
                .replace(
                    r#""unresolved_stack_samples":2"#,
                    r#""unresolved_stack_samples":1"#,
                )
                .into_bytes(),
            OVERVIEW
                .replace("\"rank\":1", "\"rank\":1,\"rank\":1")
                .into_bytes(),
            OVERVIEW
                .replace("\"samples\":6", "\"samples\":16")
                .into_bytes(),
            OVERVIEW.replace("\"lost\":1", "\"lost\":0").into_bytes(),
        ] {
            assert!(overview(header, &mut bytes, &mut tokens, &budget).is_err());
        }
    }
}
