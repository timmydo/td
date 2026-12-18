//! The immutable jail input compiled beside an application manifest.
//!
//! The manifest keeps recipe-authored identity; this file binds it to the full
//! runtime store path and to typed permission defaults. `td-jail` later reads
//! only this closed, canonical format rather than interpreting package bytes.

use crate::application::{
    validate_application_identity, validate_entry, validate_environment_name,
    validate_environment_value, ApplicationManifest,
};
use crate::flathub_app;
use crate::permissions::{EmbeddedFormat, PermissionPolicy};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_APPLICATION_SPEC_BYTES: usize = 48 * 1024;
const MAX_RUNTIME_PATH_BYTES: usize = 4096;
pub const MAX_SPEC_ENVIRONMENT_ENTRIES: usize = 256;
pub const APPLICATION_UID: u32 = 1000;
const FIREFOX_LIBRARY_PATHS: &[&str] = &["/app/lib", "/app/lib/firefox"];
const FIREFOX_OPTIONAL_TARGETS: &[&str] = &["/app/share/runtime/langpack"];
const FIREFOX_OPTIONAL_LINKS: usize = 102;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DynamicApplicationPolicy {
    library_paths: &'static [&'static str],
    /// Selected by the jail only while holding the driver's generation.
    pub gl_library_path: Option<&'static str>,
    optional_targets: &'static [&'static str],
    optional_links: usize,
}

impl DynamicApplicationPolicy {
    pub fn library_paths(self) -> &'static [&'static str] {
        self.library_paths
    }

    pub fn optional_targets(self) -> &'static [&'static str] {
        self.optional_targets
    }

    pub fn optional_links(self) -> usize {
        self.optional_links
    }
}

/// The closed table of reviewed `(application, runtime)` loader policies.
/// Enumerable so a test can hold td-jail's own copy of the loader-path
/// answer to it: td-jail is a standalone crate and cannot read this table.
pub const DYNAMIC_APPLICATION_POLICIES: &[(&str, &str, DynamicApplicationPolicy)] = &[(
    "firefox",
    "freedesktop-platform-25-08",
    DynamicApplicationPolicy {
        library_paths: FIREFOX_LIBRARY_PATHS,
        gl_library_path: Some(flathub_app::FIREFOX_GL_LIBRARY_PATH),
        optional_targets: FIREFOX_OPTIONAL_TARGETS,
        optional_links: FIREFOX_OPTIONAL_LINKS,
    },
)];

pub fn dynamic_application_policy(name: &str, runtime: &str) -> Option<DynamicApplicationPolicy> {
    DYNAMIC_APPLICATION_POLICIES
        .iter()
        .find(|(policy_name, policy_runtime, _)| *policy_name == name && *policy_runtime == runtime)
        .map(|(_, _, policy)| *policy)
}

/// Variables `td-jail` holds a spec to EXACTLY, and which a manifest may
/// therefore not set.
///
/// Without this the loop below would let a manifest overwrite one after the
/// compiler had inserted it, producing a spec that compiles here and is refused
/// at launch — a package that builds and cannot start, diagnosed at the far end
/// from the thing that caused it. Refusing at compile time puts the diagnostic
/// where the packager can act on it, and is what lets the two sides be
/// described as agreeing by construction rather than by coincidence.
///
/// This is the same rule as the `LD_*` refusal below for a different reason,
/// and `TD_*` is refused a layer down by the name grammar.
///
/// "Pins" is not all one thing: `authority.rs` holds the session values to an
/// exact VALUE, conditionally holds the Pulse pair to its socket permission,
/// and requires `FLATPAK_ID` to be present and non-empty, its value being
/// per-application. All are refusals a manifest cannot talk its way past;
/// adding a name to either check there means adding it here.
const PINNED_ENVIRONMENT: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "FLATPAK_ID",
    "HOME",
    "PULSE_CLIENTCONFIG",
    "PULSE_SERVER",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
];

/// Supplied by the launcher under `devices=tty`, not by a manifest: td-jail
/// forwards the terminal name it was started on and binds that one terminal
/// description at the path it names. A manifest value would be refused at
/// launch, which is the compiles-and-cannot-start shape the list above exists
/// to prevent, so it is refused here, where the packager has the manifest.
const TERMINAL_ENVIRONMENT: &[&str] = &["TERM", "TERMINFO"];

const BASE_ENVIRONMENT: &[(&str, &str)] = &[
    ("GDK_BACKEND", "wayland"),
    ("GTK_A11Y", "none"),
    ("HOME", "/home/td"),
    ("LOGNAME", "td"),
    ("PATH", "/app/bin:/usr/bin"),
    ("SHELL", "/bin/sh"),
    ("USER", "td"),
    ("WAYLAND_DISPLAY", "wayland-0"),
    ("XDG_CACHE_HOME", "/home/td/.cache"),
    ("XDG_CONFIG_DIRS", "/app/etc/xdg:/etc/xdg"),
    ("XDG_CONFIG_HOME", "/home/td/.config"),
    ("XDG_CURRENT_DESKTOP", "td"),
    ("XDG_DATA_DIRS", "/app/share:/usr/share"),
    ("XDG_DATA_HOME", "/home/td/.local/share"),
    ("XDG_SESSION_DESKTOP", "td"),
    ("XDG_SESSION_TYPE", "wayland"),
    ("XDG_STATE_HOME", "/home/td/.local/state"),
    ("container", "flatpak"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationSpec {
    name: String,
    /// The declared Flathub app ref, when the application tree comes from
    /// the account's cache rather than the package (applications/updates.md#flathub-applications).
    source: Option<String>,
    runtime: String,
    entry: String,
    environment: BTreeMap<String, String>,
    permissions: PermissionPolicy,
}

impl ApplicationSpec {
    /// Compile validated package metadata against the runtime path selected by
    /// the derivation lock, or the application's declared Flathub runtime ref.
    /// Runtime-specific environment policy is closed: a new runtime must gain
    /// a reviewed table entry before any spec can name it.
    pub fn compile(
        manifest: &ApplicationManifest,
        runtime_path: &str,
        permissions: PermissionPolicy,
    ) -> Result<ApplicationSpec, String> {
        let flathub = flathub_app::flathub_source(manifest.name())
            .filter(|declared| declared.runtime.exact_ref == runtime_path);
        match flathub {
            Some(declared) if manifest.runtime() != declared.runtime.name => {
                return Err(format!(
                    "application {} declares runtime {:?}, not its Flathub runtime's {:?}",
                    manifest.name(),
                    manifest.runtime(),
                    declared.runtime.name
                ));
            }
            Some(_) => {}
            None => validate_runtime_path(runtime_path)?,
        }
        let mut environment: BTreeMap<String, String> = BASE_ENVIRONMENT
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        let runtime_directory = format!("/run/user/{APPLICATION_UID}");
        environment.insert(
            "DBUS_SESSION_BUS_ADDRESS".into(),
            format!("unix:path={runtime_directory}/bus"),
        );
        environment.insert("XDG_RUNTIME_DIR".into(), runtime_directory);
        environment.insert(
            "FLATPAK_ID".into(),
            manifest.alias().unwrap_or(manifest.name()).to_string(),
        );
        if permissions
            .sockets()
            .any(|socket| socket == crate::permissions::PermissionSocket::PulseAudio)
        {
            environment.insert(
                "PULSE_CLIENTCONFIG".into(),
                crate::permissions::APPLICATION_PULSE_CONFIG_PATH.into(),
            );
            environment.insert(
                "PULSE_SERVER".into(),
                crate::permissions::APPLICATION_PULSE_SERVER.into(),
            );
        }
        for (name, value) in manifest.environment() {
            if name.starts_with("LD_") {
                return Err(format!(
                    "application environment {name:?} controls the dynamic loader and is not allowed in a jail spec"
                ));
            }
            if PINNED_ENVIRONMENT.contains(&name) {
                return Err(format!(
                    "application environment {name:?} is fixed by the jail contract and cannot be set by a manifest"
                ));
            }
            if permissions.terminal() && TERMINAL_ENVIRONMENT.contains(&name) {
                return Err(format!(
                    "application environment {name:?} is supplied by the devices=tty grant and cannot be set by a manifest"
                ));
            }
            environment.insert(name.to_string(), value.to_string());
        }
        match manifest.runtime() {
            // Fully static payload: no runtime-major rendering override exists.
            "empty-runtime" | "static-runtime" => {}
            "freedesktop-platform-25-08" => {
                if manifest
                    .environment()
                    .any(|(name, _)| name == "LIBGL_ALWAYS_SOFTWARE")
                {
                    return Err(
                        "application environment \"LIBGL_ALWAYS_SOFTWARE\" is fixed by the \
                         Freedesktop 25.08 runtime policy"
                            .into(),
                    );
                }
                environment.insert("LIBGL_ALWAYS_SOFTWARE".into(), "1".into());
            }
            runtime => {
                return Err(format!(
                    "application runtime {runtime:?} has no compiled environment policy"
                ));
            }
        }
        // A reviewed policy with no package library root is the ABSENCE of the
        // variable: td-jail holds every application without one to exactly
        // that, and `LD_LIBRARY_PATH=` would compile here and be refused there.
        if let Some(policy) = dynamic_application_policy(manifest.name(), manifest.runtime()) {
            let loader_path = policy.library_paths().join(":");
            if !loader_path.is_empty() {
                environment.insert("LD_LIBRARY_PATH".into(), loader_path);
            }
        }
        let spec = ApplicationSpec {
            name: manifest.name().to_string(),
            source: flathub.map(|declared| declared.application.to_string()),
            runtime: runtime_path.to_string(),
            entry: manifest.entry().to_string(),
            environment,
            permissions,
        };
        spec.validate()?;
        Ok(spec)
    }

    /// Parse only the canonical builder-owned representation. There is no
    /// authored-spec compatibility grammar: a noncanonical file is not one the
    /// compiler emitted and is refused.
    pub fn parse(text: &str) -> Result<ApplicationSpec, String> {
        validate_file_shape(text)?;
        let mut format = None;
        let mut name = None;
        let mut source = None;
        let mut runtime = None;
        let mut entry = None;
        let mut environment = BTreeMap::new();
        let mut environment_seen = false;
        let mut permission_sections = BTreeSet::new();
        let mut permission_text = String::new();
        let mut permission_format = EmbeddedFormat::default();
        let mut section: Option<&str> = None;

        for (index, raw) in text.lines().enumerate() {
            let line_number = index + 1;
            if raw.is_empty() {
                continue;
            }
            if raw.starts_with('[') {
                if !raw.ends_with(']') || raw.len() < 3 {
                    return Err(at_line(line_number, "malformed section header"));
                }
                let section_name = raw
                    .get(1..raw.len().saturating_sub(1))
                    .ok_or_else(|| at_line(line_number, "malformed section header"))?;
                if section_name == "Environment" {
                    if environment_seen {
                        return Err(at_line(line_number, "duplicate [Environment] section"));
                    }
                    environment_seen = true;
                } else if !permission_sections.insert(section_name.to_string()) {
                    return Err(at_line(
                        line_number,
                        &format!("duplicate [{section_name}] section"),
                    ));
                } else {
                    permission_text.push('\n');
                    permission_text.push('[');
                    permission_text.push_str(section_name);
                    permission_text.push_str("]\n");
                }
                section = Some(section_name);
                continue;
            }
            let Some((key, value)) = raw.split_once('=') else {
                return Err(at_line(line_number, "entry has no `=' delimiter"));
            };
            match section {
                None => match key {
                    "format" => set_once(&mut format, value, "format", line_number)?,
                    "name" => set_once(&mut name, value, "name", line_number)?,
                    "source" => set_once(&mut source, value, "source", line_number)?,
                    "runtime" => set_once(&mut runtime, value, "runtime", line_number)?,
                    "entry" => set_once(&mut entry, value, "entry", line_number)?,
                    _ => {
                        return Err(at_line(
                            line_number,
                            &format!("unknown application spec key {key:?}"),
                        ));
                    }
                },
                Some("Environment") => {
                    validate_environment_name(key)
                        .map_err(|reason| at_line(line_number, &reason))?;
                    validate_environment_value(value)
                        .map_err(|reason| at_line(line_number, &reason))?;
                    if environment.len() >= MAX_SPEC_ENVIRONMENT_ENTRIES {
                        return Err(at_line(
                            line_number,
                            &format!(
                                "an application spec may carry at most {MAX_SPEC_ENVIRONMENT_ENTRIES} environment entries"
                            ),
                        ));
                    }
                    if environment
                        .insert(key.to_string(), value.to_string())
                        .is_some()
                    {
                        return Err(at_line(
                            line_number,
                            &format!("duplicate environment key {key:?}"),
                        ));
                    }
                }
                Some(permission_section) => {
                    if !matches!(
                        permission_section,
                        "Context" | "Filesystem" | "Session Bus Policy" | "Resources"
                    ) {
                        return Err(at_line(
                            line_number,
                            &format!("unknown application spec section [{permission_section}]"),
                        ));
                    }
                    if permission_section == "Resources" {
                        permission_format.observe_resource(key, value);
                    }
                    permission_text.push_str(raw);
                    permission_text.push('\n');
                }
            }
        }

        if format.as_deref() != Some("1") {
            return Err("application spec requires `format=1'".into());
        }
        let name = name.ok_or("application spec is missing `name'")?;
        let runtime = runtime.ok_or("application spec is missing `runtime'")?;
        let entry = entry.ok_or("application spec is missing `entry'")?;
        permission_text.insert_str(0, permission_format.line());
        let permissions = PermissionPolicy::parse(&permission_text)
            .map_err(|reason| format!("application spec permissions: {reason}"))?;
        let spec = ApplicationSpec {
            name,
            source,
            runtime,
            entry,
            environment,
            permissions,
        };
        spec.validate()?;
        if spec.to_keyfile() != text {
            return Err("application spec is not canonical".into());
        }
        Ok(spec)
    }

    pub fn to_keyfile(&self) -> String {
        let mut out = String::from("format=1\n");
        push_key(&mut out, "name", &self.name);
        if let Some(source) = &self.source {
            push_key(&mut out, "source", source);
        }
        push_key(&mut out, "runtime", &self.runtime);
        push_key(&mut out, "entry", &self.entry);
        if !self.environment.is_empty() {
            out.push_str("\n[Environment]\n");
            for (name, value) in &self.environment {
                push_key(&mut out, name, value);
            }
        }
        let permissions = self.permissions.to_keyfile();
        // The sections follow without their root `format` line, which the
        // parser recovers from the entries (`EmbeddedFormat`).
        if let Some((_, tail)) = permissions.split_once('\n') {
            out.push_str(tail);
        }
        out
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    pub fn runtime(&self) -> &str {
        &self.runtime
    }

    pub fn entry(&self) -> &str {
        &self.entry
    }

    pub fn environment(&self) -> impl Iterator<Item = (&str, &str)> {
        self.environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn permissions(&self) -> &PermissionPolicy {
        &self.permissions
    }

    fn validate(&self) -> Result<(), String> {
        validate_application_identity(&self.name)?;
        let flathub = flathub_app::spec_source(&self.name, self.source.as_deref(), &self.runtime)?;
        if self.permissions.dri()
            && !(flathub.is_none()
                && self.permissions.web_render(
                    &self.name,
                    &self.entry,
                    runtime_store_name(&self.runtime).ok(),
                ))
            && (flathub
                .and_then(flathub_app::FlathubSource::driver)
                .is_none()
                || self
                    .environment
                    .get("LIBGL_ALWAYS_SOFTWARE")
                    .map(String::as_str)
                    != Some("1"))
        {
            return Err("devices=dri requires the static td-web or Flathub Firefox profile".into());
        }
        match flathub {
            None => validate_runtime_path(&self.runtime)?,
            // td-app validates the declared entry; this is what launches.
            Some(declared) if declared.entry != self.entry => {
                return Err(format!(
                    "application {} launches {:?}, not its Flathub declaration's {:?}",
                    self.name, self.entry, declared.entry
                ));
            }
            Some(_) => {}
        }
        validate_entry(&self.entry)?;
        if self.environment.len() > MAX_SPEC_ENVIRONMENT_ENTRIES {
            return Err(format!(
                "an application spec may carry at most {MAX_SPEC_ENVIRONMENT_ENTRIES} environment entries"
            ));
        }
        for (name, value) in &self.environment {
            validate_environment_name(name)?;
            validate_environment_value(value)?;
            if name.starts_with("LD_") && name != "LD_LIBRARY_PATH" {
                return Err(format!(
                    "application environment {name:?} controls the dynamic loader and is not allowed in a jail spec"
                ));
            }
        }
        let pulse_requested = self
            .permissions
            .sockets()
            .any(|socket| socket == crate::permissions::PermissionSocket::PulseAudio);
        let expected_server =
            pulse_requested.then_some(crate::permissions::APPLICATION_PULSE_SERVER);
        let expected_config =
            pulse_requested.then_some(crate::permissions::APPLICATION_PULSE_CONFIG_PATH);
        if self.environment.get("PULSE_SERVER").map(String::as_str) != expected_server
            || self
                .environment
                .get("PULSE_CLIENTCONFIG")
                .map(String::as_str)
                != expected_config
        {
            return Err(
                "application Pulse environment does not match its pulseaudio socket grant".into(),
            );
        }
        // The reviewed loader path, or None where the policy names no package
        // library root: that application is held to carrying no variable.
        let loader_path = flathub
            .map(|declared| declared.runtime.name)
            .or_else(|| runtime_recipe_name(&self.runtime))
            .and_then(|runtime| dynamic_application_policy(&self.name, runtime))
            .map(|policy| policy.library_paths().join(":"))
            .filter(|path| !path.is_empty());
        match (
            loader_path,
            self.environment.get("LD_LIBRARY_PATH").map(String::as_str),
        ) {
            (Some(expected), Some(value)) if value == expected => {}
            (Some(_), _) => {
                return Err(
                    "application spec does not carry its exact reviewed loader path".into(),
                );
            }
            (None, None) => {}
            (None, Some(_)) => {
                return Err("application spec carries an unreviewed LD_LIBRARY_PATH policy".into());
            }
        }
        self.permissions.resources().complete_or_default()?;
        let size = self.to_keyfile().len();
        if size > MAX_APPLICATION_SPEC_BYTES {
            return Err(format!(
                "application spec would be {size} bytes; the limit is {MAX_APPLICATION_SPEC_BYTES}"
            ));
        }
        Ok(())
    }
}

fn runtime_recipe_name(path: &str) -> Option<&str> {
    let package = runtime_store_name(path).ok()?;
    [
        "freedesktop-platform-25-08",
        "empty-runtime",
        "static-runtime",
    ]
    .into_iter()
    .find(|name| {
        package == *name
            || package
                .strip_prefix(*name)
                .is_some_and(|suffix| suffix.starts_with('-'))
    })
}

fn runtime_store_name(path: &str) -> Result<&str, String> {
    const STORE_HASH_ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";

    let basename = path
        .strip_prefix("/td/store/")
        .ok_or("application runtime path must be a full `/td/store' path")?;
    let digest = basename
        .as_bytes()
        .get(..32)
        .ok_or("application runtime path has no 32-character store digest")?;
    if !digest.iter().all(|byte| STORE_HASH_ALPHABET.contains(byte))
        || basename.as_bytes().get(32) != Some(&b'-')
    {
        return Err("application runtime path has a malformed store basename".into());
    }
    let name = basename
        .get(33..)
        .ok_or("application runtime path has a malformed store name")?;
    if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
        return Err("application runtime path is not one canonical store child".into());
    }
    Ok(name)
}

fn validate_runtime_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("application runtime path is empty".into());
    }
    if path.len() > MAX_RUNTIME_PATH_BYTES {
        return Err(format!(
            "application runtime path is {} bytes; the limit is {MAX_RUNTIME_PATH_BYTES}",
            path.len()
        ));
    }
    if path.bytes().any(|byte| byte.is_ascii_control()) {
        return Err("application runtime path contains a control byte".into());
    }
    runtime_store_name(path)?;
    Ok(())
}

fn validate_file_shape(text: &str) -> Result<(), String> {
    if text.len() > MAX_APPLICATION_SPEC_BYTES {
        return Err(format!(
            "application spec is {} bytes; the limit is {MAX_APPLICATION_SPEC_BYTES}",
            text.len()
        ));
    }
    if text.is_empty() {
        return Err("application spec is empty".into());
    }
    if !text.ends_with('\n') {
        return Err("application spec lacks a trailing newline".into());
    }
    if text.contains('\r') {
        return Err("application spec contains a carriage return".into());
    }
    if text.contains('\0') {
        return Err("application spec contains a NUL byte".into());
    }
    Ok(())
}

fn set_once(slot: &mut Option<String>, value: &str, key: &str, line: usize) -> Result<(), String> {
    if slot.is_some() {
        return Err(at_line(
            line,
            &format!("duplicate application spec key {key:?}"),
        ));
    }
    *slot = Some(value.to_string());
    Ok(())
}

fn push_key(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push('=');
    out.push_str(value);
    out.push('\n');
}

fn at_line(line: usize, reason: &str) -> String {
    format!("application spec line {line}: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::{ApplicationDeclaration, ApplicationProvenance};
    use crate::flathub_app::{flathub_source, valid_ref, FLATHUB_RUNTIMES, FLATHUB_SOURCES};
    use crate::permissions::{BusAccess, FilesystemAccess, PermissionSocket};

    fn manifest() -> ApplicationManifest {
        ApplicationDeclaration::new("empty-runtime", "/app/bin/rg")
            .unwrap()
            .with_alias("org.td.ripgrep")
            .unwrap()
            .manifest("ripgrep-seed", "15.2.0", ApplicationProvenance::Foreign)
            .unwrap()
    }

    #[test]
    fn compiler_binds_the_full_runtime_and_effective_environment() {
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1";
        let spec = ApplicationSpec::compile(&manifest(), runtime, PermissionPolicy::new()).unwrap();
        assert_eq!(spec.name(), "ripgrep-seed");
        let dri = PermissionPolicy::parse("format=1\n[Context]\ndevices=dri\n").unwrap();
        assert!(ApplicationSpec::compile(&manifest(), runtime, dri).is_err());
        assert_eq!(spec.runtime(), runtime);
        assert_eq!(spec.entry(), "/app/bin/rg");
        let environment: BTreeMap<&str, &str> = spec.environment().collect();
        assert_eq!(environment.get("PATH"), Some(&"/app/bin:/usr/bin"));
        assert_eq!(environment.get("FLATPAK_ID"), Some(&"org.td.ripgrep"));
        assert_eq!(
            environment.get("DBUS_SESSION_BUS_ADDRESS"),
            Some(&format!("unix:path=/run/user/{APPLICATION_UID}/bus").as_str())
        );
        assert_eq!(
            environment.get("XDG_RUNTIME_DIR"),
            Some(&format!("/run/user/{APPLICATION_UID}").as_str())
        );
        assert!(!spec.to_keyfile().contains("provenance="));
        assert_eq!(ApplicationSpec::parse(&spec.to_keyfile()).unwrap(), spec);
    }

    #[test]
    fn only_the_static_web_entry_can_request_native_rendering() {
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-static-runtime-1";
        for (name, entry, allowed) in [
            ("web", "/app/bin/td-web", true),
            ("web", "/app/bin/other", false),
            ("mail", "/app/bin/td-web", false),
        ] {
            let manifest = ApplicationDeclaration::new("static-runtime", entry)
                .unwrap()
                .manifest(name, "0.1", ApplicationProvenance::Source)
                .unwrap();
            let policy = PermissionPolicy::new().with_dri().unwrap();
            let compiled = ApplicationSpec::compile(&manifest, runtime, policy);
            assert_eq!(compiled.is_ok(), allowed);
            if let Ok(spec) = compiled {
                assert_eq!(ApplicationSpec::parse(&spec.to_keyfile()).unwrap(), spec);
            }
        }
    }

    #[test]
    fn data_only_static_runtime_round_trips_without_loader_overrides() {
        let manifest = ApplicationDeclaration::new("static-runtime", "/app/bin/mail")
            .unwrap()
            .manifest("mail", "0.1", ApplicationProvenance::Source)
            .unwrap();
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-static-runtime-1";
        let spec = ApplicationSpec::compile(&manifest, runtime, PermissionPolicy::new()).unwrap();
        assert_eq!(ApplicationSpec::parse(&spec.to_keyfile()).unwrap(), spec);
        assert!(!spec
            .environment()
            .any(|(name, _)| name.starts_with("LD_") || name == "LIBGL_ALWAYS_SOFTWARE"));
        let unreviewed = ApplicationDeclaration::new("unreviewed-runtime", "/app/bin/mail")
            .unwrap()
            .manifest("mail", "0.1", ApplicationProvenance::Source)
            .unwrap();
        assert!(ApplicationSpec::compile(
            &unreviewed,
            &runtime.replace("-static-runtime-1", "-unreviewed-runtime-1"),
            PermissionPolicy::new(),
        )
        .is_err());
    }

    #[test]
    fn permissions_are_embedded_without_a_second_format_key() {
        let policy = PermissionPolicy::new()
            .with_network()
            .unwrap()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_filesystem("xdg-download", FilesystemAccess::ReadOnly, false)
            .unwrap()
            .with_session_bus("org.example.Search", BusAccess::Talk)
            .unwrap()
            .with_memory_high(48 * 1024 * 1024)
            .unwrap()
            .with_memory_max(64 * 1024 * 1024)
            .unwrap()
            .with_pids_max(32)
            .unwrap()
            .with_cpu_max(50_000, 100_000)
            .unwrap();
        let spec = ApplicationSpec::compile(
            &manifest(),
            "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1",
            policy.clone(),
        )
        .unwrap();
        let text = spec.to_keyfile();
        assert_eq!(text.matches("format=1\n").count(), 1);
        assert!(!text.contains("format=2\n"));
        assert!(text.contains("[Context]\nshared=network\nsockets=wayland\n"));
        assert!(text.contains("[Filesystem]\nxdg-download=ro\n"));
        assert!(text.contains("cpu-max=50000 100000\n"));
        assert_eq!(
            ApplicationSpec::parse(&text).unwrap().permissions(),
            &policy
        );
    }

    #[test]
    fn a_memory_share_selects_the_embedded_format_3_grammar() {
        let policy = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_memory_high_share(48 * 1024 * 1024, 25)
            .unwrap()
            .with_memory_max_share(64 * 1024 * 1024, 35)
            .unwrap()
            .with_pids_max(32)
            .unwrap()
            .with_cpu_max(50_000, 100_000)
            .unwrap();
        let spec = ApplicationSpec::compile(
            &manifest(),
            "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1",
            policy.clone(),
        )
        .unwrap();
        let text = spec.to_keyfile();
        assert_eq!(text.matches("format=").count(), 1);
        assert!(text.contains(
            "[Resources]\nmemory-high=50331648 25%\nmemory-max=67108864 35%\npids-max=32\n"
        ));
        assert_eq!(
            ApplicationSpec::parse(&text).unwrap().permissions(),
            &policy
        );
        // Without cpu-max the share has no grammar to embed in.
        let without_cpu = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_memory_high(48 * 1024 * 1024)
            .unwrap()
            .with_memory_max_share(64 * 1024 * 1024, 35)
            .unwrap()
            .with_pids_max(32)
            .unwrap();
        assert!(ApplicationSpec::compile(
            &manifest(),
            "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1",
            without_cpu,
        )
        .unwrap_err()
        .contains("a memory share requires cpu-max"));
    }

    #[test]
    fn package_loader_controls_are_refused_at_compilation() {
        for name in ["LD_PRELOAD", "LD_AUDIT", "LD_LIBRARY_PATH", "LD_DEBUG"] {
            let declaration = ApplicationDeclaration::new("empty-runtime", "/app/bin/rg")
                .unwrap()
                .with_environment(name, "/app/value")
                .unwrap();
            let manifest = declaration
                .manifest("ripgrep-seed", "15.2.0", ApplicationProvenance::Foreign)
                .unwrap();
            let error = ApplicationSpec::compile(
                &manifest,
                "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1",
                PermissionPolicy::new(),
            )
            .unwrap_err();
            assert!(error.contains("dynamic loader"), "{name}: {error}");
        }
    }

    /// A manifest may not set what the jail pins.
    ///
    /// The failure this prevents is not a security one — td-jail refuses the
    /// spec either way — it is a package that compiles and then cannot start,
    /// reported by the sandbox at launch rather than by the compiler that had
    /// the manifest in its hands.
    #[test]
    fn package_overrides_of_jail_pinned_variables_are_refused_at_compilation() {
        for name in [
            "DBUS_SESSION_BUS_ADDRESS",
            "FLATPAK_ID",
            "HOME",
            "PULSE_CLIENTCONFIG",
            "PULSE_SERVER",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
        ] {
            let declaration = ApplicationDeclaration::new("empty-runtime", "/app/bin/rg")
                .unwrap()
                .with_environment(name, "/app/value")
                .unwrap();
            let manifest = declaration
                .manifest("ripgrep-seed", "15.2.0", ApplicationProvenance::Foreign)
                .unwrap();
            let error = ApplicationSpec::compile(
                &manifest,
                "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1",
                PermissionPolicy::new(),
            )
            .unwrap_err();
            assert!(
                error.contains("fixed by the jail contract"),
                "{name}: {error}"
            );
        }
    }

    /// `TERM` and `TERMINFO` are the terminal grant's to supply. Without the
    /// grant a manifest may still set them: there is no terminal for the
    /// value to misdescribe.
    #[test]
    fn terminal_environment_is_refused_only_under_the_terminal_grant() {
        for name in ["TERM", "TERMINFO"] {
            let manifest = ApplicationDeclaration::new("empty-runtime", "/app/bin/rg")
                .unwrap()
                .with_environment(name, "dumb")
                .unwrap()
                .manifest("ripgrep-seed", "15.2.0", ApplicationProvenance::Foreign)
                .unwrap();
            let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1";
            let error = ApplicationSpec::compile(
                &manifest,
                runtime,
                PermissionPolicy::new().with_terminal().unwrap(),
            )
            .unwrap_err();
            assert!(
                error.contains("supplied by the devices=tty grant"),
                "{name}: {error}"
            );
            let spec =
                ApplicationSpec::compile(&manifest, runtime, PermissionPolicy::new()).unwrap();
            assert_eq!(spec.environment.get(name).map(String::as_str), Some("dumb"));
        }
    }

    #[test]
    fn compiler_refuses_an_unreviewed_runtime_policy() {
        let manifest = ApplicationDeclaration::new("future-runtime", "/app/bin/app")
            .unwrap()
            .manifest("app", "1", ApplicationProvenance::Source)
            .unwrap();
        let error = ApplicationSpec::compile(
            &manifest,
            "/td/store/0123456789abcdfghijklmnpqrsvwxyz-future-runtime-1",
            PermissionPolicy::new(),
        )
        .unwrap_err();
        assert!(error.contains("no compiled environment policy"), "{error}");
    }

    #[test]
    fn freedesktop_25_08_policy_forces_software_mesa() {
        let declaration =
            ApplicationDeclaration::new("freedesktop-platform-25-08", "/app/bin/firefox")
                .unwrap()
                .with_environment("MOZ_DISABLE_AUTO_SAFE_MODE", "1")
                .unwrap()
                .with_environment("MOZ_ENABLE_WAYLAND", "1")
                .unwrap();
        let manifest = declaration
            .manifest("firefox", "154.0", ApplicationProvenance::Foreign)
            .unwrap();
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08-25.08";
        let spec = ApplicationSpec::compile(&manifest, runtime, PermissionPolicy::new()).unwrap();
        let environment = spec.environment().collect::<BTreeMap<_, _>>();
        assert_eq!(environment.get("LIBGL_ALWAYS_SOFTWARE"), Some(&"1"));
        assert_eq!(
            environment.get("LD_LIBRARY_PATH"),
            Some(&"/app/lib:/app/lib/firefox")
        );
        assert_eq!(environment.get("MOZ_DISABLE_AUTO_SAFE_MODE"), Some(&"1"));
        assert_eq!(environment.get("MOZ_ENABLE_WAYLAND"), Some(&"1"));
        let text = spec.to_keyfile();
        assert_eq!(ApplicationSpec::parse(&text).unwrap(), spec);
        assert!(ApplicationSpec::parse(&text.replace(
            "LD_LIBRARY_PATH=/app/lib:/app/lib/firefox",
            "LD_LIBRARY_PATH=/app/lib"
        ))
        .is_err());
        let malformed_store = text.replacen("runtime=/td/store/0", "runtime=/td/store/e", 1);
        let error = ApplicationSpec::parse(&malformed_store).unwrap_err();
        assert!(error.contains("malformed store basename"), "{error}");

        let overridden =
            ApplicationDeclaration::new("freedesktop-platform-25-08", "/app/bin/firefox")
                .unwrap()
                .with_environment("LIBGL_ALWAYS_SOFTWARE", "0")
                .unwrap()
                .manifest("firefox", "154.0", ApplicationProvenance::Foreign)
                .unwrap();
        let error =
            ApplicationSpec::compile(&overridden, runtime, PermissionPolicy::new()).unwrap_err();
        assert!(
            error.contains("Freedesktop 25.08 runtime policy"),
            "{error}"
        );
    }

    /// The declared runtime ref in place of a store path: Firefox's spec then
    /// names its app ref too, and keeps every policy its store form had.
    #[test]
    fn a_flathub_spec_names_its_declared_refs() {
        let firefox = flathub_source("firefox").unwrap();
        let manifest =
            ApplicationDeclaration::new("freedesktop-platform-25-08", "/app/bin/firefox")
                .unwrap()
                .manifest("firefox", "154.0", ApplicationProvenance::Foreign)
                .unwrap();
        let spec = ApplicationSpec::compile(
            &manifest,
            firefox.runtime.exact_ref,
            PermissionPolicy::new(),
        )
        .unwrap();
        assert_eq!(spec.source(), Some(firefox.application));
        assert_eq!(spec.runtime(), firefox.runtime.exact_ref);
        let text = spec.to_keyfile();
        let policy = dynamic_application_policy(firefox.name, firefox.runtime.name).unwrap();
        let software = policy.library_paths().join(":");
        let gpu = policy.gl_library_path.unwrap();
        assert_eq!(gpu, format!("{software}:{}", flathub_app::GL_LIBRARY_PATH));
        // The compiled spec always carries the fallback.
        assert!(ApplicationSpec::parse(&text.replace(&software, gpu)).is_err());
        assert!(text.starts_with(
            "format=1\nname=firefox\nsource=app/org.mozilla.firefox/x86_64/stable\n\
             runtime=runtime/org.freedesktop.Platform/x86_64/25.08\nentry=/app/bin/firefox\n"
        ));
        assert_eq!(ApplicationSpec::parse(&text).unwrap(), spec);
        let environment = spec.environment().collect::<BTreeMap<_, _>>();
        assert_eq!(
            environment.get("LD_LIBRARY_PATH"),
            Some(&"/app/lib:/app/lib/firefox")
        );
        // A store runtime carries no source, and a ref names no other.
        let store = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08";
        let dri = PermissionPolicy::parse("format=1\n[Context]\ndevices=dri\n").unwrap();
        let gl =
            ApplicationSpec::compile(&manifest, firefox.runtime.exact_ref, dri.clone()).unwrap();
        assert_eq!(ApplicationSpec::parse(&gl.to_keyfile()).unwrap(), gl);
        assert!(
            ApplicationSpec::parse(&gl.to_keyfile().replace("LIBGL_ALWAYS_SOFTWARE=1\n", ""))
                .is_err()
        );
        assert!(ApplicationSpec::compile(&manifest, store, dri)
            .unwrap_err()
            .contains("devices=dri"));
        assert_eq!(
            ApplicationSpec::compile(&manifest, store, PermissionPolicy::new())
                .unwrap()
                .source(),
            None
        );
        let without_source = text.replace("source=app/org.mozilla.firefox/x86_64/stable\n", "");
        assert!(ApplicationSpec::parse(&without_source).is_err());
        let other = text.replace("x86_64/25.08", "x86_64/24.08");
        assert!(ApplicationSpec::parse(&other).is_err());

        let firefox = flathub_source("firefox").unwrap();
        // Only the declared runtime's policy may run on its ref.
        let manifest = ApplicationDeclaration::new("static-runtime", firefox.entry)
            .unwrap()
            .manifest("firefox", "1", ApplicationProvenance::Foreign)
            .unwrap();
        let error = ApplicationSpec::compile(
            &manifest,
            firefox.runtime.exact_ref,
            PermissionPolicy::new(),
        )
        .unwrap_err();
        assert!(error.contains("not its Flathub runtime"), "{error}");
        // td-app validates the declared entry, so a ref launches no other.
        let manifest = ApplicationDeclaration::new("freedesktop-platform-25-08", "/app/bin/other")
            .unwrap()
            .manifest("firefox", "1", ApplicationProvenance::Foreign)
            .unwrap();
        let error = ApplicationSpec::compile(
            &manifest,
            firefox.runtime.exact_ref,
            PermissionPolicy::new(),
        )
        .unwrap_err();
        assert!(error.contains("not its Flathub declaration's"), "{error}");
    }

    /// An application without a package library root compiles to NO loader
    /// variable, which is what td-jail holds every non-Firefox application to;
    /// an empty `LD_LIBRARY_PATH=` would compile and be refused at launch.
    #[test]
    fn a_policy_without_library_roots_carries_no_loader_path() {
        let manifest =
            ApplicationDeclaration::new("freedesktop-platform-25-08", "/app/bin/fixture")
                .unwrap()
                .with_environment("DISABLE_UPDATES", "1")
                .unwrap()
                .manifest("fixture", "1", ApplicationProvenance::Foreign)
                .unwrap();
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-freedesktop-platform-25-08-25.08";
        let spec = ApplicationSpec::compile(&manifest, runtime, PermissionPolicy::new()).unwrap();
        let environment = spec.environment().collect::<BTreeMap<_, _>>();
        assert_eq!(environment.get("LD_LIBRARY_PATH"), None);
        assert_eq!(environment.get("LIBGL_ALWAYS_SOFTWARE"), Some(&"1"));
        let text = spec.to_keyfile();
        assert!(!text.contains("LD_LIBRARY_PATH"), "{text}");
        assert_eq!(ApplicationSpec::parse(&text).unwrap(), spec);
        let emptied = text.replacen(
            "DISABLE_UPDATES=1\n",
            "DISABLE_UPDATES=1\nLD_LIBRARY_PATH=\n",
            1,
        );
        assert_ne!(emptied, text);
        let error = ApplicationSpec::parse(&emptied).unwrap_err();
        assert!(error.contains("unreviewed LD_LIBRARY_PATH"), "{error}");
    }

    /// td-jail keeps its own copy of the loader-path answer, because it is a
    /// standalone crate that cannot read this table. Two tables that agree
    /// only by convention drift the first time one gains an entry, so this
    /// holds td-jail's `reviewed_loader_library_path` to every entry here: an
    /// application with library roots has an arm returning a constant whose
    /// definition is exactly that joined path, and one without is not named
    /// in the function at all, which td-jail reads as "no variable". The
    /// runtime is held only as a literal the crate names somewhere; td-jail
    /// matches it through a boolean this test does not model.
    #[test]
    fn td_jail_answers_every_policy_entry_the_same_way() {
        let jail = include_str!("../../td-jail/src/authority.rs");
        let start = jail
            .find("fn reviewed_loader_library_path(")
            .expect("td-jail's loader-path function");
        let body = &jail[start..];
        let body = &body[..body.find("\n}\n").expect("the function's end")];
        for (name, runtime, policy) in DYNAMIC_APPLICATION_POLICIES {
            if policy.library_paths().is_empty() {
                assert!(
                    !body.contains(&format!("\"{name}\"")),
                    "td-jail names {name} in its loader-path answer; the engine names no path"
                );
                continue;
            }
            let arm = format!("(\"{name}\", true) => Some(");
            let at = body
                .find(&arm)
                .unwrap_or_else(|| panic!("td-jail has no loader-path arm for {name}"));
            let constant = body[at + arm.len()..]
                .split(')')
                .next()
                .unwrap_or_default()
                .trim();
            let definition = format!(
                "const {constant}: &str = \"{}\";",
                policy.library_paths().join(":")
            );
            assert!(
                jail.contains(&definition),
                "td-jail's arm for {name} returns {constant}, which is not defined as this \
                 table's path: expected `{definition}`"
            );
            assert!(
                jail.contains(&format!("\"{runtime}\"")),
                "td-jail does not name the runtime {runtime} for {name}"
            );
        }
    }

    #[test]
    fn pulse_environment_is_derived_from_the_socket_grant() {
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1";
        let permissions = PermissionPolicy::new()
            .with_socket(PermissionSocket::Wayland)
            .unwrap()
            .with_socket(PermissionSocket::PulseAudio)
            .unwrap();
        let spec = ApplicationSpec::compile(&manifest(), runtime, permissions).unwrap();
        assert_eq!(
            spec.environment().find(|(name, _)| *name == "PULSE_SERVER"),
            Some(("PULSE_SERVER", crate::permissions::APPLICATION_PULSE_SERVER))
        );
        assert_eq!(
            spec.environment()
                .find(|(name, _)| *name == "PULSE_CLIENTCONFIG"),
            Some((
                "PULSE_CLIENTCONFIG",
                crate::permissions::APPLICATION_PULSE_CONFIG_PATH
            ))
        );
        let without = spec.to_keyfile().replace(
            &format!(
                "PULSE_SERVER={}\n",
                crate::permissions::APPLICATION_PULSE_SERVER
            ),
            "",
        );
        assert!(ApplicationSpec::parse(&without).is_err());
        let without_config = spec.to_keyfile().replace(
            &format!(
                "PULSE_CLIENTCONFIG={}\n",
                crate::permissions::APPLICATION_PULSE_CONFIG_PATH
            ),
            "",
        );
        assert!(ApplicationSpec::parse(&without_config).is_err());
        let no_grant = ApplicationSpec::compile(&manifest(), runtime, PermissionPolicy::new())
            .unwrap()
            .to_keyfile();
        let injected = no_grant.replace(
            "WAYLAND_DISPLAY=wayland-0\n",
            &format!(
                "PULSE_SERVER={}\nWAYLAND_DISPLAY=wayland-0\n",
                crate::permissions::APPLICATION_PULSE_SERVER
            ),
        );
        assert!(ApplicationSpec::parse(&injected).is_err());
    }

    #[test]
    fn compiler_refuses_incomplete_or_unaligned_resource_policy() {
        let runtime = "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1";
        let partial = PermissionPolicy::new().with_pids_max(32).unwrap();
        let error = ApplicationSpec::compile(&manifest(), runtime, partial).unwrap_err();
        assert!(error.contains("must set memory-high, memory-max and pids-max together"));

        let unaligned = PermissionPolicy::new()
            .with_memory_high(48 * 1024 * 1024 + 1)
            .unwrap()
            .with_memory_max(64 * 1024 * 1024)
            .unwrap()
            .with_pids_max(32)
            .unwrap();
        let error = ApplicationSpec::compile(&manifest(), runtime, unaligned).unwrap_err();
        assert!(error.contains("must be aligned to the 4096-byte target page size"));
    }

    #[test]
    fn parser_refuses_noncanonical_and_malformed_specs() {
        let spec = ApplicationSpec::compile(
            &manifest(),
            "/td/store/0123456789abcdfghijklmnpqrsvwxyz-empty-runtime-1",
            PermissionPolicy::new(),
        )
        .unwrap();
        let text = spec.to_keyfile();
        assert!(ApplicationSpec::parse(&text.replace("format=1\n", "format = 1\n")).is_err());
        assert!(ApplicationSpec::parse(text.trim_end()).is_err());
        assert!(ApplicationSpec::parse(
            &text.replace("runtime=/td/store/", "runtime=/td/store/../")
        )
        .is_err());
        assert!(
            ApplicationSpec::parse(&text.replace("runtime=/td/store/", "runtime=/gnu/store/"))
                .is_err()
        );
        assert!(
            ApplicationSpec::parse(&text.replace("-empty-runtime-1", "/nested-runtime")).is_err()
        );
        assert!(ApplicationSpec::parse(&format!("{text}[Unknown]\nx=y\n")).is_err());
    }

    #[test]
    fn flathub_declarations_are_sorted_unique_and_name_their_policies() {
        let names: Vec<&str> = FLATHUB_SOURCES.iter().map(|source| source.name).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted);
        for source in FLATHUB_SOURCES {
            crate::ostree::validate_exact_ref(source.application).unwrap();
            assert!(valid_ref(source.application) && source.application.starts_with("app/"));
            assert!(source.entry.starts_with("/app/"));
            assert!(dynamic_application_policy(source.name, source.runtime.name).is_some());
        }
        assert_eq!(flathub_source("firefox").unwrap().entry, "/app/bin/firefox");
        assert!(flathub_source("mail").is_none());
    }

    #[test]
    fn flathub_runtimes_are_sorted_unique_and_every_application_names_one() {
        let names: Vec<&str> = FLATHUB_RUNTIMES
            .iter()
            .map(|runtime| runtime.name)
            .collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names, sorted);
        let mut refs: Vec<&str> = FLATHUB_RUNTIMES
            .iter()
            .map(|runtime| runtime.exact_ref)
            .collect();
        refs.sort_unstable();
        refs.dedup();
        assert_eq!(refs.len(), FLATHUB_RUNTIMES.len());
        for runtime in FLATHUB_RUNTIMES {
            crate::ostree::validate_exact_ref(runtime.exact_ref).unwrap();
            assert!(valid_ref(runtime.exact_ref) && runtime.exact_ref.starts_with("runtime/"));
        }
        for source in FLATHUB_SOURCES {
            assert!(
                FLATHUB_RUNTIMES.contains(&source.runtime),
                "{}",
                source.name
            );
        }
    }
}
