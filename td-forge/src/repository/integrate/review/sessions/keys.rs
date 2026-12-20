//! Read-only public fingerprints for the authenticated integrator.
use super::*;
use crate::appliance::inventory::{List, Source};
use crate::keys::{delegation, Key};

fn fingerprint(
    page: &mut Page<'_, impl Reservations>,
    title: &str,
    name: &str,
    digest: &Digest32,
) -> Render {
    let mut encoded = [0; 44];
    let value = webauthn::base64(digest, &mut encoded).ok_or(Error::Limit)?;
    page.text("<article class=\"key\"><div><strong>")?;
    page.escape(title.as_bytes(), false)?;
    page.text("</strong>")?;
    if !name.is_empty() {
        page.text(" · <bdi>")?;
        page.review_text(name.as_bytes(), false)?;
        page.text("</bdi>")?;
    }
    page.markup(format_args!(
        "</div><code>SHA256:{}</code></article>",
        value.trim_end_matches('=')
    ))
}

struct Entry<'a> {
    title: &'a str,
    name: &'a str,
    digest: Digest32,
}

fn ssh(source: Source, line: &str) -> Option<Entry<'_>> {
    let (title, mut name, key) = match source {
        Source::Operators => (
            "Operator",
            "",
            line.strip_prefix("restrict,command=\"operator\" ")?,
        ),
        Source::Publisher(slot) => ("Publish", slot, line),
        Source::Hosts => {
            let (host, key) = line.split_once(' ')?;
            if host.is_empty()
                || !host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b))
            {
                return None;
            }
            ("Pinned host", host, key)
        }
        Source::Server => ("Forge host", "", line),
    };
    let mut fields = key.split_ascii_whitespace();
    if fields.next()? != "ssh-ed25519" {
        return None;
    }
    let raw = fields.next()?;
    let mut blob = [0; 51];
    if td_encoding::from_base64_into(raw.as_bytes(), &mut blob)? != blob.len()
        || !blob.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20")
    {
        return None;
    }
    if let Some((_, comment)) = key.split_once(raw) {
        let comment = comment.trim_ascii();
        if matches!(source, Source::Operators)
            && comment.len() <= 256
            && comment.bytes().all(|b| (32..127).contains(&b))
        {
            name = comment;
        }
    }
    Some(Entry {
        title,
        name,
        digest: Sha256::digest(&blob),
    })
}

fn list(
    page: &mut Page<'_, impl Reservations>,
    source: Source,
    input: io::Result<List<'_>>,
) -> Render {
    let text = match input {
        Ok(List::Text(text)) => text,
        Ok(List::Local) => return page.text("<p>Local repository. No SSH key required.</p>"),
        Err(_) => return page.text("<p>Key list unavailable.</p>"),
    };
    if matches!(source, Source::Hosts) && text.trim_end() == "local" {
        return page.text("<p>Local publishing. No remote hosts pinned.</p>");
    }
    if text.is_empty() {
        return page.text("<p>No configured keys.</p>");
    }
    for (i, line) in text.lines().enumerate() {
        if let Some(entry) = ssh(source, line) {
            fingerprint(page, entry.title, entry.name, &entry.digest)?;
        } else {
            page.markup(format_args!(
                "<p>Cannot identify key on line {}.</p>",
                i + 1
            ))?;
        }
    }
    Ok(())
}

// One delegated key from the store: its role's title and name, the
// operator's label and the fingerprint. Never the key or a grant.
fn delegated(page: &mut Page<'_, impl Reservations>, role: &str, key: Key, label: &str) -> Render {
    let Some((title, name)) = delegation(role) else {
        return page.text("<p>Cannot identify a stored role.</p>");
    };
    fingerprint(page, title, name, &key.digest())?;
    if !label.is_empty() {
        page.text("<p class=\"label\">Label <bdi>")?;
        page.review_text(label.as_bytes(), false)?;
        page.text("</bdi></p>")?;
    }
    Ok(())
}

fn delegates(page: &mut Page<'_, impl Reservations>) -> Render {
    let mut count = 0;
    let listed = crate::repository::keys::each_key(|role, key, label| {
        count += 1;
        Ok(delegated(page, role, key, label)?)
    });
    match listed {
        // A page that ran out of room stops; only the store being
        // unreachable reads as an unavailable list.
        Err(Failure::Pack(e)) => Err(e),
        Err(_) => page.text("<p>Key list unavailable.</p>"),
        Ok(()) if count == 0 => page.text("<p>No configured keys.</p>"),
        Ok(()) => Ok(()),
    }
}

pub(in super::super) fn inventory(
    page: &mut Page<'_, impl Reservations>,
    sessions: &Mutex<Sessions>,
) -> Result<(), Failure> {
    let (appliance, passkeys) = {
        let table = sessions.lock().map_err(|_| invalid())?;
        (
            table.appliance,
            table.passkeys.as_ref().map(|p| p.store.fingerprints()),
        )
    };
    page.text("<div class=\"row\"><h1>Keys</h1><a href=\"?keys\">Refresh</a></div><p>Compare the full SHA-256 fingerprints before changing access. Key changes require SSH or server administration.</p>")?;
    page.text("<h2>Review passkeys</h2>")?;
    match passkeys {
        None => page.text("<p>Passkey sign-in is disabled.</p>")?,
        Some(Err(_)) => page.text("<p>Passkey list unavailable.</p>")?,
        Some(Ok(keys)) => {
            if keys.iter().all(Option::is_none) {
                page.text("<p>No registered passkeys.</p>")?;
            }
            for digest in keys.iter().flatten() {
                fingerprint(page, "Review and land", "P-256", digest)?;
            }
            page.text("<details><summary>Manage passkeys</summary>")?;
            if appliance {
                page.text("<p>Use the operator SSH connection. Register a new passkey with <code>register-passkey CODE</code>. Run <code>revoke-review</code> to end all sessions and cancel pending requests. <code>revoke-passkeys</code> also removes every registered passkey.</p>")?;
            } else {
                page.text("<p>As the handler user, run <code>td-forge register-passkey RUN CODE</code> to register a new passkey. Run <code>td-forge revoke-review RUN</code> to end all sessions and cancel pending requests. <code>td-forge revoke-passkeys RUN</code> also removes every registered passkey. Replace RUN with the private review runtime directory.</p>")?;
            }
            page.text("</details>")?;
        }
    }
    if !appliance {
        return Ok(());
    }
    page.text("<h2>SSH operators</h2><p>Manage access, approve reviews and land changes. Labels come from key comments.</p>")?;
    let mut buf = [0; 65537];
    let mut show =
        |page: &mut Page<'_, _>, source: Source| list(page, source, source.load(&mut buf));
    show(page, Source::Operators)?;
    page.text("<h2>Delegated SSH access</h2><p>Delegated keys from the forge database. Agent grants and builder availability can further restrict access.</p>")?;
    delegates(page)?;
    page.text("<details><summary>Rotate SSH access</summary><p>Check a public key with <code>ssh-keygen -lf KEY.pub</code>. Over the operator SSH connection, <code>add-key ROLE KEY [LABEL]</code> delegates one key and <code>remove-key KEY</code> or <code>remove-key SHA256:FINGERPRINT</code> revokes one; <code>list-keys</code> prints them. Each change is one transaction and rewrites the forge's key file. Operator keys are provisioned separately on the server.</p></details>")?;
    page.text("<h2>Publishing</h2><p>Compare these keys with the write grants on each destination. A configured key alone does not enable publishing.</p><h3>Primary</h3>")?;
    show(page, Source::Publisher("primary"))?;
    page.text("<h3>Backup</h3>")?;
    show(page, Source::Publisher("backup"))?;
    page.text("<h2>SSH host identities</h2><p>The forge identifies itself to clients. Pinned hosts identify remote servers to the publisher.</p>")?;
    show(page, Source::Server)?;
    show(page, Source::Hosts)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";

    #[test]
    fn display_labels_and_ssh_keygen_fingerprints_without_binding_material() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut page = Page {
            admission: &admission,
            body: Vec::new(),
        };
        let commands = format!("restrict,command=\"agent alice 2.NEVER\" {KEY}\nrestrict,command=\"backup\" {KEY}\nrestrict,command=\"builder laptop\" {KEY}\n");
        delegated(&mut page, "agent alice", Key([1; 32]), "t14s@desk").unwrap();
        delegated(&mut page, "backup", Key([1; 32]), "").unwrap();
        delegated(&mut page, "builder laptop", Key([1; 32]), "").unwrap();
        delegated(&mut page, "agent alice 2.NEVER", Key([1; 32]), "").unwrap();
        let op = format!("restrict,command=\"operator\" {KEY} <admin>");
        list(&mut page, Source::Operators, Ok(List::Text(&op))).unwrap();
        list(&mut page, Source::Server, Ok(List::Text(KEY))).unwrap();
        list(&mut page, Source::Publisher("primary"), Ok(List::Text(KEY))).unwrap();
        let pin = format!("git.example   {}", KEY.replace(' ', "\t "));
        list(&mut page, Source::Hosts, Ok(List::Text(&pin))).unwrap();
        list(&mut page, Source::Hosts, Ok(List::Text("local\n"))).unwrap();
        let html = std::str::from_utf8(&page.body).unwrap();
        assert!(html.contains("No remote hosts pinned"));
        assert_eq!(html.matches("Cannot identify").count(), 1);
        assert_eq!(
            html.matches("SHA256:RXm/ruZ0eTzRXKwi1AQEDynB0VgHQ2ac9KPSFdf/YnA")
                .count(),
            7
        );
        for text in [
            "Agent",
            "alice",
            "Backup export",
            "Ready builder",
            "laptop",
            "&lt;admin&gt;",
            "Forge host",
            "primary",
            "git.example",
            "t14s@desk",
        ] {
            assert!(html.contains(text), "{text}");
        }
        for text in ["NEVER", "AAAAC3", "<admin>", "restrict,command"] {
            assert!(!html.contains(text));
        }
        assert!(ssh(Source::Operators, &commands).is_none());
        assert!(ssh(Source::Server, &KEY.replace("AAAAC3", "AAAAA3")).is_none());
        assert!(ssh(Source::Server, "ssh-ed25519 AAAA").is_none());
    }
}
