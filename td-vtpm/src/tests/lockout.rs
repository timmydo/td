//! The lockout hierarchy's commands through `Tpm::execute`.

#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

use crate::client::*;

/// TPMA_PERMANENT's disableClear.
const DISABLE_CLEAR: u32 = 1 << 8;

fn clear_control(client: &mut Client, auth: u32, disable: u8) -> u32 {
    client
        .hierarchy_call(CLEAR_CONTROL, auth, b"", &[disable])
        .code
}

/// The creation ticket's digest in a CreatePrimary reply.
fn ticket(reply: &Reply) -> Vec<u8> {
    let mut at = 0;
    for _ in 0..3 {
        at = take(&reply.params, at).1;
    }
    take(&reply.params, at + 6).0.to_vec()
}

#[test]
fn clear_control_disables_clear_and_only_the_platform_enables_it() {
    let mut client = Client::new();
    assert_eq!(clear_control(&mut client, LOCKOUT, 1), 0);
    assert_ne!(client.property(0x200) & DISABLE_CLEAR, 0);
    assert_eq!(client.hierarchy_call(CLEAR, LOCKOUT, b"", &[]).code, 0x120);
    // The lockout authorization may not enable Clear again: a bare
    // TPM_RC_AUTH_FAIL, as libtpms's ClearControl returns it.
    assert_eq!(clear_control(&mut client, LOCKOUT, 0), 0x08e);
    assert_eq!(clear_control(&mut client, LOCKOUT, 2), 0x1c4);
    assert_eq!(clear_control(&mut client, PLATFORM, 0), 0);
    assert_eq!(client.property(0x200) & DISABLE_CLEAR, 0);
    assert_eq!(client.hierarchy_call(CLEAR, LOCKOUT, b"", &[]).code, 0);
    assert_eq!(
        client.hierarchy_call(CLEAR_CONTROL, OWNER, b"", &[1]).code,
        0x184
    );
}

#[test]
fn clear_resets_values_flushes_and_voids_tickets() {
    let mut client = Client::new();
    client.da_parameters(5, 60, 60);
    for hierarchy in [OWNER, LOCKOUT] {
        let params = sized(b"value");
        let reply = client.hierarchy_call(HIERARCHY_CHANGE_AUTH, hierarchy, b"", &params);
        reply.ok();
    }
    let mut params = sized(&[7; 32]);
    params.extend_from_slice(&0x000bu16.to_be_bytes());
    let reply = client.hierarchy_call(SET_PRIMARY_POLICY, LOCKOUT, b"value", &params);
    reply.ok();
    let owned = client.primary(OWNER, &storage(NO_DA), b"");
    assert_eq!(owned.code, 0x9a2);
    let endorsed = client.primary(ENDORSEMENT, &storage(NO_DA), b"").ok();
    let before = ticket(&endorsed);
    let endorsed = loaded_primary(endorsed);
    let platform = loaded_primary(client.primary(PLATFORM, &storage(NO_DA), b"").ok());

    // Clear under the platform's empty value; the lockout authorization,
    // by its password or a policy session, would clear as well.
    assert_eq!(client.hierarchy_call(CLEAR, PLATFORM, b"", &[]).code, 0);
    // Owner and endorsement objects are flushed; the platform's stays.
    assert_eq!(client.handles(0x8000_0000), vec![platform.entity.handle]);
    // Every value and the policy are empty again, DA at its defaults.
    let reply = client.primary(OWNER, &storage(NO_DA), b"").ok();
    assert_eq!(client.property(0x20f), 3);
    assert_eq!(client.property(0x210), 1000);
    assert_eq!(client.property(0x200) & 0b111, 0);
    client.flush(reply.handle.unwrap()).ok();
    client.da_parameters(5, 60, 60);
    // The endorsement seed is kept, so the same primary comes back, but its
    // ticket is keyed with a new proof.
    let again = client.primary(ENDORSEMENT, &storage(NO_DA), b"").ok();
    assert_ne!(ticket(&again), before);
    assert_eq!(loaded_primary(again).entity.name, endorsed.entity.name);
}

#[test]
fn a_platform_clear_ends_a_lockout_disable() {
    let mut client = Client::new();
    let reply = client.hierarchy_call(LOCK_RESET, LOCKOUT, b"bad", &[]);
    assert_eq!(reply.code, 0x98e);
    assert_eq!(
        client.hierarchy_call(LOCK_RESET, LOCKOUT, b"", &[]).code,
        0x921
    );
    assert_eq!(client.hierarchy_call(CLEAR, PLATFORM, b"", &[]).code, 0);
    assert_eq!(client.hierarchy_call(LOCK_RESET, LOCKOUT, b"", &[]).code, 0);
}

#[test]
fn a_lockout_policy_authorizes_by_policy_session() {
    let mut client = Client::new();
    // No policy yet: a policy session has nothing to satisfy.
    let mut session = client.start(0x01, None, false).unwrap();
    client.policy_command_code(&session, LOCK_RESET).ok();
    let lockout = permanent(LOCKOUT);
    let used = &mut [Use::Session {
        session: &mut session,
        auth: b"",
        attributes: CONTINUE,
    }];
    assert_eq!(
        client.call(LOCK_RESET, &[&lockout], used, &[], false).code,
        0x12f
    );
    let digest = policy(&[&[0, 0, 1, 0x6c, 0, 0, 1, 0x39]]);
    let mut params = sized(&digest);
    params.extend_from_slice(&0x000bu16.to_be_bytes());
    let reply = client.hierarchy_call(SET_PRIMARY_POLICY, LOCKOUT, b"", &params);
    reply.ok();
    // The kept assertion now satisfies it.
    let used = &mut [Use::Session {
        session: &mut session,
        auth: b"",
        attributes: CONTINUE,
    }];
    client.call(LOCK_RESET, &[&lockout], used, &[], false).ok();
    // The policy started over, so it no longer matches; nothing counts.
    let used = &mut [Use::Session {
        session: &mut session,
        auth: b"",
        attributes: CONTINUE,
    }];
    assert_eq!(
        client.call(LOCK_RESET, &[&lockout], used, &[], false).code,
        0x99d
    );
    client.hierarchy_call(LOCK_RESET, LOCKOUT, b"", &[]).ok();
}

#[test]
fn set_primary_policy_refuses_what_it_does_not_take() {
    let mut client = Client::new();
    let set = |client: &mut Client, hierarchy, policy: &[u8], hash: u16| {
        let mut params = sized(policy);
        params.extend_from_slice(&hash.to_be_bytes());
        client
            .hierarchy_call(SET_PRIMARY_POLICY, hierarchy, b"", &params)
            .code
    };
    // Only the lockout hierarchy's policy is kept: another is refused at
    // its handle, before any authorization.
    assert_eq!(set(&mut client, OWNER, &[1; 32], 0x000b), 0x184);
    assert_eq!(set(&mut client, LOCKOUT, &[1; 31], 0x000b), 0x1d5);
    assert_eq!(set(&mut client, LOCKOUT, &[1; 32], 0x0010), 0x1d5);
    assert_eq!(set(&mut client, LOCKOUT, &[1; 20], 0x0004), 0x2c3);
    assert_eq!(set(&mut client, LOCKOUT, &[], 0x0010), 0);
}

#[test]
fn dictionary_parameters_keep_the_count() {
    let mut client = Client::new();
    let parent = client.storage_primary(NO_DA, b"");
    let created = client.create(&parent, &sealed(USER_WITH_AUTH, &[]), b"pw", b"x");
    let item = client.load(&parent, &created);
    assert_eq!(client.unseal(&item, Use::Password(b"bad")).code, 0x98e);
    client.da_parameters(7, 80, 90);
    assert_eq!(client.property(0x20e), 1);
    assert_eq!(client.property(0x20f), 7);
    assert_eq!(client.property(0x210), 80);
    assert_eq!(client.property(0x211), 90);
    client.hierarchy_call(LOCK_RESET, LOCKOUT, b"", &[]).ok();
    assert_eq!(client.property(0x20e), 0);
}
