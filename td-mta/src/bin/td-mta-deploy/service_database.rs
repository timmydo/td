//! Provision and qualify the five PostgreSQL logins on the private trial cluster.
use crate::{
    common::{child_in, fmt_in, owned_in, random_hex_in, require, Host},
    R,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use td_alloc::Alloc;
use td_json::Json;
pub const ROLES: &[&str] = &["frontend", "receive", "relay", "migadu", "acme"];
pub const VAULT: &str = "/var/lib/td-mta-operator/service-passwords.json";
pub struct Passwords([String; ROLES.len()]);
impl Passwords {
    pub fn get(&self, role: &str) -> Option<&str> {
        self.0
            .get(ROLES.iter().position(|&name| name == role)?)
            .map(String::as_str)
    }
    fn new(admission: &Alloc) -> R<Self> {
        let mut values = [const { String::new() }; ROLES.len()];
        for value in &mut values {
            *value = random_hex_in(admission, 32)?;
        }
        Self::validate(&values)?;
        Ok(Self(values))
    }
    fn read(admission: &Alloc, path: &Path, owner: u32) -> R<Self> {
        let (mut file, meta) = td_fs::open_real_file(path, "service credential vault")?;
        let mut data = [0u8; 4096];
        require(
            meta.uid() == owner
                && meta.mode() & 0o7777 == 0o600
                && meta.nlink() == 1
                && meta.len() <= data.len() as u64,
            "invalid service credential vault",
        )?;
        let bytes = data
            .get_mut(..usize::try_from(meta.len())?)
            .ok_or("vault size")?;
        file.read_exact(bytes)?;
        require(file.read(&mut [0])? == 0, "credential vault changed")?;
        let mut tokens = [td_json::arena::Token::EMPTY; 1 + 2 * ROLES.len()];
        let limits = td_json::arena::ParseLimits {
            max_bytes: 4096,
            max_depth: 1,
            max_tokens: tokens.len(),
        };
        let document = td_json::arena::parse(bytes, &mut tokens, limits)
            .map_err(|_| "invalid service credential vault")?;
        let root = document.root();
        require(
            root.as_object().is_some_and(|obj| obj.len() == ROLES.len()),
            "invalid credential vault",
        )?;
        let mut borrowed = [""; ROLES.len()];
        for (slot, &role) in borrowed.iter_mut().zip(ROLES) {
            *slot = root
                .get(role)
                .and_then(|v| v.as_str())
                .ok_or("missing service password")?;
        }
        Self::validate(&borrowed)?;
        let mut values = [const { String::new() }; ROLES.len()];
        for (value, pass) in values.iter_mut().zip(borrowed) {
            *value = td_alloc::string_in(admission, pass)?;
        }
        Ok(Self(values))
    }
    fn write(&self, out: &mut impl Write) -> R<()> {
        out.write_all(b"{")?;
        for (i, (role, pass)) in ROLES.iter().zip(&self.0).enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            write!(out, "\"{role}\":\"{pass}\"")?;
        }
        out.write_all(b"}")?;
        Ok(())
    }
    fn validate(values: &[impl AsRef<str>; ROLES.len()]) -> R<()> {
        for (i, value) in values.iter().enumerate() {
            let pass = value.as_ref();
            require(
                pass.len() == 64
                    && pass
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    && !values.iter().take(i).any(|other| other.as_ref() == pass),
                "invalid service password",
            )?;
        }
        Ok(())
    }
}
pub fn passwords(admission: &Alloc, create: bool) -> R<Passwords> {
    passwords_at(admission, Path::new(VAULT), 0, create)
}
fn passwords_at(admission: &Alloc, path: &Path, owner: u32, create: bool) -> R<Passwords> {
    let parent = path.parent().ok_or("vault parent")?;
    let missing = match fs::symlink_metadata(path) {
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error.into()),
    };
    if create && missing {
        let values = Passwords::new(admission)?;
        let pending = crate::common::staged_path(admission, parent, ".passwords-")?;
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        let result = (|| -> R<Passwords> {
            out.set_permissions(fs::Permissions::from_mode(0o600))?;
            values.write(&mut out)?;
            out.sync_all()?;
            let stored = Passwords::read(admission, &pending, owner)?;
            // The production activation lock serializes vault creation. A
            // rename never leaves the final vault sharing a temporary inode.
            fs::rename(&pending, path)?;
            File::open(parent)?.sync_all()?;
            Ok(stored)
        })();
        if result.is_err() {
            let _ = fs::remove_file(pending);
        }
        return result;
    }
    Passwords::read(admission, path, owner)
}
pub fn create_logins(host: &Host, psql: &Path, args: &[&str], values: &Passwords) -> R<()> {
    let admission = host.admission();
    // libpq generates the salted SCRAM verifier on the client. With no
    // controlling terminal, psql reads both password prompts from stdin.
    match File::open("/dev/tty") {
        Ok(_) => return Err("service password provisioning requires a detached supervisor".into()),
        // Linux returns ENXIO for /dev/tty in a detached systemd service.
        Err(error)
            if error.raw_os_error() == Some(6) || error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut cmd = host.cmd(psql);
    cmd.args(args).args([
        "-c",
        "BEGIN",
        "-c",
        "SET LOCAL password_encryption='scram-sha-256'",
    ]);
    let mut input = String::new();
    for &role in ROLES {
        let password = values.get(role).ok_or("missing role password")?;
        let create = fmt_in(
            admission,
            format_args!(
                "CREATE ROLE td_mta_{role} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE
             NOINHERIT NOREPLICATION NOBYPASSRLS"
            ),
        )?;
        let password_command = fmt_in(admission, format_args!("\\password td_mta_{role}"))?;
        let connect = fmt_in(
            admission,
            format_args!("GRANT CONNECT ON DATABASE td_mta TO td_mta_{role}"),
        )?;
        cmd.args(["-c", &create, "-c", &password_command, "-c", &connect]);
        for _ in 0..2 {
            td_alloc::push_str_in(admission, &mut input, password)?;
            td_alloc::push_str_in(admission, &mut input, "\n")?;
        }
    }
    cmd.args([
        "-c",
        "ALTER ROLE td_mta_frontend IN DATABASE td_mta SET random_page_cost=2",
        "-c",
        "COMMIT",
    ]);
    host.exec(&mut cmd, input.as_bytes(), Duration::from_secs(40), true)?;
    Ok(())
}
pub fn hba_rules(admission: &Alloc) -> R<String> {
    let mut s = String::new();
    for &role in ROLES {
        td_alloc::write_fmt_in(
            admission,
            &mut s,
            format_args!("local td_mta td_mta_{role} scram-sha-256\n"),
        )?;
    }
    Ok(s)
}
pub fn private_hba(admission: &Alloc, persistent: &Path) -> R<String> {
    let p = persistent.to_str().ok_or("invalid HBA pathname")?;
    require(
        persistent.is_absolute() && !p.contains(['"', '\r', '\n', '\\']),
        "invalid HBA include",
    )?;
    fmt_in(
        admission,
        format_args!("local td_mta setup_admin peer map=trial\ninclude \"{p}\"\n"),
    )
}
fn ident(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
fn privileges(mut text: &str) -> bool {
    loop {
        let Some(after) = ["SELECT", "INSERT", "UPDATE", "DELETE"]
            .iter()
            .find_map(|v| text.strip_prefix(v))
        else {
            return false;
        };
        text = after;
        if let Some(columns) = text.strip_prefix(" (") {
            let Some((list, end)) = columns.split_once(')') else {
                return false;
            };
            let mut names = list.split(',');
            if !names.next().is_some_and(ident)
                || !names.all(|c| ident(c.strip_prefix(' ').unwrap_or(c)))
            {
                return false;
            }
            text = end;
        }
        if text.is_empty() {
            return true;
        }
        let Some(next) = text.strip_prefix(", ") else {
            return false;
        };
        text = next;
    }
}
pub fn grant_sql(admission: &Alloc, plan: &Json) -> R<String> {
    require(
        plan.as_obj().is_some_and(|o| o.len() == ROLES.len()),
        "service grant roles",
    )?;
    let mut sql = owned_in(admission, "BEGIN;\n")?;
    for &role in ROLES {
        let grants = plan
            .get(role)
            .and_then(Json::as_obj)
            .filter(|t| !t.is_empty())
            .ok_or("missing service grants")?;
        td_alloc::write_fmt_in(
            admission,
            &mut sql,
            format_args!(
                "GRANT USAGE ON SCHEMA td_mta TO td_mta_{role};\n\
             REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA td_mta FROM td_mta_{role};\n"
            ),
        )?;
        for (table, grant) in grants {
            let p = grant.as_str().ok_or("nil service grant")?;
            require(ident(table) && privileges(p), "invalid service grant")?;
            td_alloc::write_fmt_in(
                admission,
                &mut sql,
                format_args!("GRANT {p} ON TABLE td_mta.{table} TO td_mta_{role};\n"),
            )?;
        }
        if role != "acme" {
            td_alloc::write_fmt_in(
                admission,
                &mut sql,
                format_args!(
                    "GRANT USAGE ON SCHEMA td_mta_service TO td_mta_{role};\n\
                 GRANT SELECT ON td_mta_service.materials, td_mta_service.material_chunks, \
                 td_mta_service.active_certificates TO td_mta_{role};\n"
                ),
            )?;
        }
    }
    td_alloc::push_str_in(admission, &mut sql, "COMMIT;\n")?;
    Ok(sql)
}
pub fn add_hba(admission: &Alloc, path: &Path) -> R<()> {
    let (mut f, m) = td_fs::open_real_file(path, "private candidate HBA")?;
    require(m.len() <= 1024 * 1024, "unexpected HBA size")?;
    let mut bytes = td_alloc::filled_vec(admission, usize::try_from(m.len())?, 0)?;
    f.read_exact(&mut bytes)?;
    require(f.read(&mut [0u8; 1])? == 0, "candidate HBA changed")?;
    let rules = hba_rules(admission)?;
    if bytes.starts_with(rules.as_bytes()) {
        return Ok(());
    }
    let parent = path.parent().ok_or("HBA parent")?;
    let tmp = child_in(
        admission,
        parent,
        &fmt_in(
            admission,
            format_args!(".hba-{}", random_hex_in(admission, 12)?),
        )?,
    )?;
    let mut out = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> R<()> {
        std::os::unix::fs::fchown(&out, Some(m.uid()), Some(m.gid()))?;
        out.set_permissions(fs::Permissions::from_mode(m.mode() & 0o7777))?;
        out.write_all(rules.as_bytes())?;
        out.write_all(&bytes)?;
        out.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn vault_creation_and_existing_reads_respect_admission_and_preserve_operator_files() -> R<()> {
        let tmp = td_fs::TempDir::new("mail-service-vault")?;
        let path = tmp.path().join("service-passwords.json");
        let sentinel = tmp.path().join(".passwords-operator");
        fs::write(&sentinel, b"operator")?;
        let owner = fs::metadata(tmp.path())?.uid();
        let generated = crate::tests::admitted(|admission| {
            passwords_at(admission, &path, owner, true).inspect_err(|_| {
                assert!(!path.exists());
                assert_eq!(fs::read_dir(tmp.path()).map(Iterator::count).ok(), Some(1));
            })
        });
        let meta = fs::metadata(&path)?;
        assert_eq!(
            (meta.uid(), meta.mode() & 0o7777, meta.nlink()),
            (owner, 0o600, 1)
        );
        let original = fs::read(&path)?;
        let mut encoded = Vec::new();
        generated.write(&mut encoded)?;
        assert_eq!(original, encoded);
        for create in [false, true] {
            for attempts in 0..ROLES.len() {
                let result = passwords_at(&Alloc::new(attempts), &path, owner, create);
                assert!(result.is_err_and(|e| crate::common::allocation_error(&*e)));
                assert_eq!(fs::metadata(&path)?.ino(), meta.ino());
                assert_eq!(fs::read_dir(tmp.path())?.count(), 2);
            }
            let read = td_alloc::with_reservation_limit(0, || {
                passwords_at(&Alloc::new(ROLES.len()), &path, owner, create)
            })?;
            assert!(ROLES.iter().all(|r| generated.get(r) == read.get(r)));
        }
        assert!(
            passwords_at(&Alloc::new(0), &path, owner.wrapping_add(1), false)
                .is_err_and(|e| !crate::common::allocation_error(&*e))
        );
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read(&sentinel)?, b"operator");
        Ok(())
    }

    #[test]
    fn vault_rejects_aliased_files_and_invalid_role_sets() -> R<()> {
        let tmp = td_fs::TempDir::new("mail-invalid-vault")?;
        let path = tmp.path().join("vault");
        let link = tmp.path().join("link");
        let owner = fs::metadata(tmp.path())?.uid();
        let admission = Alloc::UNLIMITED;
        let _ = passwords_at(&admission, &path, owner, true)?;
        let bytes = fs::read(&path)?;
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(passwords_at(&admission, &link, owner, true).is_err());
        fs::remove_file(&link)?;
        fs::hard_link(&path, &link)?;
        assert!(passwords_at(&admission, &path, owner, true).is_err());
        fs::remove_file(link)?;
        assert_eq!(fs::read(&path)?, bytes);
        let source = String::from_utf8(bytes)?;
        let parsed = td_json::parse(&source)?;
        let frontend = parsed
            .get("frontend")
            .and_then(Json::as_str)
            .ok_or("fixture password")?;
        let relay = parsed
            .get("relay")
            .and_then(Json::as_str)
            .ok_or("fixture password")?;
        for invalid in [
            source.replace("frontend", "extra"),
            source.replace("frontend", "relay"),
            source.replace(frontend, relay),
            source.replace(frontend, "BAD"),
        ] {
            fs::write(&path, &invalid)?;
            let error = passwords_at(&Alloc::new(0), &path, owner, true)
                .err()
                .ok_or("invalid vault accepted")?;
            assert!(!crate::common::allocation_error(&*error), "{error}");
            assert_eq!(fs::read_to_string(&path)?, invalid);
        }
        Ok(())
    }

    #[test]
    fn accepts_only_the_native_table_and_column_grant_language() {
        for v in [
            "SELECT",
            "SELECT, INSERT, UPDATE (account,id), DELETE",
            "SELECT (x, y)",
        ] {
            assert!(privileges(v));
        }
        for v in [
            "SELECT ()",
            "UPDATE (a);DELETE",
            "SELECT;",
            "SELECT, ",
            "UPDATE (a.b)",
            "SELECT (a,  b)",
            "SELECT ( a)",
            "EXECUTE",
        ] {
            assert!(!privileges(v));
        }
    }
}

#[cfg(test)]
#[path = "tests/service_database_pg.rs"]
mod postgres_test;
