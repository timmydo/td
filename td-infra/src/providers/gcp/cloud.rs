//! Optional td-net transport. Only the helper opens a provider token.
use super::exchange;
use crate::parse;
use crate::profile::{Profile, Result};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use td_json::arena::Token;

pub(crate) struct Driver<'a> {
    helper: &'a str,
    google: &'a str,
    cloudflare: Option<&'a str>,
}

const ERROR: &str = "td-net request unconfirmed, inspect provider state before retry";

pub(super) fn upload_url<'a>(p: &Profile<'_>, scratch: &'a mut [u8]) -> Result<&'a str> {
    td_alloc::format_into(scratch,format_args!("https://storage.googleapis.com/upload/storage/v1/b/{}/o?uploadType=media&name={}.tar.gz&ifGenerationMatch=0",p.bucket(),p.image())).map_err(|_|"invalid staging URL")
}

const BAD_CHECKSUM: &str = "archive checksum unconfirmed, do not provision this image";

fn archive_crc(file: impl Read, size: u64) -> Result<u32> {
    let mut input = file.take(size);
    let mut chunk = [0; 65536];
    let mut crc = !0;
    while input.limit() != 0 {
        let len = input.read(&mut chunk).map_err(|_| BAD_CHECKSUM)?;
        if len == 0 {
            return Err(BAD_CHECKSUM);
        }
        crc = td_btrfs_format::crc32c::update(crc, chunk.get(..len).ok_or(BAD_CHECKSUM)?);
    }
    Ok(!crc)
}

impl<'a> Driver<'a> {
    fn command(&self, method: &str, url: &str) -> Result<Command> {
        let (provider, file) = if url.starts_with(crate::providers::cloudflare::PREFIX) {
            (
                "cloudflare",
                self.cloudflare.ok_or("missing DNS token file")?,
            )
        } else if url.starts_with("https://compute.googleapis.com/compute/v1/projects/")
            || url.starts_with("https://cloudresourcemanager.googleapis.com/v1/projects/")
            || url.starts_with("https://storage.googleapis.com/storage/v1/b/")
            || url.starts_with("https://storage.googleapis.com/upload/storage/v1/b/")
        {
            ("gcp", self.google)
        } else {
            return Err("unrecognized provider");
        };
        let mut cmd = Command::new(self.helper);
        cmd.args(["infra", provider, file, method, url])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    pub(super) fn exchange(&self, url: &str, body: Option<&str>, out: &mut [u8]) -> Result<usize> {
        let cmd = self.command(if body.is_some() { "POST" } else { "GET" }, url)?;
        execute(cmd, body, out)
    }

    fn upload(
        &self,
        p: &Profile<'_>,
        archive: &str,
        verify: bool,
        output: &mut impl Write,
    ) -> Result<u64> {
        let path = Path::new(archive);
        let base = path
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|name| name.strip_suffix(".tar.gz") == Some(p.image()))
            .ok_or("wrong archive name")?;
        let (file, meta) =
            td_fs::open_real_file(path, "archive").map_err(|_| "cannot open regular archive")?;
        file.try_lock_shared().map_err(|_| "archive busy")?;
        let mut scratch = [0; 512];
        let (cmd, receipt) = if verify {
            let url = td_alloc::format_into(&mut scratch,format_args!("https://storage.googleapis.com/storage/v1/b/{}/o/{base}?fields=bucket,name,generation,size,crc32c,contentEncoding",p.bucket())).map_err(|_|"invalid metadata URL")?;
            (self.command("GET", url)?, "verified-upload")
        } else {
            let mut cmd = self.command("UPLOAD", upload_url(p, &mut scratch)?)?;
            cmd.arg(archive);
            (cmd, "uploaded")
        };
        let mut buf = [0; 65536];
        let n = execute(cmd, None, &mut buf)?;
        let mut tokens = [Token::EMPTY; 4096];
        let v = parse(buf.get_mut(..n).ok_or(ERROR)?, &mut tokens)?;
        let result = v.get("body").ok_or(ERROR)?;
        let text = |key| result.get(key).and_then(|v| v.as_str());
        let generation = text("generation")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|g| *g != 0)
            .ok_or(ERROR)?;
        if v.get("status").and_then(|v| v.as_number()) != Some("200")
            || text("bucket") != Some(p.bucket())
            || text("name") != Some(base)
            || text("size").and_then(|s| s.parse().ok()) != Some(meta.len())
        {
            return Err(ERROR);
        }
        let mut checksum = [0; 4];
        let encoded = text("crc32c").ok_or(BAD_CHECKSUM)?;
        if result.get("contentEncoding").is_some()
            || td_encoding::from_base64_into(encoded.as_bytes(), &mut checksum)
                != Some(checksum.len())
            || archive_crc(&file, meta.len())? != u32::from_be_bytes(checksum)
        {
            return Err(BAD_CHECKSUM);
        }
        let version = |m: &std::fs::Metadata| {
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.ctime(),
                m.ctime_nsec(),
                m.mtime(),
                m.mtime_nsec(),
            )
        };
        if version(&meta) != version(&std::fs::symlink_metadata(path).map_err(|_| ERROR)?) {
            return Err(ERROR);
        }
        writeln!(
            output,
            r#"{{"type":"{receipt}","archive":"{base}","generation":"{generation}"}}"#
        )
        .map_err(|_| ERROR)?;
        Ok(generation)
    }
}

fn read_reply(reader: &mut impl Read, out: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    loop {
        if n == out.len() {
            if reader.read(&mut [0]).map_err(|_| ERROR)? != 0 {
                return Err(ERROR);
            }
            break;
        }
        let buf = out.get_mut(n..).ok_or(ERROR)?;
        let read = reader.read(buf).map_err(|_| ERROR)?;
        if read == 0 {
            break;
        }
        n += read;
    }
    Ok(n)
}

fn execute(mut command: Command, body: Option<&str>, out: &mut [u8]) -> Result<usize> {
    if body.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().map_err(|_| "could not start td-net")?;
    let result = (|| {
        if let Some(text) = body {
            child
                .stdin
                .take()
                .ok_or(ERROR)?
                .write_all(text.as_bytes())
                .map_err(|_| ERROR)?;
        }
        let mut reader = child.stdout.take().ok_or(ERROR)?;
        let n = read_reply(&mut reader, out)?;
        if !child.wait().map_err(|_| ERROR)?.success() {
            return Err(ERROR);
        }
        Ok(n)
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn probe(helper: &str, host: &str, days: &str) -> Option<bool> {
    let mut cmd = Command::new(helper);
    cmd.args(["infra", "certificate", host, days])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut buf = [0; 512];
    let n = execute(cmd, None, &mut buf).ok()?;
    let mut tokens = [Token::EMPTY; 10];
    let v = parse(buf.get_mut(..n)?, &mut tokens).ok()?;
    if v.get("host")?.as_str()? != host || v.get("days")?.as_number()? != days {
        return None;
    }
    v.get("valid")?.as_bool()
}

pub(crate) fn certificates(
    p: &Profile<'_>,
    helper: &str,
    days: &str,
    out: &mut impl Write,
) -> Result<()> {
    if !Path::new(helper).is_absolute()
        || !matches!(days.parse::<u16>(), Ok(1..=365))
        || !days.starts_with(|c: char| ('1'..='9').contains(&c))
    {
        return Err("expected absolute td-net path and 1 to 365 days");
    }
    let public = probe(helper, p.public(), days);
    let review = probe(helper, p.review(), days);
    let result = |v| match v {
        Some(true) => "true",
        Some(false) => "false",
        None => "null",
    };
    let healthy = public == Some(true) && review == Some(true);
    writeln!(out,r#"{{"type":"certificates","days":{days},"healthy":{healthy},"public":{{"host":"{}","valid":{}}},"review":{{"host":"{}","valid":{}}}}}"#,p.public(),result(public),p.review(),result(review)).map_err(|_|"output failed")?;
    if healthy {
        Ok(())
    } else {
        Err("certificate alert")
    }
}

pub(crate) fn run(p: &Profile<'_>, dir: &str, op: &[&str], out: &mut impl Write) -> Result<()> {
    let mut g = [0; 4096];
    let mut cf = [0; 4096];
    let mut net = [0; 4096];
    let helper = crate::context::helper(&mut net)?;
    let google = crate::context::credential(dir, "gcp.token", &mut g)?;
    let mut driver = Driver {
        helper,
        google,
        cloudflare: None,
    };
    let action = match op {
        ["recover-daily", _, _, _, _] => op,
        [action @ ("upload" | "verify-upload"), archive] => {
            return driver
                .upload(p, archive, *action == "verify-upload", out)
                .map(|_| ())
        }
        ["provision-verified", archive, version] => {
            let expected = version
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0 && version.bytes().all(|c| c.is_ascii_digit()))
                .ok_or("invalid staging generation")?;
            if driver.upload(p, archive, true, &mut std::io::sink())? != expected {
                return Err("staging generation changed");
            }
            // Partial or existing deployments require the operator.
            exchange::run(
                p,
                &["preflight"],
                std::io::empty(),
                &mut std::io::sink(),
                Some(&driver),
            )?;
            &["provision-fresh"][..]
        }
        ["preflight", "dns"] | ["publish", _] => {
            if p.dns.is_none() {
                return Err("no DNS provider");
            }
            driver.cloudflare = Some(crate::context::credential(
                dir,
                "cloudflare.token",
                &mut cf,
            )?);
            if let ["publish", address] = op {
                address
                    .parse::<std::net::Ipv4Addr>()
                    .map_err(|_| "invalid address")?;
            }
            op
        }
        ["provision" | "status" | "preflight"]
        | ["snapshot" | "recover" | "schedule" | "schedule-status", _] => op,
        _ => return Err("invalid cloud action, see --help"),
    };
    exchange::run(p, action, std::io::empty(), out, Some(&driver))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    #[test]
    fn archive_crc_streams_exactly_the_recorded_length() {
        let data = [19u8; 65541];
        let expected = td_btrfs_format::crc32c::checksum(&data);
        assert_eq!(super::archive_crc(data.as_slice(), 65541), Ok(expected));
        assert!(super::archive_crc(data.as_slice(), 65542).is_err());
        assert_eq!(
            super::archive_crc("123456789+".as_bytes(), 9),
            Ok(0xe3069283)
        );
    }

    use super::*;

    #[test]
    fn exact_size_and_overflow() {
        let mut buf = [0; 65536];
        for size in [0, 1, 65535, 65536, 65537] {
            let result = read_reply(&mut std::io::repeat(b'a').take(size), &mut buf);
            assert_eq!(
                result,
                if size > 65536 {
                    Err(ERROR)
                } else {
                    Ok(size as usize)
                }
            );
        }
    }

    #[test]
    fn helper_receives_only_matching_token_path() {
        let mut driver = Driver {
            helper: "/trusted/td-net",
            google: "/private/google",
            cloudflare: None,
        };
        let zone = "https://api.cloudflare.com/client/v4/zones/a";
        assert!(driver.command("GET", zone).is_err());
        driver.cloudflare = Some("/private/dns");
        for (host, method, provider, token) in [
            (zone, "GET", "cloudflare", "/private/dns"),
            (
                "https://storage.googleapis.com/upload/storage/v1/b/bucket",
                "UPLOAD",
                "gcp",
                "/private/google",
            ),
            (
                "https://compute.googleapis.com/compute/v1/projects/id",
                "POST",
                "gcp",
                "/private/google",
            ),
        ] {
            let cmd = driver.command(method, host).unwrap();
            assert_eq!(cmd.get_program(), "/trusted/td-net");
            assert!(cmd.get_args().eq(["infra", provider, token, method, host]));
        }
        assert!(driver
            .command(
                "GET",
                "https://api.cloudflare.com.invalid/client/v4/zones/a"
            )
            .is_err());
    }
}
