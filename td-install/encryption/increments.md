# Independently landable increments

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

8. Exercise the protected tier's TPM PIN release, FIDO2 primary and
   recovery, verified account handoff, predicted selector update,
   re-encrypting upgrade and protector management together before
   activation, and offer firmware authentication ("Protected tier").
   Each sub-increment below is independently landable and each commit
   green. None is reachable through td's own operations before item 9:
   td-authd refuses every storage operation in a production build, so
   only root running the worker directly, as the oracles do, writes a
   protected or upgrading header. The installed selector's protected
   paths are reachable through a forged header by anyone who can write
   the disk, so every selector commit tests that forged headers fail
   closed. A commit that changes the shipped selector or deployment
   initramfs runs `check integration` by hand, and `native-boot-encrypted`
   keeps passing unchanged on device-bound headers. Its commits, in
   order:
   - **8h, the combined oracle.** td-vmm's USB HID FIDO device, which
     presents the host's virtual FIDO2 authenticator on its xHCI, and
     td-vmm's record of TPM traffic ("Acceptance evidence"); then
     `native-boot-protected` with every leg below, which are also the
     evidence of a protected release over the selector's real FIDO2
     worker transport. The hardware evidence follows it and precedes
     item 9.
   - **8i, firmware authentication (optional).** The sealed selector
     image's recipe (the second kernel build with the selector initramfs
     built in, `CMDLINE_OVERRIDE` and `noinitrd`, its configuration
     check, and `/lib/td-boot/selector.efi` in the root image) and the
     kernel's `EFIVAR_FS` pin; the selector's `TDCONFIG` reading, PCR 9
     extension and recorded event, and the `config` token and its check
     after release; td-tpm's RSA signing keys, TPM2_Sign, PolicyOR and
     TPM2_ObjectChangeAuth; td-install's DER, X.509, signature-list,
     authenticated-variable and Authenticode writers (pure);
     `secure-boot-enroll` in its two steps, with its current-boot PCR 2
     handoff, option-ROM refusal
     and readback, PCR 7 from the measured state, signing in the staged
     update, and the db key's rebinding in the PIN change; and its
     oracle legs. It may land before or after item 9, which it does not
     gate; the owner may defer or drop it.
9. Activate the protected tier only with trusted login/lock
   (td-login/TOKEN-LOGIN.md) and operation consent, with no automatic login
   in that profile, and only with `su` and root's empty shadow field
   retired, as
   `applications/privilege-separation.md#administration-today-and-retiring-the-escape-hatch`
   specifies. Activation lifts td-authd's refusal of the protected
   tier's storage operations and adds their disclosures; it requires 8h
   and its hardware evidence, not 8i.
