//! A restrictive subset of CSP3 for parser-inserted scripts and the
//! browser's same-origin HTTPS workers. No URL source can widen a grant.
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_js::Termination;

const MAX_POLICIES: usize = 32;
const MAX_BYTES: usize = 64 << 10;
const MAX_KEYS: usize = 256;

pub struct Policy {
    rules: BudgetVec<Rule>,
    valid: bool,
    bytes_left: usize,
    keys_left: usize,
    strings: bool,
    connect: bool,
    images: bool,
    fonts: bool,
    styles: bool,
    inline_imports: bool,
    hashes: bool,
}

struct Rule {
    inline: bool,
    same_origin: bool,
    nonces: BudgetVec<BudgetString>,
    digests: BudgetVec<[u8; 44]>,
}

impl Rule {
    fn nonce(&self, value: Option<&str>) -> bool {
        value.is_some_and(|s| self.nonces.binary_search_by(|n| n.as_str().cmp(s)).is_ok())
    }
}

fn has(list: &str, value: &str) -> bool {
    list.split_ascii_whitespace()
        .any(|s| s.eq_ignore_ascii_case(value))
}

fn same_origin(list: &str) -> bool {
    ["'self'", "*", "https:"]
        .iter()
        .any(|keyword| has(list, keyword))
}

fn base64(value: &str) -> bool {
    let text = value.trim_end_matches('=');
    !text.is_empty()
        && value.len() - text.len() <= 2
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
}

impl Policy {
    pub fn new(b: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            rules: BudgetVec::new(b)?,
            valid: true,
            bytes_left: MAX_BYTES,
            keys_left: MAX_KEYS,
            strings: true,
            connect: true,
            images: true,
            fonts: true,
            styles: true,
            inline_imports: true,
            hashes: false,
        })
    }

    /// Supply each enforcing field, in order, before preparing scripts.
    /// A refused field permanently denies the whole page.
    pub fn header(&mut self, value: &str) -> bool {
        self.add(value, false)
    }

    pub(crate) fn meta(&mut self, value: &str) -> bool {
        self.add(value, true)
    }

    fn add(&mut self, value: &str, meta: bool) -> bool {
        if !self.valid {
            return false;
        }
        self.valid = false;
        if value.len() > self.bytes_left
            || (meta && value.contains(','))
            || !value
                .bytes()
                .all(|b| matches!(b, b'\t' | b' '..=b'~') || (meta && b.is_ascii_whitespace()))
        {
            return false;
        }
        self.bytes_left -= value.len();
        for policy in value.split(',') {
            if self.rules.len() >= MAX_POLICIES || self.rule(policy, meta).is_none() {
                return false;
            }
        }
        self.valid = true;
        true
    }

    fn rule(&mut self, policy: &str, meta: bool) -> Option<()> {
        let mut default = None;
        let mut script = None;
        let mut element = None;
        let mut connect = None;
        let mut images = None;
        let mut fonts = None;
        let mut style = None;
        let mut style_element = None;
        if policy.split(';').all(|s| s.trim().is_empty()) {
            return None;
        }
        for directive in policy.split(';') {
            let directive = directive.trim();
            let Some(name) = directive.split_ascii_whitespace().next() else {
                continue;
            };
            if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return None;
            }
            let list = directive.get(name.len()..)?.trim();
            if name.eq_ignore_ascii_case("default-src") {
                default.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("script-src") {
                script.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("script-src-elem") {
                element.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("connect-src") {
                connect.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("img-src") {
                images.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("font-src") {
                fonts.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("style-src") {
                style.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("style-src-elem") {
                style_element.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("sandbox") && !meta
                || [
                    "require-trusted-types-for",
                    "trusted-types",
                    "base-uri",
                    "form-action",
                    "require-sri-for",
                    "upgrade-insecure-requests",
                    "block-all-mixed-content",
                ]
                .iter()
                .any(|s| name.eq_ignore_ascii_case(s))
            {
                return None;
            }
        }
        self.strings &= script
            .or(default)
            .is_none_or(|list| has(list, "'unsafe-eval'"));
        self.connect &= connect.or(default).is_none_or(same_origin);
        self.images &= images.or(default).is_none_or(same_origin);
        self.fonts &= fonts.or(default).is_none_or(same_origin);
        if let Some(list) = style_element.or(style).or(default) {
            self.styles &= same_origin(list);
            // Do not authorize imports on behalf of an inline element
            // until the host can verify that element's inline policy.
            self.inline_imports = false;
        }

        let b = self.rules.budget();
        let mut rule = Rule {
            inline: true,
            same_origin: true,
            nonces: BudgetVec::new(b).ok()?,
            digests: BudgetVec::new(b).ok()?,
        };
        if let Some(list) = element.or(script).or(default) {
            let strict = has(list, "'strict-dynamic'");
            rule.inline = !strict && has(list, "'unsafe-inline'");
            rule.same_origin = !strict && same_origin(list);
            for expression in list.split_ascii_whitespace() {
                let Some((kind, value)) = expression
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .and_then(|s| s.split_once('-'))
                else {
                    continue;
                };
                if !base64(value) {
                    continue;
                }
                if kind.eq_ignore_ascii_case("nonce") {
                    rule.inline = false;
                    self.keys_left = self.keys_left.checked_sub(1)?;
                    rule.nonces
                        .try_push(BudgetString::copy(b, value).ok()?)
                        .ok()?;
                } else if kind.eq_ignore_ascii_case("sha256") {
                    rule.inline = false;
                    if let Ok(mut digest) = <[u8; 44]>::try_from(value.as_bytes()) {
                        for byte in &mut digest {
                            *byte = match *byte {
                                b'-' => b'+',
                                b'_' => b'/',
                                other => other,
                            };
                        }
                        self.keys_left = self.keys_left.checked_sub(1)?;
                        rule.digests.try_push(digest).ok()?;
                        self.hashes = true;
                    }
                } else if kind.eq_ignore_ascii_case("sha384") || kind.eq_ignore_ascii_case("sha512")
                {
                    rule.inline = false;
                }
            }
            rule.nonces
                .sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
            rule.digests.sort_unstable();
        }
        self.rules.try_push(rule).ok()
    }

    pub(crate) fn valid(&self) -> bool {
        self.valid
    }
    pub(crate) fn strings(&self) -> bool {
        self.valid && self.strings
    }
    pub(crate) fn connect(&self) -> bool {
        self.valid && self.connect
    }
    pub(crate) fn styles(&self) -> bool {
        self.valid && self.styles
    }
    pub(crate) fn images(&self) -> bool {
        self.valid && self.images
    }
    pub(crate) fn fonts(&self) -> bool {
        self.valid && self.fonts
    }
    pub(crate) fn inline_imports(&self) -> bool {
        self.valid && self.inline_imports
    }
    pub(crate) fn hashes(&self) -> bool {
        self.hashes
    }
    pub(crate) fn external(&self, nonce: Option<&str>) -> bool {
        self.valid && self.rules.iter().all(|r| r.same_origin || r.nonce(nonce))
    }
    pub(crate) fn inline(&self, nonce: Option<&str>, digest: Option<&[u8; 44]>) -> bool {
        self.valid
            && self.rules.iter().all(|r| {
                r.inline
                    || r.nonce(nonce)
                    || digest.is_some_and(|d| r.digests.binary_search(d).is_ok())
            })
    }
}
