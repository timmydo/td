# Changed boot chains and updates

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

Release values change only with the selector or the firmware:
deployment updates, rollback and the `previous` fallback never change
them ("Boot and authority boundaries"). td's own selector updates are
predicted and sealed ahead ("Selector update"), so the boot after one
asks only for the PIN. Everything else that moves PCR 4, PCR 7 or PCR 9
fails the chain check before any PIN is asked and shows the warning: a
firmware update td does not perform, changed firmware settings, option
ROMs or Secure Boot state, a load option, and a mispredicted update.
The owner then releases with an enrolled FIDO2 token or the recovery
key and confirms the reseal ("Protected release"), and later boots take
the PIN again. A cleared or replaced TPM fails the same check and shows
the warning, but its storage primary is not the one the tpm-pin and
lockout tokens record, which no boot can tell from an interposer's
("Bus"): it is offered no reseal and its lockout is not taken. The
owner releases with a FIDO2 token or the recovery key, then re-adds TPM
plus PIN through protector management's TPM re-enrollment, trust on
first use on the new primary ("Protector management"). There is no PolicyAuthorize, signing
key or NV counter; every seal is exact PolicyPCR over values the genuine
selector observed or computed.

**Threat and limits.** A changed chain cannot obtain release without a
token or the recovery key; a cleared TPM costs the tpm-pin protector,
never the volume. A firmware update needs one of them at the next boot,
so one must stay reachable.
