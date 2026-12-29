//! A restrictive subset of CSP3 for document scripts and the
//! browser's same-origin HTTPS workers, and the lists of what else a page
//! loads (`sources`). No URL source can widen a grant.
use super::{sources::Lists, LeftOut};
use td_alloc::{Budget, BudgetString, BudgetVec};
use td_js::Termination;

const MAX_POLICIES: usize = 32;
const MAX_HEADER_BYTES: usize = 256 << 10;
const MAX_META_BYTES: usize = 64 << 10;
const MAX_KEYS: usize = 256;

pub struct Policy {
    rules: BudgetVec<Rule>,
    lists: BudgetVec<Lists>,
    valid: bool,
    bytes_used: usize,
    keys_left: usize,
    strings: bool,
    upgrades: bool,
    local_forms: bool,
    connect: bool,
    inline_imports: bool,
    hashes: u8,
}

struct Rule {
    strict_dynamic: bool,
    destinations: Option<BudgetString>,
    inline: bool,
    same_origin: bool,
    any_https: bool,
    origins: BudgetVec<BudgetString>,
    nonces: BudgetVec<BudgetString>,
    digests: BudgetVec<InlineHash>,
}

/// An element's CORS setting and the policies it satisfies
/// independently of the URL. The nonce itself never leaves the preparation step.
#[derive(Clone, Copy)]
pub struct ScriptAccess {
    pub mode: super::Mode,
    pub integrity: bool,
    grants: u64,
}

impl ScriptAccess {
    pub(crate) fn dependency() -> Self {
        Self {
            mode: super::Mode::Anonymous,
            grants: 0,
            integrity: false,
        }
    }

    pub(crate) fn check(self, needs: ScriptNeeds) -> Result<(), LeftOut> {
        if needs.foreign && self.mode == super::Mode::UseCredentials {
            return Err(LeftOut::Site);
        }
        if needs.required & !self.grants != 0 {
            return Err(LeftOut::Policy);
        }
        Ok(())
    }

    pub(crate) fn for_element(
        policies: &[Option<&Policy>],
        element: &td_html::document::Element,
        mode: super::Mode,
    ) -> Self {
        let value = element.script_nonce();
        let mut nonce = 0;
        for (i, rule) in policies
            .iter()
            .flatten()
            .flat_map(|p| p.rules.iter())
            .enumerate()
        {
            if rule.nonce(value) {
                nonce |= 1u64.checked_shl(i as u32).unwrap_or(0);
            }
        }
        Self {
            mode,
            grants: nonce,
            integrity: element.attribute("integrity").is_some(),
        }
    }
}

/// What a whole chain of redirects needed. Reuse in the module map
/// must not borrow another element's grants or anonymous mode.
#[derive(Default, Clone, Copy)]
pub struct ScriptNeeds {
    required: u64,
    foreign: bool,
}

/// The original response and meta policies for the browser to consult
/// again on redirects. Keep no nonce or script text here.
pub struct ScriptRules {
    page: td_alloc::Resident<td_url::Url>,
    destinations: BudgetVec<Option<BudgetString>>,
    strict_dynamic: u64,
}

impl ScriptRules {
    pub(crate) fn new(
        b: &Budget,
        page: &td_url::Url,
        policies: &[Option<&Policy>],
    ) -> Result<Self, Termination> {
        // One set of response policies and one of meta policies.
        const _: () = assert!(MAX_POLICIES * 2 <= u64::BITS as usize);
        let mut destinations = BudgetVec::new(b)?;
        let mut strict_dynamic = 0;
        for rule in policies.iter().flatten().flat_map(|p| p.rules.iter()) {
            if rule.strict_dynamic {
                strict_dynamic |= 1u64.checked_shl(destinations.len() as u32).unwrap_or(0);
            }
            let list = rule
                .destinations
                .as_ref()
                .map(|list| BudgetString::copy(b, list))
                .transpose()?;
            destinations.try_push(list)?;
        }
        Ok(Self {
            page: super::sources::copy_url(b, page)?,
            destinations,
            strict_dynamic,
        })
    }

    /// Only after the host consumes the fresh createElement identity.
    pub(crate) fn added(&self, mode: super::Mode, integrity: bool) -> ScriptAccess {
        ScriptAccess {
            mode,
            integrity,
            grants: self.strict_dynamic,
        }
    }

    pub fn check(
        &self,
        access: ScriptAccess,
        url: &td_url::Url,
        redirected: bool,
        needs: &mut ScriptNeeds,
    ) -> Result<(), LeftOut> {
        if !url.https {
            return Err(LeftOut::Insecure);
        }
        needs.foreign |= self.page.origin() != url.origin();
        for (i, list) in self.destinations.iter().enumerate() {
            if let Some(list) = list {
                if !super::sources::matches(list, &self.page, url, redirected) {
                    needs.required |= 1u64.checked_shl(i as u32).unwrap_or(0);
                }
            }
        }
        access.check(*needs)
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
pub enum InlineHash {
    Sha256([u8; 44]),
    Sha384([u8; 64]),
    Sha512([u8; 88]),
}

impl InlineHash {
    fn bytes(&mut self) -> &mut [u8] {
        match self {
            Self::Sha256(b) => b,
            Self::Sha384(b) => b,
            Self::Sha512(b) => b,
        }
    }

    fn flag(&self) -> u8 {
        match self {
            Self::Sha256(_) => 1,
            Self::Sha384(_) => 2,
            Self::Sha512(_) => 4,
        }
    }

    pub(crate) fn compute(
        mask: u8,
        source: &[u8],
        digest: Option<fn(&[u8], &mut Self) -> bool>,
    ) -> [Option<Self>; 3] {
        [
            Self::Sha256([0; 44]),
            Self::Sha384([0; 64]),
            Self::Sha512([0; 88]),
        ]
        .map(|mut hash| {
            (mask & hash.flag() != 0 && digest.is_some_and(|f| f(source, &mut hash)))
                .then_some(hash)
        })
    }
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
            lists: BudgetVec::new(b)?,
            valid: true,
            bytes_used: 0,
            keys_left: MAX_KEYS,
            strings: true,
            upgrades: false,
            local_forms: false,
            connect: true,
            inline_imports: true,
            hashes: 0,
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
        let limit = if meta {
            MAX_META_BYTES
        } else {
            MAX_HEADER_BYTES
        };
        if value.len() > limit.saturating_sub(self.bytes_used)
            || (meta && value.contains(','))
            || !value
                .bytes()
                .all(|b| matches!(b, b'\t' | b' '..=b'~') || (meta && b.is_ascii_whitespace()))
        {
            return false;
        }
        self.bytes_used += value.len();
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
        let mut base = None;
        let mut forms = None;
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
            } else if name.eq_ignore_ascii_case("base-uri") {
                base.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("form-action") {
                forms.get_or_insert(list);
            } else if name.eq_ignore_ascii_case("upgrade-insecure-requests") {
                self.upgrades = true;
            } else if name.eq_ignore_ascii_case("block-all-mixed-content") {
                // td-web asks no `http` for an `https` page at all.
            } else if name.eq_ignore_ascii_case("sandbox") && !meta
                || [
                    "require-trusted-types-for",
                    "trusted-types",
                    "require-sri-for",
                ]
                .iter()
                .any(|s| name.eq_ignore_ascii_case(s))
            {
                return None;
            }
        }
        self.local_forms |= forms.is_some_and(|v| v.eq_ignore_ascii_case("'self'"));
        self.strings &= script
            .or(default)
            .is_none_or(|list| has(list, "'unsafe-eval'"));
        self.connect &= connect.or(default).is_none_or(same_origin);
        let b = self.lists.budget();
        let copy = |list: Option<&str>| list.map(|list| BudgetString::copy(b, list)).transpose();
        let style = style_element.or(style).or(default);
        let lists = Lists {
            image: copy(images.or(default)).ok()?,
            style: copy(style).ok()?,
            font: copy(fonts.or(default)).ok()?,
            // Neither falls back to `default-src`.
            base: copy(base).ok()?,
            form: copy(forms).ok()?,
        };
        self.lists.try_push(lists).ok()?;
        // Do not authorize imports on behalf of an inline element
        // until the host can verify that element's inline policy.
        self.inline_imports &= style.is_none();

        let b = self.rules.budget();
        let mut rule = Rule {
            strict_dynamic: false,
            destinations: None,
            inline: true,
            same_origin: true,
            any_https: true,
            origins: BudgetVec::new(b).ok()?,
            nonces: BudgetVec::new(b).ok()?,
            digests: BudgetVec::new(b).ok()?,
        };
        if let Some(list) = element.or(script).or(default) {
            let strict = has(list, "'strict-dynamic'");
            // Keep only URL expressions. The nonce must not survive
            // preparation and strict-dynamic disables all URL grants.
            let mut destinations = BudgetString::new(b).ok()?;
            if !strict {
                for token in list.split_ascii_whitespace() {
                    if !token.starts_with('\'') || token.eq_ignore_ascii_case("'self'") {
                        destinations.try_push_str(token).ok()?;
                        destinations.try_push(' ').ok()?;
                    }
                }
            }
            rule.destinations = Some(destinations);
            rule.strict_dynamic = strict;
            rule.inline = !strict && has(list, "'unsafe-inline'");
            rule.same_origin = !strict && same_origin(list);
            rule.any_https = !strict && (has(list, "*") || has(list, "https:"));
            for expression in list.split_ascii_whitespace() {
                if !strict && !rule.any_https && expression.starts_with("https://") {
                    let origin = expression.strip_suffix('/').unwrap_or(expression);
                    if !td_url::Url::parse(origin).is_ok_and(|url| url.origin() == origin) {
                        continue;
                    }
                    self.keys_left = self.keys_left.checked_sub(1)?;
                    rule.origins
                        .try_push(BudgetString::copy(b, origin).ok()?)
                        .ok()?;
                    continue;
                }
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
                } else {
                    let mut digest = if kind.eq_ignore_ascii_case("sha256") {
                        InlineHash::Sha256([0; 44])
                    } else if kind.eq_ignore_ascii_case("sha384") {
                        InlineHash::Sha384([0; 64])
                    } else if kind.eq_ignore_ascii_case("sha512") {
                        InlineHash::Sha512([0; 88])
                    } else {
                        continue;
                    };
                    rule.inline = false;
                    let bytes = digest.bytes();
                    if value.len() != bytes.len() {
                        continue;
                    }
                    for (byte, encoded) in bytes.iter_mut().zip(value.bytes()) {
                        *byte = match encoded {
                            b'-' => b'+',
                            b'_' => b'/',
                            other => other,
                        };
                    }
                    self.keys_left = self.keys_left.checked_sub(1)?;
                    self.hashes |= digest.flag();
                    rule.digests.try_push(digest).ok()?;
                }
            }
            rule.nonces
                .sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
            rule.digests.sort_unstable();
            rule.origins
                .sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        }
        self.rules.try_push(rule).ok()
    }

    pub(crate) fn valid(&self) -> bool {
        self.valid
    }
    pub(crate) fn upgrades(&self) -> bool {
        self.upgrades
    }
    pub(crate) fn local_forms(&self) -> bool {
        self.local_forms
    }
    pub(crate) fn strings(&self) -> bool {
        self.valid && self.strings
    }
    pub(crate) fn connect(&self) -> bool {
        self.valid && self.connect
    }
    pub(super) fn lists(&self) -> &[Lists] {
        self.lists.as_slice()
    }
    pub(crate) fn inline_imports(&self) -> bool {
        self.valid && self.inline_imports
    }
    pub(crate) fn hashes(&self) -> u8 {
        self.hashes
    }
    pub(crate) fn external(&self, nonce: Option<&str>) -> bool {
        self.valid && self.rules.iter().all(|r| r.same_origin || r.nonce(nonce))
    }
    pub(crate) fn pinned(&self, nonce: Option<&str>, origin: &str) -> bool {
        self.valid
            && self.rules.iter().all(|r| {
                r.any_https
                    || r.nonce(nonce)
                    || r.origins
                        .binary_search_by(|v| v.as_str().cmp(origin))
                        .is_ok()
            })
    }
    pub(crate) fn inline(&self, nonce: Option<&str>, digests: &[Option<InlineHash>]) -> bool {
        self.valid
            && self.rules.iter().all(|r| {
                r.inline
                    || r.nonce(nonce)
                    || digests
                        .iter()
                        .flatten()
                        .any(|d| r.digests.binary_search(d).is_ok())
            })
    }
}
