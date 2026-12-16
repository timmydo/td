//! Internal slots of the iterator adapters and lazy transforms (§27.1).
use crate::value::{ObjRef, Value};

#[derive(Clone, Copy)]
pub(crate) struct Record {
    pub iterator: ObjRef,
    pub next: Value,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Start,
    Executing,
    Suspended,
}

#[derive(Clone, Copy)]
pub(crate) enum Transform {
    Drop,
    Take,
    Map(Value),
    Filter(Value),
    FlatMap(Value),
}

#[derive(Clone, Copy)]
pub(crate) struct Helper {
    pub source: Record,
    pub transform: Transform,
    pub state: State,
    /// Callback index, or remaining count for take and drop.
    pub count: u64,
    pub inner: Option<Record>,
}

impl Helper {
    pub(crate) fn edges(self) -> [Value; 5] {
        let u = Value::UNDEFINED;
        let f = match self.transform {
            Transform::Map(f) | Transform::Filter(f) | Transform::FlatMap(f) => f,
            _ => u,
        };
        let (inner, next) = self.inner.map_or((u, u), |r| (r.iterator.into(), r.next));
        [
            self.source.iterator.into(),
            self.source.next,
            f,
            inner,
            next,
        ]
    }
}
