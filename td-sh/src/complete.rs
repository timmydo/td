//! Filesystem and command candidates for the line editor.

use crate::completion::Entries;
pub use crate::completion::{complete, listing, Source};

/// Everything beginning with `prefix` that can begin a command: the builtins,
/// the shell's functions and aliases, and the executable files on `PATH`. Order
/// and duplicates do not matter; the policy sorts and dedups.
pub fn commands(sh: &crate::exec::Shell, prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let builtins = crate::builtin::NAMES.iter();
    // The name only a shell invoked as `bash` resolves.
    let bash: &[&str] = if sh.bash { &["builtin"] } else { &[] };
    for n in builtins.chain(bash) {
        if n.starts_with(prefix) {
            out.push((*n).to_string());
        }
    }
    for n in sh.funcs.defined_names().chain(sh.aliases.keys()) {
        if n.starts_with(prefix) {
            out.push(n.clone());
        }
    }
    for dir in sh.get_var("PATH").unwrap_or_default().split(':') {
        // An empty PATH element is the working directory, as it is everywhere
        // else this shell reads PATH.
        let Ok(rd) = std::fs::read_dir(shell_path(sh, dir)) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.starts_with(prefix) {
                continue;
            }
            // The stat comes AFTER the prefix test. Asking the kernel about
            // every file on `PATH` before comparing a character is a pause the
            // operator feels on a system with a large `/usr/bin`.
            //
            // Through the link and testing the mode, so a directory on `PATH`
            // is not offered as a command and neither is a file nothing can
            // run.
            if std::fs::metadata(e.path()).is_ok_and(|m| m.is_file() && executable(&m)) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// The entries of `dir` beginning with `prefix`, as (name, is_directory);
/// `dir` is "" for the working directory. `.` and `..` are absent because
/// `read_dir` does not yield them, which is the same exclusion busybox makes
/// by hand.
pub fn entries(sh: &crate::exec::Shell, dir: &str, prefix: &str) -> Entries {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(shell_path(sh, dir)) else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(prefix) {
            continue;
        }
        // `d_type`, off the directory read itself, so listing a whole directory
        // costs no syscall per entry -- but a symlink has to be FOLLOWED to
        // know what it points at, which is what makes a link to a directory
        // complete with a `/` and walk.
        let is_dir = match e.file_type() {
            Ok(ft) if !ft.is_symlink() => ft.is_dir(),
            _ => std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir()),
        };
        out.push((name.to_string(), is_dir));
    }
    out
}

/// A relative path against the SHELL's directory, not the process's. `cd`
/// moves `sh.cwd` and never `chdir`s, so a bare `read_dir(".")` here lists the
/// directory td-sh was STARTED in for the rest of the session -- and it does
/// not fail, it silently completes the wrong names.
///
/// A leading `~` is expanded on `tilde_split`'s exact rule -- the whole word
/// or up to the first `/`, and only when `HOME` is set -- so `~/<Tab>` reaches
/// the directory the shell would run the command in. Without it the `read_dir`
/// fails, and a failed completion is a literal tab drawn as a space: nothing
/// the operator can see went wrong.
fn shell_path(sh: &crate::exec::Shell, dir: &str) -> std::path::PathBuf {
    let dir = match dir.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => match sh.get_var("HOME") {
            Some(home) => format!("{home}{rest}"),
            None => dir.to_string(),
        },
        _ => dir.to_string(),
    };
    sh.resolve(if dir.is_empty() { "." } else { &dir })
}

fn executable(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The impure half: what the shell actually offers. Checked against a real
    /// directory, since its whole job is to ask the filesystem.
    #[test]
    fn the_candidates_come_from_path_and_the_filesystem() {
        let directory = td_fs::TempDir::new("td-sh-comp").unwrap();
        let base = directory.path();
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("runme"), "#!/bin/sh\n").unwrap();
        std::fs::write(base.join("plain"), "").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let f = std::fs::File::open(base.join("runme")).unwrap();
            f.set_permissions(std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let dir = base.to_string_lossy().into_owned();
        let mut sh = crate::exec::Shell::new();
        let mut names = entries(&sh, &dir, "");
        names.sort();
        assert_eq!(
            names,
            [
                ("plain".to_string(), false),
                ("runme".to_string(), false),
                ("sub".to_string(), true),
            ]
        );
        // The prefix is a narrowing the source may act on.
        assert_eq!(entries(&sh, &dir, "ru"), [("runme".to_string(), false)]);
        // A directory that cannot be read is no candidates, not an error.
        assert!(entries(&sh, &format!("{dir}/nope"), "").is_empty());

        sh.set_var("PATH", &dir).unwrap();
        sh.aliases.insert("myalias".to_string(), "echo".to_string());
        let cmds = commands(&sh, "");
        assert!(
            cmds.contains(&"runme".to_string()),
            "an executable on PATH is a command"
        );
        assert!(
            !cmds.contains(&"plain".to_string()),
            "a file nothing can run is not"
        );
        assert!(
            !cmds.contains(&"sub".to_string()),
            "a directory on PATH is not"
        );
        assert!(cmds.contains(&"myalias".to_string()), "an alias is");
        assert!(cmds.contains(&"umask".to_string()), "and every builtin is");
        assert_eq!(commands(&sh, "myal"), ["myalias"], "and the prefix narrows");
    }

    /// A relative directory is resolved against the SHELL's cwd, not the
    /// process's. `cd` moves only the former, so reading `.` completes the
    /// directory td-sh was STARTED in -- for the whole session, silently.
    #[test]
    fn a_relative_directory_follows_the_shell_and_not_the_process() {
        let directory = td_fs::TempDir::new("td-sh-comp").unwrap();
        let base = directory.path();
        std::fs::create_dir_all(base.join("here")).unwrap();
        std::fs::write(base.join("here").join("moved-marker"), "").unwrap();
        let mut sh = crate::exec::Shell::new();
        // What `cd` does: `sh.cwd` moves and the process never `chdir`s.
        sh.cwd = crate::exec::Cwd::at(&sh.allowance, base.join("here"));
        assert_eq!(entries(&sh, "", ""), [("moved-marker".to_string(), false)]);
        assert_eq!(entries(&sh, ".", ""), [("moved-marker".to_string(), false)]);
        // `~/` reaches HOME on `tilde_split`'s rule, so `~/<Tab>` is not a
        // failed `read_dir` -- which would be a literal tab drawn as a space,
        // nothing the operator can see went wrong.
        sh.set_var("HOME", &base.join("here").to_string_lossy())
            .unwrap();
        assert_eq!(
            entries(&sh, "~/", ""),
            [("moved-marker".to_string(), false)]
        );
        assert_eq!(entries(&sh, "~", ""), [("moved-marker".to_string(), false)]);
        // `~user` is NOT expanded, as `tilde_split` does not expand it either.
        assert!(entries(&sh, "~nobody/", "").is_empty());
        // And an empty `PATH` element, which means the same directory.
        sh.set_var("PATH", "").unwrap();
        assert!(
            !commands(&sh, "moved").contains(&"moved-marker".to_string()),
            "not executable"
        );
    }
}
