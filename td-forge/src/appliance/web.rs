//! The image supplies the identities, paths and network bindings for the review origin.
use super::{forge, invalid, BIN, INTERVAL, REPO};
use std::fs::File;
use std::io::{self, Read};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

mod acme;
const APPROVAL: &str = "/var/lib/td/forge-acme/approved";

const REVIEW: &str = "/var/lib/td/forge-review";
const LISTEN: &str = "/var/lib/td/forge-listen";
const PASSKEYS: &str = "/var/home/td-git/review-passkeys";
const REVIEW_RUN: &str = "/run/td-review-web";

struct Origin<'a> {
    host: &'a str,
    email: &'a str,
    directory: &'a str,
    deferred: bool,
}

fn parse(text: &str) -> io::Result<Origin<'_>> {
    let mut fields = text.strip_suffix('\n').ok_or_else(invalid)?.split(' ');
    let (
        Some(host),
        Some(email),
        Some(directory),
        Some(mode @ ("--accept-terms" | "--defer-acme")),
        None,
    ) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    )
    else {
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
        deferred: mode == "--defer-acme",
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

// td-svc has already checked the common ancestors through the review
// condition. No origin parsing or network reads before td-login.
fn trusted_file(path: &str) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn direct() -> io::Result<bool> {
    match trusted_file(LISTEN) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    }
    let mut buf = [0; 8];
    let n = io::copy(&mut File::open(LISTEN)?.take(8), &mut &mut buf[..])?;
    if buf.get(..n as usize) != Some(b"direct\n".as_slice()) {
        return Err(invalid());
    }
    trusted_file(REVIEW)?;
    Ok(true)
}

fn drop_to_gateway() -> Command {
    let mut cmd = Command::new("/bin/td-login");
    cmd.env_clear().args([
        "exec-service-as",
        "td-review-https",
        "--",
        BIN,
        "appliance",
        "review-https",
    ]);
    cmd
}

pub(super) fn start_review() -> io::Result<()> {
    let mut cmd = drop_to_gateway();
    if direct()? {
        // Only this unit's exec chain inherits the listeners. Logs use stderr.
        cmd.stdin(OwnedFd::from(TcpListener::bind("0.0.0.0:80")?))
            .stdout(OwnedFd::from(TcpListener::bind("0.0.0.0:443")?));
    }
    Err(cmd.exec())
}

fn command(role: &str, origin: &Origin<'_>, inherited: bool) -> io::Result<Command> {
    let cmd = match role {
        "review-https" => {
            let mut cmd = Command::new("/bin/td-https");
            cmd.args([
                origin.host,
                origin.email,
                origin.directory,
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
            ]);
            if inherited {
                cmd.arg("--inherited");
            } else {
                cmd.args(["0.0.0.0:8081", "0.0.0.0:8444"]);
            }
            cmd.args([
                "--accept-terms",
                "--session-cookie",
                crate::scgi::REVIEW_COOKIE,
            ]);
            cmd
        }
        "review-scgi" => {
            let mut cmd = forge(role);
            cmd.args([
                origin.host,
                "operator",
                REVIEW_RUN,
                "--passkeys",
                PASSKEYS,
                "--appliance-keys",
            ]);
            cmd
        }
        _ => return Err(invalid()),
    };
    Ok(cmd)
}

fn origin(buf: &mut [u8; 2049]) -> io::Result<Option<Origin<'_>>> {
    let review = load(REVIEW, buf)?;
    if review.is_none() && Path::new(LISTEN).try_exists()? {
        return Err(invalid());
    }
    if review.as_ref().is_some_and(|o| o.deferred) {
        let dir = std::fs::symlink_metadata(Path::new(APPROVAL).parent().ok_or_else(invalid)?)?;
        if !dir.is_dir() || dir.uid() != 980 || dir.mode() & 0o7777 != 0o711 {
            return Err(invalid());
        }
    }
    Ok(review)
}

pub(super) fn activation(op: &str, words: std::str::Split<'_, char>) -> io::Result<()> {
    let mut buf = [0; 2049];
    let review = origin(&mut buf)?;
    acme::request(
        review.as_ref(),
        Path::new(APPROVAL),
        op,
        words,
        &mut io::stdout().lock(),
    )
}

pub(super) fn service(role: &str) -> io::Result<()> {
    if !matches!(role, "review-https" | "review-scgi") {
        return Err(invalid());
    }
    let mut buf = [0; 2049];
    let Some(review) = origin(&mut buf)? else {
        return Ok(());
    };
    let mut command = if role == "review-https" {
        let command = command(role, &review, direct()?)?;
        acme::wait(&review, Path::new(APPROVAL))?;
        command
    } else {
        while !Path::new(REPO).try_exists()? {
            std::thread::sleep(INTERVAL);
        }
        command(role, &review, false)?
    };
    Err(command.exec())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_launcher_passes_through_the_fixed_service_identity() {
        let cmd = drop_to_gateway();
        assert_eq!(cmd.get_program(), "/bin/td-login");
        assert!(cmd.get_args().eq([
            "exec-service-as",
            "td-review-https",
            "--",
            "/bin/td-forge",
            "appliance",
            "review-https"
        ]));
        assert_eq!(cmd.get_envs().count(), 0);
    }

    #[test]
    fn fixed_origin_needs_terms_and_fixed_bindings() {
        let ok = "forge.test ops@example.org https://ca.invalid/directory --accept-terms\n";
        for bad in [
            ok.replace(" --accept-terms", ""),
            ok.replace("--accept-terms", "--accept-terms --git-protocol"),
            ok.replace("https://", "http://"),
            ok.replace("forge.test", "--internal-resolve"),
            ok.replace("ops@", "ops\n@"),
            ok.repeat(2),
        ] {
            assert!(parse(&bad).is_err());
        }
        let origin = parse(ok).unwrap();
        assert!(!origin.deferred);
        let args = |role: &str, inherited| {
            command(role, &origin, inherited)
                .unwrap()
                .get_args()
                .map(|s| s.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert!(command("public-https", &origin, false).is_err());
        assert_eq!(
            args("review-scgi", false),
            [
                "review-scgi",
                REPO,
                "forge.test",
                "operator",
                REVIEW_RUN,
                "--passkeys",
                PASSKEYS,
                "--appliance-keys"
            ]
        );
        let gateway = |bindings: &[&'static str]| {
            let mut expected = vec![
                "forge.test",
                "ops@example.org",
                "https://ca.invalid/directory",
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
            ];
            expected.extend_from_slice(bindings);
            expected.extend_from_slice(&["--accept-terms", "--session-cookie", "__Host-td-review"]);
            expected
        };
        assert_eq!(
            args("review-https", false),
            gateway(&["0.0.0.0:8081", "0.0.0.0:8444"])
        );
        assert_eq!(args("review-https", true), gateway(&["--inherited"]));
        let text = ok.replace("--accept-terms", "--defer-acme");
        let deferred = parse(&text).unwrap();
        assert!(deferred.deferred);
    }
}
