use std::io::{self, Read, Write};
use td_pty::context::Context;

pub const INPUT: u8 = 1;
pub const SIZE: u8 = 2;
pub const EOF: u8 = 3;
pub const OUTPUT: u8 = 4;
pub const ERROR: u8 = 5;
pub const EXIT: u8 = 6;
const CONTEXT: u8 = 7;
pub const CONTEXT_BYTES: usize = 64 + 1 + 32 + 1 + 1;
pub const LIMIT: usize = 8192;

pub fn send(to: &mut impl Write, kind: u8, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > LIMIT {
        return Err(io::Error::other("oversized relay frame"));
    }
    to.write_all(&[kind])?;
    to.write_all(&(bytes.len() as u32).to_le_bytes())?;
    to.write_all(bytes)?;
    to.flush()
}

fn header(from: &mut impl Read) -> io::Result<(u8, usize)> {
    let mut header = [0; 5];
    from.read_exact(&mut header)?;
    let [kind, a, b, c, d] = header;
    let len = u32::from_le_bytes([a, b, c, d]) as usize;
    if len > LIMIT || !(INPUT..=CONTEXT).contains(&kind) {
        return Err(io::Error::other("invalid relay frame"));
    }
    Ok((kind, len))
}

/// First input frame of a PTY only, before the resize and keyboard workers.
/// The client supplies display hints, never an environment or a command.
pub fn send_context(
    to: &mut impl Write,
    name: &str,
    mux: Option<&str>,
    ssh: bool,
) -> io::Result<()> {
    crate::state::name(name)?;
    let labels = Context {
        ssh,
        mux,
        sandbox: Some(name),
    }
    .checked();
    let mut storage = [0; CONTEXT_BYTES];
    let text = td_alloc::format_into(
        &mut storage,
        format_args!("{name} {} {}", labels.mux.unwrap_or(""), u8::from(ssh)),
    )
    .map_err(|_| io::Error::other("terminal labels too long"))?;
    send(to, CONTEXT, text.as_bytes())
}

pub fn read_context<'a>(
    from: &mut impl Read,
    storage: &'a mut [u8; CONTEXT_BYTES],
) -> io::Result<Context<'a>> {
    let invalid = || io::Error::other("invalid terminal labels");
    let (CONTEXT, bytes) = read_into(from, storage)? else {
        return Err(invalid());
    };
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let (name, rest) = text.split_once(' ').ok_or_else(invalid)?;
    crate::state::name(name)?;
    let (mux, flag) = rest.split_once(' ').ok_or_else(invalid)?;
    let ssh = match flag {
        "0" => false,
        "1" => true,
        _ => return Err(invalid()),
    };
    let mux = (!mux.is_empty()).then_some(mux);
    let labels = Context {
        ssh,
        mux,
        sandbox: Some(name),
    };
    if labels.checked().mux != mux {
        return Err(invalid());
    }
    Ok(labels)
}

pub fn startup(from: &mut impl Read) -> io::Result<()> {
    if header(from)? != (OUTPUT, 0) {
        return Err(io::Error::other("missing sandbox startup frame"));
    }
    Ok(())
}

pub fn read_into<'a>(from: &mut impl Read, storage: &'a mut [u8]) -> io::Result<(u8, &'a [u8])> {
    let (kind, len) = header(from)?;
    let payload = storage.get_mut(..len).ok_or(io::ErrorKind::InvalidInput)?;
    from.read_exact(payload)?;
    Ok((kind, payload))
}

pub fn read(
    admission: &impl td_alloc::Reservations,
    from: &mut impl Read,
) -> io::Result<(u8, Vec<u8>)> {
    let (kind, len) = header(from)?;
    let mut bytes = td_alloc::filled_vec(admission, len, 0).map_err(crate::refused)?;
    from.read_exact(&mut bytes)?;
    Ok((kind, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    #[test]
    fn pty_labels_leave_the_next_frame_intact_and_reject_non_labels() -> io::Result<()> {
        let mut storage = [0; CONTEXT_BYTES];
        let mut bytes = Vec::new();
        let name = "a".repeat(64);
        let task = "X".repeat(32);
        send_context(&mut bytes, &name, Some(&task), true)?;
        send(&mut bytes, INPUT, b"echo hi")?;
        let mut stream = bytes.as_slice();
        let labels = read_context(&mut stream, &mut storage)?;
        assert!(labels.ssh);
        assert_eq!(labels.mux, Some(task.as_str()));
        assert_eq!(labels.sandbox, Some(name.as_str()));
        assert_eq!(read(&UNLIMITED, &mut stream)?, (INPUT, b"echo hi".to_vec()));
        bytes.clear();
        send_context(&mut bytes, "tools", Some("bad\\e"), false)?;
        let labels = read_context(&mut bytes.as_slice(), &mut storage)?;
        assert_eq!(labels.mux, None);
        assert!(!labels.ssh);
        for bad in [
            "",
            "bad! ok 0",
            "ok bad\\a 0",
            "ok bad\x07 1",
            "ok  2",
            "ok  1 extra",
        ] {
            bytes.clear();
            send(&mut bytes, CONTEXT, bad.as_bytes())?;
            assert!(read_context(&mut bytes.as_slice(), &mut storage).is_err());
        }
        bytes.clear();
        send(&mut bytes, INPUT, b"tools  1")?;
        assert!(read_context(&mut bytes.as_slice(), &mut storage).is_err());
        Ok(())
    }

    #[test]
    fn startup_reads_only_the_header() -> io::Result<()> {
        let mut stream = &[OUTPUT, 0, 0, 0, 0, EXIT, 1, 0, 0, 0, 42][..];
        startup(&mut stream)?;
        assert_eq!(read(&UNLIMITED, &mut stream)?, (EXIT, vec![42]));
        for kind in [OUTPUT, ERROR, EXIT] {
            let bytes = [kind, 1, 0, 0, 0, 42];
            let mut stream = bytes.as_slice();
            assert!(startup(&mut stream).is_err());
            assert_eq!(stream, &[42]);
        }
        assert!(startup(&mut &[ERROR, 0, 0, 0, 0][..]).is_err());
        assert_eq!(
            startup(&mut &[OUTPUT, 0, 0][..]).err().map(|e| e.kind()),
            Some(io::ErrorKind::UnexpectedEof)
        );
        Ok(())
    }

    #[test]
    fn borrowed_frame_fits_the_supplied_storage_or_refuses_before_payload() -> io::Result<()> {
        let mut from = &[EOF, 0, 0, 0, 0, OUTPUT, 2, 0, 0, 0, 11, 22][..];
        assert_eq!(read_into(&mut from, &mut [])?, (EOF, &[][..]));
        assert_eq!(
            read_into(&mut from, &mut [0]).err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidInput)
        );
        assert_eq!(from, &[11, 22]);
        Ok(())
    }

    #[test]
    fn refuses_large_and_truncated_frames() {
        let mut bytes = Vec::new();
        assert!(send(&mut bytes, INPUT, &vec![0; LIMIT + 1]).is_err());
        assert!(read(&UNLIMITED, &mut &[INPUT, 255, 255, 255, 255][..]).is_err());
        assert!(read(&UNLIMITED, &mut &[INPUT, 1, 0, 0, 0][..]).is_err());
        assert!(send(&mut bytes, OUTPUT, b"hello").is_ok());
        assert_eq!(
            read(&UNLIMITED, &mut bytes.as_slice()).ok(),
            Some((OUTPUT, b"hello".to_vec()))
        );
    }
}
