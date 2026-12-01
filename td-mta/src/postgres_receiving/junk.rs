//! Resolve the Junk role under the receiving transaction's account write lock.
use super::{role_mailbox, Client, Entropy, Error, MailboxId, SystemEntropy};
use crate::ids::AccountId;

pub(super) fn destination(
    client: &Client,
    account: AccountId,
    old: u64,
    next: u64,
    inbox: MailboxId,
) -> Result<(MailboxId, bool), Error> {
    if let Some(id) = role_mailbox(client, account, old, "junk")? {
        return Ok((id, false));
    }
    let account = account.as_bytes().as_slice();
    let limit =
        i64::try_from(crate::postgres_mailboxes::MAX_MAILBOXES).map_err(|_| Error::Capacity)?;
    // Preserve the names and roles of existing folders. With fewer than
    // limit folders at least one of these root names must be available.
    let row = client
        .query_opt(
            "WITH folders AS MATERIALIZED (
             SELECT parent_id,name FROM td_mta.mailboxes WHERE account=$1 LIMIT $2
         ), names AS (
             SELECT n, CASE WHEN n=1 THEN 'Junk' ELSE 'Junk (' || n || ')' END AS name
             FROM generate_series(1::bigint,$2) n
         )
         SELECT name FROM names WHERE (SELECT count(*) FROM folders) < $2
         AND NOT EXISTS (SELECT 1 FROM folders f WHERE f.parent_id IS NULL AND f.name=names.name)
         ORDER BY n LIMIT 1",
            &[&account, &limit],
        )
        .map_err(|_| Error::Database)?;
    let Some(row) = row else {
        // A full mailbox list must not prevent custody for this account.
        return Ok((inbox, false));
    };
    let name: &str = row.try_get(0).map_err(|_| Error::Integrity)?;
    let mut bytes = [0; 16];
    SystemEntropy::try_new()
        .and_then(|mut rng| rng.fill(&mut bytes))
        .map_err(|_| Error::Crypto)?;
    let id = MailboxId::from_bytes(bytes);
    let inserted = client.execute(
        "INSERT INTO td_mta.mailboxes(account,id,name,parent_id,role,sort_order,subscribed,changed)
         SELECT $1,$2,$3,NULL,'junk',0,1,$4
         WHERE NOT EXISTS (SELECT 1 FROM td_mta.changes WHERE account=$1 AND kind=1 AND object=$2)
         ON CONFLICT (account,id) DO NOTHING",
        &[&account, &id.as_bytes().as_slice(), &name, &next.to_be_bytes().as_slice()],
    ).map_err(|_| Error::Database)?;
    if inserted != 1 {
        return Err(Error::Conflict);
    }
    Ok((id, true))
}
