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
