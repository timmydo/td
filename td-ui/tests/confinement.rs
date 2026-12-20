#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! Source-level contracts the compiler cannot express: what the crate is
//! made of, what it mounts or embeds from elsewhere, what its pure modules
//! never touch, and the complete raw layer beneath the Wayland transport.

use std::collections::BTreeSet;
use std::path::Path;

fn identifier_count(text: &str, identifier: &str) -> usize {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| *word == identifier)
        .count()
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

const PURE: &[&str] = &["driven.rs", "hint.rs", "messages.rs", "theme.rs"];

#[test]
fn source_inventory_and_shared_mounts_are_closed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let expected: BTreeSet<String> = PURE
        .iter()
        .chain(
            [
                "client.rs",
                "clipboard.rs",
                "control_socket.rs",
                "control_worker.rs",
                "lib.rs",
                "face_file.rs",
                "notices.rs",
                "open.rs",
                "pinned_face.rs",
                "replay.rs",
                "rights.rs",
                "sys.rs",
                "theme_file.rs",
                "viewer.rs",
                "wayland.rs",
                "window.rs",
                "xdg.rs",
            ]
            .iter(),
        )
        .map(|name| name.to_string())
        .collect();
    let mut actual = BTreeSet::new();
    let source = root.join("src");
    for entry in std::fs::read_dir(&source).unwrap().map(Result::unwrap) {
        let path = entry.path();
        let name = path.strip_prefix(&source).unwrap().to_str().unwrap();
        assert!(
            entry.file_type().unwrap().is_file(),
            "no symlinked or special source"
        );
        let name = name.to_string();
        actual.insert(name.clone());
        let text = std::fs::read_to_string(entry.path()).unwrap();
        let compact = compact(&text);
        assert!(!compact.contains("include!("), "generated source in {name}");
        assert!(
            !compact.contains("cfg_attr"),
            "conditional allowance in {name}"
        );
        assert_eq!(
            text.matches("unsafe").count(),
            match name.as_str() {
                "lib.rs" => 1,
                "sys.rs" => 4,
                _ => 0,
            },
            "unsafe keyword in {name}"
        );
        // The raw module is named by the crate root's private declaration,
        // by the transport's two imports and five wrapper calls and by the
        // clipboard's import and five status calls; no other module, shared
        // source or test-support reader reaches it. The PTY's raw layer is
        // td-pty's.
        // The socket's pinned procfs pathname has a `sys` segment that is
        // not raw-module access.
        let raw_text = if name == "control_socket.rs" {
            let literal = "\"/proc/sys/kernel/overflowuid\"";
            assert_eq!(text.matches(literal).count(), 1);
            text.replacen(literal, "\"\"", 1)
        } else {
            text.clone()
        };
        assert_eq!(
            identifier_count(&raw_text, "sys"),
            match name.as_str() {
                "lib.rs" => 1,
                "wayland.rs" => 7,
                "clipboard.rs" => 6,
                // Its import, its one receive and its test's send.
                "rights.rs" => 3,
                _ => 0,
            },
            "raw-module access in {name}"
        );
        assert_eq!(
            compact.matches("#[path=").count(),
            match name.as_str() {
                "lib.rs" => 1,
                "control_worker.rs" => 1,
                _ => 0,
            },
            "source paths in {name}"
        );
        if name == "control_worker.rs" {
            assert!(
                compact.contains("#[cfg(test)]#[path=\"../../td-fs/src/temp_dir.rs\"]modtemp_dir;")
            );
        }
        assert_eq!(
            text.matches(".pop_descriptor()").count(),
            match name.as_str() {
                "client.rs" => 2,
                "wayland.rs" => 1,
                _ => 0,
            },
            "pops: the transport's own test, the client's accessor and router adapter: {name}"
        );
        for support in [".unconfigure(", ".input_mut(", ".generation_for_test("] {
            assert_eq!(
                text.matches(support).count(),
                0,
                "the client's test support {support} is not called in {name}"
            );
        }
        if name == "face_file.rs" {
            // One file opened, checked and bounded before it is read; a
            // search that only lists directories and looks at a family's
            // regular style's name, over places built from the family's
            // image directory, its installed one and the XDG font roots;
            // three environment values; nothing written.
            assert!(text.contains("pub const DIR: &str = \"/etc/fonts/jetbrains-mono-nerd\";"));
            assert!(text.contains("pub const INSTALLED: &str = \"fonts/jetbrains-mono-nerd\";"));
            assert!(text.contains("pub const NOTO_DIR: &str = \"/etc/fonts/noto\";"));
            assert!(text.contains("pub const NOTO_INSTALLED: &str = \"fonts/noto\";"));
            assert_eq!(compact.matches(".open(&path)").count(), 1);
            assert!(compact
                .contains("OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(&path)"));
            assert!(text.contains("const O_NONBLOCK: i32 = 0o4000;"));
            assert_eq!(compact.matches("file.metadata()").count(), 1);
            assert_eq!(compact.matches("fs::metadata(").count(), 2);
            assert_eq!(
                compact
                    .matches("fs::metadata(OsStr::from_bytes(&candidate))")
                    .count(),
                1
            );
            assert_eq!(compact.matches("fs::read_dir(").count(), 1);
            assert!(compact.contains(".take(MAX_FONT_BYTESasu64+1)"));
            assert!(compact.contains("load_in(&STORAGE,&mutbytes,MAX_FONT_BYTES,info(fs::metadata(&path).map_err(io)?),||{"));
            assert!(compact.contains("letopened=info(file.metadata()?);"));
            assert!(compact.contains("FileInfo{regular:metadata.is_file(),length:metadata.len()"));
            assert!(!compact.contains("read_to_end("));
            assert!(!compact.contains(".join("));
            assert_eq!(compact.matches("path_into(").count(), 1);
            assert!(compact.contains(
                "path_into(&STORAGE,&mutcandidate,dir.as_os_str().as_bytes(),&[regular]"
            ));
            assert_eq!(compact.matches("path_in(").count(), 1);
            assert!(compact.contains("path_in(&STORAGE,dir.as_os_str().as_bytes(),&[name])"));
            assert_eq!(compact.matches("env::").count(), 3);
            for read in ["HOME", "XDG_DATA_HOME", "XDG_DATA_DIRS"] {
                assert_eq!(
                    compact
                        .matches(&format!("std::env::var_os(\"{read}\")"))
                        .count(),
                    1,
                    "{read}"
                );
            }
            assert!(compact.contains(".places_in(&STORAGE,family.dir,family.installed,"));
            assert!(compact.contains("home:home.map(OsStrExt::as_bytes)"));
            assert!(compact.contains("data_home:data_home.map(OsStrExt::as_bytes)"));
            assert!(compact.contains("data_dirs:data_dirs.map(OsStrExt::as_bytes)"));
            for absent in [
                "canonicalize",
                "eprintln!",
                "File::open(",
                ".write(",
                ".append(",
                ".create(",
                ".truncate(",
                "fs::write",
                "fs::remove",
                "fs::create",
                "fs::rename",
                "File::create",
                "set_var",
            ] {
                assert!(!compact.contains(absent), "{absent} in face_file.rs");
            }
        }
        if name == "theme_file.rs" {
            // Two environment values for the path; one file opened,
            // checked and bounded before it is read; one directory made
            // and locked, and one private sibling renamed over the file it
            // replaces.
            assert_eq!(compact.matches("env::").count(), 2);
            for read in ["XDG_CONFIG_HOME", "HOME"] {
                assert_eq!(
                    compact
                        .matches(&format!("std::env::var_os(\"{read}\")"))
                        .count(),
                    1,
                    "{read}"
                );
            }
            assert!(compact
                .contains("OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(path)"));
            assert!(text.contains("const O_NONBLOCK: i32 = 0o4000;"));
            assert!(compact.contains(".take(MAX_FILE_BYTESasu64+1)"));
            assert!(compact.contains(
                "OpenOptions::new().write(true).create_new(true).mode(0o600).open(&sibling)"
            ));
            assert!(compact.contains("DirBuilder::new().recursive(true).mode(0o700).create(dir)"));
            assert!(compact.contains("theme::load_file(info(metadata),||{"));
            assert!(compact.contains("letopened=info(file.metadata()?);"));
            assert!(compact.contains("FileInfo{regular:metadata.is_file(),length:metadata.len()"));
            // The read, the sibling, and the directory locked around the
            // replacement.
            assert_eq!(compact.matches(".open(").count(), 3);
            assert!(compact.contains("OpenOptions::new().read(true).open(dir)"));
            assert_eq!(compact.matches("lock.try_lock()").count(), 1);
            assert!(!compact.contains(".lock()"), "a write never waits");
            // Let go with an unlock, not by the close a forked child shares.
            assert_eq!(compact.matches("letreplaced=(||{").count(), 1);
            assert_eq!(compact.matches("let_=lock.unlock();").count(), 1);
            assert_eq!(compact.matches("fs::rename(&sibling,path)").count(), 1);
            assert_eq!(compact.matches("fs::remove_file(&sibling)").count(), 2);
            for absent in [
                "canonicalize",
                "eprintln!",
                "File::open(",
                "File::create",
                ".append(",
                ".truncate(",
                "fs::write",
                "fs::read",
                "remove_dir",
                "set_var",
                "set_permissions",
            ] {
                assert!(!compact.contains(absent), "{absent} in theme_file.rs");
            }
        }
        if name == "pinned_face.rs" {
            // Reads only through face_file.
            for absent in ["File", "fs::", "env::", "eprintln!", "OpenOptions"] {
                assert!(!compact.contains(absent), "{absent} in pinned_face.rs");
            }
        }
        if name == "lib.rs" {
            assert!(compact.starts_with("#![deny(unsafe_code)]"));
            assert!(!compact.contains("#![allow("));
            assert!(compact.contains("modsys;"), "the raw module is declared");
            assert!(!compact.contains("pubmodsys"), "the raw module is private");
            assert!(compact.contains("pubmodwayland;"));
            assert!(compact.contains("pubusetd_draw::links;"));
            assert!(!compact.contains("modpty;"), "the PTY is td-pty's");
            for terminal in ["vt", "vt_keys", "vt_render", "vt_terminfo"] {
                assert!(compact.contains(&format!("pubusetd_widgets::{terminal};")));
            }
            for module in [
                "control", "data", "pointer", "prose", "raster", "text", "typeface", "wire",
            ] {
                assert!(compact.contains(&format!("pubusetd_widgets::{module};")));
            }
            assert!(compact.contains("pubusetd_widgets::filter;"));
            assert!(compact.contains("pubusetd_widgets::font;"));
            assert!(compact.contains("pubusetd_widgets::reportable;"));
            let widgets = self::compact(
                &std::fs::read_to_string(root.join("../td-widgets/src/lib.rs")).unwrap(),
            );
            for (file, declaration) in [
                ("filter.rs", "pubmodfilter;"),
                ("font.rs", "pubmodfont;"),
                ("font_data.rs", "modfont_data;"),
                ("proc_status.rs", "pubmodproc_status;"),
                ("reportable.rs", "pubmodreportable;"),
                ("wire.rs", "pubmodwire;"),
            ] {
                assert!(
                    (if matches!(
                        file,
                        "filter.rs" | "reportable.rs" | "font.rs" | "font_data.rs" | "wire.rs"
                    ) {
                        &widgets
                    } else {
                        &compact
                    })
                    .contains(&format!(
                        "#[path=\"../../td-compositor/src/{file}\"]{declaration}"
                    )),
                    "shared mount of {file}"
                );
                let shared =
                    std::fs::read_to_string(root.join("../td-compositor/src").join(file)).unwrap();
                assert!(
                    !shared.contains("unsafe"),
                    "unsafe through shared source: {file}"
                );
                for interface in ["wl_seat", "wl_keyboard", "wl_pointer"] {
                    assert!(
                        !shared.contains(interface),
                        "input binding through shared source: {file}"
                    );
                }
                // The compiler modules by name, as td-editor pinned them;
                // `pointer` and `repeat` are ordinary words a codec may use.
                for module in [
                    "td_keyboard",
                    "keyboard",
                    "xkb",
                    "xkb_syntax",
                    "xkb_keys",
                    "xkb_symbols",
                    "xkb_compat",
                ] {
                    assert_eq!(
                        identifier_count(&shared, module),
                        0,
                        "shared source reaching the input layer: {file}"
                    );
                }
                assert_eq!(
                    identifier_count(&shared, "sys"),
                    0,
                    "raw-module access through shared source: {file}"
                );
                let shared = self::compact(&shared);
                assert!(!shared.contains("#[path="));
                assert!(!shared.contains("include!("));
                assert!(!shared.contains("cfg_attr"));
            }
        }
        if name == "notices.rs" {
            // Data, not code: three embedded texts from the assets directory
            // beside the face, the outline face's pointer, and nothing else.
            let items: Vec<&str> = text
                .lines()
                .filter(|line| !line.is_empty() && !line.starts_with("//"))
                .collect();
            let assets = "include_str!(\"../../td-compositor/assets/";
            assert_eq!(
                items,
                [
                    format!("pub const FONT_PROVENANCE: &str = {assets}PROVENANCE\");"),
                    format!("pub const FONT_COPYING: &str = {assets}unifont-COPYING\");"),
                    format!("pub const FONT_LICENSE: &str = {assets}unifont-OFL-1.1.txt\");"),
                    "pub const OUTLINE_FACE: &str = \"The outline face is JetBrains Mono Nerd Font Mono from the Nerd Fonts v3.5.1 release, read from /etc/fonts/jetbrains-mono-nerd, where its licences ship beside it: OFL.txt, README.md (each merged icon set and its licence) and licenses/. Run elsewhere, a program reads the same files from the user's font directory, where ./install-fonts puts them, or else a copy the host packaged, which may be another release and keep its licences elsewhere.\\n\";".to_string(),
                ],
                "notices carry the three texts beside the face, the outline pointer and nothing else"
            );
        }
        // Outside tests the environment is read in five places: the
        // opener's `BROWSER`, the face search's three directory values
        // and the theme file's two, pinned above, the
        // viewer's descriptor test and program file, and
        // the base-directory lookup's variable and `HOME`.
        let production = text.split("#[cfg(test)]").next().unwrap_or_default();
        assert_eq!(
            production.matches("std::env").count(),
            match name.as_str() {
                "open.rs" => 1,
                "face_file.rs" => 3,
                "theme_file.rs" => 2,
                "xdg.rs" => 2,
                // Whether the program is on a descriptor, and its own file.
                "viewer.rs" => 2,
                _ => 0,
            },
            "environment access in {name}"
        );
        if name == "xdg.rs" {
            // Read only, never set, and only the two values the rule takes.
            let flat = crate::compact(production);
            assert!(flat.contains("std::env::var_os(base.variable())"));
            assert!(flat.contains("std::env::var_os(\"HOME\")"));
            for absent in ["std::fs", "std::process", "set_var", "remove_var"] {
                assert!(!flat.contains(absent), "{absent} in xdg.rs");
            }
        }
        if name == "viewer.rs" {
            // Read only: whether the program is on a descriptor, and its file to
            // find the viewer beside; no shell, and the program's own
            // display connection kept from it.
            assert!(production.contains("std::env::var_os(\"WAYLAND_SOCKET\")"));
            assert!(production.contains("std::env::current_exe()"));
            assert!(production.contains(".env_remove(\"WAYLAND_SOCKET\")"));
            for absent in ["set_var", "remove_var", "\"sh\"", "\"-c\""] {
                assert!(!production.contains(absent), "{absent} in viewer.rs");
            }
        }
        if name == "open.rs" {
            assert!(production.contains("std::env::var(\"BROWSER\")"));
            assert!(production.contains(".env_remove(\"WAYLAND_SOCKET\")"));
            assert!(production.contains(".env(\"WAYLAND_DISPLAY\", display)"));
        }
        if PURE.contains(&name.as_str()) {
            // Production text only: a module's own `#[cfg(test)] mod tests`
            // may read a fixture. That module is held to
            // being the file's tail — one block, opened right after the
            // attribute, nothing at column zero below it but its closing
            // brace — so no production item can shelter beneath it.
            let (text, tests) = text
                .split_once("#[cfg(test)]")
                .unwrap_or((text.as_str(), ""));
            assert!(!tests.contains("#[cfg(test)]"), "one test block in {name}");
            if !tests.is_empty() {
                let mut lines = tests
                    .lines()
                    .skip(1)
                    .skip_while(|line| line.starts_with("#[allow("));
                assert_eq!(lines.next(), Some("mod tests {"), "test block in {name}");
                let mut closed = false;
                for line in lines {
                    assert!(
                        line.is_empty() || (!closed && (line.starts_with(' ') || line == "}")),
                        "item below the test module in {name}: {line}"
                    );
                    closed |= line == "}";
                }
                assert!(closed, "unclosed test module in {name}");
            }
            for ambient in [
                "std::env",
                "std::fs",
                "std::net",
                "std::process",
                "std::time",
                "std::os",
                "std::io",
                "Instant",
                "SystemTime",
                "include_str!",
                "include_bytes!",
            ] {
                assert!(
                    !text.contains(ambient),
                    "ambient access `{ambient}` in pure module {name}"
                );
            }
        }
    }
    assert_eq!(actual, expected);
}

#[test]
fn complete_raw_layer_and_its_sole_caller_are_pinned() {
    let raw = include_str!("../src/sys.rs");
    let hash = raw.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    });
    assert_eq!(
        hash, 0xaa866beba6448bec,
        "review the complete raw layer before updating its fingerprint"
    );
    for pin in [
        "const SYS_SENDMSG: usize = 46;",
        "const SYS_RECVMSG: usize = 47;",
        "const SYS_FCNTL: usize = 72;",
        "const SYS_POLL: usize = 7;",
        "const POLLIN: i16 = 1;",
        "const F_DUPFD_CLOEXEC: usize = 1030;",
        "const F_GETFL: usize = 3;",
        "const F_SETFL: usize = 4;",
        "const SOL_SOCKET: i32 = 1;",
        "const SCM_RIGHTS: i32 = 1;",
        "const MSG_CTRUNC: i32 = 8;",
        "const MSG_NOSIGNAL: usize = 0x4000;",
        "const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;",
        "const HEADER: usize = 16;",
        "const CONTROL: usize = 128;",
        "in(\"r10\") a4,",
        "in(\"r8\") a5,",
        "syscall5(number, a1, a2, a3, 0, 0)",
        "syscall3(SYS_FCNTL, fd as usize, F_DUPFD_CLOEXEC, 3)",
        "syscall3(SYS_FCNTL, file.as_raw_fd() as usize, F_GETFL, 0)",
        "result(syscall3(\n        SYS_FCNTL,\n        file.as_raw_fd() as usize,\n        F_SETFL,\n        flags,\n    ))",
        "pub(crate) fn status(file: &File) -> io::Result<usize>",
        "pub(crate) fn set_status(file: &File, flags: usize) -> io::Result<()>",
        "#[allow(unsafe_code)]\nfn syscall5(",
        "#[allow(unsafe_code)]\nfn adopt(",
        "pub(crate) fn inherited(fd: i32) -> io::Result<UnixStream>",
        "pub(crate) fn receive(stream: &UnixStream, bytes: &mut [u8])",
        "pub(crate) fn send_file(stream: &UnixStream, bytes: &[u8], file: &File)",
        "pub(crate) fn readable(\n    stream: &UnixStream,\n    waker: &UnixDatagram,\n    timeout_ms: u16,\n) -> io::Result<[bool; 2]>",
        "SYS_POLL,\n        fds.as_mut_ptr() as usize,\n        fds.len(),\n        usize::from(timeout_ms),",
        "events: POLLIN,",
    ] {
        assert!(raw.contains(pin), "{pin}");
    }
    assert_eq!(raw.matches("#[allow(unsafe_code)]").count(), 2);
    // No terminal request, session call or signal mask: those are td-pty's.
    for absent in [
        "SYS_IOCTL",
        "SYS_SETSID",
        "SYS_RT_SIG",
        "pre_exec",
        "CommandExt",
        "TIOC",
        "TCGETS",
        "TCSETS",
    ] {
        assert!(!raw.contains(absent), "{absent}");
    }
    assert_eq!(
        raw.matches("adopt(").count(),
        3,
        "the adoption site and its two callers"
    );
    assert!(!raw.contains("#![allow("));
    assert_eq!(raw.matches("core::arch::asm!").count(), 1);
    assert_eq!(raw.matches("from_raw_fd").count(), 1);
    // poll(2) is over exactly the two borrowed streams, readable only.
    assert_eq!(raw.matches("events: POLLIN,").count(), 2);
    assert_eq!(raw.matches("SYS_POLL").count(), 2);
    let production = raw.split("#[cfg(test)]").next().unwrap();
    assert!(!production.contains("pub fn"), "nothing raw is public");
    assert!(!production.contains("pub struct"));
    assert!(!production.contains("pub(crate) struct"));
    // The transport and the clipboard's destination owner are the only
    // callers, through exactly these wrappers and these call sites: the
    // owner's whole implementation, its doc comment through its drop, is
    // fingerprinted, and every status call in the module is one of the
    // owner's five, at the site and in the form pinned here.
    let clipboard = include_str!("../src/clipboard.rs");
    let clipboard = clipboard.split("#[cfg(test)]").next().unwrap();
    let owner = clipboard
        .split("/// The received write endpoint")
        .nth(1)
        .and_then(|rest| rest.split("/// An immutable UTF-8 text").next())
        .unwrap();
    let hash = owner.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    });
    assert_eq!(
        hash, 0x2d62cbe23ccac268,
        "review the whole destination owner before updating its fingerprint"
    );
    assert_eq!(clipboard.matches("sys::").count(), 5);
    assert_eq!(owner.matches("sys::").count(), 5);
    assert_eq!(clipboard.matches("use crate::sys;").count(), 1);
    for site in [
        "let original = sys::status(&file)?;",
        "sys::set_status(file, original | O_NONBLOCK)?;",
        "if sys::status(file)? != original | O_NONBLOCK {",
        "sys::set_status(&file, self.original)?;",
        "if sys::status(&file)? != self.original {",
    ] {
        assert_eq!(owner.matches(site).count(), 1, "{site}");
    }
    assert_eq!(clipboard.matches("Destination::new(fd)?").count(), 1);
    assert_eq!(clipboard.matches("struct Destination {").count(), 1);
    assert_eq!(owner.matches("impl Drop for Destination {").count(), 1);
    assert!(!clipboard.contains("pub struct Destination"));
    assert!(!clipboard.contains("from_raw_fd") && !clipboard.contains("as_raw_fd"));
    assert!(owner.contains("if !kind.is_fifo() && !kind.is_socket() {"));
    assert!(clipboard.contains("const O_NONBLOCK: usize = 0o4000;"));
    assert!(clipboard.contains("const O_ACCMODE: usize = 3;"));
    // The client consumes format tables here. The no_std router below
    // consumes keymaps and selection sends through the same FIFO.
    let client = include_str!("../src/client.rs");
    let client = client.split("#[cfg(test)]").next().unwrap();
    assert_eq!(
        client.matches(".pop_descriptor()").count(),
        2,
        "the consumer's pop and the router's stream"
    );
    assert!(
        compact(client).contains("fnpop_right(&mutself)->Option<OwnedFd>{self.0.pop_descriptor()}")
    );
    assert_eq!(client.matches("read_keymap").count(), 2);
    assert!(compact(client).contains("fnkeymap(right:OwnedFd,format:u32,size:u32)->Result<Keymap>{read_keymap(right,format,size)}"));
    assert_eq!(client.matches("File::from(fd)").count(), 1);
    assert_eq!(client.matches("td_widgets::client::keymap_in(").count(), 1);
    assert!(client.contains("file.read_exact_at(bytes, 0)"));
    assert!(client.contains("metadata.is_file().then_some(metadata.len())"));
    let host = compact(client);
    assert_eq!(host.matches(".pop_right()").count(), 1);
    assert!(host.contains("ifmessage.opcode==dmabuf::FORMAT_TABLE{letsize=td_widgets::client::event_word(&EVENT_STORAGE,message)?asusize;letright=stream.pop_right()"));
    assert!(host.contains("ifsize==0||size>dmabuf::TABLE_LIMIT||!size.is_multiple_of(16)"));
    assert!(host.contains("if!metadata.is_file()||metadata.len()<sizeasu64"));
    assert!(host.contains("td_alloc::filled_vec(&EVENT_STORAGE,size,0u8).ok()?"));
    assert!(host.contains("file.read_exact_at(&mutbytes,0).ok()?"));
    assert_eq!(client.matches("File::from(right)").count(), 1);
    let policy = include_str!("../../td-widgets/src/client.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    let routed = compact(policy);
    assert_eq!(policy.matches(".pop_right()").count(), 2);
    assert!(routed.contains("self.seat.keys.dispatch_in(admission,message,self.seat.keyboard,now,||stream.pop_right(),S::keymap,)?"));
    assert!(routed.contains("board.route_source_in(admission,message,live,||stream.pop_right())?"));
    assert_eq!(
        policy
            .matches("outcome(board, ClipboardEvent::Send(right))")
            .count(),
        1
    );
    assert_eq!(policy.matches("ClipboardEvent::Send(").count(), 1);
    assert!(!client.contains("ClipboardEvent::Send("));
    assert_eq!(policy.matches("read(right, format, size)").count(), 1);
    assert_eq!(policy.matches("Keymap::parse(source)").count(), 1);
    assert!(policy.contains("if size == 0 || size > 1024 * 1024 {"));
    assert!(policy.contains("inspect()?.is_none_or(|len| len < u64::from(size))"));
    assert!(policy.contains("td_alloc::filled_vec(admission, size as usize, 0u8)"));
    assert_eq!(policy.matches("read(&mut bytes)?").count(), 1);
    assert!(!client.contains("from_raw_fd") && !client.contains("as_raw_fd"));
    assert!(!client.contains("mmap"));
    let transport = include_str!("../src/wayland.rs");
    assert_eq!(transport.matches("sys::").count(), 5);
    for call in [
        "sys::readable(&self.stream, own, millis)",
        "sys::inherited(fd)",
        "sys::send_file(&self.stream, suffix, right)",
        "sys::receive(&self.stream, &mut self.read)",
        "sys::receive(stream, buffer)",
    ] {
        assert_eq!(transport.matches(call).count(), 1, "{call}");
    }
    assert_eq!(transport.matches("use crate::sys;").count(), 1);
    // The safe receipt's one receive, bounded, its rights handed out as
    // files; its send is its test's.
    let rights = include_str!("../src/rights.rs");
    let (rights_production, rights_tests) = rights.split_once("#[cfg(test)]").unwrap();
    assert_eq!(rights_production.matches("sys::").count(), 1);
    assert_eq!(
        rights_production
            .matches("let (count, fds) = sys::receive(stream, bytes).map_err(")
            .count(),
        1
    );
    assert!(rights_production.contains("if fds.len() > MAX_RIGHTS {"));
    assert!(rights_production.contains("pub const MAX_RIGHTS: usize = 4;"));
    assert!(!rights.contains("from_raw_fd") && !rights.contains("as_raw_fd"));
    assert_eq!(rights_tests.matches("sys::").count(), 1);
    // The poll's one caller is the connection's wait.
    let read_more = transport
        .split("pub fn read_more(&mut self) -> Result<()> {")
        .nth(1)
        .and_then(|rest| rest.split("\n    pub fn ").next())
        .unwrap();
    assert!(read_more.contains("sys::readable(&self.stream, own, millis)"));
    assert_eq!(
        transport
            .matches("use super::{sys, Connection, Inbox, Message, Result, STORAGE};")
            .count(),
        1
    );
    assert!(!transport.contains("from_raw_fd"));
    assert!(
        !compact(transport).contains("&mutInbox") && !transport.contains("&mut VecDeque"),
        "the FIFO is never lent out"
    );
    let production = transport.split("#[cfg(test)]").next().unwrap();
    assert!(
        !production.contains("as_raw_fd"),
        "no raw number leaves sys"
    );
    assert_eq!(transport.matches("outbox::send(").count(), 1);
    let send = include_str!("../../td-widgets/src/outbox.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert_eq!(send.matches("write(left, bytes, right)").count(), 1);
    assert_eq!(send.matches("right = None;").count(), 1);
    assert!(send.contains("bytes = bytes.get(n..).ok_or(Error::Excess)?;"));
    let inbox = include_str!("../../td-widgets/src/inbox.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    for pin in [
        "pub const DESCRIPTORS: usize = 8;",
        "pub const PENDING_BYTES: usize = 128 * 1024;",
        "pub const READ_BYTES: usize = 16 * 1024;",
        "rights: [Option<R>; DESCRIPTORS]",
        "if bytes.len() > READ_BYTES",
        "|| bytes.len() > PENDING_BYTES.saturating_sub(self.pending.len())",
        "|| rights.len() > DESCRIPTORS.saturating_sub(start)",
        ".find(|slot| slot.is_none())",
        "let right = self.rights.first_mut()?.take()?;",
        "self.rights.rotate_left(1);",
    ] {
        assert!(inbox.contains(pin), "{pin}");
    }
    let tight = compact(production);
    assert_eq!(
        tight
            .matches("Ok((count,rights))=>Read::Received(count,rights)")
            .count(),
        1
    );
    assert_eq!(
        compact(inbox)
            .matches(".accept_in(admission,buffer,(count,rights))")
            .count(),
        1
    );
    assert_eq!(
        tight
            .matches(".live_in(&STORAGE,&self.read,read,read_wait,||")
            .count(),
        1
    );
    assert_eq!(
        tight
            .matches("Inbox::drain_in(&STORAGE,|buffer|loop{matchsys::receive(stream,buffer)")
            .count(),
        1
    );
    assert_eq!(
        compact(inbox)
            .matches(".accept_in(admission,&buffer,read)")
            .count(),
        1
    );
    assert!(inbox.contains("let mut buffer = [0; READ_BYTES]"));
    assert!(inbox.contains("buffer.get(..count).ok_or(Error::Length)?"));
    assert_eq!(
        inbox
            .matches("self.receive_in(admission, bytes, rights)?")
            .count(),
        1
    );
    assert_eq!(tight.matches("self.inbox.pop()").count(), 1);
    assert_eq!(tight.matches("connection.inbox.push(fd)").count(), 1);
    for pin in [
        "inbox: Inbox<OwnedFd>",
        "pub fn pop_descriptor(&mut self) -> Option<OwnedFd>",
        "pub fn descriptors(&self) -> usize",
        "pub const WRITE_DEADLINE: Duration = Duration::from_secs(5);",
        "pub const CONNECT_DEADLINE: Duration = Duration::from_secs(5);",
        ".create_new(true)",
        ".mode(0o600)",
        "|path| std::fs::remove_file(path)",
        "File::set_len,",
    ] {
        assert!(transport.contains(pin), "{pin}");
    }
    assert!(tight.contains("residual.backing(sizeasu64,|path,file|same_pool(path,file),"));
    let policy = include_str!("../../td-widgets/src/endpoint.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    assert!(compact(policy).contains("ifletErr(error)=unlink(&path){returnErr(BackingError::Unlink(path,file,error));}resize(&file,size).map_err(BackingError::Size)?;"));
}

#[test]
fn control_socket_publication_keeps_kernel_path_and_identity_checks_explicit() {
    let source = include_str!("../src/control_socket.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    let policy = include_str!("../../td-widgets/src/control_socket.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    for pin in [
        "const PATH_BYTES: usize = 107;",
        "const NAME_BYTES: usize = 80;",
        "/proc/self/fd/{fd}",
        "const STATUS_BYTES: usize = 64 * 1024;",
        "const UID_BYTES: usize = 11;",
        "bytes.len() > STATUS_BYTES",
        "bytes.len() > UID_BYTES",
        "overflow == uid || overflow == 0",
    ] {
        assert!(policy.contains(pin), "{pin}");
    }
    for forbidden in ["65534", "TD_TEST_TRUSTED_ROOT", "env::", "UnixListener"] {
        assert!(!policy.contains(forbidden), "{forbidden}");
    }
    for pin in [
        "const O_DIRECTORY: i32 = 0o200000;",
        "const O_NOFOLLOW: i32 = 0o400000;",
        "const O_PATH: i32 = 0o10000000;",
        "socket_name(path.as_os_str().as_bytes())",
        "descriptor_path(&parent, Some(name))?",
        "fs::symlink_metadata(&self.pinned_path)",
        "fs::remove_file(&self.pinned_path)",
        "filled_vec(admission, STATUS_BYTES + 1, 0)",
        "UnixListener::bind(&pinned_path)",
        "custom_flags(O_PATH | O_DIRECTORY | O_NOFOLLOW)",
        "custom_flags(O_PATH | O_NOFOLLOW)",
        "File::open(\"/proc/self/status\")",
        "File::open(\"/proc/sys/kernel/overflowuid\")",
        "[0; UID_BYTES + 1]",
        "status_uid(bytes).map_err(record_error)?",
        "overflow_uid(bytes).map_err(record_error)?",
        "unambiguous_uid(uid, overflow).map_err(record_error)",
        "Permissions::from_mode(0o600)",
        "identity(&named) != identity(&self.node.metadata()?)",
        "fs::metadata(descriptor_path(&self.parent, None)?).map_err",
        "control cleanup parent is unavailable",
        "trusted_ancestor(&current.metadata()?, uid)?",
        "metadata.uid() != uid && metadata.uid() != 0",
        "metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0",
    ] {
        assert!(production.contains(pin), "{pin}");
    }
    assert_eq!(production.matches("UnixListener::bind(").count(), 1);
    assert!(!production.contains("UnixStream::connect"));
    assert!(!production.contains("std::env"));
    assert!(!production.contains("env::"));
    assert!(!production.contains("canonicalize"));
    assert!(!production.contains("65534"));
    assert!(!production.contains("TD_TEST_TRUSTED_ROOT"));
    // The socket is the sole caller of the listener; the worker owns it
    // whole and the runner never opens one.
    for other in [
        include_str!("../src/control_worker.rs"),
        include_str!("../src/replay.rs"),
        include_str!("../../td-widgets/src/control.rs"),
    ] {
        assert!(!other.contains("UnixListener"));
    }
}

#[test]
fn control_worker_keeps_bounded_nonblocking_transport_separate_from_consumer_state() {
    let source = include_str!("../src/control_worker.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    for pin in [
        "pub use td_encoding::control::worker::CONNECTIONS;",
        "let mut scratch = [0; IO_BYTES];",
        "td_alloc::string_in(&budget, \"td-ui-control\")",
        ".name(name)",
        "Connection::accept_in(stop.budget(), stream, Instant::now())",
        ".checked_add(DEADLINE)",
        "mpsc::sync_channel(CONNECTIONS)",
        "mpsc::sync_channel(1)",
        "self.conversation.step(",
        "Conversation::accept_in(budget, deadline)",
        "drive(",
        "respond_copy_in(",
        "requests.try_send(job)",
        "self.requests.try_recv()",
        "next_live(",
        "respond_in(",
        "reply.try_send(response)",
        "thread::park_timeout",
        ".join()",
    ] {
        assert!(production.contains(pin), "{pin}");
    }
    let jobs = include_str!("../../td-widgets/src/control_worker.rs")
        .split("#[cfg(test)]")
        .next()
        .unwrap();
    for pin in [
        "self.session.step(",
        "Turn::Shutdown => Attempt::Failed",
        "self.live.try_clone().ok()?",
        "self.live.at(now)",
        "self.live.cancel()",
        "connections.turn(",
        "park(poll_interval(connections.is_empty()))",
        "while !stop.load(Ordering::Acquire)",
        "for _ in 0..CONNECTIONS",
        "Duration::from_secs(5)",
        "Duration::from_millis(10)",
        "Duration::from_millis(100)",
        "now < self.deadline",
    ] {
        assert!(jobs.contains(pin), "{pin}");
    }
    assert!(!jobs.contains("Controller") && !jobs.contains("App"));
    let policy = include_str!("../../td-encoding/src/control/worker.rs");
    let policy = policy.split("#[cfg(test)]").next().unwrap();
    assert!(policy.contains("pub const CONNECTIONS: usize = 8;"));
    assert!(policy.contains("slots: [Option<C>; CONNECTIONS]"));
    assert!(policy.contains("pub const IO_BYTES: usize = 16 * 1024;"));
    assert!(policy.contains("IO_BYTES.saturating_sub(suffix.len())"));
    assert!(policy.contains("refusal.response_into(&mut line)?"));
    // The worker parses only through the consumer's `Parse` and touches no
    // consumer state: the one generic parameter is the request type.
    assert_eq!(policy.matches("R::parse_owned(payload)").count(), 1);
    assert!(!policy.contains("Controller"));
    assert!(!policy.contains("App"));
    assert!(!production.contains("::parse_owned("));
    assert!(policy.contains("bytes.capacity() <= MAX_FRAME"));
    assert!(policy.contains("scratch: &mut [u8; IO_BYTES]"));
    assert!(!production.contains("Controller"));
    assert!(!production.contains("App"));
    let socket = include_str!("../src/control_socket.rs");
    assert!(socket.contains("socket.listener.set_nonblocking(true)?"));
    assert!(socket.contains("stream.set_nonblocking(true)?"));
    for forbidden in [
        "mpsc::channel(",
        ".read_exact(",
        ".write_all(",
        ".recv()",
        ".send(",
    ] {
        assert!(!production.contains(forbidden), "{forbidden}");
    }
    // The replay runner is the framing's only other reader of a stream:
    // one header, one body, one framed reply, no state of its own.
    let replay = include_str!("../src/replay.rs");
    let replay = replay.split("#[cfg(test)]").next().unwrap();
    let codec = include_str!("../../td-encoding/src/control/replay.rs");
    let codec = codec.split("#[cfg(test)]").next().unwrap();
    assert_eq!(replay.matches("replay::run_in(").count(), 1);
    assert_eq!(replay.matches("input.read(bytes)").count(), 1);
    assert_eq!(
        codec.matches("read_in(header, scratch, admission,").count(),
        1
    );
    assert!(codec.contains("while fill(&mut header, &mut read)?"));
    assert!(codec.contains("if !fill(bytes, &mut read)?"));
    assert!(codec.contains("respond(payload).map_err(RunError::Response)?;"));
    assert_eq!(
        replay
            .matches("frame_parts(handle(bytes).as_bytes())")
            .count(),
        1
    );
    assert_eq!(
        replay
            .matches("reply_in(bytes, reply, &mut handle)")
            .count(),
        1
    );
    assert_eq!(replay.matches("replay::write_reply(").count(), 1);
    assert_eq!(replay.matches("output.write(part)").count(), 1);
    assert_eq!(replay.matches("Write::flush").count(), 1);
    assert!(codec.contains("for mut part in [header.as_slice(), body]"));
    assert!(codec.contains("flush(output).map_err(WriteError::Output)"));
    assert!(!replay.contains("struct "));
    assert!(!replay.contains("static "));
}

#[test]
fn the_toolkit_declares_its_shared_libraries_and_gate() {
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let code: String = manifest
        .lines()
        .map(|line| line.split('#').next().unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        code.contains("td-alloc = { path = \"../td-alloc\" }"),
        "the toolkit uses the shared allocation helpers"
    );
    assert!(
        code.contains("td-font = { path = \"../td-font\" }"),
        "the toolkit reads fonts through the shared reader"
    );
    assert!(
        code.contains("td-coverage = { path = \"../td-coverage\" }"),
        "the toolkit covers glyphs and paths through the shared rasterizer"
    );
    assert!(code.contains("td-draw = { path = \"../td-draw\" }"));
    assert!(code.contains("td-encoding = { path = \"../td-encoding\" }"));
    assert!(code.contains("td-widgets = { path = \"../td-widgets\" }"));
    assert!(code.contains("td-keyboard = { path = \"../td-keyboard\" }"));
    assert!(code.contains("td-pixels = { path = \"../td-pixels\" }"));
    assert!(code.contains("[workspace]"), "own workspace root");
    assert!(code.contains("[package.metadata.td-gate]"));
    assert!(code.contains("clippy-all-targets = true"));
    for lint in [
        "unwrap_used",
        "expect_used",
        "panic",
        "unreachable",
        "todo",
        "unimplemented",
        "indexing_slicing",
    ] {
        assert!(
            code.contains(&format!("{lint} = \"deny\"")),
            "{lint} denied"
        );
    }
    let lock =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock")).unwrap();
    assert_eq!(
        lock.lines()
            .filter(|line| line.trim() == "[[package]]")
            .count(),
        11,
        "the toolkit lock lists itself, td-alloc, td-coverage, td-draw, td-encoding, td-font, td-keyboard, td-math, td-pixels, td-std, td-widgets"
    );
    assert!(!lock.contains("source ="));
}
