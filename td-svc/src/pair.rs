//! One service lifecycle, two daemons, and a private descriptor on each stdin;
//! and the start gate they share with a `stop=leaf` leader's launch.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::Duration;

use td_svc_model::launch::within_bounds;

use crate::logs::said;
pub use td_svc_model::launch::{
    parse, parse_leaf, validate_command, Leaf, LEAF_VERB, MAX_LISTEN, VERB,
};
const START: u8 = 1;

pub fn command(left: &[String], right: &[String]) -> Result<Command, String> {
    validate_command(left)?;
    validate_command(right)?;
    // The running image stays executable even if its former store path is gone.
    let mut command = Command::new("/proc/self/exe");
    command
        .arg(VERB)
        .arg(left.len().to_string())
        .args(left)
        .args(right);
    command.stdin(Stdio::piped());
    Ok(command)
}

/// A `stop=leaf` leader: the unit's literal argv behind the start gate, so
/// nothing of the instance runs, or forks, before td-svc has placed it.
/// The unit's listeners travel as addresses, bound only after the grant.
pub fn leaf_command(argv: &[String], listen: &[Option<SocketAddr>]) -> Result<Command, String> {
    if argv.is_empty() {
        return Err("empty exec".into());
    }
    if !within_bounds(argv) {
        return Err("exec exceeds argument bounds or contains NUL".into());
    }
    if listen.iter().flatten().count() > MAX_LISTEN {
        return Err("more listeners than stdin and stdout".into());
    }
    let mut command = Command::new("/proc/self/exe");
    command.arg(LEAF_VERB);
    for address in listen.iter().flatten() {
        let mut text = [0u8; ADDRESS_TEXT];
        let word = td_alloc::format_into(&mut text, format_args!("{address}"))
            .map_err(|_| "listener address does not fit")?;
        command.arg(word);
    }
    command.arg("--").args(argv);
    command.stdin(Stdio::piped());
    Ok(command)
}

/// Room for the longest address Rust displays: a scoped IPv6 one and port.
const ADDRESS_TEXT: usize = 64;

/// The trampoline: wait for the grant, bind the unit's listeners, then
/// become the unit's program, with the first listener (or the null stdin
/// an ungated unit gets) as stdin, the second (or the stdout td-svc gave
/// this process) as stdout, and td-svc's stderr. Returns only on failure,
/// having exec'd nothing.
///
/// The bind happens here, in the unit's leaf and after the grant, so a
/// refused start holds no port, and as root, before the unit's own
/// credential switch, so a privileged port needs no capability. Nothing
/// but the program's stdin and stdout keeps a listener: std's sockets are
/// close-on-exec, and `Stdio` places a copy that is not.
pub fn leaf_exec(leaf: &Leaf<'_, String>, grant: &mut impl Read) -> String {
    use std::os::unix::process::CommandExt;
    if leaf.listen.len() > MAX_LISTEN {
        return said(format_args!("at most {MAX_LISTEN} listeners"));
    }
    let mut addresses = [None; MAX_LISTEN];
    for (slot, word) in addresses.iter_mut().zip(leaf.listen) {
        match crate::service_bundle::listen_address(word) {
            Some(address) => *slot = Some(address),
            None => return said(format_args!("{word}: not a listener address")),
        }
    }
    if let Err(why) = await_start(grant) {
        return why;
    }
    let Some(program) = leaf.argv.first() else {
        return "empty exec".into();
    };
    let mut command = Command::new(program);
    command
        .args(leaf.argv.get(1..).unwrap_or(&[]))
        .stdin(Stdio::null());
    for (index, address) in addresses.iter().flatten().enumerate() {
        let listener = match TcpListener::bind(address) {
            Ok(listener) => Stdio::from(OwnedFd::from(listener)),
            Err(error) => return said(format_args!("listen {address}: {error}")),
        };
        if index == 0 {
            command.stdin(listener);
        } else {
            command.stdout(listener);
        }
    }
    let error = command.exec();
    format!("{program}: {error}")
}

/// EOF without the exact grant prevents the gated commands from starting.
pub fn await_start(input: &mut impl Read) -> Result<(), String> {
    let mut grant = Vec::new();
    input
        .take(2)
        .read_to_end(&mut grant)
        .map_err(|e| format!("start gate: {e}"))?;
    if grant != [START] {
        return Err("start gate refused or supervisor disconnected".into());
    }
    Ok(())
}

/// Called only after placement, recording, and installing the supervisor waiter.
pub fn release_start(pipe: Option<ChildStdin>, placed: bool, recorded: bool) -> Result<(), String> {
    if !placed {
        return Err("start refused: its leader was not placed in its cgroup".into());
    }
    if !recorded {
        return Err("start refused: its leader's pid/starttime was not recorded".into());
    }
    let mut pipe = pipe.ok_or("start gate is missing")?;
    pipe.write_all(&[START])
        .map_err(|e| format!("start gate: {e}"))
}

fn spawn(argv: &[String], endpoint: UnixStream) -> Result<Child, String> {
    validate_command(argv)?;
    let program = argv.first().ok_or("missing paired executable")?;
    let mut command = Command::new(program);
    command.args(argv.get(1..).unwrap_or(&[]));
    command.stdin(Stdio::from(OwnedFd::from(endpoint)));
    // No new process group: both peers stay in the unit's containment.
    command
        .spawn()
        .map_err(|e| format!("paired executable {program}: {e}"))
}

struct Peers {
    left: Child,
    right: Option<Child>,
}

impl Drop for Peers {
    fn drop(&mut self) {
        // Child remembers a reaped status; kill never targets a reused PID.
        let _ = self.left.kill();
        if let Some(right) = &mut self.right {
            let _ = right.kill();
        }
        let _ = self.left.wait();
        if let Some(right) = &mut self.right {
            let _ = right.wait();
        }
    }
}

#[derive(Debug)]
pub struct Ended {
    pub peer: &'static str,
    pub status: ExitStatus,
}

pub fn run(left: &[String], right: &[String]) -> Result<Ended, String> {
    validate_command(left)?;
    validate_command(right)?;
    let (a, b) = UnixStream::pair().map_err(|e| format!("private pair socket: {e}"))?;
    let mut peers = Peers {
        left: spawn(left, a)?,
        right: None,
    };
    peers.right = Some(spawn(right, b)?);
    let Peers { left, right } = &mut peers;
    let right = right.as_mut().ok_or("missing second peer")?;
    loop {
        if let Some(status) = left
            .try_wait()
            .map_err(|e| format!("first peer wait: {e}"))?
        {
            return Ok(Ended {
                peer: "first",
                status,
            });
        }
        if let Some(status) = right
            .try_wait()
            .map_err(|e| format!("second peer wait: {e}"))?
        {
            return Ok(Ended {
                peer: "second",
                status,
            });
        }
        // Keeping Child ownership makes termination immune to PID reuse.
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use td_svc_model::launch::{MAX_ARGS, MAX_BYTES};

    /// A leaf leader's argv keeps the bounds a pair's does, at both ends.
    #[test]
    fn a_leaf_command_keeps_a_pairs_bounds() {
        let leaf = |argv: Vec<String>| {
            let mut args = vec!["--".to_string()];
            args.extend(argv);
            parse_leaf(&args).map(|leaf| leaf.argv.to_vec())
        };
        let most = vec!["a".to_string(); MAX_ARGS];
        assert_eq!(leaf(most.clone()), Ok(most.clone()));
        assert!(leaf_command(&most, &[]).is_ok());
        let too_many = vec!["a".to_string(); MAX_ARGS + 1];
        assert!(leaf(too_many.clone()).is_err());
        assert!(leaf_command(&too_many, &[]).is_err());
        let largest = vec!["a".repeat(MAX_BYTES)];
        assert!(leaf(largest.clone()).is_ok());
        let too_large = vec!["a".repeat(MAX_BYTES + 1)];
        assert!(leaf(too_large.clone()).is_err());
        assert!(leaf_command(&too_large, &[]).is_err());
        let nul = vec!["a\0b".to_string()];
        assert!(leaf(nul.clone()).is_err());
        assert!(leaf_command(&nul, &[]).is_err());
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn actual_producer_routes_and_preserves_both_commands() {
        let left = args(&["/first", "", "two words", "--"]);
        let right = args(&["/second", "1", ""]);
        let command = command(&left, &right).unwrap();
        let mut wire: Vec<String> = command
            .get_args()
            .map(|s| s.to_str().unwrap().to_string())
            .collect();
        assert!(
            matches!(crate::route(&mut wire), crate::Route::PairRun { left: a, right: b } if a == left && b == right)
        );
    }

    #[test]
    fn start_gate_child() {
        if std::env::var_os("TD_PAIR_GATE_FIXTURE").is_none() {
            return;
        }
        if await_start(&mut std::io::stdin().lock()).is_ok() {
            println!("GATE-GRANTED");
        } else {
            println!("GATE-REFUSED");
        }
    }

    #[test]
    fn supervisor_release_requires_placement_and_recording() {
        for (placed, recorded) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "pair::tests::start_gate_child", "--nocapture"])
                .env("TD_PAIR_GATE_FIXTURE", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let grant = release_start(child.stdin.take(), placed, recorded);
            assert_eq!(grant.is_ok(), placed && recorded);
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success());
            let output = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                output.contains("GATE-GRANTED"),
                placed && recorded,
                "{output}"
            );
            assert_eq!(
                output.contains("GATE-REFUSED"),
                !(placed && recorded),
                "{output}"
            );
        }
    }

    #[test]
    fn startup_grant_requires_exact_bytes_and_eof() {
        assert!(await_start(&mut &[START][..]).is_ok());
        for bytes in [vec![], vec![0], vec![START, START], vec![START, 0, START]] {
            assert!(await_start(&mut bytes.as_slice()).is_err());
        }
    }
}
