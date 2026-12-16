//! `find` — the subset build systems and td's own scripts use: POSIX
//! primaries plus GNU's `-maxdepth`/`-mindepth`/`-print0`/`-delete`/`-iname`/
//! `-mmin`/`-empty`/`-quit`. Directory entries are visited in byte order, not
//! readdir order, so an archive built from `find` output is reproducible.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use crate::{allocation, glob};

use crate::model_bytes::{exec_operands, PathBatch};
use crate::model_predicate::{self, Cmp, Perm};

#[derive(Debug)]
enum Node<'a> {
    And(Box<Node<'a>>, Box<Node<'a>>),
    Or(Box<Node<'a>>, Box<Node<'a>>),
    Not(Box<Node<'a>>),
    Const(bool),
    Name(&'a [u8], bool),
    Path(&'a [u8], bool),
    Type(u8),
    Newer(SystemTime),
    /// `-mtime`: whole days of age, rounded down.
    Age {
        cmp: Cmp,
        n: u64,
        unit_secs: u64,
    },
    /// `-mmin`: the exact age against N minutes, as GNU compares it: `N` is
    /// over N-1 and at most N, `+N` over N, `-N` under N.
    Minutes(Cmp, u64),
    Size {
        cmp: Cmp,
        n: u64,
        unit: u64,
    },
    Perm(Perm),
    Links(Cmp, u64),
    Empty,
    Print,
    Print0,
    Prune,
    Delete,
    Quit,
    Exec {
        argv: &'a [OsString],
        batch: Option<usize>,
    },
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Follow {
    #[default]
    Never,
    Roots,
    All,
}

#[derive(Default)]
struct Opts {
    follow: Follow,
    maxdepth: Option<usize>,
    mindepth: usize,
    depth_first: bool,
    xdev: bool,
}

struct Parser<'a> {
    args: &'a [OsString],
    pos: usize,
    opts: Opts,
    has_action: bool,
    batches: usize,
    /// What `-prune` needs to know: -delete turns -depth on, which makes a
    /// prune do nothing.
    saw_prune: bool,
    saw_delete: bool,
    saw_depth: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.args.get(self.pos).map(|a| a.to_str().unwrap_or(""))
    }

    fn next(&mut self) -> Option<&'a str> {
        let a = self.peek();
        self.pos += 1;
        a
    }

    fn bytes(&mut self, primary: &str) -> Result<&'a OsStr, String> {
        let a = self
            .args
            .get(self.pos)
            .ok_or_else(|| format!("missing argument to '{primary}'"))?;
        self.pos += 1;
        Ok(a)
    }

    fn operand(&mut self, primary: &str) -> Result<&'a str, String> {
        self.bytes(primary)?
            .to_str()
            .ok_or_else(|| "invalid argument encoding".to_string())
    }

    fn or(&mut self) -> Result<Node<'a>, String> {
        let mut left = self.and()?;
        while matches!(self.peek(), Some("-o" | "-or")) {
            self.pos += 1;
            let right = self.and()?;
            left = Node::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Node<'a>, String> {
        let mut left = self.not()?;
        loop {
            match self.peek() {
                None | Some("-o" | "-or" | ")") => return Ok(left),
                Some("-a" | "-and") => self.pos += 1,
                Some(_) => {}
            }
            let right = self.not()?;
            left = Node::And(Box::new(left), Box::new(right));
        }
    }

    fn not(&mut self) -> Result<Node<'a>, String> {
        if matches!(self.peek(), Some("!" | "-not")) {
            self.pos += 1;
            return Ok(Node::Not(Box::new(self.not()?)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Node<'a>, String> {
        let Some(tok) = self.next() else {
            return Err("expected an expression".to_string());
        };
        let node = match tok {
            "(" => {
                let inner = self.or()?;
                if self.next() != Some(")") {
                    return Err("missing ')'".to_string());
                }
                inner
            }
            "-true" => Node::Const(true),
            "-false" => Node::Const(false),
            "-name" | "-iname" | "-path" | "-wholename" | "-ipath" => {
                let pattern = self.bytes(tok)?.as_bytes();
                if matches!(tok, "-name" | "-iname") {
                    Node::Name(pattern, tok == "-iname")
                } else {
                    Node::Path(pattern, tok == "-ipath")
                }
            }
            "-type" => {
                let t = self.operand(tok)?;
                match t.as_bytes() {
                    [c @ (b'f' | b'd' | b'l' | b'p' | b's' | b'c' | b'b')] => Node::Type(*c),
                    _ => return Err(format!("unknown argument to -type: {t}")),
                }
            }
            "-newer" => {
                let f = Path::new(self.bytes(tok)?);
                // The reference is followed only under -H or -L, as GNU does.
                let m = if self.opts.follow != Follow::Never {
                    std::fs::metadata(f)
                } else {
                    std::fs::symlink_metadata(f)
                }
                .map_err(|e| format!("{}: {e}", f.display()))?;
                Node::Newer(m.modified().map_err(|e| format!("{}: {e}", f.display()))?)
            }
            "-mtime" => {
                let (cmp, n) = numeric(self.operand(tok)?)?;
                Node::Age {
                    cmp,
                    n,
                    unit_secs: 86_400,
                }
            }
            "-mmin" => {
                let (cmp, n) = numeric(self.operand(tok)?)?;
                Node::Minutes(cmp, n)
            }
            "-size" => {
                let spec = self.operand(tok)?;
                let (num, unit) = model_predicate::size_unit(spec);
                let (cmp, n) = numeric(num)?;
                Node::Size { cmp, n, unit }
            }
            "-perm" => {
                let spec = self.operand(tok)?;
                Node::Perm(
                    Perm::parse(spec)
                        .ok_or_else(|| format!("invalid mode '{spec}' (octal only)"))?,
                )
            }
            "-links" => {
                let (cmp, n) = numeric(self.operand(tok)?)?;
                Node::Links(cmp, n)
            }
            "-empty" => Node::Empty,
            "-print" => {
                self.has_action = true;
                Node::Print
            }
            "-print0" => {
                self.has_action = true;
                Node::Print0
            }
            "-prune" => {
                self.saw_prune = true;
                Node::Prune
            }
            "-quit" => Node::Quit,
            "-delete" => {
                self.has_action = true;
                self.saw_delete = true;
                self.opts.depth_first = true;
                Node::Delete
            }
            "-exec" => {
                self.has_action = true;
                let rest = self.args.get(self.pos..).unwrap_or_default();
                let (count, grouped) = exec_operands(rest.iter().map(|arg| arg.as_bytes()))
                    .ok_or("missing argument to '-exec'")?;
                let argv = rest.get(..count).unwrap_or_default();
                self.pos += count + if grouped { 2 } else { 1 };
                let batch = grouped.then(|| {
                    let id = self.batches;
                    self.batches += 1;
                    id
                });
                if argv.is_empty() {
                    return Err("missing command for '-exec'".to_string());
                }
                Node::Exec { argv, batch }
            }
            "-maxdepth" | "-mindepth" => {
                let v = self.operand(tok)?;
                let n: usize = v.parse().map_err(|_| format!("invalid {tok} '{v}'"))?;
                if tok == "-maxdepth" {
                    self.opts.maxdepth = Some(n);
                } else {
                    self.opts.mindepth = n;
                }
                Node::Const(true)
            }
            "-depth" => {
                self.saw_depth = true;
                self.opts.depth_first = true;
                Node::Const(true)
            }
            "-xdev" | "-mount" => {
                self.opts.xdev = true;
                Node::Const(true)
            }
            other => return Err(format!("unknown predicate '{other}'")),
        };
        Ok(node)
    }
}

fn numeric(spec: &str) -> Result<(Cmp, u64), String> {
    model_predicate::numeric(spec).map_err(|err| match err {
        None => format!("invalid number '{spec}'"),
        Some(e) => format!("invalid number '{spec}': {e}"),
    })
}

#[derive(Clone, Copy, PartialEq)]
struct Identity {
    entry: (u64, u64),
    target: (u64, u64),
    follow: bool,
}

impl Identity {
    fn inspect(path: &Path, follow: bool) -> std::io::Result<(Metadata, Self)> {
        let link = std::fs::symlink_metadata(path)?;
        let entry = (link.dev(), link.ino());
        let meta = if follow && link.is_symlink() {
            std::fs::metadata(path).unwrap_or(link)
        } else {
            link
        };
        let target = (meta.dev(), meta.ino());
        Ok((
            meta,
            Self {
                entry,
                target,
                follow,
            },
        ))
    }

    fn matches(self, path: &Path) -> bool {
        Self::inspect(path, self.follow).is_ok_and(|(_, current)| current == self)
    }
}

#[derive(Default)]
struct Batch<'a> {
    argv: &'a [OsString],
    paths: Vec<(OsString, Identity)>,
    bytes: PathBatch,
}

struct Walk<'a> {
    admission: &'a allocation::Alloc,
    opts: &'a Opts,
    expr: &'a Node<'a>,
    now: SystemTime,
    out: std::io::BufWriter<std::io::StdoutLock<'static>>,
    status: u8,
    quit: bool,
    pruned: bool,
    /// Pending `-exec ... +` argument lists, by batch id, with their byte sizes.
    pending: Vec<Batch<'a>>,
    /// The directories being walked, outermost first, by (dev, ino): a
    /// followed link back to one of them is a loop, not more tree.
    ancestors: Vec<(u64, u64, PathBuf)>,
}

struct Entry<'p> {
    path: &'p Path,
    access: &'p Path,
    meta: Metadata,
    identity: Identity,
}

impl<'a> Walk<'a> {
    fn complain(&mut self, what: &Path, e: &dyn std::fmt::Display) {
        let _ = self.out.flush();
        crate::emit_err(&format!("find: {}: {e}\n", what.display()));
        self.status = 1;
    }

    fn memory(&mut self) {
        crate::emit_err("find: out of memory\n");
        self.status = 1;
        self.quit = true;
    }

    fn unchanged(&mut self, path: &Path, identity: Identity) -> bool {
        if identity.matches(path) {
            return true;
        }
        self.complain(path, &"file changed during traversal");
        false
    }

    fn write(&mut self, bytes: &[u8]) {
        if let Err(e) = self.out.write_all(bytes) {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                self.quit = true;
            } else {
                self.status = 1;
            }
        }
    }

    fn eval(&mut self, node: &Node<'a>, e: &Entry) -> bool {
        match node {
            Node::And(a, b) => self.eval(a, e) && !self.quit && self.eval(b, e),
            Node::Or(a, b) => self.eval(a, e) || (!self.quit && self.eval(b, e)),
            Node::Not(a) => !self.eval(a, e),
            Node::Const(v) => *v,
            Node::Name(pat, fold) => glob::matches(pat, base_name(e.path), *fold),
            Node::Path(pat, fold) => glob::matches(pat, e.path.as_os_str().as_bytes(), *fold),
            Node::Type(t) => file_type(&e.meta) == *t,
            Node::Newer(t) => e.meta.modified().is_ok_and(|m| m > *t),
            Node::Minutes(cmp, n) => {
                let m = e.meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                // Signed nanoseconds, so a file from the future is a
                // negative age rather than none.
                let age: i128 = match self.now.duration_since(m) {
                    Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
                    Err(err) => -i128::try_from(err.duration().as_nanos()).unwrap_or(i128::MAX),
                };
                cmp.minutes(age, *n)
            }
            Node::Age { cmp, n, unit_secs } => {
                let m = e.meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let age = self.now.duration_since(m).map_or(0, |d| d.as_secs());
                cmp.holds(age / unit_secs, *n)
            }
            Node::Size { cmp, n, unit } => {
                let units = e.meta.len().div_ceil(*unit);
                cmp.holds(units, *n)
            }
            Node::Perm(p) => p.holds(e.meta.permissions().mode()),
            Node::Links(cmp, n) => cmp.holds(e.meta.nlink(), *n),
            Node::Empty => {
                if e.meta.is_dir() {
                    std::fs::read_dir(e.access).is_ok_and(|mut d| d.next().is_none())
                } else {
                    e.meta.is_file() && e.meta.len() == 0
                }
            }
            Node::Print | Node::Print0 => {
                self.write(e.path.as_os_str().as_bytes());
                self.write(if matches!(node, Node::Print) {
                    b"\n"
                } else {
                    b"\0"
                });
                true
            }
            Node::Prune => {
                self.pruned = true;
                true
            }
            Node::Quit => {
                self.quit = true;
                true
            }
            Node::Delete => {
                if e.path == Path::new(".") {
                    return true;
                }
                if !self.unchanged(e.access, e.identity) {
                    return false;
                }
                let r = if e.meta.is_dir() {
                    std::fs::remove_dir(e.access)
                } else {
                    std::fs::remove_file(e.access)
                };
                match r {
                    Ok(()) => true,
                    Err(err) => {
                        self.complain(e.path, &err);
                        false
                    }
                }
            }
            Node::Exec { argv, batch: None } => {
                let path = e.path.as_os_str();
                let mut args = Vec::new();
                let Ok(uses_path) = substitute(self.admission, argv, path, &mut args) else {
                    self.memory();
                    return false;
                };
                // An external command receives the displayed name. An
                // earlier action may have moved it away from our open tree.
                (!uses_path || self.unchanged(e.path, e.identity))
                    && self.run(&args, &[]) == Some(0)
            }
            Node::Exec {
                argv,
                batch: Some(id),
            } => {
                let id = *id;
                while self.pending.len() <= id {
                    if allocation::push_in(self.admission, &mut self.pending, Batch::default())
                        .is_err()
                    {
                        self.memory();
                        return false;
                    }
                }
                let Some(batch) = self.pending.get_mut(id) else {
                    return false;
                };
                batch.argv = argv;
                if batch.bytes.admit(e.path.as_os_str().len()) {
                    self.flush_batch(id);
                }
                if let Some(Batch { paths, .. }) = self.pending.get_mut(id) {
                    let saved = allocation::copy_vec(self.admission, e.path.as_os_str().as_bytes())
                        .and_then(|v| {
                            allocation::push_in(
                                self.admission,
                                paths,
                                (OsString::from_vec(v), e.identity),
                            )
                        });
                    if saved.is_err() {
                        self.memory();
                        return false;
                    }
                }
                true
            }
        }
    }

    fn flush_batch(&mut self, id: usize) {
        let Some(batch) = self.pending.get_mut(id) else {
            return;
        };
        if batch.paths.is_empty() {
            return;
        }
        let argv = batch.argv;
        let mut paths = std::mem::take(&mut batch.paths);
        if paths
            .iter()
            .all(|(name, identity)| self.unchanged(Path::new(name), *identity))
            && self.run(argv, &paths) != Some(0)
        {
            self.status = 1;
        }
        paths.clear();
        if let Some(batch) = self.pending.get_mut(id) {
            batch.paths = paths;
        }
    }

    fn run(&mut self, args: &[OsString], paths: &[(OsString, Identity)]) -> Option<i32> {
        let (prog, rest) = args.split_first()?;
        let _ = self.out.flush();
        match Command::new(prog)
            .args(rest)
            .args(paths.iter().map(|(name, _)| name))
            .status()
        {
            Ok(s) => s.code(),
            Err(err) => {
                crate::emit_err(&format!("find: {}: {err}\n", prog.to_string_lossy()));
                self.status = 1;
                None
            }
        }
    }

    fn visit(&mut self, path: &Path, access: &Path, depth: usize, root_dev: u64) {
        if self.quit {
            return;
        }
        let follow =
            self.opts.follow == Follow::All || (depth == 0 && self.opts.follow == Follow::Roots);
        let (meta, identity) = match Identity::inspect(access, follow) {
            Ok(m) => m,
            Err(err) => {
                self.complain(path, &err);
                return;
            }
        };
        let is_dir = meta.is_dir();
        let id = (meta.dev(), meta.ino());
        if is_dir {
            if let Some((_, _, first)) = self.ancestors.iter().find(|(d, i, _)| (*d, *i) == id) {
                let msg = format!(
                    "File system loop detected; '{}' is part of the same file system loop as '{}'.",
                    path.display(),
                    first.display()
                );
                let _ = self.out.flush();
                crate::emit_err(&format!("find: {msg}\n"));
                self.status = 1;
                return;
            }
        }
        let in_range = depth >= self.opts.mindepth;
        let entry = Entry {
            path,
            access,
            meta,
            identity,
        };
        self.pruned = false;
        if in_range && !self.opts.depth_first {
            let expr = self.expr;
            self.eval(expr, &entry);
        }
        let descend = is_dir
            && !self.pruned
            && self.opts.maxdepth.is_none_or(|m| depth < m)
            && !(self.opts.xdev && depth > 0 && entry.meta.dev() != root_dev);
        let mut held = None;
        if descend && !self.quit {
            self.ancestors.push((id.0, id.1, path.to_path_buf()));
            let mut buf = [0; 320];
            match pinned_children(access, &entry.meta, follow, &mut buf) {
                Ok((dir, rd)) => {
                    let mut names = Vec::new();
                    for d in rd {
                        match d {
                            Ok(d) => {
                                if allocation::push_in(self.admission, &mut names, d.file_name())
                                    .is_err()
                                {
                                    self.memory();
                                    return;
                                }
                            }
                            Err(err) => self.complain(path, &err),
                        }
                    }
                    names.sort_unstable();
                    for name in names {
                        let Ok(child) = child_path(self.admission, path, &name) else {
                            self.memory();
                            return;
                        };
                        match relative(&dir, name.as_bytes(), &mut buf) {
                            Ok(at) => self.visit(&child, at, depth + 1, root_dev),
                            Err(e) => self.complain(&child, &e),
                        }
                        if self.quit {
                            break;
                        }
                    }
                    held = Some(dir);
                }
                Err(err) => self.complain(path, &err),
            }
            self.ancestors.pop();
        }
        if in_range && self.opts.depth_first && !self.quit {
            let expr = self.expr;
            self.eval(expr, &entry);
        }
        drop(held);
    }
}

fn child_path(
    admission: &allocation::Alloc,
    parent: &Path,
    name: &OsStr,
) -> Result<PathBuf, allocation::Error> {
    let mut path = allocation::copy_vec(admission, parent.as_os_str().as_bytes())?;
    if !path.ends_with(b"/") {
        allocation::push_in(admission, &mut path, b'/')?;
    }
    allocation::extend_from_slice_in(admission, &mut path, name.as_bytes())?;
    Ok(PathBuf::from(OsString::from_vec(path)))
}

// Keep the parent pinned while using /proc/self/fd/N/name for child
// operations. Only the original operand spelling goes to print and exec.
fn pinned_children(
    path: &Path,
    expected: &Metadata,
    follow: bool,
    buf: &mut [u8],
) -> std::io::Result<(File, std::fs::ReadDir)> {
    const O_DIRECTORY: i32 = 0o200000;
    const O_NOFOLLOW: i32 = 0o400000;
    let dir = File::options()
        .read(true)
        .custom_flags(O_DIRECTORY | if follow { 0 } else { O_NOFOLLOW })
        .open(path)?;
    let actual = dir.metadata()?;
    if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
        return Err(std::io::Error::other("directory changed during traversal"));
    }
    let children = std::fs::read_dir(relative(&dir, b"", buf)?)?;
    Ok((dir, children))
}

fn relative<'b>(dir: &File, name: &[u8], buf: &'b mut [u8]) -> std::io::Result<&'b Path> {
    let mut out = &mut *buf;
    write!(out, "/proc/self/fd/{}/", dir.as_raw_fd())?;
    out.write_all(name)?;
    let left = out.len();
    let path = buf
        .get(..buf.len() - left)
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    Ok(Path::new(OsStr::from_bytes(path)))
}

// Preserve trailing slashes and terminal dot components. Path::parent
// normalizes those away and could change what a deletion addresses.
fn pin_parent(root: &Path) -> std::io::Result<Option<(File, &[u8])>> {
    let bytes = root.as_os_str().as_bytes();
    let Some(last) = bytes.iter().rposition(|&c| c != b'/') else {
        return Ok(None);
    };
    let Some(slash) = bytes
        .get(..last)
        .and_then(|p| p.iter().rposition(|&c| c == b'/'))
    else {
        return Ok(None);
    };
    let (parent, name) = bytes
        .split_at_checked(slash + 1)
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    const O_PATH: i32 = 0o10000000;
    let dir = File::options()
        .read(true)
        .custom_flags(O_PATH)
        .open(OsStr::from_bytes(parent))?;
    Ok(Some((dir, name)))
}

/// `{}` anywhere in an `-exec ... ;` argument becomes the path, as GNU does.
/// Return whether the caller must recheck the displayed path.
fn substitute(
    admission: &allocation::Alloc,
    argv: &[OsString],
    path: &OsStr,
    out: &mut Vec<OsString>,
) -> Result<bool, allocation::Error> {
    let start = out.len();
    allocation::reserve_vec(admission, out, argv.len())?;
    let mut uses_path = false;
    for arg in argv {
        let mut bytes = Vec::new();
        let raw = arg.as_bytes();
        uses_path |= raw.windows(2).any(|pair| pair == b"{}");
        if let Err(e) =
            crate::model_bytes::replace_in(admission, raw, b"{}", path.as_bytes(), &mut bytes)
                .and_then(|()| allocation::push_in(admission, out, OsString::from_vec(bytes)))
        {
            out.truncate(start);
            return Err(e);
        }
    }
    Ok(uses_path)
}

/// The last component, ignoring trailing slashes (`find dir/ -name dir`).
fn base_name(path: &Path) -> &[u8] {
    let mut b = path.as_os_str().as_bytes();
    while b.len() > 1 && b.last() == Some(&b'/') {
        b = b.get(..b.len() - 1).unwrap_or(b);
    }
    match b.iter().rposition(|&c| c == b'/') {
        Some(i) if b.len() > 1 => b.get(i + 1..).unwrap_or(b),
        _ => b,
    }
}

fn file_type(m: &Metadata) -> u8 {
    use std::os::unix::fs::FileTypeExt;
    let t = m.file_type();
    if t.is_symlink() {
        b'l'
    } else if t.is_dir() {
        b'd'
    } else if t.is_fifo() {
        b'p'
    } else if t.is_socket() {
        b's'
    } else if t.is_char_device() {
        b'c'
    } else if t.is_block_device() {
        b'b'
    } else {
        b'f'
    }
}

pub fn run(admission: &allocation::Alloc, args: &[OsString]) -> Result<u8, String> {
    let mut i = 0;
    let mut opts = Opts::default();
    while let Some(a) = args.get(i) {
        match a.to_str() {
            Some("-L") => opts.follow = Follow::All,
            Some("-H") => opts.follow = Follow::Roots,
            Some("-P") => opts.follow = Follow::Never,
            _ => break,
        }
        i += 1;
    }
    let first = i;
    while let Some(a) = args.get(i) {
        if (a.as_bytes().starts_with(b"-") && a.len() > 1) || a == "(" || a == "!" {
            break;
        }
        i += 1;
    }
    let roots = args.get(first..i).unwrap_or_default();
    let now = SystemTime::now();
    let rest = args.get(i..).unwrap_or(&[]);
    let mut p = Parser {
        args: rest,
        pos: 0,
        opts,
        has_action: false,
        batches: 0,
        saw_prune: false,
        saw_delete: false,
        saw_depth: false,
    };
    let expr = if rest.is_empty() {
        Node::Const(true)
    } else {
        let e = p.or()?;
        if let Some(extra) = p.peek() {
            return Err(format!("unexpected '{extra}'"));
        }
        e
    };
    if p.saw_prune && p.saw_delete && !p.saw_depth {
        return Err(
            "The -delete action automatically turns on -depth, but -prune does \
                    nothing when -depth is in effect. If you want to carry on anyway, just \
                    explicitly use the -depth option."
                .to_string(),
        );
    }
    let expr = if p.has_action {
        expr
    } else {
        Node::And(Box::new(expr), Box::new(Node::Print))
    };
    let opts = p.opts;
    let mut w = Walk {
        admission,
        opts: &opts,
        expr: &expr,
        now,
        out: std::io::BufWriter::new(std::io::stdout().lock()),
        status: 0,
        quit: false,
        pruned: false,
        pending: Vec::new(),
        ancestors: Vec::new(),
    };
    let default = roots.is_empty().then_some(Path::new("."));
    for root in roots.iter().map(Path::new).chain(default) {
        let mut visit = |access: &Path| {
            let dev = std::fs::metadata(access).map_or(0, |m| m.dev());
            w.visit(root, access, 0, dev);
        };
        if p.saw_delete {
            let mut buf = [0; 4096];
            match pin_parent(root) {
                Ok(Some((dir, name))) => match relative(&dir, name, &mut buf) {
                    Ok(access) => visit(access),
                    Err(e) => w.complain(root, &e),
                },
                Ok(None) => visit(root),
                Err(e) => w.complain(root, &e),
            }
        } else {
            visit(root);
        }
        if w.quit {
            break;
        }
    }
    for id in 0..w.pending.len() {
        w.flush_batch(id);
    }
    if let Err(e) = w.out.flush() {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(e.to_string());
        }
    }
    Ok(w.status)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn grouped_exec_refuses_each_reservation_before_running() {
        let args = [".", "-maxdepth", "0", "-exec", "true", "{}", "+"].map(OsString::from);
        for n in 0..3 {
            assert_eq!(run(&allocation::Alloc::new(n), &args), Ok(1));
        }
        assert_eq!(run(&allocation::Alloc::new(3), &args), Ok(0));
        let a = allocation::Alloc::UNLIMITED;
        assert_eq!(run(&a, &args), Ok(0));
    }

    #[test]
    fn child_path_refuses_storage_without_losing_bytes() {
        let name = OsStr::from_bytes(b"b\xff");
        let parent = Path::new("a/");
        assert!(child_path(&allocation::Alloc::new(0), parent, name).is_err());
        let admission = allocation::Alloc::UNLIMITED;
        let child = child_path(&admission, parent, name).unwrap();
        assert_eq!(child.as_os_str().as_bytes(), b"a/b\xff");
    }

    #[test]
    fn numeric_specs() {
        assert_eq!(numeric("+3"), Ok((Cmp::More, 3)));
        assert_eq!(numeric("-3"), Ok((Cmp::Less, 3)));
        assert_eq!(numeric("3"), Ok((Cmp::Exactly, 3)));
        assert!(numeric("x").is_err());
        assert!(numeric("+").is_err());
        assert_eq!(base_name(Path::new("a/b/")), b"b");
        assert_eq!(base_name(Path::new("/")), b"/");
    }

    #[test]
    fn exec_replacement_rechecks_only_paths_and_rolls_back_every_refusal() {
        let argv = [OsString::from("echo"), OsString::from("x{}y{}")];
        let path = OsStr::from_bytes(b"\xff{}");
        let run = |a: &allocation::Alloc| {
            let mut args = vec![OsString::from("prefix")];
            let r = substitute(a, &argv, path, &mut args);
            if r.is_err() {
                assert_eq!(args, [OsString::from("prefix")]);
            } else {
                assert_eq!(
                    args,
                    [
                        OsString::from("prefix"),
                        OsString::from("echo"),
                        OsString::from_vec(b"x\xff{}y\xff{}".to_vec())
                    ]
                );
            }
            r
        };
        assert!(matches!(
            (0..32).position(|n| run(&allocation::Alloc::new(n)) == Ok(true)),
            Some(1..)
        ));
        let a = allocation::Alloc::UNLIMITED;
        assert_eq!(run(&a), Ok(true));
        assert_eq!(substitute(&a, &argv[..1], path, &mut Vec::new()), Ok(false));
    }
}
