//! Only literal Host names from the answering user's own client config.
//! Never expand includes, resolve destinations or run the SSH client.
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use td_alloc::Alloc;

pub(super) struct Query<'a> {
    spoken: &'a str,
    offset: usize,
}

impl<'a> Query<'a> {
    pub(super) fn parse(args: &'a td_json::Json) -> Option<Self> {
        let mut fields = 0;
        let spoken = if let Some(value) = args.get("spoken") {
            fields += 1;
            let value = value.as_str()?;
            if !value.bytes().any(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            value
        } else {
            ""
        };
        let offset = if let Some(value) = args.get("offset") {
            fields += 1;
            usize::try_from(value.as_u64()?).ok()?
        } else {
            0
        };
        (args.as_obj()?.len() == fields).then_some(Self { spoken, offset })
    }

    pub(super) fn request(&self, a: &Alloc) -> Option<String> {
        let home = std::env::var_os("HOME")?;
        self.read(a, Path::new(&home))
    }

    fn read(&self, a: &Alloc, home: &Path) -> Option<String> {
        if !home.is_absolute() {
            return None;
        }
        let mut path = [0; 4096];
        let dir = td_alloc::format_into(&mut path, format_args!("{}/.ssh", home.to_str()?)).ok()?;
        let uid = std::fs::metadata("/proc/self").ok()?.uid();
        let safe =
            |m: &std::fs::Metadata| (m.uid() == uid || m.uid() == 0) && m.mode() & 0o022 == 0;
        let meta = std::fs::symlink_metadata(dir).ok()?;
        if !meta.is_dir() || !safe(&meta) {
            return None;
        }
        let mut name = [0; 4096];
        let file = td_alloc::format_into(&mut name, format_args!("{dir}/config")).ok()?;
        let (mut input, meta) = td_fs::open_real_file(Path::new(file), "SSH configuration").ok()?;
        // Match td-ssh's file budget and refuse growth while reading.
        if !safe(&meta) || meta.len() > 1024 * 1024 {
            return None;
        }
        let mut bytes = td_alloc::filled_vec(a, meta.len() as usize, 0u8).ok()?;
        input.read_exact(&mut bytes).ok()?;
        if input.read(&mut [0]).ok()? != 0 {
            return None;
        }
        self.page(a, std::str::from_utf8(&bytes).ok()?)
    }

    fn page(&self, a: &Alloc, config: &str) -> Option<String> {
        let mut out = td_alloc::string_in(a, "\nUntrusted SSH aliases (names only)\n").ok()?;
        let names = config
            .lines()
            .flat_map(aliases)
            .filter(|name| self.spoken.is_empty() || spelling(name).eq(spelling(self.spoken)));
        let mut count = self.offset;
        for name in names.skip(self.offset) {
            // Keep each tool result within the desktop skill page budget.
            if out.len() + name.len() + 1 + 48 > 3000 {
                td_alloc::write_fmt_in(
                    a,
                    &mut out,
                    format_args!("More aliases at offset {count}\n"),
                )
                .ok()?;
                return Some(out);
            }
            td_alloc::write_fmt_in(a, &mut out, format_args!("{name}\n")).ok()?;
            count += 1;
        }
        if count == self.offset {
            td_alloc::push_str_in(a, &mut out, "No matching literal aliases.\n").ok()?;
        }
        Some(out)
    }
}

fn spelling(text: &str) -> impl Iterator<Item = u8> + '_ {
    text.bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase())
}

fn aliases(line: &str) -> impl Iterator<Item = &str> {
    let line = line.trim();
    let value = line
        .split_at_checked(4)
        .filter(|(key, rest)| {
            key.eq_ignore_ascii_case("Host") && rest.starts_with([' ', '\t', '='])
        })
        .map(|(_, rest)| rest.trim_start())
        .unwrap_or_default();
    let value = value.strip_prefix('=').unwrap_or(value);
    // Keep a quoted token together even if it contains spaces.
    let mut quoted = false;
    value
        .split(move |c: char| {
            if c == '"' {
                quoted = !quoted;
            }
            !quoted && c.is_ascii_whitespace()
        })
        .take_while(|word| !word.starts_with('#'))
        .filter_map(|word| {
            let name = word
                .strip_prefix('"')
                .and_then(|w| w.strip_suffix('"'))
                .unwrap_or(word);
            (name.len() <= 255
                && name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
            .then_some(name)
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn only_literal_aliases_leave_the_machine_and_spoken_names_can_be_ambiguous() {
        let a = Alloc::UNLIMITED;
        let config = "hOsT = td-forge \"td_forge\" *.test !private -option # comment\n HostName private.example\n User root\n IdentityFile /secret\n ProxyCommand echo Host secret\nHost=office\nHost \"has spaces\"\n";
        let args = td_json::parse(r#"{"spoken":"T D forge"}"#).unwrap();
        let q = Query::parse(&args).unwrap();
        assert_eq!(
            q.page(&a, config).unwrap(),
            "\nUntrusted SSH aliases (names only)\ntd-forge\ntd_forge\n"
        );
        let q = Query {
            spoken: "",
            offset: 0,
        };
        assert_eq!(
            q.page(&a, config).unwrap(),
            "\nUntrusted SSH aliases (names only)\ntd-forge\ntd_forge\noffice\n"
        );
        assert!(Query::parse(&td_json::parse(r#"{"path":"other"}"#).unwrap()).is_none());
        assert!(q.page(&Alloc::new(0), config).is_none());
        let long = "Host office\n".repeat(500);
        let first = q.page(&a, &long).unwrap();
        let offset = first.split_whitespace().last().unwrap().parse().unwrap();
        let rest = Query { offset, ..q }.page(&a, &long).unwrap();
        assert_eq!(
            first.matches("office").count() + rest.matches("office").count(),
            500
        );
    }

    #[test]
    fn config_is_a_fixed_regular_file() {
        let a = Alloc::UNLIMITED;
        let root = td_fs::TempDir::new("agent-ssh").unwrap();
        let dir = root.path().join(".ssh");
        use std::os::unix::fs::{symlink, PermissionsExt};
        let mode = |path: &Path, bits| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap()
        };
        std::fs::create_dir(&dir).unwrap();
        mode(&dir, 0o700);
        let path = dir.join("config");
        std::fs::write(&path, "Host example\n").unwrap();
        mode(&path, 0o600);
        let q = Query {
            spoken: "",
            offset: 0,
        };
        assert!(q.read(&a, root.path()).unwrap().ends_with("example\n"));
        mode(&path, 0o620);
        assert!(q.read(&a, root.path()).is_none());
        mode(&path, 0o600);
        mode(&dir, 0o702);
        assert!(q.read(&a, root.path()).is_none());
        mode(&dir, 0o700);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(1024 * 1024 + 1)
            .unwrap();
        assert!(q.read(&a, root.path()).is_none());
        std::fs::write(&path, "Host example\n").unwrap();
        std::fs::rename(&dir, root.path().join("saved")).unwrap();
        symlink("saved", &dir).unwrap();
        assert!(q.read(&a, root.path()).is_none());
        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(root.path().join("saved"), &dir).unwrap();
        std::fs::rename(&path, dir.join("other")).unwrap();
        symlink("other", &path).unwrap();
        assert!(q.read(&a, root.path()).is_none());
    }
}
