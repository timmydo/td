#![forbid(unsafe_code)]

use std::process::Command;

#[test]
fn only_help_is_accepted_without_a_window() -> std::io::Result<()> {
    let settings = || Command::new(env!("CARGO_BIN_EXE_td-settings"));
    for help in ["--help", "-h"] {
        let output = settings().arg(help).output()?;
        assert!(output.status.success());
        assert!(output.stdout.starts_with(b"usage: td-settings"));
        assert!(output.stderr.is_empty());
    }
    for args in [&["enable"][..], &["--help", "extra"], &["--help", "--help"]] {
        let output = settings().args(args).output()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stderr.starts_with(b"usage: td-settings"));
        assert!(output.stdout.is_empty());
    }
    Ok(())
}
