//! A bounded SCGI/1 profile on a local socket. Each request pins main afresh.
use super::*;
use crate::scgi::{frame, Runtime};
use std::os::unix::net::UnixStream;

fn head<'a>(input: &mut impl Read, buf: &'a mut [u8]) -> io::Result<Request<'a>> {
    let mut fields = frame(input, buf)?.split('\0');
    let mut request = Request::default();
    let mut seen = 0u8;
    while let Some(name) = fields.next() {
        let value = fields.next().ok_or_else(invalid)?;
        let bit = match name {
            "CONTENT_LENGTH"
                if seen == 0
                    && !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_digit())
                    && value.parse::<usize>().is_ok_and(|n| n <= smart::LIMIT) =>
            {
                request.length = value;
                1
            }
            "SCGI" if value == "1" => 2,
            "REQUEST_METHOD" => {
                request.method = value;
                4
            }
            "PATH_INFO" => {
                request.info = value;
                8
            }
            "QUERY_STRING" => {
                request.query = value;
                16
            }
            "CONTENT_TYPE" => {
                request.content = value;
                32
            }
            "HTTP_CONTENT_ENCODING" => {
                request.encoding = value;
                64
            }
            "HTTP_GIT_PROTOCOL" => {
                request.protocol = value;
                128
            }
            _ => return Err(invalid()),
        };
        if seen & bit != 0 {
            return Err(invalid());
        }
        seen |= bit;
    }
    if seen & 31 != 31 {
        return Err(invalid());
    }
    Ok(request)
}

fn serve(path: &Path, mut stream: UnixStream) -> Result<(), Failure> {
    let mut buf = [0; 32768];
    let request = head(&mut stream, &mut buf)?;
    let admission = td_alloc::Alloc::UNLIMITED;
    // Consume the entire frame before an early reply can close the socket.
    let length = request.length.parse().map_err(|_| invalid())?;
    let body = if request.info == "/git-upload-pack" && request.method == "POST" {
        Some(smart::read_body(&admission, &stream, length, false)?)
    } else {
        let len = length as u64;
        if io::copy(&mut (&stream).take(len), &mut io::sink())? != len {
            return Err(invalid().into());
        }
        None
    };
    dispatch(&admission, path, request, body, &stream)
}

pub(crate) fn listen(path: &Path, run: &Path) -> Result<(), Failure> {
    let runtime = Runtime::lock(path, run)?;
    let listener = runtime.bind("public.sock")?;
    crate::scgi::serve(
        &listener,
        |stream| {
            let _ = serve(path, stream);
        },
        4,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_framed_unambiguous_requests() {
        let required =
            "CONTENT_LENGTH\x0000\0SCGI\x001\0REQUEST_METHOD\0GET\0PATH_INFO\0/\0QUERY_STRING\0\0";
        for (raw, valid) in [
            (required.to_string(), true),
            (format!("{required}SCGI\x001\0"), false),
            (format!("{required}SECRET\0value\0"), false),
            (required.replace("SCGI\x001", "SCGI\x002"), false),
            (required.replace("00", "16777217"), false),
            (required.trim_end_matches('\0').to_string(), false),
        ] {
            let input = format!("{}:{raw},", raw.len());
            assert_eq!(head(&mut input.as_bytes(), &mut [0; 256]).is_ok(), valid);
        }
        for remove in [
            "SCGI\x001\0",
            "REQUEST_METHOD\0GET\0",
            "PATH_INFO\0/\0",
            "QUERY_STRING\0\0",
        ] {
            let raw = required.replace(remove, "");
            let input = format!("{}:{raw},", raw.len());
            assert!(head(&mut input.as_bytes(), &mut [0; 256]).is_err());
        }
        for raw in [
            format!("SCGI\x001\0{required}"),
            format!("{required}CONTENT_TYPE\0"),
        ] {
            let input = format!("{}:{raw},", raw.len());
            assert!(head(&mut input.as_bytes(), &mut [0; 256]).is_err());
        }
        for n in [32768, 32769] {
            let raw = required.replace("/\0", &format!("{}\0", "/".repeat(1 + n - required.len())));
            let input = format!("{}:{raw},", raw.len());
            assert_eq!(
                head(&mut input.as_bytes(), &mut [0; 32768]).is_ok(),
                n == 32768
            );
        }
        assert!(head(&mut &b"1:\xff,"[..], &mut [0; 16]).is_err());
        for bad in ["0:,", "99999:", "0001:a,", "1:xx", "5:abc"] {
            assert!(head(&mut bad.as_bytes(), &mut [0; 256]).is_err());
        }
    }
}
