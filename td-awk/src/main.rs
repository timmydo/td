#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;
use td_alloc::{Budget, BudgetVec as List};
use td_awk::{Error, Machine, Output, Program};

struct Stdout;
impl Output for Stdout {
    fn write(&mut self, s: &[u8]) -> td_awk::Result<()> {
        io::stdout().write_all(s).map_err(|_| Error::Output)
    }
}

type Failure = &'static str;
fn report(e: Error) -> Failure {
    match e {
        Error::Memory => "allocation or memory limit",
        Error::Output => "cannot write output",
        Error::Depth => "nesting too deep",
        Error::DivisionByZero => "division by zero",
        Error::InvalidRegex => "invalid or excessive regular expression",
        Error::UnknownFunction => "unknown function or wrong number of arguments",
        Error::InvalidArgument => "invalid argument or assignment",
        _ => "syntax error or misplaced control statement",
    }
}
const MEMORY: Failure = "allocation or memory limit";
const USAGE: Failure =
    "usage: awk [-F separator] [-v name=value]... ('program' | -f script) [file ...]";

fn read(
    machine: &mut Machine<'_, '_>,
    line: &mut List<u8>,
    mut reader: impl BufRead,
) -> Result<bool, Failure> {
    loop {
        let part = reader.fill_buf().map_err(|_| "input read failed")?;
        if part.is_empty() {
            return if line.is_empty() {
                Ok(true)
            } else {
                machine.record(line).map_err(report)
            };
        }
        let pos = part.iter().position(|&c| c == b'\n');
        let prefix = part
            .get(..pos.unwrap_or(part.len()))
            .ok_or("input read failed")?;
        line.try_extend_from_slice(prefix).map_err(|_| MEMORY)?;
        let used = prefix.len() + usize::from(pos.is_some());
        reader.consume(used);
        if pos.is_some() {
            if !machine.record(line).map_err(report)? {
                return Ok(false);
            }
            line.clear();
        }
    }
}

fn read_program(script: &mut List<u8>, mut reader: impl BufRead) -> Result<(), Failure> {
    loop {
        let part = reader.fill_buf().map_err(|_| "cannot read program")?;
        let used = part.len();
        if used == 0 {
            break;
        }
        script.try_extend_from_slice(part).map_err(|_| MEMORY)?;
        reader.consume(used);
    }
    script.try_push(b'\n').map_err(|_| MEMORY)
}

fn run() -> Result<u8, Failure> {
    let b = Budget::new(128 * 1024 * 1024).map_err(|_| MEMORY)?;
    let mut args = List::new(&b).map_err(|_| MEMORY)?;
    for arg in std::env::args_os().skip(1) {
        args.try_push(arg.into_string().map_err(|_| "argument is not UTF-8")?)
            .map_err(|_| MEMORY)?;
    }
    let mut it = args.iter().map(String::as_str).peekable();
    let mut vars = List::new(&b).map_err(|_| MEMORY)?;
    let mut script = List::new(&b).map_err(|_| MEMORY)?;
    let mut from_file = false;
    while let Some(&word) = it.peek() {
        if word == "--" {
            it.next();
            break;
        }
        if !word.starts_with('-') || word == "-" {
            break;
        }
        it.next();
        let (flag, rest) = word.split_at_checked(2).ok_or(USAGE)?;
        let arg = if rest.is_empty() {
            it.next().ok_or(USAGE)?
        } else {
            rest
        };
        if flag == "-f" {
            if arg == "-" {
                read_program(&mut script, io::stdin().lock())?;
            } else {
                let file = File::open(arg).map_err(|_| "cannot open program")?;
                read_program(&mut script, BufReader::new(file))?;
            }
            from_file = true;
        } else {
            let pair = match flag {
                "-F" => ("FS", arg),
                "-v" => arg.split_once('=').ok_or(USAGE)?,
                _ => return Err(USAGE),
            };
            vars.try_push(pair).map_err(|_| MEMORY)?;
        }
    }
    let source = if from_file {
        core::str::from_utf8(&script).map_err(|_| "program is not UTF-8")?
    } else {
        it.next().ok_or(USAGE)?
    };
    let program = Program::parse(&b, source).map_err(report)?;
    let mut out = Stdout;
    let mut m = Machine::new(&program, &b, &mut out).map_err(report)?;
    for (name, value) in vars {
        m.assign(name, value.as_bytes()).map_err(report)?;
    }
    for (name, value) in std::env::vars_os() {
        m.environment(name.as_bytes(), value.as_bytes())
            .map_err(report)?;
    }
    if m.begin().map_err(report)? {
        let mut line = List::new(&b).map_err(|_| MEMORY)?;
        let mut any = false;
        for path in it {
            if let Some((name, value)) = path.split_once('=').filter(|(n, _)| td_awk::identifier(n))
            {
                m.assign(name, value.as_bytes()).map_err(report)?;
                continue;
            }
            any = true;
            m.file(path.as_bytes()).map_err(report)?;
            line.clear();
            let more = if path == "-" {
                read(&mut m, &mut line, io::stdin().lock())?
            } else {
                let f = File::open(path).map_err(|_| "cannot open input file")?;
                read(&mut m, &mut line, BufReader::new(f))?
            };
            if !more {
                break;
            }
        }
        if !any {
            m.file(b"-").map_err(report)?;
            read(&mut m, &mut line, io::stdin().lock())?;
        }
    }
    let status = m.end().map_err(report)?;
    io::stdout().flush().map_err(|_| "cannot flush output")?;
    Ok(status)
}

// td-regex bounds recursion assuming a stack large enough for its cap.
const STACK: usize = 256 << 20;
const _: () = assert!(td_regex::MAX_REPEAT_DEPTH as usize * td_regex::REPEAT_FRAME_BUDGET <= STACK);

fn main() -> ExitCode {
    let result = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(run)
        .map_err(|_| "cannot start interpreter")
        .and_then(|thread| std::thread::JoinHandle::join(thread).map_err(|_| "interpreter failed"))
        .and_then(|r| r);
    match result {
        Ok(status) => ExitCode::from(status),
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "awk: {e}");
            ExitCode::from(2)
        }
    }
}
