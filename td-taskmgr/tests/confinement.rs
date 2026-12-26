#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]
use std::collections::BTreeSet;
use std::path::Path;
#[test]
fn source_inventory_and_parser_boundary_are_closed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let host = [
        "collector.rs",
        "devices.rs",
        "lib.rs",
        "linux_read.rs",
        "main.rs",
        "model.rs",
        "snapshot.rs",
        "worker.rs",
        "view.rs",
        "plots.rs",
        "profile.rs",
        "profile_view.rs",
        "ui.rs",
        "window.rs",
        "control.rs",
        "action_linux.rs",
        "action_worker.rs",
        "action_ui.rs",
        "signal_sys.rs",
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    let model_root = root.join("../td-taskmgr-model");
    let model = [
        "actions.rs",
        "action_plan.rs",
        "axis.rs",
        "lib.rs",
        "budget.rs",
        "contributors.rs",
        "device_data.rs",
        "device_selection.rs",
        "format.rs",
        "hierarchy.rs",
        "history.rs",
        "identities.rs",
        "parsers.rs",
        "projection.rs",
        "ranking.rs",
        "search.rs",
        "snapshot.rs",
    ]
    .into_iter()
    .collect::<BTreeSet<_>>();
    for (dir, expected) in [(root, &host), (model_root.as_path(), &model)] {
        assert!(!dir.join("build.rs").exists());
        let mut actual = BTreeSet::new();
        for entry in std::fs::read_dir(dir.join("src")).unwrap() {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            actual.insert(entry.file_name().into_string().unwrap());
        }
        assert_eq!(
            actual.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            *expected
        );
    }
    assert!(std::fs::read_to_string(model_root.join("src/lib.rs"))
        .unwrap()
        .contains("#![forbid(unsafe_code)]"));
    assert!(std::fs::read_to_string(root.join("src/lib.rs"))
        .unwrap()
        .contains("#![deny(unsafe_code)]"));
    assert!(std::fs::read_to_string(root.join("src/main.rs"))
        .unwrap()
        .contains("#![forbid(unsafe_code)]"));
    // The model takes one file by path: the service model's reader of stat
    // fields, held to the same rule.
    let shared = "#[path = \"../../td-svc-model/src/stat_fields.rs\"]\nmod stat_fields;\n";
    for name in
        model
            .iter()
            .copied()
            .chain(["view.rs", "plots.rs", "ui.rs", "control.rs", "action_ui.rs"])
    {
        let dir = if model.contains(name) {
            model_root.as_path()
        } else {
            root
        };
        let mut source = std::fs::read_to_string(dir.join("src").join(name)).unwrap();
        if dir == model_root && name == "lib.rs" {
            assert_eq!(source.matches(shared).count(), 1, "{name}: {shared}");
            source = source.replacen(shared, "", 1);
            source.push_str(
                &std::fs::read_to_string(root.join("../td-svc-model/src/stat_fields.rs")).unwrap(),
            );
        }
        for denied in [
            "std::fs",
            "std::process",
            "std::os",
            "std::time",
            "std::net",
            "std::env",
            "std::thread",
            "#[path",
            "include!(",
            "include_str!(",
            "td_ui::wayland",
            "td_ui::client",
            "td_ui::control_socket",
            "td_ui::control_worker",
            "td_ui::pinned_face",
            "td_ui::theme_file",
        ] {
            assert!(!source.contains(denied), "{name}: {denied}");
        }
    }
}

#[test]
fn process_signal_surface_is_fixed_and_private() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let raw = std::fs::read_to_string(root.join("src/signal_sys.rs")).unwrap();
    let hash = raw.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    });
    assert_eq!(hash, 0xdef03f5e2d1df046);
    assert_eq!(raw.matches("#[allow(unsafe_code)]").count(), 1);
    assert_eq!(raw.matches("unsafe {").count(), 1);
    assert_eq!(raw.matches("std::arch::asm!").count(), 1);
    for pinned in [
        "let mut result = 424i64;",
        "inlateout(\"rax\") result",
        "in(\"rdi\") i64::from(directory.as_raw_fd())",
        "in(\"rsi\") signal.map(number).unwrap_or(0)",
        "in(\"rdx\") 0usize",
        "in(\"r10\") 0usize",
        "lateout(\"rcx\") _",
        "lateout(\"r11\") _",
        "options(nostack)",
    ] {
        assert!(raw.contains(pinned), "{pinned}");
    }
    let adapter = std::fs::read_to_string(root.join("src/action_linux.rs")).unwrap();
    let production = adapter.split("#[cfg(test)]").next().unwrap();
    assert_eq!(production.matches("signal_sys::probe(").count(), 1);
    let peer = production
        .split_once("pub fn force_quit_peer(")
        .unwrap()
        .1
        .split_once("fn cancelled(")
        .unwrap()
        .0;
    let mut remaining = peer;
    for step in [
        "linux.reader.process_directory(pid)?",
        "directory.metadata()?.ino() != inode",
        "owner == 0 || target.uid != owner || target.pid != pid",
        "action_plan::protected(target, linux.own_pid)",
        "signal_sys::send(&directory, crate::actions::Signal::Kill)",
    ] {
        remaining = remaining
            .split_once(step)
            .unwrap_or_else(|| panic!("missing ordered peer-stop check {step}"))
            .1;
    }
    let mut helper = production
        .split_once("pub fn deliver_workload_signal(")
        .unwrap()
        .1
        .split_once("fn request_workload(")
        .unwrap()
        .0;
    assert!(!helper.contains("process_directory("));
    for guard in [
        "let signal = crate::actions::Signal::ALL",
        "if !(65536..=131071).contains(&uid)",
        "File::from(io::stdin().as_fd().try_clone_to_owned()?)",
        "status.uid != uid",
        "status.namespaces < 2",
        "action_plan::protected(status, linux.own_pid)",
        "signal_sys::send(&directory, signal)",
    ] {
        helper = helper.split_once(guard).unwrap().1;
    }
    assert_eq!(production.matches("signal_sys::send(").count(), 3);
    assert!(production.contains("File::open(\"/proc/self\")"));
    assert!(production.contains("action_plan::caller(status, self.own_pid)"));
    assert!(production.contains("action_plan::protected(status, self.own_pid)"));
    for entry in std::fs::read_dir(root.join("src"))
        .unwrap()
        .chain(std::fs::read_dir(root.join("../td-taskmgr-model/src")).unwrap())
    {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name = name.to_str().unwrap();
        let text = std::fs::read_to_string(entry.path()).unwrap();
        if !matches!(name, "lib.rs" | "signal_sys.rs" | "action_linux.rs") {
            assert!(!text.contains("signal_sys"), "{name}");
        }
        if name != "signal_sys.rs" {
            for denied in [
                "unsafe {",
                "allow(unsafe_code)",
                "asm!",
                "from_raw_fd",
                "extern \"C\"",
            ] {
                assert!(!text.contains(denied), "{name}: {denied}");
            }
        }
    }
}
