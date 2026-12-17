//! One forced SSH command per process. Only the operator's argv selects
//! a context, grants authority or names local files.
use crate::profile::{Profile, Provider, Result};
use std::io::Write;
use std::path::Path;

const DENIED: &str = "agent operation not authorized";

pub(super) fn serve(
    p: &Profile<'_>,
    dir: &str,
    policy: &[&str],
    out: &mut impl Write,
) -> Result<()> {
    let request = std::env::var("SSH_ORIGINAL_COMMAND").map_err(|_| DENIED)?;
    let grant = match policy {
        [] => None,
        ["--allow-provision", archive, version]
            if p.environment == "rehearsal"
                && p.dns.is_none()
                && Path::new(archive).is_absolute() =>
        {
            Some((*archive, *version))
        }
        _ => return Err(DENIED),
    };
    let ops: &[&str] = match request.as_str() {
        "plan forge" => return crate::operation(p, "plan", &[], out),
        "preflight forge" => &["preflight"],
        "status forge" => &["status"],
        "apply forge" => {
            let (archive, version) = grant.ok_or(DENIED)?;
            &["provision-verified", archive, version]
        }
        _ => return Err(DENIED),
    };
    match &p.provider {
        Provider::Gcp(_) => crate::providers::gcp::cloud::run(p, dir, ops, out),
    }
}
