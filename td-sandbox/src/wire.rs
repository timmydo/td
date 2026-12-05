use std::io::{self, Read, Write};

pub const INPUT: u8 = 1;
pub const SIZE: u8 = 2;
pub const EOF: u8 = 3;
pub const OUTPUT: u8 = 4;
pub const ERROR: u8 = 5;
pub const EXIT: u8 = 6;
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
    if len > LIMIT || !(INPUT..=EXIT).contains(&kind) {
        return Err(io::Error::other("invalid relay frame"));
    }
    Ok((kind, len))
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
