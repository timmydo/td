//! td-tpm's session vectors (td-tpm/tests/session_vectors.txt, from an
//! independent Python model of the TPM side) replayed against this TPM.
//! Where a vector fixes everything the TPM would choose, the reply must
//! match byte for byte; where it fixes the TPM's own private choices
//! (a wrapped private area, a unique value), the session layer is checked.

#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

use crate::crypto::{kdfa, kdfa_block, kdfe, SessionValue};
use crate::object::{sealed, Object, Secret, TRANSIENT};
use crate::session::{Kind, Session};
use crate::state::Auth;
use crate::{Environment, Tpm, OWNER, RESPONSE_MAX};
use std::collections::VecDeque;
use td_primitives::ec::p256::SecretKey;

const VECTORS: &str = include_str!("../../../td-tpm/tests/session_vectors.txt");
const UNSEAL: u32 = 0x15e;

fn vector(name: &str) -> Vec<u8> {
    let line = VECTORS
        .lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .unwrap_or_else(|| panic!("no vector {name}"));
    let hex = line.split_whitespace().nth(1).unwrap();
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        .collect()
}

fn array(name: &str) -> [u8; 32] {
    vector(name).try_into().unwrap()
}

/// Entropy the test scripts: each request takes the next value whole.
pub(crate) struct Script {
    pub(crate) queue: VecDeque<Vec<u8>>,
    pub(crate) now: u64,
}

impl Environment for Script {
    fn random(&mut self, out: &mut [u8]) {
        match self.queue.pop_front() {
            Some(next) => out.copy_from_slice(&next),
            None => out.fill(0x5a),
        }
    }

    fn milliseconds(&mut self) -> u64 {
        self.now
    }
}

pub(crate) fn started(script: &mut Script) -> Tpm {
    let mut tpm = Tpm::manufacture(script);
    let mut response = [0u8; RESPONSE_MAX];
    let startup = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x44, 0, 0];
    assert_eq!(tpm.execute(script, 0, &startup, &mut response), 10);
    tpm
}

pub(crate) fn run(tpm: &mut Tpm, script: &mut Script, command: &[u8]) -> Vec<u8> {
    let mut response = [0u8; RESPONSE_MAX];
    let len = tpm.execute(script, 0, command, &mut response);
    response[..len].to_vec()
}

/// The vector's storage primary in slot 0: its public area and Name, a
/// protection seed of our own.
fn primary(tpm: &mut Tpm) {
    let object = Object::new(
        OWNER,
        &vector("primary_public"),
        &OWNER.to_be_bytes(),
        Auth::EMPTY,
        Secret::Ecc([7; 32]),
        [9; 32],
    )
    .unwrap();
    assert_eq!(object.name.to_vec(), vector("primary_name"));
    tpm.objects[0] = Some(object);
}

pub(crate) fn session(kind: Kind, key: [u8; 32], nonce_tpm: [u8; 32]) -> Session {
    Session {
        kind,
        key,
        key_len: 32,
        nonce_tpm,
        symmetric: true,
        policy: [0; 32],
        auth_value: false,
        command_code: None,
        pcr_counter: None,
        saved: None,
    }
}

#[test]
fn the_salt_and_session_keys_are_the_models() {
    let salt = kdfe(
        &vector("z"),
        b"SECRET",
        &vector("ephemeral_x"),
        &vector("primary_x"),
    );
    assert_eq!(salt, array("salt"));
    for label in ["policy", "hmac"] {
        let key = kdfa(
            &salt,
            b"ATH",
            &[&vector(&format!("{label}_nonce_tpm"))],
            &[&crate::crypto::digest(&[format!(
                "td-tpm/session-vector/{label}/caller"
            )
            .as_bytes()])],
        );
        assert_eq!(key, array(&format!("{label}_key")), "{label}");
    }
    // CFB both ways under the policy session's value.
    let value = SessionValue::new(&vector("policy_key"), &vector("auth_trimmed")).unwrap();
    for (name, newer, older) in [
        ("cfb_command", "cfb_caller", "cfb_tpm"),
        ("cfb_response", "cfb_tpm", "cfb_caller"),
    ] {
        let plain = vector("cfb_plain");
        let mut sized = (plain.len() as u16).to_be_bytes().to_vec();
        sized.extend_from_slice(&plain);
        value
            .crypt_first(&mut sized, &vector(newer), &vector(older), true)
            .unwrap();
        assert_eq!(sized[2..], vector(name)[..], "{name}");
    }
}

/// td-tpm's rows from NIST and the TCG, which its session.rs explains.
#[test]
fn the_kdfs_give_nist_s_and_tcg_s_published_answers() {
    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }
    let (mut kdfe_rows, mut kdfa_rows) = (0, 0);
    for line in include_str!("../../../td-tpm/tests/published_vectors.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
    {
        match line.split(' ').collect::<Vec<_>>()[..] {
            ["kdfe", scalar, x, y, info, z, out] => {
                let secret = SecretKey::from_bytes(&hex(scalar).try_into().unwrap()).unwrap();
                let shared = secret.agree(&[vec![4], hex(x), hex(y)].concat()).unwrap();
                assert_eq!(shared.to_vec(), hex(z));
                let info = hex(info);
                let zero = info.iter().position(|byte| *byte == 0).unwrap();
                let (party_u, party_v) = info[zero + 1..].split_at(8);
                let derived = kdfe(&shared, &info[..zero], party_u, party_v);
                let out = hex(out);
                assert_eq!(derived[..out.len()], out);
                kdfe_rows += 1;
            }
            ["kdfa", key, label, context_u, context_v, bits, out] => {
                let derived = kdfa_block(
                    &hex(key),
                    &hex(label),
                    &[&hex(context_u)],
                    &[&hex(context_v)],
                    bits.parse().unwrap(),
                );
                let out = hex(out);
                assert_eq!(derived[..out.len()], out);
                kdfa_rows += 1;
            }
            _ => panic!("row"),
        }
    }
    assert_eq!((kdfe_rows, kdfa_rows), (3, 1));
}

#[test]
fn a_trial_session_computes_the_models_policy_digest() {
    let mut script = Script {
        queue: VecDeque::new(),
        now: 0,
    };
    let mut tpm = started(&mut script);
    tpm.sessions[0] = Some(session(Kind::Trial, [0; 32], [1; 32]));
    let handle = 0x0300_0000u32;
    let plain = |code: u32, params: &[u8]| {
        let mut command = vec![0x80, 0x01];
        command.extend_from_slice(&(14 + params.len() as u32).to_be_bytes());
        command.extend_from_slice(&code.to_be_bytes());
        command.extend_from_slice(&handle.to_be_bytes());
        command.extend_from_slice(params);
        command
    };
    let mut pcr = vec![0, 32];
    pcr.extend_from_slice(&vector("pcr_digest"));
    pcr.extend_from_slice(&[0, 0, 0, 1, 0, 0x0b, 3, 0x10, 0x12, 0]);
    for (code, params) in [
        (0x17f, pcr),
        (0x16b, vec![]),
        (0x16c, UNSEAL.to_be_bytes().to_vec()),
    ] {
        assert_eq!(run(&mut tpm, &mut script, &plain(code, &params)).len(), 10);
    }
    let digest = run(&mut tpm, &mut script, &plain(0x189, &[]));
    assert_eq!(digest[12..], vector("auth_policy")[..]);
}

#[test]
fn unseal_in_the_salted_policy_session_answers_the_models_reply_exactly() {
    let mut script = Script {
        queue: VecDeque::new(),
        now: 0,
    };
    let mut tpm = started(&mut script);
    primary(&mut tpm);
    let mut object = Object::new(
        OWNER,
        &vector("object_public"),
        &tpm.objects[0].as_ref().unwrap().qualified,
        Auth::new(&vector("auth")).unwrap(),
        sealed(&vector("payload")).unwrap(),
        [3; 32],
    )
    .unwrap();
    object.policy.copy_from_slice(&vector("auth_policy"));
    tpm.objects[1] = Some(object);
    let mut policy = session(Kind::Policy, array("policy_key"), array("policy_nonce_tpm"));
    policy.policy = array("auth_policy");
    policy.auth_value = true;
    policy.command_code = Some(UNSEAL);
    tpm.sessions[0] = Some(policy);
    script.queue.push_back(vector("unseal_reply_tpm"));
    let reply = run(&mut tpm, &mut script, &vector("unseal"));
    assert_eq!(reply, vector("unseal_reply"));
    // continueSession was clear: the session is gone.
    assert!(tpm.sessions[0].is_none());
    assert_eq!(TRANSIENT + 1, 0x8000_0001);
}

#[test]
fn create_in_the_salted_hmac_session_decrypts_and_answers_with_a_valid_hmac() {
    let mut script = Script {
        queue: VecDeque::new(),
        now: 0,
    };
    let mut tpm = started(&mut script);
    primary(&mut tpm);
    tpm.sessions[0] = Some(session(
        Kind::Hmac,
        array("hmac_key"),
        array("hmac_nonce_tpm"),
    ));
    let mut command = vector("create");
    // The model numbers every session 0x03000000; an HMAC session here
    // answers to 0x02000000. The handle is outside the HMAC.
    let at = 10 + 4 + 4;
    assert_eq!(command[at..at + 4], [3, 0, 0, 0]);
    command[at] = 2;
    script.queue.push_back(vec![0x11; 32]); // seedValue
    script.queue.push_back(vector("create_reply_tpm"));
    let reply = run(&mut tpm, &mut script, &command);
    assert_eq!(&reply[6..10], &[0, 0, 0, 0], "{reply:02x?}");
    let size = u32::from_be_bytes(reply[10..14].try_into().unwrap()) as usize;
    let parameters = &reply[14..14 + size];
    let mut area = &reply[14 + size..];
    assert_eq!(&area[..2], &[0, 32]);
    assert_eq!(&area[2..34], &vector("create_reply_tpm")[..]);
    assert_eq!(area[34], 0x20);
    area = &area[35..];
    let rp_hash = crate::crypto::digest(&[&[0; 4], &0x153u32.to_be_bytes(), parameters]);
    let value = SessionValue::new(&vector("hmac_key"), &[]).unwrap();
    let expected = value
        .hmac(
            &rp_hash,
            &vector("create_reply_tpm"),
            &vector("create_caller"),
            [&[], &[]],
            0x20,
            &[1],
        )
        .unwrap();
    assert_eq!(&area[..2], &[0, 32]);
    assert_eq!(&area[2..], &expected[..]);
    // The created public area is the template with its unique filled.
    let public_len = u16::from_be_bytes(parameters[0..2].try_into().unwrap()) as usize;
    let private_end = 2 + public_len;
    let public_size =
        u16::from_be_bytes(parameters[private_end..private_end + 2].try_into().unwrap()) as usize;
    let public = &parameters[private_end + 2..private_end + 2 + public_size];
    let template = vector("object_template");
    assert_eq!(public[..template.len() - 2], template[..template.len() - 2]);
    let unique = crate::crypto::digest(&[&[0x11; 32], &vector("payload")]);
    assert_eq!(
        public[template.len() - 2..],
        [&[0, 32][..], &unique].concat()[..]
    );
}

#[test]
fn the_lockout_commands_in_a_salted_hmac_session_answer_the_models_replies_exactly() {
    let lockout = vector("lockout_auth");
    for (label, before) in [
        ("change_auth", &[][..]),
        ("set_primary_policy", &lockout[..]),
        ("da_parameters", &lockout[..]),
        ("lock_reset", &lockout[..]),
        ("clear", &lockout[..]),
    ] {
        let mut script = Script {
            queue: VecDeque::new(),
            now: 0,
        };
        let mut tpm = started(&mut script);
        tpm.persistent.lockout_auth = Auth::new(before).unwrap();
        tpm.sessions[0] = Some(session(
            Kind::Hmac,
            array("hmac_key"),
            array("hmac_nonce_tpm"),
        ));
        let mut command = vector(label);
        let at = 10 + 4 + 4;
        assert_eq!(command[at..at + 4], [3, 0, 0, 0], "{label}");
        command[at] = 2;
        if label == "clear" {
            // The new storage seed, then the owner and endorsement proofs.
            for byte in [0x33, 0x34, 0x35] {
                script.queue.push_back(vec![byte; 32]);
            }
        }
        script
            .queue
            .push_back(vector(&format!("{label}_reply_tpm")));
        tpm.persistent.dictionary.failed = 2;
        tpm.persistent.lockout_policy = Some([4; 32]);
        let reply = run(&mut tpm, &mut script, &command);
        assert_eq!(reply, vector(&format!("{label}_reply")), "{label}");
        let state = &tpm.persistent;
        match label {
            "change_auth" => assert_eq!(state.lockout_auth.value(), &lockout[..31]),
            "set_primary_policy" => assert_eq!(state.lockout_policy, None),
            "da_parameters" => {
                // The count is kept, as after the reference's errata.
                let dictionary = state.dictionary;
                let values = (dictionary.failed, dictionary.max, dictionary.recovery);
                assert_eq!(values, (2, 32, 600));
                assert_eq!(dictionary.lockout_recovery, 86400);
            }
            "lock_reset" => assert_eq!(state.dictionary.failed, 0),
            _ => {
                assert_eq!(state.lockout_auth.value(), b"");
                assert_eq!(state.storage_seed, [0x33; 32]);
                assert_eq!(state.owner_proof, [0x34; 32]);
                assert_eq!(state.endorsement_proof, [0x35; 32]);
                assert_eq!(state.lockout_policy, None);
            }
        }
    }
}
