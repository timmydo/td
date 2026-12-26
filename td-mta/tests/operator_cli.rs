#![deny(unsafe_code)]
#![allow(clippy::unwrap_used)]
use std::process::{Command, Output};
fn invoke(args: &[&str]) -> Output {
    let binary = if option_env!("TD_MTA_PORTABLE_CLI") == Some("1") {
        "/artifacts/td-mta"
    } else {
        env!("CARGO_BIN_EXE_td-mta")
    };
    Command::new(binary).args(args).output().unwrap()
}
#[test]
fn help_names_the_services_and_omits_local_store_commands() {
    let output = invoke(&["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("serve receive|web|relay|upkeep|acme"));
    assert!(help.contains("operator COMMAND"));
    for old in [
        "postgres ",
        "store init",
        "store verify",
        "backup --root",
        "restore --root",
        "device create --root",
        "config check --config",
    ] {
        assert!(!help.contains(old));
    }
}
#[test]
fn obsolete_commands_refuse_without_accessing_a_store() {
    for args in [
        vec!["postgres", "device-list"],
        vec!["store", "init", "--root", "/absent"],
        vec!["store", "verify", "--root", "/absent", "--all"],
        vec!["backup", "--root", "/absent", "--destination", "/absent"],
        vec!["restore", "--root", "/absent", "--destination", "/absent"],
        vec!["device", "list", "--root", "/absent"],
        vec!["config", "check", "--config", "/absent"],
    ] {
        assert_eq!(invoke(&args).status.code(), Some(2));
    }
}
#[test]
fn a_service_starts_only_with_the_arguments_it_knows() {
    for args in [
        vec!["serve"],
        vec!["serve", "everything"],
        // It needs a directory, which nobody else does.
        vec!["serve", "web"],
        vec!["serve", "relay", "--scratch", "/absent"],
        vec!["serve", "relay", "--mail"],
        vec!["serve", "relay", "--mail", "/absent", "--mail", "/absent"],
        vec!["serve", "relay", "--connection-file", "/absent"],
        // Commands of the server before this one.
        vec!["acme"],
        vec!["status"],
        vec!["stop"],
    ] {
        assert_eq!(invoke(&args).status.code(), Some(2), "{args:?}");
    }
}
#[test]
fn a_service_says_what_it_did_not_find() {
    let output = invoke(&["serve", "relay", "--mail", "/absent"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "{\"schema\":1,\"command\":\"serve\",\"status\":\"error\",\"stage\":\"mail\",\"error\":\"io\"}\n"
    );
}
