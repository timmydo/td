//! Azure for one td mail server (td-infra/MAIL.md). Two hosts are fixed:
//! the sign-in endpoint and the management endpoint. A third, the storage
//! address of one disk upload, is taken only from that disk's own access
//! grant, gets page writes only, and never sees the bearer token.
use super::google::{fetch, read_input, Proof};
use super::syntax::{guid, unreserved, AZURE_GROUP};
use super::{
    bearer, bounded, client, compact_object, name, operator, private, stable, syntax, token_syntax,
    Client, Duration, FileExt, Instant, IsTerminal, Json, Payload, Read, Request, Response, Result,
    Timing, Url, Write, MAX_TOKEN, REFUSED, UNCONFIRMED,
};
use std::fs::File;
use std::io;
use std::path::Path;

const ARM: &str = "https://management.azure.com/subscriptions/";
/// The management endpoint's own identifier ends in a slash, hence two.
const SCOPE: &str = "https://management.azure.com//.default";
const DISKS: &str = "?api-version=2026-03-02";
const COMPUTE: &str = "?api-version=2026-04-01";
const NETWORK: &str = "?api-version=2026-03-01";
const GROUPS: &str = "?api-version=2021-04-01";
/// The longest management address: this module's own forms are shorter,
/// but the poll address of an access grant carries a certificate.
const MAX_URL: usize = 8192;
const MAX_BODY: usize = 4096;
/// Azure's largest page write.
const RANGE: u64 = 4 << 20;
const FOOTER: u64 = 512;
/// The whole of an upload, and the signed address's life beyond it.
const UPLOAD: Duration = Duration::from_secs(40 * 60);
const GRANT: &[u8] = br#"{"access":"Write","durationInSeconds":3000}"#;
const STORAGE_VERSION: &str = "2019-12-12";
const TRANSFER: &str = "disk upload failed, start it again";
const VHD: &str = "expected a private stable IMAGE.vhd, a fixed VHD of whole MiB";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Route {
    Read,
    Write,
    /// A create-only write: the machine, whose `PUT` honours the header.
    Create,
    Delete,
    Revoke,
    Upload,
}

/// Who signs the request. The administrator's token comes on standard
/// input and only prepares; the daily account's comes from its file.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Who {
    Administrator,
    Daily,
}

/// The one table of what td-infra may ask of Azure, matched against the
/// literal address before anything parses it.
fn route(who: Who, method: &str, url: &str) -> Option<Route> {
    use Who::{Administrator, Daily};
    let (subscription, path) = url.strip_prefix(ARM)?.split_at_checked(36)?;
    if !guid(subscription) {
        return None;
    }
    let read_or_write = || match method {
        "GET" => Some(Route::Read),
        "PUT" => Some(Route::Write),
        _ => None,
    };
    if let Some(rest) = path.strip_prefix("/resourcegroups") {
        let group = rest.strip_suffix(GROUPS)?;
        return match (who, method, group) {
            // Which groups the account can see, checked before its token
            // is stored.
            (Administrator, "GET", "") => Some(Route::Read),
            (Administrator, _, _) => group
                .strip_prefix('/')
                .is_some_and(own_group)
                .then(read_or_write)?,
            _ => None,
        };
    }
    if let Some(provider) = path.strip_prefix("/providers/") {
        return ((who, method) == (Administrator, "GET")
            && matches!(
                provider.strip_suffix(GROUPS)?,
                "Microsoft.Compute" | "Microsoft.Network"
            ))
        .then_some(Route::Read);
    }
    let (group, path) = path
        .strip_prefix("/resourceGroups/")?
        .split_once("/providers/")?;
    if !own_group(group) {
        return None;
    }
    if let Some(rest) = path.strip_prefix("Microsoft.Authorization/roleAssignments/") {
        return (who == Administrator && guid(rest.strip_suffix("?api-version=2022-04-01")?))
            .then(read_or_write)?;
    }
    if let Some(rest) = path.strip_prefix("Microsoft.Compute/disks/") {
        return disk(who, method, rest);
    }
    if who != Daily {
        return None;
    }
    if let Some(rest) = path.strip_prefix("Microsoft.Compute/images/") {
        return name(rest.strip_suffix(COMPUTE)?).then(read_or_write)?;
    }
    if let Some(rest) = path.strip_prefix("Microsoft.Compute/virtualMachines/") {
        if method == "GET" {
            let rest = rest.strip_suffix("&$expand=instanceView").unwrap_or(rest);
            return name(rest.strip_suffix(COMPUTE)?).then_some(Route::Read);
        }
        return name(rest.strip_suffix(COMPUTE)?).then_some(match method {
            "PUT" => Route::Create,
            "DELETE" => Route::Delete,
            _ => return None,
        });
    }
    let (kind, rest) = path.strip_prefix("Microsoft.Network/")?.split_once('/')?;
    (matches!(
        kind,
        "networkSecurityGroups" | "virtualNetworks" | "publicIPAddresses" | "networkInterfaces"
    ) && name(rest.strip_suffix(NETWORK)?))
    .then(read_or_write)?
}

fn own_group(group: &str) -> bool {
    group.strip_prefix(AZURE_GROUP).is_some_and(name)
}

/// The data disk is the administrator's to create and nobody's to delete
/// or export. Only an upload's temporary disk has the other verbs.
fn disk(who: Who, method: &str, rest: &str) -> Option<Route> {
    if let Some(rest) = rest.strip_suffix(DISKS) {
        let data = rest.strip_suffix("-data").is_some_and(name);
        let upload = rest.strip_suffix("-upload").is_some_and(name);
        let system = rest.strip_suffix("-os").is_some_and(name);
        return match (who, method) {
            (_, "GET") if data => Some(Route::Read),
            (Who::Administrator, "PUT") if data => Some(Route::Write),
            (Who::Daily, "GET") if upload || system => Some(Route::Read),
            (Who::Daily, "PUT") if upload => Some(Route::Write),
            (Who::Daily, "DELETE") if upload => Some(Route::Delete),
            (Who::Daily, "UPLOAD") if upload => Some(Route::Upload),
            (Who::Daily, "POST") => {
                let disk = rest.strip_suffix("/endGetAccess")?;
                disk.strip_suffix("-upload")
                    .is_some_and(name)
                    .then_some(Route::Revoke)
            }
            _ => None,
        };
    }
    let lock = rest.strip_suffix(
        "-data/providers/Microsoft.Authorization/locks/keep?api-version=2016-09-01",
    )?;
    match (who, method) {
        (Who::Administrator, "GET") if name(lock) => Some(Route::Read),
        (Who::Administrator, "PUT") if name(lock) => Some(Route::Write),
        _ => None,
    }
}

/// Whether a 404 says that this very thing is absent, and not that the
/// request was wrong or refused.
pub(super) fn absent(body: &Json) -> bool {
    body.get("error")
        .and_then(|e| e.get("code"))
        .and_then(Json::as_str)
        .is_some_and(|code| {
            matches!(
                code,
                "ResourceNotFound"
                    | "ResourceGroupNotFound"
                    | "NotFound"
                    | "LockNotFound"
                    | "RoleAssignmentNotFound"
            )
        })
}

/// How one request reaches its host: td-net's client, or in tests a local
/// server standing in for every host.
struct Wire<'a> {
    send: &'a dyn Fn(Request<'_>, Timing) -> Result<Response>,
}

impl Wire<'_> {
    fn send(&self, request: Request<'_>, timing: Timing) -> Result<Response> {
        (self.send)(request, timing)
    }

    /// One request to the management endpoint, the only one to carry the
    /// token.
    fn manage(
        &self,
        token: &str,
        method: &str,
        url: &str,
        create: bool,
        body: Option<&[u8]>,
        until: Option<Instant>,
    ) -> Result<Response> {
        if !url.starts_with(ARM) {
            return Err(REFUSED);
        }
        let url = Url::parse_within(url, MAX_URL).map_err(|_| REFUSED)?;
        let mut auth = [0; MAX_TOKEN + 7];
        let header = td_alloc::format_into(&mut auth, format_args!("Bearer {token}"))
            .map_err(|_| REFUSED)?;
        let fields = [
            ("authorization", header),
            ("accept", "application/json"),
            ("content-type", "application/json"),
            ("if-none-match", "*"),
        ];
        let used = if create { 4 } else { 3 };
        let limit = Instant::now() + Duration::from_secs(90);
        self.send(
            Request {
                method,
                url: &url,
                fields: fields.get(..used).ok_or(REFUSED)?,
                body: body.map(Payload::Bytes),
            },
            Timing {
                deadline: Some(until.map_or(limit, |until| until.min(limit))),
                read: Some(Duration::from_secs(60)),
                write: Some(Duration::from_secs(60)),
            },
        )
    }

    /// Writes one range of the file as pages. The signed address is the
    /// whole authority here, so no token goes along.
    fn pages(&self, to: &Url, file: &File, from: u64, size: u64, until: Instant) -> Result<()> {
        let mut text = [0; 64];
        let last = from.checked_add(size - 1).ok_or(TRANSFER)?;
        let range = td_alloc::format_into(&mut text, format_args!("bytes={from}-{last}"))
            .map_err(|_| TRANSFER)?;
        let fields = [
            ("x-ms-version", STORAGE_VERSION),
            ("x-ms-page-write", "update"),
            ("x-ms-range", range),
            ("content-type", "application/octet-stream"),
        ];
        // The same bytes at the same place, so a lost answer is no reason to
        // start over.
        for _ in 0..3 {
            let mut reader = At {
                file,
                offset: from,
                left: size,
            };
            let answer = self.send(
                Request {
                    method: "PUT",
                    url: to,
                    fields: &fields,
                    body: Some(Payload::Reader(&mut reader, Some(size))),
                },
                Timing {
                    deadline: Some(until),
                    read: Some(Duration::from_secs(60)),
                    write: Some(Duration::from_secs(60)),
                },
            );
            match answer.map(|r| r.status) {
                Ok(201) => return Ok(()),
                Ok(408 | 429 | 500..=599) | Err(_) if Instant::now() < until => (),
                _ => return Err(TRANSFER),
            }
        }
        Err(TRANSFER)
    }
}

/// One stretch of a file, read without moving its cursor.
struct At<'a> {
    file: &'a File,
    offset: u64,
    left: u64,
}

impl Read for At<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = usize::try_from(self.left).map_or(buf.len(), |left| left.min(buf.len()));
        let n = self
            .file
            .read_at(buf.get_mut(..want).unwrap_or_default(), self.offset)?;
        self.offset += n as u64;
        self.left -= n as u64;
        Ok(n)
    }
}

fn zero(file: &File, from: u64, size: u64) -> Result<bool> {
    let mut part = At {
        file,
        offset: from,
        left: size,
    };
    let mut buf = [0; 65536];
    while part.left != 0 {
        let n = part.read(&mut buf).map_err(|_| TRANSFER)?;
        if n == 0 {
            return Err(TRANSFER);
        }
        if buf.get(..n).ok_or(TRANSFER)?.iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The upload address a grant returned: a managed disk's storage host, one
/// blob and a signature for that blob.
fn storage(address: &str) -> Option<Url> {
    let (host, path) = address.strip_prefix("https://")?.split_once('/')?;
    let labels = host
        .strip_suffix(".blob.core.windows.net")
        .or_else(|| host.strip_suffix(".blob.storage.azure.net"))?;
    let (disk, partition) = labels.split_once('.').unwrap_or((labels, "a"));
    if !disk.starts_with("md-") || !name(disk) || !super::label(partition) {
        return None;
    }
    let (blob, query) = path.split_once('?')?;
    let (container, blob) = blob.split_once('/')?;
    let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
    let signed = |key: &str| {
        query
            .split('&')
            .filter(|pair| pair.starts_with(key) && pair.len() > key.len())
            .count()
            == 1
    };
    if !plain(container)
        || !plain(blob)
        || !query.bytes().all(|b| unreserved(b) || b"%&=:".contains(&b))
        || !signed("sig=")
        || !signed("sr=")
        || query.split('&').any(|p| p.starts_with("comp="))
    {
        return None;
    }
    let mut text = [0; MAX_URL];
    let page = td_alloc::format_into(&mut text, format_args!("{address}&comp=page")).ok()?;
    Url::parse_within(page, MAX_URL).ok()
}

/// Where a grant that is not ready yet may be asked for: a disk operation
/// of the same subscription and region, under the grant's own version. The
/// last four fields are Azure's signature over the rest.
fn operation(disk: &str, region: &str, location: &str) -> bool {
    let parse = || {
        let (id, query) = location
            .strip_prefix(ARM)?
            .strip_prefix(disk.strip_prefix(ARM)?.get(..36)?)?
            .strip_prefix("/providers/Microsoft.Compute/locations/")?
            .strip_prefix(region)?
            .strip_prefix("/DiskOperations/")?
            .split_once('?')?;
        let mut seen = [false; 7];
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=')?;
            let keys = ["monitor", "api-version", "p", "t", "c", "s", "h"];
            let at = keys.iter().position(|k| *k == key)?;
            let fits = match key {
                "monitor" => value == "true",
                "api-version" => DISKS.strip_prefix("?api-version=") == Some(value),
                "p" => guid(value),
                _ => !value.is_empty() && value.bytes().all(unreserved),
            };
            if !fits || std::mem::replace(seen.get_mut(at)?, true) {
                return None;
            }
        }
        (guid(id) && seen.starts_with(&[true, true])).then_some(())
    };
    location.len() <= MAX_URL && parse().is_some()
}

/// The signed address in a grant's finished reply.
fn signed(response: Response) -> Result<Url> {
    if !response.delimited() {
        return Err(TRANSFER);
    }
    let mut raw = [0; 16385];
    let bytes = bounded(response.into_body(), &mut raw, TRANSFER)?;
    let mut compact = [0; 16384];
    let (body, _) = super::object(bytes, &mut compact, TRANSFER)?;
    body.get("accessSAS")
        .and_then(Json::as_str)
        .and_then(storage)
        .ok_or("Azure returned no usable upload address")
}

fn grant(wire: &Wire<'_>, token: &str, disk: &str, region: &str, until: Instant) -> Result<Url> {
    let mut text = [0; 1024];
    let path = disk.strip_suffix(DISKS).ok_or(REFUSED)?;
    let url = td_alloc::format_into(&mut text, format_args!("{path}/beginGetAccess{DISKS}"))
        .map_err(|_| REFUSED)?;
    let first = wire.manage(token, "POST", url, false, Some(GRANT), Some(until))?;
    match first.status {
        200 => return signed(first),
        202 => (),
        status => return Err(failure(status)),
    }
    let mut kept = [0; MAX_URL];
    let next = first
        .location()
        .filter(|next| operation(disk, region, next))
        .ok_or("Azure returned no usable operation address")?;
    let next = td_alloc::format_into(&mut kept, format_args!("{next}")).map_err(|_| TRANSFER)?;
    for _ in 0..60 {
        let response = wire.manage(token, "GET", next, false, None, Some(until))?;
        match response.status {
            200 => return signed(response),
            202 => std::thread::sleep(PAUSE),
            status => return Err(failure(status)),
        }
    }
    Err(TRANSFER)
}

const PAUSE: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 2000 });

fn failure(status: u16) -> &'static str {
    syntax::OPERATOR_FAILURES
        .iter()
        .find(|(_, http, _)| *http == Some(status))
        .map_or(UNCONFIRMED, |&(_, _, label)| label)
}

/// Fills one temporary disk from a fixed VHD: a write grant, its pages,
/// and the end of the grant whether or not they arrived.
fn upload(
    wire: &Wire<'_>,
    token: &str,
    disk: &str,
    region: &str,
    path: &Path,
    out: &mut impl Write,
) -> Result<()> {
    let until = Instant::now() + UPLOAD;
    let (file, before) = private(path, VHD)?;
    let size = before.len();
    let mut cookie = [0; 8];
    let footer = size.checked_sub(FOOTER).filter(|n| *n != 0).ok_or(VHD)?;
    file.read_exact_at(&mut cookie, footer).map_err(|_| VHD)?;
    if cookie != *b"conectix" || !footer.is_multiple_of(1 << 20) {
        return Err(VHD);
    }
    let to = grant(wire, token, disk, region, until)?;
    let sent = send_pages(wire, &to, &file, size, until);
    let mut text = [0; 1024];
    let done = disk
        .strip_suffix(DISKS)
        .and_then(|path| {
            td_alloc::format_into(&mut text, format_args!("{path}/endGetAccess{DISKS}")).ok()
        })
        .ok_or(REFUSED)
        .and_then(|url| wire.manage(token, "POST", url, false, Some(b""), None))
        .and_then(|r| match r.status {
            200 | 202 => Ok(()),
            status => Err(failure(status)),
        });
    let written = sent?;
    done?;
    stable(&file, &before, TRANSFER)?;
    writeln!(
        out,
        r#"{{"status":200,"body":{{"bytes":{size},"written":{written}}}}}"#
    )
    .and_then(|()| out.flush())
    .map_err(|_| UNCONFIRMED)
}

fn send_pages(wire: &Wire<'_>, to: &Url, file: &File, size: u64, until: Instant) -> Result<u64> {
    let mut written = 0;
    let mut from = 0;
    while from < size {
        let part = RANGE.min(size - from);
        // A new disk reads as zeros. The last range holds the footer.
        if from + part == size || !zero(file, from, part)? {
            wire.pages(to, file, from, part, until)?;
            written += part;
        }
        from += part;
    }
    Ok(written)
}

fn reply(route: Route, response: Response, token: &str, out: &mut impl Write) -> Result<()> {
    let status = response.status;
    let accepted = match route {
        Route::Read => {
            return super::reply(super::Route::Azure, "GET", response, token, 0, out).map_err(
                |why| {
                    if why == UNCONFIRMED {
                        failure(status)
                    } else {
                        why
                    }
                },
            )
        }
        Route::Write | Route::Create => matches!(status, 200..=202),
        Route::Delete => matches!(status, 200 | 202 | 204),
        Route::Revoke => matches!(status, 200 | 202),
        Route::Upload => false,
    };
    if !accepted {
        return Err(failure(status));
    }
    // The caller reads the resource back; what the write answered is not
    // evidence and stays here.
    writeln!(out, r#"{{"status":{status},"body":{{}}}}"#)
        .and_then(|()| out.flush())
        .map_err(|_| UNCONFIRMED)
}

struct Call<'a> {
    route: Route,
    method: &'a str,
    url: &'a str,
    token: Option<&'a Path>,
    /// What an upload sends, and the disk's region.
    file: Option<(&'a str, &'a Path)>,
}

impl<'a> Call<'a> {
    fn parse(args: &'a [String]) -> Result<Self> {
        let words = args.iter().map(String::as_str);
        let mut slots = [""; 5];
        if words.len() > slots.len() {
            return Err(REFUSED);
        }
        for (slot, word) in slots.iter_mut().zip(words) {
            *slot = word;
        }
        let (who, token, method, url, file) = match (args.len(), slots) {
            (3, ["operator", method, url, ..]) => (Who::Administrator, None, method, url, None),
            (3, [token, method, url, ..]) => (Who::Daily, Some(token), method, url, None),
            (5, [token, method @ "UPLOAD", url, region, file]) => {
                (Who::Daily, Some(token), method, url, Some((region, file)))
            }
            _ => return Err(REFUSED),
        };
        let route = route(who, method, url).ok_or(REFUSED)?;
        if (route == Route::Upload) != file.is_some()
            || file.is_some_and(|(region, _)| !super::label(region))
            || [token, file.map(|(_, path)| path)]
                .iter()
                .flatten()
                .any(|path| !path.starts_with('/'))
        {
            return Err(REFUSED);
        }
        Ok(Self {
            route,
            method,
            url,
            token: token.map(Path::new),
            file: file.map(|(region, path)| (region, Path::new(path))),
        })
    }

    fn execute(&self, wire: &Wire<'_>, input: impl Read, out: &mut impl Write) -> Result<()> {
        let mut raw = [0; operator::STORAGE];
        let mut scratch = [0; MAX_BODY];
        let writes = matches!(self.route, Route::Write | Route::Create);
        let mut held = [0; MAX_TOKEN + 2];
        let (token, body) = if let Some(path) = self.token {
            let token = bearer(path, &mut held)?;
            let body = if writes {
                bounded(input, &mut raw, REFUSED)?
            } else {
                b""
            };
            (token, body)
        } else {
            let data = bounded(input, &mut raw, REFUSED)?;
            let newline = data.iter().position(|&b| b == b'\n').ok_or(REFUSED)?;
            let (token, body) = data.split_at_checked(newline).ok_or(REFUSED)?;
            let token = std::str::from_utf8(token)
                .ok()
                .filter(|token| token_syntax(token))
                .ok_or(REFUSED)?;
            (token, body.strip_prefix(b"\n").ok_or(REFUSED)?)
        };
        let body = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some((region, file)) = self.file {
            return upload(wire, token, self.url, region, file, out);
        }
        let body = if writes {
            let parsed = compact_object(body, &mut scratch, REFUSED)?;
            if super::echoes(&parsed, token) {
                return Err(REFUSED);
            }
            Some(body)
        } else if body.is_empty() {
            (self.route == Route::Revoke).then_some(body)
        } else {
            return Err(REFUSED);
        };
        let create = self.route == Route::Create;
        let response = wire.manage(token, self.method, self.url, create, body, None)?;
        reply(self.route, response, token, out)
    }
}

/// Exchanges one authorization code at the tenant's own endpoint for a
/// token to the management endpoint.
fn exchange(client: &Client, record: &Json, out: &mut impl Write) -> Result<()> {
    let mut storage = [0; 16384];
    let (url, form) = exchange_form(record, &mut storage)?;
    let body = fetch(client, &url, None, form)?;
    receipt(&body, out)
}

fn exchange_form<'a>(record: &Json, form: &'a mut [u8]) -> Result<(Url, &'a [u8])> {
    let text = |key| record.get(key).and_then(Json::as_str).ok_or(REFUSED);
    let (tenant, id) = (text("tenant")?, text("client_id")?);
    let Proof {
        code,
        verifier,
        port,
    } = Proof::read(record)?;
    if !matches!(record, Json::Obj(fields) if fields.len() == 5) || !guid(tenant) || !guid(id) {
        return Err(REFUSED);
    }
    let mut redirect = [0; 32];
    let uri = td_alloc::format_into(&mut redirect, format_args!("http://localhost:{port}"))
        .map_err(|_| REFUSED)?;
    let mut writer = io::Cursor::new(&mut *form);
    td_url::form_urlencoded(
        [
            ("client_id", id),
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", uri),
            ("scope", SCOPE),
        ],
        &mut |s| writer.write_all(s.as_bytes()),
    )
    .map_err(|_| REFUSED)?;
    let len = usize::try_from(writer.position()).map_err(|_| REFUSED)?;
    let mut address = [0; 128];
    let url = td_alloc::format_into(
        &mut address,
        format_args!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"),
    )
    .map_err(|_| REFUSED)?;
    Ok((
        Url::parse_within(url, 128).map_err(|_| REFUSED)?,
        form.get(..len).ok_or(REFUSED)?,
    ))
}

fn receipt(body: &Json, out: &mut impl Write) -> Result<()> {
    const FAILED: &str = "Azure sign-in failed";
    let text = |key| body.get(key).and_then(Json::as_str).ok_or(FAILED);
    let token = text("access_token")?;
    let Some(Json::Num(seconds)) = body.get("expires_in") else {
        return Err(FAILED);
    };
    let seconds = seconds.parse::<u32>().map_err(|_| FAILED)?;
    if !token_syntax(token) || !text("token_type")?.eq_ignore_ascii_case("Bearer") {
        return Err(FAILED);
    }
    writeln!(
        out,
        r#"{{"access_token":"{token}","expires_in":{seconds}}}"#
    )
    .and_then(|()| out.flush())
    .map_err(|_| FAILED)
}

/// `args` after the word `azure`.
pub(super) fn run(args: &[String]) -> Result<()> {
    let terminal = || io::stdin().is_terminal() || io::stdout().is_terminal();
    let out = &mut io::stdout().lock();
    if matches!(args, [action] if action == "exchange") {
        if terminal() {
            return Err(REFUSED);
        }
        return exchange(&client()?, &read_input(io::stdin().lock())?, out);
    }
    let call = Call::parse(args)?;
    if call.token.is_none() && terminal() {
        return Err(REFUSED);
    }
    let client = client()?.with_pool();
    let send = |request: Request<'_>, timing: Timing| {
        client.send(request, timing).map_err(|_| UNCONFIRMED)
    };
    call.execute(&Wire { send: &send }, io::stdin().lock(), out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::infra::tests::with_provider;
    use crate::test_temp::TempDir;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    const SUB: &str =
        "https://management.azure.com/subscriptions/01234567-89ab-cdef-0123-456789abcdef";
    const ID: &str = "11111111-2222-3333-4444-555555555555";
    const TOKEN: &str = "daily-aB+/==";
    const HOST: &str = "md-impexp-t0rdsf.blob.core.windows.net";
    const SAS: &str = "https://md-impexp-t0rdsf.blob.core.windows.net/w2c3mj0k/abcd?sv=2017-04-17&sr=b&si=600a9281&sig=xXaT6m%2BnPX%3D";

    fn group(rest: &str) -> String {
        format!("{SUB}/resourceGroups/td-infra-mx/providers/{rest}")
    }
    fn disk(name: &str) -> String {
        group(&format!("Microsoft.Compute/disks/{name}{DISKS}"))
    }

    /// Everything td-infra may ask, with who asks it.
    fn allowed() -> Vec<(Who, &'static str, String, Route)> {
        use Who::{Administrator as A, Daily as D};
        let own = format!("{SUB}/resourcegroups/td-infra-mx{GROUPS}");
        let lock = group("Microsoft.Compute/disks/mx-data/providers/Microsoft.Authorization/locks/keep?api-version=2016-09-01");
        let role = group(&format!(
            "Microsoft.Authorization/roleAssignments/{ID}?api-version=2022-04-01"
        ));
        let image = group(&format!("Microsoft.Compute/images/mx-1{COMPUTE}"));
        let machine = group(&format!("Microsoft.Compute/virtualMachines/mx{COMPUTE}"));
        let mut all = vec![
            (
                A,
                "GET",
                format!("{SUB}/resourcegroups{GROUPS}"),
                Route::Read,
            ),
            (
                A,
                "GET",
                format!("{SUB}/providers/Microsoft.Compute{GROUPS}"),
                Route::Read,
            ),
            (
                A,
                "GET",
                format!("{SUB}/providers/Microsoft.Network{GROUPS}"),
                Route::Read,
            ),
            (A, "GET", own.clone(), Route::Read),
            (A, "PUT", own, Route::Write),
            (A, "GET", disk("mx-data"), Route::Read),
            (A, "PUT", disk("mx-data"), Route::Write),
            (A, "GET", lock.clone(), Route::Read),
            (A, "PUT", lock, Route::Write),
            (A, "GET", role.clone(), Route::Read),
            (A, "PUT", role, Route::Write),
            (D, "GET", disk("mx-data"), Route::Read),
            (D, "GET", disk("mx-1-upload"), Route::Read),
            (D, "GET", disk("mx-1-os"), Route::Read),
            (D, "PUT", disk("mx-1-upload"), Route::Write),
            (D, "DELETE", disk("mx-1-upload"), Route::Delete),
            (D, "UPLOAD", disk("mx-1-upload"), Route::Upload),
            (D, "POST", disk("mx-1-upload/endGetAccess"), Route::Revoke),
            (D, "GET", image.clone(), Route::Read),
            (D, "PUT", image, Route::Write),
            (D, "GET", machine.clone(), Route::Read),
            (
                D,
                "GET",
                format!("{machine}&$expand=instanceView"),
                Route::Read,
            ),
            (D, "PUT", machine.clone(), Route::Create),
            (D, "DELETE", machine, Route::Delete),
        ];
        for kind in [
            "networkSecurityGroups",
            "virtualNetworks",
            "publicIPAddresses",
            "networkInterfaces",
        ] {
            let url = group(&format!("Microsoft.Network/{kind}/mx{NETWORK}"));
            all.push((D, "GET", url.clone(), Route::Read));
            all.push((D, "PUT", url, Route::Write));
        }
        all
    }

    #[test]
    fn only_the_listed_requests_of_each_account() {
        let table = allowed();
        for (who, method, url, expected) in &table {
            assert_eq!(route(*who, method, url), Some(*expected), "{method} {url}");
            // td-url must send what was checked.
            let parsed = Url::parse_within(url, MAX_URL).unwrap();
            assert!(url.ends_with(parsed.path_and_query()), "{url}");
            for method in ["GET", "PUT", "POST", "DELETE", "PATCH", "HEAD", "UPLOAD"] {
                for other in [Who::Administrator, Who::Daily] {
                    let listed = table
                        .iter()
                        .find(|(w, m, u, _)| (*w, *m, u) == (other, method, url))
                        .map(|entry| entry.3);
                    assert_eq!(route(other, method, url), listed, "{method} {url}");
                }
            }
            for bad in [
                url.replace("https:", "http:"),
                url.replace("https://", "https://user@"),
                url.replace(".com/", ".com:443/"),
                url.replace(".com/", ".com.example/"),
                url.replace("management.azure.com", "login.microsoftonline.com"),
                url.replace("management.azure.com", HOST),
                url.replace("01234567-", "0123456A-"),
                url.replace("subscriptions/", "subscriptions/../subscriptions/"),
                url.replace("api-version=2", "api-version=1"),
                format!("{url}&x=1"),
                format!("{url}#x"),
                format!("{url}/"),
            ] {
                assert_eq!(route(*who, method, &bad), None, "{method} {bad}");
            }
            // The one read outside the group names no group.
            if url.contains("td-infra-") {
                for other in [
                    "mail",
                    "td-infra-",
                    "td-infra-MX",
                    "td-infra-mx/../mail",
                    "td-infra%2dmx",
                ] {
                    let bad = url.replace("td-infra-mx", other);
                    assert_eq!(route(*who, method, &bad), None, "{method} {bad}");
                }
            }
        }
    }

    #[test]
    fn nothing_deletes_or_exports_what_holds_mail() {
        let own = format!("{SUB}/resourcegroups/td-infra-mx{GROUPS}");
        let data = disk("mx-data");
        let export = disk("mx-data/beginGetAccess");
        let direct = disk("mx-1-upload/beginGetAccess");
        let machine = group(&format!(
            "Microsoft.Compute/virtualMachines/mx/start{COMPUTE}"
        ));
        let run = group(&format!(
            "Microsoft.Compute/virtualMachines/mx/runCommand{COMPUTE}"
        ));
        for who in [Who::Administrator, Who::Daily] {
            for (method, url) in [
                ("DELETE", &own),
                ("DELETE", &data),
                ("UPLOAD", &data),
                ("POST", &export),
                ("UPLOAD", &export),
                // A grant's reply is the signed address: only UPLOAD, which
                // keeps it, may ask for one.
                ("POST", &direct),
                ("GET", &direct),
                ("POST", &machine),
                ("POST", &run),
            ] {
                assert_eq!(route(who, method, url), None, "{method} {url}");
            }
        }
        assert_eq!(route(Who::Daily, "PUT", &data), None);
    }

    #[test]
    fn words_must_fit_a_request() {
        let image = group(&format!("Microsoft.Compute/images/mx-1{COMPUTE}"));
        let upload = disk("mx-1-upload");
        let own = format!("{SUB}/resourcegroups/td-infra-mx{GROUPS}");
        let parse = |words: &[&str]| {
            let args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
            Call::parse(&args).is_ok()
        };
        assert!(parse(&["/t/azure.token", "GET", &image]));
        assert!(parse(&[
            "/t/azure.token",
            "UPLOAD",
            &upload,
            "eastus2",
            "/t/mx-1.vhd"
        ]));
        assert!(parse(&["operator", "PUT", &own]));
        for bad in [
            &["azure.token", "GET", &image][..],
            &["operator", "GET", &image],
            &["/t/azure.token", "PUT", &own],
            &["/t/azure.token", "UPLOAD", &upload],
            &["/t/azure.token", "UPLOAD", &upload, "eastus2", "mx-1.vhd"],
            &["/t/azure.token", "UPLOAD", &upload, "/t/mx-1.vhd"],
            &["/t/azure.token", "UPLOAD", &upload, "", "/t/mx-1.vhd"],
            &["/t/azure.token", "UPLOAD", &upload, "x/y", "/t/mx-1.vhd"],
            &["/t/azure.token", "PUT", &upload, "eastus2", "/t/mx-1.vhd"],
            &["/t/azure.token", "GET"],
            &["/t/azure.token", "GET", &image, "", ""],
            &["/t/azure.token", "GET", &image, "", "", ""],
            &[],
        ] {
            assert!(!parse(bad), "{bad:?}");
        }
    }

    #[test]
    fn an_upload_address_is_one_signed_blob_of_a_managed_disk() {
        for good in [
            SAS.to_string(),
            SAS.replace(HOST, "md-gpvmcxz.partition.blob.storage.azure.net"),
            SAS.replace("&si=600a9281", "&st=2027-01-01T10:00:00Z"),
        ] {
            let url = storage(&good).unwrap();
            assert!(url.text().ends_with("&comp=page"));
            assert!(url.text().starts_with("https://md-"));
        }
        for bad in [
            SAS.replace("https:", "http:"),
            SAS.replace(HOST, "management.azure.com"),
            SAS.replace(HOST, "example.org"),
            SAS.replace(HOST, "account.blob.core.windows.net"),
            SAS.replace(HOST, "md-.blob.core.windows.net"),
            SAS.replace(HOST, "md-a.b.c.blob.core.windows.net"),
            SAS.replace(HOST, "example.org#.blob.core.windows.net"),
            SAS.replace(HOST, "md-a.example.org/x.blob.core.windows.net"),
            SAS.replace(HOST, "user@md-a.blob.core.windows.net"),
            SAS.replace(HOST, "md-a.blob.core.windows.net:444"),
            SAS.replace(HOST, "md-a.blob.core.windows.net.example.org"),
            SAS.replace("/abcd", ""),
            SAS.replace("/abcd", "/abcd/more"),
            SAS.replace("/abcd", "/../abcd"),
            SAS.replace("sig=", "sag="),
            SAS.replace("sr=b", "sr=b&sig=other"),
            SAS.replace("sr=b", "sr=b&comp=metadata"),
            SAS.replace("sr=b", "sr=b#"),
            SAS.replace("sr=b", "sr=b\r\nx: y"),
            format!("{SAS}{}", "A".repeat(MAX_URL)),
        ] {
            assert!(storage(&bad).is_none(), "{bad}");
        }
    }

    /// A real reply's shape and length, its signature made up.
    fn poll() -> String {
        format!(
            "{SUB}/providers/Microsoft.Compute/locations/eastus2/DiskOperations/{ID}?p={ID}&monitor=true&api-version=2026-03-02&t=638946386621074887&c={}&s={}&h=xAylIUbAPo4dA7NQjqeMVMKv65s86b-sRZv6sDFncHs",
            "MIIIpTCCBo2gAwIBAgIT_g-4".repeat(125),
            "BrsW9_ZI".repeat(43),
        )
    }

    #[test]
    fn a_grant_is_polled_only_as_its_own_disk_operation() {
        let disk = disk("mx-1-upload");
        let ours = |location: &str| operation(&disk, "eastus2", location);
        assert!(ours(&poll()));
        // As older versions of Azure's interface signed nothing.
        let (short, _) = poll()
            .split_once("&t=")
            .map(|(a, _)| (a.to_string(), ()))
            .unwrap();
        assert!(ours(&short));
        assert!(ours(&short.replace(&format!("p={ID}&"), "")));
        for bad in [
            poll().replace("https:", "http:"),
            poll().replace("management.azure.com", "example.org"),
            poll().replace("management.azure.com", HOST),
            poll().replace("01234567-", "11234567-"),
            poll().replace("eastus2", "eastus"),
            poll().replace("eastus2", "eastus2/x"),
            // The form of machines and images, and the reference's sample.
            poll().replace("/DiskOperations/", "/operations/"),
            poll().replace("/DiskOperations/", "/diskoperations/"),
            poll().replace("?p=", "&p="),
            poll().replace("Microsoft.Compute", "Microsoft.Storage"),
            poll().replace(&format!("{ID}?"), "../../x?"),
            poll().replace("?p=", "/x?p="),
            poll().replace("?p=", "?p=x"),
            poll().replace("monitor=true", "monitor=false"),
            poll().replace("&monitor=true", ""),
            poll().replace("2026-03-02", "2025-01-02"),
            poll().replace("&t=", "&monitor=true&t="),
            poll().replace("&t=", "&x=1&t="),
            poll().replace("&h=", "&h=a#b"),
            poll().replace("&h=", "&h=%0d"),
            format!("{}{}", poll(), "a".repeat(MAX_URL)),
        ] {
            assert!(!ours(&bad), "{bad}");
        }
    }

    struct Seen {
        line: String,
        host: String,
        head: String,
        body: Vec<u8>,
    }

    /// Runs `send` against a local server that stands in for every host and
    /// answers with `answer`. What it was asked, in order.
    fn serve<T>(
        answer: impl Fn(&Seen, usize) -> (u16, String, String) + Send,
        send: impl FnOnce(&Wire<'_>) -> T,
    ) -> (T, Vec<Seen>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let local = format!("http://{address}");
        let client = Client::new(
            crate::transport::public_tls().unwrap(),
            Duration::from_secs(5),
        );
        std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                let mut seen: Vec<Seen> = Vec::new();
                loop {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut head = Vec::new();
                    let mut b = [0; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if stream.read(&mut b).unwrap() == 0 {
                            return seen;
                        }
                        head.extend(b);
                    }
                    let head = String::from_utf8(head).unwrap();
                    let field = |name: &str| {
                        head.split(&format!("\r\n{name}: "))
                            .nth(1)
                            .and_then(|t| t.split("\r\n").next())
                            .map(str::to_string)
                    };
                    let size = field("content-length").map_or(0, |n| n.parse().unwrap());
                    let mut body = vec![0; size];
                    stream.read_exact(&mut body).unwrap();
                    let request = Seen {
                        line: head.split(" HTTP/1.1").next().unwrap().to_string(),
                        host: field("x-test-host").unwrap(),
                        head: head.clone(),
                        body,
                    };
                    let (status, fields, text) = answer(&request, seen.len());
                    seen.push(request);
                    write!(
                        stream,
                        "HTTP/1.1 {status} X\r\n{fields}Content-Length: {}\r\n\r\n{text}",
                        text.len()
                    )
                    .unwrap();
                }
            });
            let reroute = |request: Request<'_>, timing: Timing| {
                let url = format!("{local}{}", request.url.path_and_query());
                let url = Url::parse_within(&url, MAX_URL).unwrap();
                let mut fields = request.fields.to_vec();
                fields.push(("x-test-host", crate::transport::authority(request.url)));
                let request = Request {
                    method: request.method,
                    url: &url,
                    fields: &fields,
                    body: request.body.map(|body| match body {
                        Payload::Reader(reader, size) => Payload::Reader(reader, size),
                        Payload::Bytes(bytes) => Payload::Bytes(bytes),
                    }),
                };
                client.send(request, timing).map_err(|_| UNCONFIRMED)
            };
            let result = send(&Wire { send: &reroute });
            // An empty connection ends the server.
            drop(std::net::TcpStream::connect(address).unwrap());
            (result, server.join().unwrap())
        })
    }

    fn private_file(dir: &TempDir, name: &str, bytes: &[u8]) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path.to_str().unwrap().to_string()
    }

    fn call(words: &[&str], input: &str, status: u16, reply: &str) -> (Result<String>, Vec<Seen>) {
        let dir = TempDir::new("azure-call").unwrap();
        let token = private_file(&dir, "token", TOKEN.as_bytes());
        let mut args: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        if args[0] != "operator" {
            args.insert(0, token);
        }
        serve(
            |_, _| (status, "Location: /follow\r\n".into(), reply.into()),
            |wire| {
                let mut out = Vec::new();
                Call::parse(&args)?.execute(wire, input.as_bytes(), &mut out)?;
                Ok(String::from_utf8(out).unwrap())
            },
        )
    }

    #[test]
    fn management_requests_carry_the_token_and_writes_answer_a_status_only() {
        let image = group(&format!("Microsoft.Compute/images/mx-1{COMPUTE}"));
        let machine = group(&format!("Microsoft.Compute/virtualMachines/mx{COMPUTE}"));
        let own = format!("{SUB}/resourcegroups/td-infra-mx{GROUPS}");
        let body = r#"{"location":"eastus2"}"#;
        let (out, seen) = call(&["GET", &image], "", 200, "{ \"name\": \"mx-1\" }");
        assert_eq!(
            out.unwrap(),
            "{\"status\":200,\"body\":{\"name\":\"mx-1\"}}\n"
        );
        let [request] = &seen[..] else { panic!() };
        assert_eq!(request.host, "management.azure.com");
        assert!(request
            .head
            .contains(&format!("\r\nauthorization: Bearer {TOKEN}\r\n")));
        assert!(!request.head.contains("if-none-match"));

        let secret = r#"{"properties":{"private":"words"}}"#;
        for (status, url, create) in [
            (201, &image, false),
            (202, &image, false),
            (201, &machine, true),
        ] {
            let (out, seen) = call(&["PUT", url], body, status, secret);
            assert_eq!(
                out.unwrap(),
                format!("{{\"status\":{status},\"body\":{{}}}}\n")
            );
            assert_eq!(seen[0].body, body.as_bytes());
            assert_eq!(seen[0].head.contains("\r\nif-none-match: *\r\n"), create);
        }
        let (out, _) = call(&["DELETE", &machine], "", 202, "");
        assert_eq!(out.unwrap(), "{\"status\":202,\"body\":{}}\n");

        // The administrator's token arrives on standard input.
        let (out, seen) = call(
            &["operator", "PUT", &own],
            &format!("admin-token\n{body}\n"),
            201,
            "{}",
        );
        assert_eq!(out.unwrap(), "{\"status\":201,\"body\":{}}\n");
        assert!(seen[0]
            .head
            .contains("\r\nauthorization: Bearer admin-token\r\n"));
        assert_eq!(seen[0].body, body.as_bytes());
    }

    /// Azure's answers name where to ask later. The caller reads the
    /// resource itself, so nothing goes there.
    #[test]
    fn a_write_follows_no_operation() {
        let dir = TempDir::new("azure-write").unwrap();
        let token = private_file(&dir, "token", TOKEN.as_bytes());
        let network = poll()
            .replace("Microsoft.Compute", "Microsoft.Network")
            .replace("/DiskOperations/", "/operations/");
        let results = network.replace("/operations/", "/operationResults/");
        let compute = poll().replace("/DiskOperations/", "/operations/");
        let machine = group(&format!("Microsoft.Compute/virtualMachines/mx{COMPUTE}"));
        let nic = group(&format!("Microsoft.Network/networkInterfaces/mx{NETWORK}"));
        let image = group(&format!("Microsoft.Compute/images/mx-1{COMPUTE}"));
        let upload = disk("mx-1-upload");
        let end = disk("mx-1-upload/endGetAccess");
        for (method, url, status, later, location) in [
            ("PUT", &upload, 202, poll(), poll()),
            ("DELETE", &upload, 202, poll(), poll()),
            ("POST", &end, 202, poll(), poll()),
            ("PUT", &image, 201, compute.clone(), String::new()),
            ("PUT", &machine, 201, compute.clone(), String::new()),
            ("DELETE", &machine, 202, compute.clone(), compute.clone()),
            ("PUT", &nic, 201, network.clone(), results.clone()),
        ] {
            let args = [token.clone(), method.into(), url.clone()];
            let input: &[u8] = if method == "PUT" { b"{}" } else { b"" };
            let (out, seen) = serve(
                |_, _| {
                    let later = later.replace("&monitor=true", "");
                    let mut fields = format!("Azure-AsyncOperation: {later}\r\n");
                    if !location.is_empty() {
                        fields += &format!("Location: {location}\r\n");
                    }
                    (status, fields, String::new())
                },
                |wire| {
                    let mut out = Vec::new();
                    Call::parse(&args)?.execute(wire, input, &mut out)?;
                    Ok::<_, &str>(String::from_utf8(out).unwrap())
                },
            );
            let receipt = format!("{{\"status\":{status},\"body\":{{}}}}\n");
            assert_eq!(out.unwrap(), receipt, "{method} {url}");
            assert_eq!(seen.len(), 1);
        }
    }

    #[test]
    fn unusable_replies_and_inputs_are_refused() {
        let image = group(&format!("Microsoft.Compute/images/mx-1{COMPUTE}"));
        let absent = r#"{"error":{"code":"ResourceNotFound","message":"private"}}"#;
        let (out, _) = call(&["GET", &image], "", 404, absent);
        assert_eq!(out.unwrap(), "{\"status\":404,\"body\":{}}\n");
        for (status, reply, why) in [
            (
                404,
                r#"{"error":{"code":"InvalidResourceType"}}"#,
                "HTTP 404 (absence unconfirmed)",
            ),
            (404, "{}", "HTTP 404 (absence unconfirmed)"),
            (403, absent, "HTTP 403"),
            (409, "private", "HTTP 409"),
            (302, "{}", UNCONFIRMED),
            (200, "private", "HTTP 200 (unverified reply)"),
            (200, r#"{"error":{}}"#, "HTTP 200 (unverified reply)"),
            (
                200,
                &format!(r#"{{"echo":"{TOKEN}"}}"#),
                "HTTP 200 (unverified reply)",
            ),
        ] {
            let (out, seen) = call(&["GET", &image], "", status, reply);
            assert_eq!(out, Err(why), "{status} {reply}");
            // A redirect is not followed.
            assert_eq!(seen.len(), 1);
        }
        for (words, input) in [
            (&["PUT", &image][..], ""),
            (&["PUT", &image], "[]"),
            (&["PUT", &image], "{ }"),
            (
                &["PUT", &image],
                &format!(r#"{{"x":"{}"}}"#, "a".repeat(MAX_BODY)),
            ),
            (&["PUT", &image], &format!(r#"{{"x":"{TOKEN}"}}"#)),
            (
                &[
                    "operator",
                    "PUT",
                    &format!("{SUB}/resourcegroups/td-infra-mx{GROUPS}"),
                ],
                "{}",
            ),
            (
                &["operator", "GET", &format!("{SUB}/resourcegroups{GROUPS}")],
                "admin\n{}",
            ),
            (
                &["operator", "GET", &format!("{SUB}/resourcegroups{GROUPS}")],
                "admin",
            ),
        ] {
            let (out, seen) = call(words, input, 200, "{}");
            assert_eq!(out, Err(REFUSED), "{words:?} {input}");
            assert!(seen.is_empty());
        }
    }

    /// Nine MiB and a footer: data, zeros, and a part with the footer.
    fn vhd() -> Vec<u8> {
        let mut bytes = vec![0; 9 << 20];
        bytes[5] = 7;
        let mut footer = [0; 512];
        footer[..8].copy_from_slice(b"conectix");
        bytes.extend(footer);
        bytes
    }

    fn transfer(
        file: &[u8],
        answer: impl Fn(&Seen, usize) -> (u16, String, String) + Send,
    ) -> (Result<String>, Vec<Seen>) {
        let dir = TempDir::new("azure-upload").unwrap();
        let args = [
            private_file(&dir, "token", TOKEN.as_bytes()),
            "UPLOAD".into(),
            disk("mx-1-upload"),
            "eastus2".into(),
            private_file(&dir, "mx-1.vhd", file),
        ];
        serve(answer, |wire| {
            let mut out = Vec::new();
            Call::parse(&args)?.execute(wire, b"".as_slice(), &mut out)?;
            Ok(String::from_utf8(out).unwrap())
        })
    }

    fn healthy(request: &Seen) -> (u16, String, String) {
        let line = &request.line;
        if line.contains("/beginGetAccess?") {
            // Azure names two addresses; only one answers with the grant.
            let fields = format!(
                "azure-asyncoperation: {}\r\nlocation: {}\r\nx-ms-operation-identifier: x\r\n",
                poll().replace("&monitor=true", ""),
                poll()
            );
            (202, fields, String::new())
        } else if line.contains("/DiskOperations/") {
            (200, String::new(), format!(r#"{{"accessSAS":"{SAS}"}}"#))
        } else if line.contains("/endGetAccess?") {
            (202, String::new(), String::new())
        } else {
            (201, String::new(), String::new())
        }
    }

    #[test]
    fn an_upload_writes_the_pages_that_hold_something() {
        let file = vhd();
        let (out, seen) = transfer(&file, |request, _| healthy(request));
        assert_eq!(
            out.unwrap(),
            format!(
                "{{\"status\":200,\"body\":{{\"bytes\":{},\"written\":{}}}}}\n",
                file.len(),
                (4 << 20) + (1 << 20) + 512
            )
        );
        let lines: Vec<_> = seen
            .iter()
            .map(|s| s.line.split('?').next().unwrap())
            .collect();
        assert_eq!(lines.len(), 5, "{lines:?}");
        assert!(lines[0].starts_with("POST ") && lines[0].ends_with("/mx-1-upload/beginGetAccess"));
        assert!(lines[1].starts_with("GET ") && lines[1].ends_with(ID));
        assert_eq!(lines[2], "PUT /w2c3mj0k/abcd");
        assert_eq!(lines[3], "PUT /w2c3mj0k/abcd");
        assert!(lines[4].starts_with("POST ") && lines[4].ends_with("/mx-1-upload/endGetAccess"));
        for request in &seen {
            let storage = request.line.starts_with("PUT");
            assert_eq!(
                request.host,
                if storage {
                    HOST
                } else {
                    "management.azure.com"
                }
            );
            assert_eq!(request.head.contains(TOKEN), !storage);
            assert_eq!(request.head.contains("sig=xXaT6m%2BnPX%3D"), storage);
            assert_eq!(request.head.contains("authorization"), !storage);
        }
        assert!(seen[2].line.ends_with("&comp=page"));
        assert!(seen[2].head.contains("\r\nx-ms-page-write: update\r\n"));
        assert!(seen[2].head.contains("\r\nx-ms-range: bytes=0-4194303\r\n"));
        assert!(seen[2].body == file[..4 << 20]);
        assert!(seen[3].head.contains(&format!(
            "\r\nx-ms-range: bytes=8388608-{}\r\n",
            file.len() - 1
        )));
        assert!(seen[3].body == file[8 << 20..]);
    }

    #[test]
    fn a_failed_upload_ends_its_grant_and_says_nothing_of_it() {
        // One lost page is sent again.
        let (out, seen) = transfer(&vhd(), |request, n| match n {
            2 => (503, String::new(), "private".into()),
            _ => healthy(request),
        });
        assert!(out.is_ok());
        assert_eq!(seen.len(), 6);
        assert!(seen[2].body == seen[3].body);

        for (status, tries) in [(403, 1), (307, 1), (200, 1), (500, 3)] {
            let (out, seen) = transfer(&vhd(), |request, _| {
                if request.line.starts_with("PUT") {
                    (status, format!("Location: {SAS}\r\n"), SAS.into())
                } else {
                    healthy(request)
                }
            });
            assert_eq!(out, Err(TRANSFER), "{status}");
            assert_eq!(seen.len(), 2 + tries + 1, "{status}");
            assert!(seen.last().unwrap().line.contains("/endGetAccess?"));
        }

        // A grant left open is a failure even when every page arrived.
        let (out, _) = transfer(&vhd(), |request, _| {
            if request.line.contains("/endGetAccess?") {
                (401, String::new(), SAS.into())
            } else {
                healthy(request)
            }
        });
        assert_eq!(out, Err("HTTP 401"));
    }

    #[test]
    fn a_grant_that_names_another_place_moves_no_data() {
        let elsewhere = SAS.replace(HOST, "example.org");
        for (n, fields, text) in [
            (
                0,
                String::new(),
                format!(r#"{{"accessSAS":"{elsewhere}"}}"#),
            ),
            (0, String::new(), "{}".into()),
            (0, String::new(), SAS.into()),
        ] {
            let (out, seen) = transfer(&vhd(), |_, _| (200, fields.clone(), text.clone()));
            let why = out.unwrap_err();
            assert!(!why.contains("sig") && !why.contains("example.org"));
            assert_eq!(seen.len(), n + 1);
        }
        for location in ["https://example.org/x", "/relative", ""] {
            let (out, seen) = transfer(&vhd(), |_, _| {
                (202, format!("Location: {location}\r\n"), String::new())
            });
            assert_eq!(out, Err("Azure returned no usable operation address"));
            assert_eq!(seen.len(), 1);
        }
        let (out, seen) = transfer(&vhd(), |_, _| (403, String::new(), "private".into()));
        assert_eq!(out, Err("HTTP 403"));
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn only_a_fixed_vhd_is_sent() {
        let good = vhd();
        let mut raw = good.clone();
        let at = raw.len() - 512;
        raw[at] = b'x';
        for bad in [
            &raw[..],
            &good[..good.len() - 512],
            &good[512..],
            b"",
            b"conectix",
        ] {
            let (out, seen) = transfer(bad, |request, _| healthy(request));
            assert!(out.unwrap_err().contains("IMAGE.vhd"));
            assert!(seen.is_empty());
        }
    }

    #[test]
    fn a_code_is_exchanged_at_the_tenant_for_a_management_token() {
        let record = format!(
            r#"{{"tenant":"{ID}","client_id":"01234567-89ab-cdef-0123-456789abcdef","code":"0.A_b-c!","code_verifier":"abcdefghijklmnopqrstuvwxyz0123456789-._~123","port":2345}}"#
        );
        let mut form = [0; 16384];
        let parsed = read_input(record.as_bytes()).unwrap();
        let (url, body) = exchange_form(&parsed, &mut form).unwrap();
        assert_eq!(
            url.text(),
            format!("https://login.microsoftonline.com/{ID}/oauth2/v2.0/token")
        );
        assert_eq!(
            std::str::from_utf8(body).unwrap(),
            "client_id=01234567-89ab-cdef-0123-456789abcdef&grant_type=authorization_code&code=0.A_b-c%21&code_verifier=abcdefghijklmnopqrstuvwxyz0123456789-._%7E123&redirect_uri=http%3A%2F%2Flocalhost%3A2345&scope=https%3A%2F%2Fmanagement.azure.com%2F%2F.default"
        );
        let target = url.path_and_query().to_string();
        let answer = |status, reply: &str| {
            with_provider(
                "POST",
                &target,
                body,
                status,
                reply,
                |head| assert!(!head.contains("authorization")),
                |client, url, out| receipt(&fetch(client, &url, None, body)?, out),
            )
        };
        let reply = r#"{"token_type":"Bearer","scope":"x","expires_in":4567,"access_token":"user.token","refresh_token":"dropme"}"#;
        assert_eq!(
            answer(200, reply).unwrap(),
            "{\"access_token\":\"user.token\",\"expires_in\":4567}\n"
        );
        assert!(answer(400, reply).is_err());
        for (old, new) in [
            ("Bearer", "pop"),
            ("4567", "\"4567\""),
            ("4567", "-1"),
            ("user.token", "a b"),
            ("scope", "error"),
        ] {
            assert!(answer(200, &reply.replace(old, new)).is_err());
        }
        for (old, new) in [
            (ID, "common"),
            ("01234567-", "client-"),
            ("2345,", "80,"),
            ("2345", "2345,\"client_secret\":\"x\""),
            ("tenant", "authority"),
        ] {
            let bad = record.replacen(old, new, 1);
            if bad == record {
                continue;
            }
            let refused = read_input(bad.as_bytes())
                .and_then(|record| exchange_form(&record, &mut [0; 16384]).map(|_| ()));
            assert!(refused.is_err(), "{bad}");
        }
    }
}
