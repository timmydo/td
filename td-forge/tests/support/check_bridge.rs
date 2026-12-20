//! Fake trusted bridge, never executes candidate content.
use std::{
    env, fs,
    io::{self, Read},
};
fn main() {
    if env::args().nth(1).as_deref() == Some("review") {
        return advisory();
    }
    if env::args().nth(1).as_deref() == Some("peer") {
        return peer(&env::args().nth(2).unwrap());
    }
    if env::args().nth(1).as_deref() == Some("stderr") {
        return capture(env::args().skip(2));
    }
    assert!(env::vars_os().next().is_none());
    assert_eq!(env::current_dir().unwrap(), std::path::Path::new("/"));
    let mut args = env::args().skip(1);
    let Some(directory) = args.next() else {
        let exe = env::current_exe().unwrap();
        let root = exe.parent().unwrap();
        assert_eq!(io::stdin().read(&mut [0; 1]).unwrap(), 0);
        println!("probe output");
        eprintln!("probe diagnostics");
        let busy = root.join("busy").exists();
        if root.join("error").exists() {
            std::process::exit(2);
        }
        fs::write(root.join("availability"), "").unwrap();
        std::process::exit(i32::from(busy));
    };
    let dir = std::path::PathBuf::from(directory);
    let mode = args.next().unwrap();
    let proof = args.next().unwrap();
    assert!(args.next().is_none());
    let mut data = Vec::new();
    io::stdin().read_to_end(&mut data).unwrap();
    let mut parts = data.splitn(2, |b| *b == b'\n');
    let header = std::str::from_utf8(parts.next().unwrap()).unwrap();
    let body = parts.next().unwrap();
    assert!(body.starts_with(b"# v3 git bundle\n"));
    fs::write(dir.join("bridge.bundle"), body).unwrap();
    fs::write(dir.join("bridge.job"), header).unwrap();
    let id = header.split_ascii_whitespace().next().unwrap();
    match mode.as_str() {
        "mixed" => {
            let verdict = if header.contains(" refs/heads/work/topic ") {
                "fail"
            } else {
                "pass"
            };
            println!("{id} {verdict} {proof}");
        }
        "wait" => {
            // A hang guard only: a test holds the job across an endpoint's
            // cancel poll, so stay well past its deadline for that.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while !dir.join("release").exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            println!("{id} pass {proof}");
        }
        "wrong" => println!("{proof} pass {proof}"),
        "extra" => println!("{id} pass {proof}\nextra"),
        "exit" => {
            println!("{id} pass {proof}");
            std::process::exit(1);
        }
        "short" => print!("{id} pass {proof}"),
        "long" => println!("{id} pass {}", proof.repeat(100)),
        _ => println!("{id} {mode} {proof}"),
    }
}

fn advisory() {
    assert_eq!(env::current_dir().unwrap(), std::path::Path::new("/"));
    assert!(env::args().skip(1).eq([
        "review",
        "--model",
        "vendor/reviewer-1",
        "--effort",
        "high",
        "--max-cost",
        "1.03",
    ]));
    let exe = env::current_exe().unwrap();
    let root = exe.parent().unwrap();
    let data = io::read_to_string(io::stdin()).unwrap();
    fs::write(root.join("advisory.input"), data).unwrap();
    eprintln!("worker-only diagnostics");
    match fs::read_to_string(root.join("mode"))
        .unwrap_or_default()
        .as_str()
    {
        "fail" => {
            println!("partial");
            std::process::exit(1);
        }
        "oversize" => return println!("{}", "x".repeat(256 << 10)),
        "empty" => return println!(),
        "wait" => {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !root.join("release").exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
        "" => (),
        _ => panic!("unexpected mode"),
    }
    println!("<script>review</script>\u{202e}");
}

fn peer(mode: &str) {
    use std::io::Write;
    let mut input = io::stdin().lock();
    let mut hello = [0; 49];
    input.read_exact(&mut hello).unwrap();
    let mut output = io::stdout().lock();
    output.write_all(b"td-forge check 1\n").unwrap();
    if mode == "idle-exit" {
        output.write_all(&[0, 0]).unwrap();
        output.flush().unwrap();
        std::process::exit(2);
    }
    let id = "c".repeat(64);
    let line = format!(
        "{id} full t topic pin src through against result tree scope {} key 1 0 -\n",
        "a".repeat(64)
    );
    let data = if mode == "bad" {
        b"X v3 git bundle\n"
    } else {
        b"# v3 git bundle\n"
    };
    output
        .write_all(&(line.len() as u16).to_be_bytes())
        .unwrap();
    output
        .write_all(&(data.len() as u64).to_be_bytes())
        .unwrap();
    output.write_all(line.as_bytes()).unwrap();
    if mode == "short" {
        return;
    }
    output.write_all(data).unwrap();
    output.flush().unwrap();
    let mut report = String::new();
    input.read_to_string(&mut report).unwrap();
    if mode == "mismatch" {
        report = report.replace("pass", "fail");
    }
    if mode == "extra" {
        report.push('x');
    }
    output.write_all(report.as_bytes()).unwrap();
    output.flush().unwrap();
    if mode == "exit" {
        std::process::exit(2);
    }
}

// A transport that keeps the endpoint's diagnostics, which a worker
// discards, in a file for the test to read, and its pid beside it. It
// becomes the endpoint, so the worker's kill on a failed exchange
// reaches the endpoint itself.
fn capture(mut args: impl Iterator<Item = String>) {
    use std::os::unix::process::CommandExt;
    let path = args.next().unwrap();
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    fs::write(format!("{path}.pid"), std::process::id().to_string()).unwrap();
    let program = args.next().unwrap();
    let error = std::process::Command::new(program)
        .args(args)
        .stderr(log)
        .exec();
    panic!("{error}");
}
