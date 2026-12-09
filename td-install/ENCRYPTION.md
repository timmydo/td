# Disk encryption and session unlock

This document complements [deployment installation](DESIGN.md) and
[protected elevation](../applications/privilege-separation.md#elevation).
It defines two tiers over one volume format. The **device-bound** tier is
the target default installation: it encrypts storage with no interaction
at boot and binds it to this machine's TPM and boot chain. The
**protected** tier is the lost-laptop target: hardware-backed PIN unlock
and authenticated login. A device-bound volume upgrades to the protected
tier by replacing protectors and its volume key, never by reinstalling.

The live installer installs device-bound storage on a machine with a
usable TPM 2.0 and a keyboard console, unless the person chooses
unencrypted storage on the review, and unencrypted storage otherwise
("Activation"); the installed account logs in automatically either way.
Device binding protects a disk read away from its machine, not a lost
one. No increment may describe enrollment, disk confidentiality beyond
that, or protected login as shipped until its complete boot and recovery
path passes the acceptance tests ("Acceptance evidence").
The TPM-free login-key tier in
[td-login/TOKEN-LOGIN.md](../td-login/TOKEN-LOGIN.md) is an authentication
tier over either storage state, not a third storage tier: it replaces
automatic login with a FIDO2 key and PIN at boot and lock. Its scope,
including what it leaves unprotected, is stated there.

## Scope

The protected tier protects private data when a laptop is lost while
powered off or locked:
the finder may copy its disk, boot another OS, or try the login screen.
Trust the kernel, firmware and td's isolated authentication UI. Invasive
hardware attacks, memory extraction, prior compromise, and an attacker at
an already-unlocked desktop are outside this scope. A locked running or
suspended machine still holds storage keys in RAM and relies on session
isolation; it does not regain the powered-off confidentiality boundary.

Use LUKS2 over kernel dm-crypt, initially AES-XTS, around the whole td Btrfs
volume: deployments and `@var`, including homes, logs and credentials. The
EFI partition and partition/enrollment metadata remain readable. Deployment
payloads stay hash-verified, and nothing signs them (DESIGN.md §6):
encryption does not authenticate mutable sectors or prevent replay.
Authenticated sectors and general anti-rollback storage are separate work.
Encryption applies only to fresh installs; no plaintext volume is converted
in place, and there is no erasure claim about historical plaintext copies.
Recipe-built file images, including the stock VM, stay unencrypted: a build
cannot hold a volume key without placing it in a store output.

## Authentication and recovery

This section and "Boot and authority boundaries" govern the protected
tier except where they name the device-bound tier; "Protected tier"
specifies how. Protected unlock is **TPM 2.0 plus PIN**. The PIN
authorizes a hardware-held secret with persistent dictionary-attack
protection, not a short LUKS passphrase susceptible to offline guessing.
Release also requires an approved measured boot state. In this tier TPM
possession alone never logs a person in. An enrolled
**FIDO2 token plus PIN** is an alternative primary method and the
recovery method when the TPM is lost or replaced. Require the token's
`hmac-secret` capability and user verification; touch alone is
insufficient. These are alternative protectors, not a requirement to
present both devices. The recovery key remains a recovery protector
beside them; "Protectors and shapes" states the minimums every shape
keeps.

Enrollment generates a random volume key on the machine, binds protectors
to an explicit account, and verifies primary and recovery unlock before
declaring success. Recovery must not require the failed TPM or its old
PCR state. It enters a
trusted recovery flow, not an automatic desktop login; replacing a protector
requires fresh authentication. Never silently create a plaintext fallback,
clear a TPM, reset a token, or discard the last working protector.

Keep the PIN, volume key and authentication proofs out of recipes, store
outputs, logs, argv, environment variables and persistent temporary files.
Public enrollment metadata and wrapped key material may remain outside the
encrypted volume so that unlock is not circular. Treat them as untrusted
bounded input. Protect enrollment updates against interruption, and document
that old disk/header backups can retain revoked protectors.

One verified primary authentication unlocks storage and admits its enrolled
account to one fresh session. Carry account identity and a non-replayable
authentication result across boot stages; a mounted disk is not login proof.
Resume and screen unlock require authentication again, without admitting a
new desktop or revealing the old one first. No disk swap or hibernation
is enabled until encrypted resume and key lifetime are specified and
tested. Existing TPM application-secret enrollment is a different format
and policy; it is not a disk protector or recovery path.

## Parts

The rest of this specification is one file per part under
`encryption/`. A citation of a section of this document by its quoted
name names the part, or the Protected tier section, listed here; read
the one a task reaches.

- [Device-bound default](encryption/device-bound-default.md)
- [Planned: encrypted reinstall from live USB](encryption/encrypted-reinstall.md),
  with "Identity and preservation", "Commit order and protector
  replacement" and "Implementation increments and acceptance"
- [Device-bound formatting](encryption/device-bound-formatting.md)
- [Selector release](encryption/selector-release.md)
- [Keyboard console](encryption/keyboard-console.md)
- [Activation](encryption/activation.md)
- [Boot and authority boundaries](encryption/boot-and-authority.md)
- [Protected tier](encryption/protected-tier.md), with "Protectors and
  shapes"; its other sections each have a file:
  - [PIN and dictionary-attack policy](encryption/protected-pin-policy.md)
  - [Protected release](encryption/protected-release.md)
  - [FIDO2 protectors](encryption/protected-fido2.md)
  - [Changed boot chains and updates](encryption/protected-boot-chain-changes.md)
  - [Selector update](encryption/protected-selector-update.md)
  - [Passkey storage primary](encryption/protected-passkey-storage.md)
  - [Verified account handoff](encryption/protected-account-handoff.md)
  - [Re-encrypting upgrade](encryption/protected-reencrypting-upgrade.md)
  - [Protector management](encryption/protected-protector-management.md)
  - [Firmware authentication (optional)](encryption/protected-firmware-authentication.md)
  - [Unsafe and syscall surfaces](encryption/protected-unsafe-surfaces.md)
- [Independently landable increments](encryption/increments.md)
- [Acceptance evidence](encryption/acceptance-evidence.md)
