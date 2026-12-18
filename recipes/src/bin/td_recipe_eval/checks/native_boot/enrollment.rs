//! Public forge enrollment grammar shared by server-image and td-infra.
use super::encoding::from_base64_into;

pub(crate) const KEY_TYPE: &str = "ssh-ed25519";
pub(super) const MAX_KEYS: usize = 64;
pub(super) const MAX_COMMENT: usize = 256;

/// Deduplicate by key material within one grant, keeping the first comment.
pub(super) fn key_lines(text: &str) -> Result<impl ExactSizeIterator<Item = &str>, &'static str> {
    let mut entries = [("", ""); MAX_KEYS];
    let mut count = 0;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let blob = key_blob(line)?;
        if !entries.iter().take(count).any(|(old, _)| *old == blob) {
            *entries.get_mut(count).ok_or("too many keys in role")? = (blob, line);
            count += 1;
        }
    }
    if count == 0 {
        return Err("expected at least one Ed25519 public key");
    }
    Ok(entries.into_iter().take(count).map(|(_, line)| line))
}

pub(super) fn key_blob(line: &str) -> Result<&str, &'static str> {
    let mut fields = line.split_ascii_whitespace();
    if fields.next() != Some(KEY_TYPE) {
        return Err("expected ssh-ed25519 without options");
    }
    let blob = fields.next().ok_or("the key has no base64 blob")?;
    let mut bytes = [0; 51];
    if from_base64_into(blob.as_bytes(), &mut bytes) != Some(bytes.len())
        || !bytes.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20")
    {
        return Err("expected one canonical 51-byte ssh-ed25519 blob");
    }
    let mut length = 0usize;
    for word in fields {
        length = length
            .saturating_add(usize::from(length != 0))
            .saturating_add(word.len());
        if length > MAX_COMMENT || !word.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err("the key comment must be printable ASCII of at most 256 bytes");
        }
    }
    Ok(blob)
}

pub(super) fn destinations(primary: &str, backup: &str, hosts: &str) -> Result<(), &'static str> {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    let valid = |name: &str| {
        name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.bytes().all(safe)
    };
    for peer in [primary, backup] {
        if peer.trim_end().len() >= 1024 || peer.lines().count() != 1 || !peer.trim_end().is_ascii()
        {
            return Err("expected one forge destination per file");
        }
        if matches!(peer.trim_end(), "local sha1" | "local sha256") {
            continue;
        }
        let (remote, repo) = peer
            .trim_end()
            .split_once(' ')
            .ok_or("expected HOST REPOSITORY")?;
        let host = match remote.split_once('@') {
            Some((user, host)) if valid(user) => host,
            Some(_) => return Err("invalid SSH user"),
            None => remote,
        };
        if !valid(host)
            || repo.is_empty()
            || repo.starts_with('-')
            || !repo.bytes().all(|b| safe(b) || b == b'/')
            || !hosts.lines().any(|line| {
                line.split_once(' ')
                    .is_some_and(|(name, key)| name == host && key_blob(key).is_ok())
            })
        {
            return Err("expected a pinned SSH peer and a literal repository path");
        }
    }
    if hosts.is_empty() {
        return Err("missing forge host pins");
    }
    if hosts.trim_end() != "local" {
        for line in hosts.lines() {
            let (host, key) = line
                .split_once(' ')
                .ok_or("expected HOST ssh-ed25519 KEY")?;
            if !valid(host) {
                return Err("invalid pinned hostname");
            }
            key_blob(key)?;
        }
    }
    Ok(())
}

pub(super) fn web_host(line: &str) -> Result<(&str, bool), &'static str> {
    let mut words = line.strip_suffix('\n').unwrap_or(line).split(' ');
    let (
        Some(host),
        Some(email),
        Some(directory),
        Some(mode @ ("--accept-terms" | "--defer-acme")),
        None,
    ) = (
        words.next(),
        words.next(),
        words.next(),
        words.next(),
        words.next(),
    )
    else {
        return Err("expected HOST EMAIL DIRECTORY_URL --accept-terms|--defer-acme");
    };
    if line.len() > 2047
        || [host, email, directory]
            .iter()
            .any(|field| field.is_empty() || !field.bytes().all(|b| b.is_ascii_graphic()))
        || host.len() > 253
        || !host.contains('.')
        || host.split('.').any(|s| {
            s.is_empty()
                || s.len() > 63
                || s.starts_with('-')
                || s.ends_with('-')
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        || !email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty() && !domain.is_empty() && !domain.contains('@')
        })
        || !directory.strip_prefix("https://").is_some_and(|url| {
            !url.starts_with('/') && !url.is_empty() && !url.contains(['@', '#'])
        })
    {
        return Err("expected a lowercase hostname, contact email and public HTTPS ACME directory");
    }
    Ok((host, mode == "--defer-acme"))
}
