pub mod azure;
pub mod cloudflare;
pub mod gcp;

use crate::profile::{Deployment, Result};
use td_json::arena::Value;

pub struct Storage {
    pub collection: [u8; 512],
    pub url: [u8; 1024],
    pub body: [u8; 2048],
}

impl Storage {
    pub const EMPTY: Self = Self {
        collection: [0; 512],
        url: [0; 1024],
        body: [0; 2048],
    };
}

pub struct Resource<'a> {
    pub kind: &'static str,
    pub read: &'a str,
    pub create: &'a str,
    pub body: &'a str,
}

pub fn conflict(a: &Deployment<'_>, b: &Deployment<'_>) -> bool {
    match (a, b) {
        (Deployment::Forge(a), Deployment::Forge(b)) => {
            (a.dns.is_some() && b.dns.is_some() && a.review() == b.review()) || gcp::conflict(a, b)
        }
        (Deployment::Mail(a), Deployment::Mail(b)) => azure::conflict(a, b),
        _ => false,
    }
}

/// An unsigned 32-bit number of a monthly estimate's assumptions.
fn quantity(data: Value<'_>, key: &str) -> Result<u128> {
    data.get(key)
        .and_then(|n| n.as_number())
        .and_then(|n| n.parse::<u32>().ok())
        .map(u128::from)
        .ok_or("expected an unsigned 32-bit budget number")
}

/// The same for a rate or limit, which cannot be zero.
fn positive(data: Value<'_>, key: &str) -> Result<u128> {
    match quantity(data, key)? {
        0 => Err("expected positive budget rate or limit"),
        n => Ok(n),
    }
}
