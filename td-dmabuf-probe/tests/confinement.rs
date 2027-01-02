//! Pin the probe's unsafe surface (`unsafe/td-dmabuf-probe.md`) to its
//! source: one module, glibc's eight calls, four value-pinned vgem and
//! PRIME requests, one writable shared mapping of the probe's own buffer,
//! one memfd, one descriptor send, and the drop from root before any
//! thread starts.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use std::{fs, path::Path};

fn compact(source: &str) -> String {
    source.chars().filter(|c| !c.is_whitespace()).collect()
}

fn sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.file_type().unwrap().is_file());
        let name = entry.file_name().into_string().unwrap();
        files.push((name, fs::read_to_string(entry.path()).unwrap()));
    }
    files.push((
        "device.rs".into(),
        include_str!("../../td-fs/src/device.rs").into(),
    ));
    files
}

#[test]
fn only_sys_holds_unsafe_code() {
    let files = sources();
    assert_eq!(
        {
            let mut names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
            names.sort_unstable();
            names
        },
        [
            "conn.rs",
            "device.rs",
            "fail.rs",
            "load.rs",
            "main.rs",
            "report.rs",
            "say.rs",
            "sys.rs",
            "sysfs.rs",
            "wire.rs"
        ]
    );
    for (name, source) in &files {
        let compact = compact(source);
        let is_main = name == "main.rs";
        assert_eq!(compact.matches("#[path").count(), usize::from(is_main));
        if is_main {
            assert!(compact.contains("#[path=\"../../td-fs/src/device.rs\"]moddevice;"));
        }
        for escape in ["include!(", "cfg_attr(", "asm!(", "global_asm!("] {
            assert!(!compact.contains(escape), "{name}: {escape}");
        }
        if name == "sys.rs" {
            continue;
        }
        for marker in [
            "unsafe{",
            "unsafefn",
            "unsafeimpl",
            "extern\"",
            "allow(unsafe_code)",
        ] {
            assert!(!compact.contains(marker), "{name}: {marker}");
        }
    }
    let main = compact(&files.iter().find(|(name, _)| name == "main.rs").unwrap().1);
    assert!(main.starts_with("//!") && main.contains("#![deny(unsafe_code)]"));
}

#[test]
fn sys_reaches_exactly_its_recorded_calls() {
    let source =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sys.rs")).unwrap();
    let sys = compact(&source);
    assert_eq!(sys.matches("allow(unsafe_code)").count(), 1);
    assert!(sys.contains("#![allow(unsafe_code)]"));
    assert_eq!(sys.matches("extern\"C\"").count(), 1);
    // The one foreign block declares exactly these.
    let block = sys.split_once("unsafeextern\"C\"{").unwrap().1;
    let block = block.split_once('}').unwrap().0;
    let declared: Vec<&str> = block
        .split("fn")
        .skip(1)
        .map(|item| item.split_once('(').unwrap().0)
        .collect();
    assert_eq!(
        declared,
        [
            "ioctl",
            "mmap",
            "munmap",
            "memfd_create",
            "sendmsg",
            "setgroups",
            "setresgid",
            "setresuid"
        ]
    );
    assert_eq!(sys.matches("unsafe{").count(), 14);
    // The four requests, each by value, each issued once.
    for (name, value) in [
        ("DRM_IOCTL_MODE_CREATE_DUMB", "0xc020_64b2"),
        ("DRM_IOCTL_PRIME_HANDLE_TO_FD", "0xc00c_642d"),
        ("DRM_IOCTL_VGEM_FENCE_ATTACH", "0xc010_6441"),
        ("DRM_IOCTL_VGEM_FENCE_SIGNAL", "0x4008_6442"),
    ] {
        assert!(
            sys.contains(&format!("pubconst{name}:u64={value};")),
            "{name}"
        );
        assert_eq!(sys.matches(&format!("{name},")).count(), 1, "{name}");
    }
    assert_eq!(sys.matches("ioctl(").count(), 1 + 4);
    // A writable shared mapping of a descriptor the caller owns, unmapped
    // whole, and nothing executable.
    assert!(sys.contains("constPROT_READ_WRITE:i32=1|2;"));
    assert!(sys.contains("constMAP_SHARED:i32=1;"));
    assert!(sys.contains(
        "mmap(std::ptr::null_mut(),length,PROT_READ_WRITE,MAP_SHARED,dmabuf.as_raw_fd(),0,)"
    ));
    assert_eq!(sys.matches("mmap(").count(), 2);
    assert!(sys.contains("munmap(base,length)"));
    assert_eq!(sys.matches("munmap(").count(), 2);
    assert!(!sys.contains("PROT_EXEC"));
    // One memfd, close-on-exec, one name.
    assert!(sys.contains("memfd_create(c\"td-dmabuf-probe\".as_ptr().cast(),MFD_CLOEXEC)"));
    assert_eq!(sys.matches("memfd_create(").count(), 2);
    // One send, one descriptor, never SIGPIPE.
    assert!(sys.contains("sendmsg(stream.as_raw_fd(),&rawconstmessage,MSG_NOSIGNAL)"));
    assert_eq!(sys.matches("sendmsg(").count(), 2);
    assert!(sys.contains("kind:SCM_RIGHTS,fd,"));
    // The drop: no groups, then the group, then the user, each whole.
    let groups = sys.find("setgroups(0,std::ptr::null())").unwrap();
    let gid = sys.find("setresgid(gid,gid,gid)").unwrap();
    let uid = sys.find("setresuid(uid,uid,uid)").unwrap();
    assert!(groups < gid && gid < uid);
    for call in ["setgroups(", "setresgid(", "setresuid("] {
        assert_eq!(sys.matches(call).count(), 2, "{call}");
    }
}

#[test]
fn the_probe_drops_root_before_it_speaks_wayland_or_starts_a_thread() {
    let source =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs")).unwrap();
    let main = compact(&source);
    assert_eq!(main.matches("sys::drop_to(").count(), 1);
    let session = main.find("load::join_session()").unwrap();
    let card = main.find(".open(&card_path)").unwrap();
    let drop = main.find("sys::drop_to(uid,gid)").unwrap();
    let connect = main.find("Conn::open(").unwrap();
    let thread = main.find("spawn_scoped(").unwrap();
    let load = main.find("load::run(").unwrap();
    assert!(session < card && card < drop && drop < connect && drop < thread && drop < load);
    // The nodes are opened only before the drop, and checked refused after.
    assert_eq!(main.matches("File::options()").count(), 1);
}
