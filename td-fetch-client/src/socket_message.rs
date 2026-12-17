//! Local WebSocket message envelopes between the client and fetch service.
pub const MAX: usize = 1 << 20;
#[derive(Debug, PartialEq, Eq)]
pub enum SocketMessage<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
    Close { code: Option<u16>, reason: &'a str },
}

pub fn allowed(url: &str, origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("https://") else {
        return false;
    };
    !authority.is_empty()
        && url.len() <= 2048
        && !authority.contains(['@', '/', '?'])
        && !url
            .bytes()
            .any(|b| !b.is_ascii_graphic() || matches!(b, b'#' | b'\\'))
        && url
            .strip_prefix("wss://")
            .and_then(|s| s.strip_prefix(authority))
            .is_some_and(|path| path.starts_with('/'))
}

#[derive(Debug, Eq, PartialEq)]
pub struct Invalid;

pub struct Outgoing<'a> {
    pub kind: u8,
    pub length: [u8; 4],
    pub code: Option<[u8; 2]>,
    pub data: &'a [u8],
}

pub fn encode(message: SocketMessage<'_>) -> Result<Outgoing<'_>, Invalid> {
    let (kind, code, data) = match message {
        SocketMessage::Text(text) => (1, None, text.as_bytes()),
        SocketMessage::Bytes(bytes) => (2, None, bytes),
        SocketMessage::Close {
            code: None,
            reason: "",
        } => (8, None, &[][..]),
        SocketMessage::Close {
            code: Some(c @ (1000 | 3000..=4999)),
            reason,
        } if reason.len() <= 123 => (8, Some(c.to_be_bytes()), reason.as_bytes()),
        _ => return Err(Invalid),
    };
    if data.len() > MAX {
        return Err(Invalid);
    }
    let len = ((code.map_or(0, |bytes| bytes.len()) + data.len()) as u32).to_be_bytes();

    Ok(Outgoing {
        kind,
        length: len,
        code,
        data,
    })
}
pub fn length([kind, a, b, c, d]: [u8; 5]) -> Result<usize, Invalid> {
    let size = u32::from_be_bytes([a, b, c, d]) as usize;
    if !valid(kind, size) {
        return Err(Invalid);
    }
    Ok(size)
}
fn valid(kind: u8, size: usize) -> bool {
    matches!(kind, 1 | 2 | 8) && size <= MAX && (kind != 8 || size != 1 && size <= 125)
}
pub fn decode(kind: u8, body: &[u8]) -> Result<SocketMessage<'_>, Invalid> {
    if !valid(kind, body.len()) {
        return Err(Invalid);
    }
    let text = |b| core::str::from_utf8(b).map_err(|_| Invalid);
    match (kind, body) {
        (1, _) => Ok(SocketMessage::Text(text(body)?)),
        (2, _) => Ok(SocketMessage::Bytes(body)),
        (8, []) => Ok(SocketMessage::Close {
            code: None,
            reason: "",
        }),
        (8, [a, b, reason @ ..]) => {
            let code = u16::from_be_bytes([*a, *b]);
            if !matches!(code,1000..=1003|1007..=1014|3000..=4999) {
                return Err(Invalid);
            }
            Ok(SocketMessage::Close {
                code: Some(code),
                reason: text(reason)?,
            })
        }
        _ => Err(Invalid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used)]
    fn received_and_sent_close_codes_use_distinct_rules() {
        assert!(decode(8, &1001u16.to_be_bytes()).is_ok());
        assert!(encode(SocketMessage::Close {
            code: Some(1001),
            reason: ""
        })
        .is_err());
        assert_eq!(length([8, 0, 0, 0, 1]), Err(Invalid));
        assert_eq!(decode(1, b"\xff"), Err(Invalid));
        assert_eq!(decode(2, b"\xff"), Ok(SocketMessage::Bytes(b"\xff")));
        let frame = encode(SocketMessage::Close {
            code: Some(3000),
            reason: "€",
        })
        .unwrap();
        assert_eq!(frame.length, 5u32.to_be_bytes());
    }
}
