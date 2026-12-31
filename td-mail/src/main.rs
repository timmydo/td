// The client draws in a td-ui window, and the Wayland transport is td-ui's
// (UNSAFE.md, td-ui), so the crate forbids `unsafe`.
#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]

// A diagnostic sink may fail alongside the original operation.
macro_rules! diagnostic {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

#[macro_use]
mod log;

mod attach;
mod backend;
mod cache;
mod cli;
mod compare;
mod compose;
mod config;
mod jmap;
mod keybindings;
// td-mail's rules dialect over td-txt's engine, the td-regex crate.
mod regex;
mod rules;
mod spam;
mod submit;
#[cfg(test)]
mod testing;
mod ui;

use config::{AccountConfig, Config, PasswordSource};
use jmap::client::{JmapClient, JmapError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `td-mail/config.toml` under the configuration home. With no usable
/// home there is no default to read or name, so the command stops and
/// says so rather than reading `config.toml` wherever it was started.
fn default_config_path() -> PathBuf {
    match td_ui::xdg::from_env(td_ui::xdg::Base::Config) {
        Some(dir) => dir.join("td-mail").join("config.toml"),
        None => {
            diagnostic!("td-mail: {}", td_ui::xdg::Base::Config.missing());
            std::process::exit(1)
        }
    }
}

/// What a password_command failure begins with when there is no `sh` to
/// run it, as in td's mail jail, so the window can say what to use instead.
pub const NO_SHELL: &str = "password_command needs sh, and sh could not be started";

pub fn run_password_command(cmd: &str) -> Result<String, String> {
    run_password_command_with("sh", cmd)
}

fn run_password_command_with(shell: &str, cmd: &str) -> Result<String, String> {
    let output = Command::new(shell)
        .arg("-c")
        .arg(cmd)
        .output()
        .map_err(|e| match e.kind() {
            // The shell itself is absent: the command was never looked at.
            std::io::ErrorKind::NotFound => format!("{NO_SHELL} ({shell}: {e})"),
            _ => format!("failed to execute password command: {}", e),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "password command exited with {}: {}",
            output.status, stderr
        ));
    }

    let password = String::from_utf8(output.stdout)
        .map_err(|e| format!("password command output is not valid UTF-8: {}", e))?;

    Ok(password.trim_end_matches('\n').to_string())
}

/// What a password_file failure begins with, so the window can say where td
/// lets the file be rather than blaming the server or the address.
pub const PASSWORD_FILE_FAILURE: &str = "could not use password_file ";
/// The most of a password file that is read.
const MAX_PASSWORD_FILE: u64 = 64 * 1024;

/// The file's text with its trailing newlines trimmed, as the command source
/// does, so a file an editor wrote works. A failure names the path and never
/// the bytes. It must be a regular file that only its owner can reach, as ssh
/// asks of a key; both are asked of the descriptor, so a link's target is what
/// is judged and nothing can change between the check and the read, and a
/// FIFO's missing writer cannot hold the open.
pub fn read_password_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let fail = |why: String| format!("{PASSWORD_FILE_FAILURE}{}: {why}", path.display());
    let file = submit::open_regular(path).map_err(|e| fail(e.to_string()))?;
    let metadata = file.metadata().map_err(|e| fail(e.to_string()))?;
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(fail(format!(
            "others can reach it (mode {mode:o}); run chmod 600 on it"
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_PASSWORD_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| fail(e.to_string()))?;
    if bytes.len() as u64 > MAX_PASSWORD_FILE {
        return Err(fail("it exceeds 64 KiB".to_string()));
    }
    // One buffer holds the secret: it is trimmed in place, not copied.
    let mut password =
        String::from_utf8(bytes).map_err(|_| fail("it is not valid UTF-8".to_string()))?;
    let kept = password.trim_end_matches('\n').len();
    password.truncate(kept);
    if password.is_empty() {
        return Err(fail("it holds no password".to_string()));
    }
    Ok(password)
}

/// The credential portal's helper, where the `mail` package puts it: td-secret
/// ships beside td-mail, so `secret = "portal"` is a source inside a td jail
/// and nowhere else.
pub const PORTAL_HELPER: &str = "/app/bin/td-secret";

/// What every failure to get a credential from the portal begins with, so
/// the window can tell it from a server's and say how to store one.
pub const PORTAL_FAILURE: &str = "credential portal: ";

/// Ask the credential portal for the secret stored as mail/NAME. The helper
/// receives the secret over D-Bus and an fd and prints it. Trailing newlines
/// go as they do for a command's output, so a secret stored from a file an
/// editor wrote works. A failure names the helper and the credential, never
/// the bytes: the secret is not diagnostic text.
pub fn read_portal_credential(name: &str) -> Result<String, String> {
    read_portal_credential_from(PORTAL_HELPER, name)
}

fn read_portal_credential_from(helper: &str, name: &str) -> Result<String, String> {
    read_credential_from(helper, name, &["get", name], true)
}

fn read_credential_from(
    helper: &str,
    name: &str,
    args: &[&str],
    trim: bool,
) -> Result<String, String> {
    // No terminal for the helper: it takes nothing from stdin, and td-mail's
    // stdin is the screen's.
    let output = Command::new(helper)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{PORTAL_FAILURE}{} did not run: {}", helper, e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!(
                "{PORTAL_FAILURE}{} get {} failed with {}",
                helper, name, output.status
            )
        } else {
            format!("{PORTAL_FAILURE}{} get {}: {}", helper, name, stderr)
        });
    }
    let mut password = String::from_utf8(output.stdout).map_err(|_| {
        format!(
            "{PORTAL_FAILURE}{} get {}: the credential is not valid UTF-8",
            helper, name
        )
    })?;
    // Trimmed in place: one buffer holds the secret, not a second copy.
    if trim {
        let kept = password.trim_end_matches('\n').len();
        password.truncate(kept);
    }
    Ok(password)
}

#[cfg(test)]
mod password_file_tests {
    use super::{read_password_file, PASSWORD_FILE_FAILURE};
    use std::os::unix::fs::PermissionsExt;

    fn file(root: &td_fs::TempDir, name: &str, bytes: &[u8], mode: u32) -> std::path::PathBuf {
        let path = root.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn a_private_file_gives_its_text_without_trailing_newlines() {
        let root = td_fs::TempDir::new("mail-password-file").unwrap();
        let path = file(&root, "p", b"hunter 2\n\n", 0o600);
        assert_eq!(read_password_file(&path).unwrap(), "hunter 2");
        let path = file(&root, "bare", b"token", 0o400);
        assert_eq!(read_password_file(&path).unwrap(), "token");
    }

    /// A FIFO with no writer would hold a plain open forever, and with it the
    /// thread that connects every account. A real one, not a pipe's /proc
    /// link, whose open never waits; mkfifo's absence fails rather than skips,
    /// as this is the one test of that.
    #[test]
    fn a_fifo_with_no_writer_is_refused_at_once() {
        let root = td_fs::TempDir::new("mail-password-file-fifo").unwrap();
        let fifo = root.path().join("fifo");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo must exist");
        assert!(made.success());
        let err = read_password_file(&fifo).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    /// A link is judged by its target, the file that would be read.
    #[test]
    fn a_link_is_judged_by_its_target() {
        let root = td_fs::TempDir::new("mail-password-file-link").unwrap();
        let private = file(&root, "private", b"token\n", 0o600);
        let shared = file(&root, "shared", b"hunter2\n", 0o644);
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        assert_eq!(read_password_file(&link).unwrap(), "token");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&shared, &link).unwrap();
        let err = read_password_file(&link).unwrap_err();
        assert!(err.contains("mode 644"), "{err}");
    }

    /// Each refusal names the path and the reason and repeats none of the
    /// file.
    #[test]
    fn a_file_that_cannot_serve_is_refused_by_name_without_its_bytes() {
        let root = td_fs::TempDir::new("mail-password-file-refused").unwrap();
        let cases = [
            (file(&root, "group", b"hunter2", 0o640), "mode 640"),
            (file(&root, "world", b"hunter2", 0o604), "mode 604"),
            (file(&root, "empty", b"\n", 0o600), "holds no password"),
            (
                file(&root, "bytes", b"hunter2\xff", 0o600),
                "not valid UTF-8",
            ),
            (
                file(&root, "long", &[b'h'; 64 * 1024 + 1], 0o600),
                "exceeds 64 KiB",
            ),
            (root.path().join("absent"), "os error 2"),
            (root.path().to_path_buf(), "not a regular file"),
        ];
        for (path, reason) in cases {
            let err = read_password_file(&path).unwrap_err();
            assert!(err.starts_with(PASSWORD_FILE_FAILURE), "{err}");
            assert!(err.contains(&*path.to_string_lossy()), "{err}");
            assert!(err.contains(reason), "{err}");
            assert!(!err.contains("hunter2"), "{err}");
        }
        // The largest file served.
        let path = file(&root, "full", &[b'h'; 64 * 1024], 0o600);
        assert_eq!(read_password_file(&path).unwrap().len(), 64 * 1024);
    }
}

#[cfg(test)]
mod other_browser_tests {
    use super::other_browser;

    /// The configuration's command over the environment's; a blank
    /// configured one is none, and a blank environment one is passed over.
    #[test]
    fn the_configured_other_browser_comes_first_and_blank_is_none() {
        let some = |command: &str| Some(command.to_string());
        assert_eq!(
            other_browser(some("mine"), some("td-open --with web")),
            some("mine")
        );
        assert_eq!(
            other_browser(None, some("td-open --with web")),
            some("td-open --with web")
        );
        assert_eq!(other_browser(some(" "), some("td-open --with web")), None);
        assert_eq!(other_browser(None, some("  ")), None);
        assert_eq!(other_browser(None, None), None);
    }
}

#[cfg(test)]
mod portal_tests {
    use super::read_portal_credential_from;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn notebook_helper_receives_literal_metadata_and_preserves_password_bytes() {
        let root = td_fs::TempDir::new("mail-notebook-helper").unwrap();
        let helper = helper(root.path(), "[ \"$#\" = 4 ] && [ \"$1\" = get-mail ] && [ \"$2\" = 'work; false' ] && [ \"$3\" = 'https://mail.invalid/jmap?x=$HOME' ] && [ \"$4\" = 'me@example.com' ] || exit 9\nprintf 'token\\n'");
        let result = super::read_credential_from(
            &helper,
            "work; false",
            &[
                "get-mail",
                "work; false",
                "https://mail.invalid/jmap?x=$HOME",
                "me@example.com",
            ],
            false,
        )
        .unwrap();
        assert_eq!(result, "token\n");
    }

    /// Without a shell, as in td's mail jail, the failure says so rather
    /// than reading as a missing password file; a shell that cannot find
    /// the command is the command's failure.
    #[test]
    fn a_missing_shell_is_named_as_the_shell() {
        let root = td_fs::TempDir::new("mail-no-shell").unwrap();
        let absent = root.path().join("sh");
        let err =
            super::run_password_command_with(&absent.to_string_lossy(), "cat /x").unwrap_err();
        assert!(err.starts_with(super::NO_SHELL), "{err}");
        assert!(err.contains(&*absent.to_string_lossy()), "{err}");
        assert!(err.contains("os error 2"), "{err}");

        let err = super::run_password_command("/nonexistent/td-mail-password").unwrap_err();
        assert!(!err.contains(super::NO_SHELL), "{err}");
        assert!(err.starts_with("password command exited with"), "{err}");
    }

    /// A helper script holding `body`, written by a child shell, not this
    /// process: a descriptor open for writing here is copied into any child
    /// a sibling test thread is spawning, and until that child execs,
    /// running the script fails with ETXTBSY (td-install's
    /// `scratch::executable`). Each is a file of its own, so a test that
    /// keeps several runs each.
    fn helper(dir: &std::path::Path, body: &str) -> String {
        static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let made = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("td-secret-{made}"));
        let written = std::process::Command::new("/bin/sh")
            .args(["-c", "printf '%s\\n' \"$2\" > \"$1\"", "sh"])
            .arg(&path)
            .arg(format!("#!/bin/sh\n{body}"))
            .status()
            .unwrap();
        assert!(written.success(), "{written}: {}", path.display());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// The helper is asked `get NAME`, its stdin is the null device, and its
    /// trailing newlines go; every failure names the helper and the
    /// credential and never repeats what it printed. The stubs are `/bin/sh`
    /// scripts, the one path a shebang can name.
    #[test]
    fn the_helper_is_run_as_the_portal_expects_and_its_failures_are_named() {
        let dir = crate::testing::tempdir().unwrap();
        let echo = helper(
            dir.path(),
            "printf '%s:%s:%s\\n\\n' \"$1\" \"$2\" \"$(readlink /proc/self/fd/0)\"",
        );
        assert_eq!(
            read_portal_credential_from(&echo, "main").unwrap(),
            "get:main:/dev/null"
        );

        let refused = helper(dir.path(), "echo 'no such credential' >&2; exit 3");
        let err = read_portal_credential_from(&refused, "main").unwrap_err();
        assert!(err.contains("get main: no such credential"), "{err}");
        assert!(err.contains(&refused), "{err}");

        let silent = helper(dir.path(), "exit 4");
        let err = read_portal_credential_from(&silent, "main").unwrap_err();
        assert!(err.contains("get main failed with exit status: 4"), "{err}");

        let bytes = helper(dir.path(), "printf '\\377'");
        let err = read_portal_credential_from(&bytes, "main").unwrap_err();
        assert!(
            err.contains("get main: the credential is not valid UTF-8"),
            "{err}"
        );
        assert!(!err.contains('\u{fffd}'), "{err}");

        let absent = dir.path().join("missing").to_string_lossy().into_owned();
        let err = read_portal_credential_from(&absent, "main").unwrap_err();
        assert!(err.contains("did not run"), "{err}");
        assert!(err.contains(&absent), "{err}");

        // A placeholder's credential is asked for, and its server is not:
        // the helper's failure is the answer while the credential is
        // withheld, and the placeholder's once it is handed over.
        let (withheld, handed) = (
            crate::testing::tempdir().unwrap(),
            crate::testing::tempdir().unwrap(),
        );
        let mut placeholder = crate::config::AccountConfig {
            tls_ca_file: None,
            unix_socket: None,
            name: "main".to_string(),
            well_known_url: "https://mail.example.com/.well-known/jmap".to_string(),
            username: "you@example.com".to_string(),
            password: crate::config::PasswordSource::Command(helper(
                withheld.path(),
                "echo 'no such credential' >&2; exit 3",
            )),
            mail: crate::config::AccountMail::for_test(),
        };
        let err = crate::connect_account(&placeholder).err().unwrap();
        assert!(err.contains("no such credential"), "{err}");
        placeholder.password =
            crate::config::PasswordSource::Command(helper(handed.path(), "echo secret"));
        let err = crate::connect_account(&placeholder).err().unwrap();
        assert!(
            err.contains("is the provisioned placeholder; its server"),
            "{err}"
        );

        // Every failure carries the prefix the window recognises.
        for helper in [&refused, &silent, &bytes, &absent] {
            let err = read_portal_credential_from(helper, "main").unwrap_err();
            assert!(err.starts_with(super::PORTAL_FAILURE), "{err}");
        }
    }
}

pub fn read_password(account: &AccountConfig) -> Result<String, String> {
    match &account.password {
        PasswordSource::Command(command) => run_password_command(command),
        PasswordSource::File(path) => read_password_file(path),
        PasswordSource::Portal(name) => read_portal_credential(name),
        PasswordSource::Notebook => read_credential_from(
            PORTAL_HELPER,
            &account.name,
            &[
                "get-mail",
                &account.name,
                &account.well_known_url,
                &account.username,
            ],
            false,
        ),
    }
}

pub fn connect_account(account: &AccountConfig) -> Result<JmapClient, String> {
    let password = read_password(account)?;
    // The credential is asked for first, as for any account, so the
    // portal's answer is the same whether or not the account is set up;
    // a placeholder's server is never asked anything.
    if account.placeholder() {
        return Err(format!(
            "[account.{}] is the provisioned placeholder; its server {} is not contacted",
            account.name, account.well_known_url
        ));
    }
    let (_session, client) = JmapClient::discover(
        td_alloc::Alloc::UNLIMITED,
        &account.well_known_url,
        &account.username,
        &password,
        account.tls_ca_file.as_deref(),
        account.unix_socket.as_deref(),
    )
    .map_err(|e| match e {
        // The diagnostic already names what is missing and what
        // would answer it; a discovery prefix would only bury it.
        JmapError::NoFetchService(message) => message,
        other => format!("JMAP discovery error: {}", other),
    })?;
    Ok(client)
}

fn show_log() {
    let Some(path) = log::log_path() else {
        diagnostic!("td-mail: {}", td_ui::xdg::Base::State.missing());
        std::process::exit(1)
    };
    if !path.exists() {
        diagnostic!("No log file found at {}", path.display());
        std::process::exit(1);
    }
    let pager = std::env::var("PAGER").unwrap_or_else(|_| "less".to_string());
    let status = Command::new(&pager).arg(&path).status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => {
            diagnostic!("Failed to launch pager '{}': {}", pager, e);
            std::process::exit(1);
        }
    }
}

fn print_rules() -> io::Result<()> {
    let mut out = io::stdout().lock();
    let config_path = default_config_path();
    let rules_path = config_path
        .parent()
        .map(|p| p.join("rules.toml"))
        .unwrap_or_else(|| PathBuf::from("rules.toml"));

    if !rules_path.exists() {
        diagnostic!("No rules file found at {}", rules_path.display());
        std::process::exit(1);
    }

    let loaded = match rules::load_rules(&rules_path) {
        Ok(rules) => rules,
        Err(e) => {
            diagnostic!("Failed to load rules from {}: {}", rules_path.display(), e);
            std::process::exit(1);
        }
    };
    // The window refuses a rules file naming an account the
    // configuration does not have, so this says so too.
    match Config::load(&config_path) {
        Ok(config) => {
            let names: Vec<&str> = config.accounts.iter().map(|a| a.name.as_str()).collect();
            if let Err(e) = rules::check_accounts(&loaded, &names) {
                diagnostic!("Rules in {} are not used: {}", rules_path.display(), e);
                std::process::exit(1);
            }
        }
        Err(e) => diagnostic!(
            "Account names not checked: {}: {}",
            config_path.display(),
            e
        ),
    }
    let custom_headers = rules::extract_custom_headers(&loaded);

    writeln!(out, "Rules file: {}", rules_path.display())?;
    writeln!(out, "Rules loaded: {}", loaded.len())?;
    writeln!(out, "Custom headers requested: {}", custom_headers.len())?;
    writeln!(out)?;
    write!(out, "{}", rules::format_rules_for_display(&loaded))?;
    out.flush()
}

fn print_prompt(topic: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match topic {
        "config" => {
            let config_path = default_config_path();
            write!(
                out,
                r#"I need help generating a configuration file for td-mail, a mail client that connects via JMAP.

The config file goes at: {}

Here is the format:

```toml
[ui]
editor = "nvim"          # accepted and ignored: drafts are edited in the window
browser = "firefox"      # optional: browser for opening URLs ($BROWSER fallback, then xdg-open)
other_browser = "td-open --with web" # optional: browser a page's link opens in with Shift held ($OTHER_BROWSER fallback; "" for none)
page_size = 100           # optional: emails per page (default 500)
mouse = true              # optional: enable mouse support (default true)
sync_interval_secs = 60   # optional: background sync interval (default 60, 0 = off)

[mail]
archive_folder = "Archive"  # optional: target folder for 'a' archive action (default "archive")
deleted_folder = "Trash"    # optional: target folder for 'd' delete action (default "trash")
rules_mailbox_regex = "^INBOX$"  # optional: auto-run rules only when mailbox name matches (default "^INBOX$")
my_email_regex = "(?i)(timmy@example\\.com|me@work\\.com)" # optional: your addresses used by rules skip_if_to_me (default "^$")

[spam]
enabled = true            # optional: score new INBOX mail with the built-in classifier (default true)
threshold = 0.9           # optional: score >= this -> verdict "spam" (default 0.9)
ham_threshold = 0.2       # optional: score <= this -> verdict "ham"; between is "unsure" (default 0.2)
min_training = 20         # optional: trained messages per class before verdicts go live (default 20)

[retention.archive]
folder = "Archive"
days = 365                  # expire mail older than 365 days in Archive when pressing X

[retention.trash]
folder = "Trash"
days = 30                   # expire mail older than 30 days in Trash when pressing X

[retention.work-archive]
folder = "Old Mail"
days = 730
account = "work"            # optional: this account's policy alone (default: every account)

[account.personal]
well_known_url = "https://mx.example.com/.well-known/jmap"
username = "me@example.com"
secret = "portal"

[account.work]
well_known_url = "https://mx.work.com/.well-known/jmap"
username = "me@work.com"
password_command = "pass show email/work.com"
reply_from = "Me <me@work.com>"  # optional: [mail]'s keys, for this account alone
archive_folder = "Old Mail"
```

Rules:
- At least one [account.NAME] section is required (or legacy [jmap] with the same three fields).
- `well_known_url`, `username`, and exactly one of `password_command`, `password_file` or `secret` are required per account.
- `secret = "portal"` asks td's credential portal for the secret stored as mail/NAME for [account.NAME] (mail/default for a legacy [jmap] section); it needs no shell and no file, and it works inside a td jail only, where the helper is packaged. Submit the secret from the human session with `td-secret set mail/NAME < file`, then press Ctrl+Alt+Esc and W, verify the target and touch the enrolled token. NAME is 1 to 64 bytes of [A-Za-z0-9_-].
- `password_command` is a shell command that prints the password to stdout.
- `password_file` names a file holding the password, relative to this configuration's directory or absolute; `~` is not expanded. Its owner alone may reach it (chmod 600), and it is at most 64 KiB, with trailing newlines trimmed. It needs no shell. A td jail mounts this configuration's directory at another path, so keep the file there and name it relatively. The password rests unencrypted, readable by the account's unjailed processes and SSH sessions even while td-pass is locked, and it goes to whatever server this account names, with no approval; `secret = "td-pass"` is the source that guards it.
- Optional `unix_socket` names a private local socket and requires `http://localhost/.well-known/jmap` with no `tls_ca_file`. Install with `./install-apps`; the named launcher grants these exact paths. Restart after changing a socket path.
- Optional `tls_ca_file` names an absolute path to a PEM CA bundle (at most 64 KiB), read on connect. It replaces public roots only for the HTTPS origin of `well_known_url`; other origins use public roots. Certificate and hostname verification remain enabled.
- Quoted strings support \", \\, \n, \t escapes.
- `scrolloff` and `[theme]` were the terminal's; they are accepted and ignored. The window keeps the selection in view and draws with the toolkit's colours.
- Sending needs nothing here: a draft goes through the account's JMAP server (mail submission, RFC 8621), under the identity whose address the draft's From names; there is no SMTP setting.
- `archive_folder` and `deleted_folder` are mailbox targets for `a` and `d` in list views.
- An [account.NAME] section may also set `reply_from`, `archive_folder`, `deleted_folder`, `archive_mailbox_id` and `deleted_mailbox_id` for that account alone; what it leaves unset is [mail]'s. An account that sets a folder or its mailbox id takes no mailbox id for it from [mail]; an unset folder name is still [mail]'s. The mailbox ids are read by `--cli` alone. The legacy [jmap] account is named `default`.
- `rules_mailbox_regex` controls which mailbox names auto-run rules on refresh/fetch; default is `^INBOX$`.
- `my_email_regex` is matched against combined To/Cc and used by rules with `skip_if_to_me = true`.
- Both patterns are POSIX Extended Regular Expressions over bytes, with GNU `\w \W \b \B` and an optional leading `(?i)`; `\d \D \s \S` and `(?:...)` are accepted. Matching is leftmost-longest and ASCII. Lookaround, backreferences, named/comment groups, non-greedy quantifiers, `\uXXXX`/`\x..`/`\p{{...}}` and a pattern over 4 KiB are refused, and a refused pattern is a config error naming the pattern and the reason. See `td-mail --prompt=rules`.
- `[spam]` configures the built-in Bayesian classifier: it scores new INBOX mail and sets an `X-Tmc-Spam-Verdict` header that rules.toml can act on (train with `J`/`H` in the message view). See `td-mail --prompt=rules`.
- `[retention.NAME]` sections are optional folder retention policies used by `x` (preview) and `X` (expire) in mailbox view.
- Retention policy fields:
  - `folder` (required): mailbox name, role, or path (e.g. "INBOX/Alerts")
  - `days` (required): positive integer; emails older than this are deleted on `X`.
  - `account` (optional): the one configured account the policy is for; without it, every account's.

Please ask me for my email provider, username, and how I store passwords, then generate a config file.
"#,
                config_path.display()
            )?;
        }
        "rules" => {
            let config_path = default_config_path();
            let rules_path = config_path
                .parent()
                .map(|p| p.join("rules.toml"))
                .unwrap_or_else(|| PathBuf::from("rules.toml"));
            write!(
                out,
                r#"I need help generating a rules file for td-mail, a mail client.

The rules file goes at: {}

Here is the format:

```toml
# Simple rule: match a header with a regex, apply actions
[[rule]]
name = "mark newsletters read"
skip_if_to_me = true
[rule.match]
header = "From"
regex = "newsletter@"
[rule.actions]
mark_read = true

# Compound conditions: all, any, not
[[rule]]
name = "flag urgent from boss"
[rule.match]
all = [
    {{ header = "From", regex = "boss@example\\.com" }},
    {{ header = "Subject", regex = "(?i)urgent" }},
]
[rule.actions]
flag = true

# Move to folder
[[rule]]
name = "move alerts to subfolder"
[rule.match]
header = "Subject"
regex = "\\[ALERT\\]"
[rule.actions]
move_to = "INBOX/Alerts"

# Continue processing allows subsequent rules to also match
[[rule]]
name = "tag and continue"
continue_processing = true
[rule.match]
header = "To"
regex = "dev-team@"
[rule.actions]
flag = true

# Not condition
[[rule]]
name = "mark non-boss read"
[rule.match]
not = {{ header = "From", regex = "boss@" }}
[rule.actions]
mark_read = true

# Built-in spam classifier verdict (see the [spam] config section)
[[rule]]
name = "file spam"
[rule.match]
header = "X-Tmc-Spam-Verdict"
regex = "spam"
[rule.actions]
move_to = "junk"
```

Available match headers: From, To, Cc, Reply-To, Subject, Message-ID, plus any custom header (e.g. X-Spam-Score, X-Mailing-List).

The built-in Bayesian classifier scores new INBOX messages and injects two synthetic headers you can match on:
- X-Tmc-Spam-Verdict: "spam", "ham", or "unsure" (threshold already applied)
- X-Tmc-Spam-Score: the raw 0.0-1.0 score
Train it from the message view with `J` (mark spam) and `H` (mark not-spam); until trained past `[spam] min_training` per class, the verdict is always "unsure" so no rule fires.

Available actions:
- mark_read = true
- mark_unread = true
- flag = true
- unflag = true
- move_to = "MailboxName"  (supports name, role, or path like "INBOX/Sub")
- delete = true  (moves to Trash)

Conditions support: header/regex, all = [...], any = [...], not = {{...}}

Pattern dialect. Every `regex` is a POSIX Extended Regular Expression over bytes, with GNU's `\w \W \b \B` and an optional LEADING `(?i)` for case folding. Also accepted: `\d \D \s \S` as the ASCII classes, `(?:...)` as a plain group, `[[:word:]]` and `[[:ascii:]]`, and `\. \[ \] \( \) \| \+ \? \* \{{ \}} \^ \$ \\ \/ \-` as the literal character (`\t \n \r` as the byte).
Refused, each naming its byte offset: `\uXXXX`, `\x..`, `\p{{...}}`/`\P{{...}}` and any other unknown escape; a backreference; lookaround (`(?=` `(?!` `(?<=` `(?<!`); a named group; a comment group; an inline flag group that is not the leading `(?i)`; a non-greedy quantifier (`*?` `+?` `??` `{{n,m}}?`); `&&` inside a bracket expression; a negated shorthand inside one (`[\S]`); a non-ASCII character inside one; an unbalanced paren or bracket; and a pattern over 4 KiB. A refused pattern is a rules-file error naming the pattern and the reason.
Matching is POSIX leftmost-longest, so `x|xy` matches `xy`. `.` is one byte and matches a newline. `(?i)`, `\w`, `\b` and the named classes are ASCII, so `(?i)e` does not match an accented E. A pattern too expensive to decide counts as no match, so a rule that cannot be evaluated does not fire.

By default, only the first matching rule applies per email. Set `continue_processing = true` to allow subsequent rules to also match.
Set `skip_if_to_me = true` to skip a rule when `mail.my_email_regex` matches To or Cc.
Set `account = "NAME"` to run a rule for the configured [account.NAME] alone (`default` for a legacy [jmap] section); a rule without it runs for every account. A rule naming an account that is not configured, or an unknown key in a rule, its actions or its triage, makes the rules file fail to load.

Please ask me what kinds of emails I receive and how I want them organized, then generate a rules file.
"#,
                rules_path.display()
            )?;
        }
        _ => {
            diagnostic!(
                "Unknown prompt topic '{}'. Available topics: config, rules",
                topic
            );
            std::process::exit(1);
        }
    }
    out.flush()
}

/// Shift's browser for a page's link: the configuration's, else
/// `$OTHER_BROWSER` (`environment`), which td's mail package sets to
/// td-open asking for td-web; else none, and Shift opens nothing. A
/// blank `other_browser` is none, turning the package's off.
fn other_browser(configured: Option<String>, environment: Option<String>) -> Option<String> {
    let blank = |command: &String| command.trim().is_empty();
    match configured {
        Some(command) => (!blank(&command)).then_some(command),
        None => environment.filter(|command| !blank(command)),
    }
}

fn print_help_config() -> io::Result<()> {
    let mut out = io::stdout().lock();
    let config_path = default_config_path();
    writeln!(out, "Default config file: {}", config_path.display())?;
    writeln!(out)?;
    writeln!(out, "Available options:")?;
    writeln!(out)?;
    writeln!(out, "[ui]")?;
    writeln!(
        out,
        "  editor = \"nvim\"              # Accepted and ignored: drafts are edited in the window"
    )?;
    writeln!(out, "  browser = \"firefox\"           # Browser for opening URLs (fallback: $BROWSER, xdg-open)")?;
    writeln!(out, "  other_browser = \"td-open --with web\" # Browser a page's link opens in with Shift held (fallback: $OTHER_BROWSER; \"\" for none)")?;
    writeln!(
        out,
        "  page_size = 500              # Emails per page (default: 500)"
    )?;
    writeln!(
        out,
        "  mouse = true                 # Enable mouse support (default: true)"
    )?;
    writeln!(out, "  sync_interval_secs = 60      # Background sync interval in seconds (default: 60, 0 = off)")?;
    writeln!(out)?;
    writeln!(out, "[mail]")?;
    writeln!(out, "  archive_folder = \"archive\"   # Target folder for 'a' archive action (default: \"archive\")")?;
    writeln!(out, "  deleted_folder = \"trash\"     # Target folder for 'd' delete action (default: \"trash\")")?;
    writeln!(out, "  archive_mailbox_id = \"id\"    # Override archive folder by JMAP mailbox ID (--cli only)")?;
    writeln!(out, "  deleted_mailbox_id = \"id\"    # Override deleted folder by JMAP mailbox ID (--cli only)")?;
    writeln!(
        out,
        "  reply_from = \"Name <email>\"  # Override From header for replies/compose/forward"
    )?;
    writeln!(out, "  rules_mailbox_regex = \"^INBOX$\"  # Run rules only on matching mailbox names (default: \"^INBOX$\")")?;
    writeln!(out, "  my_email_regex = \"^$\"        # Your email addresses for skip_if_to_me rule option (default: \"^$\")")?;
    writeln!(out)?;
    writeln!(out, "[spam]                           # Built-in Bayesian spam classifier (scores new INBOX mail)")?;
    writeln!(
        out,
        "  enabled = true               # Score new INBOX messages (default: true)"
    )?;
    writeln!(
        out,
        "  threshold = 0.9              # Score >= this is verdict \"spam\" (default: 0.9)"
    )?;
    writeln!(out, "  ham_threshold = 0.2          # Score <= this is verdict \"ham\"; between is \"unsure\" (default: 0.2)")?;
    writeln!(out, "  min_training = 20            # Min trained messages per class before verdicts go live (default: 20)")?;
    writeln!(
        out,
        "  # Train with J (spam) / H (not-spam) in the message view; act on the"
    )?;
    writeln!(
        out,
        "  # X-Tmc-Spam-Verdict header from rules.toml (see: td-mail --prompt=rules)."
    )?;
    writeln!(out)?;
    writeln!(
        out,
        "[account.NAME]                   # At least one account required"
    )?;
    writeln!(
        out,
        "  well_known_url = \"https://.../.well-known/jmap\"  # JMAP discovery URL (required)"
    )?;
    writeln!(
        out,
        "  username = \"user@example.com\"                    # Email address (required)"
    )?;
    writeln!(out, "  secret = \"portal\"                                # The credential portal, mail/NAME (this, password_file or password_command)")?;
    writeln!(out, "  # unix_socket = \"/absolute/path/jmap/socket\"      # Server on this machine; use http://localhost/.well-known/jmap and no TLS CA")?;
    writeln!(out, "  tls_ca_file = \"/absolute/path/ca.pem\"              # Optional private CA for this HTTPS origin")?;
    writeln!(out, "  password_command = \"pass show email/example\"     # Shell command printing the password (or secret)")?;
    writeln!(out, "  password_file = \"mail.password\"                  # File holding it, beside this config, chmod 600 (or secret)")?;
    writeln!(out, "  reply_from, archive_folder, deleted_folder,      # Optional: [mail]'s keys for this account alone")?;
    writeln!(out, "  archive_mailbox_id, deleted_mailbox_id")?;
    writeln!(out)?;
    writeln!(
        out,
        "[retention.NAME]                 # Optional folder retention policies"
    )?;
    writeln!(
        out,
        "  folder = \"Archive\"            # Mailbox name to apply retention (required)"
    )?;
    writeln!(
        out,
        "  days = 365                   # Expire mail older than this many days (required)"
    )?;
    writeln!(
        out,
        "  account = \"NAME\"             # The one account it is for (default: every account)"
    )?;
    writeln!(out)?;
    writeln!(
        out,
        "# `scrolloff` under [ui] and a [theme] section were the terminal's: accepted, ignored."
    )?;
    writeln!(out)?;
    writeln!(out,
        "Legacy: [jmap] section with well_known_url, username, and a password source is also supported."
    )?;
    out.flush()
}

/// Launcher-only export: parse configuration without running credentials,
/// touching logs or caches, or requiring the server to be running.
fn fetch_unix_endpoints(args: &[String]) -> Result<(), String> {
    if args
        .iter()
        .any(|a| a != "--fetch-unix-endpoints" && !a.starts_with("--config="))
    {
        return Err("endpoint export accepts only --config=PATH".into());
    }
    let path = args
        .iter()
        .find_map(|a| a.strip_prefix("--config=").map(PathBuf::from))
        .unwrap_or_else(default_config_path);
    let config = match Config::load(&path) {
        Ok(config) => Some(config),
        Err(config::ConfigError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("cannot read mail configuration for private endpoint grants".into()),
    };
    let mut endpoints = Vec::new();
    if let Some(config) = config {
        for account in config.accounts {
            if let Some(path) = account.unix_socket {
                if !endpoints.contains(&path) {
                    if endpoints.len() == 64 {
                        return Err("at most 64 private Unix endpoints may be granted".into());
                    }
                    endpoints.push(path);
                }
            }
        }
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "td-mail-unix-v1").map_err(|e| e.to_string())?;
    for path in endpoints {
        writeln!(out, "{path}").map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

fn main() {
    if let Err(error) = run() {
        let _ = writeln!(io::stderr().lock(), "td-mail: {error}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        let mut out = io::stderr().lock();
        writeln!(out, "Usage: td-mail [OPTIONS]")?;
        writeln!(out)?;
        writeln!(out, "Options:")?;
        writeln!(
            out,
            "  --config=PATH    Use config file at PATH instead of default"
        )?;
        writeln!(
            out,
            "  --rules=PATH     Use rules file at PATH instead of default"
        )?;
        writeln!(out, "  --clear-cache    Delete all local email cache files")?;
        writeln!(out, "  --clear-log      Truncate the log file at startup")?;
        writeln!(out, "  --log            View the log file in $PAGER")?;
        writeln!(
            out,
            "  --offline        Browse cached mail without network access"
        )?;
        writeln!(out, "  --print-rules    Parse and print rules.toml")?;
        writeln!(
            out,
            "  --prompt=TOPIC   Print an AI-friendly prompt (config, rules)"
        )?;
        writeln!(
            out,
            "  --cli            Run in JSON-over-stdin/stdout CLI mode"
        )?;
        writeln!(
            out,
            "  --compare OLD NEW [--read-all] [--switched]\n                   Say whether all mail of account OLD is in account NEW"
        )?;
        writeln!(
            out,
            "  --help-cli       Print CLI mode protocol documentation"
        )?;
        writeln!(
            out,
            "  --help-config    Print default config path and all options"
        )?;
        writeln!(out, "  --help           Show this help")?;
        return out.flush();
    }

    // It refuses what does not belong to it, so before anything else is done.
    let comparison = match compare::Request::parse(&args).transpose() {
        Ok(comparison) => comparison,
        Err(usage) => {
            diagnostic!("{usage}");
            std::process::exit(1);
        }
    };

    if args.iter().any(|a| a == "--fetch-unix-endpoints") {
        let result = fetch_unix_endpoints(&args);
        if let Err(error) = result {
            diagnostic!("td-mail: {error}");
            std::process::exit(1);
        }
        return Ok(());
    }

    if args.iter().any(|a| a == "--clear-cache") {
        if let Err(e) = cache::Cache::clear_all_accounts() {
            diagnostic!("td-mail: {e}");
            std::process::exit(1);
        }
        diagnostic!("Cache cleared.");
    }

    if args.iter().any(|a| a == "--clear-log") {
        if let Err(e) = log::clear() {
            diagnostic!("{}", e);
            std::process::exit(1);
        }
    }

    if args.iter().any(|a| a == "--log") {
        show_log();
        std::process::exit(0);
    }

    if args.iter().any(|a| a == "--print-rules") {
        return print_rules();
    }

    if let Some(prompt_arg) = args.iter().find(|a| a.starts_with("--prompt=")) {
        let topic = &prompt_arg["--prompt=".len()..];
        return print_prompt(topic);
    }

    if args.iter().any(|a| a == "--prompt") {
        diagnostic!("Usage: --prompt=TOPIC (available topics: config, rules)");
        std::process::exit(1);
    }

    if args.iter().any(|a| a == "--help-cli") {
        return cli::print_help_cli();
    }

    if args.iter().any(|a| a == "--help-config") {
        return print_help_config();
    }

    // A comparison would log a line for each message, twice.
    if comparison.is_none() {
        log::init();
    }
    log_info!("[Main] td-mail starting");

    let config_path = args
        .iter()
        .find(|a| a.starts_with("--config="))
        .map(|a| PathBuf::from(&a["--config=".len()..]))
        .unwrap_or_else(default_config_path);

    let config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            log_error!("[Main] config {}: {}", config_path.display(), e);
            log_info!("[Main] td-mail exiting");
            diagnostic!("Error loading config from {}: {}", config_path.display(), e);
            diagnostic!("Create a config file with:");
            diagnostic!();
            diagnostic!("  [account.personal]");
            diagnostic!("  well_known_url = \"https://your-server/.well-known/jmap\"");
            diagnostic!("  username = \"you@example.com\"");
            diagnostic!("  secret = \"portal\"");
            std::process::exit(1);
        }
    };

    if let Some(request) = comparison {
        std::process::exit(compare::run(&request, &config));
    }

    // Load rules (optional — missing file = no rules)
    let rules_path = args
        .iter()
        .find_map(|a| a.strip_prefix("--rules="))
        .map(PathBuf::from)
        .unwrap_or_else(|| match config_path.parent() {
            Some(dir) => dir.join("rules.toml"),
            // A bare relative config name has no parent; its rules sit beside
            // it in the working directory.
            None => PathBuf::from("rules.toml"),
        });
    let account_names: Vec<&str> = config.accounts.iter().map(|a| a.name.as_str()).collect();
    let (compiled_rules, custom_headers) = if rules_path.exists() {
        let loaded = rules::load_rules(&rules_path)
            .and_then(|rules| rules::check_accounts(&rules, &account_names).map(|()| rules));
        match loaded {
            Ok(rules) => {
                let headers = rules::extract_custom_headers(&rules);
                diagnostic!(
                    "Loaded {} filtering rule(s){}",
                    rules.len(),
                    if headers.is_empty() {
                        String::new()
                    } else {
                        format!(" ({} custom header(s))", headers.len())
                    }
                );
                (rules, headers)
            }
            Err(e) => {
                // Logged too: a window the compositor starts has no
                // stderr anyone reads.
                log_warn!("[Main] rules in {} not used: {}", rules_path.display(), e);
                diagnostic!(
                    "Warning: failed to load rules from {}: {}",
                    rules_path.display(),
                    e
                );
                (Vec::new(), Vec::new())
            }
        }
    } else {
        (Vec::new(), Vec::new())
    };

    let offline = args.iter().any(|a| a == "--offline");

    if args.iter().any(|a| a == "--cli") {
        let result = cli::run_cli(config, compiled_rules, custom_headers, offline);
        log_info!("[Main] td-mail exiting");
        return result;
    }

    // `Config::parse` refuses a configuration with no account, so this holds;
    // saying it here is cheaper than a proof in a comment.
    let Some(first_account) = config.accounts.first() else {
        log_error!("[Main] no accounts in {}", config_path.display());
        log_info!("[Main] td-mail exiting");
        diagnostic!("No accounts configured in {}", config_path.display());
        std::process::exit(1);
    };

    if offline {
        diagnostic!("Offline mode ({})", first_account.name);
    }

    // Open the window before any account connects; the connections are
    // made behind it, so a server that is down, a network that is not up
    // yet, or a placeholder account leaves the window open on what the
    // cache holds, and a reconnect retries.
    let outcome = ui::run(
        config.accounts,
        0,
        config.ui.page_size,
        config.ui.browser,
        other_browser(config.ui.other_browser, std::env::var("OTHER_BROWSER").ok()),
        config.ui.mouse,
        config.ui.sync_interval_secs,
        config.mail.rules_mailbox_regex,
        config.mail.my_email_regex,
        config.mail.retention_policies,
        compiled_rules,
        config.spam,
        offline,
        config_path,
    );

    if let Err(e) = outcome {
        log_error!("[Main] window error: {}", e);
        log_info!("[Main] td-mail exiting");
        diagnostic!("Window error: {}", e);
        std::process::exit(1);
    }
    log_info!("[Main] td-mail exiting");
    Ok(())
}
