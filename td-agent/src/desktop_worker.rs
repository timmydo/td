//! Native isolated desktop workspace. Root supplies the entry and views.
use crate::{files, workspace_slot};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;
use td_alloc::Alloc;
static A: Alloc = Alloc::UNLIMITED;

fn bad() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
pub(crate) fn send(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    out.write_all(&u16::try_from(data.len()).map_err(|_| bad())?.to_be_bytes())?;
    out.write_all(data)?;
    out.flush()
}
pub(crate) fn read<'a>(input: &mut impl Read, buf: &'a mut [u8]) -> io::Result<&'a str> {
    let mut len = [0; 2];
    input.read_exact(&mut len)?;
    let data = buf
        .get_mut(..usize::from(u16::from_be_bytes(len)))
        .ok_or_else(bad)?;
    input.read_exact(data)?;
    std::str::from_utf8(data).map_err(|_| bad())
}

pub(crate) fn launch(a: &Alloc) -> io::Result<std::os::unix::net::UnixStream> {
    let (account, policy) = workspace_slot::desktop(a)?;
    let word = |s: &str| td_alloc::string_in(a, s).map_err(|_| bad());
    let socket = account.launch(
        a,
        &policy,
        &[word("desktop-worker")?, word(account.human_home()?)?],
    )?;
    socket.set_read_timeout(Some(Duration::from_secs(10)))?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(socket)
}

pub(crate) fn request(a: &Alloc, arguments: &str, active: impl Fn() -> bool) -> io::Result<String> {
    let mut socket = launch(a)?;
    if !active() {
        return Err(bad());
    }
    send(&mut socket, arguments.as_bytes())?;
    let mut buf = [0; 4096];
    let result = read(&mut socket, &mut buf)?;
    td_alloc::format_in(
        a,
        format_args!("\nUntrusted desktop file result\n{result}\n"),
    )
    .map_err(|_| bad())
}

fn file(a: &Alloc, home: &Path, raw: &str) -> Result<String, String> {
    let invalid = || {
        workspace_slot::error_in(
            a,
            "Use a file below Documents/ or src/ and a line number or text and digest.",
        )
    };
    let args = crate::tools::arguments_json(raw).map_err(|_| invalid())?;
    let count = args.as_obj().ok_or_else(invalid)?.len();
    let name = args
        .get("path")
        .and_then(|p| p.as_str())
        .ok_or_else(invalid)?;
    let (dir, tail) = name.split_once('/').ok_or_else(invalid)?;
    if !matches!(dir, "Documents" | "src")
        || tail.split('/').any(|part| matches!(part, "" | "." | ".."))
        || name.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    let path =
        workspace_slot::joined_in(a, home, name).map_err(|e| workspace_slot::io_error(a, e))?;
    if let Some(text) = args.get("text").and_then(|t| t.as_str()) {
        let digest = args
            .get("digest")
            .and_then(|d| d.as_str())
            .ok_or_else(invalid)?;
        if count != 3
            || (!digest.is_empty()
                && (digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit())))
        {
            return Err(invalid());
        }
        let written = files::write_checked(
            a,
            &path,
            text,
            (!digest.is_empty()).then_some(digest),
            !digest.is_empty(),
        )?;
        return td_alloc::format_in(a, format_args!("Wrote {name} digest {}", written.digest))
            .map_err(|_| String::new());
    }
    let offset = match args.get("offset") {
        None => 0,
        Some(n) => usize::try_from(n.as_u64().ok_or_else(invalid)?).map_err(|_| invalid())?,
    };
    let line = match (
        count - usize::from(args.get("offset").is_some()),
        args.get("line"),
    ) {
        (1, None) => 1,
        (2, Some(n)) => n.as_u64().filter(|n| *n > 0).ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    let view = files::read(&path, Some(line), Some(60), &false.into())?;
    let next = view.next();
    let mut rendered = view.text;
    for note in &view.notes {
        td_alloc::write_fmt_in(a, &mut rendered, format_args!("\n[{note}]"))
            .map_err(|_| String::new())?;
    }
    if let Some(n) = next {
        td_alloc::write_fmt_in(
            a,
            &mut rendered,
            format_args!("\nRead on with line {n} and offset 0."),
        )
        .map_err(|_| String::new())?;
    }
    let rest = rendered.get(offset..).ok_or_else(invalid)?;
    let end = rest.floor_char_boundary(1700);
    let mut out = td_alloc::format_in(
        a,
        format_args!(
            "Read {name} digest {} line {line} offset {offset} total {} binary {}\n{}",
            view.digest,
            view.total,
            view.binary,
            rest.get(..end).ok_or_else(invalid)?
        ),
    )
    .map_err(|_| String::new())?;
    if end < rest.len() {
        td_alloc::write_fmt_in(
            a,
            &mut out,
            format_args!("\nTruncated. Continue line {line} offset {}", offset + end),
        )
        .map_err(|_| String::new())?;
    }
    Ok(out)
}

pub fn serve(args: &[String]) -> Result<(), String> {
    let [home] = args else {
        return Err(String::new());
    };
    let mut input = io::stdin().lock();
    let mut request = [0; 2048];
    let raw = read(&mut input, &mut request).map_err(|_| String::new())?;
    if raw == "monitor" {
        return crate::tasks::monitor::worker(&mut input, &mut io::stdout().lock())
            .map_err(|e| workspace_slot::io_error(&A, e));
    }
    let a = &A;
    let answer = file(a, Path::new(home), raw)
        .unwrap_or_else(|e| workspace_slot::error_in(a, format_args!("Failed: {e}")));
    let text = answer
        .get(..answer.floor_char_boundary(4096))
        .ok_or_else(String::new)?;
    send(&mut io::stdout().lock(), text.as_bytes()).map_err(|_| String::new())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn desktop_worker_enforces_paths_and_existing_digests() {
        let root = crate::files::tests::shm("desktop-file").unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        let call = |raw: &str| file(&A, root.path(), raw);
        let create = r#"{"path":"src/name","text":"hello","digest":""}"#;
        assert!(call(create).is_ok());
        assert!(call(create).is_err());
        assert!(call(r#"{"path":"src/../src/name"}"#).is_err());
        let text = call(r#"{"path":"src/name"}"#).unwrap();
        assert!(text.contains("hello"));
        let digest = text.split_whitespace().nth(3).unwrap();
        let change = format!(r#"{{"path":"src/name","text":"again","digest":"{digest}"}}"#);
        assert!(call(&change).is_ok());
        assert!(call(&change).is_err());
        std::fs::remove_file(root.path().join("src/name")).unwrap();
        assert!(call(&change).is_err());
        std::fs::write(root.path().join("src/name"), "é".repeat(1800)).unwrap();
        assert!(call(r#"{"path":"src/name"}"#)
            .unwrap()
            .contains("Truncated. Continue"));
        let page = call(r#"{"path":"src/name"}"#).unwrap();
        let offset = page.split_whitespace().last().unwrap();
        let page2 = call(&format!(
            r#"{{"path":"src/name","line":1,"offset":{offset}}}"#
        ))
        .unwrap();
        assert!(page2.contains('é'));
        std::fs::write(root.path().join("src/name"), "x\n".repeat(61)).unwrap();
        assert!(call(r#"{"path":"src/name","line":61,"offset":0}"#)
            .unwrap()
            .contains("61"));
        assert!(call(r#"{"path":"src/name"}"#)
            .unwrap()
            .contains("line 61 and offset 0"));
    }
}
