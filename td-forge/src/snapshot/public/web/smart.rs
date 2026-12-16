//! Stateless v2 fetch from one published Git snapshot.
use super::*;
use td_git::v2::{self, Response};

pub(super) const LIMIT: usize = 16 << 20;

fn request(
    admission: &impl Reservations,
    req: &Request,
    input: Option<Vec<u8>>,
) -> Result<Vec<u8>, Failure> {
    let size = Some(req.length)
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=LIMIT).contains(n))
        .ok_or(Failure::Usage)?;
    let encoding = req.encoding;
    let gzip = encoding.eq_ignore_ascii_case("gzip");
    if !gzip && !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity") {
        return Err(Failure::Usage);
    }
    match input {
        Some(bytes) if bytes.len() == size => decode_body(admission, bytes, gzip),
        Some(_) => Err(Failure::Usage),
        None => read_body(admission, io::stdin().lock(), size, gzip),
    }
}

pub(super) fn read_body(
    admission: &impl Reservations,
    mut input: impl Read,
    size: usize,
    gzip: bool,
) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    let mut buf = [0; 16384];
    while bytes.len() < size {
        let n = buf.len().min(size - bytes.len());
        let chunk = buf.get_mut(..n).ok_or_else(invalid)?;
        match input.read_exact(chunk) {
            Ok(()) => td_alloc::extend_from_slice_in(admission, &mut bytes, chunk)
                .map_err(|_| Error::Allocation)?,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(Failure::Usage),
            Err(e) => return Err(e.into()),
        }
    }
    decode_body(admission, bytes, gzip)
}
fn decode_body(
    admission: &impl Reservations,
    bytes: Vec<u8>,
    gzip: bool,
) -> Result<Vec<u8>, Failure> {
    if !gzip {
        return Ok(bytes);
    }
    let mut decoded = Vec::new();
    td_inflate::decompress_gzip_checked(admission, &bytes, LIMIT, &mut decoded).map_err(
        |e| match e {
            td_inflate::GzipError::Deflate(td_inflate::RawError::Allocation) => {
                Failure::Pack(Error::Allocation)
            }
            _ => Failure::Usage,
        },
    )?;
    Ok(decoded)
}

fn sideband(mut pack: impl Read, mut size: usize, out: &mut impl Write) -> io::Result<()> {
    let mut buf = [0; 32768];
    while size > 0 {
        let n = size.min(buf.len());
        let dst = buf.get_mut(..n).ok_or_else(invalid)?;
        pack.read_exact(dst)?;
        write!(out, "{:04x}\x01", n + 5)?;
        out.write_all(dst)?;
        size -= n;
    }
    Ok(())
}

pub(super) fn run(
    admission: &impl Reservations,
    path: &Path,
    discovery: bool,
    req: Request,
    input: Option<Vec<u8>>,
    mut out: impl Write,
) -> Result<(), Failure> {
    let Request { method, query, .. } = req;
    let allowed = if discovery { "GET" } else { "POST" };
    if method != allowed {
        return method_error(out, allowed);
    }
    if discovery && query != "service=git-upload-pack" {
        return respond(out, "404 Not Found", b"Unknown service.");
    }
    if req.protocol != "version=2" {
        return respond(out, "400 Bad Request", b"Protocol v2 required.");
    }
    let body = if discovery {
        None
    } else {
        if !query.is_empty()
            || !req
                .content
                .eq_ignore_ascii_case("application/x-git-upload-pack-request")
        {
            return respond(out, "400 Bad Request", b"Invalid request.");
        }
        match request(admission, &req, input) {
            Ok(bytes) => Some(bytes),
            Err(Failure::Usage) => return respond(out, "400 Bad Request", b"Invalid request."),
            Err(_) => return respond(out, "500 Internal Server Error", b"Service unavailable."),
        }
    };
    let mut buf = [0; 512];
    let active = match pin(path, &mut buf) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return respond(out, "404 Not Found", b"Unpublished."),
        Err(_) => return respond(out, "500 Internal Server Error", b"Snapshot unavailable."),
    };
    let snapshot = active.data;
    let mut prefix = [0; 12];
    if snapshot.pack.read_exact_at(&mut prefix, 0).is_err()
        || !snapshot.tip.accepts_pack(&prefix, snapshot.size as u64)
    {
        return respond(out, "500 Internal Server Error", b"Snapshot unavailable.");
    }
    let headers = "Status: 200 OK\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Type: application/x-git-upload-pack-";
    let tip = snapshot.tip;
    let Some(body) = body else {
        write!(out, "{headers}advertisement\r\n\r\n")?;
        crate::packet(&mut out, &["# service=git-upload-pack"])?;
        out.write_all(b"0000")?;
        for line in ["version 2", "agent=td-forge", "ls-refs", "fetch"] {
            crate::packet(&mut out, &[line])?;
        }
        crate::packet(&mut out, &["object-format=", tip.format().name()])?;
        out.write_all(b"0000")?;
        return Ok(out.flush()?);
    };
    let Some(reply) = v2::request_with_bases(tip, &body, active.boundaries.bases()) else {
        return respond(out, "400 Bad Request", b"Invalid or stale fetch.");
    };
    drop(body);
    match reply {
        Response::Since { index, acknowledge } => {
            let Ok(data) = active.boundaries.pack(admission, &snapshot, index) else {
                return respond(out, "500 Internal Server Error", b"Snapshot unavailable.");
            };
            let base = active.boundaries.bases().get(index).ok_or_else(invalid)?;
            write!(out, "{headers}result\r\n\r\n")?;
            if acknowledge {
                let mut buf = [0; 64];
                let id = format_into(&mut buf, format_args!("{base}")).map_err(|_| invalid())?;
                crate::packet(&mut out, &["acknowledgments"])?;
                crate::packet(&mut out, &["ACK ", id])?;
                crate::packet(&mut out, &["ready"])?;
                out.write_all(b"0001")?;
            }
            crate::packet(&mut out, &["packfile"])?;
            sideband(data.as_slice(), data.len(), &mut out)?;
        }
        Response::Refs {
            head,
            branch,
            symrefs,
        } => {
            write!(out, "{headers}result\r\n\r\n")?;
            if head {
                if symrefs {
                    crate::packet(
                        &mut out,
                        &[tip.id(), " HEAD symref-target:", tip.reference()],
                    )?;
                } else {
                    crate::packet(&mut out, &[tip.id(), " HEAD"])?;
                }
            }
            if branch {
                crate::packet(&mut out, &[tip.id(), " ", tip.reference()])?;
            }
        }
        Response::Nak => {
            write!(out, "{headers}result\r\n\r\n")?;
            crate::packet(&mut out, &["acknowledgments"])?;
            crate::packet(&mut out, &["NAK"])?;
        }
        Response::Pack => {
            write!(out, "{headers}result\r\n\r\n")?;
            crate::packet(&mut out, &["packfile"])?;
            sideband(snapshot.pack, snapshot.size, &mut out)?;
        }
    }
    out.write_all(b"0000")?;
    Ok(out.flush()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn body_reservations_and_short_reads() {
        let gz: &[u8] = &[
            31, 139, 8, 0, 0, 0, 0, 0, 0, 255, 1, 6, 0, 249, 255, 104, 101, 108, 108, 111, 10, 32,
            48, 58, 54, 6, 0, 0, 0,
        ];
        for (gzip, n) in [(false, 1), (true, 3)] {
            for attempts in 0..n {
                assert!(matches!(
                    read_body(&Alloc::new(attempts), gz, gz.len(), gzip),
                    Err(Failure::Pack(Error::Allocation))
                ));
            }
            let want = if gzip { b"hello\n".as_slice() } else { gz };
            assert!(read_body(&Alloc::new(n), gz, gz.len(), gzip).is_ok_and(|b| b == want));
        }
        assert!(matches!(
            read_body(&Alloc::new(0), gz, LIMIT, false),
            Err(Failure::Usage)
        ));
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        assert!(matches!(
            read_body(&Alloc::new(0), Broken, LIMIT, false),
            Err(Failure::Io(_))
        ));
    }
}
