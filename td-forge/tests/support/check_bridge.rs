//! Fake trusted bridge, never executes candidate content.
use std::{
    env, fs,
    io::{self, Read},
};
fn main() {
    assert!(env::vars_os().next().is_none());
    assert_eq!(env::current_dir().unwrap(), std::path::Path::new("/"));
    let mut args = env::args().skip(1);
    let dir = std::path::PathBuf::from(args.next().unwrap());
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
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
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
