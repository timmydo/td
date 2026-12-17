//! Named desired layouts. No argv, terminal contents or browser session state.
use super::{copy, err, lock, A};
use crate::workspace_slot::{io_error, joined_in};
use std::path::Path;
use td_alloc::write_fmt_in;

const FILE: &str = "desktop-profiles";
const HELP: &str = "profile list | save NAME 1 grid [url];2 grid | show, restore or remove NAME";
fn named(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn valid(plan: &str) -> bool {
    let mut seen = 0u16;
    plan.len() <= 1800
        && plan.split(';').all(|row| {
            let row = row.trim_matches(' ');
            if !crate::screen::layout_valid(row) {
                return false;
            }
            let Some(n) = row.split_once(' ').and_then(|(n, _)| n.parse::<u8>().ok()) else {
                return false;
            };
            let bit = 1u16 << n;
            if seen & bit != 0 {
                return false;
            }
            seen |= bit;
            true
        })
}

pub(crate) fn run(root: &Path, line: &str) -> Result<String, String> {
    let _guard = lock(root)?;
    let (verb, arg) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
    let (name, plan) = arg.split_once(' ').unwrap_or((arg, ""));
    if !matches!((verb, arg), ("list", ""))
        && (!named(name)
            || !matches!(verb, "show" | "save" | "remove")
            || (if verb == "save" {
                !valid(plan)
            } else {
                !plan.is_empty()
            }))
    {
        return Err(err(HELP));
    }
    let path = joined_in(&A, root, FILE).map_err(|e| io_error(&A, e))?;
    let bytes = match crate::store::read_bounded(&path, 65536) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(io_error(&A, e)),
    };
    let invalid = || err("Invalid desktop profiles.");
    let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    let mut out = String::new();
    let mut found = None;
    let mut count = 0;
    let mut names = [None; 32];
    for row in text.lines() {
        let (key, spec) = row.split_once(' ').ok_or_else(invalid)?;
        if !named(key) || !valid(spec) || names.contains(&Some(key)) {
            return Err(invalid());
        }
        *names.get_mut(count).ok_or_else(invalid)? = Some(key);
        count += 1;
        if key == name {
            found = Some(spec);
            continue;
        }
        if verb == "list" {
            write_fmt_in(&A, &mut out, format_args!("{key}\n")).map_err(|_| String::new())?
        } else {
            write_fmt_in(&A, &mut out, format_args!("{row}\n")).map_err(|_| String::new())?
        }
    }
    match verb {
        "list" => {
            if count == 0 {
                copy("No saved profiles.")
            } else {
                Ok(out)
            }
        }
        "show" => copy(found.ok_or_else(|| err("Unknown profile."))?),
        "save" | "remove" => {
            if verb == "save" {
                if found.is_none() && count == 32 {
                    return Err(err("Remove a profile first."));
                }
                write_fmt_in(&A, &mut out, format_args!("{name} {plan}\n"))
                    .map_err(|_| String::new())?;
            } else if found.is_none() {
                return Err(err("Unknown profile."));
            }
            crate::store::replace(root, FILE, out.as_bytes())?;
            copy(if verb == "save" {
                "Saved profile."
            } else {
                "Removed profile."
            })
        }
        _ => Err(err(HELP)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn desktop_profiles_reject_duplicate_workspaces_private_urls_and_commands() {
        let dir = td_fs::TempDir::new("desktop-profiles").unwrap();
        let call = |line| run(dir.path(), line);
        let spec = "1 firefox,mail+news https://www.example.com/work;2 term,term";
        run(dir.path(), &format!("save work {spec}")).unwrap();
        call("save home 1 news").unwrap();
        assert_eq!(call("show work").unwrap(), spec);
        for bad in [
            "save work 1 mail;1 news",
            "save work 2 term sh",
            "save work 4 firefox https://a.test/x?key",
            "save ../../x 1 mail",
            "save work 1 mail\nother 2 term",
        ] {
            assert!(call(bad).is_err(), "{bad}");
        }
        assert_eq!(call("show work").unwrap(), spec);
        call("remove work").unwrap();
        assert_eq!(call("list").unwrap(), "home\n");
        assert!(call("show work").is_err());
    }
}
