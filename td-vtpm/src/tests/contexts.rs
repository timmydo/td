//! Context swaps as the kernel's resource manager makes them: after each
//! command it saves every session and saves then flushes every object,
//! and loads them back before the next.

#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use super::signatures::{code, command, sized, template};
use super::vectors::{run, started, Script};
use crate::{Tpm, NULL, STATE_MAX};
use std::collections::VecDeque;

fn handle(reply: &[u8]) -> u32 {
    u32::from_be_bytes(reply[10..14].try_into().unwrap())
}

fn save(tpm: &mut Tpm, script: &mut Script, handle: u32) -> Vec<u8> {
    let reply = run(tpm, script, &command(0x162, Some(handle), false, &[]));
    assert_eq!(code(&reply), 0, "{reply:02x?}");
    reply[10..].to_vec()
}

fn load(tpm: &mut Tpm, script: &mut Script, context: &[u8]) -> Vec<u8> {
    run(tpm, script, &command(0x161, None, false, context))
}

fn flush(tpm: &mut Tpm, script: &mut Script, handle: u32) -> u32 {
    code(&run(
        tpm,
        script,
        &command(0x165, None, false, &handle.to_be_bytes()),
    ))
}

#[test]
fn objects_and_sessions_swap_out_and_back_once() {
    let mut script = Script {
        queue: VecDeque::new(),
        now: 0,
    };
    let mut tpm = started(&mut script);
    let mut params = sized(&[0, 0, 0, 0]);
    params.extend_from_slice(&sized(&template(0x40072)));
    params.extend_from_slice(&sized(&[]));
    params.extend_from_slice(&[0, 0, 0, 0]);
    let reply = run(
        &mut tpm,
        &mut script,
        &command(0x131, Some(NULL), true, &params),
    );
    assert_eq!(code(&reply), 0);
    let object = handle(&reply);
    let name = tpm.object(object).unwrap().name;

    // An object: saved, flushed, loaded back under a handle, unchanged.
    let context = save(&mut tpm, &mut script, object);
    assert_eq!(&context[8..16], &[0x80, 0, 0, 0, 0x40, 0, 0, 7]);
    assert_eq!(flush(&mut tpm, &mut script, object), 0);
    assert!(tpm.object(object).is_err());
    let reply = load(&mut tpm, &mut script, &context);
    assert_eq!(code(&reply), 0, "{reply:02x?}");
    assert_eq!(tpm.object(handle(&reply)).unwrap().name, name);
    // A changed blob fails its integrity check.
    let mut changed = context.clone();
    let last = changed.len() - 1;
    changed[last] ^= 1;
    assert_eq!(code(&load(&mut tpm, &mut script, &changed)), 0x1df);

    // A policy session: saved, unusable, loaded back with its policy.
    let mut params = sized(&[0x31; 16]);
    params.extend_from_slice(&sized(&[]));
    params.extend_from_slice(&[0x01, 0x00, 0x10, 0x00, 0x0b]);
    let reply = run(&mut tpm, &mut script, &command(0x176, None, false, &[]));
    assert_eq!(
        code(&reply),
        0x19a,
        "StartAuthSession needs its two handles"
    );
    let mut start = NULL.to_be_bytes().to_vec();
    start.extend_from_slice(&NULL.to_be_bytes());
    start.extend_from_slice(&params);
    let reply = run(&mut tpm, &mut script, &command(0x176, None, false, &start));
    assert_eq!(code(&reply), 0, "{reply:02x?}");
    let session = handle(&reply);
    let policy_code = command(0x16c, Some(session), false, &0x15eu32.to_be_bytes());
    assert_eq!(code(&run(&mut tpm, &mut script, &policy_code)), 0);
    let digest_command = command(0x189, Some(session), false, &[]);
    let digest = run(&mut tpm, &mut script, &digest_command);
    let context = save(&mut tpm, &mut script, session);
    assert_eq!(&context[8..16], &[3, 0, 0, 0, 0x40, 0, 0, 7]);
    assert_eq!(code(&run(&mut tpm, &mut script, &digest_command)), 0x910);
    let reply = load(&mut tpm, &mut script, &context);
    assert_eq!(handle(&reply), session);
    assert_eq!(run(&mut tpm, &mut script, &digest_command), digest);
    // A session context loads once; a saved session can be flushed.
    assert_eq!(code(&load(&mut tpm, &mut script, &context)), 0x1df);
    let again = save(&mut tpm, &mut script, session);
    assert_eq!(flush(&mut tpm, &mut script, session), 0);
    assert_eq!(code(&load(&mut tpm, &mut script, &again)), 0x1df);

    // Nothing saved survives a power cycle: Startup draws a new key.
    let another = handle(&reply_object(&mut tpm, &mut script));
    let context = save(&mut tpm, &mut script, another);
    let mut state = [0u8; STATE_MAX];
    let len = tpm.save(&mut state).unwrap();
    let mut tpm = Tpm::restore(&state[..len]).unwrap();
    // This Startup's null seed and context key, unlike the first's.
    script.queue.push_back(vec![1; 32]);
    script.queue.push_back(vec![2; 32]);
    let startup = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x44, 0, 0];
    assert_eq!(code(&run(&mut tpm, &mut script, &startup)), 0);
    assert_eq!(code(&load(&mut tpm, &mut script, &context)), 0x1df);
}

/// Another null-hierarchy signer, for a context to outlive a reboot.
fn reply_object(tpm: &mut Tpm, script: &mut Script) -> Vec<u8> {
    let mut params = sized(&[0, 0, 0, 0]);
    params.extend_from_slice(&sized(&template(0x40072)));
    params.extend_from_slice(&sized(&[]));
    params.extend_from_slice(&[0, 0, 0, 0]);
    let reply = run(tpm, script, &command(0x131, Some(NULL), true, &params));
    assert_eq!(code(&reply), 0);
    reply
}

mod through_the_client {
    use crate::client::*;
    use crate::wire::Writer;

    /// A context's hierarchy field, after its sequence and handle.
    const HIERARCHY_AT: usize = 12;

    fn unseal_use(session: &mut ClientSession, attributes: u8) -> Use<'_> {
        Use::Session {
            session,
            auth: b"pw",
            attributes,
        }
    }

    fn sealed_item(client: &mut Client, parent: &Loaded) -> Loaded {
        let template = sealed(USER_WITH_AUTH | NO_DA, &[]);
        let created = client.create(parent, &template, b"pw", b"data");
        client.load(parent, &created)
    }

    #[test]
    fn an_ended_session_has_no_context() {
        let mut client = Client::new();
        let parent = client.storage_primary(NO_DA, b"");
        let item = sealed_item(&mut client, &parent);
        let mut session = client.start(0x00, Some(&parent), true).unwrap();
        client.unseal(&item, unseal_use(&mut session, 0)).ok();
        assert_eq!(client.context_save(session.handle).err(), Some(0x910));
    }

    #[test]
    fn an_hmac_session_swaps_out_and_back_and_keeps_working() {
        let mut client = Client::new();
        let parent = client.storage_primary(NO_DA, b"");
        let item = sealed_item(&mut client, &parent);
        let mut session = client.start(0x00, Some(&parent), true).unwrap();
        client
            .unseal(&item, unseal_use(&mut session, CONTINUE))
            .ok();
        let context = client.context_save(session.handle).unwrap();
        assert_eq!(client.handles(0x0200_0000), Vec::<u32>::new());
        assert_eq!(client.handles(0x0300_0000), vec![session.handle]);
        assert_eq!(
            client
                .unseal(&item, unseal_use(&mut session, CONTINUE))
                .code,
            0x918
        );
        let reply = client.context_load(&context).ok();
        assert_eq!(reply.handle, Some(session.handle));
        client
            .unseal(&item, unseal_use(&mut session, CONTINUE))
            .ok();
    }

    #[test]
    fn loads_run_out_of_object_and_session_memory() {
        let mut client = Client::new();
        let parent = client.storage_primary(NO_DA, b"");
        let context = client.context_save(parent.entity.handle).unwrap();
        client.storage_primary(NO_DA, b"2");
        client.storage_primary(NO_DA, b"3");
        assert_eq!(client.context_load(&context).code, 0x902);

        let first = client.start(0x00, None, false).unwrap();
        client.start(0x00, None, false).unwrap();
        client.start(0x00, None, false).unwrap();
        let saved = client.context_save(first.handle).unwrap();
        client.start(0x01, None, false).unwrap();
        assert_eq!(client.context_load(&saved).code, 0x903);
    }

    #[test]
    fn loaded_availability_respects_the_tracked_sessions() {
        let mut client = Client::new();
        for _ in 0..2 {
            for _ in 0..3 {
                let session = client.start(0x00, None, false).unwrap();
                client.context_save(session.handle).unwrap();
            }
        }
        client.start(0x00, None, false).unwrap();
        client.start(0x00, None, false).unwrap();
        // Two loaded of three, but all eight tracked: none can be added.
        assert_eq!(client.property(0x203), 2);
        assert_eq!(client.property(0x205), 8);
        assert_eq!(client.property(0x204), 0);
        assert_eq!(client.property(0x206), 0);
        assert_eq!(client.start(0x00, None, false).err(), Some(0x903));
    }

    #[test]
    fn a_changed_sequence_handle_or_hierarchy_is_refused() {
        let mut client = Client::new();
        let parent = client.storage_primary(NO_DA, b"");
        let object = client.context_save(parent.entity.handle).unwrap();
        let session = client.start(0x01, None, false).unwrap();
        let other = client.start(0x01, None, false).unwrap();
        let saved = client.context_save(session.handle).unwrap();
        for (context, at, value) in [
            (&object, 7, object[7] ^ 1),
            (&object, HIERARCHY_AT + 3, 0x07),
            (&object, HIERARCHY_AT + 3, 0x0b),
            (&object, HIERARCHY_AT, 0x50),
            (&saved, 7, saved[7] ^ 1),
            (&saved, 11, other.handle as u8),
            (&saved, HIERARCHY_AT + 3, 0x01),
        ] {
            let mut changed = context.clone();
            changed[at] = value;
            assert_eq!(client.context_load(&changed).code, 0x1df, "{at}");
        }
        // An object context naming a handle that is neither a saved object
        // nor a session is refused for its handle.
        let mut changed = object.clone();
        changed[11] = 1;
        assert_eq!(client.context_load(&changed).code, 0x1cb);
        client.context_load(&saved).ok();
    }

    #[test]
    fn an_object_whose_hierarchy_disagrees_with_its_context_is_refused() {
        let mut client = Client::new();
        let parent = client.storage_primary(NO_DA, b"");
        let slot = (parent.entity.handle - 0x8000_0000) as usize;
        // An owner object sealed under the null hierarchy's keys: the MAC
        // holds, and the hierarchy inside does not match.
        let mut blob = [0u8; 1024];
        let mut writer = Writer::new(&mut blob);
        let object = client.tpm.objects[slot].as_ref().unwrap();
        crate::context::seal_object(&client.tpm, 99, NULL, object, &mut writer).unwrap();
        let len = writer.len();
        let mut context = 99u64.to_be_bytes().to_vec();
        context.extend_from_slice(&0x8000_0000u32.to_be_bytes());
        context.extend_from_slice(&NULL.to_be_bytes());
        context.extend_from_slice(&blob[..len]);
        client.flush(parent.entity.handle).ok();
        assert_eq!(client.context_load(&context).code, 0x1df);
    }

    #[test]
    fn startup_draws_a_new_context_key() {
        let mut client = Client::new();
        let parent = client.storage_primary(NO_DA, b"");
        let context = client.context_save(parent.entity.handle).unwrap();
        let key = client.tpm.context_key;
        // An owner object's proof survives the power cycle, so only the
        // context key refuses it.
        client.tpm.reset();
        client.startup();
        assert_ne!(client.tpm.context_key, key);
        assert_eq!(client.context_load(&context).code, 0x1df);
    }

    #[test]
    fn clear_voids_owner_and_endorsement_contexts_but_not_null_ones() {
        let mut client = Client::new();
        let owned = client.storage_primary(NO_DA, b"");
        let endorsed = loaded_primary(client.primary(ENDORSEMENT, &storage(NO_DA), b"").ok());
        let null = loaded_primary(client.primary(NULL, &storage(NO_DA), b"").ok());
        let contexts: Vec<Vec<u8>> = [&owned, &endorsed, &null]
            .iter()
            .map(|key| client.context_save(key.entity.handle).unwrap())
            .collect();
        client.flush(null.entity.handle).ok();
        client.hierarchy_call(CLEAR, PLATFORM, b"", &[]).ok();
        assert_eq!(client.context_load(&contexts[0]).code, 0x1df);
        assert_eq!(client.context_load(&contexts[1]).code, 0x1df);
        client.context_load(&contexts[2]).ok();
    }

    #[test]
    fn a_disabled_hierarchy_refuses_its_contexts() {
        let mut client = Client::new();
        let owned = client.storage_primary(NO_DA, b"");
        let context = client.context_save(owned.entity.handle).unwrap();
        let mut params = OWNER.to_be_bytes().to_vec();
        params.push(0);
        let reply = client.hierarchy_call(HIERARCHY_CONTROL, OWNER, b"", &params);
        reply.ok();
        assert_eq!(client.context_load(&context).code, 0x1c5);
    }
}
