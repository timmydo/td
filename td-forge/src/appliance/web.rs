//! The image supplies the identities, paths and network bindings for both origins.
use super::{forge, invalid, BIN, INTERVAL, REPO};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

const PUBLIC: &str = "/var/lib/td/forge-public";
const REVIEW: &str = "/var/lib/td/forge-review";
const SNAPSHOT: &str = "/var/lib/td/forge-snapshots/main";
const PUBLIC_RUN: &str = "/run/td-public";
const REVIEW_RUN: &str = "/run/td-review-web";

struct Origin<'a> {
    host: &'a str,
    email: &'a str,
    directory: &'a str,
}

fn parse(text: &str) -> io::Result<Origin<'_>> {
    let mut fields = text.strip_suffix('\n').ok_or_else(invalid)?.split(' ');
    let (Some(host), Some(email), Some(directory), Some("--accept-terms"), None) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return Err(invalid());
    };
    if [host, email, directory]
        .iter()
        .any(|field| field.is_empty() || !field.bytes().all(|b| b.is_ascii_graphic()))
        || host.starts_with('-')
        || !directory.starts_with("https://")
    {
        return Err(invalid());
    }
    Ok(Origin {
        host,
        email,
        directory,
    })
}

fn load<'a>(path: &str, buf: &'a mut [u8; 2049]) -> io::Result<Option<Origin<'a>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let n = io::copy(&mut file.take(buf.len() as u64), &mut &mut buf[..])? as usize;
    let bytes = buf.get(..n).filter(|_| n < buf.len()).ok_or_else(invalid)?;
    parse(std::str::from_utf8(bytes).map_err(|_| invalid())?).map(Some)
}

pub(super) fn operator(op: &str, mut words: std::str::Split<'_, char>) -> io::Result<()> {
    load(PUBLIC, &mut [0; 2049])?.ok_or_else(invalid)?;
    match op {
        "init-public" if words.next().is_none() => Err(Command::new(BIN)
            .args([op, SNAPSHOT, "--group-read"])
            .exec()),
        "public-status" if words.next().is_none() => {
            Err(Command::new(BIN).args([op, SNAPSHOT]).exec())
        }
        "publish-public" => {
            let (Some(ticket), Some(result), Some(old), None) =
                (words.next(), words.next(), words.next(), words.next())
            else {
                return Err(invalid());
            };
            Err(forge(op).args([ticket, result, old, SNAPSHOT]).exec())
        }
        _ => Err(invalid()),
    }
}

fn command(role: &str, origin: &Origin<'_>) -> io::Result<Command> {
    let mut cmd = Command::new("/bin/td-https");
    cmd.args([origin.host, origin.email, origin.directory]);
    match role {
        "public-https" => {
            cmd.args([
                "/var/home/td-https/account",
                "/run/td-public/public.sock",
                "0.0.0.0:8080",
                "0.0.0.0:8443",
                "--accept-terms",
            ]);
        }
        "review-https" => {
            cmd.args([
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
                "0.0.0.0:8081",
                "0.0.0.0:8444",
                "--accept-terms",
                "--review",
            ]);
        }
        "public-scgi" => {
            cmd = Command::new(BIN);
            cmd.args([role, SNAPSHOT, PUBLIC_RUN]);
        }
        "review-scgi" => {
            cmd = forge(role);
            cmd.args([origin.host, "operator", REVIEW_RUN]);
        }
        _ => return Err(invalid()),
    }
    Ok(cmd)
}

pub(super) fn service(role: &str) -> io::Result<()> {
    let mut a = [0; 2049];
    let mut b = [0; 2049];
    let public = load(PUBLIC, &mut a)?;
    let review = load(REVIEW, &mut b)?;
    if let (Some(p), Some(r)) = (&public, &review) {
        if p.host.eq_ignore_ascii_case(r.host) {
            return Err(invalid());
        }
    }
    let selected = match role {
        "public-https" | "public-scgi" => public,
        "review-https" | "review-scgi" => review,
        _ => return Err(invalid()),
    };
    let Some(origin) = selected else {
        // Enrollment is fixed at image provisioning. Never listen by default.
        loop {
            std::thread::park();
        }
    };
    let required = match role {
        "public-scgi" => Some("/var/lib/td/forge-snapshots/main/current"),
        "review-scgi" => Some(REPO),
        _ => None,
    };
    if let Some(path) = required {
        while !Path::new(path).try_exists()? {
            std::thread::sleep(INTERVAL);
        }
    }
    Err(command(role, &origin)?.exec())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fixed_origins_need_terms_and_disjoint_bindings() {
        let ok = "forge.test ops@example.org https://ca.invalid/directory --accept-terms\n";
        for bad in [
            ok.replace(" --accept-terms", ""),
            ok.replace("--accept-terms", "--accept-terms --review"),
            ok.replace("https://", "http://"),
            ok.replace("forge.test", "--internal-resolve"),
            ok.replace("ops@", "ops\n@"),
            ok.repeat(2),
        ] {
            assert!(parse(&bad).is_err());
        }
        let origin = parse(ok).unwrap();
        let args = |role| {
            command(role, &origin)
                .unwrap()
                .get_args()
                .map(|s| s.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(args("public-scgi"), ["public-scgi", SNAPSHOT, PUBLIC_RUN]);
        assert_eq!(
            args("review-scgi"),
            ["review-scgi", REPO, "forge.test", "operator", REVIEW_RUN]
        );
        assert_eq!(
            args("public-https"),
            [
                "forge.test",
                "ops@example.org",
                "https://ca.invalid/directory",
                "/var/home/td-https/account",
                "/run/td-public/public.sock",
                "0.0.0.0:8080",
                "0.0.0.0:8443",
                "--accept-terms",
            ]
        );
        assert_eq!(
            args("review-https"),
            [
                "forge.test",
                "ops@example.org",
                "https://ca.invalid/directory",
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
                "0.0.0.0:8081",
                "0.0.0.0:8444",
                "--accept-terms",
                "--review",
            ]
        );
    }
}
