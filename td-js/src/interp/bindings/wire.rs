//! Synchronous value transfer (td-js/BINDING.md). Nothing in a
//! request is a handle, a borrowed heap reference or proof of authority.

use super::{Backing, Binding, BindingError, Fault, Host, Local, Reply, StrView, Termination};
use td_alloc::{Budget, BudgetVec};

/// Maximum encoded length of either message, including its header.
pub const BINDING_BYTES: usize = 16 << 20;
// Reply prefix, work, tag and byte count.
pub(super) const PAYLOAD: usize = BINDING_BYTES - 11;
const ARGUMENTS: usize = 64;
const BAD: Termination = Termination::Fault(Fault::Corrupt);
const LIMIT: Termination = Termination::Fault(Fault::Bound);
const REQUEST: &[u8] = b"B\x01";
const REPLY: &[u8] = b"R\x01";

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn new(input: &'a [u8], prefix: &[u8]) -> Result<Self, Termination> {
        if input.len() > BINDING_BYTES {
            return Err(BAD);
        }
        Ok(Self(input.strip_prefix(prefix).ok_or(BAD)?))
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], Termination> {
        let (part, rest) = self.0.split_at_checked(n).ok_or(BAD)?;
        self.0 = rest;
        Ok(part)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], Termination> {
        self.take(N)?.try_into().map_err(|_| BAD)
    }
    fn byte(&mut self) -> Result<u8, Termination> {
        let [tag] = self.array()?;
        Ok(tag)
    }
    fn word(&mut self) -> Result<u32, Termination> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn blob(&mut self) -> Result<&'a [u8], Termination> {
        let n = self.word()?;
        self.take(n as usize)
    }
    fn field<T>(
        &mut self,
        decode: impl FnOnce(&'a [u8]) -> Result<T, Termination>,
    ) -> Result<Field<'a, T>, Termination> {
        Ok(match self.byte()? {
            0 => Field::Other(None),
            1 => Field::Number(f64::from_le_bytes(self.array()?)),
            2 => Field::Latin1(self.blob()?),
            3 => {
                let bytes = self.blob()?;
                if !bytes.len().is_multiple_of(2) {
                    return Err(BAD);
                }
                Field::Utf16(decode(bytes)?)
            }
            4 => Field::Other(Some("record")),
            5 => Field::Other(Some("array")),
            6 => Field::Other(Some("date")),
            7 => Field::Other(Some("map")),
            8 => Field::Other(Some("set")),
            9 => Field::Source(None, Some(self.blob()?)),
            10 => Field::Source(Some("buffer"), Some(self.blob()?)),
            11 => Field::Source(Some("view"), Some(self.blob()?)),
            12 => Field::Source(Some("typed"), Some(self.blob()?)),
            13 => Field::Source(None, None),
            14 => Field::Source(Some("view"), None),
            15 => Field::Source(Some("typed"), None),
            _ => return Err(BAD),
        })
    }
    fn last_blob(&mut self) -> Result<&'a [u8], Termination> {
        let bytes = self.blob()?;
        if !self.0.is_empty() {
            return Err(BAD);
        }
        Ok(bytes)
    }
    fn done(self) -> Result<(), Termination> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(BAD)
        }
    }
}

fn decode_units(bytes: &[u8], out: &mut BudgetVec<u16>) -> Result<(), Termination> {
    let (pairs, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(BAD);
    }
    out.try_reserve_exact(pairs.len())?;
    for &pair in pairs {
        out.push_within_capacity(u16::from_le_bytes(pair))
            .map_err(|_| BAD)?;
    }
    Ok(())
}

struct Writer<'a>(&'a mut BudgetVec<u8>);

impl Writer<'_> {
    fn reserve(&mut self, n: usize) -> Result<(), Termination> {
        if n > BINDING_BYTES.saturating_sub(self.0.len()) {
            return Err(LIMIT);
        }
        self.0.try_reserve_exact(n)?;
        Ok(())
    }
    fn append(&mut self, bytes: &[u8]) -> Result<(), Termination> {
        self.reserve(bytes.len())?;
        self.0.try_extend_from_slice(bytes)?;
        Ok(())
    }
    fn length(&mut self, len: usize) -> Result<(), Termination> {
        self.append(&u32::try_from(len).map_err(|_| LIMIT)?.to_le_bytes())
    }
    fn units(&mut self, units: &[u16]) -> Result<(), Termination> {
        self.reserve(units.len().checked_mul(2).ok_or(LIMIT)?)?;
        for &u in units {
            self.0.try_extend_from_slice(&u.to_le_bytes())?;
        }
        Ok(())
    }
    fn blob(&mut self, tag: u8, bytes: &[u8]) -> Result<(), Termination> {
        self.append(&[tag])?;
        self.length(bytes.len())?;
        self.append(bytes)
    }
}

enum Field<'a, T = BudgetVec<u16>> {
    Other(Option<&'static str>),
    Number(f64),
    Latin1(&'a [u8]),
    Utf16(T),
    // None for the bytes preserves a resizable source's TypeError.
    Source(Option<&'static str>, Option<&'a [u8]>),
}

pub(super) struct Request<'a>(BudgetVec<Field<'a>>);
impl<'a> Request<'a> {
    fn parse(input: &'a [u8], budget: &Budget) -> Result<Self, Termination> {
        let mut reader = Reader::new(input, REQUEST)?;
        let count = usize::from(reader.byte()?);
        if count > ARGUMENTS {
            return Err(BAD);
        }
        let mut check = Reader(reader.0);
        for _ in 0..count {
            check.field(|_| Ok(()))?;
        }
        check.done()?;
        let mut args = BudgetVec::with_capacity(budget, count)?;
        for _ in 0..count {
            let field = reader.field(|bytes| {
                let mut units = BudgetVec::new(budget)?;
                decode_units(bytes, &mut units)?;
                Ok(units)
            })?;
            args.push_within_capacity(field).map_err(|_| BAD)?;
        }
        reader.done()?;
        Ok(Self(args))
    }
    pub(super) fn budget(&self) -> &Budget {
        self.0.budget()
    }
    pub(super) fn number(&self, index: u32) -> Option<f64> {
        match self.0.get(index as usize)? {
            Field::Number(n) => Some(*n),
            _ => None,
        }
    }
    pub(super) fn text(&self, index: u32, work: &mut u32) -> Result<StrView<'_>, BindingError> {
        let view = match self.0.get(index as usize) {
            Some(Field::Latin1(b)) => StrView::Latin1(b),
            Some(Field::Utf16(u)) => StrView::Utf16(u),
            _ => return Err(BindingError::Type("Expected a string")),
        };
        *work = work.saturating_add(view.len() as u32);
        Ok(view)
    }
    pub(super) fn data_kind(&self, index: u32) -> Option<&'static str> {
        match self.0.get(index as usize)? {
            Field::Other(kind) | Field::Source(kind, _) => *kind,
            _ => None,
        }
    }
    pub(super) fn buffer_source(&self, index: u32) -> Result<Option<&[u8]>, BindingError> {
        match self.0.get(index as usize) {
            Some(Field::Source(_, None)) => {
                Err(BindingError::Type("Expected a fixed length buffer"))
            }
            Some(Field::Source(_, bytes)) => Ok(*bytes),
            _ => Ok(None),
        }
    }
}

impl Local<'_> {
    // Bound the aggregate before flattening any ropes. Reserve once
    // even when a large field precedes many small ones.
    fn field_size(&self, index: u32) -> Result<usize, BindingError> {
        let value = self.value(index)?;
        Ok(if value.as_number().is_some() {
            9
        } else if let Some(s) = value.string() {
            let string = self.heap.str_ref(s)?;
            5 + string.len() * if string.latin1() { 1 } else { 2 }
        } else {
            match self.buffer_source(index) {
                Ok(Some(bytes)) => 5 + bytes.len(),
                Ok(None) | Err(BindingError::Type(_)) => 1,
                Err(e) => return Err(e),
            }
        })
    }

    fn write_field(&mut self, index: u32, out: &mut Writer<'_>) -> Result<(), BindingError> {
        let value = self.value(index)?;
        if let Some(number) = value.as_number() {
            out.append(&[1])?;
            out.append(&number.to_le_bytes())?;
        } else if let Some(s) = value.string() {
            self.heap.flatten(s)?;
            match self.heap.string(s)? {
                StrView::Latin1(bytes) => out.blob(2, bytes)?,
                StrView::Utf16(units) => {
                    out.append(&[3])?;
                    out.length(units.len() * 2)?;
                    out.units(units)?;
                }
            }
        } else {
            let kind = self.data_kind(index)?;
            match self.buffer_source(index) {
                Ok(None) => out.append(&[match kind {
                    None => 0,
                    Some("record") => 4,
                    Some("array") => 5,
                    Some("date") => 6,
                    Some("map") => 7,
                    Some("set") => 8,
                    _ => return Err(BAD.into()),
                }])?,
                Ok(Some(bytes)) => out.blob(
                    match kind {
                        None => 9,
                        Some("buffer") => 10,
                        Some("view") => 11,
                        Some("typed") => 12,
                        _ => return Err(BAD.into()),
                    },
                    bytes,
                )?,
                Err(BindingError::Type(_)) => out.append(&[match kind {
                    None => 13,
                    Some("view") => 14,
                    Some("typed") => 15,
                    _ => return Err(BAD.into()),
                }])?,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

const TERMINATIONS: &[Termination] = &[
    Termination::OutOfMemory,
    Termination::Cancelled,
    Termination::Deadline,
    Termination::Fault(Fault::StaleHandle),
    Termination::Fault(Fault::ForeignHandle),
    Termination::Fault(Fault::NotAtom),
    Termination::Fault(Fault::ScopeOrder),
    Termination::Fault(Fault::Bound),
    Termination::Fault(Fault::CounterOverflow),
    Termination::Fault(Fault::Bytecode),
    Termination::Fault(Fault::Corrupt),
];

fn termination_code(reason: Termination) -> u8 {
    match reason {
        Termination::OutOfMemory => 0,
        Termination::Cancelled => 1,
        Termination::Deadline => 2,
        Termination::Fault(Fault::StaleHandle) => 3,
        Termination::Fault(Fault::ForeignHandle) => 4,
        Termination::Fault(Fault::NotAtom) => 5,
        Termination::Fault(Fault::ScopeOrder) => 6,
        Termination::Fault(Fault::Bound) => 7,
        Termination::Fault(Fault::CounterOverflow) => 8,
        Termination::Fault(Fault::Bytecode) => 9,
        Termination::Fault(Fault::Corrupt) => 10,
    }
}

/// Validate the complete request, call this host once and encode the
/// result. The embedding selects the host and enforces call authority.
pub fn serve_binding(
    host: &mut dyn Host,
    budget: &Budget,
    request: &[u8],
    reply: &mut BudgetVec<u8>,
) -> Result<(), Termination> {
    reply.clear();
    if host.cancelled() {
        return Err(Termination::Cancelled);
    }
    let mut call = Binding {
        backing: Backing::Remote(Request::parse(request, budget)?),
        work: 0,
    };
    if host.cancelled() {
        return Err(Termination::Cancelled);
    }
    let result = host.binding(&mut call);
    let work = call.work;
    drop(call);
    let payload = match &result {
        Ok(Reply::Number(_)) => 8,
        Ok(Reply::Text(s)) => 4usize.saturating_add(s.len()),
        Ok(Reply::Utf16(units)) => 4usize.saturating_add(units.len().saturating_mul(2)),
        Ok(Reply::ArrayBuffer(bytes)) => {
            if !bytes.budget().ptr_eq(budget) || bytes.capacity() > crate::heap::binary::MAX_BUFFER
            {
                return Err(LIMIT);
            }
            4usize.saturating_add(bytes.len())
        }
        Err(BindingError::Terminate(_)) => 1,
        _ => 0,
    };
    let mut out = Writer(reply);
    out.reserve(payload.saturating_add(REPLY.len() + 5))?;
    out.append(REPLY)?;
    out.append(&work.to_le_bytes())?;
    match result {
        Ok(Reply::Undefined) => out.append(&[0]),
        Ok(Reply::Null) => out.append(&[1]),
        Ok(Reply::Bool(false)) => out.append(&[2]),
        Ok(Reply::Bool(true)) => out.append(&[3]),
        Ok(Reply::Number(n)) => {
            out.append(&[4])?;
            out.append(&n.to_le_bytes())
        }
        Ok(Reply::Text(text)) => out.blob(5, text.as_bytes()),
        Ok(Reply::Utf16(units)) => {
            out.append(&[6])?;
            out.length(units.len().checked_mul(2).ok_or(LIMIT)?)?;
            out.units(units)
        }
        Ok(Reply::ArrayBuffer(bytes)) => out.blob(7, &bytes),
        Err(BindingError::Type(_)) => out.append(&[8]),
        Err(BindingError::Range(_)) => out.append(&[9]),
        Err(BindingError::Terminate(t)) => out.append(&[10, termination_code(t)]),
    }
}

impl Binding<'_> {
    /// Replace the caller's buffer with the native arguments. Invoke
    /// local-only operations before selecting this path.
    pub fn encode_request(&mut self, bytes: &mut BudgetVec<u8>) -> Result<(), BindingError> {
        bytes.clear();
        let Backing::Local(call) = &mut self.backing else {
            return Err(BAD.into());
        };
        let limit = BindingError::Range("Binding request too large");
        if call.args.argc as usize > ARGUMENTS {
            return Err(limit);
        }
        let mut size = REQUEST.len() + 1;
        for index in 0..call.args.argc {
            size = size.saturating_add(call.field_size(index)?);
            if size > BINDING_BYTES {
                return Err(limit);
            }
        }
        let mut out = Writer(bytes);
        out.reserve(size)?;
        out.append(REQUEST)?;
        out.append(&[call.args.argc as u8])?;
        for index in 0..call.args.argc {
            if let Err(error) = call.write_field(index, &mut out) {
                bytes.clear();
                return Err(error);
            }
        }
        self.charge(bytes.len() as u32);
        Ok(())
    }

    /// Decode one reply, charging the host's reported work and the
    /// transfer. Text may borrow the frame or the supplied UTF-16 scratch.
    pub fn decode_reply<'r>(
        &mut self,
        bytes: &'r [u8],
        utf16: &'r mut BudgetVec<u16>,
    ) -> Result<Reply<'r>, BindingError> {
        if !matches!(self.backing, Backing::Local(_)) {
            return Err(BAD.into());
        }
        utf16.clear();
        let mut input = Reader::new(bytes, REPLY)?;
        let work = input.word()?;
        let result = match input.byte()? {
            0 => Ok(Reply::Undefined),
            1 => Ok(Reply::Null),
            2 => Ok(Reply::Bool(false)),
            3 => Ok(Reply::Bool(true)),
            4 => Ok(Reply::Number(f64::from_le_bytes(input.array()?))),
            5 => Ok(Reply::Text(
                core::str::from_utf8(input.last_blob()?).map_err(|_| BAD)?,
            )),
            6 => {
                decode_units(input.last_blob()?, utf16)?;
                Ok(Reply::Utf16(utf16))
            }
            7 => {
                let bytes = input.last_blob()?;
                let mut data = self.byte_storage(bytes.len())?;
                data.try_extend_from_slice(bytes)
                    .map_err(Termination::from)?;
                Ok(Reply::ArrayBuffer(data))
            }
            8 => Err(BindingError::Type("Host binding type error")),
            9 => Err(BindingError::Range("Host binding range error")),
            10 => Err(BindingError::Terminate(
                *TERMINATIONS.get(usize::from(input.byte()?)).ok_or(BAD)?,
            )),
            _ => return Err(BAD.into()),
        };
        input.done()?;
        self.charge(work.saturating_add(bytes.len() as u32));
        result
    }
}

#[cfg(test)]
#[test]
fn termination_codes_follow_the_wire_order() {
    for (index, &reason) in TERMINATIONS.iter().enumerate() {
        assert_eq!(usize::from(termination_code(reason)), index);
    }
}
