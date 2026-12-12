//! One stateful, read-only upload-pack session over a trusted publication.
#![forbid(unsafe_code)]

use std::env;
use std::fs::File;
use std::io::{self, Read, Write};
use std::process::ExitCode;
use td_git::{request_length, Fetch, Reply, Tip, MAX_PAYLOAD};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn header<'a>(source: &mut impl Read, buf: &'a mut [u8]) -> io::Result<Tip<'a>> {
    let mut newline = false;
    for (i, byte) in buf.iter_mut().enumerate() {
        source.read_exact(std::slice::from_mut(byte))?;
        if newline && *byte == b'\n' {
            return Tip::from_bundle(buf.get(..=i).ok_or_else(invalid)?).ok_or_else(invalid);
        }
        newline = *byte == b'\n';
    }
    Err(invalid())
}

fn packet(out: &mut impl Write, fields: &[&str]) -> io::Result<()> {
    let len = fields.iter().map(|s| s.len()).sum::<usize>() + 5;
    write!(out, "{len:04x}")?;
    for field in fields {
        out.write_all(field.as_bytes())?;
    }
    out.write_all(b"\n")
}

fn serve(
    mut source: impl Read,
    size: u64,
    mut input: impl Read,
    mut out: impl Write,
) -> io::Result<()> {
    let mut buf = [0; 512];
    let mut limited = source.by_ref().take(size);
    let tip = header(&mut limited, &mut buf)?;
    let mut prefix = [0; 12];
    let pack_size = limited.limit();
    limited.read_exact(&mut prefix)?;
    if !tip.accepts_pack(&prefix, pack_size) {
        return Err(invalid());
    }
    packet(
        &mut out,
        &[
            tip.id(),
            " HEAD\0ofs-delta symref=HEAD:",
            tip.reference(),
            " object-format=",
            tip.format().name(),
        ],
    )?;
    packet(&mut out, &[tip.id(), " ", tip.reference()])?;
    out.write_all(b"0000")?;
    out.flush()?;

    let mut fetch = Fetch::new(tip);
    let mut body = [0; MAX_PAYLOAD];
    loop {
        let mut len = [0; 4];
        input.read_exact(&mut len)?;
        let n = request_length(&len).ok_or_else(invalid)?;
        let payload = body.get_mut(..n).ok_or_else(invalid)?;
        input.read_exact(payload)?;
        match fetch.receive(payload).ok_or_else(invalid)? {
            Reply::Finish => return Ok(()),
            Reply::ReadMore => continue,
            Reply::Nak => {
                out.write_all(b"0008NAK\n")?;
                out.flush()?;
            }
            Reply::SendPack => {
                out.write_all(b"0008NAK\n")?;
                out.write_all(&prefix)?;
                io::copy(&mut limited, &mut out)?;
                if limited.limit() != 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return out.flush();
            }
        }
    }
}

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let (Some(command), Some(path), None) = (args.next(), args.next(), args.next()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if command != "upload-pack" {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid());
    }
    serve(file, meta.len(), io::stdin().lock(), io::stdout().lock())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "td-forge upload-pack FILE: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::BufWriter;

    const HEADER: &[u8] =
        b"# v2 git bundle\n0123456789012345678901234567890123456789 refs/heads/main\n\n";
    const PACK: &[u8] = b"PACK\0\0\0\x02\0\0\0\x01opaque pack data plus trailer";
    const WANT: &[u8] = b"003cwant 0123456789012345678901234567890123456789 ofs-delta\n0000";

    #[test]
    fn discovery_and_negotiation() {
        let data = [HEADER, PACK].concat();
        let mut out = Vec::new();
        serve(data.as_slice(), data.len() as u64, &b"0000"[..], &mut out).unwrap();
        assert!(out.ends_with(b"refs/heads/main\n0000"));
        let discovery = out.len();
        out.clear();
        let request = [
            WANT,
            b"0032have 1111111111111111111111111111111111111111\n00000009done\n",
        ]
        .concat();
        serve(
            data.as_slice(),
            data.len() as u64,
            request.as_slice(),
            &mut out,
        )
        .unwrap();
        assert_eq!(
            out.get(discovery..).unwrap(),
            [b"0008NAK\n0008NAK\n".as_slice(), PACK].concat()
        );
    }

    #[test]
    fn rejects_bad_pack_framing_before_advertisement() {
        for pack in [
            b"oops\0\0\0\x02\0\0\0\x01",
            b"PACK\0\0\0\x04\0\0\0\x01",
            b"PACK\0\0\0\x02\0\0\0\0",
        ] {
            let data = [HEADER, pack, PACK].concat();
            let mut out = Vec::new();
            assert!(serve(data.as_slice(), data.len() as u64, io::empty(), &mut out).is_err());
            assert!(out.is_empty());
        }
        assert!(serve(io::repeat(b'x'), 1000, io::empty(), io::sink()).is_err());
    }

    #[test]
    fn detects_incomplete_request_or_snapshot() {
        let data = [HEADER, PACK].concat();
        for request in [b"000".as_slice(), b"0007ab", b"0001", b"ffff", WANT] {
            let mut out = Vec::new();
            assert!(serve(data.as_slice(), data.len() as u64, request, &mut out).is_err());
            assert!(out.ends_with(b"0000"));
        }
        let request = [WANT, b"0009done\n"].concat();
        let err = serve(
            data.as_slice(),
            data.len() as u64 + 1,
            request.as_slice(),
            io::sink(),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn lost_reply_stops_before_next_packet() {
        let data = [HEADER, PACK].concat();
        let request = [WANT, b"00000009done\n"].concat();
        let mut input = request.as_slice();
        let mut advertisement = Vec::new();
        serve(
            data.as_slice(),
            data.len() as u64,
            b"0000".as_slice(),
            &mut advertisement,
        )
        .unwrap();
        let mut space = vec![0; advertisement.len()];
        let err = serve(
            data.as_slice(),
            data.len() as u64,
            &mut input,
            BufWriter::new(space.as_mut_slice()),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert_eq!(input, b"0009done\n");
    }
}
