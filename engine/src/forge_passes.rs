//! What a forge worker lends a check and gets back from it (CHECKS.md,
//! "Reused passes"): the passes of earlier checks, each by the digest of
//! all its step reads, and this check's own answers by the same digests.
//! td-builder and td-recipe-eval use both; the worker's side is td-forge's
//! `ready/passes.rs`.

use std::io::{Error, ErrorKind, Read, Write};
use std::path::Path;

use crate::allocation::{self, Alloc};

/// The lent passes, relative to the checkout: `MAGIC`, then a line
/// `KEY COMMIT` each. Without the file nothing is reused or answered.
pub const LENT: &str = ".td-build-cache/forge-passes";
/// The answers: a line `pass KEY` or `fail KEY` each.
pub const ANSWERS: &str = ".td-build-cache/forge-answers";
pub const MAGIC: &str = "td-forge-passes 1\n";
const LIMIT: u64 = 8 << 20;

fn at<'a>(root: &Path, file: &str, buf: &'a mut [u8; 4096]) -> std::io::Result<&'a Path> {
    allocation::format_into(buf, format_args!("{}/{file}", root.display()))
        .map(Path::new)
        .map_err(|_| Error::from(ErrorKind::InvalidInput))
}

/// The passes lent to this check.
#[derive(Debug)]
pub struct Passes(String);

impl Passes {
    /// None outside forge mode and where the worker lent no list.
    pub fn lent(admission: &Alloc, root: &Path) -> Option<Self> {
        let forge = std::env::var_os(crate::exit::CHECK_FORGE_ENV)?;
        (forge == "1")
            .then(|| Self::read(admission, root))
            .flatten()
    }

    /// A list that cannot be read in whole is none.
    pub fn read(admission: &Alloc, root: &Path) -> Option<Self> {
        let mut path = [0; 4096];
        let file = std::fs::File::open(at(root, LENT, &mut path).ok()?).ok()?;
        let mut input = file.take(LIMIT + 1);
        let mut bytes = Vec::new();
        let mut chunk = [0; 16384];
        loop {
            let n = match input.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            };
            allocation::extend_from_slice_in(admission, &mut bytes, chunk.get(..n)?).ok()?;
        }
        let text = String::from_utf8(bytes).ok()?;
        (text.len() as u64 <= LIMIT && text.starts_with(MAGIC) && text.ends_with('\n'))
            .then_some(Self(text))
    }

    /// The commit whose check passed the step `key` is the digest of.
    pub fn commit(&self, key: &str) -> Option<&str> {
        if !digest(key) {
            return None;
        }
        self.0
            .lines()
            .skip(1)
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
            .filter(|commit| matches!(commit.len(), 40 | 64) && hex(commit))
    }
}

fn hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn digest(key: &str) -> bool {
    key.len() == 64 && hex(key)
}

/// Start the answers empty, where a list was lent.
pub fn start(root: &Path) -> std::io::Result<()> {
    let mut path = [0; 4096];
    if at(root, LENT, &mut path)?.try_exists()? {
        std::fs::File::create(at(root, ANSWERS, &mut path)?)?;
    }
    Ok(())
}

/// Append how the step of `key` ended. Nothing where no answers were
/// started. A line lands whole however many processes append.
pub fn answer(root: &Path, key: &str, passed: bool) -> std::io::Result<()> {
    if !digest(key) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut path = [0; 4096];
    let mut file = match std::fs::OpenOptions::new()
        .append(true)
        .open(at(root, ANSWERS, &mut path)?)
    {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let word = if passed { "pass" } else { "fail" };
    let mut line = [0; 80];
    let line = allocation::format_into(&mut line, format_args!("{word} {key}\n"))
        .map_err(|_| Error::from(ErrorKind::InvalidInput))?;
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "a1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718";
    const B: &str = "b1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718a1b2c3d4e5f60718";
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn root() -> crate::test_temp::TempDir {
        let root = crate::test_temp::TempDir::new("td-forge-passes").unwrap();
        std::fs::create_dir_all(root.path().join(".td-build-cache")).unwrap();
        root
    }

    #[test]
    fn a_pass_is_found_by_its_whole_key_only() {
        let held = root();
        let root = held.path();
        let read = |text: &str| {
            std::fs::write(root.join(LENT), text).unwrap();
            Passes::read(&Alloc::UNLIMITED, root)
        };
        assert!(Passes::read(&Alloc::UNLIMITED, root).is_none());
        let passes = read(&format!("{MAGIC}{B} {COMMIT}\n{A} {COMMIT}\n")).unwrap();
        assert_eq!(passes.commit(A), Some(COMMIT));
        assert_eq!(passes.commit(&A.replace('a', "c")), None);
        assert_eq!(passes.commit(&A[..40]), None);
        assert_eq!(passes.commit(""), None);
        let odd = read(&format!("{MAGIC}{A} elsewhere\n")).unwrap();
        assert_eq!(odd.commit(A), None);
        assert_eq!(read(MAGIC).unwrap().commit(A), None);
        for bad in [
            "",
            &format!("{A} {COMMIT}\n"),
            &format!("{MAGIC}{A} {COMMIT}"),
        ] {
            assert!(read(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn answers_are_kept_only_where_a_list_was_lent() {
        let held = root();
        let root = held.path();
        start(root).unwrap();
        answer(root, A, true).unwrap();
        assert!(!root.join(ANSWERS).exists());
        std::fs::write(root.join(LENT), MAGIC).unwrap();
        std::fs::write(root.join(ANSWERS), "left over\n").unwrap();
        start(root).unwrap();
        answer(root, A, true).unwrap();
        answer(root, B, false).unwrap();
        assert!(answer(root, "short", true).is_err());
        let text = std::fs::read_to_string(root.join(ANSWERS)).unwrap();
        assert_eq!(text, format!("pass {A}\nfail {B}\n"));
    }
}
