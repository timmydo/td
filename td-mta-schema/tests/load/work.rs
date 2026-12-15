//! The mixed workload: concurrent clients over the role sockets in
//! td-mta's proportions. JMAP readers (Email/query pages, Email/get
//! with a body read, Mailbox/get with counts, search, change pages), a
//! JMAP writer (flag batches, filings, destroys, sends), the receive
//! service (deliveries and their search preparation) and the relay
//! (claim, attempt, settle, retention).

use crate::conn::{connect, Conn, Fail, Log, Role};
use crate::gen::{self, Rng};
use crate::mail::{self, Shared};
use crate::stats::Stats;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db_client::schema::Schema;

pub struct Ctx<'a> {
    pub run: &'a Path,
    pub schema: &'a Schema<'a>,
    pub digest: [u8; 32],
    pub log: Arc<Log>,
    pub sh: &'a Shared,
    pub stats: &'a Stats,
    pub stop: &'a AtomicBool,
    pub failure: &'a Mutex<Option<String>>,
    pub budget: &'a Budget,
    /// Set just before the soak's kill: a client's lost server then
    /// ends it quietly. At any other time it is a failure.
    pub killing: &'a AtomicBool,
}

/// The pacing of each client, in milliseconds between operations.
#[derive(Clone, Copy)]
pub struct Mix {
    pub readers: usize,
    pub paced_receive: bool,
    pub reader_pause: u64,
    pub writer_pause: u64,
    pub receive_pause: u64,
    pub relay_pause: u64,
}

impl Ctx<'_> {
    pub fn conn(&self, role: Role) -> Result<Conn<'_>, Fail> {
        connect(
            self.run,
            role,
            self.schema,
            &self.digest,
            &self.log,
            self.budget,
        )
    }

    fn fail(&self, who: &str, e: Fail) {
        match e {
            Fail::Gone(_) if self.killing.load(Ordering::Acquire) => {}
            e => {
                if let Ok(mut f) = self.failure.lock() {
                    f.get_or_insert_with(|| format!("{who}: {e}"));
                }
                self.stop.store(true, Ordering::Relaxed);
            }
        }
    }

    fn pause(&self, r: &mut Rng, ms: u64) {
        let until = Instant::now() + Duration::from_millis(r.below(2 * ms + 1));
        self.wait_until(until);
    }

    fn wait_until(&self, until: Instant) {
        while Instant::now() < until && !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5).min(until - Instant::now()));
        }
    }
}

/// Run every client until `ctx.stop`: each returns at its first lost
/// connection in a soak, and at stop otherwise.
pub fn run(ctx: &Ctx<'_>, mix: Mix, seed: u64) {
    std::thread::scope(|sc| {
        for i in 0..mix.readers {
            sc.spawn(move || {
                if let Err(e) = reader(ctx, mix, gen::derive(seed, 10, i as u64)) {
                    ctx.fail("reader", e);
                }
            });
        }
        sc.spawn(move || {
            if let Err(e) = writer(ctx, mix, gen::derive(seed, 11, 0)) {
                ctx.fail("writer", e);
            }
        });
        sc.spawn(move || {
            if let Err(e) = receiver(ctx, mix, gen::derive(seed, 12, 0)) {
                ctx.fail("receive", e);
            }
        });
        sc.spawn(move || {
            if let Err(e) = relay(ctx, mix, gen::derive(seed, 13, 0)) {
                ctx.fail("relay", e);
            }
        });
    });
}

fn reader(ctx: &Ctx<'_>, mix: Mix, seed: u64) -> Result<(), Fail> {
    let mut r = Rng::new(seed);
    let mut c = ctx.conn(Role::Frontend)?;
    let terms = [gen::RARE, gen::COMMON, gen::ABSENT];
    while !ctx.stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let pick = r.below(100);
        let what = if pick < 30 {
            // Email/query: mostly the first page, some deeper.
            let pos = if r.chance(0.8) {
                0
            } else {
                r.below(2000) as usize
            };
            let mbox = if r.chance(0.85) {
                0
            } else {
                1 + r.below(6) as usize
            };
            c.begin()?;
            mail::email_query(&mut c, gen::mailbox(mbox), pos, 50)?;
            c.end()?;
            "Email/query"
        } else if pick < 60 {
            c.begin()?;
            let page = mail::email_query(
                &mut c,
                gen::mailbox(0),
                r.below(200) as usize,
                1 + r.below(30) as usize,
            )?;
            let ids: Vec<[u8; 16]> = page.iter().map(|(id, _)| *id).collect();
            let body = if r.chance(0.5) { 256 << 10 } else { 0 };
            mail::email_get(&mut c, ctx.sh, &ids, body)?;
            c.end()?;
            "Email/get"
        } else if pick < 75 {
            // The state Mailbox/get returns, and the counts.
            c.begin()?;
            c.rows("account_state", &[crate::conn::by(&gen::ACCOUNT)])?;
            mail::mailbox_get(&mut c)?;
            c.end()?;
            "Mailbox/get"
        } else if pick < 90 {
            c.begin()?;
            let seq = c
                .rows("account_state", &[crate::conn::by(&gen::ACCOUNT)])?
                .first()
                .and_then(|r| r.first())
                .map_or(0, |v| v.u());
            mail::changes(&mut c, seq.saturating_sub(1 + r.below(100)))?;
            c.end()?;
            "Email/changes"
        } else {
            c.begin()?;
            mail::search(&mut c, terms[r.below(3) as usize])?;
            c.end()?;
            "search"
        };
        ctx.stats.time(what, start.elapsed());
        ctx.pause(&mut r, mix.reader_pause);
    }
    Ok(())
}

fn writer(ctx: &Ctx<'_>, mix: Mix, seed: u64) -> Result<(), Fail> {
    let mut r = Rng::new(seed);
    let mut c = ctx.conn(Role::Frontend)?;
    while !ctx.stop.load(Ordering::Relaxed) {
        match r.below(100) {
            0..=59 => mail::flags(&mut c, ctx.sh, &mut r, ctx.stats)?,
            60..=69 => mail::file(&mut c, ctx.sh, &mut r, ctx.stats)?,
            70..=91 => mail::destroy(&mut c, ctx.sh, &mut r, ctx.stats)?,
            _ => mail::send(&mut c, ctx.sh, &mut r, ctx.stats)?,
        }
        ctx.pause(&mut r, mix.writer_pause);
    }
    Ok(())
}

fn receiver(ctx: &Ctx<'_>, mix: Mix, seed: u64) -> Result<(), Fail> {
    let mut r = Rng::new(seed);
    let mut c = ctx.conn(Role::Receive)?;
    let mut owner = ctx.conn(Role::Owner)?;
    while !ctx.stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        mail::receive(&mut c, &mut owner, ctx.sh, ctx.stats)?;
        if mix.paced_receive {
            ctx.wait_until(start + Duration::from_millis(mix.receive_pause));
        } else {
            ctx.pause(&mut r, mix.receive_pause);
        }
    }
    Ok(())
}

fn relay(ctx: &Ctx<'_>, mix: Mix, seed: u64) -> Result<(), Fail> {
    let mut r = Rng::new(seed);
    let mut c = ctx.conn(Role::Relay)?;
    let mut delivered = 0u64;
    while !ctx.stop.load(Ordering::Relaxed) {
        if mail::relay(&mut c, ctx.sh, ctx.stats)? {
            delivered += 1;
            // Exercise retirement even in a short smoke run.
            if delivered == 1 || delivered.is_multiple_of(8) {
                mail::retire(&mut c, ctx.sh, ctx.stats)?;
            }
        }
        ctx.pause(&mut r, mix.relay_pause);
    }
    Ok(())
}
