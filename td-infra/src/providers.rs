pub mod cloudflare;
pub mod gcp;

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

pub fn conflict(a: &crate::profile::Profile<'_>, b: &crate::profile::Profile<'_>) -> bool {
    use crate::profile::Provider;
    if a.dns.is_some()
        && b.dns.is_some()
        && [a.public(), a.review()]
            .iter()
            .any(|n| [b.public(), b.review()].contains(n))
    {
        return true;
    }
    match (&a.provider, &b.provider) {
        (Provider::Gcp(_), Provider::Gcp(_)) => gcp::conflict(a, b),
    }
}
