//! Native control-plane compilation: which cache a runtime closure gets, and
//! the settings that let two builds of one source share it.
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

/// Names a Cargo target directory under the checkout's `.td-build-cache` in
/// which `td-builder` was just built with [`configure`]. Stage0 placement
/// builds there, so Cargo decides whether that build is the one stage0 needs.
pub const STAGE0_TARGET_ENV: &str = "TD_STAGE0_TARGET_DIR";

/// Cargo settings of the placed builder on any host. Its store address covers
/// every byte, and local ThinLTO puts scratch-dependent hashes in promoted
/// names.
pub const STATIC_SETTINGS: &[(&str, &str)] = &[
    ("CARGO_PROFILE_RELEASE_LTO", "off"),
    ("RUSTC_WRAPPER", ""),
    ("RUSTC_WORKSPACE_WRAPPER", ""),
];

/// Give a Cargo command the placed builder's whole configuration on td. The
/// updater's build and stage0's must agree in all of it: Cargo hashes even
/// an empty workspace wrapper into symbol names, and counts the linker
/// variable, which here repeats the flag, when it judges freshness.
pub fn configure(cargo: &mut Command, linker: &Path) -> Result<(), String> {
    cargo
        .envs(STATIC_SETTINGS.iter().copied())
        .env("CARGO_ENCODED_RUSTFLAGS", static_flags(linker)?)
        .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER", linker);
    Ok(())
}

/// `CARGO_ENCODED_RUSTFLAGS` for a static control-plane binary on td, linked
/// by `linker`.
pub fn static_flags(linker: &Path) -> Result<String, String> {
    let linker = linker
        .to_str()
        .filter(|path| !path.contains('\u{1f}'))
        .ok_or("native linker path cannot be encoded as Rust flags")?;
    crate::allocation::format_in(
        &crate::allocation::Alloc::UNLIMITED,
        format_args!(
            "-Ctarget-feature=+crt-static\u{1f}-Crelocation-model=static\u{1f}\
             -Clinker={linker}\u{1f}-Cforce-frame-pointers=yes\u{1f}\
             -Cdebuginfo=line-tables-only"
        ),
    )
    .map_err(|_| "native Rust flags exceed memory".into())
}

/// td's installed tools resolve into immutable store outputs. In particular,
/// a new /bin/cc can link a new loader without Cargo observing an input change.
/// This key separates caches; it does not authenticate cached build outputs.
pub fn key(tools: &[&Path]) -> Result<String, String> {
    let mut identity = b"td-native-runtime-v1\0".to_vec();
    for tool in tools {
        let resolved = fs::canonicalize(tool)
            .map_err(|error| format!("resolve native tool {}: {error}", tool.display()))?;
        identity.extend_from_slice(resolved.as_os_str().as_bytes());
        identity.push(0);
    }
    Ok(crate::sha256::hex_digest(&identity))
}
