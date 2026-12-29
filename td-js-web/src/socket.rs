//! Same-origin WebSocket outbox. The embedding owns the transport.
use super::dom::{bounded_string, check};
use core::sync::atomic::{AtomicBool, Ordering};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec, Buffer};
use td_js::{Argument, Binding, BindingError, Host, Reply, Termination};
use td_url::{Url, MAX_URL};

/// Maximum live WebSocket channels per granted page.
pub const MAX_SOCKETS: usize = 4;
const MESSAGES: usize = 32;
const BYTES: usize = 1 << 20;
const FULL: BindingError = BindingError::Range("Socket limit exceeded");
const BAD: BindingError = BindingError::Type("Invalid socket operation");

pub struct SocketTicket(BudgetShared<AtomicBool>);
impl SocketTicket {
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub struct SocketRequest {
    pub ticket: SocketTicket,
    pub url: BudgetString,
}

pub enum SocketWrite {
    Text(BudgetString),
    Bytes(Buffer<u8>),
    Close {
        code: Option<u16>,
        reason: BudgetString,
    },
}

impl SocketWrite {
    fn bytes(&self) -> usize {
        match self {
            Self::Text(t) => t.len(),
            Self::Bytes(b) => b.len(),
            Self::Close { .. } => 0,
        }
    }
}

pub enum SocketEvent<'a> {
    Open,
    Text(&'a str),
    Bytes(&'a [u8]),
    Closed { code: u16, reason: &'a str },
    Failed,
}

struct Channel {
    id: u32,
    identity: BudgetShared<AtomicBool>,
    request: Option<SocketRequest>,
    writes: BudgetVec<SocketWrite>,
    queued: usize,
    open: bool,
    closing: bool,
}
impl Drop for Channel {
    fn drop(&mut self) {
        self.identity.store(true, Ordering::Release);
    }
}
pub(super) struct Queue {
    origin: BudgetString,
    slots: BudgetVec<Channel>,
}

impl Queue {
    pub fn new(b: &Budget, url: &str) -> Result<Option<Self>, Termination> {
        let Some(doc) = crate::address::optional(crate::address::parse(b, url))? else {
            return Ok(None);
        };
        if !doc.origin().starts_with("https://") {
            return Ok(None);
        }
        Ok(Some(Self {
            origin: BudgetString::copy(b, doc.origin())?,
            slots: td_alloc::BudgetVec::with_capacity(b, MAX_SOCKETS)?,
        }))
    }
    pub fn take(&mut self) -> Option<SocketRequest> {
        self.slots.iter_mut().find_map(|s| s.request.take())
    }
    fn find(&self, t: &SocketTicket) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.request.is_none() && BudgetShared::ptr_eq(&t.0, &s.identity))
    }
    pub fn write(&mut self, t: &SocketTicket) -> Option<SocketWrite> {
        let i = self.find(t)?;
        let channel = self.slots.get_mut(i)?;
        let write = channel.writes.remove(0)?;
        channel.queued = channel.queued.saturating_sub(write.bytes());
        Some(write)
    }
    pub fn event<'a>(
        &mut self,
        t: &SocketTicket,
        event: SocketEvent<'a>,
    ) -> Option<[Argument<'a>; 5]> {
        use Argument::{Bytes, Number, Text};
        let i = self.find(t)?;
        let s = self.slots.get_mut(i)?;
        let id = s.id;
        let (kind, payload, code) = match event {
            SocketEvent::Open if !s.open && !s.closing => {
                s.open = true;
                (0, Text(""), 0)
            }
            SocketEvent::Open => return None,
            SocketEvent::Text(_) | SocketEvent::Bytes(_) if !s.open || s.closing => return None,
            SocketEvent::Text(text) if text.len() <= BYTES => (1, Text(text), 0),
            SocketEvent::Bytes(data) if data.len() <= BYTES => (2, Bytes(data), 0),
            SocketEvent::Closed { code, reason }
                if s.open
                    && reason.len() <= 123
                    && (matches!(code,1000..=1003|1007..=1014|3000..=4999)
                        || code == 1005 && reason.is_empty()) =>
            {
                (3, Text(reason), code)
            }
            _ => (4, Text(""), 1006),
        };
        if kind >= 3 {
            self.slots.remove(i)?;
        }
        Some([
            Text("socket"),
            Number(f64::from(id)),
            Number(f64::from(kind)),
            payload,
            Number(f64::from(code)),
        ])
    }

    fn connect(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let b = self.slots.budget();
        let mut text = BudgetString::new(b).map_err(Termination::from)?;
        if !bounded_string(host, &mut text, call.text(2)?, MAX_URL)?
            || !super::url::document_address(&text)
        {
            return Ok(Reply::Null);
        }
        let Ok(parsed) = Url::parse(&text) else {
            return Ok(Reply::Null);
        };
        if parsed.origin() != self.origin.as_str() {
            return Ok(Reply::Null);
        }
        let mut url = BudgetString::copy(b, "wss:").map_err(Termination::from)?;
        url.try_push_str(text.strip_prefix("https:").ok_or(BAD)?)
            .map_err(Termination::from)?;
        let id = (1..=MAX_SOCKETS as u32)
            .find(|i| !self.slots.iter().any(|s| s.id == *i))
            .ok_or(FULL)?;
        let identity = BudgetShared::new(b, AtomicBool::new(false)).map_err(Termination::from)?;
        let ticket = SocketTicket(identity.try_clone().map_err(Termination::from)?);
        // Even at capacity a close can follow the last data message.
        let writes =
            td_alloc::BudgetVec::with_capacity(b, MESSAGES + 1).map_err(Termination::from)?;
        self.slots
            .push_within_capacity(Channel {
                id,
                identity,
                request: Some(SocketRequest { ticket, url }),
                writes,
                queued: 0,
                open: false,
                closing: false,
            })
            .map_err(|_| FULL)?;
        Ok(Reply::Number(f64::from(id)))
    }
    pub fn call(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        check(host)?;
        let op = call.number(1)? as u32;
        if op == 0 {
            return self.connect(host, call);
        }
        if op == 5 {
            let units = call.text(2)?.units();
            let bytes: usize = char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())
                .sum();
            return Ok(Reply::Bool(bytes <= 123));
        }
        let id = call.number(2)? as u32;
        let s = self.slots.iter_mut().find(|s| s.id == id).ok_or(BAD)?;
        if op == 1 {
            return Ok(Reply::Number(s.queued as f64));
        }
        if s.closing {
            return Err(BAD);
        }
        let b = s.writes.budget();
        let write = if op == 2 {
            let number = call.number(3)? as u16;
            let code = match number {
                0 => None,
                1000 | 3000..=4999 => Some(number),
                _ => return Err(BAD),
            };
            let mut reason = BudgetString::new(b).map_err(Termination::from)?;
            if !bounded_string(host, &mut reason, call.text(4)?, 123)? {
                return Err(FULL);
            }
            if code.is_none() && !reason.is_empty() {
                return Err(BAD);
            }
            SocketWrite::Close { code, reason }
        } else {
            if !s.open {
                return Err(BAD);
            }
            if s.writes.len() >= MESSAGES {
                return Err(FULL);
            }
            let left = BYTES.saturating_sub(s.queued);
            match op {
                3 => {
                    let mut text = BudgetString::new(b).map_err(Termination::from)?;
                    if !bounded_string(host, &mut text, call.text(3)?, left)? {
                        return Err(FULL);
                    }
                    SocketWrite::Text(text)
                }
                4 => {
                    let bytes = call.buffer_source(3)?.ok_or(BAD)?;
                    if bytes.len() > left {
                        return Err(FULL);
                    }
                    let mut copy = td_alloc::BudgetVec::with_capacity(b, bytes.len())
                        .map_err(Termination::from)?;
                    for part in bytes.chunks(4096) {
                        check(host)?;
                        copy.try_extend_from_slice(part)
                            .map_err(Termination::from)?;
                    }
                    SocketWrite::Bytes(copy.freeze())
                }
                _ => return Err(BAD),
            }
        };
        let n = write.bytes();
        call.charge(n as u32);
        s.writes.push_within_capacity(write).map_err(|_| FULL)?;
        s.queued += n;
        s.closing = op == 2;
        Ok(Reply::Undefined)
    }
}
