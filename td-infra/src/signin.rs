//! One browser sign-in for either provider: the page opens on this
//! computer, the authorization code comes back on loopback, and what
//! follows runs through td-net. No secret reaches a stream or an argument.
use crate::{admin, context, profile::Result};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use td_alloc::format_into;
use td_primitives::{
    ct, random,
    sha::{Digest, Sha256},
};

mod callback;
mod desktop;
pub(crate) use desktop::{handoff, Browser, Handoff};
#[path = "../../net/src/infra/syntax.rs"]
pub(crate) mod syntax;

const FAILED: &str = "sign-in failed";
pub(crate) const MESSAGE: usize = 16384;

pub(crate) struct Secret<const N: usize>(pub [u8; N]);
impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        ct::zero(&mut self.0);
    }
}

/// A provider's sign-in page, as this program meets it.
pub(crate) struct Site<'a> {
    pub name: &'static str,
    /// How the provider lets a redirect name this computer.
    pub loopback: &'static str,
    /// What the provider calls itself, should its answer say.
    pub issuer: &'a str,
    /// Which account the person should choose.
    pub signer: &'a dyn fmt::Display,
    pub page: &'a dyn Fn(&Link<'_>, &mut fmt::Formatter<'_>) -> fmt::Result,
}

/// What one attempt adds to the page's address.
pub(crate) struct Link<'a> {
    pub port: u16,
    pub challenge: &'a str,
    pub state: &'a str,
}

struct Address<'a>(&'a Site<'a>, Link<'a>);

impl fmt::Display for Address<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (self.0.page)(&self.1, f)
    }
}

/// What the person's approval brought back, to be redeemed once.
pub(crate) struct Answer<'a> {
    pub port: u16,
    pub code: &'a str,
    pub verifier: &'a str,
}

pub(crate) fn base64url<'a>(raw: &[u8; 32], out: &'a mut [u8; 44]) -> Result<&'a str> {
    td_encoding::base64_into(raw, out).ok_or(FAILED)?;
    for b in out.iter_mut() {
        match *b {
            b'+' => *b = b'-',
            b'/' => *b = b'_',
            _ => (),
        }
    }
    std::str::from_utf8(out.as_slice().strip_suffix(b"=").ok_or(FAILED)?).map_err(|_| FAILED)
}

fn nonce(buf: &mut [u8; 44]) -> Result<&str> {
    let mut raw = Secret([0; 32]);
    random::fill(&mut raw.0).map_err(|_| "cannot generate OAuth randomness")?;
    base64url(&raw.0, buf)
}

/// Opens the page, waits for the person and hands the code to `redeem`.
pub(crate) fn browse<T>(
    operator: &mut impl Write,
    handoff: &Handoff<'_>,
    site: &Site<'_>,
    redeem: impl FnOnce(&Answer<'_>) -> Result<T>,
) -> Result<T> {
    let mut state = Secret([0; 44]);
    let state = nonce(&mut state.0)?;
    let mut verifier = Secret([0; 44]);
    let verifier = nonce(&mut verifier.0)?;
    let mut encoded = [0; 44];
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()), &mut encoded)?;
    let mut code = Secret([0; 4096]);
    let (port, code) = callback::receive(operator, handoff, site, challenge, state, &mut code.0)?;
    redeem(&Answer {
        port,
        code,
        verifier,
    })
}

/// One run of td-net's `infra` with `parts` on its standard input.
pub(crate) fn call(
    helper: &str,
    args: &[&str],
    parts: &[&[u8]],
    limit: Duration,
    out: &mut [u8],
) -> Result<usize> {
    const FAILED: &str = "helper exchange failed";
    if !Path::new(helper).is_absolute() {
        return Err("expected absolute td-net path");
    }
    let (reader, mut writer) = UnixStream::pair().map_err(|_| FAILED)?;
    writer.set_nonblocking(true).map_err(|_| FAILED)?;
    for part in parts {
        writer.write_all(part).map_err(|_| FAILED)?;
    }
    drop(writer);
    let mut command = Command::new(helper);
    command.env_clear().arg("infra").args(args);
    let input = Stdio::from(OwnedFd::from(reader));
    let (status, size) =
        admin::exchange_with_input(command, input, limit, out).map_err(|_| FAILED)?;
    if status.success() {
        return Ok(size);
    }
    if let ["operator" | "azure", ..] = args {
        if let Some(&(_, _, label)) = syntax::OPERATOR_FAILURES
            .iter()
            .find(|&&(code, _, _)| Some(code) == status.code())
        {
            return Err(label);
        }
    }
    Err(FAILED)
}

/// Replaces a context's stored token by the one `login` writes, or clears
/// it. A file there that is not private stops both before anyone signs in.
pub(crate) fn store<F>(dir: &str, leaf: &str, login: Option<F>) -> Result<()>
where
    F: FnOnce(&mut [u8]) -> Result<usize>,
{
    let mut path = [0; 4096];
    let file = context::path(dir, leaf, &mut path)?;
    let present = match fs::symlink_metadata(file) {
        Ok(meta) => {
            context::check_file(&meta)?;
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return Err("cannot inspect stored credential"),
    };
    if let Some(login) = login {
        let mut token = Secret([0; syntax::MAX_TOKEN]);
        let used = login(&mut token.0)?;
        td_fs::replace(Path::new(file), token.0.get(..used).ok_or(FAILED)?, 0o600)
            .map_err(|_| "cannot store credential")?;
    } else if present {
        fs::remove_file(file)
            .and_then(|()| fs::File::open(dir)?.sync_all())
            .map_err(|_| "cannot clear stored credential")?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn pkce_rfc7636_appendix_b() {
    let verifier = b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    assert_eq!(
        base64url(&Sha256::digest(verifier), &mut [0; 44]),
        Ok("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
    );
}
