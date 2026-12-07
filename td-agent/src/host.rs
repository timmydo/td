//! What a conversation process and its tool host say to each other
//! (DESIGN.md §2, §12): one JSON object per `frame`, over the pipe the
//! conversation holds. It is multiplexed: each call carries an id the
//! conversation picks, its output comes back in pieces under that id
//! while it runs, and its end once, so calls run side by side and any one
//! can be cancelled. Frames are bounded both ways.
//!
//! **Every reply is jail-controlled data.** A process in the jail can
//! replace or impersonate the tool host, so what comes back (file text,
//! digests, output) is untrusted input, read within bounds and never
//! taken as authority. `Client` drops a reply for an id it did not ask
//! for.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::frame;
use crate::jail::Tail;
use td_json::Json;

/// The most calls one tool host runs at once; one more is refused.
pub const MAX_CALLS: usize = 16;
/// The most bytes of live output one `Output` frame carries.
pub const OUTPUT_CHUNK: usize = 32 * 1024;
/// The most replies read ahead of the conversation taking them.
const REPLY_QUEUE: usize = 64;
/// The most bytes of one `Link::Bytes`.
pub const LINK_CHUNK: usize = 32 * 1024;
/// The most bytes either end of a link sends ahead of the other end's
/// `Took` (DESIGN.md §10).
pub const LINK_WINDOW: u64 = 256 * 1024;
/// The most links one tool host holds open at once.
pub const MAX_LINKS: usize = 32;
/// The longest host a link's `Open` names, and the longest reason a
/// `Refused` gives.
const MAX_LINK_HOST: usize = 255;
pub const MAX_LINK_WHY: usize = 1024;
/// A binary frame's first byte, which no JSON text begins with, and its
/// kinds: a link's bytes, and a `serve` call's input.
const BINARY: u8 = 0;
const BINARY_BYTES: u8 = 1;
const BINARY_INPUT: u8 = 2;
/// The most bytes of one `Input`, and the most a `serve` call's input
/// runs ahead of its `Took` (DESIGN.md §12, MCP servers), as a link's.
pub const INPUT_CHUNK: usize = LINK_CHUNK;
pub const INPUT_WINDOW: u64 = LINK_WINDOW;
/// A `serve` call's bounds: its arguments, and the bytes of each and of
/// its program.
pub const MAX_SERVE_ARGS: usize = 64;
pub const MAX_SERVE_WORD: usize = 4096;

/// A tool call, as the tool host performs it (§12).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Call {
    Read {
        path: String,
        offset: Option<u64>,
        limit: Option<u64>,
    },
    /// `expected` is the digest of this conversation's last read or
    /// write of `path`, which a replacement must match.
    Write {
        path: String,
        content: String,
        expected: Option<String>,
    },
    Edit {
        path: String,
        old: String,
        new: String,
        all: bool,
        expected: Option<String>,
    },
    /// `apply_patch`: `patch` in Codex's grammar (`patch.rs`), with the
    /// digest of this conversation's last read or write of each existing
    /// file it changes, which that file must match.
    Patch {
        patch: String,
        expected: Vec<(String, String)>,
    },
    Glob {
        pattern: String,
        path: Option<String>,
    },
    Shell {
        command: String,
        timeout_ms: Option<u64>,
        workdir: Option<String>,
    },
    /// The review controller's command, with a private Cargo output path.
    /// `cargo_args` selects direct Cargo execution rather than a shell.
    ReviewShell {
        command: String,
        cargo_args: Option<Vec<String>>,
        program: Option<String>,
        build_env: Vec<(String, String)>,
        rust_bin: Option<String>,
        timeout_ms: Option<u64>,
        workdir: Option<String>,
        target_dir: String,
        runner: Option<String>,
        cargo_home: Option<String>,
    },
    /// A `shell` call with `background`: its instance outlives the call
    /// that started it, answered when the command ends (DESIGN.md §12).
    Background {
        command: String,
        timeout_ms: Option<u64>,
        workdir: Option<String>,
    },
    Grep {
        pattern: String,
        path: Option<String>,
        include: Option<String>,
        exclude: Option<String>,
        extended: bool,
        ignore_case: bool,
        context: Option<u32>,
    },
    Sed {
        script: String,
        paths: Vec<String>,
        extended: bool,
    },
    /// A program run with piped standard input, `program` and `args` as
    /// they are, no shell between: an MCP server (DESIGN.md §12, MCP
    /// servers). Its input comes as `Input` frames and ends with `Close`;
    /// its output goes up as raw bytes and its standard error as text,
    /// and it is answered when it ends.
    Serve {
        program: String,
        args: Vec<String>,
        workdir: Option<String>,
    },
}

/// A proxied connection's frame (DESIGN.md §10), over the same pipe as
/// calls: the tool host's proxy opens a link and td-agent decides it,
/// then bytes go both ways, each end sending at most `LINK_WINDOW` past
/// what the other has said it `Took`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Link {
    /// Up: the proxy took a connection for `host:port`.
    Open { link: u64, host: String, port: u16 },
    /// Down: td-agent opened it through the egress relay.
    Opened { link: u64 },
    /// Down: td-agent did not, and why.
    Refused { link: u64, why: String },
    /// Either way: bytes, at most `LINK_CHUNK`.
    Bytes { link: u64, data: Vec<u8> },
    /// Either way: this end is done with the link.
    Shut { link: u64 },
    /// Either way: this end delivered `bytes` of the other's.
    Took { link: u64, bytes: u64 },
}

impl Link {
    pub fn id(&self) -> u64 {
        match self {
            Self::Open { link, .. }
            | Self::Opened { link }
            | Self::Refused { link, .. }
            | Self::Bytes { link, .. }
            | Self::Shut { link }
            | Self::Took { link, .. } => *link,
        }
    }

    /// A link's bytes as a binary frame, its other frames as JSON.
    fn encode(&self) -> Vec<u8> {
        let number = |n: u64| Json::Num(n.to_string());
        let json = match self {
            Self::Bytes { link, data } => {
                let mut bytes = Vec::with_capacity(data.len().saturating_add(10));
                bytes.push(BINARY);
                bytes.push(BINARY_BYTES);
                bytes.extend_from_slice(&link.to_be_bytes());
                bytes.extend_from_slice(data);
                return bytes;
            }
            Self::Open { link, host, port } => vec![
                ("link".into(), Json::Str("open".into())),
                ("id".into(), number(*link)),
                ("host".into(), Json::Str(host.clone())),
                ("port".into(), number(u64::from(*port))),
            ],
            Self::Opened { link } => vec![
                ("link".into(), Json::Str("opened".into())),
                ("id".into(), number(*link)),
            ],
            Self::Refused { link, why } => vec![
                ("link".into(), Json::Str("refused".into())),
                ("id".into(), number(*link)),
                ("why".into(), Json::Str(why.clone())),
            ],
            Self::Shut { link } => vec![
                ("link".into(), Json::Str("shut".into())),
                ("id".into(), number(*link)),
            ],
            Self::Took { link, bytes } => vec![
                ("link".into(), Json::Str("took".into())),
                ("id".into(), number(*link)),
                ("bytes".into(), number(*bytes)),
            ],
        };
        Json::Obj(json).to_string().into_bytes()
    }

    /// A binary frame: a link's bytes, within `LINK_CHUNK`.
    fn decode_binary(bytes: &[u8]) -> Result<Self, String> {
        let (Some(&BINARY_BYTES), Some(id), Some(data)) =
            (bytes.get(1), bytes.get(2..10), bytes.get(10..))
        else {
            return Err("a binary frame that is no link's bytes".into());
        };
        if data.is_empty() || data.len() > LINK_CHUNK {
            return Err(format!("a link's bytes are 1 to {LINK_CHUNK}"));
        }
        let mut link = [0u8; 8];
        link.copy_from_slice(id);
        Ok(Self::Bytes {
            link: u64::from_be_bytes(link),
            data: data.to_vec(),
        })
    }

    fn decode_json(value: &Json) -> Result<Self, String> {
        let link = id_of(value, "id")?;
        let kind = value.get("link").and_then(Json::as_str).unwrap_or_default();
        Ok(match kind {
            "open" => {
                let host = value
                    .get("host")
                    .and_then(Json::as_str)
                    .filter(|host| !host.is_empty() && host.len() <= MAX_LINK_HOST)
                    .ok_or("a link's open names no host")?;
                let port = value
                    .get("port")
                    .and_then(Json::as_u64)
                    .and_then(|port| u16::try_from(port).ok())
                    .filter(|port| *port != 0)
                    .ok_or("a link's open names no port")?;
                Self::Open {
                    link,
                    host: host.into(),
                    port,
                }
            }
            "opened" => Self::Opened { link },
            "refused" => Self::Refused {
                link,
                why: value
                    .get("why")
                    .and_then(Json::as_str)
                    .filter(|why| why.len() <= MAX_LINK_WHY)
                    .ok_or("a link's refusal says no why")?
                    .into(),
            },
            "shut" => Self::Shut { link },
            "took" => Self::Took {
                link,
                bytes: id_of(value, "bytes")?,
            },
            other => return Err(format!("no link frame {other:?}")),
        })
    }
}

/// How many bytes one direction of a link has sent that the other end
/// has not yet taken: a sender waits while `LINK_WINDOW` would be passed,
/// until the link closes.
pub struct Credit {
    state: Mutex<(u64, bool)>,
    wake: Condvar,
}

impl Default for Credit {
    fn default() -> Self {
        Self {
            state: Mutex::new((0, false)),
            wake: Condvar::new(),
        }
    }
}

impl Credit {
    /// Takes room for `n` bytes, waiting for it; false once closed.
    pub fn take(&self, n: u64) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        loop {
            if state.1 {
                return false;
            }
            if state.0.saturating_add(n) <= LINK_WINDOW {
                state.0 = state.0.saturating_add(n);
                return true;
            }
            state = match self.wake.wait(state) {
                Ok(state) => state,
                Err(_) => return false,
            };
        }
    }

    /// The other end took `n` bytes.
    pub fn give(&self, n: u64) {
        if let Ok(mut state) = self.state.lock() {
            state.0 = state.0.saturating_sub(n);
        }
        self.wake.notify_all();
    }

    /// No more is sent: a waiting sender is let go.
    pub fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.1 = true;
        }
        self.wake.notify_all();
    }
}

/// From a conversation to its tool host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Down {
    Call {
        id: u64,
        call: Call,
    },
    /// End call `id` early: its process is killed. A call already ended
    /// is nothing.
    Cancel {
        id: u64,
    },
    /// A link's: `Opened`, `Refused`, `Bytes`, `Shut` or `Took`.
    Link(Link),
    /// Bytes for `serve` call `id`'s standard input, at most
    /// `INPUT_CHUNK`, within `INPUT_WINDOW` of what it `Took`.
    Input {
        id: u64,
        data: Vec<u8>,
    },
    /// `serve` call `id`'s standard input ends.
    Close {
        id: u64,
    },
}

/// What a call came to.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Done {
    /// What the model is shown.
    pub text: String,
    /// What the log keeps beyond that: a process's output, its head and
    /// tail (§12).
    pub kept: Option<String>,
    /// The file's digest after a read, write or edit, which the next
    /// replacement of it expects.
    pub digest: Option<String>,
    /// A patch's files: each one written with its digest now, and each
    /// one deleted or moved away with none, which is forgotten.
    pub digests: Vec<(String, Option<String>)>,
}

/// From a tool host to its conversation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Up {
    /// Output call `id`'s process wrote, as it came.
    Output { id: u64, text: String },
    /// Exact process bytes for a review call, without display conversion.
    RawOutput { id: u64, bytes: Vec<u8> },
    /// Call `id` ended: what it came to, or why it was refused.
    Done {
        id: u64,
        outcome: Result<Done, String>,
    },
    /// A link's: `Open`, `Bytes`, `Shut` or `Took`.
    Link(Link),
    /// `serve` call `id`'s program was given `bytes` more of its input.
    Took { id: u64, bytes: u64 },
}

fn opt_str(value: Option<&str>) -> Json {
    value.map_or(Json::Null, |v| Json::Str(v.into()))
}

fn opt_num(value: Option<u64>) -> Json {
    value.map_or(Json::Null, |v| Json::Num(v.to_string()))
}

/// A list of `[path, digest]` pairs, a digest null where none is, at
/// most two for each file a patch may name: untrusted, so bounded.
fn pairs(value: Option<&Json>, what: &str) -> Result<Vec<(String, Option<String>)>, String> {
    let Some(items) = value.and_then(Json::as_arr) else {
        return Err(format!("{what} is not a list"));
    };
    if items.len() > crate::patch::MAX_FILES.saturating_mul(2) {
        return Err(format!("{what} names too many files"));
    }
    items
        .iter()
        .map(|item| match item.as_arr() {
            Some([Json::Str(path), Json::Str(digest)]) => Ok((path.clone(), Some(digest.clone()))),
            Some([Json::Str(path), Json::Null]) => Ok((path.clone(), None)),
            _ => Err(format!("{what} holds something not a [path, digest] pair")),
        })
        .collect()
}

impl Call {
    /// The call's name on the wire: the tool's, as the model calls it,
    /// but for td-agent's own and a background `shell`.
    pub fn tool(&self) -> &'static str {
        match self {
            Self::Read { .. } => "read_file",
            Self::Write { .. } => "write_file",
            Self::Edit { .. } => "edit_file",
            Self::Patch { .. } => "apply_patch",
            Self::Glob { .. } => "glob",
            Self::Shell { .. } => "shell",
            Self::ReviewShell { .. } => "review_shell",
            Self::Background { .. } => "background",
            Self::Grep { .. } => "grep",
            Self::Sed { .. } => "sed",
            Self::Serve { .. } => "serve",
        }
    }

    fn args(&self) -> Json {
        let member = |pairs: Vec<(&str, Json)>| {
            Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };
        match self {
            Self::Read {
                path,
                offset,
                limit,
            } => member(vec![
                ("path", Json::Str(path.clone())),
                ("offset", opt_num(*offset)),
                ("limit", opt_num(*limit)),
            ]),
            Self::Write {
                path,
                content,
                expected,
            } => member(vec![
                ("path", Json::Str(path.clone())),
                ("content", Json::Str(content.clone())),
                ("expected", opt_str(expected.as_deref())),
            ]),
            Self::Edit {
                path,
                old,
                new,
                all,
                expected,
            } => member(vec![
                ("path", Json::Str(path.clone())),
                ("old_string", Json::Str(old.clone())),
                ("new_string", Json::Str(new.clone())),
                ("replace_all", Json::Bool(*all)),
                ("expected", opt_str(expected.as_deref())),
            ]),
            Self::Patch { patch, expected } => member(vec![
                ("patch", Json::Str(patch.clone())),
                (
                    "expected",
                    Json::Arr(
                        expected
                            .iter()
                            .map(|(path, digest)| {
                                Json::Arr(vec![Json::Str(path.clone()), Json::Str(digest.clone())])
                            })
                            .collect(),
                    ),
                ),
            ]),
            Self::Glob { pattern, path } => member(vec![
                ("pattern", Json::Str(pattern.clone())),
                ("path", opt_str(path.as_deref())),
            ]),
            Self::ReviewShell {
                command,
                cargo_args,
                program,
                build_env,
                rust_bin,
                timeout_ms,
                workdir,
                target_dir,
                runner,
                cargo_home,
            } => member(vec![
                ("command", Json::Str(command.clone())),
                (
                    "cargo_args",
                    cargo_args.as_ref().map_or(Json::Null, |args| {
                        Json::Arr(args.iter().cloned().map(Json::Str).collect())
                    }),
                ),
                ("program", opt_str(program.as_deref())),
                ("rust_bin", opt_str(rust_bin.as_deref())),
                (
                    "build_env",
                    Json::Obj(
                        build_env
                            .iter()
                            .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                            .collect(),
                    ),
                ),
                ("timeout_ms", opt_num(*timeout_ms)),
                ("workdir", opt_str(workdir.as_deref())),
                ("target_dir", Json::Str(target_dir.clone())),
                ("runner", opt_str(runner.as_deref())),
                ("cargo_home", opt_str(cargo_home.as_deref())),
            ]),
            Self::Shell {
                command,
                timeout_ms,
                workdir,
            }
            | Self::Background {
                command,
                timeout_ms,
                workdir,
            } => member(vec![
                ("command", Json::Str(command.clone())),
                ("timeout_ms", opt_num(*timeout_ms)),
                ("workdir", opt_str(workdir.as_deref())),
            ]),
            Self::Grep {
                pattern,
                path,
                include,
                exclude,
                extended,
                ignore_case,
                context,
            } => member(vec![
                ("pattern", Json::Str(pattern.clone())),
                ("path", opt_str(path.as_deref())),
                ("include", opt_str(include.as_deref())),
                ("exclude", opt_str(exclude.as_deref())),
                ("extended", Json::Bool(*extended)),
                ("ignore_case", Json::Bool(*ignore_case)),
                ("context", opt_num(context.map(u64::from))),
            ]),
            Self::Sed {
                script,
                paths,
                extended,
            } => member(vec![
                ("script", Json::Str(script.clone())),
                (
                    "paths",
                    Json::Arr(paths.iter().map(|p| Json::Str(p.clone())).collect()),
                ),
                ("extended", Json::Bool(*extended)),
            ]),
            Self::Serve {
                program,
                args,
                workdir,
            } => member(vec![
                ("program", Json::Str(program.clone())),
                (
                    "args",
                    Json::Arr(args.iter().map(|a| Json::Str(a.clone())).collect()),
                ),
                ("workdir", opt_str(workdir.as_deref())),
            ]),
        }
    }

    fn decode(tool: &str, args: &Json) -> Result<Self, String> {
        let text = |name: &str| -> Result<String, String> {
            args.get(name)
                .and_then(Json::as_str)
                .map(String::from)
                .ok_or_else(|| format!("{tool}: no `{name}`"))
        };
        let maybe = |name: &str| -> Result<Option<String>, String> {
            match args.get(name) {
                None | Some(Json::Null) => Ok(None),
                Some(v) => v
                    .as_str()
                    .map(|s| Some(s.to_string()))
                    .ok_or_else(|| format!("{tool}: `{name}` is not a string")),
            }
        };
        let number = |name: &str| -> Result<Option<u64>, String> {
            match args.get(name) {
                None | Some(Json::Null) => Ok(None),
                Some(v) => v
                    .as_u64()
                    .map(Some)
                    .ok_or_else(|| format!("{tool}: `{name}` is not a whole number")),
            }
        };
        let flag = |name: &str| args.get(name).is_some_and(Json::is_true);
        Ok(match tool {
            "review_shell" => Self::ReviewShell {
                command: text("command")?,
                cargo_args: match args.get("cargo_args") {
                    None | Some(Json::Null) => None,
                    Some(value) => {
                        let words = value
                            .as_arr()
                            .ok_or("review cargo arguments are not a list")?;
                        if words.len() > 32 {
                            return Err("too many review cargo arguments".into());
                        }
                        Some(
                            words
                                .iter()
                                .map(|v| {
                                    v.as_str()
                                        .filter(|s| s.len() <= 4096 && !s.contains('\0'))
                                        .map(str::to_string)
                                        .ok_or_else(|| "invalid review cargo argument".to_string())
                                })
                                .collect::<Result<_, _>>()?,
                        )
                    }
                },
                timeout_ms: number("timeout_ms")?,
                workdir: maybe("workdir")?,
                program: maybe("program")?,
                build_env: crate::review_native::decode_environment(args.get("build_env"))?,
                rust_bin: maybe("rust_bin")?,
                target_dir: text("target_dir")?,
                runner: maybe("runner")?,
                cargo_home: maybe("cargo_home")?,
            },
            "read_file" => Self::Read {
                path: text("path")?,
                offset: number("offset")?,
                limit: number("limit")?,
            },
            "write_file" => Self::Write {
                path: text("path")?,
                content: text("content")?,
                expected: maybe("expected")?,
            },
            "edit_file" => Self::Edit {
                path: text("path")?,
                old: text("old_string")?,
                new: text("new_string")?,
                all: flag("replace_all"),
                expected: maybe("expected")?,
            },
            "apply_patch" => Self::Patch {
                patch: text("patch")?,
                expected: pairs(args.get("expected"), "apply_patch: `expected`")?
                    .into_iter()
                    .map(|(path, digest)| {
                        digest
                            .map(|digest| (path, digest))
                            .ok_or_else(|| "apply_patch: an `expected` digest is null".to_string())
                    })
                    .collect::<Result<_, _>>()?,
            },
            "glob" => Self::Glob {
                pattern: text("pattern")?,
                path: maybe("path")?,
            },
            "shell" => Self::Shell {
                command: text("command")?,
                timeout_ms: number("timeout_ms")?,
                workdir: maybe("workdir")?,
            },
            "background" => Self::Background {
                command: text("command")?,
                timeout_ms: number("timeout_ms")?,
                workdir: maybe("workdir")?,
            },
            "grep" => Self::Grep {
                pattern: text("pattern")?,
                path: maybe("path")?,
                include: maybe("include")?,
                exclude: maybe("exclude")?,
                extended: flag("extended"),
                ignore_case: flag("ignore_case"),
                context: number("context")?.map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
            },
            "sed" => Self::Sed {
                script: text("script")?,
                paths: args
                    .get("paths")
                    .and_then(Json::as_arr)
                    .ok_or_else(|| format!("{tool}: no `paths`"))?
                    .iter()
                    .map(|p| {
                        p.as_str()
                            .map(String::from)
                            .ok_or_else(|| format!("{tool}: a path is not a string"))
                    })
                    .collect::<Result<_, _>>()?,
                extended: flag("extended"),
            },
            "serve" => {
                let word = |word: &str| {
                    if word.is_empty() || word.len() > MAX_SERVE_WORD || word.contains('\0') {
                        Err(format!(
                            "{tool}: a word is empty, past {MAX_SERVE_WORD} bytes or holds a NUL"
                        ))
                    } else {
                        Ok(word.to_string())
                    }
                };
                let words = args
                    .get("args")
                    .and_then(Json::as_arr)
                    .ok_or_else(|| format!("{tool}: no `args`"))?;
                if words.len() > MAX_SERVE_ARGS {
                    return Err(format!("{tool}: more than {MAX_SERVE_ARGS} arguments"));
                }
                Self::Serve {
                    program: word(&text("program")?)?,
                    args: words
                        .iter()
                        .map(|a| {
                            a.as_str()
                                .ok_or_else(|| format!("{tool}: an argument is not a string"))
                                .and_then(|a| {
                                    // An argument may be empty; only the
                                    // program may not.
                                    if a.is_empty() {
                                        Ok(String::new())
                                    } else {
                                        word(a)
                                    }
                                })
                        })
                        .collect::<Result<_, _>>()?,
                    workdir: maybe("workdir")?,
                }
            }
            other => return Err(format!("no tool {other:?}")),
        })
    }
}

fn id_of(value: &Json, name: &str) -> Result<u64, String> {
    value
        .get(name)
        .and_then(Json::as_u64)
        .ok_or_else(|| format!("no `{name}` id"))
}

impl Down {
    pub fn encode(&self) -> Vec<u8> {
        let json = match self {
            Self::Call { id, call } => Json::Obj(vec![
                ("call".into(), Json::Num(id.to_string())),
                ("tool".into(), Json::Str(call.tool().into())),
                ("args".into(), call.args()),
            ]),
            Self::Cancel { id } => Json::Obj(vec![("cancel".into(), Json::Num(id.to_string()))]),
            Self::Link(link) => return link.encode(),
            Self::Input { id, data } => {
                let mut bytes = Vec::with_capacity(data.len().saturating_add(10));
                bytes.push(BINARY);
                bytes.push(BINARY_INPUT);
                bytes.extend_from_slice(&id.to_be_bytes());
                bytes.extend_from_slice(data);
                return bytes;
            }
            Self::Close { id } => Json::Obj(vec![("close".into(), Json::from(*id))]),
        };
        json.to_string().into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.first() == Some(&BINARY) {
            if bytes.get(1) == Some(&BINARY_INPUT) {
                let (Some(id), Some(data)) = (bytes.get(2..10), bytes.get(10..)) else {
                    return Err("an input frame with no call".into());
                };
                if data.is_empty() || data.len() > INPUT_CHUNK {
                    return Err(format!("an input frame's bytes are 1 to {INPUT_CHUNK}"));
                }
                let mut call = [0u8; 8];
                call.copy_from_slice(id);
                return Ok(Self::Input {
                    id: u64::from_be_bytes(call),
                    data: data.to_vec(),
                });
            }
            return Link::decode_binary(bytes).map(Self::Link);
        }
        let value = td_json::parse_slice(bytes).map_err(|e| e.to_string())?;
        if value.get("link").is_some() {
            return match Link::decode_json(&value)? {
                Link::Open { .. } => Err("an open goes up, not down".into()),
                link => Ok(Self::Link(link)),
            };
        }
        if value.get("cancel").is_some() {
            return Ok(Self::Cancel {
                id: id_of(&value, "cancel")?,
            });
        }
        if value.get("close").is_some() {
            return Ok(Self::Close {
                id: id_of(&value, "close")?,
            });
        }
        let id = id_of(&value, "call")?;
        let tool = value
            .get("tool")
            .and_then(Json::as_str)
            .ok_or("a call names no tool")?;
        let args = value.get("args").ok_or("a call has no arguments")?;
        Ok(Self::Call {
            id,
            call: Call::decode(tool, args)?,
        })
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 15])
        .map(|digit| {
            char::from(if digit < 10 {
                b'0' + digit
            } else {
                b'a' + digit - 10
            })
        })
        .collect()
}

impl Up {
    pub fn encode(&self) -> Vec<u8> {
        let json = match self {
            Self::Output { id, text } => Json::Obj(vec![
                ("output".into(), Json::Num(id.to_string())),
                ("text".into(), Json::Str(text.clone())),
            ]),
            Self::RawOutput { id, bytes } => Json::Obj(vec![
                ("output_raw".into(), Json::from(*id)),
                ("hex".into(), Json::Str(encode_hex(bytes))),
            ]),
            Self::Done { id, outcome } => {
                let mut pairs = vec![("done".into(), Json::Num(id.to_string()))];
                match outcome {
                    Ok(done) => {
                        pairs.push(("text".into(), Json::Str(done.text.clone())));
                        pairs.push(("kept".into(), opt_str(done.kept.as_deref())));
                        pairs.push(("digest".into(), opt_str(done.digest.as_deref())));
                        if !done.digests.is_empty() {
                            pairs.push((
                                "digests".into(),
                                Json::Arr(
                                    done.digests
                                        .iter()
                                        .map(|(path, digest)| {
                                            Json::Arr(vec![
                                                Json::Str(path.clone()),
                                                opt_str(digest.as_deref()),
                                            ])
                                        })
                                        .collect(),
                                ),
                            ));
                        }
                    }
                    Err(why) => pairs.push(("error".into(), Json::Str(why.clone()))),
                }
                Json::Obj(pairs)
            }
            Self::Link(link) => return link.encode(),
            Self::Took { id, bytes } => Json::Obj(vec![
                ("took".into(), Json::from(*id)),
                ("bytes".into(), Json::from(*bytes)),
            ]),
        };
        json.to_string().into_bytes()
    }

    /// A reply, read as the untrusted data it is: well formed or refused.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.first() == Some(&BINARY) {
            return Link::decode_binary(bytes).map(Self::Link);
        }
        let value = td_json::parse_slice(bytes).map_err(|e| e.to_string())?;
        if value.get("link").is_some() {
            return match Link::decode_json(&value)? {
                Link::Opened { .. } | Link::Refused { .. } => {
                    Err("an opening's answer goes down, not up".into())
                }
                link => Ok(Self::Link(link)),
            };
        }
        let text = |name: &str| value.get(name).and_then(Json::as_str).map(String::from);
        if value.get("took").is_some() {
            return Ok(Self::Took {
                id: id_of(&value, "took")?,
                bytes: id_of(&value, "bytes")?,
            });
        }
        if value.get("output_raw").is_some() {
            let hex = value
                .get("hex")
                .and_then(Json::as_str)
                .ok_or("raw output has no hex bytes")?;
            if hex.len() > OUTPUT_CHUNK.saturating_mul(2) || !hex.len().is_multiple_of(2) {
                return Err("raw output exceeds its frame bound or has an odd hex length".into());
            }
            let digit = |byte: u8| match byte {
                b'0'..=b'9' => Ok(byte - b'0'),
                b'a'..=b'f' => Ok(byte - b'a' + 10),
                _ => Err("raw output has an invalid hex digit".to_string()),
            };
            let bytes = hex
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    let high = digit(*pair.first().ok_or("missing high hex digit")?)?;
                    let low = digit(*pair.get(1).ok_or("missing low hex digit")?)?;
                    Ok((high << 4) | low)
                })
                .collect::<Result<Vec<_>, String>>()?;
            return Ok(Self::RawOutput {
                id: id_of(&value, "output_raw")?,
                bytes,
            });
        }
        if value.get("output").is_some() {
            return Ok(Self::Output {
                id: id_of(&value, "output")?,
                text: text("text").ok_or("output with no text")?,
            });
        }
        let id = id_of(&value, "done")?;
        let outcome = match text("error") {
            Some(why) => Err(why),
            None => Ok(Done {
                text: text("text").ok_or("a reply with no text")?,
                kept: text("kept"),
                digest: text("digest"),
                digests: match value.get("digests") {
                    None => Vec::new(),
                    digests => pairs(digests, "a reply's `digests`")?,
                },
            }),
        };
        Ok(Self::Done { id, outcome })
    }
}

/// A conversation's end of its tool host: calls go down, replies come up
/// on a thread that reads them, and only replies to calls in flight are
/// passed on.
pub struct Client {
    admission: td_alloc::Alloc,
    writer: Arc<crate::egress::Pipe>,
    replies: Receiver<Result<Up, String>>,
    next: u64,
    open: BTreeSet<u64>,
    /// Each `serve` call's input sent and not yet `Took`, from its call
    /// until its input closes or it ends; the reader thread lowers it as
    /// each `Took` arrives, behind whatever replies came before it.
    unread: Arc<Mutex<std::collections::BTreeMap<u64, u64>>>,
    child: Option<Child>,
    /// A jailed host's spec, removed with it, and the tail of td-jail's
    /// own diagnostics (crate::jail), or of an unjailed host's own
    /// standard error.
    spec: Option<PathBuf>,
    diagnostic: Option<Arc<Tail>>,
    /// An unjailed host's channel, shut when it is dropped, so that it
    /// cancels its calls and ends them before it is killed (DESIGN.md §8,
    /// Unconfined workspaces).
    channel: Option<std::os::unix::net::UnixStream>,
    /// A failure has waited for td-jail's account once; later ones do not.
    waited: bool,
}

/// How long a failure waits for td-jail to finish saying why.
const FAILURE_WAIT: Duration = Duration::from_secs(2);
/// How long dropping a jailed host waits for its instance to let go of
/// the channel, and an unjailed one for its host to end its calls.
const DROP_WAIT: Duration = Duration::from_secs(5);
/// How often a dropped unjailed host is looked at while it ends.
const UNJAILED_POLL: Duration = Duration::from_millis(10);

fn append_detail(
    admission: &td_alloc::Alloc,
    reason: &mut String,
    prefix: &str,
    detail: &str,
) -> bool {
    // Keep the original diagnostic intact if there is no room for its suffix.
    if td_alloc::reserve_string_in(admission, reason, prefix.len().saturating_add(detail.len()))
        .is_ok()
    {
        let _ = td_alloc::push_str_in(admission, reason, prefix);
        let _ = td_alloc::push_str_in(admission, reason, detail);
        true
    } else {
        false
    }
}

pub(crate) fn with_root_log(admission: &td_alloc::Alloc, mut reason: String) -> String {
    append_detail(
        admission,
        &mut reason,
        "; root's launch log: ",
        crate::intake::LOG,
    );
    reason
}

impl Client {
    /// Speaks to a tool host over `reader` and `writer`, with no links:
    /// a link the host opens is refused.
    pub fn over(reader: impl Read + Send + 'static, writer: impl Write + Send + 'static) -> Self {
        Self::linked(reader, writer, None)
    }

    /// Speaks to a tool host over `reader` and `writer`, its links judged
    /// and opened as `linked` says (DESIGN.md §10), or refused without one.
    pub fn linked(
        mut reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        linked: Option<crate::egress::Linked>,
    ) -> Self {
        let writer = crate::egress::Pipe::new(writer, crate::egress::PIPE_WRITE);
        let links = crate::egress::Links::new(linked, Arc::clone(&writer));
        // Bounded, so a tool host that floods is held at the pipe, not in
        // this process's memory.
        let (send, replies) = mpsc::sync_channel(REPLY_QUEUE);
        let unread: Arc<Mutex<std::collections::BTreeMap<u64, u64>>> = Arc::default();
        let took = Arc::clone(&unread);
        std::thread::spawn(move || {
            loop {
                let reply = match frame::read(&mut reader) {
                    Ok(None) => break,
                    Ok(Some(bytes)) => Up::decode(&bytes),
                    Err(e) => {
                        let _ = send.send(Err(format!("the tool host: {e}")));
                        break;
                    }
                };
                // A link's frame is never a call's reply, and never waits
                // for the conversation to take one.
                let reply = match reply {
                    Ok(Up::Link(link)) => {
                        links.up(link);
                        continue;
                    }
                    // Nor is a serve call's credit, which frees its input
                    // as it arrives. One for a call whose input closed, or
                    // that ended (its writer is the tool host's to let go
                    // later), finds no entry and is nothing.
                    Ok(Up::Took { id, bytes }) => {
                        if let Ok(mut unread) = took.lock() {
                            if let Some(left) = unread.get_mut(&id) {
                                *left = left.saturating_sub(bytes);
                            }
                        }
                        continue;
                    }
                    other => other,
                };
                if send.send(reply).is_err() {
                    break;
                }
            }
            links.close_all();
        });
        Self {
            admission: td_alloc::Alloc::UNLIMITED,
            writer,
            replies,
            next: 1,
            open: BTreeSet::new(),
            unread,
            child: None,
            spec: None,
            diagnostic: None,
            waited: false,
            channel: None,
        }
    }

    /// This client with the jail instance it speaks to, killed when the
    /// client is dropped, and that instance's spec and diagnostics.
    pub(crate) fn owning(mut self, child: Child, spec: PathBuf, diagnostic: Arc<Tail>) -> Self {
        self.child = Some(child);
        self.spec = Some(spec);
        self.diagnostic = Some(diagnostic);
        self
    }

    /// `owning`, for an unconfined workspace's tool host (DESIGN.md §8),
    /// which has no spec: `diagnostic` is its own standard error, and
    /// `channel` its end of the stream, shut first when it is dropped.
    pub(crate) fn owning_unjailed(
        mut self,
        child: Child,
        diagnostic: Arc<Tail>,
        channel: std::os::unix::net::UnixStream,
    ) -> Self {
        self.child = Some(child);
        self.diagnostic = Some(diagnostic);
        self.channel = Some(channel);
        self
    }

    pub(crate) fn owning_root(
        mut self,
        admission: td_alloc::Alloc,
        channel: std::os::unix::net::UnixStream,
    ) -> Self {
        self.admission = admission;
        self.channel = Some(channel);
        self
    }

    /// What td-jail, or an unjailed host, has said so far, when it said
    /// anything.
    pub fn diagnostic(&self) -> Option<String> {
        self.diagnostic.as_ref()?.text(Duration::ZERO)
    }

    /// `what` went wrong with the host; for a jailed one, with what td-jail
    /// said and how it ended, the first failure giving it a moment to
    /// finish both.
    fn failed(&mut self, what: String) -> String {
        if self.channel.is_some() && self.child.is_none() {
            return with_root_log(&self.admission, what);
        }
        let Some(tail) = &self.diagnostic else {
            return what;
        };
        let wait = if self.waited {
            Duration::ZERO
        } else {
            FAILURE_WAIT
        };
        self.waited = true;
        let mut why = what;
        if let Some(said) = tail.text(wait) {
            if !append_detail(&self.admission, &mut why, ": ", &said) {
                return why;
            }
        }
        let ended = self
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten());
        if let Some(status) = ended {
            let who = if self.spec.is_some() {
                "td-jail"
            } else {
                "the tool host"
            };
            let mut bytes = [0; 128];
            if let Ok(detail) = td_alloc::format_into(&mut bytes, format_args!(" ({who} {status})"))
            {
                append_detail(&self.admission, &mut why, "", detail);
            }
        }
        why
    }

    /// Starts `program tool-host` over its standard input and output, for
    /// `roots` with td-txt at `txt`. Only tests start one this way; a
    /// conversation's goes through the launch of §8.
    pub fn spawn(program: &Path, roots: &[PathBuf], txt: Option<&Path>) -> Result<Self, String> {
        let mut command = Command::new(program);
        command.arg("tool-host");
        if let Some(txt) = txt {
            command.arg("--txt").arg(txt);
        }
        for root in roots {
            command.arg("--root").arg(root);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("the tool host: {e}"))?;
        let stdin: ChildStdin = child.stdin.take().ok_or("the tool host has no input")?;
        let stdout = child.stdout.take().ok_or("the tool host has no output")?;
        let mut client = Self::over(stdout, stdin);
        client.child = Some(child);
        Ok(client)
    }

    /// Sends `call`, returning its id.
    pub fn call(&mut self, call: Call) -> Result<u64, String> {
        let id = self.next;
        self.next = self.next.saturating_add(1);
        let serve = matches!(call, Call::Serve { .. });
        let sent = self.write(&Down::Call { id, call }.encode());
        sent.map_err(|e| self.failed(format!("the tool host: {e}")))?;
        self.open.insert(id);
        if serve {
            if let Ok(mut unread) = self.unread.lock() {
                unread.insert(id, 0);
            }
        }
        Ok(id)
    }

    /// Asks for call `id` to end early.
    pub fn cancel(&mut self, id: u64) -> Result<(), String> {
        let sent = self.write(&Down::Cancel { id }.encode());
        sent.map_err(|e| self.failed(format!("the tool host: {e}")))
    }

    /// Sends as much of `data` to `serve` call `id`'s input as its window
    /// has room for: how many bytes went, none while the program has not
    /// taken what it was given (DESIGN.md §12, MCP servers). It never
    /// waits for credit, only, as every frame does, for the pipe; the rest
    /// is the caller's to send once replies are read, since a `Took` comes
    /// behind the replies before it. Refused for a call that is not a
    /// running `serve` call with its input open.
    pub fn input(&mut self, id: u64, data: &[u8]) -> Result<usize, String> {
        let mut sent = 0;
        while sent < data.len() {
            let piece = {
                let mut unread = self
                    .unread
                    .lock()
                    .map_err(|_| "the input's credit is broken")?;
                let Some(left) = unread.get_mut(&id).filter(|_| self.open.contains(&id)) else {
                    return Err(format!("call {id} is no serve call with its input open"));
                };
                let room = INPUT_WINDOW.saturating_sub(*left);
                let rest = data.get(sent..).unwrap_or_default();
                let size = rest
                    .len()
                    .min(INPUT_CHUNK)
                    .min(usize::try_from(room).unwrap_or(INPUT_CHUNK));
                *left = left.saturating_add(size as u64);
                rest.get(..size).unwrap_or_default().to_vec()
            };
            if piece.is_empty() {
                break;
            }
            let size = piece.len();
            let written = self.write(&Down::Input { id, data: piece }.encode());
            written.map_err(|e| self.failed(format!("the tool host: {e}")))?;
            sent += size;
        }
        Ok(sent)
    }

    /// Ends `serve` call `id`'s input; no more is taken for it.
    pub fn close_input(&mut self, id: u64) -> Result<(), String> {
        let open = self
            .unread
            .lock()
            .ok()
            .and_then(|mut unread| unread.remove(&id))
            .is_some();
        if !open || !self.open.contains(&id) {
            return Err(format!("call {id} is no serve call with its input open"));
        }
        let sent = self.write(&Down::Close { id }.encode());
        sent.map_err(|e| self.failed(format!("the tool host: {e}")))
    }

    /// Writes one frame down, the links' frames waiting their turn.
    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        self.writer.frame(bytes)
    }

    /// The next reply to a call in flight, waiting at most `wait`; none when
    /// none came. An error means the tool host is gone or spoke nonsense,
    /// and every call in flight is lost.
    pub fn next_reply(&mut self, wait: Duration) -> Option<Result<Up, String>> {
        // One deadline, so replies that are dropped do not stretch the wait.
        let deadline = Instant::now().checked_add(wait);
        loop {
            let left = deadline.map_or(wait, |at| at.saturating_duration_since(Instant::now()));
            let reply = match self.replies.recv_timeout(left) {
                Ok(reply) => reply,
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) if self.open.is_empty() => return None,
                Err(RecvTimeoutError::Disconnected) => {
                    let why = "the tool host ended with calls in flight".into();
                    return Some(Err(self.failed(why)));
                }
            };
            match reply {
                Ok(Up::Output { id, .. } | Up::RawOutput { id, .. })
                    if !self.open.contains(&id) =>
                {
                    continue
                }
                Ok(Up::Done { id, .. }) if !self.open.remove(&id) => continue,
                Ok(Up::Done { id, .. }) => {
                    if let Ok(mut unread) = self.unread.lock() {
                        unread.remove(&id);
                    }
                    return Some(reply);
                }
                Err(e) => return Some(Err(self.failed(e))),
                other => return Some(other),
            }
        }
    }

    /// The calls sent and not ended.
    pub fn in_flight(&self) -> usize {
        self.open.len()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let (Some(channel), None) = (self.channel.as_ref(), self.child.as_ref()) {
            // Root observes this independently of the entry's reader.
            // Keep reading until root has reaped the helper and closed
            // its copy, bounded as a local jail's teardown is.
            let _ = channel.shutdown(std::net::Shutdown::Write);
            let deadline = Instant::now() + DROP_WAIT;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                if self.replies.recv_timeout(left).is_err() {
                    break;
                }
            }
            let _ = channel.shutdown(std::net::Shutdown::Both);
        }
        // An unjailed host has no instance to take its commands down: told
        // of the end by its channel, it cancels them itself, and is killed
        // only if it has not ended within the wait.
        if let (Some(channel), Some(child)) = (self.channel.as_ref(), self.child.as_mut()) {
            let _ = channel.shutdown(std::net::Shutdown::Both);
            let deadline = Instant::now().checked_add(DROP_WAIT);
            while matches!(child.try_wait(), Ok(None))
                && deadline.is_some_and(|at| Instant::now() < at)
            {
                std::thread::sleep(UNJAILED_POLL);
            }
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(spec) = &self.spec {
            let _ = std::fs::remove_file(spec);
            // Killing td-jail's outer process takes the instance down
            // through each stage's parent-death signal. Its stage 2 and
            // tool host hold the channel's other end until they are gone,
            // so the reader's end of it is the instance's.
            let deadline = Instant::now().checked_add(DROP_WAIT);
            while let Some(left) = deadline.map(|at| at.saturating_duration_since(Instant::now())) {
                if left.is_zero() || self.replies.recv_timeout(left).is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    #[test]
    fn launch_log_preserves_the_reason_when_growth_is_denied() {
        td_alloc::with_reservation_limit(0, || {
            let reason = "connection closed";
            let full = format!("{reason}; root's launch log: {}", crate::intake::LOG);
            assert_eq!(
                with_root_log(&td_alloc::Alloc::new(0), reason.into()),
                reason
            );
            assert_eq!(with_root_log(&td_alloc::Alloc::new(1), reason.into()), full);
            let mut spare = String::with_capacity(full.len());
            spare.push_str(reason);
            assert_eq!(with_root_log(&td_alloc::Alloc::new(0), spare), full);
        });
    }

    /// Every link frame crosses whole, each in its direction, a link's
    /// bytes as a binary frame; the wrong direction's, bytes past
    /// `LINK_CHUNK` or none, and an open with no host or port are refused.
    #[test]
    fn link_frames_round_trip_each_its_way() {
        let ups = [
            Link::Open {
                link: 7,
                host: "static.crates.io".into(),
                port: 443,
            },
            Link::Bytes {
                link: u64::MAX,
                data: vec![0, 1, 2, b'{'],
            },
            Link::Shut { link: 3 },
            Link::Took {
                link: 3,
                bytes: 1 << 40,
            },
        ];
        for link in ups {
            let bytes = Up::Link(link.clone()).encode();
            assert_eq!(Up::decode(&bytes), Ok(Up::Link(link.clone())), "{link:?}");
        }
        let downs = [
            Link::Opened { link: 7 },
            Link::Refused {
                link: 7,
                why: "not on the allowlist".into(),
            },
            Link::Bytes {
                link: 9,
                data: vec![b'x'; LINK_CHUNK],
            },
            Link::Shut { link: 9 },
            Link::Took { link: 9, bytes: 5 },
        ];
        for link in downs {
            let bytes = Down::Link(link.clone()).encode();
            assert_eq!(
                Down::decode(&bytes),
                Ok(Down::Link(link.clone())),
                "{link:?}"
            );
        }
        assert_eq!(
            Up::Link(Link::Bytes {
                link: 1,
                data: b"a".to_vec()
            })
            .encode(),
            [0, 1, 0, 0, 0, 0, 0, 0, 0, 1, b'a']
        );
        let opened = Down::Link(Link::Opened { link: 1 }).encode();
        assert!(Up::decode(&opened).is_err());
        let open = Up::Link(Link::Open {
            link: 1,
            host: "h".into(),
            port: 1,
        })
        .encode();
        assert!(Down::decode(&open).is_err());
        for bad in [
            vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 1],
            vec![0, 2, 0, 0, 0, 0, 0, 0, 0, 1, b'a'],
            vec![0, 1, 0, 0],
            [
                vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 1],
                vec![b'x'; LINK_CHUNK + 1],
            ]
            .concat(),
            br#"{"link":"open","id":1,"host":"","port":443}"#.to_vec(),
            br#"{"link":"open","id":1,"host":"h","port":0}"#.to_vec(),
            br#"{"link":"open","id":1,"host":"h","port":65536}"#.to_vec(),
            br#"{"link":"open","id":1,"port":443}"#.to_vec(),
            br#"{"link":"wave","id":1}"#.to_vec(),
            br#"{"link":"shut"}"#.to_vec(),
        ] {
            assert!(Up::decode(&bad).is_err(), "{bad:?}");
        }
        let long = format!(
            r#"{{"link":"open","id":1,"host":"{}","port":443}}"#,
            "h".repeat(MAX_LINK_HOST + 1)
        );
        assert!(Up::decode(long.as_bytes()).is_err());
    }

    /// A sender waits while the window would be passed, goes on when the
    /// other end takes, and is let go when the link closes.
    #[test]
    fn credit_holds_a_sender_to_the_window() {
        let credit = Arc::new(Credit::default());
        assert!(credit.take(LINK_WINDOW));
        let (tell, told) = mpsc::channel();
        let waiting = Arc::clone(&credit);
        std::thread::spawn(move || {
            let _ = tell.send(waiting.take(1));
        });
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        credit.give(1);
        assert_eq!(told.recv_timeout(Duration::from_secs(5)), Ok(true));
        let (tell, told) = mpsc::channel();
        let waiting = Arc::clone(&credit);
        std::thread::spawn(move || {
            let _ = tell.send(waiting.take(1));
        });
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        credit.close();
        assert_eq!(told.recv_timeout(Duration::from_secs(5)), Ok(false));
        assert!(!credit.take(0));
    }

    /// A `serve` call, its input, its input's end and its credit cross
    /// each its way, the input as a binary frame; the wrong direction's,
    /// input past `INPUT_CHUNK` or none, and a call past its bounds are
    /// refused (DESIGN.md §12, MCP servers).
    #[test]
    fn serve_frames_round_trip_each_its_way() {
        let call = Call::Serve {
            program: "/bin/server".into(),
            args: vec!["--stdio".into(), String::new()],
            workdir: Some("/w".into()),
        };
        assert_eq!(Call::decode(call.tool(), &call.args()).unwrap(), call);
        let downs = [
            Down::Call { id: 3, call },
            Down::Input {
                id: u64::MAX,
                data: b"{\"jsonrpc\":\"2.0\"}\n".to_vec(),
            },
            Down::Close { id: 3 },
        ];
        for down in downs {
            assert_eq!(Down::decode(&down.encode()).unwrap(), down);
        }
        let input = Down::Input {
            id: 3,
            data: vec![b'x'],
        }
        .encode();
        assert_eq!(input.first(), Some(&BINARY));
        assert!(Up::decode(&input).is_err());
        let up = Up::Took { id: 3, bytes: 9 };
        assert_eq!(Up::decode(&up.encode()).unwrap(), up);
        assert!(Down::decode(&up.encode()).is_err());
        for data in [Vec::new(), vec![b'x'; INPUT_CHUNK + 1]] {
            let mut frame = vec![BINARY, BINARY_INPUT];
            frame.extend_from_slice(&3u64.to_be_bytes());
            frame.extend_from_slice(&data);
            assert!(Down::decode(&frame).is_err());
        }
        let serve = |program: &str, args: Vec<String>| Down::Call {
            id: 1,
            call: Call::Serve {
                program: program.into(),
                args,
                workdir: None,
            },
        };
        for bad in [
            serve("", Vec::new()),
            serve("a\0b", Vec::new()),
            serve(&"p".repeat(MAX_SERVE_WORD + 1), Vec::new()),
            serve("p", vec!["a".into(); MAX_SERVE_ARGS + 1]),
            serve("p", vec!["a".repeat(MAX_SERVE_WORD + 1)]),
        ] {
            assert!(Down::decode(&bad.encode()).is_err(), "{bad:?}");
        }
    }

    /// A serve call's input goes as far as its window, without waiting,
    /// and the rest once the tool host says the program took it; input
    /// to no call in flight is refused.
    #[test]
    fn input_goes_as_far_as_its_window() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = Client::over(ours.try_clone().unwrap(), ours);
        let mut host_side = theirs.try_clone().unwrap();
        // The host's side read from the start, as a tool host reads.
        let (frames, downs) = mpsc::channel();
        let mut reader = theirs;
        std::thread::spawn(move || {
            while let Ok(Some(bytes)) = frame::read(&mut reader) {
                if frames.send(Down::decode(&bytes).unwrap()).is_err() {
                    return;
                }
            }
        });
        let id = client
            .call(Call::Serve {
                program: "p".into(),
                args: Vec::new(),
                workdir: None,
            })
            .unwrap();
        assert!(client.input(id + 1, b"x").is_err());
        let data = vec![b'x'; INPUT_WINDOW as usize + 10];
        assert_eq!(client.input(id, &data).unwrap(), INPUT_WINDOW as usize);
        assert_eq!(client.input(id, b"more").unwrap(), 0);
        // The host's account of what the program took frees that much,
        // though nobody reads the client's replies.
        // Room short of a chunk sends what fits.
        frame::write(&mut host_side, &Up::Took { id, bytes: 100 }.encode()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut sent = 0;
        while sent == 0 && Instant::now() < deadline {
            sent = client.input(id, &data).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(sent, 100);
        client.close_input(id).unwrap();
        // No more goes once the input is closed, nor to a call that is
        // no serve call.
        assert!(client.input(id, b"x").is_err());
        assert!(client.close_input(id).is_err());
        let shell = client
            .call(Call::Shell {
                command: "true".into(),
                timeout_ms: None,
                workdir: None,
            })
            .unwrap();
        assert!(client.input(shell, b"x").is_err());
        // What the host read: the call, its input whole and in order, and
        // the end of it.
        let mut read = 0;
        loop {
            match downs.recv_timeout(Duration::from_secs(5)).unwrap() {
                Down::Input { id: of, data } if of == id => read += data.len(),
                Down::Close { id: of } if of == id => break,
                Down::Call { .. } => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(read, INPUT_WINDOW as usize + 100);
    }

    #[test]
    fn a_patch_and_its_digests_round_trip() {
        let call = Call::Patch {
            patch: "*** Begin Patch\n*** Delete File: /w/a\n*** End Patch\n".into(),
            expected: vec![("/w/a".into(), "d1".into())],
        };
        assert_eq!(Call::decode(call.tool(), &call.args()).unwrap(), call);
        let up = Up::Done {
            id: 7,
            outcome: Ok(Done {
                text: "applied".into(),
                digests: vec![("/w/a".into(), None), ("/w/b".into(), Some("d2".into()))],
                ..Done::default()
            }),
        };
        assert_eq!(Up::decode(&up.encode()).unwrap(), up);
        // A reply from before patches has none; a malformed list is refused.
        let old = br#"{"done":7,"text":"x","kept":null,"digest":null}"#;
        assert!(matches!(
            Up::decode(old).unwrap(),
            Up::Done { outcome: Ok(Done { digests, .. }), .. } if digests.is_empty()
        ));
        let bad = br#"{"done":7,"text":"x","digests":[["/w/a",3]]}"#;
        assert!(Up::decode(bad).is_err());
    }

    #[test]
    fn calls_and_replies_round_trip() {
        let calls = [
            Call::Read {
                path: "/w/a".into(),
                offset: Some(3),
                limit: None,
            },
            Call::Write {
                path: "/w/a".into(),
                content: "x\n\"y\"".into(),
                expected: Some("ab".into()),
            },
            Call::Edit {
                path: "/w/a".into(),
                old: "a".into(),
                new: "b".into(),
                all: true,
                expected: None,
            },
            Call::Glob {
                pattern: "**/*.rs".into(),
                path: None,
            },
            Call::Shell {
                command: "ls".into(),
                timeout_ms: Some(5),
                workdir: Some("/w".into()),
            },
            Call::Background {
                command: "make".into(),
                timeout_ms: None,
                workdir: Some("/w".into()),
            },
            Call::Grep {
                pattern: "x".into(),
                path: None,
                include: Some("*.rs".into()),
                exclude: None,
                extended: true,
                ignore_case: false,
                context: Some(2),
            },
            Call::Sed {
                script: "s/a/b/".into(),
                paths: vec!["/w/a".into()],
                extended: false,
            },
        ];
        for (n, call) in calls.into_iter().enumerate() {
            let down = Down::Call { id: n as u64, call };
            assert_eq!(Down::decode(&down.encode()).unwrap(), down);
        }
        let cancel = Down::Cancel { id: 9 };
        assert_eq!(Down::decode(&cancel.encode()).unwrap(), cancel);
        for up in [
            Up::RawOutput {
                id: 1,
                bytes: vec![0, 255, 195, 169],
            },
            Up::Output {
                id: 1,
                text: "out\n".into(),
            },
            Up::Done {
                id: 1,
                outcome: Ok(Done {
                    text: "t".into(),
                    kept: Some("k".into()),
                    digest: None,
                    digests: Vec::new(),
                }),
            },
            Up::Done {
                id: 2,
                outcome: Err("no".into()),
            },
        ] {
            assert_eq!(Up::decode(&up.encode()).unwrap(), up);
        }
        for bad in [
            br#"{"output_raw":1,"hex":"0"}"#.as_slice(),
            br#"{"output_raw":1,"hex":"zz"}"#,
            br#"{"output_raw":1}"#,
        ] {
            assert!(Up::decode(bad).is_err());
        }
        let large = Json::Obj(vec![
            ("output_raw".into(), Json::from(1u64)),
            ("hex".into(), Json::Str("00".repeat(OUTPUT_CHUNK + 1))),
        ]);
        assert!(Up::decode(large.to_string().as_bytes()).is_err());
        assert!(Up::decode(b"{\"done\":\"x\"}").is_err());
        assert!(Up::decode(b"{\"done\":1}").is_err());
        assert!(Down::decode(br#"{"call":1,"tool":"rm","args":{}}"#)
            .unwrap_err()
            .contains("no tool"));
    }

    /// A reply for a call the client did not make, or made and saw end, is
    /// dropped: the tool host is not taken at its word.
    #[test]
    fn replies_to_no_call_in_flight_are_dropped() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut client = Client::over(ours.try_clone().unwrap(), ours);
        let id = client
            .call(Call::Glob {
                pattern: "*".into(),
                path: None,
            })
            .unwrap();
        let mut host = theirs;
        let done = |id| Up::Done {
            id,
            outcome: Err("x".into()),
        };
        for up in [
            Up::Output {
                id: 77,
                text: "forged".into(),
            },
            Up::RawOutput {
                id: 77,
                bytes: vec![255],
            },
            done(77),
            done(id),
            done(id),
        ] {
            frame::write(&mut host, &up.encode()).unwrap();
        }
        let first = client.next_reply(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(first, done(id));
        assert!(client.next_reply(Duration::from_millis(100)).is_none());
        assert_eq!(client.in_flight(), 0);
        let _ = Down::decode(&frame::read(&mut host).unwrap().unwrap()).unwrap();
    }
}
