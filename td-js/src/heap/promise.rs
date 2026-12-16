//! Promise internal slots (§27.2). Jobs link into one list at a time:
//! on a pending promise, then on the engine's FIFO. Each job reads the
//! value from its source promise, so settlement can splice in a whole list.
use crate::interp::Native;
use crate::value::{ObjRef, Value};

#[derive(Clone, Copy)]
pub(crate) enum ArrayStep {
    Next,
    Item,
    Mapped,
}

#[derive(Clone, Copy)]
pub(crate) enum Reaction {
    RejectAfterClose {
        target: ObjRef,
        reason: Value,
    },
    ArrayFromAsync {
        target: ObjRef,
        state: ObjRef,
        step: ArrayStep,
    },
    Await(ObjRef),
    Module(ObjRef),
    Imported {
        target: ObjRef,
        namespace: ObjRef,
    },
    AsyncFromSync {
        target: ObjRef,
        done: bool,
        close: Option<ObjRef>,
    },
    AsyncReturn(ObjRef),
    Thenable {
        receiver: Value,
        then: Value,
    },
    Then {
        intrinsic: bool,
        yes: Value,
        no: Value,
        resolve: Value,
        reject: Value,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum Capture {
    // Both resolving functions consult the resolve function's slot.
    Resolve {
        target: Option<ObjRef>,
        // Only the intrinsic then receives this pair, so its discarded
        // reaction also abandons the promise adopting its source.
        adoption: bool,
    },
    Reject(ObjRef),
    Executor {
        resolve: Value,
        reject: Value,
    },
    Finally {
        constructor: Value,
        callback: Value,
    },
    Thunk(Value),
    Element {
        group: ObjRef,
        index: u32,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum Record {
    Pending {
        first: Option<ObjRef>,
        last: Option<ObjRef>,
    },
    Settled {
        value: Value,
        rejected: bool,
    },
    Job {
        promise: ObjRef,
        reaction: Reaction,
        next: Option<ObjRef>,
    },
    Function(Native, Capture),
    Group {
        kind: Native,
        values: ObjRef,
        remaining: u32,
        finish: Value,
    },
}

impl Record {
    pub(crate) const PENDING: Self = Self::Pending {
        first: None,
        last: None,
    };
    pub(crate) fn edges(self) -> [Value; 6] {
        let u = Value::UNDEFINED;
        let obj = |v: Option<ObjRef>| v.map_or(u, Value::from);
        let (a, b) = match self {
            Self::Pending { first, last } => (obj(first), obj(last)),
            Self::Settled { value, .. } => (value, u),
            Self::Job {
                promise,
                reaction,
                next,
            } => {
                let [a, b, c, d] = match reaction {
                    Reaction::ArrayFromAsync { target, state, .. } => {
                        [target.into(), state.into(), u, u]
                    }
                    Reaction::RejectAfterClose { target, reason } => [target.into(), reason, u, u],
                    Reaction::Imported { target, namespace } => {
                        [target.into(), namespace.into(), u, u]
                    }
                    Reaction::AsyncFromSync { target, close, .. } => {
                        [target.into(), obj(close), u, u]
                    }
                    Reaction::Await(owner)
                    | Reaction::AsyncReturn(owner)
                    | Reaction::Module(owner) => [owner.into(), u, u, u],
                    Reaction::Thenable { receiver, then } => [receiver, then, u, u],
                    Reaction::Then {
                        yes,
                        no,
                        resolve,
                        reject,
                        ..
                    } => [yes, no, resolve, reject],
                };
                return [promise.into(), a, b, c, d, obj(next)];
            }
            Self::Function(_, capture) => match capture {
                Capture::Resolve { target, .. } => (obj(target), u),
                Capture::Reject(f) => (f.into(), u),
                Capture::Executor { resolve, reject } => (resolve, reject),
                Capture::Finally {
                    constructor,
                    callback,
                } => (constructor, callback),
                Capture::Thunk(v) => (v, u),
                Capture::Element { group, .. } => (group.into(), u),
            },
            Self::Group { values, finish, .. } => (values.into(), finish),
        };
        [a, b, u, u, u, u]
    }
}
