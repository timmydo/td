//! One td-infra request per process. Validate the literal URL before
//! td-url can normalize it. No ambient proxy, redirect or retry.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]

mod azure;
mod google;
mod operator;
mod syntax;
use syntax::{token_syntax, MAX_TOKEN};

use crate::{td_fs, transport};
use std::fs::{self, File, Metadata};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::time::{Duration, Instant};
use td_engine::json::{self, Json};
use td_url::Url;
use transport::{Client, Payload, Request, Response, Timing};

type Result<T> = std::result::Result<T, &'static str>;
const GCE: &str = "https://compute.googleapis.com/compute/v1/projects/";
const CF: &str = "https://api.cloudflare.com/client/v4/zones/";
const STORAGE: &str = "https://storage.googleapis.com/upload/storage/v1/b/";
// The one list td-infra reads: when the newest daily snapshot was made.
const NEWEST_SNAPSHOTS: &str = "?orderBy=creationTimestamp%20desc&maxResults=100&fields=nextPageToken,items(name,id,status,creationTimestamp,sourceDiskId,sourceSnapshotSchedulePolicyId,autoCreated)";
const REFUSED: &str = "refused provider request";
const TOKEN: &str = "expected a bearer token in an owned private regular file";
const ARCHIVE: &str = "expected a private stable IMAGE.tar.gz";
const UNCONFIRMED: &str = "request unconfirmed, inspect state before retry";
const MAX_REPLY: usize = 65536;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Route<'a> {
    Compute,
    Admin,
    Enable,
    Activation,
    Identity,
    EmptyPost,
    Staging,
    ObjectDelete,
    Permissions,
    Metadata,
    Cloudflare,
    Azure,
    Upload { bucket: &'a str, object: &'a str },
}

fn label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn name(s: &str) -> bool {
    label(s) && s.starts_with(|c: char| c.is_ascii_lowercase())
}

fn project_id(s: &str) -> bool {
    (6..=30).contains(&s.len()) && name(s)
}

fn account_project(account: &str) -> Option<&str> {
    let (user, project) = account
        .strip_suffix(".iam.gserviceaccount.com")?
        .split_once('@')?;
    (project_id(user) && project_id(project)).then_some(project)
}

fn bucket_name(bucket: &str) -> bool {
    label(bucket) && bucket.len() >= 3 && !bucket.starts_with("goog")
}

fn route<'a>(provider: &str, method: &str, url: &'a str) -> Option<Route<'a>> {
    match (provider, method) {
        ("gcp", "POST") if url.starts_with("https://cloudresourcemanager.googleapis.com/") => {
            let project = url
                .strip_prefix("https://cloudresourcemanager.googleapis.com/v1/projects/")?
                .strip_suffix(":testIamPermissions")?;
            project_id(project).then_some(Route::Permissions)
        }
        ("gcp", "GET") if url.starts_with("https://storage.googleapis.com/") => {
            let (bucket, suffix) = url
                .strip_prefix("https://storage.googleapis.com/storage/v1/b/")?
                .split_once('/')?;
            if !bucket_name(bucket) {
                return None;
            }
            if suffix == "iam/testPermissions?permissions=storage.objects.create&permissions=storage.objects.get" {
                return Some(Route::Permissions);
            }
            let image = suffix.strip_prefix("o/")?.strip_suffix(
                ".tar.gz?fields=bucket,name,generation,size,crc32c,contentEncoding",
            )?;
            name(image).then_some(Route::Metadata)
        }
        ("gcp", "GET") if url.ends_with(NEWEST_SNAPSHOTS) => {
            let project = url
                .strip_prefix(GCE)?
                .strip_suffix(NEWEST_SNAPSHOTS)?
                .strip_suffix("/global/snapshots")?;
            project_id(project).then_some(Route::Compute)
        }
        ("gcp", "GET" | "POST") => {
            let mut parts = url.strip_prefix(GCE)?.split('/');
            let project = parts.next()?;
            if !project_id(project) {
                return None;
            }
            let scope = parts.next()?;
            match scope {
                "global" => (),
                "regions" | "zones" if name(parts.next()?) => (),
                _ => return None,
            }
            let collection = parts.next();
            if scope == "zones" && method == "GET" {
                match collection {
                    None => return Some(Route::Compute),
                    Some("machineTypes") => {
                        return (name(parts.next()?) && parts.next().is_none())
                            .then_some(Route::Compute);
                    }
                    _ => (),
                }
            }
            match (scope, collection?) {
                (_, "operations") if method == "GET" => {
                    let id = parts.next()?;
                    if !(2..=128).contains(&id.len())
                        || !id.starts_with(|c: char| c.is_ascii_lowercase())
                        || id.ends_with('-')
                        || !id
                            .bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                    {
                        return None;
                    }
                }
                ("global", "images" | "networks" | "firewalls" | "snapshots")
                | ("regions", "addresses" | "subnetworks" | "resourcePolicies")
                | ("zones", "disks" | "instances") => {
                    if method == "GET" && !name(parts.next()?) {
                        return None;
                    }
                }
                _ => return None,
            }
            if (scope, collection, method) == ("zones", Some("disks"), "POST") {
                if let Some(disk) = parts.next() {
                    if !name(disk) || parts.next() != Some("addResourcePolicies") {
                        return None;
                    }
                }
            }
            parts.next().is_none().then_some(Route::Compute)
        }
        ("cloudflare", "GET" | "POST") => {
            let path = url.strip_prefix(CF)?;
            let (zone, tail) = path.split_at_checked(32)?;
            if !zone
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            {
                return None;
            }
            match (method, tail) {
                ("GET", "") | ("POST", "/dns_records") => Some(Route::Cloudflare),
                ("GET", tail) => {
                    let dns = tail
                        .strip_prefix("/dns_records?name.exact=")?
                        .strip_suffix("&per_page=5")?;
                    (dns.len() <= 243
                        && dns.contains('.')
                        && dns.split('.').all(label)
                        && name(dns.rsplit('.').next()?))
                    .then_some(Route::Cloudflare)
                }
                _ => None,
            }
        }
        ("gcp", "UPLOAD") => {
            let (bucket, object) = url
                .strip_prefix(STORAGE)?
                .strip_suffix("&ifGenerationMatch=0")?
                .split_once("/o?uploadType=media&name=")?;
            (bucket_name(bucket) && name(object.strip_suffix(".tar.gz")?))
                .then_some(Route::Upload { bucket, object })
        }
        _ => None,
    }
}

fn bounded<'a>(mut input: impl Read, storage: &'a mut [u8], why: &'static str) -> Result<&'a [u8]> {
    let mut n = 0;
    loop {
        let tail = storage.get_mut(n..).filter(|s| !s.is_empty()).ok_or(why)?;
        let read = input.read(tail).map_err(|_| why)?;
        if read == 0 {
            return storage.get(..n).ok_or(why);
        }
        n += read;
    }
}

fn private(path: &Path, why: &'static str) -> Result<(File, Metadata)> {
    let (file, meta) = td_fs::open_real_file(path, "private input").map_err(|_| why)?;
    file.try_lock_shared().map_err(|_| why)?;
    if meta.uid() != fs::metadata("/proc/self").map_err(|_| why)?.uid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(why);
    }
    Ok((file, meta))
}

fn stable(file: &File, before: &Metadata, why: &'static str) -> Result<()> {
    let version = |m: &Metadata| {
        (
            m.len(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec(),
        )
    };
    if version(before) != version(&file.metadata().map_err(|_| why)?) {
        return Err(why);
    }
    Ok(())
}

fn bearer<'a>(path: &Path, storage: &'a mut [u8]) -> Result<&'a str> {
    let (file, meta) = private(path, TOKEN)?;
    let bytes = bounded(&file, storage, TOKEN)?;
    stable(&file, &meta, TOKEN)?;
    let token =
        std::str::from_utf8(bytes.strip_suffix(b"\n").unwrap_or(bytes)).map_err(|_| TOKEN)?;
    token_syntax(token).then_some(token).ok_or(TOKEN)
}

// Reserve td-infra's envelope (one level, object, two keys, status)
// before entering the engine parser. Count each key and each value
// including containers, as td-json's arena does.
// Parse the original bytes so stripping whitespace cannot repair bad input.
fn object<'a>(bytes: &[u8], scratch: &'a mut [u8], why: &'static str) -> Result<(Json, &'a str)> {
    let mut depth = 0usize;
    let mut tokens = 0;
    let mut start = true;
    let mut quoted = false;
    let mut escaped = false;
    let mut used = 0;
    for &b in bytes {
        if quoted {
            if b < 32 {
                return Err(why);
            }
            if b == b'"' && !escaped {
                quoted = false;
            }
            escaped = b == b'\\' && !escaped;
        } else {
            match b {
                b' ' | b'\n' | b'\r' | b'\t' => continue,
                b'[' | b'{' => {
                    depth += 1;
                    tokens += 1;
                    start = true;
                }
                b',' | b':' => start = true,
                b']' | b'}' => {
                    depth = depth.checked_sub(1).ok_or(why)?;
                    start = false;
                }
                _ => {
                    if start {
                        tokens += 1;
                        start = false;
                    }
                    quoted = b == b'"';
                }
            }
        }
        if tokens > 4096 - 4 || depth > 32 - 1 {
            return Err(why);
        }
        *scratch.get_mut(used).ok_or(why)? = b;
        used += 1;
    }
    let parsed = json::parse(std::str::from_utf8(bytes).map_err(|_| why)?).map_err(|_| why)?;
    if !matches!(parsed, Json::Obj(_)) {
        return Err(why);
    }
    let compact = std::str::from_utf8(scratch.get(..used).ok_or(why)?).map_err(|_| why)?;
    Ok((parsed, compact))
}

fn compact_object(bytes: &[u8], scratch: &mut [u8], why: &'static str) -> Result<Json> {
    let (parsed, compact) = object(bytes, scratch, why)?;
    (compact.as_bytes() == bytes).then_some(parsed).ok_or(why)
}

fn echoes(v: &Json, token: &str) -> bool {
    match v {
        Json::Obj(obj) => obj
            .iter()
            .any(|(k, v)| k.contains(token) || echoes(v, token)),
        Json::Arr(arr) => arr.iter().any(|v| echoes(v, token)),
        Json::Str(s) | Json::Num(s) => s.contains(token),
        _ => false,
    }
}

fn missing(route: Route<'_>, body: &Json) -> bool {
    if route == Route::Azure {
        return azure::absent(body);
    }
    let Some(error) = body.get("error") else {
        return false;
    };
    let not_found = error
        .get("status")
        .is_some_and(|s| s.as_str() == Some("NOT_FOUND"));
    let reason = matches!(error.get("errors").and_then(Json::as_arr), Some([cause])
            if cause.get("reason").and_then(Json::as_str) == Some("notFound"));
    matches!(error.get("code"), Some(Json::Num(code)) if code == "404")
        && match route {
            Route::Compute | Route::Staging => {
                reason && (error.get("status").is_none() || not_found)
            }
            Route::Identity => not_found && (error.get("errors").is_none() || reason),
            _ => false,
        }
}

fn reply(
    route: Route<'_>,
    method: &str,
    response: Response,
    token: &str,
    size: u64,
    out: &mut impl Write,
) -> Result<()> {
    let status = response.status;
    if !response.delimited()
        || response
            .header_values("content-encoding")
            .any(|s| !s.eq_ignore_ascii_case(b"identity"))
    {
        return Err(UNCONFIRMED);
    }
    if route == Route::ObjectDelete {
        if status != 204
            || response.header_values("content-length").any(|v| v != b"0")
            || response.header_values("transfer-encoding").next().is_some()
        {
            return Err(UNCONFIRMED);
        }
        return out
            .write_all(b"{\"status\":204,\"body\":{}}\n")
            .and_then(|()| out.flush())
            .map_err(|_| UNCONFIRMED);
    }
    if !(status == 200 || status == 201 && method == "POST" || status == 404 && method == "GET") {
        return Err(UNCONFIRMED);
    }
    let mut storage = [0; MAX_REPLY + 1];
    let mut compact = [0; MAX_REPLY];
    let raw = bounded(response.into_body(), &mut storage, UNCONFIRMED)?;
    let (body, mut text) = object(raw, &mut compact, UNCONFIRMED)?;
    if status == 404 {
        if !missing(route, &body) {
            return Err(UNCONFIRMED);
        }
        text = "{}";
    } else {
        if matches!(route, Route::Activation | Route::Enable) {
            if let Some(error) = body.get("error") {
                return Err(
                    if matches!(error.get("code"), Some(Json::Num(value)) if value == "9") {
                        "API activation failed, check billing and service prerequisites"
                    } else {
                        "API activation failed, inspect Service Usage operations"
                    },
                );
            }
        }
        if body.get("error").is_some()
            || body
                .get("errors")
                .is_some_and(|v| !matches!(v.as_arr(), Some([])))
            || echoes(&body, token)
        {
            return Err(UNCONFIRMED);
        }
        match route {
            Route::Cloudflare if !body.get("success").is_some_and(Json::is_true) => {
                return Err(UNCONFIRMED)
            }
            Route::Upload { bucket, object } => {
                let field = |name| body.get(name).and_then(Json::as_str);
                if field("bucket") != Some(bucket)
                    || field("name") != Some(object)
                    || field("size").and_then(|n| n.parse::<u64>().ok()) != Some(size)
                {
                    return Err(UNCONFIRMED);
                }
            }
            _ => (),
        }
    }
    let line = td_alloc::format_into(
        &mut storage,
        format_args!("{{\"status\":{status},\"body\":{text}}}\n"),
    )
    .map_err(|_| UNCONFIRMED)?;
    if line.len() > MAX_REPLY {
        return Err(UNCONFIRMED);
    }
    out.write_all(line.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|_| UNCONFIRMED)
}

enum Credential<'a> {
    File(&'a Path),
    Operator,
}

struct Call<'a> {
    route: Route<'a>,
    url: Url,
    method: &'a str,
    credential: Credential<'a>,
    archive: Option<&'a Path>,
}

impl<'a> Call<'a> {
    fn parse(args: &'a [String]) -> Result<Self> {
        if let [provider, method, raw] = args {
            if provider == "operator" {
                return Ok(Self {
                    route: operator::route(method, raw).ok_or(REFUSED)?,
                    url: Url::parse_within(raw, 1024).map_err(|_| REFUSED)?,
                    method,
                    credential: Credential::Operator,
                    archive: None,
                });
            }
        }
        let [provider, token, method, raw, rest @ ..] = args else {
            return Err(REFUSED);
        };
        let route = route(provider, method, raw).ok_or(REFUSED)?;
        let archive = match (route, rest) {
            (Route::Upload { object, .. }, [file])
                if Path::new(file).file_name().is_some_and(|f| f == object) =>
            {
                Some(Path::new(file))
            }
            (Route::Upload { .. }, _) => return Err(REFUSED),
            (_, []) => None,
            _ => return Err(REFUSED),
        };
        Ok(Self {
            route,
            url: Url::parse_within(raw, 1024).map_err(|_| REFUSED)?,
            method: if archive.is_some() { "POST" } else { method },
            credential: Credential::File(Path::new(token)),
            archive,
        })
    }

    fn execute(&self, client: &Client, input: impl Read, out: &mut impl Write) -> Result<()> {
        let Credential::File(path) = self.credential else {
            let mut raw = [0; operator::STORAGE];
            let (token, body) = operator::read(self.route, self.method, input, &mut raw)?;
            return self.send(client, token, body, out);
        };
        let mut token_bytes = [0; MAX_TOKEN + 2];
        let token = bearer(path, &mut token_bytes)?;
        let mut storage = [0; 2050];
        let body = if self.method == "POST" && self.archive.is_none() {
            let bytes = bounded(input, &mut storage, REFUSED)?;
            let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
            let mut scratch = [0; 2048];
            compact_object(bytes, &mut scratch, REFUSED)?;
            Some(bytes)
        } else {
            None
        };
        self.send(client, token, body, out)
    }

    fn send(
        &self,
        client: &Client,
        token: &str,
        body: Option<&[u8]>,
        out: &mut impl Write,
    ) -> Result<()> {
        let mut auth = [0; MAX_TOKEN + 7];
        let header =
            td_alloc::format_into(&mut auth, format_args!("Bearer {token}")).map_err(|_| TOKEN)?;
        let media = if self.archive.is_some() {
            "application/gzip"
        } else {
            "application/json"
        };
        let fields = [
            ("authorization", header),
            ("accept", "application/json"),
            ("content-type", media),
        ];
        let request = |body| Request {
            method: self.method,
            url: &self.url,
            fields: &fields,
            body,
        };
        let seconds = if self.archive.is_some() { 3600 } else { 90 };
        let timing = Timing {
            deadline: Some(Instant::now() + Duration::from_secs(seconds)),
            read: Some(Duration::from_secs(60)),
            write: Some(Duration::from_secs(60)),
        };
        let (response, size) = if let Some(archive) = self.archive {
            let (file, before) = private(archive, ARCHIVE)?;
            let mut magic = [0; 3];
            file.read_exact_at(&mut magic, 0).map_err(|_| ARCHIVE)?;
            if magic != [0x1f, 0x8b, 8] {
                return Err(ARCHIVE);
            }
            let size = before.len();
            let mut reader = (&file).take(size);
            let response = client
                .send(
                    request(Some(Payload::Reader(&mut reader, Some(size)))),
                    timing,
                )
                .map_err(|_| UNCONFIRMED)?;
            stable(&file, &before, UNCONFIRMED)?;
            if reader.limit() != 0 {
                return Err(UNCONFIRMED);
            }
            (response, size)
        } else {
            (
                client
                    .send(request(body.map(Payload::Bytes)), timing)
                    .map_err(|_| UNCONFIRMED)?,
                0,
            )
        };
        if matches!(self.credential, Credential::Operator) {
            let status = response.status;
            if status == 403 {
                return Err(operator::forbidden(response));
            }
            return reply(self.route, self.method, response, token, size, out).map_err(|why| {
                if why != UNCONFIRMED {
                    return why;
                }
                syntax::OPERATOR_FAILURES
                    .iter()
                    .find(|(_, http, _)| *http == Some(status))
                    .map_or(why, |&(_, _, label)| label)
            });
        }
        reply(self.route, self.method, response, token, size, out)
    }
}

fn check_certificate(host: &str, days: &str) -> Result<()> {
    if host.len() > 243
        || !host.contains('.')
        || !host.split('.').all(label)
        || !name(host.rsplit('.').next().ok_or(REFUSED)?)
    {
        return Err(REFUSED);
    }
    let days = days
        .parse::<u16>()
        .ok()
        .filter(|v| (1..=365).contains(v))
        .ok_or(REFUSED)?;
    let mut bytes = [0; 256];
    let text =
        td_alloc::format_into(&mut bytes, format_args!("https://{host}/")).map_err(|_| REFUSED)?;
    let url = Url::parse_within(text, 256).map_err(|_| REFUSED)?;
    let valid = transport::certificate_valid_for(
        &url,
        transport::public_roots().map_err(|_| "TLS initialization failed")?,
        Duration::from_secs(u64::from(days) * 86400),
    )
    .ok_or("TLS handshake failed")?;
    writeln!(
        io::stdout().lock(),
        r#"{{"host":"{host}","days":{days},"valid":{valid}}}"#
    )
    .map_err(|_| "certificate report failed")
}

fn client() -> Result<Client> {
    let tls = transport::public_tls().map_err(|_| "TLS initialization failed")?;
    Ok(Client::new(tls, crate::http::CONNECT_TIMEOUT))
}

pub(super) fn run(args: &[String]) {
    if let [op, host, days] = args {
        if op == "certificate" {
            if let Err(why) = check_certificate(host, days) {
                eprintln!("td-net infra: {why}");
                std::process::exit(1)
            }
            return;
        }
    }
    let result = match args {
        [provider, rest @ ..] if provider == "azure" => azure::run(rest),
        [provider, action] if provider == "google" => google::run(action),
        _ => Call::parse(args).and_then(|call| {
            if matches!(call.credential, Credential::Operator)
                && (io::stdin().is_terminal() || io::stdout().is_terminal())
            {
                return Err(REFUSED);
            }
            call.execute(&client()?, io::stdin().lock(), &mut io::stdout().lock())
        }),
    };
    if let Err(why) = result {
        // Neither a transport diagnostic nor a provider error is public.
        eprintln!("td-net infra: {why}");
        if matches!(args, [provider, ..] if matches!(provider.as_str(), "operator" | "azure")) {
            if let Some(&(code, _, _)) = syntax::OPERATOR_FAILURES
                .iter()
                .find(|&&(_, _, label)| label == why)
            {
                std::process::exit(code);
            }
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::test_temp::TempDir;
    use std::net::TcpListener;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const INSTANCE: &str = "https://compute.googleapis.com/compute/v1/projects/forge1/zones/us-central1-a/instances/vm";
    const ZONE: &str =
        "https://api.cloudflare.com/client/v4/zones/ab1234567890ab1234567890ab123456";
    const UPLOAD: &str = "https://storage.googleapis.com/upload/storage/v1/b/disk-images/o?uploadType=media&name=vm.tar.gz&ifGenerationMatch=0";

    #[test]
    fn archive_readback_is_metadata_only() {
        let url = "https://storage.googleapis.com/storage/v1/b/bucket/o/vm.tar.gz?fields=bucket,name,generation,size,crc32c,contentEncoding";
        assert_eq!(route("gcp", "GET", url), Some(Route::Metadata));
        assert_eq!(route("gcp", "POST", url), None);
        assert_eq!(route("cloudflare", "GET", url), None);
        assert_eq!(route("gcp", "GET", &format!("{url}&alt=media")), None);
        assert_eq!(route("gcp", "GET", &url.replace("/vm.", "/a/vm.")), None);
        assert_eq!(
            route("gcp", "GET", &url.replace("/vm.", "/vm?alt=media&.")),
            None
        );
    }

    #[test]
    fn read_only_permission_probes_are_exact() {
        let iam =
            "https://cloudresourcemanager.googleapis.com/v1/projects/forge1:testIamPermissions";
        let bucket="https://storage.googleapis.com/storage/v1/b/bucket/iam/testPermissions?permissions=storage.objects.create&permissions=storage.objects.get";
        for (url, allowed, other) in [(iam, "POST", "GET"), (bucket, "GET", "POST")] {
            assert_eq!(route("gcp", allowed, url), Some(Route::Permissions));
            assert_eq!(route("gcp", other, url), None);
            assert_eq!(route("gcp", allowed, &format!("{url}&extra")), None);
            assert_eq!(route("cloudflare", allowed, url), None);
        }
        for suffix in ["", "/machineTypes/e2-standard-2"] {
            let path = format!("{GCE}forge1/zones/us-west1-a{suffix}");
            assert_eq!(route("gcp", "GET", &path), Some(Route::Compute));
            assert_eq!(route("gcp", "POST", &path), None);
        }
    }

    #[test]
    fn only_the_expected_method_origin_path_and_query() {
        for path in [
            "global/images",
            "global/firewalls",
            "global/networks",
            "global/snapshots",
            "regions/us-west1/subnetworks",
            "regions/us-west1/addresses",
            "regions/us-west1/resourcePolicies",
            "zones/us-west1-b/disks",
            "zones/us-west1-b/instances",
        ] {
            let url = format!("{GCE}forge1/{path}");
            let get = format!("{url}/vm");
            assert_eq!(route("gcp", "POST", &url), Some(Route::Compute));
            assert_eq!(route("gcp", "GET", &get), Some(Route::Compute));
            assert_eq!(route("gcp", "GET", &url), None);
            assert_eq!(route("gcp", "POST", &get), None);
        }
        let attach = format!("{GCE}forge1/zones/us-west1-a/disks/forge/addResourcePolicies");
        assert_eq!(route("gcp", "POST", &attach), Some(Route::Compute));
        assert_eq!(route("gcp", "GET", &attach), None);
        for suffix in [
            "removeResourcePolicies",
            "addResourcePolicies/",
            "addResourcePolicies?test",
        ] {
            assert_eq!(
                route(
                    "gcp",
                    "POST",
                    &format!("{GCE}forge1/zones/us-west1-a/disks/forge/{suffix}")
                ),
                None
            );
        }
        for scope in ["global", "regions/us-west1", "zones/us-west1-b"] {
            let url = format!("{GCE}forge1/{scope}/operations");
            assert_eq!(
                route("gcp", "GET", &format!("{url}/operation-12-ef")),
                Some(Route::Compute)
            );
            assert_eq!(
                route("gcp", "GET", &format!("{url}/{}", "a".repeat(129))),
                None
            );
            assert_eq!(route("gcp", "POST", &url), None);
        }
        for url in [
            INSTANCE.replace("https:", "http:"),
            INSTANCE.replace("https://", "https://user@"),
            INSTANCE.replace(".com/", ".com:443/"),
            INSTANCE.replace(".com/", ".com.example/"),
            INSTANCE.replace("instances", "instances/../instances"),
            INSTANCE.replace("instances", "addresses"),
            format!("{INSTANCE}/start"),
            format!("{INSTANCE}%2Fstart"),
            format!("{INSTANCE}#section"),
            format!("{INSTANCE}?alt=media"),
        ] {
            assert_eq!(route("gcp", "GET", &url), None, "{url}");
        }
        assert_eq!(route("cloudflare", "GET", INSTANCE), None);
        assert_eq!(route("gcp", "DELETE", INSTANCE), None);
        assert_eq!(route("cloudflare", "GET", ZONE), Some(Route::Cloudflare));
        let records = format!("{ZONE}/dns_records");
        assert_eq!(
            route("cloudflare", "POST", &records),
            Some(Route::Cloudflare)
        );
        for name in [
            "code.tdlinux.org",
            "a&b.example",
            "a%00.example",
            "bad.",
            "bad/host.example",
        ] {
            assert_eq!(
                route(
                    "cloudflare",
                    "GET",
                    &format!("{records}?name.exact={name}&per_page=5")
                )
                .is_some(),
                name == "code.tdlinux.org"
            );
        }
        assert_eq!(
            route("gcp", "UPLOAD", UPLOAD),
            Some(Route::Upload {
                bucket: "disk-images",
                object: "vm.tar.gz"
            })
        );
        for url in [
            UPLOAD.replace("=0", "=1"),
            UPLOAD.replace("&ifGenerationMatch=0", ""),
            UPLOAD.replace("vm.", "x/vm."),
        ] {
            assert_eq!(route("gcp", "UPLOAD", &url), None);
        }
    }

    #[test]
    fn the_newest_snapshot_list_is_one_exact_read() {
        let base = format!("{GCE}forge1/global/snapshots");
        let url = format!("{base}{NEWEST_SNAPSHOTS}");
        assert_eq!(route("gcp", "GET", &url), Some(Route::Compute));
        assert!(url.ends_with(&Url::parse(&url).unwrap().path_and_query()));
        for (method, bad) in [
            ("POST", url.clone()),
            ("DELETE", url.clone()),
            ("GET", base),
            ("GET", format!("{url}&pageToken=a")),
            (
                "GET",
                url.replace("global/snapshots", "global/snapshots/vm"),
            ),
            ("GET", url.replace("global/snapshots", "global/images")),
            ("GET", url.replace("maxResults=100", "maxResults=500")),
            ("GET", url.replace("forge1", "forge1/../other")),
            ("GET", url.replace(".com/", ".com.invalid/")),
        ] {
            assert_eq!(route("gcp", method, &bad), None, "{bad}");
        }
        assert_eq!(route("cloudflare", "GET", &url), None);
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn private_owned_stable_inputs() {
        let dir = TempDir::new("infra-files").unwrap();
        let path = dir.path().join("test");
        let other = dir.path().join("alias");
        let mut bytes = [0; MAX_TOKEN + 2];
        write(&path, b"test-token\n");
        assert_eq!(bearer(&path, &mut bytes), Ok("test-token"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(bearer(&path, &mut bytes), Err(TOKEN));
        for data in [
            b"".as_slice(),
            b"test-token\n\n",
            b"first second",
            b"x\nHeader:value",
            &vec![b'a'; MAX_TOKEN + 1],
        ] {
            write(&path, data);
            assert_eq!(bearer(&path, &mut bytes), Err(TOKEN));
        }
        write(&path, b"another-token");
        symlink(&path, &other).unwrap();
        assert_eq!(bearer(&other, &mut bytes), Err(TOKEN));
        let (file, before) = private(&path, ARCHIVE).unwrap();
        fs::write(&path, b"changed").unwrap();
        assert_eq!(stable(&file, &before, ARCHIVE), Err(ARCHIVE));
        fs::hard_link(&path, dir.path().join("link")).unwrap();
        assert_eq!(bearer(&path, &mut bytes), Err(TOKEN));
    }

    #[test]
    fn only_bounded_unambiguous_json_objects() {
        let mut scratch = [0; MAX_REPLY];
        for bad in [
            "[]",
            "{}{}",
            "{\"x\":\"\n\"}",
            r#"{"x":1 2}"#,
            r#"{"a":1,"\u0061":0}"#,
            &format!(r#"{{"x":{}0{}}}"#, "[".repeat(32), "]".repeat(32)),
            &format!(r#"{{"x":[{}0]}}"#, "0,".repeat(4096)),
        ] {
            assert!(object(bad.as_bytes(), &mut scratch, REFUSED).is_err());
        }
        let (_, s) = object(br#"{ "text": " [ }] \" \\ " }"#, &mut scratch, REFUSED).unwrap();
        assert_eq!(s, r#"{"text":" [ }] \" \\ "}"#);
    }

    // Change only the test call's destination after literal URL validation.
    fn exchange(
        method: &str,
        url: &str,
        request: &[u8],
        status: u16,
        body: &str,
    ) -> Result<String> {
        let dir = TempDir::new("infra-call").unwrap();
        let path = dir.path().join("token");
        write(&path, b"test-token\n");
        let mut args = vec![
            if url.starts_with(CF) {
                "cloudflare"
            } else {
                "gcp"
            }
            .into(),
            path.to_str().unwrap().into(),
            method.into(),
            url.into(),
        ];
        if method == "UPLOAD" {
            let file = dir.path().join("vm.tar.gz");
            write(&file, request);
            args.push(file.to_str().unwrap().into());
        }
        let mut call = Call::parse(&args).unwrap();
        let target = call.url.path_and_query().to_owned();
        assert!(url.ends_with(&target));
        with_provider(
            call.method,
            &target,
            request,
            status,
            body,
            |head| assert!(head.contains("\r\nauthorization: Bearer test-token\r\n")),
            |client, url, out| {
                call.url = url;
                call.execute(client, request, out)
            },
        )
    }

    pub(super) fn with_provider(
        wire_method: &str,
        target: &str,
        request: &[u8],
        status: u16,
        body: &str,
        check_head: impl FnOnce(&str) + Send,
        send: impl FnOnce(&Client, Url, &mut Vec<u8>) -> Result<()>,
    ) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!(
            "http://{}{target}",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let client = Client::new(transport::public_tls().unwrap(), Duration::from_secs(5));
        let mut out = Vec::new();
        let result = std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                listener.set_nonblocking(true).unwrap();
                let until = Instant::now() + Duration::from_secs(5);
                let (mut stream, _) = loop {
                    match listener.accept() {
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && Instant::now() < until =>
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        connection => break connection.unwrap(),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut b = [0; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut b).unwrap();
                    head.extend(b);
                }
                let head = String::from_utf8(head).unwrap();
                assert!(head.starts_with(&format!("{wire_method} {target} HTTP/1.1\r\n")));
                if !request.is_empty() {
                    assert!(head.contains(&format!("\r\ncontent-length: {}\r\n", request.len())));
                }
                check_head(&head);
                let mut payload = vec![0; request.len()];
                stream.read_exact(&mut payload).unwrap();
                assert_eq!(payload, request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\n\
                     Location: /follow\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            });
            let result = send(&client, url, &mut out);
            server.join().unwrap();
            result
        });
        if result.is_err() {
            assert!(out.is_empty());
        }
        result.map(|()| String::from_utf8(out).unwrap())
    }

    #[test]
    fn one_request_compact_response_and_streamed_upload() {
        let response = exchange(
            "POST",
            INSTANCE.strip_suffix("/vm").unwrap(),
            br#"{"name":"vm"}"#,
            200,
            "{\n \"status\": \"RUNNING\" }\n",
        )
        .unwrap();
        assert_eq!(
            response,
            "{\"status\":200,\"body\":{\"status\":\"RUNNING\"}}\n"
        );
        assert!(exchange("GET", ZONE, b"", 200, r#"{"success":true}"#).is_ok());
        let archive = [b"\x1f\x8b\x08".as_slice(), &vec![7; 131072]].concat();
        let metadata = r#"{"name":"vm.tar.gz","bucket":"disk-images","size":"131075"}"#;
        assert!(exchange("UPLOAD", UPLOAD, &archive, 200, metadata).is_ok());
        assert!(exchange("UPLOAD", UPLOAD, &archive, 200, "{}").is_err());
    }

    #[test]
    fn reply_limits_include_the_envelope_and_lf() {
        // The envelope consumes one level and four tokens. The body
        // object, key and array consume another two levels and three tokens.
        let nested = |n| format!(r#"{{"x":{}0{}}}"#, "[".repeat(n), "]".repeat(n));
        let many = |n: usize| format!(r#"{{"x":[{}0]}}"#, "0,".repeat(n - 1));
        let padding = MAX_REPLY - "{\"status\":200,\"body\":{\"x\":\"\"}}\n".len();
        let long = |n| format!(r#"{{"x":"{}"}}"#, "x".repeat(n));
        for (admitted, refused) in [
            (nested(30), nested(31)),
            (many(4089), many(4090)),
            (long(padding), long(padding + 1)),
        ] {
            let expected = format!("{{\"status\":200,\"body\":{admitted}}}\n");
            assert_eq!(exchange("GET", INSTANCE, b"", 200, &admitted), Ok(expected));
            assert!(exchange("GET", INSTANCE, b"", 200, &refused).is_err());
        }
    }

    #[test]
    fn only_compute_not_found_signals_absence() {
        let missing =
            r#"{"error":{"code":404,"errors":[{"reason":"notFound","message":"test-token"}]}}"#;
        assert_eq!(
            exchange("GET", INSTANCE, b"", 404, missing).unwrap(),
            "{\"status\":404,\"body\":{}}\n"
        );
        for (url, code, body) in [
            (ZONE, 404, missing),
            (INSTANCE, 404, "{}"),
            (INSTANCE, 404, &missing.replace("notFound", "forbidden")),
            (INSTANCE, 302, "{}"),
            (INSTANCE, 403, missing),
            (INSTANCE, 200, missing),
            (ZONE, 200, r#"{"success":false}"#),
            (
                ZONE,
                200,
                r#"{"success":true,"errors":[{"message":"private"}]}"#,
            ),
            (INSTANCE, 200, r#"{"name":"test\u002dtoken"}"#),
            (
                INSTANCE,
                200,
                &format!(r#"{{"key":"{}"}}"#, "x".repeat(MAX_REPLY)),
            ),
        ] {
            assert_eq!(exchange("GET", url, b"", code, body), Err(UNCONFIRMED));
        }
    }
}
