//! ArrayBuffer backing storage and views (§25).
use super::{object::Class, Fault, Heap, Termination};
use crate::value::ObjRef;
use td_alloc::BudgetVec;

pub(crate) const MAX_BUFFER: usize = 64 << 20;

pub(crate) struct Buffer {
    // None is detached, distinct from an attached zero-length buffer.
    pub(crate) bytes: Option<BudgetVec<u8>>,
    pub(crate) max: Option<usize>,
    pub(crate) immutable: bool,
}

impl Buffer {
    pub(crate) fn len(&self) -> usize {
        self.bytes.as_ref().map_or(0, |b| b.len())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct View {
    pub(crate) buffer: ObjRef,
    pub(crate) offset: usize,
    // None tracks the remaining length of a resizable buffer.
    pub(crate) bytes: Option<usize>,
}

impl View {
    pub(crate) fn length(self, buffer: &Buffer) -> Option<usize> {
        let remaining = buffer.bytes.as_ref()?.len().checked_sub(self.offset)?;
        let n = self.bytes.unwrap_or(remaining);
        (n <= remaining).then_some(n)
    }

    pub(super) fn valid(self, heap: &Heap) -> bool {
        let Ok(b) = heap.buffer(self.buffer) else {
            return false;
        };
        let max = b.max.unwrap_or(MAX_BUFFER);
        self.offset <= max
            && self
                .bytes
                .map_or(b.max.is_some(), |n| n <= max - self.offset)
            && (b.bytes.is_none() || b.max.is_some() || self.length(b).is_some())
    }
}

impl Heap {
    pub(crate) fn buffer(&self, o: ObjRef) -> Result<&Buffer, Termination> {
        match self.class(o)? {
            Class::ArrayBuffer(b) => Ok(b),
            _ => Err(Fault::Corrupt.into()),
        }
    }

    pub(crate) fn buffer_mut(&mut self, o: ObjRef) -> Result<&mut Buffer, Termination> {
        match self.class_mut(o)? {
            Class::ArrayBuffer(b) => Ok(b),
            _ => Err(Fault::Corrupt.into()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Element {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float16,
    Float32,
    Float64,
    BigInt64,
    BigUint64,
}

impl Element {
    pub(crate) fn is_big(self) -> bool {
        matches!(self, Self::BigInt64 | Self::BigUint64)
    }
    pub(crate) fn width(self) -> usize {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 1,
            Self::Int16 | Self::Uint16 | Self::Float16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::Float64 | Self::BigInt64 | Self::BigUint64 => 8,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Typed {
    pub(crate) view: View,
    pub(crate) element: Element,
}

impl Typed {
    pub(crate) fn length(self, heap: &Heap) -> Result<Option<usize>, Termination> {
        Ok(self
            .view
            .length(heap.buffer(self.view.buffer)?)
            .map(|bytes| bytes / self.element.width()))
    }

    pub(crate) fn position(self, index: usize) -> Result<usize, Termination> {
        let offset = index
            .checked_mul(self.element.width())
            .ok_or(Fault::Corrupt)?;
        self.view
            .offset
            .checked_add(offset)
            .ok_or(Fault::Corrupt.into())
    }
}
