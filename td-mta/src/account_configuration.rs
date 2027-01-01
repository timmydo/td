//! Bounded operator edits of immutable configuration sources, before validation.
use crate::{
    config::{
        policy::Mode,
        routing,
        syntax::{self, Statement, Value},
        values,
    },
    ids::{AccountId, IdentityId},
};
use std::{num::NonZeroU32, ops::Range};
use td_alloc::SmallText;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Syntax,
    Capacity,
    Missing,
    Conflict,
    Invalid,
}

pub enum Edit<'a> {
    Create {
        account: AccountId,
        identity: IdentityId,
        address: &'a str,
        name: &'a str,
        username: &'a str,
    },
    Update {
        account: AccountId,
        name: Option<&'a str>,
        username: Option<&'a str>,
        outbound_profile: Option<&'a str>,
    },
    IdentityAdd {
        account: AccountId,
        identity: IdentityId,
        address: &'a str,
        name: &'a str,
    },
    IdentityUpdate {
        account: AccountId,
        identity: IdentityId,
        address: Option<&'a str>,
        name: Option<&'a str>,
    },
    IdentityRemove {
        account: AccountId,
        identity: IdentityId,
    },
    Alias {
        account: AccountId,
        address: &'a str,
        remove: bool,
    },
}
impl Edit<'_> {
    pub fn account(&self) -> AccountId {
        match self {
            Self::Create { account, .. }
            | Self::Update { account, .. }
            | Self::Alias { account, .. }
            | Self::IdentityAdd { account, .. }
            | Self::IdentityUpdate { account, .. }
            | Self::IdentityRemove { account, .. } => *account,
        }
    }
}

fn walk(
    source: &[u8],
    mut visit: impl FnMut(&[u8], Statement<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    if source.len() > syntax::MAX_INPUT_BYTES {
        return Err(Error::Capacity);
    }
    let mut scratch = [0; syntax::MAX_STRING_BYTES];
    for (index, line) in source.split_inclusive(|b| *b == b'\n').enumerate() {
        let number = u32::try_from(index)
            .ok()
            .and_then(|n| n.checked_add(1))
            .filter(|n| *n <= syntax::MAX_LINES)
            .and_then(NonZeroU32::new)
            .ok_or(Error::Capacity)?;
        let statement =
            syntax::parse_line(number, line, &mut scratch).map_err(|_| Error::Syntax)?;
        visit(line, statement)?;
    }
    Ok(())
}
fn append(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
    if out
        .len()
        .checked_add(bytes.len())
        .filter(|n| *n <= syntax::MAX_INPUT_BYTES)
        .is_none()
    {
        return Err(Error::Capacity);
    }
    out.try_reserve(bytes.len()).map_err(|_| Error::Capacity)?;
    out.extend_from_slice(bytes);
    Ok(())
}
fn quoted(out: &mut Vec<u8>, value: &str) -> Result<(), Error> {
    if value.len() > syntax::MAX_STRING_BYTES || value.chars().any(char::is_control) {
        return Err(Error::Invalid);
    }
    append(out, b"\"")?;
    for byte in value.bytes() {
        if matches!(byte, b'"' | b'\\') {
            append(out, b"\\")?;
        }
        append(out, &[byte])?;
    }
    append(out, b"\"")
}
fn field(out: &mut Vec<u8>, key: &[u8], value: &str) -> Result<(), Error> {
    append(out, key)?;
    append(out, b" = ")?;
    quoted(out, value)?;
    append(out, b"\n")
}
fn section(out: &mut Vec<u8>, kind: &[u8], label: &str) -> Result<(), Error> {
    append(out, b"\n[")?;
    append(out, kind)?;
    append(out, b" ")?;
    quoted(out, label)?;
    append(out, b"]\n")
}
/// Whether mail to one of them is mail to the other.
pub fn same_address(a: &str, b: &str) -> Result<bool, Error> {
    let mut left = [0; crate::format::row::MAX_ADDRESS];
    let mut right = [0; crate::format::row::MAX_ADDRESS];
    Ok(
        routing::address_key(a, &mut left).map_err(|_| Error::Invalid)?
            == routing::address_key(b, &mut right).map_err(|_| Error::Invalid)?,
    )
}

/// Whether mail to it is for whoever sees to the server (RFC 5321, section
/// 4.5.1).
pub fn is_postmaster(address: &str) -> Result<bool, Error> {
    let mut key = [0; crate::format::row::MAX_ADDRESS];
    let key = routing::address_key(address, &mut key).map_err(|_| Error::Invalid)?;
    Ok(key.starts_with(b"postmaster\0"))
}

/// Only account headers are inspected here; complete validation follows editing.
pub fn accounts(source: &[u8]) -> Result<Vec<AccountId>, Error> {
    let mut ids = Vec::new();
    ids.try_reserve_exact(crate::config::identities::MAX_ACCOUNTS)
        .map_err(|_| Error::Capacity)?;
    walk(source, |_, statement| {
        if let Statement::Section {
            name: "account",
            label: Some(label),
            ..
        } = statement
        {
            if ids.len() == crate::config::identities::MAX_ACCOUNTS {
                return Err(Error::Capacity);
            }
            let id = AccountId::parse(label).map_err(|_| Error::Invalid)?;
            if ids.contains(&id) {
                return Err(Error::Conflict);
            }
            ids.push(id);
        }
        Ok(())
    })?;
    Ok(ids)
}

/// Preserve unrelated bytes, comments and stanza order. Result has no authority
/// until every profile passes the ordinary complete candidate validator.
pub fn edit(source: &[u8], edit: &Edit<'_>) -> Result<Vec<u8>, Error> {
    let ids = accounts(source)?;
    let account = edit.account();
    let exists = ids.contains(&account);
    if matches!(edit, Edit::Create { .. }) {
        if exists {
            return Err(Error::Conflict);
        }
        if ids.len() == crate::config::identities::MAX_ACCOUNTS {
            return Err(Error::Capacity);
        }
    } else if !exists {
        return Err(Error::Missing);
    }
    match edit {
        Edit::IdentityAdd { identity, .. }
        | Edit::IdentityUpdate { identity, .. }
        | Edit::IdentityRemove { identity, .. } => return edit_identity(source, edit, *identity),
        _ => {}
    }
    let account_text = account.to_string();
    let mut out = Vec::new();
    let mut target_account = false;
    let mut skip_alias = false;
    let mut alias_found = false;
    let mut alias_owner = false;
    walk(source, |line, statement| {
        if let Statement::Section { name, label, .. } = statement {
            target_account = name == "account"
                && label.and_then(|value| AccountId::parse(value).ok()) == Some(account);
            skip_alias = false;
            if let Edit::Alias {
                address, remove, ..
            } = edit
            {
                if name == "alias"
                    && label
                        .map(|label| same_address(label, address))
                        .transpose()?
                        .unwrap_or(false)
                {
                    if alias_found || !remove {
                        return Err(Error::Conflict);
                    }
                    alias_found = true;
                    skip_alias = true;
                }
            }
            if target_account {
                if let Edit::Update {
                    name,
                    username,
                    outbound_profile,
                    ..
                } = edit
                {
                    append(&mut out, line)?;
                    if !line.ends_with(b"\n") {
                        append(&mut out, b"\n")?;
                    }
                    if let Some(name) = name {
                        field(&mut out, b"name", name)?;
                    }
                    if let Some(username) = username {
                        field(&mut out, b"username", username)?;
                    }
                    if let Some(profile) = outbound_profile.filter(|profile| !profile.is_empty()) {
                        values::profile_name(profile).map_err(|_| Error::Invalid)?;
                        field(&mut out, b"outbound_profile", profile)?;
                    }
                    return Ok(());
                }
            }
        }
        if skip_alias {
            if let Statement::Assignment {
                key: "account",
                value: Value::Text(owner),
                ..
            } = statement
            {
                if AccountId::parse(owner).ok() != Some(account) {
                    return Err(Error::Conflict);
                }
                alias_owner = true;
            }
            return Ok(());
        }
        if target_account {
            if let (
                Edit::Update {
                    name,
                    username,
                    outbound_profile,
                    ..
                },
                Statement::Assignment { key, .. },
            ) = (edit, statement)
            {
                if (key == "name" && name.is_some())
                    || (key == "username" && username.is_some())
                    || (key == "outbound_profile" && outbound_profile.is_some())
                {
                    return Ok(());
                }
            }
        }
        append(&mut out, line)
    })?;
    if !out.ends_with(b"\n") {
        append(&mut out, b"\n")?;
    }
    match edit {
        Edit::Create {
            identity,
            address,
            name,
            username,
            ..
        } => {
            routing::address_key(address, &mut [0; crate::format::row::MAX_ADDRESS])
                .map_err(|_| Error::Invalid)?;
            section(&mut out, b"account", &account_text)?;
            field(&mut out, b"username", username)?;
            field(&mut out, b"name", name)?;
            section(&mut out, b"alias", address)?;
            field(&mut out, b"account", &account_text)?;
            section(&mut out, b"identity", &identity.to_string())?;
            field(&mut out, b"account", &account_text)?;
            field(&mut out, b"email", address)?;
            field(&mut out, b"name", name)?;
        }
        Edit::Alias {
            address,
            remove: false,
            ..
        } => {
            routing::address_key(address, &mut [0; crate::format::row::MAX_ADDRESS])
                .map_err(|_| Error::Invalid)?;
            section(&mut out, b"alias", address)?;
            field(&mut out, b"account", &account_text)?;
        }
        Edit::Alias { remove: true, .. } if !alias_found || !alias_owner => {
            return Err(Error::Missing)
        }
        _ => {}
    }
    Ok(out)
}

fn edit_identity(source: &[u8], edit: &Edit<'_>, identity: IdentityId) -> Result<Vec<u8>, Error> {
    let adding = matches!(edit, Edit::IdentityAdd { .. });
    let removing = matches!(edit, Edit::IdentityRemove { .. });
    let mut target = false;
    let mut found = false;
    let mut owner = None;
    walk(source, |_, statement| {
        match statement {
            Statement::Section { name, label, .. } => {
                target = name == "identity"
                    && label.and_then(|v| IdentityId::parse(v).ok()) == Some(identity);
                if target {
                    if found || adding {
                        return Err(Error::Conflict);
                    }
                    found = true;
                }
            }
            Statement::Assignment {
                key: "account",
                value: Value::Text(value),
                ..
            } if target => {
                if owner.is_some() {
                    return Err(Error::Conflict);
                }
                owner = Some(AccountId::parse(value).map_err(|_| Error::Invalid)?);
            }
            _ => {}
        }
        Ok(())
    })?;
    if !adding {
        if !found {
            return Err(Error::Missing);
        }
        if owner != Some(edit.account()) {
            return Err(Error::Conflict);
        }
    }
    let mut out = Vec::new();
    let mut skip = false;
    target = false;
    walk(source, |line, statement| {
        if let Statement::Section { name, label, .. } = statement {
            let same = label.and_then(|v| IdentityId::parse(v).ok()) == Some(identity);
            target = same && name == "identity";
            skip = removing && same && matches!(name, "identity" | "identity_address");
            if target {
                if let Edit::IdentityUpdate { name, address, .. } = edit {
                    append(&mut out, line)?;
                    if !line.ends_with(b"\n") {
                        append(&mut out, b"\n")?;
                    }
                    if let Some(name) = name {
                        field(&mut out, b"name", name)?;
                    }
                    if let Some(address) = address {
                        field(&mut out, b"email", address)?;
                    }
                    return Ok(());
                }
            }
        }
        if skip {
            return Ok(());
        }
        if target {
            if let (Edit::IdentityUpdate { name, address, .. }, Statement::Assignment { key, .. }) =
                (edit, statement)
            {
                if (key == "name" && name.is_some()) || (key == "email" && address.is_some()) {
                    return Ok(());
                }
            }
        }
        append(&mut out, line)
    })?;
    if let Edit::IdentityAdd {
        account,
        address,
        name,
        ..
    } = edit
    {
        section(&mut out, b"identity", &identity.to_string())?;
        field(&mut out, b"account", &account.to_string())?;
        field(&mut out, b"email", address)?;
        field(&mut out, b"name", name)?;
    }
    Ok(out)
}

/// Whom an address belongs to, if to anyone.
pub fn owner(source: &[u8], address: &str) -> Result<Option<AccountId>, Error> {
    let (mut inside, mut found) = (false, None);
    walk(source, |_, statement| {
        match statement {
            Statement::Section { name, label, .. } => {
                inside = name == "alias" && same_address(label.ok_or(Error::Syntax)?, address)?;
            }
            Statement::Assignment {
                key: "account",
                value: Value::Text(id),
                ..
            } if inside => found = Some(AccountId::parse(id).map_err(|_| Error::Invalid)?),
            _ => {}
        }
        Ok(())
    })?;
    Ok(found)
}

/// The name that an account signs in with.
pub fn username(source: &[u8], account: AccountId) -> Result<Option<String>, Error> {
    let (mut inside, mut found) = (false, None);
    walk(source, |_, statement| {
        match statement {
            Statement::Section { name, label, .. } => {
                inside = name == "account"
                    && label.is_some_and(|label| AccountId::parse(label) == Ok(account));
            }
            Statement::Assignment {
                key: "username",
                value: Value::Text(name),
                ..
            } if inside => found = Some(name.to_owned()),
            _ => {}
        }
        Ok(())
    })?;
    Ok(found)
}

/// Show every address and whose it is.
pub fn addresses(source: &[u8], mut show: impl FnMut(&str, AccountId)) -> Result<(), Error> {
    let mut address = String::new();
    walk(source, |_, statement| {
        match statement {
            Statement::Section { name, label, .. } => {
                address.clear();
                if let (true, Some(label)) = (name == "alias", label) {
                    address
                        .try_reserve(label.len())
                        .map_err(|_| Error::Capacity)?;
                    address.push_str(label);
                }
            }
            Statement::Assignment {
                key: "account",
                value: Value::Text(id),
                ..
            } if !address.is_empty() => {
                show(&address, AccountId::parse(id).map_err(|_| Error::Invalid)?);
            }
            _ => {}
        }
        Ok(())
    })
}

/// Show every domain that mail is received for.
pub fn domains(source: &[u8], mut show: impl FnMut(&str)) -> Result<(), Error> {
    walk(source, |_, statement| {
        if let Statement::Section {
            name: "domain",
            label: Some(label),
            ..
        } = statement
        {
            show(label);
        }
        Ok(())
    })
}

/// Receive mail for `name`, if it is not one of the domains yet.
pub fn domain(source: &[u8], name: &str) -> Result<Vec<u8>, Error> {
    values::dns_name(name).map_err(|_| Error::Invalid)?;
    let (mut out, mut known) = (Vec::new(), false);
    append(&mut out, source)?;
    walk(source, |_, statement| {
        known |= matches!(statement, Statement::Section { name: "domain", label: Some(label), .. }
            if label.eq_ignore_ascii_case(name));
        Ok(())
    })?;
    if !known {
        section(&mut out, b"domain", name)?;
    }
    Ok(out)
}

/// What the server has as much of as it can.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Full {
    Domains,
    Addresses,
}

/// What stands against another address, in `domain`.
pub fn full(source: &[u8], domain: &str) -> Result<Option<Full>, Error> {
    let (mut domains, mut known, mut addresses) = (0usize, false, 0usize);
    walk(source, |_, statement| {
        match statement {
            Statement::Section {
                name: "domain",
                label,
                ..
            } => {
                domains = domains.saturating_add(1);
                known |= label.is_some_and(|label| label.eq_ignore_ascii_case(domain));
            }
            Statement::Section { name: "alias", .. } => addresses = addresses.saturating_add(1),
            _ => {}
        }
        Ok(())
    })?;
    Ok(if !known && domains >= routing::MAX_DOMAINS {
        Some(Full::Domains)
    } else if addresses >= routing::MAX_ALIASES {
        Some(Full::Addresses)
    } else {
        None
    })
}

/// What to cut out of `source` to receive no more mail for `name`; none while
/// an account has an address there.
pub fn unused_domain(source: &[u8], name: &str) -> Result<Option<Range<usize>>, Error> {
    let (mut at, mut inside) = (0usize, false);
    let (mut used, mut found) = (false, None);
    walk(source, |line, statement| {
        if let Statement::Section {
            name: kind, label, ..
        } = statement
        {
            let label = label.unwrap_or_default();
            let domain = label.rsplit_once('@').map_or("", |(_, domain)| domain);
            used |= kind == "alias" && domain.eq_ignore_ascii_case(name);
            inside = kind == "domain" && label.eq_ignore_ascii_case(name);
        }
        let end = at.saturating_add(line.len());
        if inside {
            found.get_or_insert(at..end).end = end;
        }
        at = end;
        Ok(())
    })?;
    Ok(found.filter(|_| !used))
}

/// Give every line, and with it the domain and its mode if the line announces
/// an MTA-STS policy.
fn policy_lines(
    source: &[u8],
    mut each: impl FnMut(&[u8], Option<(&str, &str)>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut domain: SmallText<{ values::MAX_DOMAIN_BYTES }> = SmallText::new();
    walk(source, |line, statement| {
        match statement {
            Statement::Section { name, label, .. } => {
                let label = label.filter(|_| name == "domain").unwrap_or_default();
                domain = SmallText::copy(label).ok_or(Error::Invalid)?;
            }
            Statement::Assignment {
                key: "mta_sts",
                value: Value::Text(mode),
                ..
            } if !domain.as_str().is_empty() && mode != Mode::Off.name() => {
                return each(line, Some((domain.as_str(), mode)));
            }
            _ => {}
        }
        each(line, None)
    })
}

/// Show every domain that announces an MTA-STS policy, and its mode.
pub fn mta_sts(
    source: &[u8],
    mut show: impl FnMut(&str, &str) -> Result<(), Error>,
) -> Result<(), Error> {
    policy_lines(source, |_, policy| match policy {
        Some((domain, mode)) => show(domain, mode),
        None => Ok(()),
    })
}

/// The configuration in which each domain's policy has the certificate that
/// `certificate` names for it. A policy without one is left out, and nothing
/// else.
pub fn with_mta_sts(
    source: &[u8],
    mut certificate: impl FnMut(&str, &str) -> Result<Option<String>, Error>,
) -> Result<Vec<u8>, Error> {
    let (mut out, mut names) = (Vec::new(), Vec::new());
    policy_lines(source, |line, policy| {
        let Some((domain, mode)) = policy else {
            return append(&mut out, line);
        };
        let Some(name) = certificate(domain, mode)? else {
            return Ok(());
        };
        append(&mut out, line)?;
        if !line.ends_with(b"\n") {
            append(&mut out, b"\n")?;
        }
        field(&mut out, b"mta_sts_certificate", &name)?;
        section(&mut names, b"certificate", &name)?;
        field(&mut names, b"mode", "acme")
    })?;
    if !names.is_empty() && !out.ends_with(b"\n") {
        append(&mut out, b"\n")?;
    }
    append(&mut out, &names)?;
    Ok(out)
}

/// Let `domain` announce a policy of this mode, or none if it is off. Without
/// `max_age` it stays as it is.
pub fn set_mta_sts(
    source: &[u8],
    domain: &str,
    mode: Mode,
    max_age: Option<u32>,
) -> Result<Vec<u8>, Error> {
    let (mut out, mut inside, mut found) = (Vec::new(), false, false);
    walk(source, |line, statement| {
        match statement {
            Statement::Section { name, label, .. } => {
                inside = name == "domain"
                    && label.is_some_and(|label| label.eq_ignore_ascii_case(domain));
                if inside {
                    found = true;
                    append(&mut out, line)?;
                    if !line.ends_with(b"\n") {
                        append(&mut out, b"\n")?;
                    }
                    if mode == Mode::Off {
                        return Ok(());
                    }
                    field(&mut out, b"mta_sts", mode.name())?;
                    let Some(age) = max_age else {
                        return Ok(());
                    };
                    let mut line = [0; 48];
                    let line = td_alloc::format_into(
                        &mut line,
                        format_args!("mta_sts_max_age_seconds = {age}\n"),
                    );
                    return append(&mut out, line.map_err(|_| Error::Capacity)?.as_bytes());
                }
            }
            Statement::Assignment { key: "mta_sts", .. } if inside => return Ok(()),
            Statement::Assignment {
                key: "mta_sts_max_age_seconds",
                ..
            } if inside && (mode == Mode::Off || max_age.is_some()) => return Ok(()),
            _ => {}
        }
        append(&mut out, line)
    })?;
    if found {
        Ok(out)
    } else {
        Err(Error::Missing)
    }
}

/// The server that takes all outgoing mail, and the names of its secrets.
#[derive(Clone, Copy)]
pub struct SmartHost<'a> {
    pub host: &'a str,
    /// TLS from the start on 465, and after STARTTLS on any other.
    pub port: u16,
    pub username: &'a str,
    pub password: &'a str,
    /// Who vouches for its certificate, if no public authority does.
    pub authority: Option<&'a str>,
}

/// Send over this smart host and no longer over the one before it.
pub fn smart_host(source: &[u8], new: &SmartHost<'_>) -> Result<Vec<u8>, Error> {
    let (mut out, mut old) = (Vec::new(), false);
    walk(source, |line, statement| {
        if let Statement::Section { name, .. } = statement {
            old = name == "relay";
        }
        if old {
            return Ok(());
        }
        append(&mut out, line)
    })?;
    if !out.ends_with(b"\n") {
        append(&mut out, b"\n")?;
    }
    append(&mut out, b"[relay]\n")?;
    field(&mut out, b"host", new.host)?;
    let mut digits = [0; 24];
    let port = td_alloc::format_into(&mut digits, format_args!("port = {}\n", new.port));
    append(&mut out, port.map_err(|_| Error::Capacity)?.as_bytes())?;
    if new.port != 465 {
        field(&mut out, b"transport", "required_starttls")?;
    }
    field(&mut out, b"username", new.username)?;
    field(&mut out, b"password_file", new.password)?;
    if let Some(authority) = new.authority {
        field(&mut out, b"ca_file", authority)?;
    }
    Ok(out)
}

/// What a configuration has of what the services need: all of them an
/// account, and the relay a smart host too.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Has {
    pub smart_host: bool,
    pub account: bool,
}

pub fn has(source: &[u8]) -> Result<Has, Error> {
    let mut has = Has::default();
    walk(source, |_, statement| {
        if let Statement::Section { name, .. } = statement {
            has.smart_host |= name == "relay";
            has.account |= name == "account";
        }
        Ok(())
    })?;
    Ok(has)
}

/// Preserve the singleton's implicit postmaster when adding a second account.
pub fn explicit_postmaster(source: &[u8], account: AccountId) -> Result<Vec<u8>, Error> {
    let mut server = false;
    let mut present = false;
    walk(source, |_, statement| {
        match statement {
            Statement::Section { name, .. } => server = name == "server",
            Statement::Assignment {
                key: "postmaster_account",
                ..
            } if server => present = true,
            _ => {}
        }
        Ok(())
    })?;
    let mut out = Vec::new();
    walk(source, |line, statement| {
        append(&mut out, line)?;
        if !present && matches!(statement, Statement::Section { name: "server", .. }) {
            if !line.ends_with(b"\n") {
                append(&mut out, b"\n")?;
            }
            field(&mut out, b"postmaster_account", &account.to_string())?;
        }
        Ok(())
    })?;
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    const A: AccountId = AccountId::from_bytes([1; 16]);
    fn source() -> String {
        format!("version = 1\n# keep\n[account \"{A}\"]\nusername = \"old\"\nname = \"Old\"\n[domain \"example.test\"]\n[alias \"old@EXAMPLE.test\"]\naccount = \"{A}\"\n")
    }
    #[test]
    fn update_preserves_routes_and_escapes_text() {
        let output = edit(
            source().as_bytes(),
            &Edit::Update {
                outbound_profile: None,
                account: A,
                name: Some("A \\\" B"),
                username: Some("new"),
            },
        )
        .unwrap();
        let text = std::str::from_utf8(&output).unwrap();
        assert!(text.contains("# keep"));
        assert!(!text.contains("username = \"old\""));
        assert!(text.contains("[alias \"old@EXAMPLE.test\"]"));
        walk(&output, |_, _| Ok(())).unwrap();
        assert_eq!(
            edit(
                &output,
                &Edit::Update {
                    outbound_profile: None,
                    account: A,
                    name: Some("A \\\" B"),
                    username: Some("new")
                }
            )
            .unwrap(),
            output
        );
    }
    #[test]
    fn an_address_has_one_owner_and_a_domain_one_entry() {
        let text = source();
        let owner = |address| owner(text.as_bytes(), address).unwrap();
        assert_eq!(owner("old@example.test"), Some(A));
        assert_eq!(owner("new@example.test"), None);
        let name = |account| username(text.as_bytes(), account).unwrap();
        assert_eq!(name(A).as_deref(), Some("old"));
        assert_eq!(name(AccountId::from_bytes([2; 16])), None);

        let domain = |name| domain(text.as_bytes(), name);
        assert_eq!(domain("EXAMPLE.test").unwrap(), text.as_bytes());
        let two = domain("other.test").unwrap();
        assert!(std::str::from_utf8(&two)
            .unwrap()
            .ends_with("[domain \"other.test\"]\n"));
        assert_eq!(domain("no domain"), Err(Error::Invalid));
    }
    #[test]
    fn a_policy_is_set_changed_and_taken_away_and_nothing_else_is() {
        let text = source();
        let set = |text: &[u8], mode, age| set_mta_sts(text, "EXAMPLE.test", mode, age).unwrap();
        let one = set(text.as_bytes(), Mode::Testing, Some(3600));
        let lines = "[domain \"example.test\"]\nmta_sts = \"testing\"\n\
                     mta_sts_max_age_seconds = 3600\n[alias";
        assert!(std::str::from_utf8(&one).unwrap().contains(lines));
        assert_eq!(set(&one, Mode::Testing, None), one);
        assert_eq!(set(&one, Mode::Testing, Some(3600)), one);
        let two = set(&one, Mode::Enforce, None);
        let lines = lines.replace("testing", "enforce");
        assert!(std::str::from_utf8(&two).unwrap().contains(&lines));
        assert_eq!(set(&two, Mode::Off, None), text.as_bytes());
        let other = set_mta_sts(&one, "other.test", Mode::Testing, None);
        assert_eq!(other, Err(Error::Missing));
        let last = b"[domain \"example.test\"]";
        assert_eq!(
            set(last, Mode::None, None),
            b"[domain \"example.test\"]\nmta_sts = \"none\"\n"
        );
    }
    #[test]
    fn a_policy_without_a_certificate_leaves_only_itself_out() {
        let text = domain(source().as_bytes(), "other.test").unwrap();
        let named = |text: &[u8], known: &[&str]| {
            let mut asked = Vec::new();
            let text = with_mta_sts(text, |domain, _| {
                asked.push(domain.to_owned());
                Ok(known
                    .contains(&domain)
                    .then(|| format!("c-{}", asked.len())))
            });
            (String::from_utf8(text.unwrap()).unwrap(), asked)
        };
        assert_eq!(named(&text, &[]).0.as_bytes(), text);
        let one = set_mta_sts(&text, "example.test", Mode::Testing, None).unwrap();
        let both = set_mta_sts(&one, "other.test", Mode::Enforce, Some(1)).unwrap();
        let (none, asked) = named(&both, &[]);
        assert_eq!(asked, ["example.test", "other.test"]);
        assert!(!none.contains("mta_sts =") && !none.contains("[certificate"));
        assert!(none.contains("[domain \"other.test\"]\nmta_sts_max_age_seconds = 1\n"));
        let (other, _) = named(&both, &["other.test"]);
        assert_eq!(other.matches("mta_sts = ").count(), 1);
        assert!(other.contains("mta_sts = \"enforce\"\nmta_sts_certificate = \"c-2\"\n"));
        assert!(other.ends_with("\n[certificate \"c-2\"]\nmode = \"acme\"\n"));
        let mut seen = Vec::new();
        mta_sts(&both, |domain, mode| {
            seen.push(format!("{domain} {mode}"));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, ["example.test testing", "other.test enforce"]);
    }
    #[test]
    fn a_smart_host_replaces_the_one_before() {
        let first = SmartHost {
            host: "first.test",
            port: 587,
            username: "user",
            password: "/secret/one",
            authority: Some("/secret/two"),
        };
        let second = SmartHost {
            host: "second.test",
            port: 465,
            authority: None,
            ..first
        };
        assert_eq!(
            has(source().as_bytes()),
            Ok(Has {
                smart_host: false,
                account: true
            })
        );
        let one = smart_host(source().as_bytes(), &first).unwrap();
        let text = std::str::from_utf8(&one).unwrap();
        assert!(text.contains("transport = \"required_starttls\""));
        assert!(text.contains("ca_file = \"/secret/two\""));
        assert!(has(&one).unwrap().smart_host);
        assert_eq!(smart_host(&one, &first).unwrap(), one);

        let two = smart_host(&one, &second).unwrap();
        assert_eq!(two, smart_host(source().as_bytes(), &second).unwrap());
        let text = std::str::from_utf8(&two).unwrap();
        assert!(text.starts_with(&source()));
        for gone in ["first.test", "transport", "ca_file"] {
            assert!(!text.contains(gone), "{gone}");
        }
    }
    #[test]
    fn alias_edits_match_case_variants() {
        let removed = edit(
            source().as_bytes(),
            &Edit::Alias {
                account: A,
                address: "OLD@example.test",
                remove: true,
            },
        )
        .unwrap();
        assert!(!std::str::from_utf8(&removed).unwrap().contains("[alias"));
        assert_eq!(
            edit(
                source().as_bytes(),
                &Edit::Alias {
                    account: A,
                    address: "other@example.test",
                    remove: true
                }
            ),
            Err(Error::Missing)
        );
        assert_eq!(
            edit(
                source().as_bytes(),
                &Edit::Alias {
                    account: A,
                    address: "Old@example.test",
                    remove: false
                }
            ),
            Err(Error::Conflict)
        );
    }
    /// What a person can add up to is told apart, before the routes refuse it.
    #[test]
    fn a_full_table_is_named() {
        let mut text = String::new();
        for domain in 1..routing::MAX_DOMAINS {
            text.push_str(&format!("[domain \"d{domain}.test\"]\n"));
        }
        assert_eq!(full(text.as_bytes(), "more.test"), Ok(None));
        text.push_str("[domain \"last.test\"]\n");
        assert_eq!(full(text.as_bytes(), "more.test"), Ok(Some(Full::Domains)));
        assert_eq!(full(text.as_bytes(), "LAST.test"), Ok(None));
        for address in 0..routing::MAX_ALIASES {
            let known = full(text.as_bytes(), "last.test");
            assert!(address % 512 != 0 || known == Ok(None));
            text.push_str(&format!(
                "[alias \"a{address}@last.test\"]\naccount = \"{A}\"\n"
            ));
        }
        let full = full(text.as_bytes(), "last.test");
        assert_eq!(full, Ok(Some(Full::Addresses)));
    }
    #[test]
    fn a_domain_goes_with_its_last_address() {
        let domain = domain(source().as_bytes(), "more.test").unwrap();
        let add = |source: &[u8], address| {
            let (account, remove) = (A, false);
            let alias = Edit::Alias {
                account,
                address,
                remove,
            };
            edit(source, &alias).unwrap()
        };
        let one = add(&domain, "b@more.test");
        let both = add(&add(&domain, "a@More.test"), "b@more.test");
        for (address, stays) in [("a@more.test", true), ("B@more.test", false)] {
            let (account, remove) = (A, true);
            let source = if stays { &both } else { &one };
            let alias = Edit::Alias {
                account,
                address,
                remove,
            };
            let mut left = edit(source, &alias).unwrap();
            let lines = unused_domain(&left, "MORE.test").unwrap();
            assert_eq!(lines.is_none(), stays);
            left.drain(lines.unwrap_or_default());
            let mut all = Vec::new();
            domains(&left, |domain| all.push(domain.to_owned())).unwrap();
            assert_eq!(all.contains(&"more.test".to_owned()), stays, "{all:?}");
            let text = std::str::from_utf8(&left).unwrap();
            assert!(text.contains("[alias \"old@EXAMPLE.test\"]"), "{text}");
        }
    }
    #[test]
    fn postmaster_preserves_old_singleton_and_explicit_override() {
        let source = b"[server]\nhostname = \"mail.example.test\"\n";
        let output = explicit_postmaster(source, A).unwrap();
        assert!(std::str::from_utf8(&output)
            .unwrap()
            .contains(&A.to_string()));
        assert_eq!(
            explicit_postmaster(&output, AccountId::from_bytes([2; 16])).unwrap(),
            output
        );
    }
    #[test]
    fn identity_edits_preserve_owned_fields_and_remove_all_lists() {
        let id = IdentityId::from_bytes([3; 16]);
        let other = IdentityId::from_bytes([4; 16]);
        let lists = format!(
            "[identity_address \"{id}\"]\nkind = \"reply_to\"\nemail = \"reply@example.test\"\n"
        );
        let suffix = format!("[identity \"{id}\"]\naccount = \"{A}\"\nname = \"Old Sender\"\nemail = \"old@example.test\"\nreply_to = true\ntext_signature_file = \"/private/signature\"\n{lists}[identity \"{other}\"]\naccount = \"{A}\"\nname = \"Unrelated\"\nemail = \"other@example.test\"\n");
        let original = format!("{}{lists}{suffix}", source());
        let updated = edit(
            original.as_bytes(),
            &Edit::IdentityUpdate {
                account: A,
                identity: id,
                address: Some("new@example.test"),
                name: None,
            },
        )
        .unwrap();
        let text = std::str::from_utf8(&updated).unwrap();
        assert!(text.contains("name = \"Old Sender\""));
        assert!(text.contains("text_signature_file = \"/private/signature\""));
        assert!(text.contains(&lists));
        assert!(text.contains("[alias \"old@EXAMPLE.test\"]"));
        assert!(!text.contains("email = \"old@example.test\""));
        let removed = edit(
            &updated,
            &Edit::IdentityRemove {
                account: A,
                identity: id,
            },
        )
        .unwrap();
        let text = std::str::from_utf8(&removed).unwrap();
        assert!(!text.contains(&id.to_string()));
        assert!(text.contains(&other.to_string()));
        assert!(text.contains("[alias \"old@EXAMPLE.test\"]"));
        let foreign = original.replace(
            &format!("account = \"{A}\"\nname = \"Old Sender\""),
            &format!(
                "account = \"{}\"\nname = \"Old Sender\"",
                AccountId::from_bytes([8; 16])
            ),
        );
        for operation in [
            Edit::IdentityRemove {
                account: A,
                identity: id,
            },
            Edit::IdentityUpdate {
                account: A,
                identity: id,
                name: Some("wrong"),
                address: None,
            },
        ] {
            assert_eq!(edit(foreign.as_bytes(), &operation), Err(Error::Conflict));
        }
        assert_eq!(
            edit(
                original.as_bytes(),
                &Edit::IdentityAdd {
                    account: A,
                    identity: id,
                    address: "duplicate@example.test",
                    name: ""
                }
            ),
            Err(Error::Conflict)
        );
        let added = edit(
            source().as_bytes(),
            &Edit::IdentityAdd {
                account: A,
                identity: id,
                address: "sender@external.test",
                name: "",
            },
        )
        .unwrap();
        assert!(std::str::from_utf8(&added)
            .unwrap()
            .contains("sender@external.test"));
        assert_eq!(
            edit(
                &added,
                &Edit::IdentityRemove {
                    account: A,
                    identity: id
                }
            )
            .unwrap(),
            format!("{}\n", source()).as_bytes()
        );
    }

    #[test]
    fn invalid_edits_never_produce_output() {
        assert_eq!(
            edit(
                source().as_bytes(),
                &Edit::Update {
                    outbound_profile: None,
                    account: A,
                    name: Some("bad\nfield"),
                    username: None
                }
            ),
            Err(Error::Invalid)
        );
        assert_eq!(
            edit(
                source().as_bytes(),
                &Edit::Update {
                    outbound_profile: None,
                    account: AccountId::from_bytes([2; 16]),
                    name: Some("new"),
                    username: None
                }
            ),
            Err(Error::Missing)
        );
    }
}
