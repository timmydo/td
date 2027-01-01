//! Cloud metadata a server reads once its network is up (td-svc/DESIGN.md
//! §10, "Cloud metadata"): EC2's IMDSv2, Azure's IMDS or GCE's metadata
//! server, recognised by DMI, for the same hostname and Ed25519 keys a
//! NoCloud seed may offer, and Azure's ready report to its wireserver.

use std::net::SocketAddrV4;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::metadata::{self, Request};
use crate::{allocation, http, login_state, principals, ssh_render};

pub(crate) const DMI: &str = "/sys/class/dmi/id";
/// The link-local metadata address every cloud td recognises serves.
pub(crate) const IMDS: SocketAddrV4 =
    SocketAddrV4::new(std::net::Ipv4Addr::new(169, 254, 169, 254), 80);
/// Azure's host agent endpoint, which takes the guest's ready report.
pub(crate) const WIRESERVER: SocketAddrV4 =
    SocketAddrV4::new(std::net::Ipv4Addr::new(168, 63, 129, 16), 80);
/// The chassis asset tag every Azure VM's firmware carries.
const AZURE_ASSET_TAG: &str = "7783-7084-3265-9085-8269-3286-77";
/// The product name a GCE instance's firmware carries.
const GCE_PRODUCT: &str = "Google Compute Engine";
/// The comment that marks an `ssh-keys` entry as one that expires.
const GCE_EXPIRING: &str = "google-ssh";
const AZURE_API: &str = "api-version=2021-02-01&format=text";
/// How long one attempt has, and whether an absent answer (404) is one
/// the service gives while it settles.
#[derive(Clone, Copy)]
struct Patience {
    attempt: Duration,
    absent: bool,
}

const QUICK: Patience = Patience {
    attempt: TIMEOUT,
    absent: false,
};
/// A resource every VM has, which a settling IMDS may not serve yet.
const SETTLING: Patience = Patience {
    attempt: TIMEOUT,
    absent: true,
};
/// Azure's wireserver, which may be slow to answer and to have a goal state.
const AGENT: Patience = Patience {
    attempt: Duration::from_secs(15),
    absent: true,
};

/// The wireserver protocol version the ready report speaks.
const AZURE_AGENT: &[(&str, &str)] = &[
    ("x-ms-version", "2012-11-30"),
    ("x-ms-agent-name", "td-firstboot"),
];
const MAX_GOAL_FIELD: usize = 256;
/// One attempt at one request.
const TIMEOUT: Duration = Duration::from_secs(2);
/// Every request of a fetch, retried until then: long enough for the
/// network daemon to take a lease netup's DHCP gave up on.
pub(crate) const BUDGET: Duration = Duration::from_secs(150);
/// The least time Azure's ready report has, however late the fetch ended.
const REPORT_FLOOR: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(1);
/// The least time the requests after a service's first answer have, however
/// late it came.
const AFTER_FIRST: Duration = Duration::from_secs(30);
const MAX_TOKEN: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cloud {
    Ec2,
    Azure,
    Gce,
}

impl Cloud {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Cloud::Ec2 => "ec2",
            Cloud::Azure => "azure",
            Cloud::Gce => "gce",
        }
    }
}

/// The cloud the firmware's DMI names, read from `dmi`: EC2's Nitro
/// instances call their system vendor `Amazon EC2`, Azure's VMs carry its
/// chassis asset tag, and GCE's instances its product name; the vendor
/// `Google` alone is also a Chromebook's.
pub(crate) fn detect(dmi: &Path) -> Option<Cloud> {
    let field = |name: &str| {
        std::fs::read_to_string(dmi.join(name))
            .ok()
            .map(|text| text.trim().to_owned())
    };
    if field("sys_vendor").as_deref() == Some("Amazon EC2") {
        Some(Cloud::Ec2)
    } else if field("chassis_asset_tag").as_deref() == Some(AZURE_ASSET_TAG) {
        Some(Cloud::Azure)
    } else if field("product_name").as_deref() == Some(GCE_PRODUCT) {
        Some(Cloud::Gce)
    } else {
        None
    }
}

/// Where a machine takes its cloud metadata from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Cloud(Cloud),
    /// None, for the reason this console line gives.
    Nowhere(&'static str),
}

/// The metadata source of the machine under `root`, whose keys `owner`
/// holds: no cloud's once `nocloud` says a seed was found, or when `dmi`
/// names none. On GCE a forge takes none either: whoever may edit its
/// project's metadata is not thereby its administrator.
pub(crate) fn source(
    nocloud: &Path,
    dmi: &Path,
    root: &Path,
    owner: login_state::Owner,
) -> Result<Source, String> {
    if nocloud.exists() {
        return Ok(Source::Nowhere("TD-CLOUD-METADATA-SKIPPED nocloud\n"));
    }
    Ok(match detect(dmi) {
        None => Source::Nowhere("TD-CLOUD-METADATA-NONE\n"),
        Some(Cloud::Gce) if ssh_render::forge_enrolled(root, owner)? => {
            Source::Nowhere("TD-CLOUD-METADATA-SKIPPED forge\n")
        }
        Some(cloud) => Source::Cloud(cloud),
    })
}

/// What `cloud`'s metadata service at `address` asks for, by `deadline`.
pub(crate) fn fetch(
    admission: &allocation::Alloc,
    cloud: Cloud,
    address: SocketAddrV4,
    deadline: Instant,
) -> Result<Request, String> {
    match cloud {
        Cloud::Ec2 => ec2(address, deadline),
        Cloud::Azure => azure(address, deadline),
        Cloud::Gce => {
            let account = principals::primary_account::load().map_err(|error| {
                allocation::format_in(admission, format_args!("the primary account: {error}"))
                    .unwrap_or_default()
            })?;
            gce(admission, address, deadline, account.name(), unix_now())
        }
    }
}

/// The clock's Unix time; one set before 1970 cannot say an expiry is
/// still ahead, so it reads as past them all.
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_secs()).ok())
        .unwrap_or(i64::MAX)
}

/// One request, retried until `deadline` while the service cannot be
/// reached, fails (5xx), throttles (429) or is not yet available (410).
fn ask(
    address: SocketAddrV4,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    deadline: Instant,
) -> Result<http::Response, String> {
    send(address, method, path, headers, b"", QUICK, deadline)
}

/// `ask`, with a request body and `patience`.
fn send(
    address: SocketAddrV4,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    patience: Patience,
    deadline: Instant,
) -> Result<http::Response, String> {
    let mut last = format!("{method} {path}: no time left to ask");
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(last);
        }
        match http::request(
            address,
            method,
            path,
            headers,
            body,
            left.min(patience.attempt),
        ) {
            Ok(response)
                if matches!(response.status, 410 | 429)
                    || response.status >= 500
                    || (patience.absent && response.status == 404) =>
            {
                last = format!("{method} {path}: HTTP {}", response.status);
            }
            Ok(response) => return Ok(response),
            Err(error) => last = error,
        }
        std::thread::sleep(RETRY.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// The hostname a service gives, empty when it gives none.
fn offered_name(name: Option<String>) -> String {
    name.map(|name| name.trim().to_owned()).unwrap_or_default()
}

/// IMDSv2: a session token from a PUT, then token-bearing GETs; IMDSv1's
/// tokenless GETs are never made.
fn ec2(address: SocketAddrV4, deadline: Instant) -> Result<Request, String> {
    let token = ask(
        address,
        "PUT",
        "/latest/api/token",
        &[("X-aws-ec2-metadata-token-ttl-seconds", "300")],
        deadline,
    )?;
    let token = match token.text_or_absent("the IMDSv2 token")? {
        Some(token)
            if !token.is_empty()
                && token.len() <= MAX_TOKEN
                && token.bytes().all(|byte| byte.is_ascii_graphic()) =>
        {
            token
        }
        _ => return Err("IMDSv2 issued no usable token".into()),
    };
    let deadline = deadline.max(Instant::now() + AFTER_FIRST);
    let get = |path: &str| {
        ask(
            address,
            "GET",
            path,
            &[("X-aws-ec2-metadata-token", &token)],
            deadline,
        )?
        .text_or_absent(path)
    };
    let hostname = offered_name(get("/latest/meta-data/local-hostname")?);
    let mut offered = Vec::new();
    let mut skipped = Vec::new();
    let listing = get("/latest/meta-data/public-keys/")?.unwrap_or_default();
    let indices = key_indices(&listing);
    if indices.len() > metadata::MAX_KEYS {
        skipped.push(format!(
            "{} key pair(s) past the first {}",
            indices.len() - metadata::MAX_KEYS,
            metadata::MAX_KEYS
        ));
    }
    for index in indices.iter().take(metadata::MAX_KEYS) {
        if let Some(key) = get(&format!(
            "/latest/meta-data/public-keys/{index}/openssh-key"
        ))? {
            offered.extend(
                key.lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_owned),
            );
        }
    }
    Ok(metadata::admit(
        &[("EC2 local-hostname", hostname)],
        offered,
        skipped,
    ))
}

/// Azure's IMDS, which answers only a request that says `Metadata: true`:
/// the VM's computer name, which every VM has and is retried until served,
/// and then each public key by index until one is absent.
fn azure(address: SocketAddrV4, deadline: Instant) -> Result<Request, String> {
    let metadata = [("Metadata", "true")];
    let get = |path: &str, patience| {
        send(address, "GET", path, &metadata, b"", patience, deadline)?.text_or_absent(path)
    };
    let hostname = offered_name(get(
        &format!("/metadata/instance/compute/osProfile/computerName?{AZURE_API}"),
        SETTLING,
    )?);
    let mut offered = Vec::new();
    let mut skipped = Vec::new();
    for index in 0..=metadata::MAX_KEYS {
        let Some(key) = get(
            &format!("/metadata/instance/compute/publicKeys/{index}/keyData?{AZURE_API}"),
            QUICK,
        )?
        else {
            break;
        };
        if index == metadata::MAX_KEYS {
            skipped.push(format!(
                "public key(s) past the first {}",
                metadata::MAX_KEYS
            ));
            break;
        }
        offered.extend(
            key.lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned),
        );
    }
    Ok(metadata::admit(
        &[("Azure computerName", hostname)],
        offered,
        skipped,
    ))
}

/// GCE's metadata server, which answers only a request that says
/// `Metadata-Flavor: Google`: the instance's hostname, its own `ssh-keys`
/// and, unless it blocks them, its project's. Each line is `USER:KEY`, and
/// only `account`'s keys are taken: a project's name everyone who may enter
/// any of its machines. An entry expired at `now` is left out, and where OS
/// Login is on, as Google's guest agent does, every one is.
fn gce(
    admission: &allocation::Alloc,
    address: SocketAddrV4,
    deadline: Instant,
    account: &str,
    now: i64,
) -> Result<Request, String> {
    let ask_by = |path: &str, deadline| {
        ask(
            address,
            "GET",
            path,
            &[("Metadata-Flavor", "Google")],
            deadline,
        )?
        .text_or_absent(path)
    };
    let hostname = offered_name(ask_by("/computeMetadata/v1/instance/hostname", deadline)?);
    let deadline = deadline.max(Instant::now() + AFTER_FIRST);
    let get = |path: &str| ask_by(path, deadline);
    let keep = |list: &mut Vec<String>, text: std::fmt::Arguments<'_>| {
        allocation::format_in(admission, text)
            .ok()
            .and_then(|text| allocation::push_in(admission, list, text).ok())
            .ok_or_else(String::new)
    };
    let mut offered = Vec::new();
    let mut skipped = Vec::new();
    // The instance's own answer, unless blank, comes before its project's.
    let os_login = match get("/computeMetadata/v1/instance/attributes/enable-oslogin")? {
        Some(own) if !own.trim().is_empty() => Some(own),
        _ => get("/computeMetadata/v1/project/attributes/enable-oslogin")?,
    };
    if os_login.is_some_and(|value| !is_false(&value)) {
        keep(
            &mut skipped,
            format_args!("ssh-keys, as enable-oslogin is set"),
        )?;
    } else {
        let instance = get("/computeMetadata/v1/instance/attributes/ssh-keys")?;
        let blocked = get("/computeMetadata/v1/instance/attributes/block-project-ssh-keys")?
            .is_some_and(|value| !is_false(&value));
        let project = if blocked {
            None
        } else {
            get("/computeMetadata/v1/project/attributes/ssh-keys")?
        };
        let (mut others, mut expired) = (0, 0);
        for line in [&instance, &project]
            .into_iter()
            .flatten()
            .flat_map(|keys| keys.lines())
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            match line.split_once(':') {
                Some((user, key)) if user == account => {
                    if gce_expired(key, now) {
                        expired += 1;
                    } else {
                        keep(&mut offered, format_args!("{key}"))?;
                    }
                }
                _ => others += 1,
            }
        }
        if others > 0 {
            keep(
                &mut skipped,
                format_args!("{others} ssh-keys line(s) not for {account}"),
            )?;
        }
        if expired > 0 {
            keep(
                &mut skipped,
                format_args!("{expired} expired {GCE_EXPIRING} key(s)"),
            )?;
        }
    }
    Ok(metadata::admit(
        &[("GCE hostname", hostname)],
        offered,
        skipped,
    ))
}

/// Whether a metadata boolean says no. Anything else a set
/// `block-project-ssh-keys` or `enable-oslogin` holds counts as yes, so a
/// misspelled one admits nobody.
fn is_false(value: &str) -> bool {
    ["", "0", "f", "false", "n", "no"]
        .iter()
        .any(|no| value.trim().eq_ignore_ascii_case(no))
}

/// Whether `key` (`TYPE BLOB google-ssh {"expireOn": TIME, ...}`) has
/// expired by `now`. One so marked that gives no time td can read counts
/// as expired, as Google's guest agent refuses it.
fn gce_expired(key: &str, now: i64) -> bool {
    /// `text`'s first field, and what follows it.
    fn field(text: &str) -> (&str, &str) {
        let text = text.trim_start();
        text.split_once(char::is_whitespace).unwrap_or((text, ""))
    }
    let (_, blob) = field(key);
    let (_, comment) = field(blob);
    let (mark, expiry) = field(comment);
    mark == GCE_EXPIRING
        && td_json::parse(expiry.trim())
            .ok()
            .and_then(|expiry| td_civil::parse_rfc3339(expiry.get("expireOn")?.as_str()?))
            .is_none_or(|expiry| expiry <= now)
}

/// Tells Azure's wireserver at `address` the VM is ready, as its goal
/// state names it, so the platform ends provisioning, by `deadline` or at
/// least a minute from now; returns the goal state's incarnation. The
/// paths are Azure's own agent's.
pub(crate) fn report_ready(address: SocketAddrV4, deadline: Instant) -> Result<String, String> {
    let deadline = deadline.max(Instant::now() + REPORT_FLOOR);
    let goal = send(
        address,
        "GET",
        "/machine/?comp=goalstate",
        AZURE_AGENT,
        b"",
        AGENT,
        deadline,
    )?
    .text_or_absent("the goal state")?
    .ok_or("the wireserver has no goal state")?;
    let incarnation = goal_field(&goal, "Incarnation")?;
    let container = goal_field(&goal, "ContainerId")?;
    let instance = goal_field(&goal, "InstanceId")?;
    let mut headers = AZURE_AGENT.to_vec();
    headers.push(("Content-Type", "text/xml;charset=utf-8"));
    let response = send(
        address,
        "POST",
        "/machine?comp=health",
        &headers,
        health(incarnation, container, instance).as_bytes(),
        AGENT,
        deadline,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(format!("the ready report: HTTP {}", response.status));
    }
    Ok(incarnation.to_owned())
}

/// The text of the first `<name>` element in `goal`, which the report
/// echoes as it stands: it must be text without markup, control characters
/// or an `&` that does not begin an entity.
fn goal_field<'a>(goal: &'a str, name: &str) -> Result<&'a str, String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let (_, rest) = goal
        .split_once(&open)
        .ok_or_else(|| format!("the goal state has no {name}"))?;
    let (value, _) = rest
        .split_once(&close)
        .ok_or_else(|| format!("the goal state's {name} is not closed"))?;
    let value = value.trim();
    if value.is_empty()
        || value.len() > MAX_GOAL_FIELD
        || value
            .chars()
            .any(|c| c.is_control() || c == '<' || c == '>')
        || !entities_complete(value)
    {
        return Err(format!("the goal state's {name} is not plain text"));
    }
    Ok(value)
}

/// Whether each `&` in `text` begins one of XML's five named entities or a
/// character reference.
fn entities_complete(text: &str) -> bool {
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        let tail = rest.get(at + 1..).unwrap_or_default();
        let Some(end) = tail.find(';') else {
            return false;
        };
        let entity = tail.get(..end).unwrap_or_default();
        let reference = |digits: Option<&str>, hex: bool| {
            digits.is_some_and(|digits| {
                !digits.is_empty()
                    && digits.chars().all(|c| {
                        if hex {
                            c.is_ascii_hexdigit()
                        } else {
                            c.is_ascii_digit()
                        }
                    })
            })
        };
        if !(matches!(entity, "amp" | "lt" | "gt" | "quot" | "apos")
            || reference(entity.strip_prefix("#x"), true)
            || reference(entity.strip_prefix('#'), false))
        {
            return false;
        }
        rest = tail.get(end + 1..).unwrap_or_default();
    }
    true
}

/// The health report that says the one role instance is ready.
fn health(incarnation: &str, container: &str, instance: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <Health xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
         xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\">\n\
         <GoalStateIncarnation>{incarnation}</GoalStateIncarnation>\n\
         <Container>\n\
         <ContainerId>{container}</ContainerId>\n\
         <RoleInstanceList>\n\
         <Role>\n\
         <InstanceId>{instance}</InstanceId>\n\
         <Health>\n\
         <State>Ready</State>\n\
         </Health>\n\
         </Role>\n\
         </RoleInstanceList>\n\
         </Container>\n\
         </Health>\n"
    )
}

/// The indices of `public-keys/`'s `N=name` lines, in order.
fn key_indices(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| line.split_once('=').map(|(index, _)| index.trim()))
        .filter(|index| {
            !index.is_empty() && index.len() <= 4 && index.bytes().all(|b| b.is_ascii_digit())
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGmTjqOMdHoPzoqbE+wEE5Q4aNmEGC0tgJbQOkxqdgUi";

    #[test]
    fn each_cloud_is_its_dmi_field() {
        let dir = td_fs::TempDir::new("td-firstboot-dmi").unwrap();
        assert_eq!(detect(dir.path()), None);
        std::fs::write(dir.path().join("sys_vendor"), "Amazon EC2\n").unwrap();
        assert_eq!(detect(dir.path()), Some(Cloud::Ec2));
        std::fs::write(dir.path().join("sys_vendor"), "QEMU\n").unwrap();
        assert_eq!(detect(dir.path()), None);
        std::fs::write(
            dir.path().join("chassis_asset_tag"),
            format!("{AZURE_ASSET_TAG}\n"),
        )
        .unwrap();
        assert_eq!(detect(dir.path()), Some(Cloud::Azure));
        std::fs::write(dir.path().join("chassis_asset_tag"), "7783\n").unwrap();
        assert_eq!(detect(dir.path()), None);
        std::fs::write(dir.path().join("sys_vendor"), "Google\n").unwrap();
        std::fs::write(dir.path().join("product_name"), "Octopus\n").unwrap();
        assert_eq!(detect(dir.path()), None);
        std::fs::write(dir.path().join("product_name"), format!("{GCE_PRODUCT}\n")).unwrap();
        assert_eq!(detect(dir.path()), Some(Cloud::Gce));
    }

    /// One request's head and body, or nothing where the client hung up.
    fn heard(stream: &mut TcpStream) -> Option<(String, String)> {
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        let mut more = |request: &mut Vec<u8>| {
            let read = stream.read(&mut buffer).ok().filter(|read| *read > 0)?;
            request.extend_from_slice(&buffer[..read]);
            Some(())
        };
        let end = loop {
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            more(&mut request)?;
        };
        let head = String::from_utf8(request[..end].to_vec()).unwrap();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .map_or(0, |length| length.trim().parse().unwrap());
        while request.len() < end + length {
            more(&mut request)?;
        }
        let body = String::from_utf8(request[end..end + length].to_vec()).unwrap();
        Some((head, body))
    }

    /// Whether the client took the whole answer: one that hung up before,
    /// its attempt over on a busy machine, leaves an error on the socket.
    fn told(stream: &mut TcpStream, status: &str, reply: &str) -> bool {
        let answer = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        );
        stream.write_all(answer.as_bytes()).is_ok()
            && matches!(stream.read(&mut [0]), Ok(0))
            && matches!(stream.take_error(), Ok(None))
    }

    /// A loopback service that gives `responses` answers: the statuses in
    /// `first` one by one, then what `answer` says to the request head and
    /// body. As a real service, it goes on after a client that hung up, and
    /// that request is not among those it hands back.
    fn answering_after(
        first: &'static [&'static str],
        responses: usize,
        answer: impl Fn(&str, &str) -> (&'static str, String) + Send + 'static,
    ) -> (SocketAddrV4, std::thread::JoinHandle<Vec<(String, String)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!("an IPv4 listener has an IPv4 address");
        };
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while seen.len() < responses {
                let (mut stream, _) = listener.accept().unwrap();
                let Some((head, body)) = heard(&mut stream) else {
                    continue;
                };
                let (status, reply) = match first.get(seen.len()) {
                    Some(status) => (*status, String::new()),
                    None => answer(&head, &body),
                };
                if told(&mut stream, status, &reply) {
                    seen.push((head.lines().next().unwrap().to_owned(), body));
                }
            }
            seen
        });
        (address, server)
    }

    fn answering(
        responses: usize,
        answer: impl Fn(&str, &str) -> (&'static str, String) + Send + 'static,
    ) -> (SocketAddrV4, std::thread::JoinHandle<Vec<(String, String)>>) {
        answering_after(&[], responses, answer)
    }

    #[test]
    fn the_test_service_goes_on_after_a_client_that_hung_up() {
        let (hung_up, over) = std::sync::mpsc::channel();
        let (address, server) = answering(1, move |head, _| {
            if head.contains("/late ") {
                over.recv().unwrap();
            }
            ("200 OK", "here".into())
        });
        let ask = |path, millis| {
            let attempt = Duration::from_millis(millis);
            http::request(address, "GET", path, &[], b"", attempt)
        };
        drop(TcpStream::connect(address).unwrap());
        assert!(ask("/late", 50).is_err());
        hung_up.send(()).unwrap();
        assert_eq!(ask("/next", 60_000).unwrap().body, b"here");
        let seen = server.join().unwrap();
        assert_eq!(seen, [("GET /next HTTP/1.1".into(), String::new())]);
    }

    fn azure_imds(head: &str, _: &str) -> (&'static str, String) {
        if !head.contains("\r\nMetadata: true\r\n") {
            return ("400 Bad Request", String::new());
        }
        let path = head.split(' ').nth(1).unwrap();
        let api = "?api-version=2021-02-01&format=text";
        match path.strip_suffix(api).unwrap_or_default() {
            "/metadata/instance/compute/osProfile/computerName" => ("200 OK", "td-vm\n".to_owned()),
            "/metadata/instance/compute/publicKeys/0/keyData" => {
                ("200 OK", format!("{KEY} azure\r\n"))
            }
            "/metadata/instance/compute/publicKeys/1/keyData" => {
                ("200 OK", "ssh-rsa AAAAB3NzaC1yc2E= rsa".to_owned())
            }
            _ => ("404 Not Found", String::new()),
        }
    }

    #[test]
    fn a_settling_azure_imds_is_asked_again_for_the_computer_name() {
        let (address, server) = answering_after(&["410 Gone", "404 Not Found"], 6, azure_imds);
        let asked = azure(address, soon()).unwrap();
        assert_eq!(asked.hostname.unwrap().name(), "td-vm");
        assert_eq!(asked.keys, [format!("{KEY} azure")]);
        assert_eq!(server.join().unwrap().len(), 6);
    }

    #[test]
    fn azure_imds_gives_the_computer_name_and_each_key_until_one_is_absent() {
        let (address, server) = answering(4, azure_imds);
        let asked = azure(address, soon()).unwrap();
        assert_eq!(asked.hostname.unwrap().name(), "td-vm");
        assert_eq!(asked.keys, [format!("{KEY} azure")]);
        assert_eq!(asked.skipped, ["1 key(s) other than plain ssh-ed25519"]);
        let seen = server.join().unwrap();
        assert_eq!(
            seen.last().unwrap().0,
            "GET /metadata/instance/compute/publicKeys/2/keyData\
             ?api-version=2021-02-01&format=text HTTP/1.1"
        );
    }

    const OTHER: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
    /// 2026-01-01T00:00:00Z.
    const NOW: i64 = 1_767_225_600;

    /// A metadata server whose instance and project hold `attributes`, each
    /// a path below `/computeMetadata/v1/` and its value.
    fn gce_server(head: &str, attributes: &[(&str, String)]) -> (&'static str, String) {
        if !head.contains("\r\nMetadata-Flavor: Google\r\n") {
            return ("403 Forbidden", String::new());
        }
        let path = head.split(' ').nth(1).unwrap();
        let name = path.strip_prefix("/computeMetadata/v1/").unwrap();
        if name == "instance/hostname" {
            return ("200 OK", "td-vm.us-central1-a.c.example.internal".into());
        }
        attributes
            .iter()
            .find(|(at, _)| *at == name)
            .map_or(("404 Not Found", String::new()), |(_, value)| {
                ("200 OK", value.clone())
            })
    }

    const OS_LOGIN: &str = "instance/attributes/enable-oslogin";
    const PROJECT_OS_LOGIN: &str = "project/attributes/enable-oslogin";
    const BLOCK: &str = "instance/attributes/block-project-ssh-keys";

    /// Keys for both scopes, and one more attribute.
    fn gce_keys(head: &str, name: &'static str, value: &str) -> (&'static str, String) {
        gce_server(
            head,
            &[
                (
                    "instance/attributes/ssh-keys",
                    format!(
                        "ada:{KEY} ada@example: laptop\n\n\
                         ada:{OTHER} google-ssh {{\"userName\":\"ada@example.com\",\
                         \"expireOn\":\"2025-12-31T23:59:59+0000\"}}\r\n\
                         {KEY} nobody\n:{OTHER} unnamed\nroot:{OTHER} root\n\
                         Ada:{OTHER} case\nada :{OTHER} space\n\
                         ada:ssh-rsa AAAAB3NzaC1yc2E= rsa"
                    ),
                ),
                (
                    "project/attributes/ssh-keys",
                    format!("grace:{OTHER} grace\nada:{OTHER} project\nada:{KEY} again\n"),
                ),
                (name, value.to_owned()),
            ],
        )
    }

    type Answer = fn(&str, &str) -> (&'static str, String);

    #[test]
    fn gce_gives_the_hostname_and_the_accounts_instance_and_project_keys() {
        let admission = allocation::Alloc::UNLIMITED;
        for (requests, answer) in [
            (6, (|head, _| gce_keys(head, "", "")) as Answer),
            (6, |head, _| gce_keys(head, BLOCK, "FALSE\n")),
            (6, |head, _| gce_keys(head, PROJECT_OS_LOGIN, "false")),
            // The instance's answer stands, so the project's is not asked for.
            (5, |head, _| gce_keys(head, OS_LOGIN, "FALSE")),
        ] {
            let (address, server) = answering(requests, answer);
            let asked = gce(&admission, address, soon(), "ada", NOW).unwrap();
            assert_eq!(asked.hostname.unwrap().name(), "td-vm");
            assert_eq!(
                asked.keys,
                [
                    format!("{KEY} ada@example: laptop"),
                    format!("{OTHER} project")
                ]
            );
            assert_eq!(
                asked.skipped,
                [
                    "6 ssh-keys line(s) not for ada",
                    "1 expired google-ssh key(s)",
                    "1 key(s) other than plain ssh-ed25519"
                ]
            );
            assert_eq!(server.join().unwrap().len(), requests);
        }
    }

    #[test]
    fn a_gce_instance_that_blocks_project_keys_never_asks_for_them() {
        let admission = allocation::Alloc::UNLIMITED;
        for answer in [
            (|head, _| gce_keys(head, BLOCK, "TRUE")) as Answer,
            |head, _| gce_keys(head, BLOCK, "yes please"),
        ] {
            let (address, server) = answering(5, answer);
            let asked = gce(&admission, address, soon(), "ada", NOW).unwrap();
            assert_eq!(asked.keys, [format!("{KEY} ada@example: laptop")]);
            assert!(server
                .join()
                .unwrap()
                .iter()
                .all(|(line, _)| !line.contains("/project/attributes/ssh-keys")));
        }
    }

    #[test]
    fn os_login_on_gce_admits_no_metadata_key() {
        let admission = allocation::Alloc::UNLIMITED;
        for (requests, answer) in [
            (2, (|head, _| gce_keys(head, OS_LOGIN, "TRUE")) as Answer),
            (2, |head, _| gce_keys(head, OS_LOGIN, "treu")),
            (3, |head, _| gce_keys(head, PROJECT_OS_LOGIN, "true\n")),
            (3, |head, _| {
                if head.contains(OS_LOGIN) {
                    ("200 OK", " \n".into())
                } else {
                    gce_keys(head, PROJECT_OS_LOGIN, "TRUE")
                }
            }),
        ] {
            let (address, server) = answering(requests, answer);
            let asked = gce(&admission, address, soon(), "ada", NOW).unwrap();
            assert_eq!(asked.hostname.unwrap().name(), "td-vm");
            assert!(asked.keys.is_empty());
            assert_eq!(asked.skipped, ["ssh-keys, as enable-oslogin is set"]);
            assert_eq!(server.join().unwrap().len(), requests);
        }
    }

    /// The requests after the hostname are answered past the deadline it met.
    #[test]
    fn a_late_gce_hostname_leaves_time_for_the_keys() {
        let admission = allocation::Alloc::UNLIMITED;
        let mut wait = Duration::from_millis(250);
        loop {
            let deadline = Instant::now() + wait;
            let (address, server) = answering(6, move |head, _| {
                if head.contains(OS_LOGIN) {
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                }
                gce_keys(head, "", "")
            });
            match gce(&admission, address, deadline, "ada", NOW) {
                Ok(asked) => {
                    assert_eq!(asked.keys.len(), 2);
                    assert_eq!(server.join().unwrap().len(), 6);
                    return;
                }
                // This machine was too busy for a hostname by then.
                Err(error) if error.contains("/instance/hostname") => wait *= 2,
                Err(error) => panic!("{error}"),
            }
            // Past it the deadline would be the hostname's own.
            assert!(wait < AFTER_FIRST, "no hostname");
        }
    }

    #[test]
    fn gce_without_storage_for_a_key_or_a_reason_asks_for_nothing() {
        for allowance in 0.. {
            let (address, _server) = answering(6, |head, _| gce_keys(head, "", ""));
            let admission = allocation::Alloc::new(allowance);
            match gce(&admission, address, soon(), "ada", NOW) {
                Err(error) => assert_eq!(error, ""),
                Ok(asked) => {
                    assert!(allowance > 0);
                    assert_eq!((asked.keys.len(), asked.skipped.len()), (2, 3));
                    break;
                }
            }
        }
    }

    #[test]
    fn only_a_cloud_without_a_seed_or_a_forge_is_asked() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = td_fs::TempDir::new("td-firstboot-source").unwrap();
        let root = dir.path();
        let meta = std::fs::metadata(root).unwrap();
        let owner = login_state::Owner {
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let state = root.join("var/lib/td");
        std::fs::create_dir_all(&state).unwrap();
        for part in ["var", "var/lib", "var/lib/td"] {
            std::fs::set_permissions(root.join(part), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let at = || source(&root.join("nocloud"), root, root, owner);
        assert_eq!(at(), Ok(Source::Nowhere("TD-CLOUD-METADATA-NONE\n")));
        std::fs::write(root.join("product_name"), format!("{GCE_PRODUCT}\n")).unwrap();
        assert_eq!(at(), Ok(Source::Cloud(Cloud::Gce)));
        let forge = state.join("forge-key");
        std::fs::write(&forge, format!("{KEY}\n")).unwrap();
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            at(),
            Ok(Source::Nowhere("TD-CLOUD-METADATA-SKIPPED forge\n"))
        );
        // An enrollment another account could have written decides nothing.
        std::fs::set_permissions(&forge, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(at().is_err());
        std::fs::write(root.join("sys_vendor"), "Amazon EC2\n").unwrap();
        assert_eq!(at(), Ok(Source::Cloud(Cloud::Ec2)));
        std::fs::write(root.join("nocloud"), "/dev/sr0\n").unwrap();
        assert_eq!(
            at(),
            Ok(Source::Nowhere("TD-CLOUD-METADATA-SKIPPED nocloud\n"))
        );
    }

    #[test]
    fn a_gce_instance_without_keys_asks_for_none() {
        let admission = allocation::Alloc::UNLIMITED;
        let (address, _server) = answering(6, |head, _| {
            if head.contains("/hostname ") {
                ("200 OK", "td-vm".to_owned())
            } else {
                ("404 Not Found", String::new())
            }
        });
        let asked = gce(&admission, address, soon(), "ada", NOW).unwrap();
        assert_eq!(asked.hostname.unwrap().name(), "td-vm");
        assert!(asked.keys.is_empty() && asked.skipped.is_empty());
    }

    #[test]
    fn a_google_ssh_key_expires_when_it_says_or_cannot() {
        let entry = |comment: &str| gce_expired(&format!("{KEY} {comment}"), NOW);
        for kept in [
            "",
            "ada@example",
            "google-sshd {}",
            "ada google-ssh {}",
            "google-ssh {\"expireOn\":\"2026-01-01T00:00:01+0000\"}",
            "google-ssh  {\"userName\":\"a b\",\"expireOn\":\"2026-01-01T00:00:01Z\"} ",
            "google-ssh {\"expireOn\":\"2026-01-01T00:00:00-0100\"}",
        ] {
            assert!(!entry(kept), "{kept}");
        }
        for lapsed in [
            "google-ssh",
            "google-ssh {}",
            "google-ssh soon",
            "google-ssh {\"expireOn\":1767225601}",
            "google-ssh {\"expireOn\":\"next year\"}",
            "google-ssh {\"expireOn\":\"2026-01-01T00:00:00+0000\"}",
            "google-ssh\t{\"expireOn\":\"2020-01-01T00:00:00+0000\"}",
            " google-ssh {\"expireOn\":\"2020-01-01T00:00:00+0000\"}",
        ] {
            assert!(entry(lapsed), "{lapsed}");
        }
        // A clock that cannot be read admits no key that expires.
        assert!(gce_expired(
            &format!("{KEY} google-ssh {{\"expireOn\":\"9999-12-31T23:59:59Z\"}}"),
            i64::MAX
        ));
    }

    #[test]
    fn only_a_metadata_boolean_that_says_no_is_false() {
        for no in ["", " \n", "0", "f", "FALSE", "False\n", "n", "No"] {
            assert!(is_false(no), "{no}");
        }
        for yes in ["1", "TRUE", "true", "Y", "yes", "on", "flase"] {
            assert!(!is_false(yes), "{yes}");
        }
    }

    const GOAL: &str = "<?xml version=\"1.0\"?>\n<GoalState><Version>2012-11-30</Version>\
        <Incarnation>3</Incarnation><Machine><ExpectedState>Started</ExpectedState>\
        </Machine><Container><ContainerId>c0ffee-01</ContainerId><RoleInstanceList>\
        <RoleInstance><InstanceId>b4d-02._td-vm</InstanceId></RoleInstance>\
        </RoleInstanceList></Container></GoalState>";

    fn wireserver(head: &str, body: &str) -> (&'static str, String) {
        if !head.contains("\r\nx-ms-version: 2012-11-30\r\n") {
            return ("400 Bad Request", String::new());
        }
        match head.lines().next().unwrap() {
            "GET /machine/?comp=goalstate HTTP/1.1" => ("200 OK", GOAL.to_owned()),
            "POST /machine?comp=health HTTP/1.1"
                if head.contains("\r\nContent-Type: text/xml;charset=utf-8\r\n")
                    && body.contains("<GoalStateIncarnation>3</GoalStateIncarnation>")
                    && body.contains("<ContainerId>c0ffee-01</ContainerId>")
                    && body.contains("<InstanceId>b4d-02._td-vm</InstanceId>")
                    && body.contains("<State>Ready</State>") =>
            {
                ("200 OK", String::new())
            }
            _ => ("400 Bad Request", String::new()),
        }
    }

    #[test]
    fn the_ready_report_echoes_the_goal_state() {
        let (address, server) = answering(2, wireserver);
        assert_eq!(report_ready(address, Instant::now()).unwrap(), "3");
        let seen = server.join().unwrap();
        assert_eq!(seen[1].0, "POST /machine?comp=health HTTP/1.1");
    }

    #[test]
    fn a_goal_state_field_is_echoed_only_as_plain_text() {
        assert_eq!(goal_field(GOAL, "InstanceId").unwrap(), "b4d-02._td-vm");
        for (field, value) in [
            ("<I>a&amp;b</I>", "a&amp;b"),
            ("<I>vm&#96;1&#x7e;</I>", "vm&#96;1&#x7e;"),
            ("<I> 3 </I>", "3"),
        ] {
            assert_eq!(goal_field(field, "I").unwrap(), value);
        }
        for goal in [
            "<GoalState></GoalState>",
            "<I>3",
            "<I></I>",
            "<I>3<x/></I>",
            "<I>a&b</I>",
            "<I>a&bogus;</I>",
            "<I>a&#;</I>",
            "<I>a&#x;</I>",
            "<I>a&#12a;</I>",
            "<I>a\u{7}b</I>",
        ] {
            assert!(goal_field(goal, "I").is_err(), "{goal}");
        }
        assert!(goal_field(&format!("<I>{}</I>", "a".repeat(257)), "I").is_err());
    }

    #[test]
    fn key_pairs_are_listed_by_index() {
        assert_eq!(
            key_indices("0=my-key\n1=other\nbad\n=x\n12345=long\n2=last"),
            ["0", "1", "2"]
        );
        assert!(key_indices("").is_empty());
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    /// A loopback IMDSv2 that refuses any GET without its token.
    fn imdsv2(head: &str, _: &str) -> (&'static str, String) {
        let authorized = head.contains("\r\nX-aws-ec2-metadata-token: t0k\r\n");
        match head.lines().next().unwrap() {
            "PUT /latest/api/token HTTP/1.1"
                if head.contains("X-aws-ec2-metadata-token-ttl-seconds: ") =>
            {
                ("200 OK", "t0k".to_owned())
            }
            _ if !authorized => ("401 Unauthorized", String::new()),
            "GET /latest/meta-data/local-hostname HTTP/1.1" => {
                ("200 OK", "ip-10-0-0-5.ec2.internal".to_owned())
            }
            "GET /latest/meta-data/public-keys/ HTTP/1.1" => ("200 OK", "0=mine\n1=rsa".to_owned()),
            "GET /latest/meta-data/public-keys/0/openssh-key HTTP/1.1" => {
                ("200 OK", format!("{KEY} mine\n"))
            }
            "GET /latest/meta-data/public-keys/1/openssh-key HTTP/1.1" => {
                ("200 OK", "ssh-rsa AAAAB3NzaC1yc2E= rsa\n".to_owned())
            }
            _ => ("404 Not Found", String::new()),
        }
    }

    #[test]
    fn imdsv2_gives_the_hostname_and_every_key_pair() {
        let (address, server) = answering_after(&["503 Service Unavailable"], 6, imdsv2);
        let asked = ec2(address, soon()).unwrap();
        assert_eq!(asked.hostname.unwrap().name(), "ip-10-0-0-5");
        assert_eq!(asked.keys, [format!("{KEY} mine")]);
        assert_eq!(asked.skipped, ["1 key(s) other than plain ssh-ed25519"]);
        let seen = server.join().unwrap();
        // The unavailable first answer was retried.
        assert!(seen[..2]
            .iter()
            .all(|(line, _)| line == "PUT /latest/api/token HTTP/1.1"));
        assert_eq!(seen.len(), 6);
    }

    #[test]
    fn a_service_that_stays_unavailable_fails_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!("an IPv4 listener has an IPv4 address");
        };
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        // Left blocked in accept when the test ends.
        std::thread::spawn(move || {
            'clients: for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                // A client whose attempt is over hangs up, and asks again.
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => continue 'clients,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let answer = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
                if stream.write_all(answer).is_ok() {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        // One that hangs up before it asks holds up no other.
        drop(std::net::TcpStream::connect(address).unwrap());
        let mut wait = Duration::from_millis(2500);
        loop {
            asked.store(0, Ordering::SeqCst);
            let started = Instant::now();
            let error = ec2(address, started + wait).unwrap_err();
            // Less than AFTER_FIRST, which an unavailable service never gets.
            assert!(started.elapsed() < wait + AFTER_FIRST / 2);
            if error.contains("HTTP 503") && asked.load(Ordering::SeqCst) >= 2 {
                return;
            }
            // This machine was too busy for two answers by then.
            wait *= 2;
            assert!(wait < Duration::from_secs(120), "{error}");
        }
    }
}
