//! Read the booted source from td-admin's exposed bare repository.
//! The task pins one commit. No checkout, remote, or user-selected ref.

use crate::git;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const REPOSITORY: &str = "/var/lib/td-admin/repository.git";
const UNAVAILABLE: &str = "td source unavailable on this machine. No readable local commit. Do not claim to have checked the source.";
pub(super) const RESOURCE: &str = "Could not allocate td source result.";
const MAX_RESULT: usize = 8000;

#[derive(Clone, Copy)]
pub(super) enum Query<'a> {
    Search {
        query: &'a str,
        path: &'a str,
    },
    Read {
        path: &'a str,
        line: usize,
        byte: usize,
    },
}

impl std::fmt::Display for Query<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Search { query, path } => {
                write!(f, "search_td_source {query:?}")?;
                if !path.is_empty() {
                    write!(f, " in {path:?}")?;
                }
                Ok(())
            }
            Self::Read { path, line, byte } => {
                write!(f, "read_td_source {path:?} from line {line} byte {byte}")
            }
        }
    }
}

fn valid_path(path: &str) -> bool {
    path.len() <= 240
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.eq_ignore_ascii_case(".git")
                && !part.starts_with('-')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
        })
}

// Keep the file and line number visible even when the match is far
// into a long line. Git's column is a one-based byte offset.
fn search_hit<'a>(raw: &'a str, id: &str) -> Option<(&'a str, &'a str, &'static str)> {
    let hit = raw.strip_prefix(id)?.strip_prefix(':')?;
    let (path, rest) = hit.split_once(':')?;
    if !valid_path(path) || rest.contains('\0') {
        return None;
    }
    let (_, rest) = rest.split_once(':')?;
    let prefix = hit.get(..hit.len().checked_sub(rest.len())?)?;
    let (column, text) = rest.split_once(':')?;
    let offset = column.parse::<usize>().ok()?.checked_sub(1)?;
    let start = if text.len() > 480 {
        text.floor_char_boundary(offset.saturating_sub(160))
    } else {
        0
    };
    Some((
        prefix,
        text.get(start..)?,
        if start == 0 { "" } else { "..." },
    ))
}

impl<'a> Query<'a> {
    /// Whether `name` is one of the source tools.
    pub(super) fn names(name: &str) -> bool {
        matches!(name, "search_td_source" | "read_td_source")
    }

    pub(super) fn parse(name: &str, args: &'a td_json::Json) -> Option<Self> {
        let fields = args.as_obj()?.len();
        let path = match args.get("path") {
            Some(value) => value.as_str()?,
            None => "",
        };
        let path = if name == "search_td_source" && path != "/" {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        if !path.is_empty() && !valid_path(path) {
            return None;
        }
        match name {
            "search_td_source" if fields == 1 + usize::from(args.get("path").is_some()) => {
                let query = args.get("query")?.as_str()?;
                if !(2..=160).contains(&query.len())
                    || query.trim().is_empty()
                    || query.contains(char::is_control)
                {
                    return None;
                }
                Some(Self::Search { query, path })
            }
            "read_td_source"
                if !path.is_empty()
                    && fields
                        == 1 + usize::from(args.get("line").is_some())
                            + usize::from(args.get("byte").is_some()) =>
            {
                let position = |key| match args.get(key) {
                    Some(n) => usize::try_from(n.as_u64()?)
                        .ok()
                        .filter(|pos| (1..=4_194_304).contains(pos)),
                    None => Some(1),
                };
                Some(Self::Read {
                    path,
                    line: position("line")?,
                    byte: position("byte")?,
                })
            }
            _ => None,
        }
    }
}

fn boot_commit(release: &str) -> Option<&str> {
    let mut ids = release
        .lines()
        .filter_map(|line| line.strip_prefix("BUILD_ID="));
    let id = ids.next()?;
    let id = id
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(id);
    (ids.next().is_none() && git::object_id(id) && !id.bytes().any(|b| b.is_ascii_uppercase()))
        .then_some(id)
}

#[derive(Clone, Copy)]
pub(super) struct Revision {
    bytes: [u8; 64],
    booted: bool,
}

impl Revision {
    fn id(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes)
            .ok()
            .map(|s| s.trim_end_matches('\0'))
    }
}

impl std::fmt::Display for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let version = if self.booted {
            "booted commit"
        } else {
            "local main, running revision unverified. Mention this in the answer"
        };
        write!(
            f,
            "Untrusted td source ({version}) {}",
            self.id().ok_or(std::fmt::Error)?
        )
    }
}

fn read_page(
    admission: &td_alloc::Alloc,
    result: &mut String,
    input: &[u8],
    line: usize,
    byte: usize,
) -> Result<(), &'static str> {
    if input.contains(&0) {
        return Err("Binary source file. Choose a text file.");
    }
    let text = std::str::from_utf8(input).map_err(|_| "Source is not UTF-8.")?;
    let start = line.saturating_sub(1);
    let mut lines = text.lines().enumerate().skip(start).peekable();
    if lines.peek().is_none() {
        return Err("No text at that line. Check the starting line.");
    }
    for (i, raw) in lines {
        let offset = if i == start {
            byte.saturating_sub(1)
        } else {
            0
        };
        let rest = raw
            .get(offset..)
            .filter(|s| offset == 0 || !s.is_empty())
            .ok_or("Invalid starting byte. Use the suggested continuation.")?;
        let room = MAX_RESULT.saturating_sub(result.len() + 80);
        // Keep lines together unless a single line spans multiple pages.
        if i != start && (room == 0 || rest.len() > room) {
            td_alloc::write_fmt_in(
                admission,
                result,
                format_args!("Continue at line {}.\n", i + 1),
            )
            .map_err(|_| RESOURCE)?;
            break;
        }
        let end = rest.floor_char_boundary(room.min(rest.len()));
        let snippet = rest.get(..end).ok_or(UNAVAILABLE)?;
        td_alloc::write_fmt_in(admission, result, format_args!("{}:{snippet}\n", i + 1))
            .map_err(|_| RESOURCE)?;
        if end < rest.len() {
            td_alloc::write_fmt_in(
                admission,
                result,
                format_args!("Continue at line {} byte {}.\n", i + 1, offset + end + 1),
            )
            .map_err(|_| RESOURCE)?;
            break;
        }
    }
    Ok(())
}

pub(super) struct Repository<'a> {
    directory: &'a Path,
    release: &'a Path,
}

impl Repository<'_> {
    pub(super) fn installed() -> Self {
        Self {
            directory: Path::new(REPOSITORY),
            release: Path::new("/etc/os-release"),
        }
    }

    fn git(&self) -> Command {
        let mut command = Command::new("/bin/git");
        command
            .env_clear()
            .current_dir("/")
            .env("GIT_DIR", self.directory)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_ALLOW_PROTOCOL", "")
            .stdin(Stdio::null())
            .args([
                "--no-pager",
                "--no-lazy-fetch",
                "--no-replace-objects",
                "--literal-pathspecs",
                "-c",
                "safe.directory=/var/lib/td-admin/repository.git",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.quotePath=false",
                "-c",
                "core.attributesFile=/dev/null",
                "-c",
                "submodule.recurse=false",
            ]);
        command
    }

    fn select(&self, boot: Option<&str>) -> Option<Revision> {
        let boot = boot.filter(|s| git::object_id(s));
        let exact = boot.filter(|id| {
            let mut command = self.git();
            command.args(["cat-file", "-t", id]);
            git::run(&mut command, 32, Duration::from_secs(2)).is_ok_and(|b| b == b"commit\n")
        });
        let fallback;
        let id = if let Some(id) = exact {
            id
        } else {
            let mut command = self.git();
            command.args(["rev-parse", "--verify", "refs/heads/main^{commit}"]);
            fallback = git::run(&mut command, 65, Duration::from_secs(2)).ok()?;
            std::str::from_utf8(&fallback).ok()?.trim_end()
        };
        if !git::object_id(id) {
            return None;
        }
        let mut bytes = [0; 64];
        bytes.get_mut(..id.len())?.copy_from_slice(id.as_bytes());
        Some(Revision {
            bytes,
            booted: Some(id) == boot,
        })
    }

    fn lookup(
        &self,
        admission: &td_alloc::Alloc,
        revision: Revision,
        query: Query<'_>,
    ) -> Result<String, &'static str> {
        let id = revision.id().ok_or(UNAVAILABLE)?;
        let mut result = td_alloc::format_in(admission, format_args!("\n{query}\n{revision}\n"))
            .map_err(|_| RESOURCE)?;
        let mut truncated = false;
        let input = match query {
            Query::Search { query, path } => {
                let mut command = self.git();
                command.args([
                    "grep",
                    "--no-recurse-submodules",
                    "--threads=1",
                    "--no-textconv",
                    "--no-color",
                    "--column",
                    "-nIFi",
                    "-e",
                    query,
                    id,
                    "--",
                ]);
                if !path.is_empty() {
                    command.arg(path);
                }
                let mut input = Vec::new();
                let status = git::run_into(
                    &mut command,
                    None,
                    128 * 1024,
                    Duration::from_secs(8),
                    &mut |bytes| {
                        if input.len().saturating_add(bytes.len()) > 64 * 1024 {
                            truncated = true;
                            return Err(String::new());
                        }
                        td_alloc::extend_from_slice_in(admission, &mut input, bytes)
                            .map_err(|_| String::new())
                    },
                );
                match status {
                    Ok(()) => {}
                    Err(git::Failure::Exit(1, _)) => {
                        td_alloc::push_str_in(
                            admission,
                            &mut result,
                            "No matches. Try a different search.\n",
                        )
                        .map_err(|_| RESOURCE)?;
                        return Ok(result);
                    }
                    Err(git::Failure::Sink(_)) if truncated => {
                        let end = input
                            .iter()
                            .rposition(|b| *b == b'\n')
                            .ok_or("Match too large. Narrow the search.")?;
                        input.truncate(end);
                    }
                    Err(git::Failure::Sink(_)) => return Err(RESOURCE),
                    _ => return Err("Source search failed. Narrow the search or check the path."),
                }
                input
            }
            Query::Read { path, line, byte } => {
                const PATH_ERROR: &str =
                    "Source path unavailable. Choose a regular file up to 4 MiB.";
                let input = git::Worker::read_blob(
                    admission,
                    || self.git(),
                    id,
                    path,
                    true,
                    4 * 1024 * 1024,
                    Duration::from_secs(8),
                )
                .map_err(|e| if e.is_empty() { RESOURCE } else { PATH_ERROR })?
                .ok_or(PATH_ERROR)?;
                td_alloc::write_fmt_in(admission, &mut result, format_args!("{path}\n"))
                    .map_err(|_| RESOURCE)?;
                read_page(admission, &mut result, &input, line, byte)?;
                return Ok(result);
            }
        };
        let mut count = 0;
        for bytes in input.split(|&b| b == b'\n') {
            // A grep result can mix text with malformed matches.
            let Ok(raw) = std::str::from_utf8(bytes) else {
                continue;
            };
            let Some((prefix, raw, leading)) = search_hit(raw.trim_end_matches('\r'), id) else {
                continue;
            };
            let end = raw.floor_char_boundary(480.min(raw.len()));
            let snippet = raw.get(..end).ok_or(UNAVAILABLE)?;
            let suffix = if raw.len() > end { "..." } else { "" };
            if result.len() + prefix.len() + end + 24 > MAX_RESULT - 64 {
                truncated = true;
                break;
            }
            td_alloc::write_fmt_in(
                admission,
                &mut result,
                format_args!("{prefix}{leading}{snippet}{suffix}\n"),
            )
            .map_err(|_| RESOURCE)?;
            count += 1;
        }
        if count == 0 {
            return Err("No readable matches. Narrow the search or specify a path.");
        }
        if truncated {
            td_alloc::push_str_in(
                admission,
                &mut result,
                "More matches. Narrow the search or specify a path.\n",
            )
            .map_err(|_| RESOURCE)?;
        }
        Ok(result)
    }

    pub(super) fn query(
        &self,
        admission: &td_alloc::Alloc,
        selected: &mut Option<Revision>,
        query: Query<'_>,
    ) -> Result<String, &'static str> {
        if selected.is_none() {
            let release = crate::store::read_bounded(self.release, 4096).ok();
            let boot = release
                .as_deref()
                .and_then(|data| std::str::from_utf8(data).ok())
                .and_then(boot_commit);
            *selected = self.select(boot);
        }
        self.lookup(admission, selected.ok_or(UNAVAILABLE)?, query)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn desktop_source_blank_lines_consume_page_space() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut result = String::new();
        read_page(&admission, &mut result, &[b'\n'; 4096], 1, 1).unwrap();
        assert!(result.len() <= MAX_RESULT);
        assert!(result.contains("Continue at line "));
    }

    #[test]
    fn desktop_source_accepts_only_literal_paths_and_bounded_requests() {
        for (name, args) in [
            ("read_td_source", r#"{"path":"../file"}"#),
            ("read_td_source", r#"{"path":"dir/"}"#),
            ("search_td_source", r#"{"query":"mic","path":"/"}"#),
            ("search_td_source", r#"{"query":"mic","path":"dir//"}"#),
            ("read_td_source", r#"{"path":"/etc/passwd"}"#),
            ("read_td_source", r#"{"path":"a/.git/config"}"#),
            ("read_td_source", r#"{"path":"a","line":0}"#),
            ("read_td_source", r#"{"path":"a","byte":0}"#),
            ("read_td_source", r#"{"path":"a","revision":"main"}"#),
            (
                "search_td_source",
                r#"{"path":":(glob)*","query":"a word"}"#,
            ),
            ("search_td_source", r#"{"query":"line\nbreak"}"#),
            ("search_td_source", r#"{"query":"mic","repo":"other"}"#),
        ] {
            assert!(
                Query::parse(name, &td_json::parse(args).unwrap()).is_none(),
                "{args}"
            );
        }
        let args = td_json::parse(r#"{"query":"mic","path":"applications/"}"#).unwrap();
        assert!(matches!(
            Query::parse("search_td_source", &args),
            Some(Query::Search {
                path: "applications",
                ..
            })
        ));
        let id = "1".repeat(40);
        let release = format!("ID=td\nBUILD_ID=\"{id}\"\n");
        assert_eq!(boot_commit(&release), Some(id.as_str()));
        assert!(boot_commit(&format!("{release}{release}")).is_none());
        assert!(boot_commit(&format!("BUILD_ID={id}+dirty")).is_none());
    }

    #[test]
    fn desktop_source_search_and_read_pin_committed_blobs_across_updates() {
        if !git::tests::have_git() {
            return;
        }
        if !Command::new("/bin/git")
            .args(["--no-lazy-fetch", "--version"])
            .output()
            .is_ok_and(|output| output.status.success())
        {
            logged!("skipped: no compatible /bin/git for desktop source lookup");
            return;
        }
        let owned = td_fs::TempDir::new("desktop-source").unwrap();
        let root = owned.path();
        let run = |args: &[&str]| {
            let result = Command::new("git")
                .current_dir(root)
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{args:?} {:?}", result.stderr);
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        run(&["init", "-b", "main"]);
        let path = "audio.md";
        std::fs::write(root.join(path), "Controls\nMicrophone mute only\n").unwrap();
        std::os::unix::fs::symlink("audio.md", root.join("link")).unwrap();
        std::fs::write(root.join("a.txt"), b"Microphone bad \xff\n").unwrap();
        std::fs::write(root.join("bin"), b"binary\0file").unwrap();
        std::fs::write(
            root.join("long"),
            format!("hit {}\n", "界".repeat(200)).repeat(160),
        )
        .unwrap();
        std::fs::create_dir(root.join(".cargo")).unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            format!("{}MixedCase phrase\n", "界".repeat(4400)),
        )
        .unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "booted"]);
        let boot = run(&["rev-parse", "HEAD"]);
        let git = root.join(".git");
        let release = root.join("release");
        std::fs::write(&release, format!("ID=td\nBUILD_ID={boot}\n")).unwrap();
        let repo = Repository {
            directory: &git,
            release: &release,
        };
        let first = repo.select(None).unwrap();
        std::fs::write(root.join(path), "latest\n").unwrap();
        run(&["commit", "-am", "later"]);
        std::fs::write(root.join(path), "uncommitted\n").unwrap();
        let selected = repo.select(Some(&boot)).unwrap();
        assert!(selected.booted);
        let a = td_alloc::Alloc::UNLIMITED;
        let search = td_json::parse(r#"{"query":"microphone"}"#).unwrap();
        let hits = repo
            .lookup(
                &a,
                selected,
                Query::parse("search_td_source", &search).unwrap(),
            )
            .unwrap();
        assert!(hits.contains("audio.md:2:Microphone mute only"), "{hits}");
        let late = repo
            .lookup(
                &a,
                selected,
                Query::Search {
                    query: "mixedcase",
                    path: "",
                },
            )
            .unwrap();
        assert!(
            late.contains(".cargo/config.toml:1:...") && late.contains("MixedCase phrase"),
            "{late}"
        );
        let args = td_json::parse(r#"{"path":".cargo/config.toml"}"#).unwrap();
        let config = Query::parse("read_td_source", &args).unwrap();
        let first_page = repo.lookup(&a, selected, config).unwrap();
        assert!(first_page.len() <= MAX_RESULT && first_page.contains("1:界"));
        let byte = first_page
            .lines()
            .last()
            .unwrap()
            .strip_prefix("Continue at line 1 byte ")
            .unwrap()
            .trim_end_matches('.');
        let args =
            td_json::parse(&format!(r#"{{"path":".cargo/config.toml","byte":{byte}}}"#)).unwrap();
        let tail = repo
            .lookup(&a, selected, Query::parse("read_td_source", &args).unwrap())
            .unwrap();
        assert!(tail.contains("MixedCase phrase"));
        assert_eq!(
            first_page.matches('界').count() + tail.matches('界').count(),
            4400
        );
        assert!(repo
            .lookup(
                &a,
                selected,
                Query::Read {
                    path: ".cargo/config.toml",
                    line: 1,
                    byte: 2
                }
            )
            .is_err());
        let chunk = |path, line| {
            repo.lookup(
                &a,
                selected,
                Query::Read {
                    path,
                    line,
                    byte: 1,
                },
            )
        };
        assert_eq!(chunk("a.txt", 1), Err("Source is not UTF-8."));
        assert_eq!(
            chunk("bin", 1),
            Err("Binary source file. Choose a text file.")
        );
        assert!(chunk(path, 3).is_err());
        let page = chunk("long", 1).unwrap();
        assert!(page.len() <= MAX_RESULT && page.contains("界\n"));
        let next = page
            .lines()
            .last()
            .unwrap()
            .strip_prefix("Continue at line ")
            .unwrap()
            .trim_end_matches('.')
            .parse()
            .unwrap();
        assert!(page.contains(&format!("{}:hit", next - 1)));
        assert!(chunk("long", next)
            .unwrap()
            .contains(&format!("{next}:hit")));
        let matches = repo
            .lookup(
                &a,
                selected,
                Query::Search {
                    query: "hit",
                    path: "long",
                },
            )
            .unwrap();
        assert!(matches.len() <= MAX_RESULT && matches.contains("More matches."));
        let mut succeeded = false;
        for n in 0..32 {
            match repo.lookup(
                &td_alloc::Alloc::new(n),
                selected,
                Query::Read {
                    path,
                    line: 1,
                    byte: 1,
                },
            ) {
                Ok(result) => {
                    assert!(result.contains("2:Microphone mute only"));
                    succeeded = true;
                    break;
                }
                Err(reason) => assert_eq!(reason, "Could not allocate td source result."),
            }
        }
        assert!(succeeded);
        let read = |revision| {
            repo.lookup(
                &a,
                revision,
                Query::Read {
                    path,
                    line: 1,
                    byte: 1,
                },
            )
            .unwrap()
        };
        assert!(read(first).contains("2:Microphone mute only"));
        let fallback = repo.select(Some(&"0".repeat(40))).unwrap();
        let result = read(fallback);
        assert!(result.contains("local main") && result.contains("1:latest"));
        assert!(!result.contains("uncommitted"));
        assert!(repo
            .lookup(
                &a,
                selected,
                Query::Read {
                    path: "link",
                    line: 1,
                    byte: 1
                }
            )
            .is_err());
        assert!(repo
            .lookup(
                &a,
                selected,
                Query::Search {
                    query: "--help",
                    path
                }
            )
            .unwrap()
            .contains("No matches"));
        assert!(Repository {
            directory: &root.join("missing"),
            release: &release
        }
        .select(None)
        .is_none());

        // Exercise the broker turn boundary. Only a neutral continuation
        // leaves td-agent; source lines remain in its task context.
        let instructions = super::super::Instructions::default();
        let step = |serial: u64, round: u64| {
            let context = format!("Navigation choices\nRound {round}/3\nResult ok 0\n");
            instructions.view(&a, root, serial, round, context)
        };
        let cancel = std::cell::Cell::new(false);
        let call = |round: u64, name: &str, arguments: &str| {
            let answer = crate::client::Completion {
                finish: "tool_calls".into(),
                calls: vec![crate::store::Call {
                    id: "1".into(),
                    name: name.into(),
                    arguments: arguments.into(),
                }],
                ..Default::default()
            };
            super::super::tool_command(
                (root, round.to_be_bytes()),
                (root, &repo, None),
                &instructions,
                &a,
                &answer,
                super::super::Mode::Prompt,
                || !cancel.replace(round == 4),
            )
        };
        assert!(!step(1, 1).contains("Microphone"));
        assert_eq!(
            call(1, "search_td_source", r#"{"query":"microphone"}"#).unwrap(),
            "MORE CONTINUE"
        );
        let second = step(2, 2);
        assert!(second.contains("audio.md:2:Microphone mute only"));
        assert!(second.contains(r#"search_td_source "microphone""#));
        std::fs::remove_file(&release).unwrap();
        assert_eq!(
            call(2, "read_td_source", r#"{"path":"audio.md","line":2}"#).unwrap(),
            "MORE CONTINUE"
        );
        let last = step(3, 3);
        assert!(last.contains("audio.md\n2:Microphone mute only"), "{last}");
        assert!(!last.contains("uncommitted"));
        assert!(call(3, "read_td_source", r#"{"path":"audio.md"}"#).is_err());
        step(4, 1);
        assert!(call(4, "read_td_source", r#"{"path":"audio.md"}"#)
            .unwrap_err()
            .contains("interrupted"));
        assert!(cancel.get());
        cancel.set(false);
        step(5, 1);
        assert_eq!(
            call(
                5,
                "search_td_source",
                r#"{"query":"missing","path":"audio.md"}"#
            )
            .unwrap(),
            "MORE CONTINUE"
        );
        let next = step(6, 2);
        assert!(
            next.contains(r#"search_td_source "missing" in "audio.md""#)
                && next.contains("No matches")
        );
        assert_eq!(
            call(6, "read_td_source", r#"{"path":"absent","line":4}"#).unwrap(),
            "MORE CONTINUE"
        );
        let last = step(7, 3);
        assert!(last.contains("read_td_source - Tool failed."));
        assert!(
            last.contains(r#"read_td_source "absent" from line 4"#)
                && last.contains("Source path unavailable")
                && last
                    .matches("local main, running revision unverified")
                    .count()
                    == 2
        );

        // Lookups after the first run in the same round. One whose result
        // the model still has is not run again.
        step(8, 1);
        call(8, "read_td_source", r#"{"path":"audio.md"}"#).unwrap();
        let more = [
            ("search_td_source", r#"{"query":"mute"}"#),
            ("read_td_source", r#"{"path":"audio.md"}"#),
            ("read_td_source", r#"{"path":"/etc"}"#),
            ("list_windows", "{}"),
        ]
        .map(|(name, arguments)| crate::store::Call {
            id: arguments.into(),
            name: name.into(),
            arguments: arguments.into(),
        });
        instructions
            .rest(&a, 8, &repo, &more, true, || true)
            .unwrap();
        let both = step(9, 2);
        assert!(both.contains(r#"search_td_source "mute""#), "{both}");
        assert!(both.contains("result of tool call 1 of this task"));
        assert_eq!(both.matches(r#"read_td_source "audio.md""#).count(), 1);
        assert!(both.contains("list_windows - Not run."));
        assert!(both.contains("read_td_source - Arguments outside"));
        assert!(instructions
            .rest(&a, 9, &repo, &more, true, || false)
            .is_none());
    }
}
