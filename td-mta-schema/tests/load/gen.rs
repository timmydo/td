//! The production-shaped store, deterministic from a seed: what each
//! message is (size, mailbox, thread, keywords, time) and the bytes of
//! every blob the statements are given, regenerated on demand so that
//! neither the harness nor the model holds them.

/// splitmix64: small, seedable, and good enough for shapes and bytes.
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n`; 0 when `n` is 0.
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }

    /// Log-uniform in `[lo, hi)`.
    pub fn log_uniform(&mut self, lo: u64, hi: u64) -> u64 {
        let (a, b) = ((lo.max(1)) as f64, (hi.max(lo + 1)) as f64);
        (a * (b / a).powf(self.unit())) as u64
    }
}

/// A seed for item `n` of stream `tag`: independent of every other.
pub fn derive(seed: u64, tag: u64, n: u64) -> u64 {
    let mut r = Rng::new(seed ^ tag.wrapping_mul(0xa076_1d64_78bd_642f));
    r.0 ^= n.wrapping_mul(0xe703_7ed1_a0b4_28db);
    r.next()
}

pub const KIB: u64 = 1 << 10;
pub const MIB: u64 = 1 << 20;
/// td-mta's message ceiling (`postgres_mail.sql`), which no draw passes.
pub const MESSAGE_MAX: u64 = 32 * MIB;

/// A message size: mostly 4 to 100 KiB, a tenth to 1 MiB, one in a
/// hundred to 4 MiB and one in two thousand to 32 MiB, each band
/// log-uniform (a mean near 100 KiB), clamped to `cap`, itself at
/// least 1 KiB.
pub fn message_size(r: &mut Rng, cap: u64) -> u64 {
    let u = r.unit();
    let n = if u < 0.88 {
        r.log_uniform(4 * KIB, 100 * KIB)
    } else if u < 0.99 {
        r.log_uniform(100 * KIB, MIB)
    } else if u < 0.9995 {
        r.log_uniform(MIB, 4 * MIB)
    } else {
        r.log_uniform(4 * MIB, MESSAGE_MAX)
    };
    n.clamp(1024, cap.clamp(1024, MESSAGE_MAX))
}

/// The account's mailboxes: the Inbox, which holds most mail, then a
/// handful of others, with each one's share of deliveries in
/// thousandths.
pub const MAILBOXES: &[(&str, Option<&str>, u32)] = &[
    ("Inbox", Some("inbox"), 820),
    ("Archive", Some("archive"), 60),
    ("Lists", None, 50),
    ("Sent", Some("sent"), 30),
    ("Receipts", None, 20),
    ("Travel", None, 10),
    ("Drafts", Some("drafts"), 10),
];

/// Ids: a tag byte, then the number big endian.
pub fn id(tag: u8, n: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0] = tag;
    out[8..].copy_from_slice(&n.to_be_bytes());
    out
}

pub const ACCOUNT: [u8; 16] = [0xac; 16];
pub const DEVICE: [u8; 16] = [0xde; 16];
pub const VERSION: [u8; 16] = [0xc0; 16];
pub fn mailbox(i: usize) -> [u8; 16] {
    id(0x4d, i as u64)
}
pub fn email(n: u64) -> [u8; 16] {
    id(0xe0, n)
}
pub fn blob(n: u64) -> [u8; 16] {
    id(0xb0, n)
}
pub fn thread(n: u64) -> [u8; 16] {
    id(0x70, n)
}

/// Words a search term is planted among: one in a hundred candidate
/// texts holds `RARE`, one in ten `COMMON`, none `ABSENT`.
pub const RARE: &str = "guix";
pub const COMMON: &str = "zebra";
pub const ABSENT: &str = "qqzx";

/// Everything the generator decides about message `n`.
#[derive(Clone, Debug)]
pub struct Message {
    pub n: u64,
    pub size: u64,
    pub mailbox: usize,
    /// A second mailbox it is filed into as well.
    pub also: Option<usize>,
    /// The thread, and whether this message starts it.
    pub thread: u64,
    pub new_thread: bool,
    /// The message whose Message-ID this one's In-Reply-To names.
    pub reply_to: Option<u64>,
    pub received_ms: i64,
    pub seen: bool,
    pub flagged: bool,
    pub answered: bool,
    pub recipients: u32,
}

/// The plan for a store of `count` messages, drawn in order, so that a
/// message's thread is an earlier message's.
pub struct Plan {
    pub cap: u64,
    pub count: u64,
    pub start_ms: i64,
    pub gap_ms: i64,
    rng: Rng,
    /// A pool of 200 recent messages and their threads, for replies:
    /// each message takes a random slot once it is full.
    recent: Vec<(u64, u64)>,
    next_thread: u64,
    /// The last message's receipt time, which a burst shares.
    last_ms: i64,
}

impl Plan {
    /// `count` messages ending at `end_ms`, about 45 minutes apart.
    pub fn new(seed: u64, count: u64, cap: u64, end_ms: i64) -> Self {
        let gap_ms = 45 * 60_000;
        Plan {
            cap,
            count,
            start_ms: end_ms - gap_ms * count as i64,
            gap_ms,
            rng: Rng::new(derive(seed, 1, 0)),
            recent: Vec::new(),
            next_thread: 0,
            last_ms: i64::MIN,
        }
    }

    /// Message `n`, which must be drawn in order from 0.
    pub fn draw(&mut self, n: u64) -> Message {
        let r = &mut self.rng;
        let size = message_size(r, self.cap);
        let pick = r.below(1000) as u32;
        let mut acc = 0;
        let mut mailbox = 0;
        for (i, (_, _, share)) in MAILBOXES.iter().enumerate() {
            acc += share;
            if pick < acc {
                mailbox = i;
                break;
            }
        }
        let also = if r.chance(0.04) {
            let other = 1 + r.below(MAILBOXES.len() as u64 - 1) as usize;
            (other != mailbox).then_some(other)
        } else {
            None
        };
        let (thread, new_thread, reply_to) = match self.recent.len() {
            k if k > 0 && r.chance(0.45) => {
                let (m, t) = self.recent[r.below(k as u64) as usize];
                (t, false, Some(m))
            }
            _ => {
                self.next_thread += 1;
                (self.next_thread, true, None)
            }
        };
        if self.recent.len() < 200 {
            self.recent.push((n, thread));
        } else {
            let i = r.below(200) as usize;
            self.recent[i] = (n, thread);
        }
        // Older mail is read; the last few hundred messages less so.
        let age = self.count.saturating_sub(n);
        let seen = if age > 300 {
            r.chance(0.97)
        } else {
            r.chance(0.6)
        };
        // A third arrive in the same millisecond as the message before,
        // as a list's burst does: Email/query pages through the ties.
        let jitter = r.below(self.gap_ms as u64) as i64;
        let received_ms = if n > 0 && r.chance(0.3) {
            self.last_ms
        } else {
            self.start_ms + self.gap_ms * n as i64 + jitter
        };
        self.last_ms = received_ms;
        Message {
            n,
            size,
            mailbox,
            also,
            thread,
            new_thread,
            reply_to,
            received_ms,
            seen,
            flagged: r.chance(0.03),
            answered: r.chance(0.1),
            recipients: 1 + r.below(3) as u32,
        }
    }
}

/// Every blob the harness uploads, as the recipe that makes its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    /// A message of `len` bytes: headers, a text part and, past 16 KiB,
    /// a base64 attachment.
    Message { seed: u64, n: u64, len: u64 },
    /// A MIME part table.
    Parts { seed: u64, n: u64 },
    /// A search row's fields.
    Fields { seed: u64, n: u64 },
    /// A search row's candidate text: words, a planted term perhaps.
    Text { seed: u64, n: u64, len: u64 },
    /// The configuration version.
    Config,
}

/// Distinct pseudo-words for text: a fixed vocabulary of syllables.
const SYLLABLES: &[&str] = &[
    "ka", "ri", "to", "ne", "mu", "sa", "lo", "vi", "de", "po", "an", "el", "or", "un", "ix", "ba",
    "fe", "gu", "ho", "ja", "qu", "we", "yo", "zu", "ce", "di", "fo", "ga", "hi", "ku", "la", "me",
    "ni", "op", "pe", "ru", "si", "ta", "ub", "va",
];

fn word(r: &mut Rng, out: &mut Vec<u8>) {
    let parts = 1 + r.below(3);
    for _ in 0..parts {
        out.extend_from_slice(SYLLABLES[r.below(SYLLABLES.len() as u64) as usize].as_bytes());
    }
}

/// Words to `len` bytes, `term` planted once in them.
fn words(r: &mut Rng, len: usize, term: Option<&str>, out: &mut Vec<u8>) {
    let start = out.len();
    let at = r.below(len.max(1) as u64 / 2) as usize;
    let mut planted = term.is_none();
    while out.len() - start < len {
        if !planted && out.len() - start >= at {
            out.extend_from_slice(term.unwrap_or("").as_bytes());
            planted = true;
        } else {
            word(r, out);
        }
        out.push(if r.chance(0.08) { b'\n' } else { b' ' });
    }
    out.truncate(start + len);
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The candidate text's planted term for message `n`.
pub fn term(seed: u64, n: u64) -> Option<&'static str> {
    match derive(seed, 7, n) % 100 {
        0 => Some(RARE),
        1..=10 => Some(COMMON),
        _ => None,
    }
}

/// The candidate text's length: the message's text, at most 32 KiB.
pub fn text_len(len: u64) -> u64 {
    (len / 3).clamp(256, 32 * KIB)
}

impl Body {
    /// The bytes, into `out` (cleared first).
    pub fn bytes(&self, out: &mut Vec<u8>) {
        self.prefix(usize::MAX, out);
    }

    /// The first `limit` bytes, into `out` (cleared first): a message's
    /// are made only that far.
    pub fn prefix(&self, limit: usize, out: &mut Vec<u8>) {
        out.clear();
        match *self {
            Body::Message { seed, n, len } => {
                let mut r = Rng::new(derive(seed, 2, n));
                let full = len as usize;
                let len = full.min(limit);
                let head = format!(
                    "Return-Path: <sender{n}@example.org>\r\nFrom: Sender <sender{n}@example.org>\r\n\
                     To: me@example.net\r\nSubject: message {n}\r\nMessage-ID: <{n}.{seed}@gen>\r\n\
                     MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b{n}\r\n\r\n--b{n}\r\n\
                     Content-Type: text/plain; charset=utf-8\r\n\r\n"
                );
                out.extend_from_slice(head.as_bytes());
                // The layout is the whole message's, whatever the limit.
                let text = (full.saturating_sub(out.len())).min(16 << 10);
                words(&mut r, text, None, out);
                if out.len() < full {
                    out.extend_from_slice(
                        format!("\r\n--b{n}\r\nContent-Transfer-Encoding: base64\r\n\r\n")
                            .as_bytes(),
                    );
                    while out.len() < len {
                        let mut x = r.next();
                        for _ in 0..10 {
                            out.push(B64[(x & 63) as usize]);
                            x >>= 6;
                        }
                        if out.len() % 78 >= 76 {
                            out.extend_from_slice(b"\r\n");
                        }
                    }
                }
                out.truncate(len);
            }
            Body::Parts { seed, n } => {
                let mut r = Rng::new(derive(seed, 3, n));
                let len = 96 + r.below(416) as usize;
                for _ in 0..len {
                    out.push(r.next() as u8);
                }
            }
            Body::Fields { seed, n } => {
                let mut r = Rng::new(derive(seed, 4, n));
                out.extend_from_slice(format!("fields of {n}:").as_bytes());
                for _ in 0..(32 + r.below(96)) {
                    out.push(r.next() as u8);
                }
            }
            Body::Text { seed, n, len } => {
                let mut r = Rng::new(derive(seed, 5, n));
                words(&mut r, len as usize, term(seed, n), out);
            }
            Body::Config => out.extend_from_slice(b"td-mta load harness configuration\n"),
        }
        out.truncate(limit);
    }
}

/// The successor of a 16-byte key: the next id in byte order.
pub fn successor(id: &[u8; 16]) -> [u8; 16] {
    let mut out = *id;
    for b in out.iter_mut().rev() {
        let (v, carry) = b.overflowing_add(1);
        *b = v;
        if !carry {
            break;
        }
    }
    out
}
