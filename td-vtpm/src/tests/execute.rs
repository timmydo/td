//! Objects, sessions, policies and dictionary-attack protection, each
//! through `Tpm::execute` as a client drives them.

#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

use crate::client::*;
use crate::Tpm;

const SECRET: &[u8] = b"sealed secret";

fn sealed_under(client: &mut Client, parent: &Loaded, attributes: u32, policy: &[u8]) -> Loaded {
    let created = client.create(parent, &sealed(attributes, policy), b"pw", SECRET);
    client.load(parent, &created)
}

fn unsealed(reply: Reply) -> Vec<u8> {
    take(&reply.ok().params, 0).0.to_vec()
}

#[test]
fn primaries_are_deterministic_and_trim_their_authorization() {
    let mut client = Client::new();
    let first = client.storage_primary(NO_DA, b"ab");
    let second = client.storage_primary(NO_DA, b"ab\0\0");
    assert_eq!(first.entity.name, second.entity.name);
    assert_eq!(first.public, second.public);
    client.flush(first.entity.handle).ok();
    client.flush(second.entity.handle).ok();
    let other = client.storage_primary(NO_DA, b"ac");
    assert_ne!(other.entity.name, first.entity.name);
    let elsewhere = loaded_primary(client.primary(ENDORSEMENT, &storage(NO_DA), b"ab").ok());
    assert_ne!(elsewhere.entity.name, first.entity.name);
}

#[test]
fn create_load_unseal_and_flush() {
    let mut client = Client::new();
    let parent = client.storage_primary(NO_DA, b"");
    let item = sealed_under(&mut client, &parent, USER_WITH_AUTH | NO_DA, &[]);
    assert_eq!(unsealed(client.unseal(&item, Use::Password(b"pw"))), SECRET);
    client.flush(item.entity.handle).ok();
    assert_eq!(client.unseal(&item, Use::Password(b"pw")).code, 0x910);
    assert_eq!(client.flush(item.entity.handle).code, 0x1cb);
}

#[test]
fn load_refuses_a_changed_private_area_and_another_parent() {
    let mut client = Client::new();
    let parent = client.storage_primary(NO_DA, b"");
    let mut created = client.create(&parent, &sealed(NO_DA | USER_WITH_AUTH, &[]), b"pw", SECRET);
    let at = created.private.len() - 1;
    created.private[at] ^= 1;
    assert_eq!(client.load_reply(&parent, &created).code, 0x1df);
    created.private[at] ^= 1;
    let other = client.storage_primary(0, b"");
    assert_eq!(client.load_reply(&other, &created).code, 0x1df);
    client.load(&parent, &created);
}

#[test]
fn object_and_session_memory_run_out() {
    let mut client = Client::new();
    for auth in [&b"1"[..], b"2", b"3"] {
        client.storage_primary(NO_DA, auth);
    }
    assert_eq!(client.primary(OWNER, &storage(NO_DA), b"4").code, 0x902);
    for _ in 0..3 {
        client.start(0x00, None, false).unwrap();
    }
    assert_eq!(client.start(0x00, None, false).err(), Some(0x903));
}

#[test]
fn a_salted_hmac_session_authorizes_and_encrypts_the_reply() {
    let mut client = Client::new();
    let parent = client.storage_primary(0, b"");
    let item = sealed_under(&mut client, &parent, USER_WITH_AUTH, &[]);
    let mut session = client.start(0x00, Some(&parent), true).unwrap();
    assert_eq!(session.key.len(), 32);
    let used = Use::Session {
        session: &mut session,
        auth: b"pw",
        attributes: CONTINUE,
    };
    assert_eq!(unsealed(client.unseal(&item, used)), SECRET);
    let used = Use::Session {
        session: &mut session,
        auth: b"pw",
        attributes: CONTINUE | ENCRYPT,
    };
    let reply = client.unseal(&item, used).ok();
    assert_eq!(take(&reply.params, 0).0, SECRET);
    assert!(!reply
        .raw
        .windows(SECRET.len())
        .any(|window| window == SECRET));
    let used = Use::Session {
        session: &mut session,
        auth: b"px",
        attributes: CONTINUE,
    };
    assert_eq!(client.unseal(&item, used).code, 0x98e);
    assert_eq!(client.property(0x20e), 1);
}

#[test]
fn the_dictionary_counts_locks_out_exempts_and_heals() {
    let mut client = Client::new();
    client.da_parameters(2, 10, 10);
    let parent = client.storage_primary(NO_DA, b"");
    let counted = sealed_under(&mut client, &parent, USER_WITH_AUTH, &[]);
    let exempt = sealed_under(&mut client, &parent, USER_WITH_AUTH | NO_DA, &[]);
    for _ in 0..2 {
        assert_eq!(client.unseal(&counted, Use::Password(b"bad")).code, 0x98e);
    }
    assert_eq!(client.property(0x20e), 2);
    assert_eq!(client.unseal(&counted, Use::Password(b"pw")).code, 0x921);
    // A noDA object is neither counted nor refused in lockout.
    assert_eq!(client.unseal(&exempt, Use::Password(b"bad")).code, 0x9a2);
    assert_eq!(
        unsealed(client.unseal(&exempt, Use::Password(b"pw"))),
        SECRET
    );
    // So is a hierarchy.
    let mut params = sensitive(b"", &[]);
    params.extend_from_slice(&sized(&storage(NO_DA)));
    params.extend_from_slice(&[0; 6]);
    let reply = client.call(
        CREATE_PRIMARY,
        &[&permanent(OWNER)],
        &mut [Use::Password(b"bad")],
        &params,
        true,
    );
    assert_eq!(reply.code, 0x9a2);
    assert_eq!(client.property(0x20e), 2);
    client.host.now += 10_000;
    assert_eq!(client.property(0x20e), 1);
    assert_eq!(
        unsealed(client.unseal(&counted, Use::Password(b"pw"))),
        SECRET
    );
}

#[test]
fn a_zero_recovery_time_counts_nothing_and_clears_the_count() {
    let mut client = Client::new();
    client.da_parameters(2, 10, 10);
    let parent = client.storage_primary(NO_DA, b"");
    let item = sealed_under(&mut client, &parent, USER_WITH_AUTH, &[]);
    assert_eq!(client.unseal(&item, Use::Password(b"bad")).code, 0x98e);
    assert_eq!(client.property(0x20e), 1);
    client.da_parameters(2, 0, 10);
    assert_eq!(client.property(0x20e), 0);
    for _ in 0..3 {
        assert_eq!(client.unseal(&item, Use::Password(b"bad")).code, 0x98e);
    }
    assert_eq!(client.property(0x20e), 0);
    assert_eq!(unsealed(client.unseal(&item, Use::Password(b"pw"))), SECRET);
}

/// Locks out, then gives the caller the state and the sealed blob.
fn locked_out() -> (Client, Created) {
    let mut client = Client::new();
    client.da_parameters(2, 10, 10);
    let parent = client.storage_primary(NO_DA, b"");
    let created = client.create(&parent, &sealed(USER_WITH_AUTH, &[]), b"pw", SECRET);
    let item = client.load(&parent, &created);
    for _ in 0..2 {
        assert_eq!(client.unseal(&item, Use::Password(b"bad")).code, 0x98e);
    }
    (client, created)
}

/// After a power cycle: the parent again, the blob loaded, an unseal.
fn unseal_after_cycle(client: &mut Client, created: &Created) -> u32 {
    let parent = client.storage_primary(NO_DA, b"");
    let item = client.load(&parent, created);
    let code = client.unseal(&item, Use::Password(b"pw")).code;
    client.flush(item.entity.handle).ok();
    client.flush(parent.entity.handle).ok();
    code
}

#[test]
fn lockout_survives_a_restore_under_a_far_later_clock() {
    let (mut client, created) = locked_out();
    let state = client.save();
    let tpm = Tpm::restore(&state).unwrap();
    let mut host = client.host;
    // A restored state's clock is not the one it was saved under.
    host.now = 1 << 50;
    let mut client = Client::from_tpm(tpm, host);
    client.startup();
    assert_eq!(unseal_after_cycle(&mut client, &created), 0x921);
    client.host.now += 10_000;
    assert_eq!(unseal_after_cycle(&mut client, &created), 0);

    let (mut client, created) = locked_out();
    client.tpm.reset();
    client.host.now = 1 << 50;
    client.startup();
    assert_eq!(unseal_after_cycle(&mut client, &created), 0x921);
}

#[test]
fn policy_sessions_check_their_digest_command_and_pcrs() {
    let mut client = Client::new();
    let parent = client.storage_primary(NO_DA, b"");
    let trial = client.start(0x03, None, false).unwrap();
    client.policy_pcr(&trial, &[7]).ok();
    client.policy_command_code(&trial, UNSEAL).ok();
    let digest = client.policy_digest(&trial);
    client.flush(trial.handle).ok();
    let item = sealed_under(&mut client, &parent, NO_DA, &digest);
    // No userWithAuth: a password cannot stand in for the policy.
    assert_eq!(client.unseal(&item, Use::Password(b"pw")).code, 0x12f);
    let mut session = client.start(0x01, None, false).unwrap();
    // Nothing asserted.
    assert_eq!(client.unseal(&item, plain(&mut session)).code, 0x99d);
    // Asserted: unsealed in a session with no key, so empty HMACs.
    client.policy_pcr(&session, &[7]).ok();
    client.policy_command_code(&session, UNSEAL).ok();
    assert_eq!(unsealed(client.unseal(&item, plain(&mut session))), SECRET);
    // The kept session starts over.
    assert_eq!(client.unseal(&item, plain(&mut session)).code, 0x99d);
    // A PCR that changes after PolicyPCR fails the authorization.
    client.policy_pcr(&session, &[7]).ok();
    client.policy_command_code(&session, UNSEAL).ok();
    client.extend(7, [1; 32]);
    assert_eq!(client.unseal(&item, plain(&mut session)).code, 0x128);
    // And a second PolicyPCR after a change is refused.
    let restarted = client.start(0x01, None, false).unwrap();
    client.policy_pcr(&restarted, &[7]).ok();
    client.extend(8, [2; 32]);
    assert_eq!(client.policy_pcr(&restarted, &[7]).code, 0x128);

    // PolicyCommandCode for another command.
    let create_only = policy(&[&[0, 0, 1, 0x6c, 0, 0, 1, 0x53]]);
    let item = sealed_under(&mut client, &parent, NO_DA, &create_only);
    let session = &mut client.start(0x01, None, false).unwrap();
    client.policy_command_code(session, CREATE).ok();
    assert_eq!(client.unseal(&item, plain(session)).code, 0x9a4);
}

#[test]
fn a_policy_without_its_auth_value_fails_uncounted() {
    let mut client = Client::new();
    let parent = client.storage_primary(0, b"");
    let unseal_only = policy(&[&[0, 0, 1, 0x6c, 0, 0, 1, 0x5e]]);
    let item = sealed_under(&mut client, &parent, 0, &unseal_only);
    let mut session = client.start(0x01, Some(&parent), true).unwrap();
    client.policy_command_code(&session, UNSEAL).ok();
    let forged = Use::Forged {
        session: &mut session,
        attributes: CONTINUE,
        hmac: &[0; 32],
    };
    assert_eq!(client.unseal(&item, forged).code, 0x9a2);
    assert_eq!(client.property(0x20e), 0);
    // Keyed by its salt alone, the right HMAC passes.
    let used = Use::Session {
        session: &mut session,
        auth: b"",
        attributes: CONTINUE,
    };
    assert_eq!(unsealed(client.unseal(&item, used)), SECRET);

    // With PolicyAuthValue the authValue keys it, and a wrong one counts.
    let with_value = policy(&[&[0, 0, 1, 0x6c, 0, 0, 1, 0x5e], &[0, 0, 1, 0x6b]]);
    let item = sealed_under(&mut client, &parent, 0, &with_value);
    // A failed authorization keeps the policy, so each try starts afresh.
    client.flush(session.handle).ok();
    for (auth, code) in [(&b"px"[..], 0x98e), (b"pw", 0)] {
        let mut session = client.start(0x01, Some(&parent), true).unwrap();
        client.policy_command_code(&session, UNSEAL).ok();
        client.policy_auth_value(&session).ok();
        let used = Use::Session {
            session: &mut session,
            auth,
            attributes: CONTINUE,
        };
        assert_eq!(client.unseal(&item, used).code, code);
        client.flush(session.handle).ok();
    }
    assert_eq!(client.property(0x20e), 1);
}

#[test]
fn separate_decrypt_and_encrypt_nonces_join_the_first_hmac() {
    let mut client = Client::new();
    let parent = client.storage_primary(NO_DA, b"pp");
    let mut auth = client.start(0x00, None, false).unwrap();
    let mut crypt = client.start(0x00, Some(&parent), true).unwrap();
    for (omit, code) in [(false, 0), (true, 0x9a2)] {
        client.omit_extra = omit;
        let mut uses = [
            Use::Session {
                session: &mut auth,
                auth: b"pp",
                attributes: CONTINUE,
            },
            Use::Session {
                session: &mut crypt,
                auth: b"",
                attributes: CONTINUE | DECRYPT,
            },
        ];
        let mut params = sensitive(b"pw", SECRET);
        params.extend_from_slice(&sized(&sealed(USER_WITH_AUTH | NO_DA, &[])));
        params.extend_from_slice(&[0; 6]);
        let reply = client.call(CREATE, &[&parent.entity], &mut uses, &params, false);
        assert_eq!(reply.code, code);
        if code == 0 {
            // The sensitive area arrived decrypted: its secret unseals.
            let created = created(&reply.params);
            client.omit_extra = false;
            let mut params = sized(&created.private);
            params.extend_from_slice(&sized(&created.public));
            let pp = &mut [Use::Password(b"pp")];
            let loaded = client.call(LOAD, &[&parent.entity], pp, &params, true).ok();
            let item = Loaded {
                entity: Entity {
                    handle: loaded.handle.unwrap(),
                    name: take(&loaded.params, 0).0.to_vec(),
                },
                public: created.public.clone(),
            };
            assert_eq!(unsealed(client.unseal(&item, Use::Password(b"pw"))), SECRET);
            client.flush(item.entity.handle).ok();
        }
    }
    // An encrypt session after a password authorization.
    client.omit_extra = false;
    let open = client.storage_primary(0, b"");
    let item = sealed_under(&mut client, &open, USER_WITH_AUTH | NO_DA, &[]);
    let mut uses = [
        Use::Session {
            session: &mut auth,
            auth: b"pw",
            attributes: CONTINUE,
        },
        Use::Session {
            session: &mut crypt,
            auth: b"",
            attributes: CONTINUE | ENCRYPT,
        },
    ];
    let entity = item.entity.clone();
    let reply = client.call(UNSEAL, &[&entity], &mut uses, &[], false).ok();
    assert_eq!(take(&reply.params, 0).0, SECRET);
}

#[test]
fn sessions_refuse_audit_and_extras_that_encrypt_nothing() {
    let mut client = Client::new();
    let parent = client.storage_primary(NO_DA, b"");
    let item = sealed_under(&mut client, &parent, USER_WITH_AUTH | NO_DA, &[]);
    let mut session = client.start(0x00, Some(&parent), true).unwrap();
    for audit in [0x80, 0x02, 0x04] {
        let used = Use::Session {
            session: &mut session,
            auth: b"pw",
            attributes: CONTINUE | audit,
        };
        assert_eq!(client.unseal(&item, used).code, 0x982);
    }
    let entity = item.entity.clone();
    let mut uses = [
        Use::Password(b"pw"),
        Use::Session {
            session: &mut session,
            auth: b"",
            attributes: CONTINUE,
        },
    ];
    assert_eq!(
        client.call(UNSEAL, &[&entity], &mut uses, &[], false).code,
        0xa82
    );
    // A session that encrypts nothing cannot be flushed from inside one.
    let mut uses = [Use::Session {
        session: &mut session,
        auth: b"",
        attributes: CONTINUE,
    }];
    let handle = uses_handle(&uses);
    let reply = client.call(FLUSH_CONTEXT, &[], &mut uses, &handle.to_be_bytes(), false);
    assert_eq!(reply.code, 0x982);
}

fn uses_handle(uses: &[Use<'_>]) -> u32 {
    match &uses[0] {
        Use::Session { session, .. } | Use::Forged { session, .. } => session.handle,
        Use::Password(_) => panic!("a password has no handle"),
    }
}

#[test]
fn an_empty_key_and_auth_value_give_an_empty_hmac() {
    let mut client = Client::new();
    let parent = client.storage_primary(NO_DA, b"");
    let created = client.create(&parent, &sealed(USER_WITH_AUTH | NO_DA, &[]), b"", SECRET);
    let item = client.load(&parent, &created);
    let mut session = client.start(0x00, None, false).unwrap();
    assert!(session.key.is_empty());
    // The client computes, and checks, empty HMACs both ways.
    let used = Use::Session {
        session: &mut session,
        auth: b"",
        attributes: CONTINUE,
    };
    assert_eq!(unsealed(client.unseal(&item, used)), SECRET);
    let forged = Use::Forged {
        session: &mut session,
        attributes: CONTINUE,
        hmac: &[0; 32],
    };
    assert_eq!(client.unseal(&item, forged).code, 0x9a2);
    // The HMAC the empty key gives is accepted too, and then the reply
    // carries the one the empty key gives, which the client checks.
    client.compute_empty = true;
    let used = Use::Session {
        session: &mut session,
        auth: b"",
        attributes: CONTINUE,
    };
    let reply = client.unseal(&item, used).ok();
    let tag_at = reply.raw.len() - 32;
    assert_eq!(&reply.raw[tag_at - 2..tag_at], &[0, 32]);
    assert_eq!(take(&reply.params, 0).0, SECRET);
}

#[test]
fn disabling_a_hierarchy_flushes_its_objects() {
    let mut client = Client::new();
    let owned = client.storage_primary(NO_DA, b"");
    let endorsed = loaded_primary(client.primary(ENDORSEMENT, &storage(NO_DA), b"").ok());
    let mut params = OWNER.to_be_bytes().to_vec();
    params.push(0);
    client
        .call(
            HIERARCHY_CONTROL,
            &[&permanent(OWNER)],
            &mut [Use::Password(b"")],
            &params,
            false,
        )
        .ok();
    assert_eq!(client.handles(0x8000_0000), vec![endorsed.entity.handle]);
    let reply = client.create_with(
        &owned.entity,
        Use::Password(b""),
        &sealed(NO_DA, &[]),
        b"",
        SECRET,
    );
    assert_eq!(reply.code, 0x910);
}

#[test]
fn capabilities_report_loaded_handles_and_counts() {
    let mut client = Client::new();
    let first = client.storage_primary(NO_DA, b"1");
    let second = client.storage_primary(NO_DA, b"2");
    assert_eq!(
        client.handles(0x8000_0000),
        vec![first.entity.handle, second.entity.handle]
    );
    assert_eq!(
        client.handles(second.entity.handle),
        vec![second.entity.handle]
    );
    assert_eq!(client.property(0x207), 1);
    let hmac = client.start(0x00, None, false).unwrap();
    let policy = client.start(0x01, None, false).unwrap();
    assert_eq!(
        client.handles(0x0200_0000),
        vec![hmac.handle, policy.handle]
    );
    assert_eq!(client.handles(0x0300_0000), Vec::<u32>::new());
    assert_eq!(client.property(0x203), 2);
    assert_eq!(client.property(0x204), 1);
    assert_eq!(client.property(0x205), 2);
    assert_eq!(client.property(0x206), 6);
}

/// A session used with an empty authValue and kept.
fn plain(session: &mut ClientSession) -> Use<'_> {
    Use::Session {
        session,
        auth: b"",
        attributes: CONTINUE,
    }
}
