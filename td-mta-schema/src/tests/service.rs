//! Slice 4e's first part: ACME, service materials and their bindings,
//! the application log, maintenance entry, write_blob's derived rows
//! for publications without an email, and receive's notice, each held
//! to a model written from the PostgreSQL code it replaces.

use super::exec::*;
use super::hard::SEED2;
use super::statements::*;
use std::collections::BTreeMap;
use td_db_server::exec::Upload;

const SEED7: &str = "
command s7_install(epoch bytes(16)) for owner {
    insert store_identity (singleton, epoch) values (true, $epoch);
    insert runtime_barrier (singleton, blocked) values (true, false);
    insert application_log_state (singleton, next_id, window_ms, used,
            suppressed, evicted)
        values (true, 1, 0, 0, 0, 0);
}
command s7_sequence(account bytes(16), sequence u64) for owner {
    update accounts set sequence = $sequence where id = $account;
}
command s7_mailbox_changed(account bytes(16), id bytes(16), changed u64)
        for owner {
    update mailboxes set changed = $changed where account = $account and id = $id;
}
command s7_unbarrier() for owner {
    delete from runtime_barrier where singleton = true;
}
command s7_log_state(next u64, window time, used u16, suppressed u64,
                     evicted u64) for owner {
    update application_log_state set next_id = $next, window_ms = $window,
            used = $used, suppressed = $suppressed, evicted = $evicted
        where singleton = true;
}
command s7_log(slot u16, id u64, recorded time) for owner {
    insert application_logs (slot, id, recorded_ms, profile, event)
        values ($slot, $id, $recorded, 'old', 'seeded');
}
command s7_acme(slot u8, profile text(64), settings bytes(32), owner bytes(16),
                revision u64, lease time, state bytes(..32768)) for owner {
    insert acme_profiles (slot, profile, settings_hash, revision, owner,
            lease_until, state)
        values ($slot, $profile, $settings, $revision, $owner, $lease, $state);
}
command s7_material(id bytes(16), content blob) for owner {
    insert config_materials (id, kind, length, checksum, content)
        values ($id, 2, 4,
            x'5555555555555555555555555555555555555555555555555555555555555555',
            $content);
}
command s7_material_bindings(login text(64), version bytes(16),
                             ids [bytes(16); 1024]) for owner {
    for x in $ids {
        insert material_bindings (login, version_id, material_id)
            values ($login, $version, x);
    }
}
command s7_unbind(login text(64)) for owner {
    delete from material_bindings where login = $login limit 1024;
}
command s7_certificate_bindings(login text(64), version bytes(16),
                                profiles [text(64); 1024]) for owner {
    for p in $profiles {
        insert certificate_bindings (login, version_id, profile)
            values ($login, $version, p);
    }
}
query d7_acme() for owner {
    select slot, profile, settings_hash, revision, owner, lease_until, state,
        active_generation, chain, key
    from acme_profiles order by key limit 16
}
query d7_material_bindings() for owner {
    select login, version_id, material_id from material_bindings
    order by key limit 4096
}
query d7_certificate_bindings() for owner {
    select login, version_id, profile from certificate_bindings
    order by key limit 4096
}
query d7_logs() for owner {
    select slot, id, recorded_ms, profile, event from application_logs
    order by key limit 4096
}
query d7_log_state() for owner {
    select next_id, window_ms, used, suppressed, evicted
    from application_log_state where singleton = true
}
query d7_selection() for owner {
    select generation, version_id from config_selection where singleton = true
}
query d7_barrier() for owner {
    select blocked from runtime_barrier where singleton = true
}
";

const ACME: &str = "acme";
const EPOCH: u8 = 0xE0;

fn source() -> String {
    format!("{}{SEED}{SEED2}{SEED7}", crate::SCHEMA)
}

fn with_world(
    mib: u64,
    f: impl FnOnce(&mut Mta<'_>, &SDb<'_>, &mut Eng<'_>, &td_db::sim::SimClock),
) {
    let src = source();
    let sch = schema(&src);
    let p = plans(&sch);
    with_store(mib, |db, e, clock| {
        let cat = bootstrap(e, &sch);
        let mut m = Mta::new(&sch, &p, &cat);
        fixture(&mut m, db, e);
        ok(m.txn(e, OWNER, &[("s7_install", vec![a(id(EPOCH))])]));
        f(&mut m, db, e, clock);
    });
}

type Call = (&'static str, Vec<A>);

/// Move the store clock to `ms`, and the Txns' expiry with it.
fn set_clock(m: &mut Mta<'_>, clock: &td_db::sim::SimClock, ms: i64) {
    clock.set_wall_ms(ms);
    m.expires_ms = ms as u64 + 3_600_000;
}

fn acct() -> A {
    a(id(ACCOUNT))
}

fn blob_of(body: &[u8]) -> V {
    V::Blob(td_db::checksum::sha256(body))
}

/// A Txn whose calls may name the uploads of `bodies`.
fn txn_with(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    db: &SDb<'_>,
    role: &str,
    bodies: &[&[u8]],
    calls: &[Call],
) -> End {
    let tickets: Vec<_> = bodies.iter().map(|b| upload(db, b)).collect();
    let ups: Vec<Upload<'_>> = tickets
        .iter()
        .map(|tk| Upload {
            add: tk.add(),
            trigrams: None,
        })
        .collect();
    m.txn_op(e, role, [0; 16], calls, &ups)
}

/// Each case refuses as wanted and leaves `dumps` as they were.
fn refusals(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    db: &SDb<'_>,
    role: &str,
    bodies: &[&[u8]],
    dumps: &[(&str, Vec<A>)],
    cases: Vec<(&str, Vec<Call>, End)>,
) {
    let state = |m: &mut Mta<'_>, e: &Eng<'_>| -> Vec<Vec<Vec<V>>> {
        dumps.iter().map(|(n, a)| m.all(e, OWNER, n, a)).collect()
    };
    let before = state(m, e);
    for (what, calls, want) in cases {
        assert_eq!(txn_with(m, e, db, role, bodies, &calls), want, "{what}");
        assert_eq!(state(m, e), before, "{what}");
    }
}

fn refused(m: &Mta<'_>, call: u16, code: &str) -> End {
    End::Refused(call, m.code(code))
}

// ---- ACME ------------------------------------------------------------------

const SETTINGS: u8 = 0x5E;
const OTHER_SETTINGS: u8 = 0x5F;
const A_OWNER: u8 = 0xA1;
const B_OWNER: u8 = 0xB1;
const LEASE: i64 = 180_000;

/// An acme_profiles row as PostgreSQL holds it.
#[derive(Clone, Debug)]
struct Acme {
    slot: u64,
    profile: String,
    settings: u8,
    revision: u64,
    owner: u8,
    lease: i64,
    state: Vec<u8>,
    generation: u64,
    chain: Option<V>,
    key: Vec<u8>,
}

impl Acme {
    fn row(&self) -> Vec<V> {
        vec![
            V::U(self.slot),
            txt(&self.profile),
            bytes(self.settings, 32),
            V::U(self.revision),
            id(self.owner),
            V::T(self.lease),
            V::By(self.state.clone()),
            V::U(self.generation),
            self.chain.clone().unwrap_or(V::N),
            V::By(self.key.clone()),
        ]
    }
}

fn acme_rows(rows: &[Acme]) -> Vec<Vec<V>> {
    let mut out: Vec<Vec<V>> = rows.iter().map(Acme::row).collect();
    out.sort();
    out
}

/// claim(): the INSERT into the first free slot unless the profile
/// exists (ON CONFLICT(profile) DO NOTHING), then the UPDATE .. WHERE
/// settings_hash=$3 AND (owner=$2 OR lease_until<now) RETURNING
/// revision; no row is Conflict.
fn claim_model(
    rows: &mut Vec<Acme>,
    profile: &str,
    settings: u8,
    owner: u8,
    initial: &[u8],
    now: i64,
) -> Option<u64> {
    if !rows.iter().any(|r| r.profile == profile) {
        if let Some(slot) = (0..16).find(|s| !rows.iter().any(|r| r.slot == *s)) {
            rows.push(Acme {
                slot,
                profile: profile.to_string(),
                settings,
                revision: 1,
                owner,
                lease: now + LEASE,
                state: initial.to_vec(),
                generation: 0,
                chain: None,
                key: vec![],
            });
        }
    }
    let r = rows.iter_mut().find(|r| {
        r.profile == profile && r.settings == settings && (r.owner == owner || r.lease < now)
    })?;
    r.owner = owner;
    r.lease = now + LEASE;
    r.revision += 1;
    Some(r.revision)
}

fn claim_call(
    profile: &str,
    settings: u8,
    owner: u8,
    initial: &[u8],
    slot: Option<u64>,
    revision: Option<u64>,
) -> Call {
    (
        "acme_claim",
        vec![
            s(profile),
            a(bytes(settings, 32)),
            a(id(owner)),
            a(V::By(initial.to_vec())),
            slot.map_or(null(), u),
            revision.map_or(null(), u),
        ],
    )
}

/// The port of claim(): the snapshot's acme_profile and acme_slots
/// decide the slot or the revision, then one acme_claim.
fn claim_port(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    profile: &str,
    settings: u8,
    owner: u8,
    initial: &[u8],
) -> Option<u64> {
    let row = m.query(e, ACME, "acme_profile", &[s(profile)]);
    let (slot, revision) = match row.first() {
        Some(r) => (None, Some(r[2].u())),
        None => {
            let taken: Vec<u64> = m
                .query(e, OWNER, "acme_slots", &[])
                .iter()
                .map(|r| r[0].u())
                .collect();
            ((0..16).find(|x| !taken.contains(x)), None)
        }
    };
    // The owner makes a profile, by accepting the terms.
    let role = if slot.is_some() { OWNER } else { ACME };
    match m.txn(
        e,
        role,
        &[claim_call(
            profile, settings, owner, initial, slot, revision,
        )],
    ) {
        End::Committed(rows) => Some(rows[0][0].u()),
        End::Refused(0, code) if code == m.code("conflict") => None,
        other => panic!("{other:?}"),
    }
}

fn seed_acme(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    rows: &mut Vec<Acme>,
    slot: u64,
    profile: &str,
    owner: u8,
    lease: i64,
) {
    let r = Acme {
        slot,
        profile: profile.to_string(),
        settings: SETTINGS,
        revision: 5,
        owner,
        lease,
        state: vec![slot as u8 + 1; 40],
        generation: 0,
        chain: None,
        key: vec![],
    };
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s7_acme",
            vec![
                u(slot),
                s(profile),
                a(bytes(SETTINGS, 32)),
                a(id(owner)),
                u(5),
                t(lease),
                a(V::By(r.state.clone())),
            ],
        )],
    ));
    rows.push(r);
}

#[test]
fn acme_claims_are_postgres_s() {
    with_world(32, |m, db, e, clock| {
        let mut rows = vec![];
        seed_acme(m, e, &mut rows, 0, "alpha", A_OWNER, NOW + 1000);
        seed_acme(m, e, &mut rows, 2, "gamma", A_OWNER, NOW + 1000);
        let mut now = NOW;
        let step = |m: &mut Mta<'_>,
                    e: &mut Eng<'_>,
                    rows: &mut Vec<Acme>,
                    now: i64,
                    profile: &str,
                    settings: u8,
                    owner: u8,
                    want: Option<u64>| {
            // The widest state, inserted and claimed in one call.
            let initial = vec![0x11; 32_768];
            let model = claim_model(rows, profile, settings, owner, &initial, now);
            assert_eq!(model, want, "the model, {profile}");
            assert_eq!(
                claim_port(m, e, profile, settings, owner, &initial),
                model,
                "{profile}"
            );
            assert_eq!(
                m.query(e, OWNER, "d7_acme", &[]),
                acme_rows(rows),
                "{profile}"
            );
        };
        // A new profile takes the first free slot, 1, inserted at
        // revision 1 and claimed at 2; claimed again by its owner.
        step(m, e, &mut rows, now, "beta", SETTINGS, B_OWNER, Some(2));
        step(m, e, &mut rows, now, "beta", SETTINGS, B_OWNER, Some(3));
        // A profile read as new but created since, its slot (3) still
        // free: the profile guard alone refuses.
        // The free slot and an absent profile are not enough for the acme
        // login, which makes none.
        for (role, profile, code) in [(OWNER, "beta", "stale"), (ACME, "omega", "integrity")] {
            refusals(
                m,
                e,
                db,
                role,
                &[],
                &[("d7_acme", vec![])],
                vec![(
                    "a new profile",
                    vec![claim_call(profile, SETTINGS, B_OWNER, b"s", Some(3), None)],
                    refused(m, 0, code),
                )],
            );
        }
        // Another owner while the lease lives, and other settings.
        step(m, e, &mut rows, now, "alpha", SETTINGS, B_OWNER, None);
        step(m, e, &mut rows, now, "alpha", OTHER_SETTINGS, A_OWNER, None);
        // `lease_until<clock_timestamp()`: at the lease's end still
        // refused, a millisecond past it taken over.
        now = NOW + 1000;
        set_clock(m, clock, now);
        step(m, e, &mut rows, now, "alpha", SETTINGS, B_OWNER, None);
        now += 1;
        set_clock(m, clock, now);
        step(m, e, &mut rows, now, "alpha", SETTINGS, B_OWNER, Some(6));
        // Sixteen slots taken: a new profile inserts nothing.
        for slot in 3..16 {
            seed_acme(
                m,
                e,
                &mut rows,
                slot,
                &format!("p{slot:02}"),
                A_OWNER,
                now + 5,
            );
        }
        step(m, e, &mut rows, now, "delta", SETTINGS, B_OWNER, None);
        // The reads td-mta decides from.
        let slots: Vec<Vec<V>> = {
            let mut v: Vec<(u64, String)> =
                rows.iter().map(|r| (r.slot, r.profile.clone())).collect();
            v.sort();
            v.into_iter().map(|(s, p)| vec![V::U(s), txt(&p)]).collect()
        };
        assert_eq!(m.query(e, OWNER, "acme_slots", &[]), slots);
        let beta = rows.iter().find(|r| r.profile == "beta").unwrap();
        assert_eq!(
            m.query(e, ACME, "acme_profile", &[s("beta")]),
            [vec![
                V::U(1),
                bytes(SETTINGS, 32),
                V::U(3),
                id(B_OWNER),
                V::T(NOW + LEASE),
                V::By(beta.state.clone()),
                V::U(0),
            ]]
        );
        // The guards on the snapshot, each refused with nothing applied.
        let dumps = [("d7_acme", vec![])];
        let st = m.code("stale");
        let cases = vec![
            (
                "both a slot and a revision",
                vec![claim_call(
                    "beta",
                    SETTINGS,
                    B_OWNER,
                    b"s",
                    Some(1),
                    Some(3),
                )],
                refused(m, 0, "integrity"),
            ),
            (
                "an absent profile read as new, created since",
                vec![claim_call("beta", SETTINGS, B_OWNER, b"s", None, None)],
                End::Refused(0, st),
            ),
            (
                "the revision moved since",
                vec![claim_call("beta", SETTINGS, B_OWNER, b"s", None, Some(2))],
                End::Refused(0, st),
            ),
        ];
        refusals(m, e, db, ACME, &[], &dumps, cases);
        let taken = (
            "a new profile's slot taken since",
            vec![claim_call("omega", SETTINGS, B_OWNER, b"s", Some(0), None)],
            End::Refused(0, st),
        );
        refusals(m, e, db, OWNER, &[], &dumps, vec![taken]);
        // The revision as read claims.
        assert_eq!(
            ok(m.txn(
                e,
                ACME,
                &[claim_call("beta", SETTINGS, B_OWNER, b"s", None, Some(3))]
            )),
            [vec![V::U(4)]]
        );
    });
}

fn save_call(profile: &str, owner: u8, revision: u64, state: &[u8]) -> Call {
    (
        "acme_save",
        vec![
            s(profile),
            a(id(owner)),
            u(revision),
            a(V::By(state.to_vec())),
        ],
    )
}

fn publish_call(
    profile: &str,
    owner: u8,
    revision: u64,
    state: &[u8],
    chain: &[u8],
    key: &[u8],
) -> Call {
    (
        "acme_publish",
        vec![
            s(profile),
            a(id(owner)),
            u(revision),
            a(V::By(state.to_vec())),
            a(blob_of(chain)),
            a(V::By(key.to_vec())),
        ],
    )
}

/// Writer::save's UPDATE .. WHERE profile=$1 AND owner=$2 AND
/// revision=$3 AND lease_until>now: Some on a row changed.
fn save_model(
    rows: &mut [Acme],
    profile: &str,
    owner: u8,
    revision: u64,
    now: i64,
    state: &[u8],
    pair: Option<(V, Vec<u8>)>,
) -> Option<()> {
    let r = rows.iter_mut().find(|r| {
        r.profile == profile && r.owner == owner && r.revision == revision && r.lease > now
    })?;
    r.state = state.to_vec();
    r.revision += 1;
    if let Some((chain, key)) = pair {
        r.generation += 1;
        r.chain = Some(chain);
        r.key = key;
    }
    Some(())
}

#[test]
fn acme_saves_and_publishes_as_postgres_does() {
    with_world(32, |m, db, e, clock| {
        let mut rows = vec![];
        seed_acme(m, e, &mut rows, 0, "public", A_OWNER, NOW + 10);
        seed_acme(m, e, &mut rows, 3, "mail", A_OWNER, NOW + 10);
        let chain: &[u8] = b"-----BEGIN CERTIFICATE-----";
        let conflict = m.code("conflict");
        let run = |m: &mut Mta<'_>,
                   e: &mut Eng<'_>,
                   rows: &mut Vec<Acme>,
                   now: i64,
                   call: Call,
                   pair: Option<(V, Vec<u8>)>| {
            let (profile, owner, revision, state) = (
                match &call.1[0] {
                    A::V(V::S(p)) => p.clone(),
                    x => panic!("{x:?}"),
                },
                match &call.1[1] {
                    A::V(V::By(o)) => o[0],
                    x => panic!("{x:?}"),
                },
                match &call.1[2] {
                    A::V(V::U(r)) => *r,
                    x => panic!("{x:?}"),
                },
                match &call.1[3] {
                    A::V(V::By(s)) => s.clone(),
                    x => panic!("{x:?}"),
                },
            );
            let model = save_model(rows, &profile, owner, revision, now, &state, pair);
            let got = txn_with(m, e, db, ACME, &[chain], &[call]);
            match model {
                Some(()) => assert_eq!(got, End::Committed(vec![]), "{profile}"),
                None => assert_eq!(got, End::Refused(0, conflict), "{profile}"),
            }
            assert_eq!(
                m.query(e, OWNER, "d7_acme", &[]),
                acme_rows(rows),
                "{profile}"
            );
        };
        // The owner at its revision; another owner; another revision.
        run(
            m,
            e,
            &mut rows,
            NOW,
            save_call("public", A_OWNER, 5, b"second"),
            None,
        );
        run(
            m,
            e,
            &mut rows,
            NOW,
            save_call("public", B_OWNER, 6, b"third"),
            None,
        );
        run(
            m,
            e,
            &mut rows,
            NOW,
            save_call("public", A_OWNER, 5, b"third"),
            None,
        );
        // A pair: the generation, chain and key; then a second.
        let pair = || Some((blob_of(chain), b"key".to_vec()));
        run(
            m,
            e,
            &mut rows,
            NOW,
            publish_call("public", A_OWNER, 6, b"issued", chain, b"key"),
            pair(),
        );
        run(
            m,
            e,
            &mut rows,
            NOW,
            publish_call("public", A_OWNER, 7, b"renewed", chain, b"key"),
            pair(),
        );
        assert_eq!(rows[0].generation, 2);
        // The widest state, 32,768 bytes, and key, 1,024: rows past the
        // inline limit, in td-db's overflow pages.
        let wide: Vec<u8> = (0..32_768u32).map(|i| (i % 251) as u8).collect();
        let wide2: Vec<u8> = wide.iter().rev().copied().collect();
        let key = vec![0xAB; 1024];
        run(
            m,
            e,
            &mut rows,
            NOW,
            save_call("public", A_OWNER, 8, &wide),
            None,
        );
        run(
            m,
            e,
            &mut rows,
            NOW,
            publish_call("public", A_OWNER, 9, &wide2, chain, &key),
            Some((blob_of(chain), key.clone())),
        );
        assert_eq!((rows[0].revision, rows[0].state.len()), (10, 32_768));
        // `lease_until>clock_timestamp()`: a millisecond before its end
        // saved, at it refused.
        set_clock(m, clock, NOW + 9);
        run(
            m,
            e,
            &mut rows,
            NOW + 9,
            save_call("mail", A_OWNER, 5, b"late"),
            None,
        );
        set_clock(m, clock, NOW + 10);
        run(
            m,
            e,
            &mut rows,
            NOW + 10,
            save_call("mail", A_OWNER, 6, b"later"),
            None,
        );
        run(
            m,
            e,
            &mut rows,
            NOW + 10,
            publish_call("public", A_OWNER, 10, b"x", chain, b"key"),
            pair(),
        );
        // An empty key: the table's check refuses the pair (code 0).
        set_clock(m, clock, NOW);
        let before = m.query(e, OWNER, "d7_acme", &[]);
        assert_eq!(
            txn_with(
                m,
                e,
                db,
                ACME,
                &[chain],
                &[publish_call("public", A_OWNER, 10, b"x", chain, b"")]
            ),
            End::Refused(0, 0)
        );
        assert_eq!(m.query(e, OWNER, "d7_acme", &[]), before);
        // active(): only a published row; generations() every row in
        // profile order.
        assert_eq!(
            m.query(e, OWNER, "acme_active", &[s("mail")]),
            Vec::<Vec<V>>::new()
        );
        assert_eq!(
            m.query(e, OWNER, "acme_active", &[s("public")]),
            [vec![
                V::U(3),
                blob_of(chain),
                V::By(vec![0xAB; 1024]),
                bytes(SETTINGS, 32)
            ]]
        );
        assert_eq!(
            m.query(e, OWNER, "acme_generations", &[]),
            [vec![txt("mail"), V::U(0)], vec![txt("public"), V::U(3)]]
        );
    });
}

// ---- service materials -----------------------------------------------------

const LOGINS: &[(&str, &str)] = &[
    ("frontend", "td_mta_frontend"),
    ("receive", "td_mta_receive"),
    ("relay", "td_mta_relay"),
];
const OLD_VERSION: u8 = 0x71;

fn bind_materials(m: &mut Mta<'_>, e: &mut Eng<'_>, login: &str, version: u8, ids: A) {
    ok(m.txn(
        e,
        OWNER,
        &[("s7_material_bindings", vec![s(login), a(id(version)), ids])],
    ));
}

fn bind_certificates(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    login: &str,
    version: u8,
    profiles: &[String],
) {
    let profiles = A::Arr(profiles.iter().map(|p| txt(p)).collect());
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s7_certificate_bindings",
            vec![s(login), a(id(version)), profiles],
        )],
    ));
}

#[test]
fn a_service_reads_its_own_bindings_as_the_views_did() {
    with_world(32, |m, db, e, _| {
        // Materials 0x91.. each bound to one login at the selected
        // version 0x70; 0x9F bound to relay at an old version.
        let content: &[u8] = b"pem!";
        let tk = upload(db, content);
        let up = [Upload {
            add: tk.add(),
            trigrams: None,
        }];
        let calls: Vec<Call> = (0x91..=0x95)
            .chain([0x9F])
            .map(|n| ("s7_material", vec![a(id(n)), a(blob_of(content))]))
            .collect();
        ok(m.txn_op(e, OWNER, [0; 16], &calls, &up));
        let mut bound: Vec<(&str, u8, u8)> = vec![];
        for (i, (_, login)) in LOGINS.iter().enumerate() {
            let n = 0x91 + i as u8;
            bind_materials(m, e, login, VERSION, ids(&[n]));
            bound.push((login, VERSION, n));
        }
        bind_materials(m, e, "td_mta_relay", VERSION, ids(&[0x95]));
        bound.push(("td_mta_relay", VERSION, 0x95));
        bind_materials(m, e, "td_mta_relay", OLD_VERSION, ids(&[0x9F]));
        bound.push(("td_mta_relay", OLD_VERSION, 0x9F));
        // Certificates: public2 and legacy2 published, staged not;
        // public2 bound to frontend and relay, staged to frontend,
        // legacy2 to frontend at the old version.
        let chain: &[u8] = b"chain";
        let mut certs = vec![];
        for (slot, profile) in [(4u64, "public2"), (5, "legacy2"), (6, "staged")] {
            seed_acme(m, e, &mut certs, slot, profile, A_OWNER, NOW + 100);
        }
        for profile in ["public2", "legacy2"] {
            ok(txn_with(
                m,
                e,
                db,
                ACME,
                &[chain],
                &[publish_call(profile, A_OWNER, 5, b"s", chain, b"key")],
            ));
        }
        let mut cbound: Vec<(&str, u8, &str)> = vec![];
        for (login, version, profile) in [
            ("td_mta_frontend", VERSION, "public2"),
            ("td_mta_frontend", VERSION, "staged"),
            ("td_mta_relay", VERSION, "public2"),
            ("td_mta_frontend", OLD_VERSION, "legacy2"),
        ] {
            bind_certificates(m, e, login, version, &[profile.to_string()]);
            cbound.push((login, version, profile));
        }
        let mut generation = |p: &str| -> u64 {
            m.query(e, OWNER, "acme_active", &[s(p)])
                .first()
                .map_or(0, |r| r[0].u())
        };
        let gens: BTreeMap<&str, u64> = ["public2", "staged", "legacy2"]
            .iter()
            .map(|p| (*p, generation(p)))
            .collect();
        assert_eq!(gens["public2"], 1);
        assert_eq!(gens["staged"], 0);
        // The views' model: a login's bindings at the selected version,
        // and for certificates the profile's row with active_generation>0.
        for (role, login) in LOGINS {
            // Only the relay reads materials, and only the others certificates.
            let materials = (0x91..=0x95).chain([0x9F]);
            for n in materials.filter(|_| *role == "relay") {
                let want: Vec<Vec<V>> = if bound.contains(&(login, VERSION, n)) {
                    vec![vec![V::U(2), V::U(4), bytes(0x55, 32), blob_of(content)]]
                } else {
                    vec![]
                };
                assert_eq!(
                    m.query(e, role, "service_material", &[a(id(n))]),
                    want,
                    "{role} {n:x}"
                );
            }
            if *role == "relay" {
                continue;
            }
            let mut listed = vec![];
            for p in ["public2", "staged", "legacy2", "absent"] {
                let visible =
                    cbound.contains(&(login, VERSION, p)) && gens.get(p).copied().unwrap_or(0) > 0;
                let want: Vec<Vec<V>> = if visible {
                    listed.push(vec![txt(p), V::U(gens[p])]);
                    vec![vec![
                        V::U(gens[p]),
                        blob_of(chain),
                        V::By(b"key".to_vec()),
                        bytes(SETTINGS, 32),
                    ]]
                } else {
                    vec![]
                };
                assert_eq!(
                    m.query(e, role, "service_certificate", &[s(p)]),
                    want,
                    "{role} {p}"
                );
            }
            listed.sort();
            assert_eq!(
                m.query(e, role, "service_certificate_generations", &[]),
                listed,
                "{role}"
            );
        }
        // The frontend sees public2 alone. What another login has, receive does
        // not see.
        assert_eq!(
            m.query(e, "receive", "service_certificate_generations", &[]),
            Vec::<Vec<V>>::new()
        );
    });
}

fn clear_call(generation: u64, version: u8) -> Call {
    clear_in(generation, version, EPOCH)
}

fn clear_in(generation: u64, version: u8, epoch: u8) -> Call {
    (
        "bindings_clear",
        vec![u(generation), a(id(version)), a(id(epoch))],
    )
}

fn materials_call(version: u8, login: &str, ids: A) -> Call {
    ("material_bindings_add", vec![a(id(version)), s(login), ids])
}

fn certificates_call(version: u8, login: &str, profiles: &[&str]) -> Call {
    (
        "certificate_bindings_add",
        vec![
            a(id(version)),
            s(login),
            A::Arr(profiles.iter().map(|p| txt(p)).collect()),
        ],
    )
}

/// 16-byte ids from a number: two big-endian bytes, then `tag`.
fn nid(n: u16, tag: u8) -> V {
    let mut v = vec![tag; 16];
    v[0] = (n >> 8) as u8;
    v[1] = n as u8;
    V::By(v)
}

#[test]
fn a_secret_goes_with_its_last_binding() {
    with_world(48, |m, db, e, _| {
        let secrets = 0x91..=0x95u8;
        for n in secrets.clone() {
            let add = ("s7_material", vec![a(id(n)), a(blob_of(b"pass"))]);
            ok(txn_with(m, e, db, OWNER, &[b"pass"], &[add]));
        }
        let left = |m: &mut Mta<'_>, e: &mut Eng<'_>| {
            let known = secrets.clone();
            known
                .filter(|n| m.query(e, OWNER, "material", &[a(id(*n))]).len() == 1)
                .collect::<Vec<_>>()
        };
        ok(m.txn(
            e,
            OWNER,
            &[
                clear_call(1, VERSION),
                materials_call(VERSION, "td_mta_frontend", ids(&[0x92])),
                materials_call(VERSION, "td_mta_relay", ids(&[0x92, 0x94])),
                ("materials_prune", vec![]),
            ],
        ));
        assert_eq!(left(m, e), [0x92, 0x94]);
        ok(m.txn(
            e,
            OWNER,
            &[clear_call(1, VERSION), ("materials_prune", vec![])],
        ));
        assert_eq!(left(m, e), [0u8; 0]);
    });
}

#[test]
fn bindings_are_replaced_as_publish_bindings_replaces_them() {
    with_world(48, |m, db, e, _| {
        // At the bounds: 179 materials and 16 certificates a login.
        for (_, login) in LOGINS {
            bind_materials(
                m,
                e,
                login,
                VERSION,
                A::Arr((0..179).map(|n| nid(n, 0x40)).collect()),
            );
            let profiles: Vec<String> = (0..16).map(|n| format!("p{n}")).collect();
            bind_certificates(m, e, login, VERSION, &profiles);
        }
        assert_eq!(m.all(e, OWNER, "d7_material_bindings", &[]).len(), 537);
        let dumps = [
            ("d7_material_bindings", vec![]),
            ("d7_certificate_bindings", vec![]),
        ];
        let cases = vec![
            (
                "another epoch with the same generation and version",
                vec![clear_in(1, VERSION, EPOCH + 1)],
                refused(m, 0, "epoch"),
            ),
            (
                "another generation",
                vec![clear_call(2, VERSION)],
                refused(m, 0, "conflict"),
            ),
            (
                "another version",
                vec![clear_call(1, OLD_VERSION)],
                refused(m, 0, "conflict"),
            ),
            (
                "materials of a version not selected",
                vec![
                    clear_call(1, VERSION),
                    materials_call(OLD_VERSION, "td_mta_relay", ids(&[1])),
                ],
                refused(m, 1, "conflict"),
            ),
            (
                "materials of another login",
                vec![
                    clear_call(1, VERSION),
                    materials_call(VERSION, "td_mta_acme", ids(&[1])),
                ],
                refused(m, 1, "integrity"),
            ),
            (
                "certificates of another login",
                vec![
                    clear_call(1, VERSION),
                    certificates_call(VERSION, "td_mta", &["public"]),
                ],
                refused(m, 1, "integrity"),
            ),
            (
                "certificates of a version not selected",
                vec![
                    clear_call(1, VERSION),
                    certificates_call(OLD_VERSION, "td_mta_frontend", &["public"]),
                ],
                refused(m, 1, "conflict"),
            ),
            (
                "a material twice",
                vec![
                    clear_call(1, VERSION),
                    materials_call(VERSION, "td_mta_relay", ids(&[1, 1])),
                ],
                End::Refused(1, 0),
            ),
            (
                "bindings added without the clear",
                vec![materials_call(
                    VERSION,
                    "td_mta_relay",
                    A::Arr(vec![nid(0, 0x40)]),
                )],
                End::Refused(0, 0),
            ),
        ];
        refusals(m, e, db, OWNER, &[], &dumps, cases);
        // The whole replacement: 537 and 48 gone, the new set written.
        ok(m.txn(
            e,
            OWNER,
            &[
                clear_call(1, VERSION),
                materials_call(VERSION, "td_mta_frontend", ids(&[1, 2])),
                materials_call(VERSION, "td_mta_relay", ids(&[3])),
                certificates_call(VERSION, "td_mta_relay", &["public"]),
            ],
        ));
        let v = id(VERSION);
        assert_eq!(
            m.all(e, OWNER, "d7_material_bindings", &[]),
            [
                vec![txt("td_mta_frontend"), v.clone(), id(1)],
                vec![txt("td_mta_frontend"), v.clone(), id(2)],
                vec![txt("td_mta_relay"), v.clone(), id(3)],
            ]
        );
        assert_eq!(
            m.all(e, OWNER, "d7_certificate_bindings", &[]),
            [vec![txt("td_mta_relay"), v.clone(), txt("public")]]
        );
        // replace_if_installed in selection_publish's Txn: the clear
        // names the generation the publication made, the old one is
        // Conflict and undoes the publication.
        ok(txn_with(
            m,
            e,
            db,
            OWNER,
            &[b"v2"],
            &[(
                "config_version_add",
                vec![
                    a(id(OLD_VERSION)),
                    u(2),
                    a(bytes(0xC2, 32)),
                    a(blob_of(b"v2")),
                    a(id(EPOCH)),
                ],
            )],
        ));
        let publish: Call = (
            "selection_publish",
            vec![
                a(id(0x51)),
                a(bytes(0xD5, 32)),
                u(1),
                a(id(OLD_VERSION)),
                a(bytes(0xC2, 32)),
                a(id(EPOCH)),
            ],
        );
        let mut with_selection = dumps.to_vec();
        with_selection.push(("d7_selection", vec![]));
        let cases = vec![
            (
                "another epoch after publication",
                vec![publish.clone(), clear_in(2, OLD_VERSION, EPOCH + 1)],
                refused(m, 1, "epoch"),
            ),
            (
                "the generation the publication replaced",
                vec![publish.clone(), clear_call(1, VERSION)],
                refused(m, 1, "conflict"),
            ),
        ];
        refusals(m, e, db, OWNER, &[], &with_selection, cases);
        ok(m.txn(
            e,
            OWNER,
            &[
                publish,
                clear_call(2, OLD_VERSION),
                materials_call(OLD_VERSION, "td_mta_relay", ids(&[7])),
            ],
        ));
        assert_eq!(
            m.all(e, OWNER, "d7_material_bindings", &[]),
            [vec![txt("td_mta_relay"), id(OLD_VERSION), id(7)]]
        );
        assert_eq!(
            m.all(e, OWNER, "d7_certificate_bindings", &[]),
            Vec::<Vec<V>>::new()
        );
        // At the bound exactly the clear takes every row; one past it
        // is left, Integrity, nothing applied.
        bind_materials(
            m,
            e,
            "x",
            VERSION,
            A::Arr((0..536).map(|n| nid(n, 0x41)).collect()),
        );
        assert_eq!(m.all(e, OWNER, "d7_material_bindings", &[]).len(), 537);
        ok(m.txn(e, OWNER, &[clear_call(2, OLD_VERSION)]));
        assert_eq!(
            m.all(e, OWNER, "d7_material_bindings", &[]),
            Vec::<Vec<V>>::new()
        );
        bind_materials(
            m,
            e,
            "x",
            VERSION,
            A::Arr((0..538).map(|n| nid(n, 0x41)).collect()),
        );
        let cases = vec![(
            "538 materials",
            vec![clear_call(2, OLD_VERSION)],
            refused(m, 0, "integrity"),
        )];
        refusals(m, e, db, OWNER, &[], &dumps, cases);
        ok(m.txn(e, OWNER, &[("s7_unbind", vec![s("x")])]));
        let profiles: Vec<String> = (0..48).map(|n| format!("q{n}")).collect();
        bind_certificates(m, e, "x", VERSION, &profiles);
        ok(m.txn(e, OWNER, &[clear_call(2, OLD_VERSION)]));
        assert_eq!(
            m.all(e, OWNER, "d7_certificate_bindings", &[]),
            Vec::<Vec<V>>::new()
        );
        let profiles: Vec<String> = (0..49).map(|n| format!("q{n}")).collect();
        bind_certificates(m, e, "x", VERSION, &profiles);
        let cases = vec![(
            "49 certificates",
            vec![clear_call(2, OLD_VERSION)],
            refused(m, 0, "integrity"),
        )];
        refusals(m, e, db, OWNER, &[], &dumps, cases);
    });
}

// ---- the application log ---------------------------------------------------

const RETENTION: i64 = 30 * 24 * 60 * 60 * 1000;
/// A clock past the retention, so a row may be older than it.
const LATER: i64 = RETENTION + 10_000_000;

#[derive(Clone, Debug, PartialEq)]
struct LogState {
    next: u64,
    window: i64,
    used: u64,
    suppressed: u64,
    evicted: u64,
}

impl LogState {
    fn row(&self) -> Vec<V> {
        vec![
            V::U(self.next),
            V::T(self.window),
            V::U(self.used),
            V::U(self.suppressed),
            V::U(self.evicted),
        ]
    }
}

/// application_logs by slot: (id, recorded_ms, profile, event).
type Logs = BTreeMap<u64, (u64, i64, String, String)>;

fn log_rows(logs: &Logs) -> Vec<Vec<V>> {
    logs.iter()
        .map(|(slot, (id, at, p, ev))| vec![V::U(*slot), V::U(*id), V::T(*at), txt(p), txt(ev)])
        .collect()
}

/// postgres_logs::write over the model (the 96 MiB pause has no
/// counterpart, gap 26): the window, the count, retention, the
/// replaced slots, the upsert and the state. Written's stored and
/// suppressed.
fn write_model(
    st: &mut LogState,
    logs: &mut Logs,
    now: i64,
    profile: &str,
    events: &[String],
) -> (u64, u64) {
    let now = now.max(st.window);
    let (window, used) = if now.saturating_sub(st.window) >= 60_000 {
        (now, 0)
    } else {
        (st.window, st.used)
    };
    let count = events.len().min((600 - used) as usize);
    let lost = events.len() - count;
    let cutoff = now.saturating_sub(RETENTION);
    let mut old: Vec<(i64, u64)> = logs
        .iter()
        .filter(|(_, r)| r.1 < cutoff)
        .map(|(slot, r)| (r.1, *slot))
        .collect();
    old.sort();
    for (_, slot) in old.into_iter().take(1024) {
        logs.remove(&slot);
    }
    let mut replaced = 0u64;
    for (n, event) in events.iter().take(count).enumerate() {
        let id = st.next + n as u64;
        let slot = id % 65536;
        if logs.contains_key(&slot) {
            replaced += 1;
        }
        logs.insert(slot, (id, now, profile.to_string(), event.clone()));
    }
    st.next += count as u64;
    st.window = window;
    st.used = used + count as u64;
    st.suppressed = st.suppressed.saturating_add(lost as u64);
    st.evicted = st.evicted.saturating_add(replaced);
    (count as u64, lost as u64)
}

/// An append's commit: each log_record returns whether it stored its
/// event, the stored ones first.
fn outcome(stored: u64, suppressed: u64) -> End {
    let mut rows = vec![vec![V::B(true)]; stored as usize];
    rows.extend(vec![vec![V::B(false)]; suppressed as usize]);
    End::Committed(rows)
}

/// td-mta's Written from the commit: the records that returned true
/// stored, the rest suppressed.
fn written(end: &End) -> (u64, u64) {
    match end {
        End::Committed(rows) => {
            let stored = rows.iter().filter(|r| r[0] == V::B(true)).count() as u64;
            (stored, rows.len() as u64 - stored)
        }
        other => panic!("{other:?}"),
    }
}

/// The port of append(): log_state in the snapshot, then log_sweep and
/// a log_record an event, each id the snapshot's next_id plus its
/// position and its slot that id modulo 65,536.
fn append_calls(next: u64, profile: &str, events: &[String]) -> Vec<Call> {
    let mut calls: Vec<Call> = vec![("log_sweep", vec![])];
    for (n, event) in events.iter().enumerate() {
        let id = next + n as u64;
        calls.push((
            "log_record",
            vec![u(id), u(id % 65536), s(profile), s(event)],
        ));
    }
    calls
}

fn append_port(
    m: &mut Mta<'_>,
    e: &mut Eng<'_>,
    role: &str,
    profile: &str,
    events: &[String],
) -> End {
    let next = m.query(e, role, "log_state", &[])[0][0].u();
    m.txn(e, role, &append_calls(next, profile, events))
}

fn set_log_state(m: &mut Mta<'_>, e: &mut Eng<'_>, st: &LogState) {
    ok(m.txn(
        e,
        OWNER,
        &[(
            "s7_log_state",
            vec![
                u(st.next),
                t(st.window),
                u(st.used),
                u(st.suppressed),
                u(st.evicted),
            ],
        )],
    ));
}

/// Seed rows (slot, id, recorded), 500 a Txn.
fn seed_logs(m: &mut Mta<'_>, e: &mut Eng<'_>, logs: &mut Logs, rows: &[(u64, u64, i64)]) {
    for chunk in rows.chunks(500) {
        let calls: Vec<Call> = chunk
            .iter()
            .map(|(slot, id, at)| ("s7_log", vec![u(*slot), u(*id), t(*at)]))
            .collect();
        ok(m.txn(e, OWNER, &calls));
        for (slot, id, at) in chunk {
            logs.insert(*slot, (*id, *at, "old".into(), "seeded".into()));
        }
    }
}

fn events(n: usize, tag: &str) -> Vec<String> {
    (0..n).map(|i| format!("{tag} event {i}")).collect()
}

fn check_log(m: &mut Mta<'_>, e: &Eng<'_>, st: &LogState, logs: &Logs, what: &str) {
    assert_eq!(m.query(e, OWNER, "d7_log_state", &[]), [st.row()], "{what}");
    assert_eq!(m.all(e, OWNER, "d7_logs", &[]), log_rows(logs), "{what}");
}

/// Compare every row through the production id index. The test
/// dump query stops at 4,096 rows.
fn check_log_pages(m: &mut Mta<'_>, e: &Eng<'_>, logs: &Logs) {
    let mut expected: Vec<_> = logs.values().collect();
    expected.sort_unstable_by_key(|r| r.0);
    let mut before = u64::MAX;
    while !expected.is_empty() {
        let page = m.query(e, OWNER, "log_page", &[u(before)]);
        assert_eq!(page.len(), expected.len().min(100));
        for row in page {
            let (id, at, profile, event) = expected.pop().unwrap();
            assert_eq!(row, [V::U(*id), V::T(*at), txt(profile), txt(event)]);
            before = *id;
        }
    }
    assert!(m.query(e, OWNER, "log_page", &[u(before)]).is_empty());
}

#[test]
fn sustained_logs_cross_the_ring_and_drain() {
    with_world(128, |m, _, e, clock| {
        let mut st = LogState {
            next: 1,
            window: 0,
            used: 0,
            suppressed: 0,
            evicted: 0,
        };
        let mut logs = Logs::new();
        let batch = events(301, "traffic");
        let append = |m: &mut Mta<'_>,
                      e: &mut Eng<'_>,
                      at: i64,
                      batch: &[String],
                      st: &mut LogState,
                      logs: &mut Logs| {
            set_clock(m, clock, at);
            let (stored, suppressed) = write_model(st, logs, at, FRONTEND, batch);
            assert_eq!(
                append_port(m, e, FRONTEND, FRONTEND, batch),
                outcome(stored, suppressed)
            );
            assert_eq!(m.query(e, OWNER, "d7_log_state", &[]), [st.row()]);
        };
        // Each new minute accepts writes again. Overwrite 464 slots.
        for minute in 0..110 {
            let at = LATER + minute * 60_000;
            append(m, e, at, &batch, &mut st, &mut logs);
            append(m, e, at + 59_999, &batch, &mut st, &mut logs);
        }
        assert_eq!((st.evicted, st.suppressed), (464, 220));
        assert_eq!(logs.len(), 65_536);
        check_log_pages(m, e, &logs);
        // Expire the full ring. Regular appends also sweep the
        // backlog, 1,024 at a time, without dropping fresh events.
        let at = LATER + 110 * 60_000 + RETENTION;
        append(m, e, at, &batch[..1], &mut st, &mut logs);
        assert_eq!(logs.len(), 65_536 - 1024 + 1);
        check_log_pages(m, e, &logs);
        for _ in 1..64 {
            append(m, e, at, &batch[..1], &mut st, &mut logs);
        }
        assert_eq!(logs.len(), 64);
        check_log(m, e, &st, &logs, "ring drained under traffic");
    });
}

#[test]
fn log_appends_write_what_postgres_writes() {
    with_world(48, |m, _db, e, clock| {
        set_clock(m, clock, LATER);
        let mut st = LogState {
            next: 1,
            window: 0,
            used: 0,
            suppressed: 0,
            evicted: 0,
        };
        let mut logs = Logs::new();
        let run = |m: &mut Mta<'_>,
                   e: &mut Eng<'_>,
                   st: &mut LogState,
                   logs: &mut Logs,
                   now: i64,
                   role: &str,
                   evs: Vec<String>,
                   what: &str| {
            let (stored, suppressed) = write_model(st, logs, now, role, &evs);
            let got = append_port(m, e, role, role, &evs);
            assert_eq!(got, outcome(stored, suppressed), "{what}");
            assert_eq!(written(&got), (stored, suppressed), "{what}");
            check_log(m, e, st, logs, what);
        };
        // A fresh state: three stored at ids and slots 1 to 3, the window
        // restarted at the clock (0 is 60 s past).
        run(
            m,
            e,
            &mut st,
            &mut logs,
            LATER,
            "frontend",
            events(3, "a"),
            "fresh",
        );
        // 599 used, the window 59,999 ms old: one stored, two suppressed.
        st = LogState {
            window: LATER - 59_999,
            used: 599,
            ..st.clone()
        };
        set_log_state(m, e, &st);
        run(
            m,
            e,
            &mut st,
            &mut logs,
            LATER,
            "relay",
            events(3, "b"),
            "the minute's last",
        );
        // 60,000 ms old: the window restarts and all three are stored.
        st = LogState {
            window: LATER - 60_000,
            used: 599,
            ..st.clone()
        };
        set_log_state(m, e, &st);
        run(
            m,
            e,
            &mut st,
            &mut logs,
            LATER,
            "receive",
            events(3, "c"),
            "a new minute",
        );
        assert_eq!(st.used, 3);
        // The minute full: both suppressed, `suppressed` saturating.
        st = LogState {
            window: LATER,
            used: 600,
            suppressed: u64::MAX - 1,
            ..st.clone()
        };
        set_log_state(m, e, &st);
        run(
            m,
            e,
            &mut st,
            &mut logs,
            LATER,
            "relay",
            events(2, "d"),
            "suppressed",
        );
        assert_eq!(st.suppressed, u64::MAX);
        // A slot reused: next_id 2 * 65,536 + 9 lands on slot 9's
        // occupant, replaced and counted; `evicted` saturating.
        seed_logs(m, e, &mut logs, &[(9, 9, LATER - 5), (10, 10, LATER - 5)]);
        st = LogState {
            next: 2 * 65536 + 9,
            window: LATER,
            used: 0,
            suppressed: 0,
            evicted: u64::MAX - 1,
        };
        set_log_state(m, e, &st);
        run(
            m,
            e,
            &mut st,
            &mut logs,
            LATER,
            "owner",
            events(3, "e"),
            "evicted",
        );
        assert_eq!(st.evicted, u64::MAX);
        // An empty batch: the sweep and the window alone, the window
        // kept at 59,999 ms and restarted at 60,000.
        for (age, restarted) in [(59_999, false), (60_000, true)] {
            st.window = LATER - age;
            st.used = 9;
            set_log_state(m, e, &st);
            write_model(&mut st, &mut logs, LATER, "frontend", &[]);
            ok(m.txn(e, FRONTEND, &[("log_sweep", vec![])]));
            check_log(m, e, &st, &logs, "an empty batch");
            assert_eq!(st.used == 0, restarted);
        }
        // log_record holds the window itself, without a sweep before
        // it: a full minute 59,999 ms old suppresses, 60,000 restarts.
        for (age, stored) in [(59_999, false), (60_000, true)] {
            st.window = LATER - age;
            st.used = 600;
            set_log_state(m, e, &st);
            let evs = events(1, "w");
            let next = st.next;
            let (count, lost) = write_model(&mut st, &mut logs, LATER, "relay", &evs);
            let record = append_calls(next, "relay", &evs).remove(1);
            assert_eq!(m.txn(e, RELAY, &[record]), outcome(count, lost));
            check_log(m, e, &st, &logs, "a record alone");
            assert_eq!(st.next > next, stored);
        }
        // A snapshot's next_id moved by another append: stale, nothing
        // applied, then the new snapshot's append commits.
        let stale_calls = append_calls(st.next, "frontend", &events(2, "f"));
        run(
            m,
            e,
            &mut st,
            &mut logs,
            LATER,
            "frontend",
            events(1, "g"),
            "the other append",
        );
        let before = (
            m.query(e, OWNER, "d7_log_state", &[]),
            m.all(e, OWNER, "d7_logs", &[]),
        );
        assert_eq!(m.txn(e, FRONTEND, &stale_calls), refused(m, 1, "stale"));
        assert_eq!(
            (
                m.query(e, OWNER, "d7_log_state", &[]),
                m.all(e, OWNER, "d7_logs", &[])
            ),
            before
        );
        // A stored event's id out of turn (the second named as the
        // first): stale at its call, the first undone.
        let mut skewed = append_calls(st.next, "frontend", &events(2, "h"));
        skewed[2] = (
            "log_record",
            vec![u(st.next), u(st.next % 65536), s("frontend"), s("h")],
        );
        assert_eq!(m.txn(e, FRONTEND, &skewed), refused(m, 2, "stale"));
        assert_eq!(
            (
                m.query(e, OWNER, "d7_log_state", &[]),
                m.all(e, OWNER, "d7_logs", &[])
            ),
            before
        );
        // The commit decides, not the snapshot: another append fills
        // the minute after a snapshot at 598 used, so all three are
        // suppressed (no id is checked), and td-mta counts what the
        // calls return.
        st.window = LATER;
        st.used = 598;
        set_log_state(m, e, &st);
        let snapshot = m.query(e, FRONTEND, "log_state", &[])[0][0].u();
        run(
            m,
            e,
            &mut st,
            &mut logs,
            LATER,
            "relay",
            events(2, "i"),
            "the other append",
        );
        let evs = events(3, "j");
        let model = write_model(&mut st, &mut logs, LATER, "frontend", &evs);
        assert_eq!(model, (0, 3));
        let got = m.txn(e, FRONTEND, &append_calls(snapshot, "frontend", &evs));
        assert_eq!((got.clone(), written(&got)), (outcome(0, 3), model));
        check_log(m, e, &st, &logs, "a minute filled since the snapshot");
        // A snapshot of a full minute 59,999 ms old, the clock a
        // millisecond on at the commit: the window restarts and both are
        // stored.
        st.window = LATER - 59_999;
        st.used = 600;
        set_log_state(m, e, &st);
        let snapshot = m.query(e, FRONTEND, "log_state", &[])[0][0].u();
        set_clock(m, clock, LATER + 1);
        let evs = events(2, "k");
        let model = write_model(&mut st, &mut logs, LATER + 1, "frontend", &evs);
        assert_eq!(model, (2, 0));
        let got = m.txn(e, FRONTEND, &append_calls(snapshot, "frontend", &evs));
        assert_eq!((got.clone(), written(&got)), (outcome(2, 0), model));
        check_log(m, e, &st, &logs, "a window rolled since the snapshot");
    });
}

#[test]
fn log_retention_is_postgres_s() {
    with_world(64, |m, _db, e, clock| {
        set_clock(m, clock, LATER);
        let mut st = LogState {
            next: 5000,
            window: LATER,
            used: 0,
            suppressed: 0,
            evicted: 0,
        };
        set_log_state(m, e, &st);
        let mut logs = Logs::new();
        // `recorded_ms<$1`: one a millisecond older than the retention,
        // one exactly at it; then 1,030 older ones whose (recorded_ms,
        // slot) order is not their slot order, past the 1,024 a sweep
        // takes.
        let cutoff = LATER - RETENTION;
        let mut rows = vec![(10, 10, cutoff - 1), (11, 11, cutoff)];
        for i in 0..1030u64 {
            rows.push((100 + i, 100 + i, cutoff - 2 - ((i * 7919) % 13) as i64));
        }
        seed_logs(m, e, &mut logs, &rows);
        write_model(&mut st, &mut logs, LATER, "frontend", &[]);
        ok(m.txn(e, FRONTEND, &[("log_sweep", vec![])]));
        check_log(m, e, &st, &logs, "the first sweep");
        // 1,031 rows past the retention: the oldest 1,024 went, seven
        // and the row at the boundary are left.
        assert_eq!(logs.len(), 8);
        let (count, lost) = write_model(&mut st, &mut logs, LATER, "frontend", &events(1, "x"));
        assert_eq!(
            append_port(m, e, FRONTEND, "frontend", &events(1, "x")),
            outcome(count, lost)
        );
        check_log(m, e, &st, &logs, "the second sweep");
        assert!(logs.contains_key(&11) && !logs.contains_key(&10));
    });
}

#[test]
fn log_pages_are_postgres_s() {
    with_world(48, |m, _db, e, clock| {
        set_clock(m, clock, LATER);
        let mut logs = Logs::new();
        // Ids 1 to 260, their times rising; ids up to 40 expired.
        let cutoff = LATER - RETENTION;
        let rows: Vec<(u64, u64, i64)> = (1..=260u64)
            .map(|i| (i, i, cutoff - 40 + i as i64))
            .collect();
        seed_logs(m, e, &mut logs, &rows);
        // read(): `id<$1 AND recorded_ms>=now-RETENTION_MS ORDER BY id
        // DESC LIMIT $3`.
        let model = |before: u64, limit: usize| -> Vec<u64> {
            let mut ids: Vec<u64> = logs
                .values()
                .filter(|r| r.0 < before && r.1 >= cutoff)
                .map(|r| r.0)
                .collect();
            ids.sort_unstable_by(|a, b| b.cmp(a));
            ids.truncate(limit);
            ids
        };
        for before in [u64::MAX, 261, 260, 141, 100, 42, 41, 2, 1] {
            for limit in [1, 37, 100] {
                assert_eq!(
                    log_walk(m, e, cutoff, before, limit).0,
                    model(before, limit),
                    "{before} {limit}"
                );
            }
        }
        // A page holds 100 rows, newest first.
        let page = m.query(e, OWNER, "log_page", &[u(u64::MAX)]);
        assert_eq!(page.len(), 100);
        assert_eq!((page[0][0].u(), page[99][0].u()), (260, 161));
    });
}

/// The port of read(): pages of 100 by id, newest first, from
/// `before`; td-mta keeps rows within the retention, up to `limit`, and
/// stops at a page short of 100, at `limit`, or at the first row past
/// the retention (ids and times rise together). The ids kept and the
/// queries spent.
fn log_walk(
    m: &mut Mta<'_>,
    e: &Eng<'_>,
    cutoff: i64,
    before: u64,
    limit: usize,
) -> (Vec<u64>, usize) {
    let mut kept = vec![];
    let mut from = before;
    let mut queries = 0;
    loop {
        let page = m.query(e, OWNER, "log_page", &[u(from)]);
        queries += 1;
        for r in &page {
            if r[1].t() < cutoff || kept.len() == limit {
                return (kept, queries);
            }
            kept.push(r[0].u());
        }
        match page.last() {
            Some(last) if page.len() == 100 && kept.len() < limit => from = last[0].u(),
            _ => return (kept, queries),
        }
    }
}

#[test]
fn an_expired_ring_reads_in_one_page() {
    with_world(96, |m, _db, e, clock| {
        set_clock(m, clock, LATER);
        let mut logs = Logs::new();
        // A full ring, every row past the retention, ids and times
        // rising together.
        let cutoff = LATER - RETENTION;
        let rows: Vec<(u64, u64, i64)> = (1..=65_536u64)
            .map(|i| (i % 65_536, i, cutoff - 70_000 + i as i64))
            .collect();
        seed_logs(m, e, &mut logs, &rows);
        assert_eq!(log_walk(m, e, cutoff, u64::MAX, 100), (vec![], 1));
    });
}

// ---- maintenance -----------------------------------------------------------

#[test]
fn maintenance_entry_is_postgres_s() {
    with_world(32, |m, _db, e, _| {
        for role in ["frontend", "receive", "relay", "acme", "owner"] {
            assert_eq!(
                m.query(e, role, "runtime_admission", &[]),
                [vec![id(EPOCH), V::B(false)]],
                "{role}"
            );
        }
        // Another epoch: Epoch, the barrier as it was.
        assert_eq!(
            m.txn(e, OWNER, &[("maintenance_enter", vec![a(id(0xE1))])]),
            refused(m, 0, "epoch")
        );
        assert_eq!(m.query(e, OWNER, "d7_barrier", &[]), [vec![V::B(false)]]);
        // Entered, and entered again (monotone).
        for _ in 0..2 {
            ok(m.txn(e, OWNER, &[("maintenance_enter", vec![a(id(EPOCH))])]));
            assert_eq!(
                m.query(e, ACME, "runtime_admission", &[]),
                [vec![id(EPOCH), V::B(true)]]
            );
        }
        // No barrier row: Integrity.
        ok(m.txn(e, OWNER, &[("s7_unbarrier", vec![])]));
        assert_eq!(
            m.txn(e, OWNER, &[("maintenance_enter", vec![a(id(EPOCH))])]),
            refused(m, 0, "integrity")
        );
        assert_eq!(
            m.query(e, ACME, "runtime_admission", &[]),
            Vec::<Vec<V>>::new()
        );
    });
}

// ---- derived rows of a blob without an email -------------------------------

const BODY: &[u8] = b"body";
const PART: &[u8] = b"part table";
const TTL: i64 = 86_400_000;

fn begin_front(old: u64) -> Call {
    (
        "publish_begin",
        vec![acct(), u(old), u(1), a(id(VERSION)), a(id(DEVICE))],
    )
}

fn upload_call(next: u64, blob: u8) -> Call {
    (
        "upload_publish",
        vec![
            acct(),
            u(next),
            a(id(DEVICE)),
            a(id(blob)),
            a(blob_of(BODY)),
            u(BODY.len() as u64),
            a(bytes(0x77, 32)),
            t(TTL),
            u(1 << 30),
            u(1000),
            u(1 << 30),
        ],
    )
}

fn summaries_call(next: u64, blob: u8, fields: usize) -> Call {
    (
        "blob_summaries_add",
        vec![
            acct(),
            u(next),
            a(id(blob)),
            u(1),
            u(BODY.len() as u64),
            a(bytes(0x77, 32)),
            A::Arr(
                (0..fields)
                    .map(|n| V::By(vec![b'a' + n as u8; 3 + n]))
                    .collect(),
            ),
        ],
    )
}

fn interpretation_call(next: u64, blob: u8) -> Call {
    (
        "blob_interpretation_add",
        vec![
            acct(),
            u(next),
            a(id(blob)),
            u(2),
            u(BODY.len() as u64),
            a(bytes(0x77, 32)),
            u(23),
            a(blob_of(PART)),
            a(V::By(vec![0xAB; 32])),
            a(bytes(0x78, 32)),
        ],
    )
}

#[test]
fn an_upload_s_derived_rows_are_write_blob_s() {
    with_world(32, |m, db, e, _| {
        ok(m.txn(
            e,
            OWNER,
            &[("seed_usage", vec![acct(), u(100), u(6), u(0), u(0)])],
        ));
        let txn = |blob: u8| -> Vec<Call> {
            vec![
                begin_front(10),
                upload_call(11, blob),
                summaries_call(11, blob, 4),
                interpretation_call(11, blob),
            ]
        };
        let dumps: Vec<(&str, Vec<A>)> = [
            "d2_account",
            "d2_blobs",
            "d2_summaries",
            "d2_fields",
            "d2_interpretations",
        ]
        .iter()
        .map(|d| (*d, vec![acct()]))
        .collect();
        let with = |mut c: Vec<Call>, i: usize, x: Call| {
            c[i] = x;
            c
        };
        let cases = vec![
            (
                "a summary of a blob this Txn did not write",
                with(txn(0x60), 2, summaries_call(11, 5, 4)),
                refused(m, 2, "integrity"),
            ),
            (
                "three fields",
                with(txn(0x60), 2, summaries_call(11, 0x60, 3)),
                refused(m, 2, "integrity"),
            ),
            (
                "a summary at another sequence",
                with(txn(0x60), 2, summaries_call(12, 0x60, 4)),
                refused(m, 2, "stale"),
            ),
            (
                "a summary of another digest",
                with(txn(0x60), 2, {
                    let mut c = summaries_call(11, 0x60, 4);
                    c.1[5] = a(bytes(0x78, 32));
                    c
                }),
                refused(m, 2, "integrity"),
            ),
            (
                "an interpretation of another digest",
                with(txn(0x60), 3, {
                    let mut c = interpretation_call(11, 0x60);
                    c.1[5] = a(bytes(0x78, 32));
                    c
                }),
                refused(m, 3, "integrity"),
            ),
            (
                "an interpretation of another blob",
                with(txn(0x60), 3, interpretation_call(11, 5)),
                refused(m, 3, "integrity"),
            ),
            (
                "an interpretation at another sequence",
                with(txn(0x60), 3, interpretation_call(10, 0x60)),
                refused(m, 3, "stale"),
            ),
        ];
        refusals(m, e, db, FRONTEND, &[BODY, PART], &dumps, cases);
        // write_blob's INSERTs: the summary and its four fields, the
        // interpretation.
        ok(txn_with(m, e, db, FRONTEND, &[BODY, PART], &txn(0x60)));
        assert_eq!(
            m.query(e, OWNER, "d2_summaries", &[acct()]),
            [vec![id(0x60), V::U(1), V::U(4), bytes(0x77, 32)]]
        );
        let fields: Vec<Vec<V>> = (0..4)
            .map(|n| {
                vec![
                    id(0x60),
                    V::U(n),
                    V::By(vec![b'a' + n as u8; 3 + n as usize]),
                ]
            })
            .collect();
        assert_eq!(m.query(e, OWNER, "d2_fields", &[acct()]), fields);
        assert_eq!(
            m.query(e, OWNER, "d2_interpretations", &[acct()]),
            [vec![
                id(0x60),
                V::U(2),
                V::U(4),
                bytes(0x77, 32),
                V::U(23),
                blob_of(PART),
                V::By(vec![0xAB; 32]),
                bytes(0x78, 32)
            ]]
        );
        // The relay's notice blob: a blob at the account's sequence,
        // here an upload without its derived rows, takes them as relay.
        ok(txn_with(
            m,
            e,
            db,
            FRONTEND,
            &[BODY],
            &[begin_front(11), upload_call(12, 0x61)],
        ));
        // Its fields at 16,384 bytes and chunk hashes at 32,768, the
        // widest: rows in td-db's overflow pages.
        let wide = |n: u8, len: usize| V::By((0..len).map(|i| n ^ (i % 253) as u8).collect());
        let mut summaries = summaries_call(12, 0x61, 4);
        summaries.1[6] = A::Arr((0..4).map(|n| wide(n, 16_384)).collect());
        let mut interpretation = interpretation_call(12, 0x61);
        interpretation.1[8] = a(wide(9, 32_768));
        ok(txn_with(
            m,
            e,
            db,
            RELAY,
            &[PART],
            &[summaries, interpretation],
        ));
        assert_eq!(m.query(e, OWNER, "d2_summaries", &[acct()]).len(), 2);
        let fields: Vec<V> = m
            .all(e, OWNER, "d2_fields", &[acct()])
            .into_iter()
            .filter(|r| r[0] == id(0x61))
            .map(|r| r[2].clone())
            .collect();
        assert_eq!(fields, (0..4).map(|n| wide(n, 16_384)).collect::<Vec<V>>());
        let interpretations = m.query(e, OWNER, "d2_interpretations", &[acct()]);
        assert_eq!(interpretations.len(), 2);
        assert_eq!(interpretations[1][6], wide(9, 32_768));
    });
}

// ---- receive's notice ------------------------------------------------------

const MID: &str = "notice-1@localhost.invalid";

fn notice_call(
    old: u64,
    email: u8,
    thread: u8,
    mailbox: u8,
    blob: u8,
    len: u64,
    caps: [u64; 2],
) -> Call {
    (
        "receive_notice",
        vec![
            acct(),
            u(old),
            u(1),
            a(id(VERSION)),
            a(id(email)),
            a(id(thread)),
            a(id(mailbox)),
            a(id(blob)),
            a(blob_of(BODY)),
            u(len),
            a(bytes(0x77, 32)),
            s(MID),
            u(caps[0]),
            u(caps[1]),
        ],
    )
}

fn notice_dumps() -> Vec<(&'static str, Vec<A>)> {
    [
        "d2_account",
        "d2_usage",
        "d2_blobs",
        "d2_blob_ids",
        "d2_emails",
        "d2_threads",
        "d2_mailboxes",
        "d2_anchors",
        "dump_memberships",
        "dump_changes",
        "d2_interpretations",
        "d2_summaries",
        "d2_fields",
    ]
    .iter()
    .map(|d| (*d, vec![acct()]))
    .collect()
}

fn put(rows: &mut Vec<Vec<V>>, row: Vec<V>) {
    rows.push(row);
    rows.sort();
}

#[test]
fn receive_s_notice_writes_what_write_notice_writes() {
    with_world(32, |m, db, e, _| {
        ok(m.txn(
            e,
            OWNER,
            &[("seed_usage", vec![acct(), u(100), u(6), u(0), u(0)])],
        ));
        let caps = [104, 7];
        let dumps = notice_dumps();
        let txn = |c: Call| vec![c];
        let ok_call = || notice_call(10, 0x80, 0x81, INBOX, 0x82, 4, caps);
        let set = |c: Call, i: usize, x: A| {
            let mut c = c;
            c.1[i] = x;
            c
        };
        let cases = vec![
            (
                "another selection",
                txn(set(ok_call(), 2, u(2))),
                refused(m, 0, "policy"),
            ),
            (
                "a stale sequence",
                txn(notice_call(9, 0x80, 0x81, INBOX, 0x82, 4, caps)),
                refused(m, 0, "stale"),
            ),
            (
                "a mailbox not the Inbox",
                txn(notice_call(10, 0x80, 0x81, ARCHIVE, 0x82, 4, caps)),
                refused(m, 0, "integrity"),
            ),
            (
                "a used email id",
                txn(notice_call(10, 1, 0x81, INBOX, 0x82, 4, caps)),
                refused(m, 0, "integrity"),
            ),
            (
                "a used thread id",
                txn(notice_call(10, 0x80, 50, INBOX, 0x82, 4, caps)),
                refused(m, 0, "integrity"),
            ),
            (
                "a used blob id",
                txn(notice_call(10, 0x80, 0x81, INBOX, 1, 4, caps)),
                refused(m, 0, "conflict"),
            ),
            (
                "the body one byte past its cap",
                txn(notice_call(10, 0x80, 0x81, INBOX, 0x82, 5, caps)),
                refused(m, 0, "quota"),
            ),
            (
                "the blob count at its cap",
                txn(notice_call(10, 0x80, 0x81, INBOX, 0x82, 4, [104, 6])),
                refused(m, 0, "quota"),
            ),
        ];
        refusals(m, e, db, "receive", &[BODY], &dumps, cases);
        // Tombstones: a destroyed email's and thread's change rows.
        ok(m.txn(
            e,
            OWNER,
            &[
                (
                    "s2_change",
                    vec![acct(), u(3), u(0), u(3), u(3), a(id(0x83))],
                ),
                (
                    "s2_change",
                    vec![acct(), u(3), u(1), u(2), u(3), a(id(0x84))],
                ),
            ],
        ));
        let dumps = notice_dumps();
        let cases = vec![
            (
                "a destroyed email's id",
                txn(notice_call(10, 0x83, 0x81, INBOX, 0x82, 4, caps)),
                refused(m, 0, "integrity"),
            ),
            (
                "a destroyed thread's id",
                txn(notice_call(10, 0x80, 0x84, INBOX, 0x82, 4, caps)),
                refused(m, 0, "integrity"),
            ),
        ];
        refusals(m, e, db, "receive", &[BODY], &dumps, cases);
        // The Inbox changed since the snapshot: Integrity.
        ok(m.txn(
            e,
            OWNER,
            &[("s7_mailbox_changed", vec![acct(), a(id(INBOX)), u(11)])],
        ));
        let dumps = notice_dumps();
        refusals(
            m,
            e,
            db,
            "receive",
            &[BODY],
            &dumps,
            vec![(
                "an Inbox changed past the snapshot",
                txn(ok_call()),
                refused(m, 0, "integrity"),
            )],
        );
        ok(m.txn(
            e,
            OWNER,
            &[("s7_mailbox_changed", vec![acct(), a(id(INBOX)), u(10)])],
        ));
        // At both caps exactly it commits, with its summary and
        // interpretation (write_blob's, 4a's receive_summaries and
        // receive_interpretations with the one account).
        let mut want: Vec<Vec<Vec<V>>> = dumps.iter().map(|(n, a)| m.all(e, OWNER, n, a)).collect();
        let got = ok(txn_with(
            m,
            e,
            db,
            "receive",
            &[BODY, PART],
            &[
                ok_call(),
                (
                    "receive_summaries",
                    vec![
                        A::Arr(vec![id(ACCOUNT)]),
                        a(id(0x80)),
                        a(id(0x82)),
                        u(1),
                        u(4),
                        a(bytes(0x77, 32)),
                        A::Arr((0..4).map(|n| V::By(vec![b'n' + n; 2])).collect()),
                    ],
                ),
                (
                    "receive_interpretations",
                    vec![
                        A::Arr(vec![id(ACCOUNT)]),
                        a(id(0x80)),
                        a(id(0x82)),
                        u(2),
                        u(4),
                        a(bytes(0x77, 32)),
                        u(23),
                        a(blob_of(PART)),
                        a(V::By(vec![0xAB; 32])),
                        a(bytes(0x78, 32)),
                    ],
                ),
            ],
        ));
        assert_eq!(got, [vec![V::U(11), V::T(NOW)]]);
        // write_notice's model: the sequence, usage, blob, email
        // (origin 4, unread), fresh thread, membership, anchor, the
        // Inbox's changed and the three change rows.
        want[0] = vec![vec![V::U(11), V::U(0)]];
        want[1] = vec![vec![V::U(104), V::U(7), V::U(0), V::U(0), V::U(0)]];
        put(
            &mut want[2],
            vec![
                id(0x82),
                V::U(4),
                bytes(0x77, 32),
                V::T(NOW),
                V::U(11),
                blob_of(BODY),
            ],
        );
        put(&mut want[3], vec![id(0x82)]);
        let mut email = vec![id(0x80), id(0x82), id(0x81), V::T(NOW), V::U(4)];
        email.extend([V::N, V::N, V::N, V::N, V::N, V::N, V::N, V::U(11)]);
        put(&mut want[4], email);
        put(&mut want[5], vec![id(0x81), V::U(11)]);
        for r in want[6].iter_mut() {
            if r[0] == id(INBOX) {
                r[6] = V::U(11);
            }
        }
        put(&mut want[7], vec![txt(MID), id(0x80), V::U(11)]);
        put(&mut want[8], vec![id(0x80), id(INBOX), V::U(11)]);
        for (op, kind, action, object) in [(0, 3, 1, 0x80), (1, 2, 1, 0x81), (2, 1, 2, INBOX)] {
            put(
                &mut want[9],
                vec![V::U(11), V::U(op), V::U(kind), V::U(action), id(object)],
            );
        }
        put(
            &mut want[10],
            vec![
                id(0x82),
                V::U(2),
                V::U(4),
                bytes(0x77, 32),
                V::U(23),
                blob_of(PART),
                V::By(vec![0xAB; 32]),
                bytes(0x78, 32),
            ],
        );
        put(
            &mut want[11],
            vec![id(0x82), V::U(1), V::U(4), bytes(0x77, 32)],
        );
        for n in 0..4u8 {
            put(
                &mut want[12],
                vec![id(0x82), V::U(u64::from(n)), V::By(vec![b'n' + n; 2])],
            );
        }
        let after: Vec<Vec<Vec<V>>> = dumps.iter().map(|(n, a)| m.all(e, OWNER, n, a)).collect();
        assert_eq!(after, want);
        super::counters::assert_counted(m, e, &id(ACCOUNT), "a notice");
    });
}

#[test]
fn receive_s_notice_keeps_the_headroom() {
    with_world(32, |m, db, e, _| {
        ok(m.txn(
            e,
            OWNER,
            &[("seed_usage", vec![acct(), u(100), u(6), u(0), u(0)])],
        ));
        let dumps = notice_dumps();
        // postgres_sequence::next's headroom (gap 19): u64::MAX - 1,025
        // advances, one past it refuses Capacity.
        let edge = u64::MAX - 1025;
        ok(m.txn(e, OWNER, &[("s7_sequence", vec![acct(), u(edge + 1)])]));
        let dumps2 = dumps.clone();
        refusals(
            m,
            e,
            db,
            "receive",
            &[BODY],
            &dumps2,
            vec![(
                "past the headroom",
                vec![notice_call(
                    edge + 1,
                    0x80,
                    0x81,
                    INBOX,
                    0x82,
                    4,
                    [1 << 20, 100],
                )],
                refused(m, 0, "capacity"),
            )],
        );
        ok(m.txn(e, OWNER, &[("s7_sequence", vec![acct(), u(edge)])]));
        // A zero-byte charge passes a full body cap; the blob count
        // still binds.
        assert_eq!(
            ok(txn_with(
                m,
                e,
                db,
                "receive",
                &[BODY],
                &[notice_call(edge, 0x80, 0x81, INBOX, 0x82, 0, [10, 7])]
            )),
            [vec![V::U(edge + 1), V::T(NOW)]]
        );
    });
}

#[test]
fn a_service_says_what_it_does() {
    with_world(32, |m, _, e, clock| {
        let say = |m: &mut Mta<'_>, e: &mut Eng<'_>, role, state, started| {
            let args = vec![s(state), A::V(V::B(started))];
            ok(m.txn(e, role, &[("service_seen", args)]))
        };
        for role in [FRONTEND, "receive", RELAY, ACME, OWNER] {
            say(m, e, role, "starting", true);
        }
        set_clock(m, clock, NOW + 60_000);
        say(m, e, RELAY, "ready", false);
        let row = |name, state, at| vec![txt(name), txt(state), V::T(at), V::T(NOW), V::U(1)];
        let seen = [
            row("acme", "starting", NOW),
            row("receive", "starting", NOW),
            row("relay", "ready", NOW + 60_000),
            row("upkeep", "starting", NOW),
            row("web", "starting", NOW),
        ];
        // Each has its own row, and there is no way to name another.
        assert_eq!(m.query(e, OWNER, "services", &[]), seen);
    });
}

#[test]
fn starts_soon_after_one_another_are_counted() {
    with_world(32, |m, _, e, clock| {
        let mut at = NOW;
        let mut say = |after: i64, started| {
            at += after;
            set_clock(m, clock, at);
            let args = vec![s("starting"), A::V(V::B(started))];
            ok(m.txn(e, RELAY, &[("service_seen", args)]));
            let rows = m.query(e, OWNER, "services", &[]);
            assert_eq!(rows[0][2], V::T(at));
            (rows[0][3].clone(), rows[0][4].clone())
        };
        assert_eq!(say(0, true), (V::T(NOW), V::U(1)));
        // One that goes on saying the same did not start again.
        assert_eq!(say(60_000, false), (V::T(NOW), V::U(1)));
        // Ten minutes apart is soon, and more than five are not told apart.
        assert_eq!(say(540_000, true), (V::T(NOW + 600_000), V::U(2)));
        for (index, starts) in (2..).zip([3, 4, 5, 5]) {
            let last = V::T(NOW + index * 600_000);
            assert_eq!(say(600_000, true), (last, V::U(starts)));
        }
        let last = V::T(NOW + 5 * 600_000 + 600_001);
        assert_eq!(say(600_001, true), (last, V::U(1)));
    });
}
