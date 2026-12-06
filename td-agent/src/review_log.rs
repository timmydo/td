//! Durable, private review traces, independent of disposable workspaces.

use crate::review_workspace::{copy_path, joined_path};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use td_json::Json;

pub(crate) const TRACE_PATH_PREFIX: &str = "td-agent review: retained trace ";

pub(crate) struct Journal {
    file: File,
    directory: std::path::PathBuf,
    sequence: u64,
    session: String,
    started: Instant,
}

pub(crate) fn combine(
    primary: Result<(), String>,
    secondary: Result<(), String>,
) -> Result<(), String> {
    match (primary, secondary) {
        (Err(first), Err(second)) => Err(format!("{first}; {second}")),
        (Err(why), _) | (_, Err(why)) => Err(why),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn validation_error(
    admission: &impl td_alloc::Reservations,
    kind: io::ErrorKind,
    message: std::fmt::Arguments<'_>,
) -> io::Error {
    match td_alloc::format_in(admission, message) {
        Ok(text) => io::Error::new(kind, text),
        Err(_) => kind.into(),
    }
}

fn default_directory(
    admission: &impl td_alloc::Reservations,
    state_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> io::Result<PathBuf> {
    let (root, fallback) = td_ui::xdg::parts(td_ui::xdg::Base::State, state_home, home)
        .ok_or_else(|| validation_error(admission, io::ErrorKind::InvalidInput, format_args!("no state directory: neither XDG_STATE_HOME nor HOME is an absolute path: the conversation store has no place")))?;
    let base;
    let state = match fallback {
        Some(suffix) => {
            base = joined_path(admission, root, Path::new(suffix))?;
            base.as_path()
        }
        None => root,
    };
    joined_path(admission, state, Path::new("td-agent/reviews"))
}

fn event_line(
    admission: &impl td_alloc::Reservations,
    sequence: u64,
    started: Instant,
    kind: &str,
    data: &Json,
) -> io::Result<String> {
    let time = crate::store::now_ms();
    let elapsed = started.elapsed().as_millis().min(u64::MAX as u128);
    let kind = Json::Str(
        td_alloc::string_in(admission, kind)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?,
    );
    td_alloc::format_in(admission, format_args!(
        "{{\"sequence\":{sequence},\"time_ms\":{time},\"elapsed_ms\":{elapsed},\"kind\":{kind},\"data\":{data}}}"
    )).map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))
}

fn start_data(
    admission: &impl td_alloc::Reservations,
    options: &crate::review::Options,
    model: &str,
    session: &str,
    repository: Option<&Path>,
    binary: &Path,
    binary_hash: String,
) -> io::Result<Json> {
    let string = |text: &str| {
        td_alloc::string_in(admission, text)
            .map(Json::Str)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))
    };
    let path = |p: &Path| {
        td_alloc::format_in(admission, format_args!("{}", p.display()))
            .map(Json::Str)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))
    };
    let number = |n: u64| {
        td_alloc::format_in(admission, format_args!("{n}"))
            .map(Json::Num)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))
    };
    let mut providers = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut providers, options.providers.len())
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    for provider in &options.providers {
        td_alloc::push_in(admission, &mut providers, string(provider)?)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    }
    let input = match &options.input {
        Some(p) => path(p)?,
        None if repository.is_some() => string("repository")?,
        None => string("stdin")?,
    };
    let fields = [
        ("version", number(1)?),
        ("session_id", string(session)?),
        (
            "routing",
            string(options.routing.as_deref().unwrap_or("balanced"))?,
        ),
        (
            "cwd",
            std::env::current_dir()
                .ok()
                .as_deref()
                .map(path)
                .transpose()?
                .unwrap_or(Json::Null),
        ),
        ("input", input),
        ("agent_binary_path", path(binary)?),
        ("agent_binary_sha256", Json::Str(binary_hash)),
        (
            "context_tokens",
            options
                .context_tokens
                .map(number)
                .transpose()?
                .unwrap_or(Json::Null),
        ),
        ("agent_version", string(env!("CARGO_PKG_VERSION"))?),
        (
            "repository",
            repository.map(path).transpose()?.unwrap_or(Json::Null),
        ),
        (
            "revision",
            if repository.is_some() {
                string(options.revision.as_deref().unwrap_or("HEAD"))?
            } else {
                Json::Null
            },
        ),
        ("model", string(model)?),
        ("provider_only", Json::Arr(providers)),
        (
            "provider_fallbacks",
            Json::Bool(!options.no_provider_fallbacks),
        ),
        (
            "max_input_price_per_token",
            options
                .max_input_price
                .map(number)
                .transpose()?
                .unwrap_or(Json::Null),
        ),
        (
            "max_output_price_per_token",
            options
                .max_output_price
                .map(number)
                .transpose()?
                .unwrap_or(Json::Null),
        ),
    ];
    let mut object = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut object, fields.len())
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    for (key, value) in fields {
        let key = td_alloc::string_in(admission, key)
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        td_alloc::push_in(admission, &mut object, (key, value))
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    }
    Ok(Json::Obj(object))
}

impl Journal {
    pub(crate) fn billing_key(&mut self, key: &crate::key::Secret) -> Result<(), String> {
        let material = format!("td-agent review billing key v1\0{}", key.expose());
        self.text(
            "billing_key_sha256",
            &crate::sha256::hex_digest(material.as_bytes()),
        )
    }

    pub(crate) fn create(
        admission: &impl td_alloc::Reservations,
        options: &crate::review::Options,
        model: &str,
        key_path: &std::path::Path,
    ) -> io::Result<Self> {
        Self::create_for_image(
            admission,
            options,
            model,
            key_path,
            Path::new("/proc/self/exe"),
        )
    }

    fn create_for_image(
        admission: &impl td_alloc::Reservations,
        options: &crate::review::Options,
        model: &str,
        key_path: &Path,
        image: &Path,
    ) -> io::Result<Self> {
        let context = |error: io::Error, label: std::fmt::Arguments<'_>| match td_alloc::format_in(
            admission,
            format_args!("{label}: {error}"),
        ) {
            Ok(message) => io::Error::new(error.kind(), message),
            Err(_) => error,
        };
        let directory = match &options.log_dir {
            Some(path) if path.is_absolute() => copy_path(admission, path)?,
            Some(path) => joined_path(
                admission,
                &std::env::current_dir()
                    .map_err(|e| context(e, format_args!("review current directory")))?,
                path,
            )?,
            None => default_directory(
                admission,
                std::env::var_os("XDG_STATE_HOME").as_deref(),
                std::env::var_os("HOME").as_deref(),
            )?,
        };
        let mut ancestor = directory.as_path();
        loop {
            match std::fs::symlink_metadata(ancestor) {
                Ok(meta) => {
                    if ancestor == directory && meta.file_type().is_symlink() {
                        return Err(validation_error(
                            admission,
                            io::ErrorKind::PermissionDenied,
                            format_args!(
                                "review log directory must be a private directory, not a symlink"
                            ),
                        ));
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    ancestor = ancestor.parent().ok_or_else(|| {
                        validation_error(
                            admission,
                            io::ErrorKind::InvalidInput,
                            format_args!("log directory has no existing ancestor"),
                        )
                    })?;
                }
                Err(e) => {
                    return Err(context(
                        e,
                        format_args!("review log ancestor {}", ancestor.display()),
                    ))
                }
            }
        }
        let resolved = std::fs::canonicalize(ancestor).map_err(|e| {
            context(
                e,
                format_args!("review log ancestor {}", ancestor.display()),
            )
        })?;
        let suffix = directory.strip_prefix(ancestor).map_err(|e| {
            validation_error(
                admission,
                io::ErrorKind::InvalidInput,
                format_args!("review log suffix: {e}"),
            )
        })?;
        let mut candidate = copy_path(admission, &resolved)?;
        for component in suffix.components() {
            match component {
                std::path::Component::Normal(name) => {
                    candidate = joined_path(admission, &candidate, Path::new(name))?
                }
                std::path::Component::ParentDir => {
                    candidate.pop();
                }
                std::path::Component::CurDir => {}
                _ => {
                    return Err(validation_error(
                        admission,
                        io::ErrorKind::InvalidInput,
                        format_args!("invalid review log suffix"),
                    ))
                }
            }
        }
        let key_dir = std::fs::canonicalize(key_path.parent().ok_or_else(|| {
            validation_error(
                admission,
                io::ErrorKind::InvalidInput,
                format_args!("key path has no parent"),
            )
        })?)
        .map_err(|e| context(e, format_args!("review key directory")))?;
        let ephemeral = joined_path(admission, &key_dir, Path::new("reviews"))?;
        let repository = options
            .repository
            .as_ref()
            .map(|path| {
                std::fs::canonicalize(path)
                    .map_err(|e| context(e, format_args!("review repository {}", path.display())))
            })
            .transpose()?;
        let product_trees = if crate::workspace_slot::product()? {
            Some(crate::workspace_slot::review_storage(admission)?)
        } else {
            None
        };
        let mut aliases = Vec::new();
        // The jail binds selected /etc entries, including directory aliases.
        // Excluding all resolved entries is a conservative superset.
        match std::fs::read_dir("/etc") {
            Ok(entries) => {
                for entry in entries {
                    let entry =
                        entry.map_err(|e| context(e, format_args!("review system entries")))?;
                    match std::fs::canonicalize(entry.path()) {
                        Ok(path) if path.starts_with("/etc") => {}
                        Ok(path) => td_alloc::push_in(admission, &mut aliases, path)
                            .map_err(|_| io::ErrorKind::OutOfMemory)?,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(context(
                                e,
                                format_args!("review system entry {}", entry.path().display()),
                            ));
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(context(e, format_args!("review system entries"))),
        }
        // Reuse this snapshot after creating and resolving the directory.
        let excluded = || {
            std::iter::once(ephemeral.as_path())
                .chain(std::iter::once(Path::new("/etc")))
                .chain(product_trees.iter().flatten().map(PathBuf::as_path))
                .chain(aliases.iter().map(PathBuf::as_path))
                .chain(crate::jail::SYSTEM_TREES.iter().map(Path::new))
                .chain(repository.as_deref())
        };
        for tree in excluded() {
            if resolved.starts_with(tree) || candidate.starts_with(tree) {
                return Err(validation_error(
                    admission,
                    io::ErrorKind::PermissionDenied,
                    format_args!(
                        "review logs must be outside source, system and disposable trees: {}",
                        tree.display()
                    ),
                ));
            }
        }
        let state_root = if options.log_dir.is_none() {
            candidate.parent()
        } else {
            None
        };
        if let Some(state_root) = state_root {
            if state_root.exists() {
                td_fs::check_private_dir(state_root)?;
            }
        }
        td_fs::private_dir(&candidate)
            .map_err(|e| context(e, format_args!("review log directory")))?;
        if let Some(state_root) = state_root {
            td_fs::check_private_dir(state_root)?;
        }
        let directory = std::fs::canonicalize(&candidate).map_err(|e| {
            context(
                e,
                format_args!("review log directory {}", candidate.display()),
            )
        })?;
        if excluded().any(|tree| directory.starts_with(tree)) {
            return Err(validation_error(
                admission,
                io::ErrorKind::PermissionDenied,
                format_args!("review logs must be outside source, system and disposable trees"),
            ));
        }
        let binary =
            std::env::current_exe().map_err(|e| context(e, format_args!("review agent path")))?;
        let digest = File::open(image)
            .and_then(crate::sha256::reader_digest)
            .map_err(|e| context(e, format_args!("review agent hash: {}", image.display())))?;
        let binary_hash = crate::store::hex_in(admission, &digest)?;
        let session = crate::store::random_hex_in(admission, &mut [0; 16])?;
        let filename = td_alloc::format_in(admission, format_args!("{session}.jsonl"))
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        let path = joined_path(admission, &directory, Path::new(&filename))?;
        let data = start_data(
            admission,
            options,
            model,
            &session,
            repository.as_deref(),
            &binary,
            binary_hash,
        )?;
        let started = Instant::now();
        let line = event_line(admission, 0, started, "start", &data)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(crate::store::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| context(e, format_args!("creating review log {}", path.display())))?;
        logged!("{TRACE_PATH_PREFIX}{}", path.display());
        logged!("td-agent review: keep retained traces when cleaning up sessions and scratch");
        File::open(&directory)?.sync_all()?;
        let mut journal = Self {
            file,
            directory,
            sequence: 0,
            session,
            started,
        };
        journal.write_line(&line)?;
        Ok(journal)
    }

    pub(crate) fn session(&self) -> &str {
        &self.session
    }

    pub(crate) fn outside<'a>(
        &self,
        admission: &impl td_alloc::Reservations,
        paths: impl Iterator<Item = &'a Path>,
    ) -> Result<(), String> {
        for path in paths {
            let resolved;
            let tree = match std::fs::canonicalize(path) {
                Ok(absolute) => {
                    resolved = absolute;
                    resolved.as_path()
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => path,
                Err(e) => return Err(crate::workspace_slot::io_error(admission, e)),
            };
            if self.directory.starts_with(tree) {
                return Err(td_alloc::format_in(
                    admission,
                    format_args!(
                        "review logs must be outside jail-visible tree {}",
                        tree.display()
                    ),
                )
                .unwrap_or_default());
            }
        }
        Ok(())
    }

    pub(crate) fn event(&mut self, kind: &str, data: Json) -> Result<(), String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        let line = event_line(&admission, self.sequence, self.started, kind, &data)
            .map_err(|e| crate::workspace_slot::io_error(&admission, e))?;
        self.write_line(&line).map_err(|e| {
            td_alloc::format_in(
                &admission,
                format_args!("writing retained review trace: {e}"),
            )
            .unwrap_or_default()
        })
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.file
            .write_all(line.as_bytes())
            .and_then(|()| self.file.write_all(b"\n"))
            .and_then(|()| self.file.flush())?;
        self.sequence = self.sequence.saturating_add(1);
        Ok(())
    }

    pub(crate) fn text(&mut self, kind: &str, text: &str) -> Result<(), String> {
        self.event(kind, Json::Str(text.into()))
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.raw("response_bytes_hex", bytes)
    }

    pub(crate) fn raw(&mut self, kind: &str, bytes: &[u8]) -> Result<(), String> {
        self.text(kind, &crate::host::encode_hex(bytes))
    }

    pub(crate) fn model(&mut self, model: &crate::models::Model) -> Result<(), String> {
        let metadata = crate::models::Models {
            models: vec![model.clone()],
        }
        .to_cache();
        self.event(
            "model_metadata",
            td_json::parse(&metadata).map_err(|e| e.to_string())?,
        )
    }

    pub(crate) fn outcome(
        &mut self,
        kind: &str,
        result: &Result<(), String>,
    ) -> Result<(), String> {
        self.event(
            kind,
            Json::Obj(vec![
                ("success".into(), Json::Bool(result.is_ok())),
                (
                    "error".into(),
                    result.as_ref().err().cloned().map_or(Json::Null, Json::Str),
                ),
            ]),
        )
    }

    pub(crate) fn end(&mut self, result: &Result<(), String>) -> Result<(), String> {
        self.outcome("end", result)?;
        self.file
            .sync_all()
            .map_err(|e| format!("syncing review log: {e}"))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn default_trace_paths_charge_each_xdg_fallback() {
        let root = td_fs::TempDir::new("review-default-trace").unwrap();
        let unbounded = td_alloc::Alloc::UNLIMITED;
        for (xdg, suffix, joins) in [
            (Some(root.as_os_str()), "td-agent/reviews", 1),
            (
                Some(std::ffi::OsStr::new("relative")),
                ".local/state/td-agent/reviews",
                2,
            ),
        ] {
            let resolve = |admission: &td_alloc::Alloc| {
                default_directory(admission, xdg, Some(root.as_os_str()))
            };
            td_alloc::with_reservation_limit(0, || {
                for limit in 0..joins {
                    assert_eq!(
                        resolve(&td_alloc::Alloc::new(limit)).unwrap_err().kind(),
                        io::ErrorKind::OutOfMemory
                    );
                }
                assert_eq!(
                    resolve(&td_alloc::Alloc::new(joins)).unwrap(),
                    root.join(suffix)
                );
                assert_eq!(resolve(&unbounded).unwrap(), root.join(suffix));
            });
            assert!(!root.join(suffix).exists());
        }
    }

    #[test]
    fn trace_reservations_finish_before_the_file_is_created() {
        let root = td_fs::TempDir::new("review-trace-reservations").unwrap();
        let key = root.join("key");
        let directory = root.join("retained");
        let image = root.join("test-image");
        std::fs::write(&image, b"reviewing binary").unwrap();
        let options = crate::review::Options {
            log_dir: Some(directory.clone()),
            revision: Some("topic".into()),
            repository: Some(root.join("source")),
            providers: vec!["provider-a".into(), "provider-b".into()],
            context_tokens: Some(123),
            ..Default::default()
        };
        td_fs::private_dir(options.repository.as_ref().unwrap()).unwrap();

        td_alloc::with_reservation_limit(0, || {
            let create = |a: &td_alloc::Alloc| {
                Journal::create_for_image(a, &options, "model\nname", &key, &image)
            };
            let journal = (0..512)
                .find_map(|limit| {
                    match create(&td_alloc::Alloc::new(limit)) {
                        Ok(journal) => Some(journal),
                        Err(error) => {
                            assert_eq!(
                                error.kind(),
                                io::ErrorKind::OutOfMemory,
                                "allowance {limit}"
                            );
                            if directory.exists() {
                                // Also proves no trace was published. Reset the missing suffix for each attempt.
                                std::fs::remove_dir(&directory).unwrap();
                            }
                            None
                        }
                    }
                })
                .unwrap();
            let trace = directory.join(format!("{}.jsonl", journal.session()));
            let start = td_json::parse(&std::fs::read_to_string(&trace).unwrap()).unwrap();
            let data = start.get("data").unwrap();
            assert_eq!(start.get("kind").unwrap().as_str(), Some("start"));
            assert_eq!(start.get("sequence").unwrap().as_u64(), Some(0));
            assert_eq!(data.get("model").unwrap().as_str(), Some("model\nname"));
            assert_eq!(data.get("revision").unwrap().as_str(), Some("topic"));
            assert_eq!(data.get("context_tokens").unwrap().as_u64(), Some(123));
            assert_eq!(
                data.get("provider_only").unwrap().as_array().unwrap().len(),
                2
            );
            drop(journal);
            std::fs::remove_file(trace).unwrap();
            let unbounded = td_alloc::Alloc::UNLIMITED;
            let journal = create(&unbounded).unwrap();
            assert!(journal
                .outside(&td_alloc::Alloc::new(0), std::iter::once(root.path()))
                .is_err());
            assert!(journal
                .outside(&td_alloc::Alloc::new(0), std::iter::once(image.as_path()))
                .is_ok());
            let missing_key = root.join("absent/key");
            for allowance in [td_alloc::Alloc::new(2), td_alloc::Alloc::UNLIMITED] {
                let error = Journal::create(&allowance, &options, "model", &missing_key)
                    .err()
                    .unwrap();
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
            }
        });
    }

    #[test]
    fn logging_failure_preserves_the_original_failure() {
        let error = combine(Err("model stream broke".into()), Err("disk full".into())).unwrap_err();
        assert!(error.contains("model stream broke"));
        assert!(error.contains("disk full"));
    }

    #[test]
    fn trace_preserves_bytes_and_refuses_shared_or_linked_directories() {
        let admission = td_alloc::Alloc::UNLIMITED;
        let fixture = td_fs::TempDir::new("td-review-log").unwrap();
        let root = fixture.path();
        let options = crate::review::Options {
            log_dir: Some(root.join("private")),
            ..Default::default()
        };
        td_fs::private_dir(root).unwrap();
        let key_path = root.join("openrouter.key");
        let mut journal = Journal::create(&admission, &options, "test/model", &key_path).unwrap();
        journal.bytes(&[0, 255, 195, 169]).unwrap();
        journal.end(&Err("interrupted test".into())).unwrap();
        let path = std::fs::read_dir(options.log_dir.as_ref().unwrap())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("00ffc3a9"));
        for line in text.lines() {
            assert!(td_json::parse(line).is_ok());
        }
        std::fs::set_permissions(
            options.log_dir.as_ref().unwrap(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(
            Journal::create(&admission, &options, "test/model", &key_path)
                .err()
                .unwrap()
                .to_string()
                .contains("private directory")
        );
        std::fs::set_permissions(
            options.log_dir.as_ref().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(options.log_dir.as_ref().unwrap(), &link).unwrap();
        let exhausted = td_alloc::Alloc::new(1);
        let error = Journal::create(
            &exhausted,
            &crate::review::Options {
                log_dir: Some(link.clone()),
                ..Default::default()
            },
            "test/model",
            &key_path,
        )
        .err()
        .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(Journal::create(
            &admission,
            &crate::review::Options {
                log_dir: Some(link),
                ..Default::default()
            },
            "test/model",
            &key_path
        )
        .err()
        .unwrap()
        .to_string()
        .contains("not a symlink"));
        let source = root.join("source");
        td_fs::private_dir(&source).unwrap();
        let inside = crate::review::Options {
            repository: Some(source.clone()),
            log_dir: Some(source.join("logs")),
            ..Default::default()
        };
        assert!(
            Journal::create(&admission, &inside, "test/model", &key_path)
                .err()
                .unwrap()
                .to_string()
                .contains("outside source")
        );
        assert!(!source.join("logs").exists());
        let unresolved = crate::review::Options {
            repository: Some(source.clone()),
            log_dir: Some(root.join("missing/../source/logs")),
            ..Default::default()
        };
        assert!(
            Journal::create(&admission, &unresolved, "test/model", &key_path)
                .err()
                .unwrap()
                .to_string()
                .contains("outside source")
        );
        assert!(!root.join("missing").exists());
        assert!(!source.join("logs").exists());
        let outside = crate::review::Options {
            repository: Some(source.clone()),
            log_dir: Some(source.join("../outside")),
            ..Default::default()
        };
        Journal::create(&admission, &outside, "test/model", &key_path)
            .unwrap()
            .end(&Ok(()))
            .unwrap();
        let ephemeral = crate::review::Options {
            log_dir: Some(root.join("reviews/run-log")),
            ..Default::default()
        };
        assert!(
            Journal::create(&admission, &ephemeral, "test/model", &key_path)
                .err()
                .unwrap()
                .to_string()
                .contains("outside source")
        );
        assert!(!root.join("reviews").exists());
        let system = crate::review::Options {
            log_dir: Some(std::path::PathBuf::from("/usr/td-review-refused")),
            ..Default::default()
        };
        assert!(
            Journal::create(&admission, &system, "test/model", &key_path)
                .err()
                .unwrap()
                .to_string()
                .contains("outside source")
        );
    }
}
