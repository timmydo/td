//! One atomic SMTP publication spanning all accepted local accounts.
use super::*;
use crate::{format::row::ReceiptRecipients, ids::AccountId, smtp_storage::Recipient};

pub struct Target<'a> {
    pub binding: &'a Binding,
    pub recipients: ReceiptRecipients<'a>,
}
#[derive(Clone)]
pub struct Fanout {
    length: u64,
    deliveries: Vec<Delivery>,
    authentication: Option<crate::sender_authentication::Results>,
}
/// A local notice stored instead of the message in an account whose quota
/// refused it after RCPT.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Notice {
    pub email: EmailId,
    pub old_sequence: u64,
    pub new_sequence: u64,
}
/// Every target appears once: delivered in `accounts` or noticed in `notices`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FanoutOutcome {
    pub accounts: Vec<(AccountId, Outcome)>,
    pub notices: Vec<(AccountId, Notice)>,
}
impl Fanout {
    pub(crate) fn epoch(&self) -> Result<crate::ids::StoreEpoch, Error> {
        self.deliveries
            .first()
            .map(|delivery| delivery.binding.epoch())
            .ok_or(Error::Integrity)
    }
    pub fn count(&self) -> usize {
        self.deliveries.len()
    }
    pub fn length(&self) -> u64 {
        self.length
    }
}

/// Targets carry the trusted routing owner's per-account accepted recipients.
/// The DATA body is parsed and retained once; private receipt metadata is copied.
pub fn prepare_fanout(
    admission: &td_alloc::Alloc,
    targets: &[Target<'_>],
    message: &Message<'_>,
    deadline: Instant,
    meter: &mut Meter,
    clock: &RuntimeClock,
) -> Result<Fanout, Error> {
    prepare_observed(admission, targets, message, deadline, meter, clock, None)
}

pub(crate) fn prepare_observed(
    admission: &td_alloc::Alloc,
    targets: &[Target<'_>],
    message: &Message<'_>,
    deadline: Instant,
    meter: &mut Meter,
    clock: &RuntimeClock,
    results: Option<crate::sender_authentication::Results>,
) -> Result<Fanout, Error> {
    if targets.is_empty() || targets.len() > crate::config::identities::MAX_ACCOUNTS {
        return Err(Error::Capacity);
    }
    let (first, rest) = targets.split_first().ok_or(Error::Integrity)?;
    let mut total = 0usize;
    for (index, target) in targets.iter().enumerate() {
        let binding = target.binding;
        if binding.epoch() != first.binding.epoch()
            || binding.selection() != first.binding.selection()
            || binding.profile() != first.binding.profile()
            || !binding.roles().receive()
            || target.recipients.count() == 0
            || targets
                .iter()
                .take(index)
                .any(|prior| prior.binding.account() == binding.account())
        {
            return Err(Error::Policy);
        }
        total = total
            .checked_add(target.recipients.count() as usize)
            .ok_or(Error::Capacity)?;
    }
    if total != message.receipt.recipients.count() as usize
        || total > first.binding.recipient_maximum()
    {
        return Err(Error::Policy);
    }
    // Check the partition rather than trusting equal recipient counts. Repeated
    // RCPT spellings remain legal, so compare sorted multisets including repeats.
    let mut original = td_alloc::with_capacity_in(admission, total).map_err(|_| Error::Capacity)?;
    for address in message
        .receipt
        .recipients
        .iter()
        .map_err(|_| Error::Integrity)?
    {
        original.push(address.map_err(|_| Error::Integrity)?);
    }
    let mut partition =
        td_alloc::with_capacity_in(admission, total).map_err(|_| Error::Capacity)?;
    for target in targets {
        for address in target.recipients.iter().map_err(|_| Error::Integrity)? {
            partition.push(address.map_err(|_| Error::Integrity)?);
        }
    }
    original.sort_unstable();
    partition.sort_unstable();
    if original != partition {
        return Err(Error::Policy);
    }
    super::preparation_time(first.binding, deadline)?;
    let preparation = PreparationClock { clock, deadline };
    charge(
        &preparation,
        meter,
        4 * crate::format::MAX_VALUE_BYTES,
        2 * crate::format::MAX_VALUE_BYTES,
    )?;
    input::validate_receipt(message)?;
    let prepared = super::prepare_observed(
        admission,
        first.binding,
        &message.for_recipients(first.recipients),
        deadline,
        meter,
        clock,
        results.as_ref(),
    )?;

    let mut deliveries =
        td_alloc::with_capacity_in(admission, targets.len()).map_err(|_| Error::Capacity)?;
    let length = prepared.length();
    for target in rest {
        charge(
            &preparation,
            meter,
            4 * crate::format::MAX_VALUE_BYTES,
            2 * crate::format::MAX_VALUE_BYTES,
        )?;
        let private = message.for_recipients(target.recipients);
        deliveries.push(Delivery {
            binding: target.binding.clone(),
            email: prepared.email,
            blob: prepared.blob,
            new_thread: prepared.new_thread,
            bytes: prepared.bytes.clone(),
            body_digest: prepared.body_digest,
            interpretation: prepared.interpretation.clone(),
            identifiers: prepared.identifiers.clone(),
            provenance: input::provenance(admission, &private)?,
        });
    }
    td_alloc::push_in(admission, &mut deliveries, prepared).map_err(|_| Error::Capacity)?;
    deliveries.sort_unstable_by_key(|delivery| delivery.binding.account());
    Ok(Fanout {
        length,
        deliveries,
        authentication: results,
    })
}

pub fn publish_fanout(
    admission: &td_alloc::Alloc,
    request: &Request<'_>,
    deadline: Instant,
    fanout: &Fanout,
) -> Result<FanoutOutcome, Error> {
    let attempted = Arc::new(AtomicBool::new(false));
    let marker = attempted.clone();
    let result =
        postgres_probe::with_fanout_client(request, deadline, fanout.count(), move |client| {
            let binding = &fanout.deliveries.first().ok_or(Error::Integrity)?.binding;
            begin(client, binding)?;
            publish_body(admission, client, fanout, deadline, &marker)
        });
    match result {
        Ok(result) => result,
        Err(_) if attempted.load(Ordering::Relaxed) => Err(Error::Indeterminate),
        Err(error) => Err(Error::Connection(error)),
    }
}

pub(crate) fn publish_body(
    admission: &td_alloc::Alloc,
    client: &Client,
    fanout: &Fanout,
    deadline: Instant,
    marker: &AtomicBool,
) -> Result<FanoutOutcome, Error> {
    let binding = &fanout.deliveries.first().ok_or(Error::Integrity)?.binding;
    let selected = client.query_one("SELECT generation,version_id FROM td_mta.config_selection WHERE singleton=true FOR SHARE", &[]).map_err(|_| Error::Database)?;
    let generation = sequence(selected.try_get(0).map_err(|_| Error::Integrity)?)?;
    let version: Option<&[u8]> = selected.try_get(1).map_err(|_| Error::Integrity)?;
    let mut states = td_alloc::with_capacity_in(admission, fanout.deliveries.len())
        .map_err(|_| Error::Capacity)?;
    // Acquire all account locks before writing any delivery.
    // Preparation sorts the targets, independent of envelope RCPT order.
    for delivery in &fanout.deliveries {
        states.push(
            client
                .query_one(
                    "SELECT sequence,floor FROM td_mta.accounts WHERE id=$1 FOR UPDATE",
                    &[&delivery.binding.account().as_bytes().as_slice()],
                )
                .map_err(|_| Error::Database)?,
        );
    }
    if generation != binding.selection().generation
        || version != Some(binding.selection().version.as_bytes().as_slice())
    {
        return Err(Error::Policy);
    }
    let mut accounts = td_alloc::with_capacity_in(admission, fanout.deliveries.len())
        .map_err(|_| Error::Capacity)?;
    let mut refused = Vec::new();
    for (delivery, state) in fanout.deliveries.iter().zip(&states) {
        // The quota charge precedes every write, so a refused account is untouched.
        match write_delivery(
            client,
            delivery,
            fanout.authentication.as_ref(),
            &state.row(),
            deadline,
        ) {
            Ok(outcome) => accounts.push((delivery.binding.account(), outcome)),
            Err(Error::Quota) if fanout.count() == 1 => return Err(Error::Quota),
            Err(Error::Quota) => td_alloc::push_in(admission, &mut refused, (delivery, state))
                .map_err(|_| Error::Capacity)?,
            Err(error) => return Err(error),
        }
    }
    // With no account to receive it the whole message stays refused.
    if accounts.is_empty() {
        return Err(Error::Quota);
    }
    let mut notices =
        td_alloc::with_capacity_in(admission, refused.len()).map_err(|_| Error::Capacity)?;
    for (delivery, state) in refused {
        let facts = &delivery.provenance;
        let old = sequence(state.try_get(0).map_err(|_| Error::Integrity)?)?;
        if sequence(state.try_get(1).map_err(|_| Error::Integrity)?)? > old {
            return Err(Error::Integrity);
        }
        let (email, new_sequence) = crate::postgres_failure_notice::store_refused(
            admission,
            client,
            crate::postgres_failure_notice::Refused {
                binding: &delivery.binding,
                reverse_path: &facts.reverse,
                recipients: &facts.recipients,
                length: delivery.length(),
                old,
            },
            deadline,
        )
        .map_err(notice_error)?;
        td_alloc::push_in(
            admission,
            &mut notices,
            (
                delivery.binding.account(),
                Notice {
                    email,
                    old_sequence: old,
                    new_sequence,
                },
            ),
        )
        .map_err(|_| Error::Capacity)?;
    }
    let mut timing =
        crate::performance::Timer::start(crate::performance::Phase::SmtpDatabaseCommit);
    marker.store(true, Ordering::Relaxed);
    client.commit().map_err(|_| Error::Indeterminate)?;
    timing.succeeded();
    Ok(FanoutOutcome { accounts, notices })
}

fn notice_error(error: crate::postgres_failure_notice::Error) -> Error {
    use crate::postgres_failure_notice::Error as N;
    match error {
        N::Quota => Error::Quota,
        N::Capacity => Error::Capacity,
        N::Work(ports::Error::Deadline) => Error::Connection(postgres_probe::Error::Deadline),
        N::Work(error) => Error::Input(error),
        N::Crypto => Error::Crypto,
        N::Database => Error::Database,
        N::Connection(error) => Error::Connection(error),
        N::Policy => Error::Policy,
        N::Owner(_) | N::Integrity | N::Indeterminate => Error::Integrity,
    }
}

/// The binding facts an RCPT check reads, copied into its database job.
#[derive(Clone, Copy)]
pub(crate) struct RecipientScope {
    pub(crate) account: AccountId,
    pub(crate) epoch: crate::ids::StoreEpoch,
    selection: crate::postgres_selection::Selection,
    quotas: crate::postgres_configuration::SharedQuotas,
}
impl RecipientScope {
    pub(crate) fn new(binding: &Binding) -> Result<Self, Error> {
        if !binding.roles().receive() {
            return Err(Error::Policy);
        }
        Ok(Self {
            account: binding.account(),
            epoch: binding.epoch(),
            selection: binding.selection(),
            quotas: binding.quotas(),
        })
    }
}

/// Advisory check of one offered RCPT account: SELECTs only, without
/// account locks so it never waits for another delivery's commit, then the
/// session rolls back. Its statements may each see a later commit;
/// publication rechecks the selection, Inbox and quota under its locks.
pub(crate) fn recipient_body(
    client: &Client,
    scope: RecipientScope,
    declared_bytes: Option<u64>,
) -> Result<Recipient, Error> {
    let selected = client
        .query_one(
            "SELECT generation,version_id FROM td_mta.config_selection WHERE singleton=true",
            &[],
        )
        .map_err(|_| Error::Database)?;
    let generation = sequence(selected.try_get(0).map_err(|_| Error::Integrity)?)?;
    let version: Option<&[u8]> = selected.try_get(1).map_err(|_| Error::Integrity)?;
    if generation != scope.selection.generation
        || version != Some(scope.selection.version.as_bytes().as_slice())
    {
        return Err(Error::Policy);
    }
    let account = scope.account;
    // Count roles in one statement rather than compare the Inbox's history
    // with an account row read by another, which a commit could separate.
    let inboxes: i64 = client
        .query_one(
            "SELECT count(*) FROM td_mta.mailboxes WHERE account=$1 AND role='inbox'",
            &[&account.as_bytes().as_slice()],
        )
        .map_err(|_| Error::Database)?
        .try_get(0)
        .map_err(|_| Error::Integrity)?;
    if inboxes != 1 {
        return Ok(Recipient::Unavailable);
    }
    let caps = scope.quotas;
    // A message without SIZE still needs room for one byte and one blob.
    let bytes = declared_bytes.unwrap_or(1).max(1);
    match publication::charge(client, account, caps, [bytes, 1, 0, 0, 0]) {
        Ok(_) => Ok(Recipient::Accepted),
        Err(publication::Error::Quota)
            if declared_bytes.is_some_and(|declared| declared > caps.body_bytes) =>
        {
            Ok(Recipient::ExceedsQuota)
        }
        Err(publication::Error::Quota) => Ok(Recipient::Full),
        Err(error) => Err(publication_error(error)),
    }
}

/// Check all configured Inboxes under one connection and original deadline.
/// This is startup/admission evidence; publication rechecks the entire transaction.
pub fn ready_many(
    request: &Request<'_>,
    deadline: Instant,
    bindings: &[&Binding],
) -> Result<(), Error> {
    let first = *bindings.first().ok_or(Error::Capacity)?;
    let mut table = [first; crate::config::identities::MAX_ACCOUNTS];
    let values = table.get_mut(..bindings.len()).ok_or(Error::Capacity)?;
    values.copy_from_slice(bindings);
    sort_ready_bindings(values)?;
    let result =
        postgres_probe::with_fanout_client(request, deadline, values.len(), move |client| {
            begin(client, values.first().ok_or(Error::Integrity)?)?;
            ready_body(client, values)
        })
        .map_err(Error::Connection)?;
    if Instant::now() >= deadline {
        return Err(Error::Connection(postgres_probe::Error::Deadline));
    }
    result
}

pub(crate) fn sort_ready_bindings(bindings: &mut [&Binding]) -> Result<(), Error> {
    if bindings.is_empty() || bindings.len() > crate::config::identities::MAX_ACCOUNTS {
        return Err(Error::Capacity);
    }
    let first = bindings.first().ok_or(Error::Integrity)?;
    for (index, binding) in bindings.iter().enumerate() {
        if !binding.roles().receive()
            || binding.epoch() != first.epoch()
            || binding.selection() != first.selection()
            || binding.profile() != first.profile()
            || bindings
                .iter()
                .take(index)
                .any(|prior| prior.account() == binding.account())
        {
            return Err(Error::Policy);
        }
    }
    bindings.sort_unstable_by_key(|binding| binding.account());
    Ok(())
}
pub(crate) fn ready_body(client: &Client, values: &[&Binding]) -> Result<(), Error> {
    let first = values.first().ok_or(Error::Integrity)?;
    let selected = client.query_one("SELECT generation,version_id FROM td_mta.config_selection WHERE singleton=true FOR SHARE", &[]).map_err(|_| Error::Database)?;
    let generation = sequence(selected.try_get(0).map_err(|_| Error::Integrity)?)?;
    let version: Option<&[u8]> = selected.try_get(1).map_err(|_| Error::Integrity)?;
    if generation != first.selection().generation
        || version != Some(first.selection().version.as_bytes().as_slice())
    {
        return Err(Error::Policy);
    }
    for binding in values {
        let state = client
            .query_one(
                "SELECT sequence,floor FROM td_mta.accounts WHERE id=$1 FOR SHARE",
                &[&binding.account().as_bytes().as_slice()],
            )
            .map_err(|_| Error::Database)?;
        let sequence = sequence(state.try_get(0).map_err(|_| Error::Integrity)?)?;
        if super::sequence(state.try_get(1).map_err(|_| Error::Integrity)?)? > sequence {
            return Err(Error::Integrity);
        }
        inbox(client, binding.account(), sequence)?;
    }
    Ok(())
}
