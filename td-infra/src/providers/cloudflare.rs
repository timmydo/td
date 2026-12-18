//! Cloudflare DNS-only A records for explicitly published origins.
use super::{Resource, Storage};
use crate::profile::{exact, field, Result};
use td_alloc::format_into;
use td_json::arena::Value;

pub const PREFIX: &str = "https://api.cloudflare.com/client/v4/zones/";
const SPACE: &str = "DNS request exceeds buffer";
const IO: &str = "invalid DNS reply";

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn attachment<'a>(id: &str, buf: &'a mut [u8]) -> Result<&'a str> {
    if !valid_id(id) || id.bytes().all(|b| b == b'0') {
        return Err("expected a real Cloudflare zone ID");
    }
    format_into(
        buf,
        format_args!(r#""dns":{{"provider":"cloudflare","zone":"{id}"}}"#),
    )
    .map_err(|_| SPACE)
}

pub struct Zone<'a>(&'a str);
impl<'a> Zone<'a> {
    pub fn parse(value: Value<'a>) -> Result<Self> {
        exact(value, 2)?;
        let id = field(value, "zone")?;
        if field(value, "provider")? != "cloudflare" || !valid_id(id) {
            return Err("invalid DNS provider or zone");
        }
        Ok(Self(id))
    }

    pub fn record<'b>(
        &self,
        kind: &'static str,
        id: &str,
        address: &str,
        project: &str,
        namespace: &str,
        buf: &'b mut Storage,
    ) -> Result<Resource<'b>> {
        let create = format_into(
            &mut buf.collection,
            format_args!("{PREFIX}{}/dns_records", self.0),
        )
        .map_err(|_| SPACE)?;
        let read = format_into(
            &mut buf.url,
            format_args!("{create}?name.exact={id}&per_page=5"),
        )
        .map_err(|_| SPACE)?;
        let body=format_into(&mut buf.body,format_args!(r#"{{"name":"{id}","type":"A","content":"{address}","ttl":300,"proxied":false,"comment":"td-infra {project}/{namespace}"}}"#)).map_err(|_|SPACE)?;
        Ok(Resource {
            kind,
            create,
            read,
            body,
        })
    }

    pub fn url<'b>(&self, buf: &'b mut [u8]) -> Result<&'b str> {
        format_into(buf, format_args!("{PREFIX}{}", self.0)).map_err(|_| SPACE)
    }
    pub fn verify(&self, domain: &str, reply: Value<'_>) -> Result<()> {
        let body = reply.get("body").ok_or(IO)?;
        let zone = body.get("result").ok_or(IO)?;
        if reply.get("status").and_then(|s| s.as_number()) != Some("200")
            || body.get("success").and_then(|s| s.as_bool()) != Some(true)
            || field(zone, "id")? != self.0
            || field(zone, "name")? != domain
            || field(zone, "status")? != "active"
        {
            return Err("wrong or inactive Cloudflare zone");
        }
        Ok(())
    }
}
pub fn observed(obj: Value<'_>) -> Result<Option<Value<'_>>> {
    if obj.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return Err("DNS lookup failed");
    }
    let mut records = obj.get("result").and_then(|v| v.as_array()).ok_or(IO)?;
    let total = obj
        .get("result_info")
        .and_then(|v| v.get("total_count"))
        .and_then(|v| v.as_number());
    match (total, records.len()) {
        (Some("0"), 0) => Ok(None),
        (Some("1"), 1) => Ok(records.next()),
        _ => Err("ambiguous or incomplete DNS records"),
    }
}
