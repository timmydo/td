//! The mail store on td-db: its schema and the connections to it.
use crate::{admission::work::Charge, ports::Error, search_index, storage::MAX_MAILBOXES};
use std::time::Duration;
use td_alloc::Budget;
use td_crypto::{Crypto, Digest, Provider};
use td_db_client::schema::{ErrorKind, Schema};
use td_mta_schema::SCHEMA;

mod api;
mod blobs;
mod canceling;
mod certificate;
pub(crate) mod change;
mod copy;
mod destroy;
mod drafts;
mod emails;
mod folders;
mod forget;
mod health;
mod index;
mod log;
mod owner;
mod publish;
mod receive;
mod records;
mod relay;
mod restore;
mod sending;
mod serve;
mod service;
mod settings;
mod sign_in;
mod signin;
mod signs;
mod socket;
mod update;
mod upkeep;
pub(crate) mod view;
pub use api::Api;
pub use certificate::{Certificate, Issuance, Step};
pub use copy::{desk, Copy, Count, Halt, Row as CopyRow, Space, Terms, Whole};
pub use health::{Full, Logged, Queue};
pub use index::Pass;
pub use owner::{Device, Failure, NewAccount, Owner, Selected, MAX_POLICIES};
pub use receive::{Backend, Limits};
pub use records::{records, Announced, Mx, Records};
pub use relay::{Failed, Host, Patience, Relay, Turn, Unrecorded};
pub use restore::Released;
pub use sending::Sending;
pub use serve::{Process, Said, LOOK};
pub use service::{Quotas, Selection, Service, Store};
pub use settings::{Configuration, Unready};
pub use sign_in::Refused;
pub use signin::SignIn;
pub use signs::Sign;
pub use socket::{endpoint, ConnectError, RoleSocket, STEP};

/// How long a search looks on once it has a page, to count the rest, or for
/// more of a page that may come in steps. A client that asks for one thing
/// after another, as td-mail does, waits this long for its next one, and a
/// request may take twelve times as long. A step is as good as the whole: the
/// next goes on where it ended.
const SEARCHING: Duration = Duration::from_secs(5);

/// The schema every connection names in its hello, with the digest of the
/// same bytes.
pub struct MailSchema {
    schema: Schema<'static>,
    digest: [u8; 32],
    /// The handles of bodies and texts one snapshot gives. Only a test sets
    /// it lower.
    handles: usize,
    /// The most folders an account may have. Only a test sets it lower.
    folders: usize,
    /// What reading one message for its text may cost. Only a test sets it
    /// lower.
    reading: Charge,
    /// How long a search looks on for what its answer need not have. Only a
    /// test sets it lower.
    searching: Duration,
}

impl MailSchema {
    pub fn load(budget: &Budget) -> Result<Self, Error> {
        Self::parse(SCHEMA, budget)
    }

    fn parse(source: &'static str, budget: &Budget) -> Result<Self, Error> {
        let schema = Schema::parse(source.as_bytes(), budget).map_err(|e| match e.kind {
            ErrorKind::Alloc => Error::Capacity,
            _ => Error::Corrupt,
        })?;
        let mut hash = Provider.sha256()?;
        hash.update(schema.source())?;
        Ok(Self {
            schema,
            digest: hash.finish()?,
            handles: 1024,
            folders: MAX_MAILBOXES,
            reading: search_index::MESSAGE,
            searching: SEARCHING,
        })
    }

    pub fn schema(&self) -> &Schema<'static> {
        &self.schema
    }

    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }
}

#[cfg(test)]
mod tests;
