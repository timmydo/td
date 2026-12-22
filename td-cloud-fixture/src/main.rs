//! An integration-only HTTP peer for the server image's td-firstboot.
#![deny(unsafe_code)]
mod address;
use std::{
    fs,
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    process::ExitCode,
    time::{Duration, Instant},
};

const IMDS: Ipv4Addr = Ipv4Addr::new(169, 254, 169, 254);
const WIRE: Ipv4Addr = Ipv4Addr::new(168, 63, 129, 16);
const TOKEN: &str = "td-oracle-imds-token";
const GOAL: &str = concat!(
    "<GoalState><Incarnation>3</Incarnation><Container><ContainerId>c0ffee00-td01-4e2a-9f00-000000000001</ContainerId>",
    "<RoleInstanceList><RoleInstance><InstanceId>b4d00000-td02-4e2a-9f00-000000000002._td-azure-host</InstanceId></RoleInstance></RoleInstanceList></Container></GoalState>"
);

#[derive(Clone, Copy)]
enum Reply {
    Text(&'static str),
    Key,
    Lines(&'static [Line]),
    Absent,
    Ready,
}

/// One of GCE's `ssh-keys` lines.
enum Line {
    /// The server's account and the key it must admit.
    Admitted,
    /// The server's account and a key that has expired.
    Expired,
    /// Another user's key.
    Other(&'static str),
}

struct Exchange {
    request: &'static str,
    header: (&'static str, &'static str),
    reply: Reply,
}
const fn ec2(request: &'static str, reply: Reply) -> Exchange {
    Exchange {
        request,
        header: ("X-aws-ec2-metadata-token", TOKEN),
        reply,
    }
}
const EC2: &[Exchange] = &[
    Exchange {
        request: "PUT /latest/api/token HTTP/1.1",
        header: ("X-aws-ec2-metadata-token-ttl-seconds", "300"),
        reply: Reply::Text(TOKEN),
    },
    ec2(
        "GET /latest/meta-data/local-hostname HTTP/1.1",
        Reply::Text("td-ec2-host.ec2.internal"),
    ),
    ec2(
        "GET /latest/meta-data/public-keys/ HTTP/1.1",
        Reply::Text("0=td-oracle"),
    ),
    ec2(
        "GET /latest/meta-data/public-keys/0/openssh-key HTTP/1.1",
        Reply::Key,
    ),
];
const fn azure(request: &'static str, reply: Reply) -> Exchange {
    Exchange {
        request,
        header: ("Metadata", "true"),
        reply,
    }
}
const AZURE: &[Exchange] = &[
    azure(
        "GET /metadata/instance/compute/osProfile/computerName?api-version=2021-02-01&format=text HTTP/1.1",
        Reply::Text("td-azure-host"),
    ),
    azure(
        "GET /metadata/instance/compute/publicKeys/0/keyData?api-version=2021-02-01&format=text HTTP/1.1",
        Reply::Key,
    ),
    azure(
        "GET /metadata/instance/compute/publicKeys/1/keyData?api-version=2021-02-01&format=text HTTP/1.1",
        Reply::Absent,
    ),
    Exchange {
        request: "GET /machine/?comp=goalstate HTTP/1.1",
        header: ("x-ms-version", "2012-11-30"),
        reply: Reply::Text(GOAL),
    },
    Exchange {
        request: "POST /machine?comp=health HTTP/1.1",
        header: ("x-ms-version", "2012-11-30"),
        reply: Reply::Ready,
    },
];

const fn gce(request: &'static str, reply: Reply) -> Exchange {
    Exchange {
        request,
        header: ("Metadata-Flavor", "Google"),
        reply,
    }
}
/// A key the server must admit under none of its lines.
const REFUSED: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
const EXPIRY: &str =
    "google-ssh {\"userName\":\"a@example.invalid\",\"expireOn\":\"2020-01-01T00:00:00+0000\"}";
const GCE: &[Exchange] = &[
    gce(
        "GET /computeMetadata/v1/instance/hostname HTTP/1.1",
        Reply::Text("td-gce-host.us-central1-a.c.td-oracle.internal"),
    ),
    gce(
        "GET /computeMetadata/v1/instance/attributes/enable-oslogin HTTP/1.1",
        Reply::Absent,
    ),
    gce(
        "GET /computeMetadata/v1/project/attributes/enable-oslogin HTTP/1.1",
        Reply::Text("FALSE"),
    ),
    gce(
        "GET /computeMetadata/v1/instance/attributes/ssh-keys HTTP/1.1",
        Reply::Lines(&[Line::Other("root"), Line::Expired]),
    ),
    gce(
        "GET /computeMetadata/v1/instance/attributes/block-project-ssh-keys HTTP/1.1",
        Reply::Absent,
    ),
    gce(
        "GET /computeMetadata/v1/project/attributes/ssh-keys HTTP/1.1",
        Reply::Lines(&[Line::Other("stranger"), Line::Admitted]),
    ),
];

fn invalid(s: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}
fn header<'a>(head: &'a str, name: &str) -> io::Result<Option<&'a str>> {
    let mut values = head
        .split("\r\n")
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.eq_ignore_ascii_case(name));
    let value = values.next().map(|(_, v)| v.trim());
    if values.next().is_some() {
        return Err(invalid("duplicate header"));
    }
    Ok(value)
}
fn request<'a>(stream: &mut TcpStream, buf: &'a mut [u8]) -> io::Result<(&'a str, &'a str)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut used = 0;
    loop {
        let bytes = buf.get(..used).ok_or_else(|| invalid("request size"))?;
        if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(bytes.get(..split).ok_or_else(|| invalid("head"))?)
                .map_err(|_| invalid("head encoding"))?;
            if header(head, "Transfer-Encoding")?.is_some() {
                return Err(invalid("unsupported transfer coding"));
            }
            let length = header(head, "Content-Length")?
                .unwrap_or("0")
                .parse::<usize>()
                .map_err(|_| invalid("content length"))?;
            if length > buf.len() - split - 4 {
                return Err(invalid("body exceeds fixture limit"));
            }
            if used >= split + 4 + length {
                if used != split + 4 + length {
                    return Err(invalid("trailing request bytes"));
                }
                let (head, body) = buf
                    .get(..used)
                    .and_then(|b| b.split_at_checked(split))
                    .ok_or_else(|| invalid("request size"))?;
                return Ok((
                    std::str::from_utf8(head).map_err(|_| invalid("head encoding"))?,
                    std::str::from_utf8(body.get(4..).ok_or_else(|| invalid("body"))?)
                        .map_err(|_| invalid("body encoding"))?,
                ));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(invalid("request deadline"));
        }
        stream.set_read_timeout(Some(remaining))?;
        let tail = buf
            .get_mut(used..)
            .filter(|b| !b.is_empty())
            .ok_or_else(|| invalid("request exceeds fixture limit"))?;
        let n = stream.read(tail)?;
        if n == 0 {
            return Err(invalid("incomplete request"));
        }
        used += n;
    }
}
fn matches(
    exchange: &Exchange,
    local: std::net::IpAddr,
    head: &str,
    body: &str,
) -> io::Result<bool> {
    let wire = exchange.header.0 == "x-ms-version";
    Ok(head.split("\r\n").next() == Some(exchange.request)
        && local == if wire { WIRE } else { IMDS }
        && header(head, "Host")?
            == Some(if wire {
                "168.63.129.16"
            } else {
                "169.254.169.254"
            })
        && header(head, exchange.header.0)? == Some(exchange.header.1)
        && if matches!(exchange.reply, Reply::Ready) {
            header(head, "Content-Type")? == Some("text/xml;charset=utf-8")
                && [
                    "<GoalStateIncarnation>3</GoalStateIncarnation>",
                    "<ContainerId>c0ffee00-td01-4e2a-9f00-000000000001</ContainerId>",
                    "<InstanceId>b4d00000-td02-4e2a-9f00-000000000002._td-azure-host</InstanceId>",
                    "<State>Ready</State>",
                ]
                .iter()
                .all(|s| body.contains(s))
        } else {
            body.is_empty()
        })
}
struct Sequence {
    remaining: &'static [Exchange],
    previous: Option<&'static Exchange>,
}

impl Sequence {
    fn accept(
        &mut self,
        address: std::net::IpAddr,
        head: &str,
        body: &str,
    ) -> io::Result<&'static Exchange> {
        if let Some((next, rest)) = self.remaining.split_first() {
            if matches(next, address, head, body)? {
                self.remaining = rest;
                self.previous = Some(next);
                return Ok(next);
            }
        }
        if let Some(last) = self.previous {
            if matches(last, address, head, body)? {
                return Ok(last);
            }
        }
        Err(invalid("unexpected metadata request or order"))
    }
}

/// `lines` as the attribute holds them, written into `buf`.
fn ssh_keys<'a>(
    buf: &'a mut [u8],
    lines: &[Line],
    key: &str,
    account: &str,
) -> io::Result<&'a str> {
    let (key, account) = (key.trim_end(), account.trim_end());
    let mut out = io::Cursor::new(&mut *buf);
    for line in lines {
        match line {
            Line::Admitted => writeln!(out, "{account}:{key}")?,
            Line::Expired => writeln!(out, "{account}:{REFUSED} {EXPIRY}")?,
            Line::Other(user) => writeln!(out, "{user}:{REFUSED} {user}")?,
        }
    }
    let used = usize::try_from(out.position()).map_err(|_| invalid("ssh-keys size"))?;
    buf.get(..used)
        .and_then(|text| std::str::from_utf8(text).ok())
        .ok_or_else(|| invalid("ssh-keys text"))
}

fn run() -> io::Result<()> {
    let profile = std::env::args().nth(1);
    let exchanges = match profile.as_deref() {
        Some("azure") => AZURE,
        Some("ec2") => EC2,
        Some("gce") => GCE,
        _ => return Err(invalid("expected azure, ec2 or gce")),
    };
    address::configure(profile.as_deref() == Some("azure"))?;
    let key = fs::read_to_string("/root/metadata.pub")?;
    let account = fs::read_to_string("/root/account")?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 80))?;
    println!("TD-CLOUD-PEER-LISTENING");
    let mut buf = [0; 8192];
    let mut sequence = Sequence {
        remaining: exchanges,
        previous: None,
    };
    let mut announced = false;
    loop {
        let (mut stream, _) = listener.accept()?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let (head, body) = request(&mut stream, &mut buf)?;
        let exchange = sequence.accept(stream.local_addr()?.ip(), head, body)?;
        let mut named = [0; 1024];
        let (status, reply) = match exchange.reply {
            Reply::Key => ("200 OK", key.trim_end()),
            Reply::Lines(lines) => ("200 OK", ssh_keys(&mut named, lines, &key, &account)?),
            Reply::Absent => ("404 Not Found", ""),
            Reply::Text(text) => ("200 OK", text),
            Reply::Ready => ("200 OK", ""),
        };
        if let Err(error) = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        ) {
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) {
                continue;
            }
            return Err(error);
        }
        if sequence.remaining.is_empty() && !announced {
            println!("TD-CLOUD-PEER-EXCHANGES-OK");
            announced = true;
        }
    }
}
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            println!("TD-CLOUD-PEER-FAILED");
            eprintln!("td-cloud-fixture: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]
    use super::*;

    fn head(exchange: &Exchange, addr: Ipv4Addr) -> String {
        let (name, value) = exchange.header;
        format!("{}\r\nHost: {addr}\r\n{name}: {value}", exchange.request)
    }

    #[test]
    fn metadata_requires_the_destination_and_provider_authorization() -> io::Result<()> {
        for exchange in EC2.iter().chain(GCE).chain(AZURE.iter().take(3)) {
            let valid = head(exchange, IMDS);
            assert!(matches(exchange, IMDS.into(), &valid, "")?);
            assert!(!matches(exchange, WIRE.into(), &valid, "")?);
            assert!(!matches(exchange, IMDS.into(), &head(exchange, WIRE), "")?);
            let missing = valid.rsplit_once("\r\n").unwrap_or_default().0;
            assert!(!matches(exchange, IMDS.into(), missing, "")?);
            assert!(matches(
                exchange,
                IMDS.into(),
                &format!("{valid}\r\nHost: {IMDS}"),
                ""
            )
            .is_err());
        }
        assert!(!matches(&EC2[0], IMDS.into(), &head(&EC2[1], IMDS), "")?);
        Ok(())
    }

    #[test]
    fn gce_offers_one_key_to_admit_among_those_to_refuse() -> io::Result<()> {
        let mut buf = [0; 1024];
        let mut offered = |exchange: &Exchange| match exchange.reply {
            Reply::Lines(lines) => ssh_keys(&mut buf, lines, "KEY\n", "ada\n").map(str::to_owned),
            _ => Err(invalid("not ssh-keys")),
        };
        assert_eq!(
            offered(&GCE[3])?,
            format!("root:{REFUSED} root\nada:{REFUSED} {EXPIRY}\n")
        );
        assert_eq!(
            offered(&GCE[5])?,
            format!("stranger:{REFUSED} stranger\nada:KEY\n")
        );
        Ok(())
    }

    #[test]
    fn the_completed_sequence_only_accepts_retries_of_the_last_request() -> io::Result<()> {
        let mut sequence = Sequence {
            remaining: EC2,
            previous: None,
        };
        assert!(sequence
            .accept(IMDS.into(), &head(&EC2[1], IMDS), "")
            .is_err());
        for exchange in EC2 {
            for _ in 0..2 {
                sequence.accept(IMDS.into(), &head(exchange, IMDS), "")?;
            }
        }
        assert!(sequence.remaining.is_empty());
        assert!(sequence
            .accept(IMDS.into(), &head(&EC2[0], IMDS), "")
            .is_err());
        Ok(())
    }

    #[test]
    fn azure_ready_echoes_the_goal_state_at_the_wireserver() -> io::Result<()> {
        let ready = &AZURE[4];
        let request = format!(
            "{}\r\nContent-Type: text/xml;charset=utf-8",
            head(ready, WIRE)
        );
        let body = "<Health><GoalStateIncarnation>3</GoalStateIncarnation><ContainerId>c0ffee00-td01-4e2a-9f00-000000000001</ContainerId><InstanceId>b4d00000-td02-4e2a-9f00-000000000002._td-azure-host</InstanceId><State>Ready</State></Health>";
        assert!(matches(ready, WIRE.into(), &request, body)?);
        for field in ["Ready", "3</GoalStateIncarnation>", "c0ffee00", "b4d00000"] {
            assert!(!matches(
                ready,
                WIRE.into(),
                &request,
                &body.replace(field, "wrong")
            )?);
        }
        assert!(!matches(ready, IMDS.into(), &request, body)?);
        Ok(())
    }
}
