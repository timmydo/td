//! One operator decision covers the exact set of enrolled gateway roles.
use super::{invalid, Origin, INTERVAL};
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

fn settings<'a>(
    public: Option<&Origin<'_>>,
    review: Option<&Origin<'_>>,
    storage: &'a mut [u8; 4200],
) -> io::Result<&'a [u8]> {
    let mut dst = &mut storage[..];
    for (role, origin) in [("public", public), ("review", review)] {
        if let Some(Origin {
            host,
            email,
            directory,
            ..
        }) = origin
        {
            writeln!(dst, "{role} {host} {email} {directory}")?;
        }
    }
    let left = dst.len();
    storage
        .get(..storage.len() - left)
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)
}

fn digest<'a>(settings: &[u8], buf: &'a mut [u8; 64]) -> io::Result<&'a str> {
    let id = crate::hash(td_git::Format::Sha256, settings);
    td_alloc::format_into(buf, format_args!("{id}")).map_err(|_| invalid())
}

fn approved(path: &Path, expected: &str) -> io::Result<bool> {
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

pub(super) fn wait(
    public: Option<&Origin<'_>>,
    review: Option<&Origin<'_>>,
    path: &Path,
) -> io::Result<()> {
    if public.or(review).is_some_and(|o| o.deferred) {
        let mut buf = [0; 64];
        let expected = digest(settings(public, review, &mut [0; 4200])?, &mut buf)?;
        while !approved(path, expected)? {
            std::thread::sleep(INTERVAL);
        }
    }
    Ok(())
}

pub(super) fn request(
    public: Option<&Origin<'_>>,
    review: Option<&Origin<'_>>,
    path: &Path,
    op: &str,
    mut words: std::str::Split<'_, char>,
    out: &mut impl Write,
) -> io::Result<()> {
    let mut lines = [0; 4200];
    let settings = settings(public, review, &mut lines)?;
    let mut buf = [0; 64];
    let expected = digest(settings, &mut buf)?;
    let deferred = public.or(review).is_some_and(|o| o.deferred);
    let state = match (op, words.next(), words.next(), words.next()) {
        ("https-status", None, None, None) if !deferred => "immediate",
        ("https-status", None, None, None) if !approved(path, expected)? => "deferred",
        ("https-status", None, None, None) => "enabled",
        ("enable-https", Some(id), Some("--accept-terms"), None) if deferred && id == expected => {
            // Public digest only. The gateways must be able to read it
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
    fn only_explicit_consent_for_the_current_enrollment_unlocks_gateways() -> io::Result<()> {
        let dir = td_fs::TempDir::new("acme-consent")?;
        let path = dir.join("approved");
        let p = parse("code.example op@test.org https://ca.test/a --defer-acme\n")?;
        let r = parse("review.example op@test.org https://ca.test/a --defer-acme\n")?;
        let call = |public, review, cmd: &str| {
            let mut fields = cmd.split(' ');
            let mut out = Vec::new();
            request(
                public,
                review,
                &path,
                fields.next().unwrap(),
                fields,
                &mut out,
            )?;
            io::Result::Ok(String::from_utf8(out).unwrap())
        };
        let status = || call(Some(&p), Some(&r), "https-status");
        let text = status()?;
        let (first, lines) = text.split_once('\n').unwrap();
        assert_eq!(lines,"public code.example op@test.org https://ca.test/a\nreview review.example op@test.org https://ca.test/a\n");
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
            assert!(call(Some(&p), Some(&r), &bad).is_err());
        }
        assert!(call(None, None, "https-status").is_err());
        assert!(!path.exists());
        for _ in 0..2 {
            assert!(call(Some(&p), Some(&r), &enable)?.starts_with("enabled "));
            assert_eq!(status()?, text.replace("deferred ", "enabled "));
            assert!(approved(&path, id)?);
        }
        let changed = parse("code.example op@test.org https://ca.test/b --defer-acme\n")?;
        let other = parse("code.example alt@test.org https://ca.test/a --defer-acme\n")?;
        for (a, b) in [
            (Some(&changed), Some(&r)),
            (Some(&other), Some(&r)),
            (Some(&r), Some(&p)),
            (None, Some(&r)),
            (Some(&p), None),
        ] {
            assert!(call(a, b, "https-status")?.starts_with("deferred "));
            assert!(call(a, b, &enable).is_err());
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
