//! Run the installed interface in a disposable home with a stand-in for the
//! compositor. Restarting the service forces a scan without waiting on a timer.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use td_fs::TempDir;

fn wait(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for td-jobs");
        thread::sleep(Duration::from_millis(25));
    }
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Desktop {
    home: TempDir,
    peer: Option<thread::JoinHandle<()>>,
}

impl Desktop {
    fn new() -> Self {
        let home = TempDir::new_in(Path::new("/dev/shm"), "jobs").unwrap();
        fs::create_dir_all(home.join(".config/td-jobs")).unwrap();
        let socket = UnixListener::bind(home.join("desktop")).unwrap();
        let dir = home.to_path_buf();
        fs::write(home.join("notices"), "").unwrap();
        let peer = thread::spawn(move || {
            for stream in socket.incoming() {
                let mut stream = stream.unwrap();
                let mut request = String::new();
                stream.read_to_string(&mut request).unwrap();
                let reply = match request.as_str() {
                    "" => return,
                    "lock-state\n" if dir.join("locked").exists() => "ok\nlocked\n",
                    "lock-state\n" if dir.join("bad-reply").exists() => "ok\n",
                    "lock-state\n" => "ok\nunlocked\n",
                    _ if dir.join("busy").exists() => "unavailable desktop notice deferred\n",
                    _ => {
                        let mut file = File::options()
                            .append(true)
                            .open(dir.join("notices"))
                            .unwrap();
                        file.write_all(request.as_bytes()).unwrap();
                        "ok\n"
                    }
                };
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        Self {
            home,
            peer: Some(peer),
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-jobs"));
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.home.path())
            .env("SESSION_WORD", "ordinary");
        cmd
    }

    fn call(&self, args: &[&str], success: bool) -> String {
        let output = self.command().args(args).output().unwrap();
        assert_eq!(output.status.success(), success, "{args:?}: {output:?}");
        String::from_utf8(if success {
            output.stdout
        } else {
            output.stderr
        })
        .unwrap()
    }

    fn serve(&self) -> Service {
        let mut service = Service(
            self.command()
                .arg("serve")
                .arg(self.home.join("desktop"))
                .spawn()
                .unwrap(),
        );
        // The server binds before scanning. A reply proves the scan finished.
        wait(|| {
            assert!(service.0.try_wait().unwrap().is_none());
            let Ok(mut stream) = UnixStream::connect(self.home.join(".local/state/td-jobs/.run"))
            else {
                return false;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            stream.write_all(b"missing").unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            assert!(response.contains("no such job"), "{response:?}");
            true
        });
        service
    }

    fn write(&self, name: &str, bytes: impl AsRef<[u8]>) {
        fs::write(self.home.join(name), bytes).unwrap();
    }

    fn remove(&self, name: &str) {
        fs::remove_file(self.home.join(name)).unwrap();
    }

    fn notices(&self) -> String {
        fs::read_to_string(self.home.join("notices")).unwrap()
    }

    fn full(&self, args: &[&str]) -> String {
        let result = self
            .command()
            .args(args)
            .stdout(File::options().write(true).open("/dev/full").unwrap())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(error.contains("No space left"), "{error}");
        error
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        drop(UnixStream::connect(self.home.join("desktop")));
        if let Some(peer) = self.peer.take() {
            assert!(peer.join().is_ok() || thread::panicking());
        }
    }
}

const JOB: &str = ".config/td-jobs/mail";

#[test]
fn locked_then_catch_up_once_refuse_overlap_and_drain_on_removal() {
    let desktop = Desktop::new();
    desktop.write(JOB, "every = hour\nrun = sh run.sh $word *.txt\n");
    desktop.write(
        "run.sh",
        r#"read word && exit 9
printf '%s %s %s\n' "$SESSION_WORD" "$1" "$2"
printf 'error stream\n' >&2
printf x >> starts
n=0
while [ -d "$HOME" ] && [ ! -f go ] && [ "$n" -lt 30 ]; do
    sleep 1
    n=$((n+1))
done
printf 'finished\n'
"#,
    );
    desktop.write("locked", "");
    let service = desktop.serve();
    assert!(desktop.call(&[], true).contains("never run"));
    assert!(desktop
        .call(&["run", "mail"], false)
        .contains("desktop locked"));
    desktop.remove("locked");
    desktop.write("bad-reply", "");
    assert!(desktop.call(&["run", "mail"], false).contains("lock state"));
    assert!(!desktop.home.join("starts").exists());
    desktop.remove("bad-reply");
    drop(service);
    let _service = desktop.serve();
    wait(|| desktop.home.join("starts").exists());
    let running = desktop.call(&[], true);
    assert!(
        running.contains("running since") && running.contains("due"),
        "{running}"
    );
    assert!(desktop
        .call(&["run", "mail"], false)
        .contains("already running"));
    assert!(desktop
        .call(&["serve", "unused"], false)
        .contains("already running"));
    assert_eq!(desktop.notices(), "");
    desktop.remove(JOB);
    desktop.write("go", "");
    wait(|| desktop.call(&["log", "mail"], true).ends_with("finished\n"));
    assert_eq!(
        desktop.call(&["log", "mail"], true),
        "ordinary $word *.txt\nerror stream\nfinished\n"
    );
    assert!(desktop.call(&[], true).contains("No jobs"));
    assert!(desktop
        .call(&["run", "mail"], false)
        .contains("no such job"));
    assert_eq!(fs::read(desktop.home.join("starts")).unwrap(), b"x");
}

#[test]
fn one_failure_notice_through_retries_and_restarts_then_a_clear() {
    let desktop = Desktop::new();
    desktop.write(JOB, "every=week\nrun=sh fail.sh\n");
    desktop.write("fail.sh", "echo trouble >&2\nexit 7\n");
    let service = desktop.serve();
    wait(|| desktop.call(&[], true).contains("failed (exit 7)"));
    assert!(desktop.call(&[], true).contains("retry"));
    assert_eq!(desktop.call(&["log", "mail"], true), "trouble\n");
    drop(service);
    desktop.write("busy", "");
    drop(desktop.serve());
    assert_eq!(desktop.notices(), "");
    desktop.remove("busy");
    let service = desktop.serve();
    assert_eq!(desktop.notices(), "job-failed mail\n");
    assert_eq!(desktop.call(&["run", "mail"], true), "started mail\n");
    wait(|| desktop.call(&[], true).contains("failed (exit 7)"));
    drop(service);
    let service = desktop.serve();
    assert_eq!(desktop.notices(), "job-failed mail\n");
    desktop.write("fail.sh", "echo recovered\n");
    assert!(desktop.full(&["run", "mail"]).contains("started mail"));
    wait(|| desktop.call(&[], true).contains("succeeded"));
    assert_eq!(desktop.call(&["log", "mail"], true), "recovered\n");
    desktop.full(&["log", "mail"]);
    desktop.full(&[]);
    drop(service);
    drop(desktop.serve());
    drop(desktop.serve());
    assert_eq!(desktop.notices(), "job-failed mail\njob-clear mail\n");
    for file in ["record", "log"] {
        let meta = fs::metadata(desktop.home.join(".local/state/td-jobs/mail").join(file)).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
    }
}

#[test]
fn distinguish_a_missing_daemon_from_a_lost_manual_confirmation() {
    let desktop = Desktop::new();
    let args = ["run", "mail"];
    assert!(desktop.call(&args, false).contains("not running"));
    let state = desktop.home.join(".local/state/td-jobs");
    td_fs::private_dir(&state).unwrap();
    assert!(desktop.call(&args, false).contains("not running"));
    let socket = UnixListener::bind(state.join(".run")).unwrap();
    let peer = thread::spawn(move || {
        let (mut accepted, _) = socket.accept().unwrap();
        let mut name = String::new();
        accepted.read_to_string(&mut name).unwrap();
        assert_eq!(name, "mail");
    });
    assert!(desktop
        .call(&args, false)
        .contains("check td-jobs before retrying"));
    peer.join().unwrap();
}

#[test]
fn a_job_that_has_never_run_has_no_log_even_after_a_scan() {
    let desktop = Desktop::new();
    let args = ["log", "mail"];
    let missing = desktop.call(&args, false);
    assert!(missing.contains("no log for that job"));
    desktop.write(JOB, "every = later\n");
    let _service = desktop.serve();
    assert!(desktop.call(&[], true).contains("failed (configuration:"));
    assert_eq!(desktop.call(&args, false), missing);
    symlink(
        "missing",
        desktop.home.join(".local/state/td-jobs/mail/log"),
    )
    .unwrap();
    assert!(desktop.call(&args, false).contains("real regular file"));
}

#[test]
fn bad_files_stay_visible_and_repair_runs_the_job_immediately() {
    let desktop = Desktop::new();
    desktop.write(".config/td-jobs/.staging", "ignored");
    desktop.write(".config/td-jobs/bad name", "ignored");
    desktop.write(JOB, "every=day\nrun=missing-job-command\n");
    let service = desktop.serve();
    assert!(desktop
        .call(&["log", "mail"], true)
        .contains("could not start"));
    assert!(desktop
        .call(&["run", "../mail"], false)
        .contains("job name"));
    drop(service);
    desktop.remove(JOB);
    symlink("missing", desktop.home.join(JOB)).unwrap();
    drop(desktop.serve());
    let list = desktop.call(&[], true);
    assert!(
        list.contains("real regular file")
            && list.contains("bad name")
            && !list.contains("staging"),
        "{list}"
    );
    desktop.remove(JOB);
    desktop.write(JOB, "every=day\nevery=hour\n");
    assert!(desktop.call(&[], true).contains("duplicate every"));
    desktop.write(JOB, vec![b'a'; 128 * 1024 + 1]);
    assert!(desktop.call(&[], true).contains("128 KiB"));
    desktop.write(JOB, "every=hour\nrun=sh ok.sh\n");
    desktop.write("ok.sh", "echo repaired\n");
    fs::set_permissions(desktop.home.join(JOB), fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = desktop.call(&[], true);
    assert!(
        unreadable.contains("failed (configuration:") && unreadable.contains("Permission denied"),
        "{unreadable}"
    );
    fs::set_permissions(desktop.home.join(JOB), fs::Permissions::from_mode(0o666)).unwrap();
    assert!(desktop.call(&[], true).contains("writable by others"));
    fs::set_permissions(desktop.home.join(JOB), fs::Permissions::from_mode(0o600)).unwrap();
    let _service = desktop.serve();
    wait(|| desktop.call(&[], true).contains("succeeded"));
    assert_eq!(desktop.call(&["log", "mail"], true), "repaired\n");
    assert_eq!(desktop.notices(), "job-failed mail\n");
}

#[test]
fn one_catch_up_after_many_missed_turns_including_a_lost_worker() {
    let desktop = Desktop::new();
    desktop.write(JOB, "every=day\nrun=sh count.sh\n");
    desktop.write("count.sh", "printf x >> starts\n");
    let folder = desktop.home.join(".local/state/td-jobs/mail");
    td_fs::private_dir(&folder).unwrap();
    for (record, expected) in [
        ("v1 1 1 2 false false exit 0\n", "x"),
        ("v1 1 1 0 false false running\n", "xx"),
    ] {
        desktop.write(".local/state/td-jobs/mail/record", record);
        let service = desktop.serve();
        wait(|| desktop.call(&[], true).contains("succeeded"));
        drop(service);
        drop(desktop.serve());
        assert_eq!(
            fs::read_to_string(desktop.home.join("starts")).unwrap(),
            expected
        );
    }
    desktop.write(".local/state/td-jobs/mail/record", "corrupt\n");
    drop(desktop.serve());
    assert!(desktop.call(&[], true).contains("invalid job record"));
    assert_eq!(fs::read(desktop.home.join("starts")).unwrap(), b"xx");
}

#[test]
fn damaged_state_reports_the_job_and_repair_hands_the_notice_to_the_next_run() {
    let desktop = Desktop::new();
    desktop.write(JOB, "every = day\nrun = sh count.sh\n");
    desktop.write("count.sh", "printf x >> starts\n");
    let folder = desktop.home.join(".local/state/td-jobs/mail");
    td_fs::private_dir(&folder).unwrap();
    let record = ".local/state/td-jobs/mail/record";
    desktop.write(record, "corrupt\n");
    let service = desktop.serve();
    assert_eq!(desktop.notices(), "job-failed mail\n");
    assert!(desktop
        .call(&["run", "mail"], false)
        .contains("invalid job record"));
    assert_eq!(fs::read(folder.join("record")).unwrap(), b"corrupt\n");
    assert!(!desktop.home.join("starts").exists());
    desktop.remove(record);
    assert_eq!(desktop.call(&["run", "mail"], true), "started mail\n");
    wait(|| desktop.call(&[], true).contains("succeeded"));
    drop(service);
    drop(desktop.serve());
    assert_eq!(desktop.notices(), "job-failed mail\njob-clear mail\n");
    assert_eq!(fs::read(desktop.home.join("starts")).unwrap(), b"x");
}

#[test]
fn a_job_that_redirects_stdin_survives_a_dispatcher_crash_without_overlap() {
    let desktop = Desktop::new();
    desktop.write(JOB, "every = day\nrun = sh launch.sh\n");
    desktop.write("launch.sh", "exec sh hold.sh </dev/null\n");
    desktop.write(
        "hold.sh",
        r#"printf x >> starts
n=0
while [ -d "$HOME" ] && [ ! -f go ] && [ "$n" -lt 30 ]; do
    sleep 1
    n=$((n+1))
done
echo finished
"#,
    );
    let first = desktop.serve();
    wait(|| desktop.home.join("starts").exists());
    drop(first);
    let _second = desktop.serve();
    assert!(desktop
        .call(&["run", "mail"], false)
        .contains("already running"));
    assert!(desktop
        .call(&["--worker", "mail", "sh launch.sh"], false)
        .contains("job lock"));
    desktop.write("go", "");
    wait(|| desktop.call(&[], true).contains("succeeded"));
    assert_eq!(fs::read(desktop.home.join("starts")).unwrap(), b"x");
    assert_eq!(desktop.call(&["log", "mail"], true), "finished\n");
}
