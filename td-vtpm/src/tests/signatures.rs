//! Signing and verification as td-secret's FIDO guest signer and its
//! ES256 verifier drive them.

#![allow(clippy::indexing_slicing, clippy::unwrap_used)]

use super::vectors::{run, started, Script};
use crate::crypto;
use crate::{NULL, PASSWORD};
use std::collections::VecDeque;

pub(crate) fn sized(bytes: &[u8]) -> Vec<u8> {
    let mut out = (bytes.len() as u16).to_be_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
}

/// A command; `password` adds one empty password session for the handle.
pub(crate) fn command(code: u32, handle: Option<u32>, password: bool, params: &[u8]) -> Vec<u8> {
    let mut out = vec![0x80, if password { 0x02 } else { 0x01 }, 0, 0, 0, 0];
    out.extend_from_slice(&code.to_be_bytes());
    if let Some(handle) = handle {
        out.extend_from_slice(&handle.to_be_bytes());
    }
    if password {
        out.extend_from_slice(&9u32.to_be_bytes());
        out.extend_from_slice(&PASSWORD.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0, 0]);
    }
    out.extend_from_slice(params);
    let len = out.len() as u32;
    out[2..6].copy_from_slice(&len.to_be_bytes());
    out
}

pub(crate) fn code(reply: &[u8]) -> u32 {
    u32::from_be_bytes(reply[6..10].try_into().unwrap())
}

/// The signer's template: unrestricted ECDSA signing, personalized.
pub(crate) fn template(attributes: u32) -> Vec<u8> {
    let mut public = vec![0x00, 0x23, 0x00, 0x0b];
    public.extend_from_slice(&attributes.to_be_bytes());
    public.extend_from_slice(&[
        0, 0, 0x00, 0x10, 0x00, 0x18, 0x00, 0x0b, 0x00, 0x03, 0x00, 0x10,
    ]);
    public.extend_from_slice(&sized(&[0x77; 32]));
    public.extend_from_slice(&sized(&[]));
    public
}

#[test]
fn a_null_hierarchy_signer_signs_and_its_public_key_verifies() {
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
    assert_eq!(code(&reply), 0, "{reply:02x?}");
    let handle = u32::from_be_bytes(reply[10..14].try_into().unwrap());
    let public_len = u16::from_be_bytes(reply[18..20].try_into().unwrap()) as usize;
    let public = reply[20..20 + public_len].to_vec();
    let x: [u8; 32] = public[public_len - 66..public_len - 34].try_into().unwrap();
    let y: [u8; 32] = public[public_len - 32..].try_into().unwrap();
    // The ticket is the null hierarchy's, with a proof digest.
    let mut at = 20 + public_len;
    let data_len = u16::from_be_bytes(reply[at..at + 2].try_into().unwrap()) as usize;
    at += 2 + data_len + 2 + 32;
    assert_eq!(&reply[at..at + 6], &[0x80, 0x21, 0x40, 0, 0, 7]);
    assert_eq!(&reply[at + 6..at + 8], &[0, 32]);

    let digest = [0x5d; 32];
    let mut params = sized(&digest);
    params.extend_from_slice(&[0x00, 0x10, 0x80, 0x24, 0x40, 0, 0, 7, 0, 0]);
    let reply = run(
        &mut tpm,
        &mut script,
        &command(0x15d, Some(handle), true, &params),
    );
    assert_eq!(code(&reply), 0, "{reply:02x?}");
    assert_eq!(&reply[14..18], &[0x00, 0x18, 0x00, 0x0b]);
    let r = &reply[20..52];
    let s = &reply[54..86];
    assert_eq!(
        (&reply[18..20], &reply[52..54]),
        (&[0, 32][..], &[0, 32][..])
    );
    assert!(crypto::verify(&x, &y, &digest, r, s));
    // RFC 6979: the same digest signs to the same integers.
    let again = run(
        &mut tpm,
        &mut script,
        &command(0x15d, Some(handle), true, &params),
    );
    assert_eq!(&again[20..86], &reply[20..86]);

    // The verifier's template: userWithAuth and sign, the point given.
    let mut external = template(0x40040);
    let len = external.len();
    external.truncate(len - 36);
    external.extend_from_slice(&sized(&x));
    external.extend_from_slice(&sized(&y));
    let mut params = sized(&[]);
    params.extend_from_slice(&sized(&external));
    params.extend_from_slice(&NULL.to_be_bytes());
    let reply = run(&mut tpm, &mut script, &command(0x167, None, false, &params));
    assert_eq!(code(&reply), 0, "{reply:02x?}");
    let verifier = u32::from_be_bytes(reply[10..14].try_into().unwrap());
    assert_eq!(reply[14..], sized(&crate::object::name(&external))[..]);
    let signature = |r: &[u8], s: &[u8]| {
        let mut params = sized(&digest);
        params.extend_from_slice(&[0x00, 0x18, 0x00, 0x0b]);
        params.extend_from_slice(&sized(r));
        params.extend_from_slice(&sized(s));
        command(0x177, Some(verifier), false, &params)
    };
    let reply = run(&mut tpm, &mut script, &signature(r, s));
    assert_eq!(reply[10..], [0x80, 0x22, 0x40, 0, 0, 7, 0, 0]);
    let mut wrong = s.to_vec();
    wrong[31] ^= 1;
    let reply = run(&mut tpm, &mut script, &signature(r, &wrong));
    assert_eq!(code(&reply), 0x2db);
    // LoadExternal refuses a private area; the client test below holds
    // its other refusals.
    let mut params = sized(&[1]);
    params.extend_from_slice(&sized(&external));
    params.extend_from_slice(&NULL.to_be_bytes());
    assert_eq!(
        code(&run(
            &mut tpm,
            &mut script,
            &command(0x167, None, false, &params)
        )),
        0x1d5
    );
}

/// A signer template with or without ECDSA named, through the client.
fn signer_template(ecdsa: bool) -> Vec<u8> {
    let mut public = vec![0x00, 0x23, 0x00, 0x0b];
    public.extend_from_slice(&0x40072u32.to_be_bytes());
    public.extend_from_slice(&[0, 0, 0x00, 0x10]);
    if ecdsa {
        public.extend_from_slice(&[0x00, 0x18, 0x00, 0x0b]);
    } else {
        public.extend_from_slice(&[0x00, 0x10]);
    }
    public.extend_from_slice(&[0x00, 0x03, 0x00, 0x10, 0, 0, 0, 0]);
    public
}

/// Sign's parameters: the digest, a scheme, and a ticket.
fn sign_params(digest: &[u8], scheme: &[u8], tag: u16, hierarchy: u32, ticket: &[u8]) -> Vec<u8> {
    let mut params = sized(digest);
    params.extend_from_slice(scheme);
    params.extend_from_slice(&tag.to_be_bytes());
    params.extend_from_slice(&hierarchy.to_be_bytes());
    params.extend_from_slice(&sized(ticket));
    params
}

#[test]
fn signature_commands_refuse_as_libtpms_does() {
    use crate::client::{self, Client, Use};
    let mut c = Client::new();
    let ecdsa = client::loaded_primary(c.primary(NULL, &signer_template(true), b"").ok());
    let bare = client::loaded_primary(c.primary(NULL, &signer_template(false), b"").ok());
    let digest = [0x5d; 32];
    let null_scheme = [0x00, 0x10];
    let sign = |c: &mut Client, key: &client::Loaded, params: &[u8]| {
        let entity = key.entity.clone();
        c.call(0x15d, &[&entity], &mut [Use::Password(b"")], params, false)
    };
    // ALG_NULL needs the key's own scheme.
    let params = sign_params(&digest, &null_scheme, 0x8024, NULL, &[]);
    assert_eq!(sign(&mut c, &bare, &params).code, 0x2d2);
    sign(&mut c, &ecdsa, &params).ok();
    // A ticket is tagged TPM_ST_HASHCHECK and names a hierarchy.
    let params = sign_params(&digest, &null_scheme, 0x8021, NULL, &[]);
    assert_eq!(sign(&mut c, &ecdsa, &params).code, 0x3d7);
    let params = sign_params(&digest, &null_scheme, 0x8024, 0x4000_0005, &[]);
    assert_eq!(sign(&mut c, &ecdsa, &params).code, 0x3c4);
    // A ticket with a digest must verify, even for an unrestricted key.
    let params = sign_params(&digest, &null_scheme, 0x8024, NULL, &[0; 32]);
    assert_eq!(sign(&mut c, &ecdsa, &params).code, 0x3e1);
    let proof = c.tpm.hierarchy_proof(NULL);
    let ticket = crypto::mac(&proof, &[&[0x80, 0x24], &digest]);
    let params = sign_params(&digest, &null_scheme, 0x8024, NULL, &ticket);
    sign(&mut c, &ecdsa, &params).ok();

    // LoadExternal: another hierarchy, a key that does not sign, a point
    // off the curve.
    let (x, y) = ecdsa.point();
    let (x, y) = (x.to_vec(), y.to_vec());
    let external = |template: Vec<u8>, x: &[u8], y: &[u8]| {
        let mut public = template[..template.len() - 4].to_vec();
        public.extend_from_slice(&sized(x));
        public.extend_from_slice(&sized(y));
        public
    };
    let load = |c: &mut Client, public: &[u8], hierarchy: u32| {
        let mut params = sized(&[]);
        params.extend_from_slice(&sized(public));
        params.extend_from_slice(&hierarchy.to_be_bytes());
        c.call(0x167, &[], &mut [], &params, true)
    };
    let public = external(signer_template(true), &x, &y);
    assert_eq!(load(&mut c, &public, client::OWNER).code, 0x3c5);
    let storage = external(client::storage(0), &x, &y);
    assert_eq!(load(&mut c, &storage, NULL).code, 0x2dc);
    let mut off = y.clone();
    off[31] ^= 1;
    let skewed = external(signer_template(true), &x, &off);
    assert_eq!(load(&mut c, &skewed, NULL).code, 0x2e7);
    c.flush(bare.entity.handle).ok();
    let reply = load(&mut c, &public, NULL).ok();
    let verifier = client::Loaded {
        entity: client::Entity {
            handle: reply.handle.unwrap(),
            name: client::take(&reply.params, 0).0.to_vec(),
        },
        public,
    };
    // A public-only key cannot sign.
    let params = sign_params(&digest, &null_scheme, 0x8024, NULL, &[]);
    assert_eq!(sign(&mut c, &verifier, &params).code, 0x19c);

    // VerifySignature by a key that does not sign answers for its
    // attributes.
    c.flush(ecdsa.entity.handle).ok();
    let parent = c.storage_primary(client::NO_DA, b"");
    let mut params = sized(&digest);
    params.extend_from_slice(&[0x00, 0x18, 0x00, 0x0b]);
    params.extend_from_slice(&sized(&[1; 32]));
    params.extend_from_slice(&sized(&[1; 32]));
    let entity = parent.entity.clone();
    assert_eq!(
        c.call(0x177, &[&entity], &mut [], &params, false).code,
        0x182
    );
}
