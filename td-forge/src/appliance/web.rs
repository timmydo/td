//! The image supplies the identities, paths and network bindings for both origins.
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

const PUBLIC: &str = "/var/lib/td/forge-public";
const REVIEW: &str = "/var/lib/td/forge-review";
const LISTEN: &str = "/var/lib/td/forge-listen";
const SNAPSHOT: &str = "/var/lib/td/forge-snapshots/main";
const PUBLIC_RUN: &str = "/run/td-public";
const PASSKEYS: &str = "/var/home/td-git/review-passkeys";
const REVIEW_RUN: &str = "/run/td-review-web";

const PUBLIC_INGRESS: &str = "/run/td-public-ingress";
const REVIEW_INGRESS: &str = "/run/td-review-ingress";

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
    trusted_file(PUBLIC)?;
    trusted_file(REVIEW)?;
    Ok(true)
}

fn drop_to_router(direct: bool) -> Command {
    let mut cmd = Command::new("/bin/td-login");
    cmd.env_clear().args([
        "exec-service-as",
        "td-route",
        "--",
        BIN,
        "appliance",
        if direct {
            "https-router-direct"
        } else {
            "https-router"
        },
    ]);
    cmd
}

pub(super) fn start_router() -> io::Result<()> {
    let direct = direct()?;
    let mut cmd = drop_to_router(direct);
    if direct {
        // Only this unit's exec chain inherits the listeners. Logs use stderr.
        cmd.stdin(OwnedFd::from(TcpListener::bind("0.0.0.0:80")?))
            .stdout(OwnedFd::from(TcpListener::bind("0.0.0.0:443")?));
    }
    Err(cmd.exec())
}

fn router(public: &Origin<'_>, review: &Origin<'_>, direct: bool) -> Command {
    let mut cmd = Command::new("/bin/td-https");
    if direct {
        cmd.arg("--route-stdio");
    } else {
        cmd.args(["--route", "0.0.0.0:8080", "0.0.0.0:8443"]);
    }
    cmd.args([public.host, PUBLIC_INGRESS, review.host, REVIEW_INGRESS]);
    cmd
}

fn command(role: &str, origin: &Origin<'_>, shared: bool) -> io::Result<Command> {
    let mut cmd = Command::new("/bin/td-https");
    cmd.args([origin.host, origin.email, origin.directory]);
    match role {
        "public-https" => {
            cmd.args(["/var/home/td-https/account", "/run/td-public/public.sock"]);
            if shared {
                cmd.args(["--routed", PUBLIC_INGRESS, "443"]);
            } else {
                cmd.args(["0.0.0.0:8080", "0.0.0.0:8443"]);
            }
            cmd.args(["--accept-terms", "--git-protocol"]);
        }
        "review-https" => {
            cmd.args([
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
            ]);
            if shared {
                cmd.args(["--routed", REVIEW_INGRESS, "443"]);
            } else {
                cmd.args(["0.0.0.0:8081", "0.0.0.0:8444"]);
            }
            cmd.args([
                "--accept-terms",
                "--session-cookie",
                crate::scgi::REVIEW_COOKIE,
            ]);
        }
        "public-scgi" => {
            cmd = Command::new(BIN);
            cmd.args([role, SNAPSHOT, PUBLIC_RUN]);
        }
        "review-scgi" => {
            cmd = forge(role);
            cmd.args([
                origin.host,
                "operator",
                REVIEW_RUN,
                "--passkeys",
                PASSKEYS,
                "--appliance-keys",
            ]);
        }
        _ => return Err(invalid()),
    }
    Ok(cmd)
}

fn origins<'a>(
    a: &'a mut [u8; 2049],
    b: &'a mut [u8; 2049],
) -> io::Result<(Option<Origin<'a>>, Option<Origin<'a>>)> {
    let public = load(PUBLIC, a)?;
    let review = load(REVIEW, b)?;
    if (public.is_none() || review.is_none()) && Path::new(LISTEN).try_exists()? {
        return Err(invalid());
    }
    if public
        .as_ref()
        .or(review.as_ref())
        .is_some_and(|o| o.deferred)
    {
        let dir = std::fs::symlink_metadata(Path::new(APPROVAL).parent().ok_or_else(invalid)?)?;
        if !dir.is_dir() || dir.uid() != 980 || dir.mode() & 0o7777 != 0o711 {
            return Err(invalid());
        }
    }
    Ok((public, review))
}

pub(super) fn activation(op: &str, words: std::str::Split<'_, char>) -> io::Result<()> {
    let mut a = [0; 2049];
    let mut b = [0; 2049];
    let (public, review) = origins(&mut a, &mut b)?;
    validate(public.as_ref(), review.as_ref())?;
    acme::request(
        public.as_ref(),
        review.as_ref(),
        Path::new(APPROVAL),
        op,
        words,
        &mut io::stdout().lock(),
    )
}

pub(super) fn service(role: &str) -> io::Result<()> {
    let mut a = [0; 2049];
    let mut b = [0; 2049];
    let (public, review) = origins(&mut a, &mut b)?;
    let Some(mut command) = select(role, public.as_ref(), review.as_ref())? else {
        return Ok(());
    };
    if matches!(role, "public-https" | "review-https") {
        acme::wait(public.as_ref(), review.as_ref(), Path::new(APPROVAL))?;
    }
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
    Err(command.exec())
}

fn validate(public: Option<&Origin<'_>>, review: Option<&Origin<'_>>) -> io::Result<()> {
    if let (Some(p), Some(r)) = (public, review) {
        if p.host.eq_ignore_ascii_case(r.host) || p.deferred != r.deferred {
            return Err(invalid());
        }
    }
    Ok(())
}

fn select(
    role: &str,
    public: Option<&Origin<'_>>,
    review: Option<&Origin<'_>>,
) -> io::Result<Option<Command>> {
    validate(public, review)?;
    let selected = match role {
        "https-router" => return Ok(public.zip(review).map(|(p, r)| router(p, r, false))),
        "https-router-direct" => {
            let (p, r) = public.zip(review).ok_or_else(invalid)?;
            return Ok(Some(router(p, r, true)));
        }
        "public-https" | "public-scgi" => public,
        "review-https" | "review-scgi" => review,
        _ => return Err(invalid()),
    };
    selected
        .map(|origin| command(role, origin, public.is_some() && review.is_some()))
        .transpose()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn both_router_modes_pass_through_the_fixed_service_identity() {
        for (direct, role) in [(false, "https-router"), (true, "https-router-direct")] {
            let cmd = drop_to_router(direct);
            assert_eq!(cmd.get_program(), "/bin/td-login");
            assert!(cmd.get_args().eq([
                "exec-service-as",
                "td-route",
                "--",
                "/bin/td-forge",
                "appliance",
                role
            ]));
        }
    }

    #[test]
    fn only_a_pair_enables_routing() {
        let p = parse("forge.test ops@example.org https://ca.invalid/directory --accept-terms\n")
            .unwrap();
        let r = parse("review.test ops@example.org https://ca.invalid/directory --accept-terms\n")
            .unwrap();
        for (a, b) in [(None, None), (Some(&p), None), (None, Some(&r))] {
            assert!(select("https-router", a, b).unwrap().is_none());
            assert!(select("https-router-direct", a, b).is_err());
        }
        assert!(select("https-router", Some(&p), Some(&p)).is_err());
        let alias = Origin {
            host: "FORGE.TEST",
            ..p
        };
        assert!(select("https-router", Some(&p), Some(&alias)).is_err());
        assert!(select("public-https", None, Some(&r)).unwrap().is_none());
        assert!(select("review-https", Some(&p), None).unwrap().is_none());
        let args = |name| {
            select(name, Some(&p), Some(&r))
                .unwrap()
                .unwrap()
                .get_args()
                .map(|s| s.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            args("https-router"),
            [
                "--route",
                "0.0.0.0:8080",
                "0.0.0.0:8443",
                "forge.test",
                "/run/td-public-ingress",
                "review.test",
                "/run/td-review-ingress"
            ]
        );
        assert_eq!(
            args("https-router-direct"),
            [
                "--route-stdio",
                "forge.test",
                "/run/td-public-ingress",
                "review.test",
                "/run/td-review-ingress"
            ]
        );
        assert_eq!(
            args("public-https"),
            [
                "forge.test",
                "ops@example.org",
                "https://ca.invalid/directory",
                "/var/home/td-https/account",
                "/run/td-public/public.sock",
                "--routed",
                "/run/td-public-ingress",
                "443",
                "--accept-terms",
                "--git-protocol",
            ]
        );
        assert_eq!(
            args("review-https"),
            [
                "review.test",
                "ops@example.org",
                "https://ca.invalid/directory",
                "/var/home/td-review-https/account",
                "/run/td-review-web/review.sock",
                "--routed",
                "/run/td-review-ingress",
                "443",
                "--accept-terms",
                "--session-cookie",
                "__Host-td-review"
            ]
        );
    }
    #[test]
    fn deferred_origins_are_valid_enrollment() {
        let a = parse("code.test op@test.org https://ca.test/dir --defer-acme\n").unwrap();
        let b = parse("review.test op@test.org https://ca.test/dir --accept-terms\n").unwrap();
        assert!(select("public-https", Some(&a), Some(&b)).is_err());
    }

    #[test]
    fn fixed_origins_need_terms_and_disjoint_bindings() {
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
        let args = |role: &str| {
            let public = role.starts_with("public-");
            select(
                role,
                public.then_some(&origin),
                (!public).then_some(&origin),
            )
            .unwrap()
            .unwrap()
            .get_args()
            .map(|s| s.to_str().unwrap().to_string())
            .collect::<Vec<_>>()
        };
        assert_eq!(args("public-scgi"), ["public-scgi", SNAPSHOT, PUBLIC_RUN]);
        assert_eq!(
            args("review-scgi"),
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
                "--git-protocol",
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
                "--session-cookie",
                "__Host-td-review",
            ]
        );
    }
}
