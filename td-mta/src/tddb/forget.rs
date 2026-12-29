//! Forgetting an account's oldest changes, which nothing else deletes.
use super::{
    publish::{refusal, until},
    service::{id, uint, Service},
};
use crate::ports::Error;
use std::time::Instant;
use td_crypto::SystemEntropy;
use td_db_client::wire::{Arg, CallIn};
use td_db_types::Value;
use td_mta_schema::{
    snapshot::{self, singleton},
    write::Role,
};

/// How many of an account's last changes a client may be behind and still be
/// told what changed. One further behind reads its mail list afresh.
pub(super) const KEPT: u64 = 50_000;
/// The changes forgotten together, so that few of them move the floor.
pub(super) const TOGETHER: u64 = 5_000;

impl Service<'_> {
    /// Forget changes of one account that has more than `kept` and
    /// `together`, all but the last `kept`. False says that none has.
    pub(super) fn forget_next(
        &self,
        kept: u64,
        together: u64,
        job: Instant,
        entropy: &mut SystemEntropy,
    ) -> Result<bool, Error> {
        let mut db = self.connect(Role::Upkeep, job, entropy)?;
        let most = kept.saturating_add(together);
        let found = self.read(&mut db, |db| {
            let args = [Arg::Value(Value::Uint(most))];
            singleton(db, "history_excess", &args, |row| {
                let (last, floor) = (uint(row, 1)?, uint(row, 2)?);
                let ahead = last.checked_sub(floor);
                let ahead = ahead.ok_or(snapshot::Error::Integrity)?;
                // Otherwise the rows a cut left behind.
                let floor = if ahead > most { last - kept } else { floor };
                Ok((id(row, 0)?, floor))
            })
        })?;
        let Some((account, floor)) = found else {
            return Ok(false);
        };
        let epoch = Value::Bytes(self.epoch.as_bytes());
        let args = [Value::Bytes(&account), Value::Uint(floor), epoch].map(Arg::Value);
        let statement = db.statement("history_cut").ok_or(Error::Corrupt)?;
        let call = CallIn {
            statement,
            args: &args,
        };
        // Making the same cut twice is making it once.
        db.publish(&[call], until(job), |_, _| ())
            .map_err(refusal)?;
        Ok(true)
    }
}
