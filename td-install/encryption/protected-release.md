# Protected release

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

The installed selector reads a protected header by its tokens: tpm-pin,
fido2 or recovery-key tokens and no first-boot or device-bound one,
td-protector refusing any mixture outside the upgrade's states
("Re-encrypting upgrade"). Its release order keeps the device-bound
order's rules (no C parser before the cap, the cap after every attempt,
the plan only after the cap, the TPM wait) and replaces steps 2 and 3:

1. td's reader loads the header, as step 1.
2. Before the cap, the release loop runs on the consoles, each entry
   one run of secret-line, read and zeroed as the recovery key is
   ("Selector release"), with no limit on entries; end of input or a
   failed applet halts as there.
   - **Chain check.** In the TPM-primary shape td-protector first checks
     that the tpm-pin object can release here, asking for nothing and
     costing no attempt: the policy digest over the PCRs the token
     names as they read now, a literal-zero PCR 12, PolicyAuthValue and
     Unseal must equal the sealed public area's authPolicy; the storage
     primary's Name must equal the token's; and the TPM must load the
     object, which verifies its private area. With two tpm-pin tokens
     (an update's pre-seal, "Selector update") either may pass.
   - **Warning.** When no tpm-pin object passes although the TPM loads
     one, before any other prompt the console prints `td: WARNING: this
     machine's boot chain is not the one td sealed. Firmware, its
     settings or option ROMs, Secure Boot, or td's selector changed. If
     you did not change them, someone may have: a security key or the
     recovery key used now unlocks the disk for whatever is running.`
     A Load refusal or another primary prints that the TPM was cleared,
     replaced or is being intercepted. No TPM device, no SHA-256 bank
     or a lockout each print their own line. The warning is the genuine
     selector's: a counterfeit selector prints none ("Threat and
     limits").
   - **TPM PIN.** When an object passes and the TPM is not locked out,
     the selector prints how many attempts remain
     (`TPM_PT_MAX_AUTH_FAIL` less `TPM_PT_LOCKOUT_COUNTER`) and prompts
     `td PIN (empty for another way): `. An entry the codec refuses
     prompts again; an admitted one runs Unseal, and a wrong PIN
     prompts again with the new count. In the FIDO2-primary shape the
     loop starts at the next prompt.
   - **Another way.** The prompt is `td: connect one security key and
     press Enter, or type the recovery key: `. An empty entry starts
     the selector's FIDO2 worker ("FIDO2 protectors"), which requires
     exactly one connected FIDO device, identifies its credential among
     the header's fido2 tokens by a silent assertion, reads its PIN
     retries, and prompts `td security key PIN (N attempts left): `;
     after the PIN it prints `td: touch your security key`.
     TOKEN-LOGIN.md's PIN statuses and a key not enrolled here are
     console lines that return to this prompt. A fido2 token whose public
     key is not a valid P-256 point is named on the console and left
     out of the identification, so no key can answer for it; with none
     left the console says the volume holds no usable security key and
     the prompt returns. Each Enter starts one worker under its own
     two-minute deadline. Any other entry goes to
     the recovery-key codec, whose refusals prompt again; an admitted
     key is held for its test after the cap, and ends TPM attempts for
     this boot.
   - **Reseal.** When a FIDO2 token or the recovery key was chosen in
     the TPM-primary shape and no tpm-pin object passed (a changed
     chain, an object the TPM no longer loads under the recorded
     primary, or none on the header), and the TPM has a SHA-256 bank
     with PCR 4 and PCR 9 measured and may be sealed to (the pre-cap
     rule in "Lockout"), and a lockout token is on the header to anchor
     the seal ("Bus"), the console warns that
     confirming binds release to this boot chain and retires every
     other tpm-pin protector, and asks, as the device-bound reseal does;
     exactly `reseal` confirms. Confirmed, it prompts `td new PIN: ` and
     `td new PIN again: ` until two entries the codec admits are equal,
     seals a fresh secret to the observed values and a literal-zero PCR
     12, and unseals it once with that PIN, requiring the same secret:
     PCR 12 is still zero, so unlike the device-bound reseal this one is
     verified before the cap. A failed seal or verification says so and
     keeps nothing. A re-seal requires the storage primary the tpm-pin
     tokens on live keyslots recorded ("Bus"). So a TPM whose primary is
     another, a cleared or replaced one among them, is offered none and
     keeps only the security keys and the recovery key at boot until
     protector management's TPM re-enrollment ("Protector management").
     An orphaned token, whose keyslot a cut plan killed, counts for
     none. After the cap a sealed object's keyslot is added only under
     the primary a verified lockout token records ("Bus"), a first seal
     included.
     With no lockout token on the header no reseal is offered, since its
     keyslot would never be added and its seal would send the new PIN's
     authValue for nothing: the console says that this boot takes the
     lockout, and the next boot by a security key or the recovery key
     offers the reseal under the token that take writes. A TPM-primary
     header with no tpm-pin token shows the changed-chain warning before
     any prompt, whatever removed them.
     With a TPM-clear or re-enrollment request on the header no reseal
     is offered either, before the tag can be verified, since carrying
     the request out would retire it ("Protector management").
     A key whose keyslot test fails after the cap discards a confirmed
     reseal, so a key that opens nothing cannot confirm one for the next
     key's release. The FIDO2-primary shape has no tpm-pin protector and
     offers none.
   - **Requests.** After a PIN release, a requested PIN change
     ("Protector management") or else a staged selector update's
     pre-seal ("Selector update") runs here, before the cap; never both
     in one boot, so a staged update waits for the next PIN boot.
3. The cap runs as step 4, whenever a TPM device exists. A FIDO2 token
   and the recovery key release without a TPM, so a selector that found
   none still boots; the cap is then skipped with its console line, and
   PCR 12 stays open to a TPM the kernel exposes later, whose tpm-pin
   protector still needs the PIN.
4. After the cap the released keyslot is tested with its secret: the
   recovery key on the keyslot its marker names, where a wrong key
   prompts again for a security key or the recovery key, since neither
   needs the TPM. The selector then opens the mapping and takes the
   volume key with the released secret, as the device-bound order
   does, and under Secure Boot verifies `TDCONFIG` against the volume
   before it selects or verifies anything ("Firmware
   authentication"). The plan then runs as step 5: a request whose tag
   fails, one declined and a re-enrollment on the recorded primary are
   removed first ("Protector management"), a PIN change a confirmed
   reseal supersedes with the reseal's plan, and a clear whose TPM the
   lockout step cannot prove, or that TPM2_Clear itself refuses, at that
   step; a confirmed reseal's keyslot, or a requested PIN change's, is
   added under the released secret, its token imported and its keyslot
   tested, then every other tpm-pin keyslot and token is retired, and
   orphans are removed under the protected rules (td-protector,
   "Protected roles"); then a confirmed re-enrollment's retirement of
   the stale tpm-pin and lockout tokens, or a confirmed clear's on a TPM
   whose primary already changed. The lockout take or proof, the
   counter, a confirmed TPM clear with its retirements, and a staged
   update's authentication, import and commit follow in that order, each
   needing the volume key or the open volume, and a carried-out request
   is removed just before the first write that changes the state its tag
   covers; with a confirmed reseal the take or proof runs before the
   reseal's plan, which runs only once it succeeded ("Lockout"). The
   selector then selects, writes the admission record ("Verified account
   handoff"), and hands off as today.

The deployment initramfs's post-cap check ("Boot and authority
boundaries") tries each tpm-pin token by PolicyPCR alone, keyslot-less
ones included, which the closed cap refuses with `TPM_RC_VALUE` before
any authorization: it never sends Unseal or a PIN. A PolicyPCR that
passes halts as a release does, and so does every other outcome but
that refusal and a TPM without a SHA-256 bank, which go on to the next
token: a check that cannot tell the cap held fails closed. A fido2 token and the recovery key release nothing
without a person, so the check attempts neither.

**Threat and limits.** A finder of the powered-off machine, or of its
disk, needs the PIN with this TPM on this boot chain, or an enrolled
token with its PIN, or the recovery key: the TPM gives 32 guesses and
then one per ten minutes, subject to the firmware-TPM rollback above,
and a FIDO2 token its own retry counter. Without "Firmware
authentication", nothing authenticates the selector before it runs.
Anyone who can write the ESP while the machine is away from its owner
can replace `BOOTX64.EFI` or `INITRD` with a look-alike prompt. PCR
binding makes the TPM refuse release to that code, but cannot stop it
recording the PIN, and a second visit can restore the genuine selector
and type the recorded PIN: TPM plus PIN without Secure Boot does not
withstand an attacker with two visits. Secure Boot with a firmware setup
password closes that path; Secure Boot alone does not ("Firmware
authentication"). Nor does the tier protect a running or suspended
machine, whose key is in RAM (Scope), a PIN observed as it is typed, or
a TPM bus interposer present at the lockout take, which every later
seal is anchored to ("Bus"). An interposer that can also write the disk
can delete the tpm-pin tokens, so that the next confirmed reseal is a
first seal salted to its primary: no keyslot is added for that object,
but the interposer obtains the new PIN's authValue and can guess that
PIN offline. Deleting the lockout token as well makes the next take
trust on first use again: that boot offers no reseal, its take under
the interposer records the interposer's primary, and a reseal on a
later boot is then anchored to it. The header is not authenticated, so
only the owner's reading of the warning stands between such an
interposer and that later reseal: every such boot shows the
changed-chain warning before any prompt, since a TPM-primary header
with no tpm-pin token always does ("Protected release").
