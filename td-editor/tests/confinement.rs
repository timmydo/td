#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::Path;

#[test]
fn file_barrier_is_excluded_from_default_builds() {
    let library = include_str!("../src/lib.rs");
    let worker = include_str!("../src/session.rs");
    let manifest = include_str!("../Cargo.toml");
    assert!(library.contains("#[cfg(feature = \"test-file-barrier\")]\nmod test_file_barrier;"));
    assert!(worker.contains("#[cfg(feature = \"test-file-barrier\")]\n    let mut barrier ="));
    assert!(
        worker.contains("#[cfg(feature = \"test-file-barrier\")]\n        if let Some(barrier)")
    );
    assert_eq!(worker.matches("barrier.checkpoint(").count(), 1);
    assert!(worker.contains("#[cfg(feature = \"test-file-barrier\")]\n    queue_gate:"));
    assert!(worker.contains("#[cfg(feature = \"test-file-barrier\")]\n        let queue_gate ="));
    assert!(worker.contains("#[cfg(feature = \"test-file-barrier\")]\n        if let Some(gate)"));
    assert!(worker
        .contains("#[cfg(feature = \"test-file-barrier\")]\n        if matches!(self.pending"));
    assert_eq!(worker.matches("gate.begin(").count(), 1);
    assert_eq!(worker.matches("gate.poll(").count(), 1);
    assert!(manifest.contains("[features]\ntest-file-barrier = []"));
    assert!(!manifest.contains("default ="));
}

fn raw_module_tokens(text: &str) -> usize {
    identifier_count(text, "sys")
}

fn identifier_count(text: &str, identifier: &str) -> usize {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|token| *token == identifier)
        .count()
}

#[test]
fn source_inventory_and_allowances_are_closed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let expected: BTreeSet<_> = [
        "control.rs",
        "directory.rs",
        "files.rs",
        "large.rs",
        "lib.rs",
        "main.rs",
        "path_completion.rs",
        "path_entry.rs",
        "preview.rs",
        "remote.rs",
        "replay.rs",
        "session.rs",
        "sys.rs",
        "test_file_barrier.rs",
        "test_wait.rs",
        "transfer.rs",
        "wayland.rs",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    check_inventory(root, expected, false);
    check_inventory(
        &root.join("../td-editor-model"),
        [
            "directory.rs",
            "command.rs",
            "completion.rs",
            "control_jobs.rs",
            "control_frame.rs",
            "lib.rs",
            "menu.rs",
            "number.rs",
            "replace.rs",
            "review.rs",
            "search.rs",
            "spelling.rs",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        true,
    );
}

#[cfg(test)]
fn check_inventory(root: &Path, expected: BTreeSet<String>, model: bool) {
    assert!(!root.join("build.rs").exists());
    let mut actual = BTreeSet::new();
    for entry in std::fs::read_dir(root.join("src")).unwrap() {
        let entry = entry.unwrap();
        assert!(
            entry.file_type().unwrap().is_file(),
            "no nested or symlinked source"
        );
        let name = entry.file_name().into_string().unwrap();
        actual.insert(name.clone());
        let text = std::fs::read_to_string(entry.path()).unwrap();
        assert_eq!(
            identifier_count(&text, "touch_path"),
            0,
            "td-util alone updates timestamps via touch_path: {name}"
        );
        if !matches!(name.as_str(), "wayland.rs" | "control_frame.rs") {
            assert_eq!(
                identifier_count(&text, "Frames"),
                0,
                "frame owner in {name}"
            );
            assert_eq!(
                identifier_count(&text, "invalidate_caret"),
                0,
                "caret bypass in {name}"
            );
        }
        // The keymap compiler, repeat policy and pointer decoder are td-ui's
        // (`td_ui::keyboard`, `td_ui::repeat`, `td_ui::pointer`), and the
        // client owns the keyboard's state, so no editor file names the
        // compiler or the seat interfaces; the input adapter alone may.
        if name != "wayland.rs" {
            for module in [
                "keyboard",
                "xkb",
                "xkb_syntax",
                "xkb_keys",
                "xkb_symbols",
                "xkb_compat",
            ] {
                assert_eq!(
                    identifier_count(&text, module),
                    0,
                    "compiler access outside input adapter: {name}"
                );
            }
            for interface in ["wl_seat", "wl_keyboard"] {
                assert!(
                    !text.contains(interface),
                    "input binding outside the adapter: {name}"
                );
            }
        }
        // The document core is td-ui's (`td_ui::editor*`), so any module
        // may name it. The rest of the toolkit is reached in a closed set
        // of files: the input adapter, which also paints the minibuffer
        // through `td_ui::chrome` and publishes the control socket and its
        // worker; the crate root, which re-exports the shared font and wire
        // modules; the menu, which composes `td_widgets::chrome`; `control`,
        // whose requests ride the toolkit's framing and envelope and
        // specialise its worker; `replay`, on the toolkit's frame runner;
        // `main`, which prints `td_ui::notices`; `preview`, which paints
        // through `td_ui::raster`; and `transfer`, which re-exports the
        // toolkit's clipboard writer beside its own receiver.
        // `path_entry` reaches the field's model alone. A grouped
        // `td_ui::{` counts as the rest of the toolkit, as does an alias.
        let toolkit = identifier_count(&text, "td_ui") - text.matches("td_ui::editor").count()
            + identifier_count(&text, "td_widgets")
            - text.matches("td_widgets::editor").count();
        if model {
            assert_eq!(identifier_count(&text, "td_ui"), 0);
        } else {
            assert_eq!(identifier_count(&text, "td_widgets"), 0);
        }
        assert!(
            toolkit == 0
                || (model
                    && name == "control_jobs.rs"
                    && toolkit == text.matches("td_widgets::control::").count())
                || (model
                    && name == "control_frame.rs"
                    && toolkit == text.matches("td_widgets::control::").count())
                || (!model
                    && name == "path_entry.rs"
                    && toolkit == text.matches("td_ui::entry_model::").count())
                || matches!(
                    name.as_str(),
                    "wayland.rs"
                        | "lib.rs"
                        | "menu.rs"
                        | "main.rs"
                        | "control.rs"
                        | "replay.rs"
                        | "preview.rs"
                        | "transfer.rs"
                ),
            "toolkit access outside its roster: {name}"
        );
        // The core's test support moves the staleness counter; only a
        // file's tail `mod tests` may call it.
        let production = text
            .rsplit_once("\nmod tests {")
            .map_or(text.as_str(), |(code, _)| code);
        assert_eq!(
            production.matches(".generation_for_test(").count(),
            0,
            "test support in production: {name}"
        );
        // The core's lock forgets dirty documents without a discard permit;
        // the editor has no lock, so it never sends it.
        assert_eq!(
            production.matches("Event::Clear").count(),
            0,
            "a permitless discard in {name}"
        );
        // Re-exporting the toolkit is the crate root's (the
        // core's error, font, wire), `control`'s (the framing and codecs its
        // tests and replay share, public and crate-private) and
        // `transfer`'s (the clipboard writer) alone, so every other file
        // names `td_ui::` paths directly.
        let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(
            compact.matches("pubusetd_ui").count()
                + compact.matches(")usetd_ui").count()
                + compact.matches("pubusetd_widgets").count()
                + compact.matches(")usetd_widgets").count(),
            match name.as_str() {
                "lib.rs" if !model => 3,
                "control.rs" => 2,
                "transfer.rs" => 1,
                _ => 0,
            },
            "toolkit re-export in {name}"
        );
        let budget = match name.as_str() {
            "lib.rs" | "main.rs" => 1,
            _ => 0,
        };
        assert_eq!(
            text.matches("unsafe").count(),
            budget,
            "keyword count in {name}"
        );
        let model_root = model && name == "lib.rs";
        if model_root {
            assert!(compact.contains("#![cfg_attr(not(test),no_std)]"));
            assert!(compact.contains("#![forbid(unsafe_code)]"));
        }
        assert!(
            text.matches("cfg_attr").count() == usize::from(model_root),
            "conditional allowance in {name}"
        );
        assert!(!compact.contains("include!("), "generated source in {name}");
        // The compositor's font and wire sources reach this crate only
        // through td-ui, which mounts them by repository path and pins their
        // contents in its own confinement test; no file here mounts a source.
        assert_eq!(
            compact.matches("#[path=").count(),
            0,
            "source paths in {name}"
        );
        if !model && name == "lib.rs" {
            assert!(compact.starts_with("#![deny(unsafe_code)]"));
            assert!(compact.contains("pubusetd_ui::font;"), "font through td-ui");
            assert!(
                compact.contains("pub(crate)usetd_ui::wire;"),
                "wire through td-ui"
            );
            assert!(
                compact.contains("pubusetd_ui::editor_error::{Error,Result};"),
                "the core's refusals through td-ui"
            );
        }
        assert_eq!(
            raw_module_tokens(&text),
            match name.as_str() {
                "lib.rs" if !model => 1,
                "files.rs" => 3,
                _ => 0,
            },
            "unrostered raw-module access in {name}"
        );
    }
    assert_eq!(actual, expected);
}

#[test]
fn complete_raw_layer_and_production_callers_are_pinned() {
    assert_eq!(
        include_str!("../src/sys.rs").lines().last(),
        Some("pub(super) use td_fs::{has_attributes, rename_entry};")
    );
    let raw = include_str!("../../td-fs/src/entry.rs");
    let hash = raw.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    });
    assert_eq!(
        hash, 0x48b584447b0e2495,
        "review the complete raw layer before updating its fingerprint"
    );
    for pin in [
        "const SYS_FLISTXATTR: usize = 196;",
        "const SYS_LINKAT: usize = 265;",
        "const SYS_UTIMENSAT: usize = 280;",
        "const SYS_FSTATFS: usize = 138;",
        "let mut words = [0u64; 15];",
        "const AT_FDCWD: usize = (-100isize) as usize;",
        "const AT_SYMLINK_FOLLOW: usize = 0x400;",
        "if !meta.is_file() || meta.nlink() != 0",
        "const SYS_RENAMEAT2: usize = 316;",
        "const RENAME_NOREPLACE: usize = 1;",
        "in(\"r10\") a4,",
        "in(\"r8\") a5,",
        "syscall5(number, a1, a2, a3, 0, 0)",
        "syscall3(SYS_FLISTXATTR, file.as_raw_fd() as usize, 0, 0)",
        "#[allow(unsafe_code)]\nfn syscall5(",
    ] {
        assert!(raw.contains(pin), "{pin}");
    }
    // syscall3 zeroes r10, so utimensat follows the final symlink.
    assert_eq!(identifier_count(raw, "SYS_UTIMENSAT"), 2);
    let touch = raw.split_once("pub fn touch_path(").unwrap().1;
    let touch = touch.split_once("\n}").unwrap().0;
    for pin in [
        "const UTIME_NOW: i64 = (1 << 30) - 1;",
        "const UTIME_OMIT: i64 = (1 << 30) - 2;",
        "let mut name = [0u8; 4096];",
        "if bytes.len() >= name.len() {",
        "if bytes.contains(&0) {",
        "name.as_mut_slice().write_all(bytes)?;",
    ] {
        assert!(touch.contains(pin), "{pin}");
    }
    let body: String = touch.lines().map(str::trim).collect();
    assert!(body.contains(concat!(
        "let times = [",
        "if access {reference.map_or([0, UTIME_NOW], |m| [m.atime(), m.atime_nsec()])}",
        " else {[0, UTIME_OMIT]},",
        "if modify {reference.map_or([0, UTIME_NOW], |m| [m.mtime(), m.mtime_nsec()])}",
        " else {[0, UTIME_OMIT]},",
        "];",
        "result(syscall3(SYS_UTIMENSAT,AT_FDCWD,",
        "name.as_ptr() as usize,times.as_ptr() as usize,))",
    )));
    // The clipboard destination's status commands went to td-ui with the
    // writer (UNSAFE.md, td-ui): no fcntl, no descriptor owner here.
    for gone in [
        "SYS_FCNTL",
        "F_GETFL",
        "F_SETFL",
        "O_NONBLOCK",
        "Destination",
    ] {
        assert!(!raw.contains(gone), "{gone} is td-ui's");
    }
    assert!(!raw.contains("#![allow("));
    assert_eq!(raw.matches("core::arch::asm!").count(), 1);
    assert_eq!(raw.matches("from_raw_fd").count(), 0, "no adoption");
    assert_eq!(raw.matches("#[allow(unsafe_code)]").count(), 1);
    // The transfer module keeps the receiver and re-exports the toolkit's
    // writer; it names no raw module and adopts no descriptor.
    let transfer = include_str!("../src/transfer.rs");
    assert_eq!(transfer.matches("crate::sys::").count(), 0);
    assert_eq!(
        transfer
            .matches("pub use td_ui::clipboard::Outgoing;")
            .count(),
        1
    );
    assert!(!transfer.contains("from_raw_fd") && !transfer.contains("as_raw_fd"));
    let files = include_str!("../src/files.rs");
    assert_eq!(files.matches("crate::sys::has_attributes(file)").count(), 1);
    assert!(files.contains("copy_mode_with(location, requested, require_no_attributes)"));
    assert_eq!(files.matches("inspect(&location.parent)?;").count(), 2);
    assert!(files.contains("inspect(&probe.file)?;"));
    assert_eq!(files.matches("crate::sys::").count(), 3);
    assert_eq!(
        files
            .matches("crate::sys::rename_entry(&location.parent, from_name, &destination.parent, to_name)")
            .count(),
        1
    );
    assert_eq!(
        files
            .matches("crate::sys::rename_entry(&location.parent, from, &location.parent, to)")
            .count(),
        1
    );
    // The link is the only other way a new name appears, after exactly the
    // answers that mean the rename is not known.
    assert!(files.contains("Err(e) if matches!(e.raw_os_error(), Some(EINVAL | ENOSYS)) => {"));
    for pin in [
        "const O_NOFOLLOW: i32 = 0o400000;",
        "const O_NONBLOCK: i32 = 0o4000;",
        "const O_DIRECTORY: i32 = 0o200000;",
        ".custom_flags(O_NOFOLLOW | O_NONBLOCK)",
        "temporary.file.sync_all()?;",
        "location.parent.sync_all()?;",
        "fs::rename(&temporary.path, &location.path)?;",
        "fs::hard_link(&temporary.path, &location.path)",
    ] {
        assert!(files.contains(pin), "file transaction pin: {pin}");
    }
    let adapter = include_str!("../src/wayland.rs");
    // The transport and the client over it are td-ui's (UNSAFE.md, td-ui),
    // both right consumers with them: production code reaches each
    // through one import, owns no connection, object table, keyboard or
    // clipboard state of its own, touches the connection only for the
    // four schedule inputs, dispatches every event through the client and
    // pops no right; the tests add the shared peer support, and nothing
    // names the editor's own raw module.
    assert!(!adapter.contains("read_keymap") && !adapter.contains("read_exact_at"));
    assert!(!adapter.contains("Keymap::parse") && !adapter.contains("File::from(fd)"));
    assert_eq!(adapter.matches("crate::sys::").count(), 0);
    assert!(!adapter.contains("from_raw_fd"));
    let production = adapter.split("#[cfg(test)]").next().unwrap();
    assert_eq!(production.matches("td_ui::wayland").count(), 1);
    assert_eq!(
        production
            .matches("use td_ui::wayland::{connect, endpoint};")
            .count(),
        1
    );
    assert_eq!(production.matches("td_ui::client").count(), 1);
    assert_eq!(
        production
            .matches(concat!(
                "use td_ui::client::{run, App, Client, ClipboardEvent, Handled, ",
                "KeyboardEvent, Tag};",
            ))
            .count(),
        1
    );
    assert_eq!(
        production
            .matches("use td_ui::data::{PLAIN, UTF8};")
            .count(),
        1
    );
    assert!(!production.contains("Connection"));
    assert_eq!(
        production
            .matches("Client::new(stream, temporary)?")
            .count(),
        1
    );
    assert_eq!(production.matches("self.client.connection()").count(), 3);
    assert_eq!(production.matches(".pop_descriptor()").count(), 0);
    assert_eq!(production.matches("self.client.receive(").count(), 1);
    assert_eq!(
        production.matches("self.client.offer_selection(").count(),
        1
    );
    assert_eq!(production.matches(".unconfigure(").count(), 0);
    assert_eq!(production.matches(".input_mut(").count(), 0);
    assert_eq!(production.matches(".generation_for_test(").count(), 0);
    assert_eq!(
        production
            .matches("self.client.handle(&message, self.clock)?")
            .count(),
        1
    );
    // The two seat mentions are the scratch notice and the file window's
    // refusal; the seat and its devices are the client's.
    assert_eq!(production.matches("wl_seat").count(), 2);
    assert_eq!(production.matches("client.present(").count(), 1);
    assert_eq!(production.matches("run(&mut window)").count(), 2);
    assert_eq!(
        adapter.matches("td_ui::wayland::peer::drain(peer)").count(),
        1
    );
    // The FIFO-order oracle for a malformed send is td-ui's; the editor's
    // tests push no right by hand.
    assert_eq!(
        adapter
            .matches("td_ui::wayland::peer::push_descriptor(")
            .count(),
        0
    );
}

#[test]
fn native_prompt_inspection_is_borrow_only_and_cannot_dispatch_or_poll() {
    let source = include_str!("../src/wayland.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    let query = production
        .split("fn control_prompt_state(&self,")
        .nth(1)
        .unwrap();
    let query = query.split("\n    fn ").next().unwrap();
    for pin in [
        "snapshot.write_fields(",
        "self.frames.input_generation()?",
        "self.write_control_dialog(",
        "self.control_key_available()",
    ] {
        assert!(query.contains(pin), "{pin}");
    }
    for forbidden in [
        "dispatch(",
        ".take(",
        ".poll(",
        ".step(",
        ".repeat(",
        "invalidate(",
        "self.client",
        "self.control_mutation_accepted",
        "self.notify(",
    ] {
        assert!(!query.contains(forbidden), "{forbidden}");
    }
    let reads = production.split("fn control_query(&self,").nth(1).unwrap();
    let reads = reads.split("\n    fn ").next().unwrap();
    assert!(reads.contains("Operation::PromptState"));
    assert!(reads.contains("self.control_prompt_state(out)"));
    let dispatch = production.split("fn control_response(").nth(1).unwrap();
    let dispatch = dispatch.split("\n    fn ").next().unwrap();
    let mut prior = 0;
    for pin in [
        "if !request.is_mutating()",
        "return self.control_query(request)",
        "request.mutation(String::new(), || self.control_command(request))",
        "Err(refusal) => return refusal",
        "self.sync_prompt_layout()",
    ] {
        let offset = dispatch.find(pin).unwrap();
        assert!(offset > prior, "{pin}");
        prior = offset;
    }
    assert_eq!(production.matches("self.control_command(").count(), 1);
    let control = include_str!("../src/control.rs");
    let fields = control.split("fn write_fields(").nth(1).unwrap();
    let fields = fields.split("\n    }").next().unwrap();
    assert!(fields.trim_start().starts_with("&self,"));
    assert!(
        fields.find("text.len() > PROMPT_BYTES").unwrap()
            < fields.find("HexField(self.text.as_bytes())").unwrap()
    );
}

#[test]
fn native_prompt_answers_pin_context_before_cleanup_and_never_route_global_keys() {
    let source = include_str!("../src/wayland.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    let answer = production
        .split("fn control_prompt_answer(")
        .nth(1)
        .unwrap();
    let answer = answer.split("\n    fn ").next().unwrap();
    let cleanup = answer.find("self.stop_pointer()").unwrap();
    for guard in [
        "self.client.closed()",
        "self.quitting",
        "self.prompt.is_some()",
        "self.closing.is_some()",
        "self.conflict.is_some()",
        "self.reloading.is_some()",
        "self.menu.is_some()",
        "self.activation_serial.is_some()",
        "*generation == 0",
        "self.frames.input_generation()?",
        "actual != (*tab, *revision)",
        "answer.validate_and_chord(*kind)?",
        ".checked_add(8)",
    ] {
        assert!(answer.find(guard).unwrap() < cleanup, "{guard}");
    }
    assert_eq!(answer.matches(".target(self.ui.editor())?").count(), 4);
    let entry = production.split("fn control_prompt_entry(").nth(1).unwrap();
    let entry = entry.split("\n    fn ").next().unwrap();
    for forbidden in [
        "self.chord(",
        "path_chord(",
        "close_chord(",
        "conflict_chord(",
        "self.client.input()",
        "self.client.keyboard()",
        "self.client.configured()",
        "self.client.arm(",
    ] {
        assert!(!answer.contains(forbidden), "{forbidden}");
        assert!(!entry.contains(forbidden), "entry: {forbidden}");
    }
    for forbidden in [".dispatch(", "self.client", "self.frames.", "self.find("] {
        assert!(!entry.contains(forbidden), "entry: {forbidden}");
    }
    assert_eq!(entry.matches("prompt.type_chord(").count(), 4);
    let command = include_str!("../../td-editor-model/src/command.rs");
    let names = command
        .split("const NAMES:")
        .nth(1)
        .unwrap()
        .split("];\n")
        .next()
        .unwrap();
    assert_eq!(names.matches("Item::").count(), 8);
    for action in [
        "AutoFill",
        "LineNumbers",
        "Fill",
        "GoToLine",
        "Spell",
        "NextMisspelling",
        "PreviousMisspelling",
        "FillColumn",
    ] {
        assert!(names.contains(&format!("Item::{action})")), "{action}");
    }
    for required in [
        "self.search_chord(chord, false)",
        "self.replace_chord(chord, false)",
        "self.number_chord(chord, false)",
        "self.command_chord(chord, false)",
        "self.control_mutation_accepted()",
        "self.control_input_error = Some(detail)",
        "self.frames.invalidate(true)",
    ] {
        assert!(answer.contains(required), "{required}");
    }
    let dispatch = production.split("fn control_response(").nth(1).unwrap();
    let dispatch = dispatch.split("\n    fn ").next().unwrap();
    assert!(
        dispatch.find("Operation::PromptAnswer").unwrap()
            < dispatch.find("self.pointer_modal()").unwrap()
    );
}

/// The source inventory above walks `src`; a test file could still mount a
/// sibling crate's source by path — a second `wire.rs` would be a second
/// `Message` type — so the test tree is held to the same line: no `#[path]`
/// reaching outside this crate. Fixtures are read by `include_str!`, which
/// is data, not a module.
#[test]
fn test_files_mount_no_sibling_source() {
    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests"),
        &mut files,
    );
    assert!(files.len() > 5, "{files:?}");
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        // Every mount's value, wherever `..` sits in it: `support/../../x`
        // reaches as far as `../../x`.
        for mount in compact.split("#[path=\"").skip(1) {
            let value = mount.split('"').next().unwrap_or(mount);
            assert!(
                !value.contains("..") && !value.starts_with('/'),
                "source mounted from outside the test tree: {} ({value})",
                file.display()
            );
        }
    }
}

#[test]
fn remote_wheel_reuses_native_scroll_after_all_input_guards() {
    let pointer = include_str!("../../td-widgets/src/pointer.rs");
    assert!(pointer.contains("pub use td_draw::pointer::{DoubleClick, Event, Wheel};"));
    let native = include_str!("../../td-draw/src/pointer.rs");
    let control = include_str!("../src/control.rs");
    assert!(native.contains("delta.clamp(-16_777_216, 16_777_216) as isize"));
    assert!(control.contains("!(-16_777_216..=16_777_216).contains(&value)"));
    let source = include_str!("../src/wayland.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    let wheel = production.split("fn control_wheel(").nth(1).unwrap();
    let wheel = wheel.split("\n    fn ").next().unwrap();
    let cleanup = wheel.find("self.stop_pointer();").unwrap();
    let mut prior = 0;
    for guard in [
        "control_wheel_available()",
        "generation == 0",
        "generation != self.frames.input_generation()?",
        "revision_point(tab, revision)",
        "self.ui.editor().active() != Some(tab)",
        "wheel_delta(rows)?",
        "wheel_delta(columns)?",
        ".checked_add(8)",
    ] {
        let at = wheel.find(guard).unwrap();
        assert!(prior <= at && at < cleanup, "{guard}");
        prior = at;
    }
    assert!(
        wheel.find("self.control_mutation_accepted()").unwrap()
            < wheel
                .find("self.decoded_scroll(tab, revision, rows, columns)")
                .unwrap()
    );
    for forbidden in [
        "Event::",
        "self.pointer.x =",
        "self.pointer.y =",
        "activation_serial =",
        "self.client",
        "wheel.update",
    ] {
        assert!(!wheel.contains(forbidden), "{forbidden}");
    }
    assert_eq!(
        production
            .matches("self.decoded_scroll(tab, revision, rows, columns)")
            .count(),
        2
    );
    assert_eq!(production.matches("Event::Scroll {").count(), 1);
    assert!(production.contains("self.control_pointer_available() && self.menu.is_none()"));
}

#[test]
fn only_native_caret_ticks_bypass_the_input_context_fence() {
    // The controller's half, a tick that only moves the clock and the
    // caret's visibility, is pinned in td-ui's confinement test.
    let source = include_str!("../src/wayland.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    assert_eq!(
        production.matches("self.frames.invalidate_caret(").count(),
        1
    );
    let tick = production.split("fn tick(").nth(1).unwrap();
    let tick = tick.split("\n    fn ").next().unwrap();
    assert!(tick.contains(concat!(
        "let before = self.ui.generation();\n",
        "        self.ui.dispatch(Event::Tick(now)).map_err(error)?;\n",
        "        self.frames.invalidate_caret(self.ui.generation() != before);\n",
        "        self.clock = now;\n",
        "        let before = self.ui.generation();\n",
        "        self.clipboard_tick(now, repeat)?;\n",
        "        self.frames.invalidate(self.ui.generation() != before);"
    )));
}

#[test]
fn native_control_is_opt_in_and_liveness_checked_with_bounded_outer_turns() {
    let source = include_str!("../src/wayland.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    assert_eq!(production.matches("self.control_tick();").count(), 1);
    let end_turn = production.split("fn end_turn(").nth(1).unwrap();
    let end_turn = end_turn.split("\n    fn ").next().unwrap();
    assert!(end_turn.contains("self.control_tick();"));
    assert!(
        end_turn.find("self.spelling.step(").unwrap()
            < end_turn.find("self.observe_control_jobs();").unwrap()
    );
    assert!(
        end_turn.find("self.observe_control_jobs();").unwrap()
            < end_turn.find("self.control_tick();").unwrap()
    );
    assert!(end_turn.contains("self.frames.generation().map_err(error)?"));
    let poll = production.split("fn control_tick(").nth(1).unwrap();
    let poll = poll.split("\n    fn ").next().unwrap();
    let jobs = include_str!("../../td-editor-model/src/control_jobs.rs");
    assert!(jobs.contains("const CONTROL_JOBS_PER_TURN: usize = 2;"));
    assert!(jobs.contains("self.used >= CONTROL_JOBS_PER_TURN"));
    assert!(jobs.contains("current.min(Duration::from_millis(10))"));
    assert!(poll.contains("let mut budget = ControlTurn::default();"));
    assert!(poll.contains("for _ in 0..self.frame_waiters.len()"));
    assert!(poll.contains("self.frame_waiters.len() < td_ui::control_worker::CONNECTIONS"));
    assert!(poll.contains("error: crate::Error::Limit"));
    assert_eq!(poll.matches("budget.admit()").count(), 2);
    assert_eq!(production.matches("self.frames.complete()").count(), 1);
    let draw = production
        .split("fn draw(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(draw.contains("!self.client.can_present()"));
    assert!(draw.contains("self.frames.generation().map_err(error)?"));
    assert!(draw.find("self.frames.capture").unwrap() < draw.find("Raster::new").unwrap());
    assert!(draw.find("client.present(").unwrap() < draw.find("self.frames.submit").unwrap());
    for pin in [
        "if self.client.closed()",
        "poll_wait(connection.wait())",
        "for _ in 0..CONTROL_JOBS_PER_TURN",
        "worker.try_request()",
        "job.respond_with(|request| self.control_response(request))",
    ] {
        assert!(poll.contains(pin), "{pin}");
    }
    for forbidden in [".read(", ".write(", ".recv(", "ui.dispatch("] {
        assert!(!poll.contains(forbidden), "{forbidden}");
    }
    assert!(production.contains("control: None"));
    assert!(production.contains("fn control_response(&mut self,"));
    let dispatch = production.split("fn control_response(").nth(1).unwrap();
    let dispatch = dispatch
        .split("\n    fn control_input_health(")
        .next()
        .unwrap();
    assert!(
        dispatch.find("self.frames.generation()").unwrap()
            < dispatch.find("request.is_mutating()").unwrap()
    );
    assert!(
        dispatch.contains("self.client.closed() || self.pointer_modal() || self.menu.is_some()")
    );
    assert!(
        dispatch.find("request.is_mutating()").unwrap()
            < dispatch.find("Operation::CloseTab").unwrap()
    );
    assert!(dispatch.contains("request.response(&self.ui)"));
    assert!(dispatch.contains("self.native_state(out)"));
    let state = production.split("fn native_state(&self,").nth(1).unwrap();
    let state = state.split("\n    fn ").next().unwrap();
    assert!(
        state
            .find("crate::control::write_state(&self.ui, out)?")
            .unwrap()
            < state.find("self.control_jobs.write_fields(out)?").unwrap()
    );
    assert!(dispatch.contains("request.execute(&mut self.ui)"));
    assert!(dispatch.contains("request.spelling_response(&self.ui, &self.spelling)"));
    assert_eq!(dispatch.matches("self.ui.dispatch(").count(), 1);
    assert_eq!(dispatch.matches("Event::").count(), 1);
    assert!(dispatch.contains("self.ui.dispatch(Event::New)"));
    assert!(dispatch.contains("self.control_open_job(path.clone())"));
    let key = production
        .split("fn control_key(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    let mut prior = 0;
    for guard in [
        "control_key_available()",
        "generation != self.frames.input_generation()?",
        "revision_point(target.tab, target.revision)",
        "self.ui.editor().active() != Some(target.tab)",
        "validate_chord(chord)?",
        ".checked_add(8)",
    ] {
        let position = key.find(guard).unwrap();
        assert!(prior < position);
        prior = position;
        assert!(key.find(guard).unwrap() < key.find("self.chord(chord, false)").unwrap());
    }
    assert!(key.contains("self.control_input_error = Some(detail)"));
    assert!(
        end_turn.find("self.control_tick();").unwrap()
            < end_turn.rfind("self.control_input_health()?").unwrap()
    );
    assert!(
        draw.find("self.control_input_health()?").unwrap()
            < draw.find("self.frames.capture").unwrap()
    );
    assert!(
        dispatch.find("self.control_input_error.is_some()").unwrap()
            < dispatch.find("Operation::Key").unwrap()
    );
    assert!(
        key.find("self.control_mutation_accepted()").unwrap()
            < key.find("self.chord(chord, false)").unwrap()
    );
    assert!(!key.contains("Event::") && !key.contains("activation_serial ="));
    assert!(!key.contains("self.client.arm(") && !key.contains("self.clipboard_request("));
    let ready = production
        .split("fn control_key_available(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    for guard in [
        "self.prompt.is_none()",
        "self.closing.is_none()",
        "self.conflict.is_none()",
        "self.reloading.is_none()",
        "self.client.keyboard().is_some()",
        "self.client.input().focused",
        "self.client.input().synchronized",
        "self.client.input().map.is_some()",
        "self.activation_serial.is_none()",
    ] {
        assert!(ready.contains(guard));
    }
    // The pointer's readiness reads the client's pointer and enter serial;
    // the tests drop both through one capability event, so the pin keeps
    // each guard on its own.
    let pointer_ready = production
        .split("fn control_pointer_available(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    for guard in [
        "self.client.configured()",
        "self.client.pointer().is_some()",
        "self.client.entered().is_some()",
        "self.activation_serial.is_none()",
    ] {
        assert!(pointer_ready.contains(guard), "{guard}");
    }
    let open = production
        .split("fn control_open_job(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    let pointer = production
        .split("fn control_pointer_event(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    let cleanup = pointer.find("self.control_mutation_accepted()").unwrap();
    let mut prior = 0;
    for guard in [
        "control_pointer_available()",
        "generation != self.frames.input_generation()?",
        "revision_point(tab, revision)",
        "self.ui.editor().active() != Some(tab)",
        "check_revision(gesture)",
        ".checked_add(8)",
    ] {
        let at = pointer.find(guard).unwrap();
        assert!(prior <= at && at < cleanup, "{guard}");
        prior = at;
    }
    assert!(pointer.contains("self.control_input_error = Some(detail)"));
    assert!(pointer.contains("self.decoded_pointer_action(phase, fixed_x, fixed_y, extend)"));
    assert!(!pointer.contains("Event::") && !pointer.contains("activation_serial ="));
    assert!(!pointer.contains("self.pointer.x =") && !pointer.contains("self.pointer.y ="));
    let physical = production
        .split("fn pointer_action(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(physical
        .contains("self.decoded_pointer_action(phase, self.pointer.x, self.pointer.y, extend)"));
    // A Control-press over a link is the one physical press that does not
    // reach the controller as a press: it only asks it, opens the link and
    // ends any click sequence.
    assert!(physical.contains("self.follow_link()"));
    assert!(physical.contains("self.ui.dispatch(Event::CancelPointer)"));
    let follow = production
        .split("fn follow_link(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(follow.contains("self.ui.link_at(") && follow.contains("td_ui::open::link("));
    assert!(!follow.contains("dispatch(") && !follow.contains("Event::"));
    // The underline a held Control shows is no input of the controller's:
    // it only points the scene at a pixel.
    let underline = production
        .split("fn underline_link(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(underline.contains("self.ui.hover_link(at)"));
    assert!(!underline.contains("dispatch(") && !underline.contains("Event::"));
    assert!(
        dispatch.find("request.is_mutating()").unwrap()
            < dispatch.find("Operation::Open(path)").unwrap()
    );
    assert!(open.find("files.busy()").unwrap() < open.find("begin_open()").unwrap());
    assert!(open.find(".checked_add(1)").unwrap() < open.find("begin_open()").unwrap());
    assert!(open.find("begin_open()").unwrap() < open.find("files.open(path)").unwrap());
    assert!(open.contains("self.control_file_job = Some(ControlFile::Open(id))"));
    assert!(!open.contains("Event::Load") && !open.contains("std::fs::"));
    let tick = production
        .split("fn tick(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(
        tick.find("files.poll(&mut self.ui)").unwrap()
            < tick.find("self.control_jobs.opened(id, opened)").unwrap()
    );
    assert!(tick.contains("self.control_file_job.take()"));
    assert_eq!(
        production.matches("self.control_file_job.take()").count(),
        1
    );
    assert!(dispatch.contains(".control_save_job("));
    assert!(!dispatch.contains("files.save("));
    let save = production
        .split("fn control_save_job(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(save.contains("files.queue_save(&self.ui, target.tab, target.revision, path)"));
    assert!(save.find("files.busy()").unwrap() < save.find(".begin_save(").unwrap());
    assert!(save.find(".checked_add(1)").unwrap() < save.find(".begin_save(").unwrap());
    assert!(save.find(".begin_save(").unwrap() < save.find("files.queue_save(").unwrap());
    assert!(!save.contains("files.save("));
    let session = include_str!("../src/session.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    let handoff = session
        .split("pub(crate) fn poll(")
        .nth(1)
        .unwrap()
        .split("fn finish(")
        .next()
        .unwrap();
    assert!(
        handoff.find("check_revision(&point)").unwrap()
            < handoff
                .find(".save(ui, point.tab(), point.revision(), path)")
                .unwrap()
    );
    assert!(session.contains("self.pending = Some(Pending::QueuedSave { point, path })"));
    let answer = production
        .split("fn control_dialog_answer(")
        .nth(1)
        .unwrap();
    let answer = answer.split("\n    fn ").next().unwrap();
    assert!(answer.contains("self.client.closed() || self.files.is_none()"));
    assert!(answer.contains("dialog != self.last_dialog_id"));
    assert!(answer.contains(".next(self.ui.editor())?"));
    assert!(answer.contains("current.tab != target.tab"));
    assert!(answer.contains("current.revision != target.revision"));
    assert!(answer.contains("self.discard_close(target)?"));
    assert!(answer.contains("self.cancel_close()"));
    assert!(answer.contains("self.control_close_save_job(target, None)"));
    assert!(answer.contains("self.control_close_save_job(target, Some(path.clone()))"));
    assert!(!answer.contains("Event::"));
    assert!(!answer.contains("close_answer_visible"));
    let conflict = production
        .split("fn control_conflict_answer(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(conflict.contains("dialog != self.last_dialog_id"));
    assert!(conflict.contains("current.tab != target.tab"));
    assert!(conflict.contains("current.revision != target.revision"));
    assert!(conflict.contains("conflict.needs_discard()"));
    assert!(conflict.find(".checked_add(1)").unwrap() < conflict.find(".begin_reload(").unwrap());
    assert!(
        conflict.find(".begin_reload(").unwrap()
            < conflict.find(".answer(self.ui.editor(), discard)").unwrap()
    );
    assert!(conflict.contains("self.start_reload(target, permit)"));
    assert!(!conflict.contains("Event::Reload") && !conflict.contains("close_answer_visible"));
    let cancel = production
        .split("fn cancel_conflict(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(cancel.contains("files.cancel_reload()"));
    assert!(cancel.contains(".reloaded(*id, Ok(ReloadOutcome::Cancelled))"));
    assert!(!dispatch.contains("Event::Discard"));
    assert!(!dispatch.contains("Event::Saved"));
    let path = production
        .split("fn control_path_answer(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(path.contains("dialog != identity.id"));
    assert!(path.contains("target.tab != identity.point.tab()"));
    assert!(path.contains("target.revision != identity.point.revision()"));
    assert!(
        path.find("check_revision(&identity.point)").unwrap()
            < path.find("self.control_open_job(path)").unwrap()
    );
    assert!(path.contains("self.control_dictionary_job(path)"));
    assert!(path.contains("self.control_save_job(target, Some(path))"));
    assert!(!path.contains("Event::") && !path.contains("files."));
    let dictionary = production
        .split("fn control_dictionary_job(")
        .nth(1)
        .unwrap()
        .split("\n    fn ")
        .next()
        .unwrap();
    assert!(dictionary.find("files.busy()").unwrap() < dictionary.find(".checked_add(1)").unwrap());
    assert!(
        dictionary.find(".checked_add(1)").unwrap()
            < dictionary.find("begin_dictionary()").unwrap()
    );
    assert!(
        dictionary.find("begin_dictionary()").unwrap()
            < dictionary.find("files.dictionary(path)").unwrap()
    );
    assert!(dictionary.contains("self.control_file_job = Some(ControlFile::Dictionary(id))"));
    assert!(!dictionary.contains("std::fs::") && !dictionary.contains("Event::"));
    let startup = production.split("pub fn file_window(").nth(1).unwrap();
    assert!(startup.find("Socket::bind").unwrap() < startup.find("prepare_files(").unwrap());
    assert!(startup.contains("window.finish_control(result)"));
    let cli = include_str!("../src/main.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(cli.contains("let mut control = None;"));
    assert!(cli.contains("!literal && arg == \"--control-socket\""));
}
