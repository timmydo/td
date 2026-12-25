//! A connection of one role, and its transactions. A transaction whose
//! answer was lost is settled by asking the store about it, never by
//! sending it again: [`Failure::Unknown`] carries what to ask for.
//! Blobs are uploaded before the transaction that names them.

use td_db_client::client::{Continuation, Done, Error, Outcome, Refusal, Resolved, Snapshot};
use td_db_client::wire::{AbortReason, Arg, CallIn, Ready, Resolve, Row, TxnHead};
use td_db_client::{Client, Transport};

/// How often a transaction is tried again after it was aborted for
/// reading too much that was not in memory. The store loads 256 pages
/// before each such abort and keeps them, so these tries cover the 4096
/// pages a transaction may touch, and one more.
pub const READ_RETRIES: u32 = 16;

/// Ends a transaction the store keeps refusing as busy, for a caller
/// that neither pauses nor watches its own deadline.
const BUSY_RETRIES: u16 = 40_000;

/// The roles td-mta's processes connect as. The server grants each its
/// own statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Frontend,
    Receive,
    Relay,
    Owner,
}

impl Role {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Frontend => "frontend",
            Self::Receive => "receive",
            Self::Relay => "relay",
            Self::Owner => "owner",
        }
    }
}

pub struct Writer<'s, T: Transport> {
    role: Role,
    store: [u8; 16],
    epoch: [u8; 16],
    ceiling: u32,
    snapshot_ms: u32,
    next: u128,
    client: Client<'s, T>,
}

/// What identifies a transaction whose answer was lost. Another role's
/// transaction may have the same id, so the role is part of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pending {
    role: Role,
    store: [u8; 16],
    receipt: Resolve,
}

impl Pending {
    pub fn role(&self) -> Role {
        self.role
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Nothing was applied.
    Client(Error),
    /// `permit` ended it. Nothing was applied.
    Stopped,
    /// No operation id or receipt time is left. Nothing was applied.
    Exhausted,
    /// Nothing was applied.
    Aborted { reason: AbortReason, call: u16 },
    /// It may have been applied. Resolve `pending`; do not publish again.
    Unknown { pending: Pending, cause: Error },
}

/// What [`Writer::publish`] is about to do when it asks for the time left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attempt {
    /// The first try.
    Start,
    /// Another try as a new operation, after [`READ_RETRIES`]'s abort.
    Cold,
    /// The same operation again, after the store was busy. Pause here.
    Busy,
    /// The send itself, after the store's clock was read.
    Send,
}

impl<'s, T: Transport> Writer<'s, T> {
    /// `role` is the one whose socket `client` is connected to. `seed` is
    /// where this connection's operation ids start: fresh random bytes for
    /// every connection.
    pub fn hello(
        mut client: Client<'s, T>,
        role: Role,
        digest: &[u8; 32],
        name: &str,
        seed: [u8; 16],
    ) -> Result<(Self, Ready), Error> {
        let ready = client.hello(digest, name)?;
        Ok((
            Self {
                role,
                store: ready.store_id,
                epoch: ready.store_epoch,
                ceiling: ready.limits.txn_deadline_max_ms,
                snapshot_ms: ready.limits.snapshot_age_max_ms,
                next: u128::from_be_bytes(seed),
                client,
            },
            ready,
        ))
    }

    pub fn role(&self) -> Role {
        self.role
    }

    /// The text of the last refusal, until the next call. `Busy` with
    /// "snapshot expired" means the snapshot is gone and everything read
    /// in it must be read again.
    pub fn message(&self) -> &str {
        self.client.message()
    }

    pub fn statement(&self, name: &str) -> Option<u16> {
        self.client.statement(name)
    }

    /// The `limit` of a query, if it has one.
    pub fn limit(&self, statement: u16) -> Option<u32> {
        self.client.limit(statement)
    }

    /// How old the store lets a snapshot get, whatever [`Writer::begin`]
    /// asks for.
    pub fn snapshot_ms(&self) -> u32 {
        self.snapshot_ms
    }

    pub fn begin(&mut self, max_age_ms: u32) -> Result<Snapshot, Error> {
        self.client.begin(max_age_ms)
    }

    /// The store's clock now. `now()` in a snapshot is the time of the last
    /// change instead, which can be long ago.
    pub fn now(&mut self) -> Result<i64, Error> {
        Ok(i64::try_from(self.client.now()?).unwrap_or(i64::MAX))
    }

    pub fn end(&mut self) -> Result<(), Error> {
        self.client.end()
    }

    pub fn query(
        &mut self,
        statement: u16,
        args: &[Arg<'_>],
        cont: &mut Continuation,
        sink: &mut dyn FnMut(Row<'_>),
    ) -> Result<Done, Error> {
        self.client.query(statement, args, cont, sink)
    }

    pub fn blob_read(
        &mut self,
        handle: &[u8; 32],
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error> {
        self.client.blob_read(handle, offset, out)
    }

    pub fn blob_begin(
        &mut self,
        length: u64,
        digest: &[u8; 32],
        timeout_ms: u32,
    ) -> Result<(), Error> {
        self.client.blob_begin(length, digest, timeout_ms)
    }

    pub fn blob_data(&mut self, data: &[u8]) -> Result<(), Error> {
        self.client.blob_data(data)
    }

    pub fn blob_end(&mut self) -> Result<[u8; 32], Error> {
        self.client.blob_end()
    }

    /// Run `calls` as one transaction. `permit` is asked before every step
    /// for the milliseconds left to the caller, none to stop. `committed`
    /// sees the result even when that time has just run out, since the
    /// transaction is durable then.
    pub fn publish<V>(
        &mut self,
        calls: &[CallIn<'_>],
        mut permit: impl FnMut(Attempt) -> u32,
        committed: impl FnOnce(u64, &[u8]) -> V,
    ) -> Result<V, Failure> {
        let mut cold = READ_RETRIES;
        let mut busy = BUSY_RETRIES;
        let mut turn = Attempt::Start;
        let mut operation = None;
        loop {
            if turn == Attempt::Busy {
                busy = busy
                    .checked_sub(1)
                    .ok_or(Failure::Client(Error::Refused(Refusal::Busy)))?;
            }
            let mut allowed = permit(turn);
            if allowed == 0 {
                return Err(Failure::Stopped);
            }
            let receipt = match operation {
                Some(receipt) => receipt,
                None => {
                    let now = match self.client.now() {
                        Ok(now) => now,
                        Err(Error::Refused(Refusal::Busy)) => {
                            turn = Attempt::Busy;
                            continue;
                        }
                        Err(e) => return Err(Failure::Client(e)),
                    };
                    self.next = self.next.checked_add(1).ok_or(Failure::Exhausted)?;
                    let receipt = Resolve {
                        op_id: self.next.to_be_bytes(),
                        epoch: self.epoch,
                        expires_ms: crate::receipt_expiry_ms(now).ok_or(Failure::Exhausted)?,
                    };
                    operation = Some(receipt);
                    allowed = permit(Attempt::Send);
                    if allowed == 0 {
                        return Err(Failure::Stopped);
                    }
                    receipt
                }
            };
            let head = TxnHead {
                op_id: receipt.op_id,
                epoch: receipt.epoch,
                expires_ms: receipt.expires_ms,
                deadline_ms: allowed.min(self.ceiling),
            };
            match self.client.txn(&head, calls) {
                Outcome::Committed { commit_seq, result } => {
                    return Ok(committed(commit_seq, result))
                }
                Outcome::Refused(Refusal::Busy) => turn = Attempt::Busy,
                Outcome::Aborted {
                    reason: AbortReason::ReadBudget,
                    ..
                } if cold != 0 => {
                    cold -= 1;
                    operation = None;
                    turn = Attempt::Cold;
                }
                Outcome::Aborted { reason, call } => return Err(Failure::Aborted { reason, call }),
                Outcome::NotSent(e) => return Err(Failure::Client(e)),
                Outcome::Refused(r) => return Err(Failure::Client(Error::Refused(r))),
                Outcome::Unknown(cause) => {
                    let pending = Pending {
                        role: self.role,
                        store: self.store,
                        receipt,
                    };
                    return Err(Failure::Unknown { pending, cause });
                }
            }
        }
    }

    /// Ask what became of `pending`. `None` if this connection is to
    /// another store or role. `Absent` and `Abandoned` prove that it was
    /// not and will not be applied; `Forgotten` and `Mismatch` prove
    /// nothing; after a refusal or a loss, ask again.
    pub fn resolve<'a>(&'a mut self, pending: &Pending) -> Option<Resolved<'a>> {
        if self.role != pending.role || self.store != pending.store {
            return None;
        }
        Some(self.client.resolve(&pending.receipt))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
