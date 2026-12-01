//! td-db-server: create, serve and grow a td-db store (DESIGN.md §3,
//! §16), and ask a serving one over its admin socket.
//!
//! ```text
//! td-db-server create --store FILE [--size N] [--log N] [--schema FILE]
//! td-db-server serve --store FILE --run DIR --config FILE
//! td-db-server grow --store FILE --to N
//! td-db-server stats --run DIR
//! td-db-server stop --run DIR
//! td-db-server prepare --run DIR --schema FILE
//! td-db-server begin|activate|cancel --run DIR
//! ```
//!
//! Sizes are bytes, or with a `K`, `M` or `G` suffix. Exit status: 0
//! done (for `serve`, an orderly stop), 1 a failure of the store or
//! the request, 2 a usage or configuration error.

#![deny(unsafe_code)]

use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;
use td_db_client::schema::SOURCE_MAX;
use td_db_client::wire::{Admin, BUF};
use td_db_server::config::{Config, ADMIN, FILE_MAX};
use td_db_server::file::{self, NewStore, DEFAULT_SIZE};
use td_db_server::server::admin::{self as adm, Reply, PREPARE_CHUNK};
use td_db_server::server::{self, Exit, FixedPath, Options};

const USAGE: &str = "usage: td-db-server create --store FILE [--size N] [--log N] [--schema FILE]
       td-db-server serve --store FILE --run DIR --config FILE
       td-db-server grow --store FILE --to N
       td-db-server stats|stop|begin|activate|cancel --run DIR
       td-db-server prepare --run DIR --schema FILE
";

fn fail(code: u8, args: std::fmt::Arguments<'_>) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "td-db-server: {args}");
    ExitCode::from(code)
}

fn usage() -> ExitCode {
    let _ = std::io::stderr().write_all(USAGE.as_bytes());
    ExitCode::from(2)
}

/// `N`, `NK`, `NM` or `NG` bytes.
fn size(v: &str) -> Option<u64> {
    let (digits, shift) = match v.as_bytes().last()? {
        b'K' | b'k' => (v.get(..v.len() - 1)?, 10),
        b'M' | b'm' => (v.get(..v.len() - 1)?, 20),
        b'G' | b'g' => (v.get(..v.len() - 1)?, 30),
        _ => (v, 0),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// The options after the command: each `--name value` once.
#[derive(Default)]
struct Flags {
    store: Option<String>,
    run: Option<String>,
    config: Option<String>,
    schema: Option<String>,
    size: Option<String>,
    log: Option<String>,
    to: Option<String>,
}

impl Flags {
    fn store(&self) -> Option<&str> {
        self.store.as_deref()
    }
    fn run(&self) -> Option<&str> {
        self.run.as_deref()
    }
}

fn flags(mut it: impl Iterator<Item = std::ffi::OsString>) -> Option<Flags> {
    let mut f = Flags::default();
    while let Some(k) = it.next() {
        let v = it.next()?.into_string().ok()?;
        let slot = match k.to_str()? {
            "--store" => &mut f.store,
            "--run" => &mut f.run,
            "--config" => &mut f.config,
            "--schema" => &mut f.schema,
            "--size" => &mut f.size,
            "--log" => &mut f.log,
            "--to" => &mut f.to,
            _ => return None,
        };
        if slot.is_some() {
            return None;
        }
        *slot = Some(v);
    }
    Some(f)
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(cmd) = args.next() else {
        return usage();
    };
    let Some(f) = flags(args) else {
        return usage();
    };
    match cmd.to_str() {
        Some("create") => create(&f),
        Some("serve") => serve(&f),
        Some("grow") => grow(&f),
        Some(c @ ("stats" | "stop" | "prepare" | "begin" | "activate" | "cancel")) => admin(c, &f),
        _ => usage(),
    }
}

fn create(f: &Flags) -> ExitCode {
    let Some(store) = f.store() else {
        return usage();
    };
    let Some(sz) = f.size.as_deref().map_or(Some(DEFAULT_SIZE), size) else {
        return usage();
    };
    let Some(log) = f.log.as_deref().map_or(Some(file::default_log(sz)), size) else {
        return usage();
    };
    let source = match f.schema.as_deref() {
        Some(p) => match td_fs::read_bounded(Path::new(p), SOURCE_MAX as u64) {
            Ok(s) => Some(s),
            Err(e) => return fail(2, format_args!("{p}: {e}")),
        },
        None => None,
    };
    let new = NewStore {
        size: sz,
        log_bytes: log,
        schema: source.as_deref(),
    };
    match file::create(Path::new(store), &new) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn grow(f: &Flags) -> ExitCode {
    let (Some(store), Some(to)) = (f.store(), f.to.as_deref().and_then(size)) else {
        return usage();
    };
    match file::grow(Path::new(store), to) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(1, format_args!("{store}: {e}")),
    }
}

fn serve(f: &Flags) -> ExitCode {
    let (Some(store), Some(run), Some(config)) = (f.store(), f.run(), f.config.as_deref()) else {
        return usage();
    };
    let text = match td_fs::read_bounded(Path::new(config), FILE_MAX) {
        Ok(t) => t,
        Err(e) => return fail(2, format_args!("{config}: {e}")),
    };
    let Ok(text) = std::str::from_utf8(&text) else {
        return fail(2, format_args!("{config}: not UTF-8"));
    };
    let cfg = match Config::parse(text) {
        Ok(c) => c,
        Err(e) => return fail(2, format_args!("{config}: {e}")),
    };
    let opts = Options {
        store: Path::new(store),
        run: Path::new(run),
        config: cfg,
    };
    match server::serve(&opts) {
        Ok(Exit::Stopped) => ExitCode::SUCCESS,
        Ok(Exit::Failed) => ExitCode::from(1),
        Err(e) => match e.path(opts.run, &opts.config) {
            Some(p) => fail(1, format_args!("{}: {e}", p.as_path().display())),
            None => fail(1, format_args!("{store}: {e}")),
        },
    }
}

/// An admin request over `run`'s admin socket.
fn admin(cmd: &str, f: &Flags) -> ExitCode {
    let Some(run) = f.run() else {
        return usage();
    };
    let Some(path) = FixedPath::of(&[run.as_bytes(), ADMIN.as_bytes(), b"socket"]) else {
        return usage();
    };
    let path = path.as_path();
    if let Err(e) = td_fs::check_private_socket(path) {
        return fail(1, format_args!("{}: {e}", path.display()));
    }
    let mut s = match UnixStream::connect(path) {
        Ok(s) => s,
        Err(e) => return fail(1, format_args!("{}: {e}", path.display())),
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(600)));
    let Ok(mut buf) = td_alloc::filled(BUF, 0u8) else {
        return fail(1, format_args!("memory"));
    };
    let mut out = |b: &[u8]| {
        let _ = std::io::stdout().write_all(b);
    };
    let mut op_id = [0u8; 17];
    if td_primitives::random::fill(op_id.get_mut(1..).unwrap_or_default()).is_err() {
        return fail(1, format_args!("no random source"));
    }
    let r = match cmd {
        "stats" => adm::call(&mut s, Admin::Stats, &[], &mut buf, &mut out),
        "stop" => adm::call(&mut s, Admin::Checkpoint, &[adm::STOP], &mut buf, &mut out),
        "begin" | "activate" | "cancel" => {
            if let Some(b) = op_id.first_mut() {
                *b = match cmd {
                    "begin" => adm::BEGIN,
                    "cancel" => adm::CANCEL,
                    _ => adm::ACTIVATE,
                };
            }
            adm::call(&mut s, Admin::Activate, &op_id, &mut buf, &mut out)
        }
        _ => {
            let Some(p) = f.schema.as_deref() else {
                return usage();
            };
            let src = match td_fs::read_bounded(Path::new(p), SOURCE_MAX as u64) {
                Ok(s) => s,
                Err(e) => return fail(2, format_args!("{p}: {e}")),
            };
            match prepare(&mut s, &src, &mut buf, &mut out) {
                Ok(r) => Ok(r),
                Err(e) => return fail(1, format_args!("{e}")),
            }
        }
    };
    match r {
        Ok(Reply::Status(n)) => match adm::status(buf.get(..n).unwrap_or_default()) {
            Ok(fields) => {
                let mut line = [0u8; 512];
                let k = describe(cmd, fields, &mut line);
                out(line.get(..k).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(m) => fail(1, format_args!("refused: {m}")),
        },
        Ok(Reply::Other(kind, n)) => {
            let m = std::str::from_utf8(buf.get(..n).unwrap_or_default()).unwrap_or("");
            fail(1, format_args!("{kind:?}: {m}"))
        }
        Err(e) => fail(1, format_args!("{e}")),
    }
}

/// Send `src` as `Prepare` frames; the last one's answer.
fn prepare(
    s: &mut UnixStream,
    src: &[u8],
    buf: &mut [u8],
    out: &mut dyn FnMut(&[u8]),
) -> Result<Reply, adm::CallError> {
    let mut chunks = src.chunks(PREPARE_CHUNK).peekable();
    let mut body_buf =
        td_alloc::filled(PREPARE_CHUNK + 1, 0u8).map_err(|_| adm::CallError::Wire)?;
    if chunks.peek().is_none() {
        return adm::call(s, Admin::Prepare, &[1], buf, out);
    }
    while let Some(c) = chunks.next() {
        let last = chunks.peek().is_none();
        let body = body_buf
            .get_mut(..c.len() + 1)
            .ok_or(adm::CallError::Wire)?;
        let (flag, rest) = body.split_first_mut().ok_or(adm::CallError::Wire)?;
        *flag = u8::from(last);
        rest.copy_from_slice(c);
        let r = adm::call(s, Admin::Prepare, body, buf, out)?;
        if last {
            return Ok(r);
        }
        match r {
            Reply::Status(n) if adm::status(buf.get(..n).unwrap_or_default()).is_ok() => {}
            r => return Ok(r),
        }
    }
    Err(adm::CallError::Wire)
}

/// A line saying what an ok status reports.
fn describe(cmd: &str, fields: &[u8], out: &mut [u8]) -> usize {
    use std::fmt::Write as _;
    struct W<'b>(&'b mut [u8], usize);
    impl std::fmt::Write for W<'_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let end = self.1 + s.len();
            self.0
                .get_mut(self.1..end)
                .ok_or(std::fmt::Error)?
                .copy_from_slice(s.as_bytes());
            self.1 = end;
            Ok(())
        }
    }
    let mut w = W(out, 0);
    let _ = match cmd {
        "stats" => Ok(()),
        "stop" => writeln!(
            w,
            "stopping at commit {}",
            adm::u64_at(fields, 0).unwrap_or(0)
        ),
        "prepare" => {
            let begun = fields.first().copied().unwrap_or(0);
            let _ = write!(
                w,
                "prepared version {}{}; changes",
                adm::u64_at(fields, 1).unwrap_or(0),
                if begun == 1 { ", to begin" } else { "" }
            );
            for i in 0..16 {
                let _ = write!(w, " {}", adm::u32_at(fields, 9 + 4 * i).unwrap_or(0));
            }
            writeln!(w)
        }
        _ => writeln!(
            w,
            "{cmd}: commit {} version {}",
            adm::u64_at(fields, 0).unwrap_or(0),
            adm::u64_at(fields, 8).unwrap_or(0)
        ),
    };
    w.1
}
