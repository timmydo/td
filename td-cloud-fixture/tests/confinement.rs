//! Pin the private peer's two fixed address operations.
#![allow(clippy::unwrap_used)]
use std::{fs, path::Path};

#[test]
fn only_the_fixed_loopback_aliases_reach_ioctl() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        assert!(entry.file_type().unwrap().is_file());
        let source = fs::read_to_string(entry.path()).unwrap();
        let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
        for escape in ["#[path", "include!(", "cfg_attr(", "asm!("] {
            assert!(!compact.contains(escape));
        }
        if entry.file_name() == "address.rs" {
            assert_eq!(compact.matches("allow(unsafe_code)").count(), 1);
            assert!(compact.contains("#[allow(unsafe_code)]fnalias("));
            assert_eq!(compact.matches("unsafe{").count(), 1);
            assert_eq!(compact.matches("extern\"C\"").count(), 1);
            assert!(compact.contains("unsafe{ioctl(socket.as_raw_fd(),0x8916,&rawmutreq)}"));
            assert_eq!(compact.matches("alias(").count(), 3);
            assert!(compact.contains(r#"alias(&socket,*b"lo:imds\0",[169,254,169,254])"#));
            assert!(compact.contains(r#"alias(&socket,*b"lo:wire\0",[168,63,129,16])"#));
        } else {
            assert!(!compact.contains("unsafe{"));
            assert!(!compact.contains("extern\""));
            assert!(!compact.contains("allow(unsafe_code)"));
        }
    }
}
