//! Explicit conversation grants, checked again whenever a workspace is prepared.
use crate::{
    config, git, jail,
    store::StateDir,
    workspace::{self, Shared},
};
use std::path::{Path, PathBuf};

pub fn admitted(state: &StateDir, requested: &[Shared]) -> Result<Vec<Shared>, String> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    if requested.len() > 16 {
        return Err("at most 16 conversation directory grants".into());
    }
    let path = config::path(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    );
    let config = config::load(path.as_deref())?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME missing")?;
    let programs = jail::Programs::from_env()?;
    let mut places =
        workspace::Places::from_env(state.root(), &config.workspace_root(&home), &programs.all())?;
    let mut remotes = config.remotes;
    for remote in state.load_admitted()? {
        remotes.push(git::Admission::parse(&remote)?);
    }
    places.locals = remotes
        .iter()
        .filter_map(|admission| match admission {
            git::Admission::Exact(remote) => remote.local_path(),
            git::Admission::Prefix { .. } => None,
        })
        .collect();
    let (grants, notes) = workspace::admit_shared(requested, &places);
    if !notes.is_empty() {
        return Err(notes.join("; "));
    }
    // Readmission must not silently follow a replaced symlink to a new directory.
    if grants != requested {
        return Err("a directory grant changed its canonical path; request it again".into());
    }
    Ok(grants)
}

/// What a grant's card says beneath its title; or why there is none,
/// since the person must see the whole path.
pub fn card(
    admission: &td_alloc::Alloc,
    path: &Path,
    write: bool,
) -> Result<Vec<String>, &'static str> {
    let shown = format_args!("{}", crate::tools::Visible(path.display()));
    let shown = td_alloc::format_in(admission, shown).map_err(|_| NO_MEMORY)?;
    if shown.len() > td_ui::confirmations::DETAIL_BYTES {
        return Err("the directory's path is longer than a card can show whole, so nobody was asked; request one with a shorter path");
    }
    details(admission, shown, path, write).map_err(|_| NO_MEMORY)
}

const NO_MEMORY: &str = "there is no memory for the grant's card";

fn details(
    admission: &td_alloc::Alloc,
    shown: String,
    path: &Path,
    write: bool,
) -> Result<Vec<String>, td_alloc::Error> {
    let kept = "This conversation's commands and tools will retain this directory grant until revoked or deleted. Programs in it can run with the workspace's authority.";
    let mut details = td_alloc::with_capacity_in(admission, 3)?;
    td_alloc::push_in(admission, &mut details, shown)?;
    td_alloc::push_in(
        admission,
        &mut details,
        td_alloc::string_in(admission, kept)?,
    )?;
    if write {
        if let Some(warning) = workspace::repositories_warning(admission, path)? {
            td_alloc::push_in(admission, &mut details, warning)?;
        }
    }
    Ok(details)
}

pub fn disjoint(grants: &[Shared], policy: &jail::Policy) -> Result<(), String> {
    for grant in grants {
        let paths = policy
            .worktrees
            .iter()
            .chain(&policy.checkouts)
            .chain(&policy.read)
            .chain(&policy.write)
            .chain(&policy.repositories)
            .chain(&policy.objects)
            .chain(&policy.scratch)
            .chain(std::iter::once(&policy.home).filter(|path| !path.as_os_str().is_empty()));
        if paths.into_iter().any(|path| overlap(&grant.path, path)) {
            return Err(format!(
                "directory grant {} overlaps an existing workspace mount",
                grant.path.display()
            ));
        }
    }
    Ok(())
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// Stored paths remain revocable even after their host target changes.
pub fn revoke_path(path: &Path, grants: &[Shared]) -> PathBuf {
    if grants.iter().any(|grant| grant.path == path) {
        path.to_path_buf()
    } else {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    #[test]
    fn grants_compare_actual_mounts_with_root_owned_or_local_private_state() {
        let mut policy = jail::Policy {
            worktrees: vec!["/home/tester/project".into()],
            ..Default::default()
        };
        let grants = [Shared {
            path: "/home/tester/data".into(),
            write: true,
        }];
        assert!(disjoint(&grants, &policy).is_ok());
        policy.home = "/home/tester/data".into();
        assert!(disjoint(&grants, &policy).is_err());
        policy.home = PathBuf::new();
        policy.read.push("/home/tester/data/subdir".into());
        assert!(disjoint(&grants, &policy).is_err());
    }
    /// The person who grants a repository, or a directory of them, for
    /// writing is told so on the card.
    #[test]
    fn a_write_card_names_the_git_repositories_it_reaches() {
        let owned = td_fs::TempDir::new("grant-card").unwrap();
        let root = std::fs::canonicalize(owned.path()).unwrap();
        std::fs::create_dir_all(root.join("td/.git")).unwrap();
        let unlimited = td_alloc::Alloc::UNLIMITED;
        let card = |path: &Path, write| card(&unlimited, path, write).unwrap();
        assert_eq!(card(&root, false).len(), 2);
        let above = card(&root, true);
        assert!(above.last().unwrap().contains("git repositories: td. "));
        let itself = card(&root.join("td"), true);
        assert!(itself.last().unwrap().contains("is a git repository"));
        // A refused allocation is an error, never a card without the
        // warning.
        for attempts in 0..8 {
            let few = td_alloc::Alloc::new(attempts);
            if let Ok(card) = super::card(&few, &root, true) {
                assert_eq!(card, above);
            }
        }
        assert!(super::card(&td_alloc::Alloc::new(3), &root, true).is_err());
        // Nor a path the card could not show whole.
        let long = |bytes: usize| std::path::PathBuf::from(format!("/{}", "d".repeat(bytes - 1)));
        let shown = card(&long(4096), false);
        let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
        td_ui::confirmations::Model::new("t", "Allow", &shown, (), 0u64).unwrap();
        let refused = super::card(&unlimited, &long(4097), false);
        assert!(refused.unwrap_err().contains("shorter path"));
        std::fs::remove_dir(root.join("td/.git")).unwrap();
        assert_eq!(card(&root, true).len(), 2);
    }
    #[test]
    fn revoke_matches_aliases_and_replaced_stored_paths() {
        let owned = td_fs::TempDir::new("revoke-path").unwrap();
        let root = std::fs::canonicalize(owned.path()).unwrap();
        let data = root.join("data");
        let other = root.join("other");
        let alias = root.join("alias");
        std::fs::create_dir(&data).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&data, &alias).unwrap();
        let grants = [Shared {
            path: data.clone(),
            write: false,
        }];
        assert_eq!(revoke_path(&alias, &grants), data);
        std::fs::remove_dir(&data).unwrap();
        std::os::unix::fs::symlink(&other, &data).unwrap();
        assert_eq!(revoke_path(&data, &grants), data);
        std::fs::remove_file(&data).unwrap();
        assert_eq!(revoke_path(&data, &grants), data);
    }
}
