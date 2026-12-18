use crate::types::Recipe;

/// td-term, the terminal (td-term/DESIGN.md), built as a TARGET recipe from
/// the checkout's own trees. The crate depends on the shared UI toolkit
/// `td-ui` by path for the renderer and the terminal model, keyboard
/// encoder and terminfo compiler it reexports from td-widgets, and on
/// `td-pty` for the PTY. td-widgets mounts the compositor's font reader,
/// pinned Unifont face and Wayland wire codec. The toolkit embeds licence notices
/// under `td-compositor/assets`. The widgets mount its record filter.
/// td-fs, whose atomic replace installs the
/// runtime terminfo entry and whose bounded read takes the status and
/// passwd files, is staged too. Its lock lists only itself, td-alloc,
/// td-gpu-linux and its encoder td-gpu,
/// td-fs, td-pty and td-ui with td-ui's td-draw, td-keyboard, td-widgets, td-encoding, td-coverage, td-pixels, td-font, td-math and
/// td-std, so the
/// closure is std and the vendor set is
/// empty; the binary
/// is linked fully static, as every td-owned program in the system tree is. The compiled
/// terminfo entry is data this binary writes, so `td-term-terminfo` produces
/// it from this output; `td-term-test` is the realized-output check.
pub fn recipe() -> Recipe {
    Recipe::rust("td-term", "0.1.0")
        .local_source("td-term")
        .local_source_trees(&[
            "td-fs",
            "td-alloc",
            "td-gpu",
            "td-gpu-linux",
            "td-pty",
            "td-draw",
            "td-widgets",
            "td-keyboard",
            "td-encoding",
            "td-ui",
            "td-font",
            "td-coverage",
            "td-pixels",
            "td-math",
            "td-std",
            "td-compositor",
        ])
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .cargo_subdir("td-term")
        .cargo_lock("td-term/Cargo.lock")
        .static_link()
        .bins(&["td-term"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::TD_TERM_RUNTIME_MARKER;

    #[test]
    fn static_checkout_package_has_the_complete_toolkit_source_closure() {
        let r = recipe();
        assert_eq!(r.source_input.as_deref(), Some("td-term-source"));
        assert_eq!(r.local_source.as_deref(), Some("td-term"));
        assert_eq!(
            r.local_source_trees,
            Some(vec![
                "td-fs".into(),
                "td-alloc".into(),
                "td-gpu".into(),
                "td-gpu-linux".into(),
                "td-pty".into(),
                "td-draw".into(),
                "td-widgets".into(),
                "td-keyboard".into(),
                "td-encoding".into(),
                "td-ui".into(),
                "td-font".into(),
                "td-coverage".into(),
                "td-pixels".into(),
                "td-math".into(),
                "td-std".into(),
                "td-compositor".into()
            ])
        );
        assert_eq!(r.cargo_subdir.as_deref(), Some("td-term"));
        assert_eq!(r.cargo_lock.as_deref(), Some("td-term/Cargo.lock"));
        assert_eq!(r.static_link, Some(true));
        assert_eq!(r.bins, Some(vec!["td-term".into()]));
        assert!(crate::source_pins::by_key("td-term-source").is_none());
    }

    /// The terminal's readiness marker is the boot oracle's first-client
    /// proof, and the ladder's copy and the one td-term prints live in crates
    /// that cannot import each other, so the literal is pinned here.
    #[test]
    fn the_readiness_marker_is_the_one_the_boot_check_reads() {
        let ready = include_str!("../../../td-term/src/ready.rs");
        assert!(ready.contains(&format!(
            "pub const MARKER: &str = \"{TD_TERM_RUNTIME_MARKER}\";"
        )));
    }
}
