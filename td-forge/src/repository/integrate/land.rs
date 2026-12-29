//! Promote or rebuild the approved snapshot under fresh leases.
use super::*;
use td_alloc::SmallText;
use td_git::pack;

#[derive(Clone, Copy)]
pub(super) enum Intent<'a> {
    Approved(Option<&'a str>),
    ApproveAndLand {
        actor: &'a str,
        full: Pass,
        record: Pass,
    },
    /// Override the checks, approve and land in one transaction.
    OverrideAndLand {
        actor: &'a str,
        reason: &'a str,
    },
    /// Approve and land under the owner's standing approval.
    Standing {
        consent: &'a [u8; 32],
        proof: &'a standing::Proof,
        /// The proof is a group's pass, which becomes the passes named.
        grouped: bool,
        full: Pass,
        record: Pass,
    },
}

struct Advance<'a> {
    ticket: &'a [u8; 32],
    result: &'a str,
    pass: Pass,
    root: [u8; 32],
    prior: u64,
}

enum Update<'a> {
    Installed(&'a Pack),
    Inherit(u64),
}

impl Advance<'_> {
    fn commit(
        &self,
        db: &mut Db<'_>,
        update: Update<'_>,
        intent: Intent<'_>,
    ) -> Result<(), Failure> {
        let store = db.ready.store_epoch;
        let [ticket, epoch, result, attempt, evidence] =
            self.pass.guard(self.ticket, &store, self.result);
        let advance = db.statement("advance")?;
        let land = db.statement("land")?;
        let at_ms = checks::timestamp_ms();
        for _ in 0..32 {
            let (_, previous) = current(db)?;
            let g = previous.checked_add(1).ok_or_else(invalid)?;
            let (digest, size, series, inherit, segment) = match update {
                Update::Inherit(source) => (&self.root, 0, g, source, None),
                Update::Installed(pack) => {
                    let series = if let Some(ext) = pack.extension {
                        if self.root != ext.root
                            || self.prior != ext.series
                            || pack.segment.is_some()
                        {
                            return Err(invalid().into());
                        }
                        if self.prior == 0 {
                            g
                        } else {
                            self.prior
                        }
                    } else {
                        0
                    };
                    (&pack.digest, pack.size, series, 0, pack.segment.as_ref())
                }
            };
            let [segment, segment_size] = segment_args(segment)?;
            let args = [
                ticket,
                epoch,
                result,
                attempt,
                evidence,
                Arg::Value(Uint(g)),
                Arg::Value(Bytes(digest)),
                Arg::Value(Uint(size)),
                Arg::Value(Bytes(&self.root)),
                Arg::Value(Uint(self.prior)),
                Arg::Value(Uint(series)),
                Arg::Value(Uint(inherit)),
                segment,
                segment_size,
            ];
            let first = CallIn {
                statement: advance,
                args: &[Arg::Value(Uint(previous))],
            };
            let change = CallIn {
                statement: land,
                args: &args,
            };
            let committed = match intent {
                Intent::Approved(actor) => {
                    review::commit(db, self.ticket, actor, "land", &[first], change)?
                }
                Intent::ApproveAndLand { actor, record, .. } => {
                    let approve = CallIn {
                        statement: db.statement("approve")?,
                        args: &approval_args([ticket, epoch, result, attempt, evidence], &record),
                    };
                    review::commit_both(db, self.ticket, actor, first, None, approve, change)?
                }
                // Nobody acts in the browser: automatic_landings says whose
                // approval this used.
                Intent::Standing {
                    consent,
                    proof,
                    grouped,
                    full,
                    record,
                } => {
                    let [key, tested, origin] = proof.args();
                    let approve =
                        approval_args([ticket, epoch, result, attempt, evidence], &record);
                    let stand = CallIn {
                        statement: db.statement("land_standing")?,
                        args: &[
                            Arg::Value(Bytes(consent)),
                            ticket,
                            epoch,
                            Arg::Value(Uint(at_ms)),
                            key,
                            tested,
                            origin,
                        ],
                    };
                    let approve = CallIn {
                        statement: db.statement("approve")?,
                        args: &approve,
                    };
                    if grouped {
                        let vouch = CallIn {
                            statement: db.statement("vouch")?,
                            args: &[
                                key,
                                ticket,
                                evidence,
                                Arg::Value(Uint(full.attempt.saturating_sub(1))),
                                Arg::Value(Uint(record.attempt.saturating_sub(1))),
                            ],
                        };
                        db.txn(&[first, stand, vouch, approve, change])?
                    } else {
                        db.txn(&[first, stand, approve, change])?
                    }
                }
                Intent::OverrideAndLand { actor, reason } => {
                    let waiver = CallIn {
                        statement: db.statement("override_checks")?,
                        args: &overrides::call_args(
                            self.ticket,
                            &store,
                            self.result,
                            actor,
                            reason,
                            at_ms,
                        ),
                    };
                    let approve = CallIn {
                        statement: db.statement("approve")?,
                        args: &approval_args(
                            [ticket, epoch, result, attempt, evidence],
                            &Pass::NONE,
                        ),
                    };
                    review::commit_both(
                        db,
                        self.ticket,
                        actor,
                        first,
                        Some(waiver),
                        approve,
                        change,
                    )?
                }
            };
            if committed {
                return Ok(());
            }
        }
        Err(io::Error::from(io::ErrorKind::WouldBlock).into())
    }
}

/// Refuse a pass from before the replay merged a file by lines: it never
/// saw the text that would land.
pub(super) fn admit_pass(
    admission: &impl Reservations,
    path: &Path,
    token: &[u8; 32],
) -> Result<(), Failure> {
    let (ticket, selected, exact) = Ticket::load(admission, path, token, |db, _, lease| {
        let checks = lease.checks(db, token)?;
        Ok(standing::on_main(db, token, &checks)?.is_none())
    })?;
    if exact {
        return Ok(());
    }
    let merged = ticket.pair(selected)?.inspect(admission, |topic, onto| {
        topic.landing_trees(onto, ticket.through, &mut Vec::new())?;
        Ok(topic.merged_text())
    })?;
    if merged {
        return Err(Failure::MergeUnchecked);
    }
    Ok(())
}

pub(super) fn run(
    admission: &(impl Reservations + Sync),
    path: &Path,
    token: &[u8; 32],
    result: &str,
    intent: Intent<'_>,
) -> Result<(), Failure> {
    let (ticket, selected, (pass, exact, borne)) =
        Ticket::load(admission, path, token, |db, _, lease| {
            let checks = lease.checks(db, token)?;
            let pass = match intent {
                Intent::Approved(_) => checks.accepted(),
                Intent::Standing {
                    grouped: true,
                    full,
                    ..
                } => (checks.approval.is_none() && !checks.overridden).then_some(full),
                Intent::ApproveAndLand { full, record, .. }
                | Intent::Standing { full, record, .. } => (checks.approval.is_none()
                    && checks.admits(full, checks.record.as_ref().and(Some(record))))
                .then_some(full),
                Intent::OverrideAndLand { .. } => {
                    (checks.approval.is_none() && !checks.overridden).then_some(Pass::NONE)
                }
            }
            .ok_or(refs::Error::Stale)?;
            let exact = pass == Pass::NONE
                || matches!(intent, Intent::Standing { grouped: true, .. })
                || standing::on_main(db, token, &checks)?.is_none();
            let mut borne = false;
            db.query("borne", &[Arg::Value(Bytes(token))], |_| {
                borne = true;
                Ok(())
            })?;
            Ok((pass, exact, borne))
        })?;
    let pair = ticket.pair(selected)?;
    let format = pair.tip.format();
    let id = ticket.result;
    if Some(id) != Id::from_hex(format, result) {
        return Err(Failure::CandidateMismatch);
    }
    let change = Advance {
        ticket: token,
        result,
        pass,
        root: pair.target.digest,
        prior: pair.target.series,
    };
    let commit = |update| {
        connect(|db| {
            if db.ready.store_id != ticket.ready.store_id
                || db.ready.store_epoch != ticket.ready.store_epoch
            {
                return Err(refs::Error::Stale.into());
            }
            change.commit(db, update, intent)
        })
    };
    let start = pair.target.parts.len();
    // What goes on this candidate names the pack that its replay gives, so with
    // the pushed packs instead no index of theirs would hold any longer.
    if !borne
        && id == ticket.through
        && id == pair.submission.id
        && pair.submission.digest == pair.target.digest
        && pair.submission.parts.starts_with(&pair.target.parts)
        && pair.submission.bases.get(start) == Some(&pair.target.id)
    {
        // Its push was judged, but the machine may have less memory now.
        pair.objects
            .room(admission, &pair.submission, pair.tip)?
            .admit()?;
        let bytes = timed("promote", || {
            pair.objects
                .promote(admission, &pair.submission, pair.tip, start)
        })?;
        commit(Update::Inherit(pair.submission.series))?;
        if let Some(bytes) = bytes {
            pair.objects.cache_branch(MAIN, &bytes);
        }
        return Ok(());
    }
    let tip = td_git::Tip::from_ref(format, result, MAIN).ok_or_else(invalid)?;
    let who = td_git::object::Committer::parse(&ticket.who).ok_or_else(invalid)?;
    let mut data = Vec::new();
    let merged = pair.inspect(admission, |topic, onto| {
        topic.landing_bundle(onto, ticket.through, who, id, &mut data)?;
        Ok(topic.merged_text())
    })?;
    if merged && !exact {
        return Err(Failure::MergeUnchecked);
    }
    let mut buf = [0; 256];
    let header = pack::candidate_header(&mut buf, format, pair.target.id, id)?;
    let incoming = data.strip_prefix(header.as_bytes()).ok_or_else(invalid)?;
    let installed =
        pair.objects
            .receive_pack(admission, Some(&pair.target), MAIN, tip, incoming)?;
    drop(data);
    commit(Update::Installed(&installed.branch.1))?;
    if let Some(bytes) = installed.index {
        pair.objects.cache_branch(MAIN, &bytes);
    }
    Ok(())
}

/// Landings and the owner's moves of main, merged in generation order.
///
/// `landing-log REPO [AFTER]`, a page at a time: nothing is sent while a
/// snapshot is held, as a slow reader would pin it.
pub(super) fn history(
    admission: &impl Reservations,
    path: &Path,
    mut after: u64,
    mut out: impl Write,
) -> Result<(), Failure> {
    const PAGE: usize = 32;
    let line = |lines: &mut Vec<(u64, String)>, g: u64, args: std::fmt::Arguments<'_>| {
        let text = td_alloc::format_in(admission, args).map_err(|_| refs::Error::Allocation)?;
        td_alloc::push_in(admission, lines, (g, text)).map_err(|_| refs::Error::Allocation)?;
        Ok::<_, Failure>(())
    };
    loop {
        let (mut lines, bound) = connect(|db| {
            Objects::open(path, &db.ready.store_id, false)?;
            db.snapshot(|db| {
                current(db)?;
                let mut lines = Vec::new();
                let mut tickets = Vec::new();
                landings(db, after, |g, ticket, text| {
                    td_alloc::push_in(admission, &mut tickets, ticket)
                        .map_err(|_| refs::Error::Allocation)?;
                    line(&mut lines, g, text)
                })?;
                let landed = lines.len();
                for (ticket, (_, line)) in tickets.iter().zip(&mut lines) {
                    let mut by: Option<SmallText<64>> = None;
                    standing::landed(db, ticket, |landed| {
                        by = SmallText::copy(landed.actor);
                        Ok(())
                    })?;
                    let by = by.as_ref().map_or("-", |by| by.as_str());
                    for part in [" ", by] {
                        td_alloc::push_str_in(admission, line, part)
                            .map_err(|_| refs::Error::Allocation)?;
                    }
                }
                let last_landing = lines.last().map(|(g, _)| *g);
                db.query("main_sets_after", &[Arg::Value(Uint(after))], |r| {
                    let id = Id::Sha256(bytes(&r, 8)?);
                    let set = set_main::MainSet::parse(&r, 0)?;
                    line(
                        &mut lines,
                        set.generation,
                        format_args!(
                            "{} {id} {} set-main {} {} {} {} {} {}",
                            set.generation,
                            set.branch,
                            set.kind(),
                            set.actor,
                            set.old,
                            set.new,
                            set.at_ms,
                            set.reason
                        ),
                    )
                })?;
                let sets = lines.len().checked_sub(landed).ok_or_else(invalid)?;
                let last_set = lines.last().map(|(g, _)| *g).filter(|_| sets > 0);
                // A full page may continue past the other page's entries.
                let bound = [(landed, last_landing), (sets, last_set)]
                    .into_iter()
                    .filter_map(|(n, last)| last.filter(|_| n == PAGE))
                    .min();
                Ok((lines, bound))
            })
        })?;
        lines.sort_unstable_by_key(|(g, _)| *g);
        for (g, text) in &lines {
            if bound.is_none_or(|end| *g <= end) {
                writeln!(out, "{text}")?;
            }
        }
        match bound {
            Some(end) if end > after => after = end,
            Some(_) => return Err(invalid().into()),
            None => return Ok(out.flush()?),
        }
    }
}

fn landings(
    db: &mut Db<'_>,
    after: u64,
    mut line: impl FnMut(u64, [u8; 32], std::fmt::Arguments<'_>) -> Result<(), Failure>,
) -> Result<(), Failure> {
    db.query("landed_after", &[Arg::Value(Uint(after))], |r| {
        let (g, ticket) = (number(&r, 0)?, bytes(&r, 1)?);
        let pass = |n| match number(&r, n)? {
            0 => Ok(None),
            attempt => Ok::<_, Failure>(Some((attempt, bytes::<32>(&r, n + 1)?))),
        };
        let approved = Approved {
            full: pass(11)?,
            record: pass(13)?,
        };
        let mut buf = [0; 32];
        let reviewed = match (text(&r, 16)?, text(&r, 15)?) {
            ("filed", _) => format_into(&mut buf, format_args!("accepted:{}", number(&r, 17)?))
                .map_err(|_| invalid())?,
            ("unfiled", _) => "accepted:unfiled",
            ("open", _) => "accepted",
            (_, "passed") => "reviewed",
            (_, "none") => "unreviewed",
            (_, "wait") => "held",
            _ => "-",
        };
        line(
            g,
            ticket,
            format_args!(
                "{g} {} {} {}:{} {} {} {} {} {} {} {approved} {reviewed}",
                Id::Sha256(ticket),
                text(&r, 2)?,
                number(&r, 3)?,
                text(&r, 4)?,
                text(&r, 5)?,
                text(&r, 6)?,
                text(&r, 7)?,
                text(&r, 8)?,
                text(&r, 9)?,
                Id::Sha256(bytes(&r, 10)?),
            ),
        )
    })
}

/// The approved attempts in a landing-log line, before the word that says
/// how the landing stood to agents' reviews.
struct Approved {
    full: Option<(u64, [u8; 32])>,
    record: Option<(u64, [u8; 32])>,
}

impl std::fmt::Display for Approved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // An approval under an override binds no check result.
        match self.full {
            None => write!(f, "0 - override")?,
            Some((attempt, evidence)) => write!(f, "{attempt} {}", Id::Sha256(evidence))?,
        }
        if let Some((attempt, evidence)) = self.record {
            write!(f, " {attempt} {}", Id::Sha256(evidence))?;
        }
        Ok(())
    }
}

pub(super) fn bundle(
    admission: &(impl Reservations + Sync),
    path: &Path,
    ticket: &[u8; 32],
    expected: &str,
    mut out: impl Write,
) -> Result<(), Failure> {
    let (objects, head, tip) = materialize(admission, path, ticket, expected)?;
    let mut buf = [0; 128];
    objects.checked_snapshot(admission, &head, tip)?.export(
        tip.format(),
        &head,
        header(tip, &mut buf)?,
        &mut out,
    )
}

pub(super) fn header<'a>(tip: td_git::Tip<'_>, buf: &'a mut [u8]) -> Result<&'a [u8], Failure> {
    Ok(format_into(
        buf,
        format_args!(
            "# v3 git bundle\n@object-format={}\n{} {MAIN}\n\n",
            tip.format().name(),
            tip.id()
        ),
    )
    .map_err(|_| invalid())?
    .as_bytes())
}

fn materialize<'a>(
    admission: &(impl Reservations + Sync),
    path: &Path,
    ticket: &[u8; 32],
    expected: &'a str,
) -> Result<(Objects, Head, td_git::Tip<'a>), Failure> {
    let (objects, format, head) = connect(|db| {
        let objects = Objects::open(path, &db.ready.store_id, false)?;
        db.snapshot(|db| {
            let (format, _) = current(db)?;
            let mut at = None;
            db.query("landed", &[Arg::Value(Bytes(ticket))], |r| {
                at = Some(Historical::Landing(number(&r, 0)?));
                Ok(())
            })?;
            let at = at.ok_or(Failure::MissingLanding)?;
            let head = read_head(admission, db, format, MAIN, Some(at))?.ok_or_else(invalid)?;
            Ok((objects, format, head))
        })
    })?;
    if Some(head.id) != Id::from_hex(format, expected) {
        return Err(Failure::CandidateMismatch);
    }
    let tip = td_git::Tip::from_ref(format, expected, MAIN).ok_or_else(invalid)?;
    Ok((objects, head, tip))
}
