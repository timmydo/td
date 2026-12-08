//! Build td's PostgreSQL closure from the controller's clean checkout and
//! dump each store path as a NAR the production controller verifies.
use super::Local;
use crate::{
    common::{child_in, child_with_suffix, digest_bytes, store_basename},
    R,
};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::fd::AsFd,
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};
use td_alloc::Alloc;

fn require(condition: bool, reason: &'static str) -> R<()> {
    condition.then_some(()).ok_or_else(|| reason.into())
}

/// The output stems, PostgreSQL first; td glibc is its runtime closure.
pub(super) const OUTPUTS: &[&str] = &["postgresql-x86-64", "glibc-x86-64"];
const BUILD_LIMIT: Duration = Duration::from_secs(6 * 3600);
// The PostgreSQL output with its debug companions is hundreds of megabytes.
const DUMP_LIMIT: Duration = Duration::from_secs(30 * 60);

pub(super) struct Built {
    pub(super) basename: String,
    pub(super) nar: PathBuf,
    pub(super) sha256: String,
}

/// Each OUTPUTS stem's staged path from `build-run`'s report, in order.
pub(super) fn run_outputs(report: &str) -> R<[&Path; OUTPUTS.len()]> {
    let mut found = [None; OUTPUTS.len()];
    for line in report.lines() {
        let Some(rest) = line.strip_prefix("TD_RECIPE_RUN_OUT ") else {
            continue;
        };
        let (stem, path) = rest.split_once(' ').ok_or("unexpected build-run output")?;
        let slot = OUTPUTS
            .iter()
            .position(|output| *output == stem)
            .and_then(|index| found.get_mut(index))
            .ok_or("unexpected build-run output")?;
        require(slot.is_none(), "repeated build-run output")?;
        *slot = Some(path);
    }
    let mut paths = [Path::new(""); OUTPUTS.len()];
    for ((stem, path), slot) in OUTPUTS.iter().zip(found).zip(&mut paths) {
        let path = Path::new(path.ok_or("missing build-run output")?);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("unexpected build-run output")?;
        require(path.is_absolute(), "unexpected build-run output")?;
        store_basename(name, stem)?;
        *slot = path;
    }
    Ok(paths)
}

/// What a `readelf -h -l -d -W` report says of one ELF file.
#[derive(Default)]
pub(super) struct Elf<'a> {
    /// An executable or shared object, which the loader maps.
    pub(super) loadable: bool,
    pub(super) interpreter: Option<&'a str>,
    pub(super) soname: Option<&'a str>,
    pub(super) needed: Vec<&'a str>,
    runpath: Vec<&'a str>,
    rpath: Vec<&'a str>,
}

impl<'a> Elf<'a> {
    /// Where the loader looks for this object's own NEEDED entries: its
    /// DT_RUNPATH, or its DT_RPATH when it has no DT_RUNPATH.
    pub(super) fn run_paths(&self) -> &[&'a str] {
        if self.runpath.is_empty() {
            &self.rpath
        } else {
            &self.runpath
        }
    }

    /// The interpreter and every run-path entry.
    pub(super) fn references(&self) -> impl Iterator<Item = &&'a str> {
        self.interpreter
            .iter()
            .chain(&self.runpath)
            .chain(&self.rpath)
    }
}

fn bracketed<'a>(line: &'a str, label: &str) -> R<Option<&'a str>> {
    match line.split_once(label) {
        None => Ok(None),
        Some((_, rest)) => Ok(Some(
            rest.strip_suffix(']').ok_or("unexpected readelf output")?,
        )),
    }
}

/// One file's `readelf -h -l -d -W` report.
pub(super) fn parse<'a>(admission: &Alloc, report: &'a str) -> R<Elf<'a>> {
    let mut elf = Elf::default();
    for line in report.lines() {
        let line = line.trim();
        if let Some(kind) = line.strip_prefix("Type:") {
            let kind = kind.trim_start();
            elf.loadable = kind.starts_with("EXEC ") || kind.starts_with("DYN ");
        } else if let Some(interpreter) = bracketed(line, "[Requesting program interpreter: ")? {
            elf.interpreter = Some(interpreter);
        } else if let Some(list) = bracketed(line, "Library runpath: [")? {
            for entry in list.split(':') {
                td_alloc::push_in(admission, &mut elf.runpath, entry)?;
            }
        } else if let Some(list) = bracketed(line, "Library rpath: [")? {
            for entry in list.split(':') {
                td_alloc::push_in(admission, &mut elf.rpath, entry)?;
            }
        } else if let Some(library) = bracketed(line, "Shared library: [")? {
            require(
                !library.contains('/'),
                "an ELF file loads a library by path",
            )?;
            td_alloc::push_in(admission, &mut elf.needed, library)?;
        } else if let Some(soname) = bracketed(line, "Library soname: [")? {
            elf.soname = Some(soname);
        }
    }
    Ok(elf)
}

#[derive(Default)]
struct Walk<'a> {
    loaded: Vec<&'a str>,
    walk: Vec<usize>,
    candidate: String,
    target: String,
}

fn assemble(admission: &Alloc, out: &mut String, pieces: &[&str]) -> R<()> {
    let length = pieces
        .iter()
        .try_fold(0usize, |n, piece| n.checked_add(piece.len()))
        .ok_or(td_alloc::Error)?;
    out.clear();
    td_alloc::reserve_string_in(admission, out, length)?;
    for piece in pieces {
        td_alloc::push_str_in(admission, out, piece)?;
    }
    Ok(())
}

type Lookup<'a> = dyn FnMut(&str, &mut String) -> R<bool> + 'a;

/// Load `root` as td's loader does, breadth first, and refuse unless every
/// NEEDED name resolves inside the closure: to an object already loaded
/// under that name or soname, or else through the needing object's own run
/// paths, never the loader's default directories or cache. `seed` is what
/// the process already loaded (the loader); `find` maps a candidate path to
/// the object of `objects` it opens, if the file exists.
fn resolve<'a>(
    admission: &Alloc,
    scratch: &mut Walk<'a>,
    root: usize,
    objects: &[(&'a str, Elf<'a>)],
    seed: &[&'a str],
    find: &mut Lookup<'_>,
) -> R<()> {
    let (root_path, root_elf) = objects.get(root).ok_or("ELF root")?;
    let Walk {
        loaded,
        walk,
        candidate,
        target,
    } = scratch;
    loaded.clear();
    walk.clear();
    td_alloc::extend_from_slice_in(admission, loaded, seed)?;
    td_alloc::extend_from_slice_in(admission, loaded, root_elf.soname.as_slice())?;
    td_alloc::push_in(admission, walk, root)?;
    let mut next = 0;
    while let Some(&index) = walk.get(next) {
        next += 1;
        let (path, elf) = objects.get(index).ok_or("ELF index")?;
        for &name in &elf.needed {
            if loaded.contains(&name) {
                continue;
            }
            let mut found = None;
            for entry in elf.run_paths() {
                if let Some(rest) = entry
                    .strip_prefix("$ORIGIN")
                    .or_else(|| entry.strip_prefix("${ORIGIN}"))
                {
                    let (origin, _) = path.rsplit_once('/').ok_or("ELF object path")?;
                    assemble(admission, candidate, &[origin, rest, "/", name])?;
                } else {
                    assemble(admission, candidate, &[entry, "/", name])?;
                }
                if find(candidate, target)? {
                    let Some(position) = objects
                        .iter()
                        .position(|(object, _)| *object == target.as_str())
                    else {
                        return Err(td_alloc::format_in(
                            admission,
                            format_args!("{candidate} is not an ELF object"),
                        )?
                        .into());
                    };
                    found = Some(position);
                    break;
                }
            }
            let Some(found) = found else {
                return Err(td_alloc::format_in(admission, format_args!(
                    "{root_path}: {path} needs {name}, which nothing loaded and none of its own run paths provide"
                ))?
                .into());
            };
            td_alloc::push_in(admission, loaded, name)?;
            if let Some((_, target)) = objects.get(found) {
                td_alloc::extend_from_slice_in(admission, loaded, target.soname.as_slice())?;
            }
            if !walk.contains(&found) {
                td_alloc::push_in(admission, walk, found)?;
            }
        }
    }
    Ok(())
}

/// Resolve every executable and shared object of the PostgreSQL output
/// (`/td/store/POSTGRES/...`) as its own root: what the host runs and what
/// its server loads. A shared object is seeded with the closure's loader,
/// which every process that loads it already has. td glibc's own objects
/// are resolved where these roots load them.
pub(super) fn check_loading(
    admission: &Alloc,
    objects: &[(&str, Elf<'_>)],
    postgres: &str,
    find: &mut Lookup<'_>,
) -> R<()> {
    let mut loaders = Vec::new();
    for (_, elf) in objects {
        if let Some(name) = elf.interpreter.and_then(|path| path.rsplit('/').next()) {
            if !loaders.contains(&name) {
                td_alloc::push_in(admission, &mut loaders, name)?;
            }
        }
    }
    let mut scratch = Walk::default();
    let mut roots = 0;
    for (index, (path, elf)) in objects.iter().enumerate() {
        if elf.loadable
            && path
                .strip_prefix("/td/store/")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(name, _)| name == postgres)
        {
            resolve(admission, &mut scratch, index, objects, &loaders, find)?;
            roots += 1;
        }
    }
    require(roots > 0, "the PostgreSQL output loads nothing")
}

/// Whether a reference stays inside one of `basenames`'s store paths:
/// absolute under it, or relative to the referring file's own directory.
pub(super) fn in_closure(reference: &str, basenames: &[&str]) -> bool {
    let (path, absolute) = match reference
        .strip_prefix("$ORIGIN")
        .or_else(|| reference.strip_prefix("${ORIGIN}"))
    {
        Some(rest) => (rest, false),
        None => (reference, true),
    };
    let normal = Path::new(path)
        .components()
        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    if !absolute {
        return normal && (path.is_empty() || path.starts_with('/'));
    }
    normal
        && path.strip_prefix("/td/store/").is_some_and(|rest| {
            basenames.contains(&rest.split_once('/').map_or(rest, |(name, _)| name))
        })
}

// The closure object a run-path candidate `/td/store/NAME/...` opens in the
// staged outputs. Each lookup reuses the probe while following symbolic links.
struct Staged<'a> {
    outputs: &'a [&'a Path],
    names: &'a [&'a str],
    real: &'a [PathBuf],
    probe: String,
}
impl Staged<'_> {
    fn find(&mut self, admission: &Alloc, candidate: &str, target_path: &mut String) -> R<bool> {
        let Some(rest) = candidate.strip_prefix("/td/store/") else {
            return Ok(false);
        };
        let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let Some(root) = self
            .names
            .iter()
            .position(|n| *n == name)
            .and_then(|index| self.outputs.get(index))
        else {
            return Ok(false);
        };
        assemble(
            admission,
            &mut self.probe,
            &[
                root.to_str().ok_or("build-run path")?,
                "/",
                tail.trim_start_matches('/'),
            ],
        )?;
        let target = match fs::canonicalize(&self.probe) {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(false)
            }
            Err(e) => return Err(e.into()),
            Ok(target) => target,
        };
        for (root, name) in self.real.iter().zip(self.names) {
            if let Ok(relative) = target.strip_prefix(root) {
                let relative = relative.to_str().ok_or("ELF file name")?;
                assemble(admission, target_path, &["/td/store/", name, "/", relative])?;
                return Ok(true);
            }
        }
        Err(td_alloc::format_in(
            admission,
            format_args!("{candidate} resolves outside the PostgreSQL closure"),
        )?
        .into())
    }
}

// Both reports are private regular files written by a child that has exited.
fn read_report(admission: &Alloc, path: &Path, limit: usize) -> R<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = usize::try_from(file.metadata()?.len())?;
    require(length <= limit, "build report exceeds its limit")?;
    let mut bytes = td_alloc::filled_vec(admission, length, 0)?;
    file.read_exact(&mut bytes)?;
    require(file.read(&mut [0; 1])? == 0, "build report grew")?;
    Ok(bytes)
}

fn verify_report<'a>(path: &Path, storage: &'a mut [u8], nar: &Path) -> R<&'a str> {
    let mut file = File::open(path)?;
    let length = usize::try_from(file.metadata()?.len())?;
    let bytes = storage
        .get_mut(..length)
        .ok_or("build report exceeds its limit")?;
    file.read_exact(bytes)?;
    require(file.read(&mut [0; 1])? == 0, "build report grew")?;
    let hex = std::str::from_utf8(bytes)?
        .trim()
        .strip_prefix("sha256:")
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or("unexpected nar-dump output")?;
    let digest = digest_bytes(&mut File::open(nar)?)?;
    require(
        hex.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .zip(digest)
            .all(|(pair, byte)| {
                std::str::from_utf8(pair)
                    .ok()
                    .and_then(|s| u8::from_str_radix(s, 16).ok())
                    == Some(byte)
            }),
        "NAR digest",
    )?;
    Ok(hex)
}

fn is_elf(path: &Path) -> R<bool> {
    let mut magic = [0u8; 4];
    match File::open(path)?.read_exact(&mut magic) {
        Ok(()) => Ok(magic == *b"\x7fELF"),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// Every ELF file under `dir` except the debug companions, which no loader
// reads; the runtime file each pairs with is checked.
fn elf_files(admission: &Alloc, companions: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> R<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let kind = item.file_type()?;
        let path = item.path();
        if kind.is_dir() && path != companions {
            elf_files(admission, companions, &path, out)?;
        } else if kind.is_file() && is_elf(&path)? {
            td_alloc::push_in(admission, out, path)?;
        }
    }
    Ok(())
}

impl Local<'_> {
    /// Build both outputs in `temp/source`, require that every interpreter
    /// and run path stays inside them and that everything the PostgreSQL
    /// output loads resolves there, and dump each as a NAR in `temp`.
    pub(super) fn closure(&self, temp: &Path) -> R<Vec<Built>> {
        let admission = self.host.admission();
        let checkout = child_in(admission, temp, "source")?;
        for args in [
            &["--manifest-path", "builder/Cargo.toml"][..],
            &[
                "--manifest-path",
                "recipes/Cargo.toml",
                "--bin",
                "td-recipe-eval",
            ][..],
        ] {
            let mut build = self.cargo(&checkout)?;
            build.args(["build", "--release", "--locked"]).args(args);
            require(
                build.status()?.success(),
                "building td's recipe tooling failed",
            )?;
        }
        let release = child_in(admission, &checkout, "target/release")?;
        let builder = child_in(admission, &release, "td-builder")?;
        let report = child_in(admission, temp, "build-run.out")?;
        let stderr = File::from(io::stderr().as_fd().try_clone_to_owned()?);
        self.host.run_to(
            Command::new(child_in(admission, &release, "td-recipe-eval")?)
                .current_dir(&checkout)
                .env("TD_BUILDER_SELF", &builder)
                .args(["build-run", "postgresql-x86-64"])
                .args(OUTPUTS),
            BUILD_LIMIT,
            &File::create_new(&report)?,
            Some(&stderr),
        )?;
        let report_bytes = read_report(admission, &report, 1 << 24)?;
        let outputs = run_outputs(std::str::from_utf8(&report_bytes)?)?;
        let mut names = [""; OUTPUTS.len()];
        for (slot, path) in names.iter_mut().zip(outputs) {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("output name")?;
            *slot = name;
        }
        let postgres = outputs.first().ok_or("missing PostgreSQL output")?;
        require(
            is_elf(&child_in(admission, postgres, "bin/postgres")?)?,
            "the PostgreSQL output has no server",
        )?;
        let mut reports = Vec::new();
        let mut files = Vec::new();
        for (root, name) in outputs.iter().zip(&names) {
            elf_files(
                admission,
                &child_in(admission, root, "lib/debug")?,
                root,
                &mut files,
            )?;
            for file in files.drain(..) {
                let relative = file.strip_prefix(root)?.to_str().ok_or("ELF file name")?;
                let report = self.host.out(
                    Command::new("readelf")
                        .env("LC_ALL", "C")
                        .args(["-h", "-l", "-d", "-W"])
                        .arg(&file),
                )?;
                let mut path = String::new();
                assemble(admission, &mut path, &["/td/store/", name, "/", relative])?;
                td_alloc::push_in(admission, &mut reports, (path, report))?;
            }
        }
        let mut objects = td_alloc::with_capacity_in(admission, reports.len())?;
        for (path, report) in &reports {
            let elf = parse(admission, report)?;
            for reference in elf.references() {
                if !in_closure(reference, &names) {
                    return Err(td_alloc::format_in(
                        admission,
                        format_args!("{path} loads {reference}, outside the PostgreSQL closure"),
                    )?
                    .into());
                }
            }
            td_alloc::push_in(admission, &mut objects, (path.as_str(), elf))?;
        }
        let mut real: [PathBuf; OUTPUTS.len()] = std::array::from_fn(|_| PathBuf::new());
        for (slot, root) in real.iter_mut().zip(outputs) {
            *slot = fs::canonicalize(root)?;
        }
        let mut staged = Staged {
            outputs: &outputs,
            names: &names,
            real: &real,
            probe: String::new(),
        };
        check_loading(
            admission,
            &objects,
            names.first().ok_or("PostgreSQL output")?,
            &mut |candidate, target| staged.find(admission, candidate, target),
        )?;
        let mut built = td_alloc::with_capacity_in(admission, OUTPUTS.len())?;
        for (path, name) in outputs.iter().zip(names) {
            let nar = child_with_suffix(admission, temp, name, ".nar")?;
            let printed = child_with_suffix(admission, temp, name, ".nar-dump")?;
            self.host.run_to(
                Command::new(&builder).arg("nar-dump").arg(path).arg(&nar),
                DUMP_LIMIT,
                &File::create_new(&printed)?,
                Some(&stderr),
            )?;
            let mut line = [0; 4096];
            let sha256 = verify_report(&printed, &mut line, &nar)?;
            println!("PostgreSQL closure: {name} sha256:{sha256}");
            td_alloc::push_in(
                admission,
                &mut built,
                Built {
                    basename: td_alloc::string_in(admission, name)?,
                    nar,
                    sha256: td_alloc::string_in(admission, sha256)?,
                },
            )?;
        }
        Ok(built)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn staged_files_reports_and_lookup_follow_the_launcher_allowance() -> R<()> {
        let temp = td_fs::TempDir::new("postgres-export")?;
        let root = temp.join("pg");
        let debug = root.join("lib/debug");
        fs::create_dir_all(&debug)?;
        fs::write(debug.join("companion"), b"\x7fELF")?;
        fs::write(root.join("lib/one"), b"\x7fELF")?;
        fs::write(root.join("README"), b"ordinary")?;
        let report = temp.join("report");
        fs::write(&report, b"")?;
        td_alloc::with_reservation_limit(0, || -> R<()> {
            let zero = Alloc::new(0);
            assert!(read_report(&zero, &report, 0)?.is_empty());
            fs::write(&report, b"abc")?;
            let error = read_report(&zero, &report, 2).unwrap_err();
            assert_eq!(error.to_string(), "build report exceeds its limit");
            assert!(read_report(&zero, &report, 3)
                .unwrap_err()
                .is::<td_alloc::Error>());
            assert_eq!(read_report(&Alloc::new(1), &report, 3)?, b"abc");
            let mut files = Vec::new();
            assert!(elf_files(&zero, &debug, &root, &mut files)
                .unwrap_err()
                .is::<td_alloc::Error>());
            elf_files(&Alloc::new(1), &debug, &root, &mut files)?;
            assert_eq!(files, [root.join("lib/one")]);
            let mut staged = Staged {
                outputs: &[&root],
                names: &["pg"],
                real: &[root.canonicalize()?],
                probe: String::new(),
            };
            let mut found = String::new();
            let path = "/td/store/pg//lib/one";
            assert!(staged
                .find(&zero, path, &mut found)
                .unwrap_err()
                .is::<td_alloc::Error>());
            assert!(staged.find(&Alloc::new(2), path, &mut found)?);
            assert_eq!(found, "/td/store/pg/lib/one");
            assert!(staged.find(&zero, path, &mut found)?);
            assert!(!staged.find(&zero, "/td/store/pg/no", &mut found)?);
            let data = temp.join("nar");
            fs::write(&data, b"abc")?;
            let sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
            fs::write(&report, format!("sha256:{sha}\n"))?;
            let mut line = [0; 4096];
            assert_eq!(verify_report(&report, &mut line, &data)?, sha);
            fs::write(&data, b"different")?;
            assert_eq!(
                verify_report(&report, &mut line, &data)
                    .unwrap_err()
                    .to_string(),
                "NAR digest"
            );
            Ok(())
        })
    }
}
