//! One operator decision covers the exact current review origin.
use super::{invalid, Origin};
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(super) fn settings<'a>(
    review: &Origin<'_>,
    storage: &'a mut [u8; 2100],
) -> io::Result<&'a [u8]> {
    let mut dst = &mut storage[..];
    let Origin {
        host,
        email,
        directory,
        ..
    } = review;
    writeln!(dst, "review {host} {email} {directory}")?;
    let left = dst.len();
    storage.get(..storage.len() - left).ok_or_else(invalid)
}

pub(super) fn digest<'a>(settings: &[u8], buf: &'a mut [u8; 64]) -> io::Result<&'a str> {
    let id = crate::hash(td_git::Format::Sha256, settings);
    td_alloc::format_into(buf, format_args!("{id}")).map_err(|_| invalid())
}

pub(super) fn approved(path: &Path, expected: &str) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    let (file, meta) = td_fs::open_real_file(path, "ACME approval")?;
    if meta.nlink() != 1 || meta.mode() & 0o7777 != 0o644 {
        return Err(invalid());
    }
    let mut buf = [0; 65];
    let n = io::copy(&mut file.take(65), &mut &mut buf[..])? as usize;
    Ok(buf.get(..n) == Some(expected.as_bytes()))
}

/// `STATE DIGEST`, then the settings line the digest covers.
pub(super) fn status(review: &Origin<'_>, path: &Path, out: &mut impl Write) -> io::Result<()> {
    request(Some(review), path, "https-status", None, out)
}

pub(super) fn request(
    review: Option<&Origin<'_>>,
    path: &Path,
    op: &str,
    mut words: Option<std::str::Split<'_, char>>,
    out: &mut impl Write,
) -> io::Result<()> {
    let review = review.ok_or_else(invalid)?;
    let mut lines = [0; 2100];
    let settings = settings(review, &mut lines)?;
    let mut buf = [0; 64];
    let expected = digest(settings, &mut buf)?;
    let deferred = review.deferred;
    let mut word = || words.as_mut().and_then(Iterator::next);
    let state = match (op, word(), word(), word()) {
        ("https-status", None, None, None) if !deferred => "immediate",
        ("https-status", None, None, None) if !approved(path, expected)? => "deferred",
        ("https-status", None, None, None) => "enabled",
        ("enable-https", Some(id), Some("--accept-terms"), None) if deferred && id == expected => {
            // Public digest only. The gateway must be able to read it
            // even under a restrictive SSH umask.
            td_fs::replace_with(path, expected.as_bytes(), 0o600, |f| {
                f.set_permissions(Permissions::from_mode(0o644))
            })?;
            "enabled"
        }
        _ => return Err(invalid()),
    };
    writeln!(out, "{state} {expected}")?;
    out.write_all(settings)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::parse;
    use super::*;

    #[test]
    fn only_explicit_consent_for_the_current_enrollment_unlocks_the_gateway() -> io::Result<()> {
        let dir = td_fs::TempDir::new("acme-consent")?;
        let path = dir.join("approved");
        let r = parse("review.example op@test.org https://ca.test/a --defer-acme\n")?;
        let immediate = parse("review.example op@test.org https://ca.test/a --accept-terms\n")?;
        let changed = [
            "review.example op@test.org https://ca.test/b --defer-acme\n",
            "review.example alt@test.org https://ca.test/a --defer-acme\n",
            "code.example op@test.org https://ca.test/a --defer-acme\n",
        ]
        .map(parse);
        let changed = changed.into_iter().collect::<io::Result<Vec<_>>>()?;
        let call = |review, cmd: &str| {
            let mut fields = cmd.split(' ');
            let mut out = Vec::new();
            request(
                review,
                &path,
                fields.next().unwrap(),
                Some(fields),
                &mut out,
            )?;
            io::Result::Ok(String::from_utf8(out).unwrap())
        };
        let status = || call(Some(&r), "https-status");
        let text = status()?;
        let (first, lines) = text.split_once('\n').unwrap();
        assert_eq!(
            lines,
            "review review.example op@test.org https://ca.test/a\n"
        );
        let id = first.strip_prefix("deferred ").unwrap();
        assert_eq!(id.len(), 64);
        let enable = format!("enable-https {id} --accept-terms");
        for bad in [
            "https-status extra".to_owned(),
            format!("enable-https {id}"),
            format!("enable-https {id}  --accept-terms"),
            format!("{enable} extra"),
            "enable-https bad --accept-terms".to_owned(),
        ] {
            assert!(call(Some(&r), &bad).is_err());
        }
        assert!(call(None, "https-status").is_err());
        assert!(call(None, &enable).is_err());
        assert!(!path.exists());
        for _ in 0..2 {
            assert!(call(Some(&r), &enable)?.starts_with("enabled "));
            assert_eq!(status()?, text.replace("deferred ", "enabled "));
            assert!(approved(&path, id)?);
        }
        assert!(call(Some(&immediate), "https-status")?.starts_with(&format!("immediate {id}\n")));
        assert!(call(Some(&immediate), &enable).is_err());
        for changed in &changed {
            assert!(call(Some(changed), "https-status")?.starts_with("deferred "));
            assert!(call(Some(changed), &enable).is_err());
        }
        fs::write(&path, format!("{id}\n"))?;
        assert!(!approved(&path, id)?);
        fs::remove_file(&path)?;
        fs::write(dir.join("other"), id)?;
        std::os::unix::fs::symlink("other", &path)?;
        assert!(status().is_err());
        Ok(())
    }
}
