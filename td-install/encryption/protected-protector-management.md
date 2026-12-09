# Protector management

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

On a protected volume, `td-install storage-operation` can change the
protectors in six ways. Each is one storage operation under td-authd's
physical consent (td-authd/DESIGN.md amendment 10, "Protector
management").

| Operation | Effect | Carried out |
| --- | --- | --- |
| Add a key | Adds one FIDO2 token | At once, by the running system |
| Remove a key | Removes one FIDO2 token | At once, by the running system |
| Remove the recovery key | Removes the recovery-key protector | At once, by the running system |
| Change the PIN | Requests a new TPM PIN | By the selector, at the next PIN boot |
| Clear the TPM | Requests TPM2_Clear | By the selector, at the next boot |
| Re-enroll the TPM | Requests adoption of a cleared or replaced TPM | By the selector, at the next boot by a security key or the recovery key |

**Authorization.** Every operation needs a disk proof over its
canonical description, one of:

- a fresh authorize-phase assertion from an enrolled security key that
  remains afterwards; its derived passphrase opens that key's keyslot;
- the recovery key, typed in the PIN field; it opens the keyslot the
  marker names.

The same secret is what td-luks is given to authorize `add-key`
and `kill-slot`. A security key's assertion is the fresh
hardware-backed authentication AGENTS.md principle 7 requires of a
protector change. The recovery key is not hardware-backed; it is
acceptable for the reason td-login/TOKEN-LOGIN.md gives for its disk
proof: its holder already has equal power offline.

Requests need a proof too, so no request rests on the running session
alone. The cost: in the TPM shape without a fido2-recovery token, every
request means typing the 48-digit recovery key, which "Device-bound
default" records as an open item against its rule that no routine flow
types the key: such a request is a recovery operation until it takes a
proof that is not typed.

These commands, the requests' volume-key reads and the keyslot test of
TOKEN-LOGIN.md's disk proof are the running system's only key-bearing
td-luks commands (DESIGN.md "Full-system volume consumers").

**Adding and removing keys.**

- **Add a key.** Adds one FIDO2 token in the role chosen. The TPM shape
  takes fido2-recovery tokens only, and each shape's bounds apply
  ("Protectors and shapes"). The new credential is created with every
  enrolled credential excluded.
- **Remove a key.** Removes one FIDO2 token, chosen from the volume's
  list.
  - It never leaves a shape below its minimums.
  - A security-key proof must come from another token.
  - In the TPM shape it also never leaves the recovery key alone while
    the header has no tpm-pin token naming a keyslot, as after a clear
    or re-enrollment and before the reseal. This is the operation's own
    rule, not a shape minimum.
  - Limit: a TPM cleared from firmware, or replaced, keeps its stale
    tpm-pin token until re-enrollment, so the header still counts as
    having one. Its last FIDO2 token can then be removed, leaving the
    recovery key the only protector that opens the volume until the
    reseal.
- **Remove the recovery key.** Only in the FIDO2 shape, and only while
  two FIDO2 tokens remain. Only a security key can authorize it: a
  removal is authorized by a protector that remains, so the recovery
  key cannot remove itself.

If one of these is interrupted:

- A removal can leave a token that names no keyslot. The next primary
  release's plan removes it as an orphan (td-protector, "Protected
  roles").
- An addition can leave a keyslot that no token names, which the new
  key still opens. Beside a recovery-key marker, the next primary
  release's plan kills it as an orphan. In a FIDO2-shape header without
  the marker nothing tells it from a real protector, so it stays until
  the key's credential is gone; the "result uncertain" screen says the
  new key may open the disk.
- Either way, the person repeats the operation.

**Requests.** A PIN change, a TPM clear and a re-enrollment need the TPM
before the cap, or the lockout authorization, and only the selector has
those. So the running system writes a key-less request token, and the
selector carries it out at a later boot.

- A header holds at most one request. A new request replaces a pending
  one, and its description says so.
- The running system's authorization binds only td's own write, and
  anyone who can write the disk can write a request token. So each
  request carries a tag that only a holder of the volume key can
  compute, and the selector checks it.

**Request tag.** The storage worker reads the volume key with the
proof's secret, through td-luks's volume-key dump of its header copy
(DESIGN.md "Storage operation worker"). Then:

1. It draws a fresh 32-byte nonce from `/dev/random`.
2. It derives a 32-byte key by HKDF-SHA256: the volume key as input
   keying material, an empty salt, and the info
   `td/disk-protector/request/v1`, a zero byte, the volume's 16-byte
   UUID and the nonce.
3. It computes the tag, HMAC-SHA256 under that key over, in order:
   - one length byte, then the operation's name;
   - the nonce;
   - the lockout token's nonce, or 32 zero bytes without a lockout
     token;
   - SHA-256 over every tpm-pin token's `public` bytes in token-number
     order, each preceded by its length as two big-endian bytes (the
     SHA-256 of nothing without a tpm-pin token).

The token holds the operation, the nonce and the tag. Its `nonce` and
`tag` fields and the operation names, `pin-change`, `tpm-clear` and
`tpm-reenroll`, are td-protector's format ("Protected roles").

The last two inputs are the header state the request acts on. Every
operation changes that state, so a request copied from an older header
copy stops verifying once a like operation has run.

An operation name td does not know makes the token malformed, and the
reader then refuses the whole header, as for any malformed td token.
Adding an operation is therefore a format change: the selector must
understand it before any running system writes it.

**Verification.** The selector checks the tag in constant time after the
cap, once it holds the volume key: before it asks about a TPM clear or
re-enrollment, and before a PIN change writes anything.

**When a request is removed.**

| Case | When it is removed |
| --- | --- |
| The tag fails | As the plan's first write, with no prompt, printing `td: removed a disk request that does not verify` |
| Declined | As the plan's first write |
| A re-enrollment on the TPM whose primary the header records | As the plan's first write, with no prompt |
| A PIN change superseded by a confirmed reseal | With the reseal's plan |
| A clear whose TPM the lockout step cannot prove, or that TPM2_Clear refuses | At that step, with nothing retired |
| A clear or re-enrollment at a boot with no TPM td can prove | As the plan's first write, with no prompt |
| Carried out | Just before the first write that changes the state its tag covers |

The last rule means an interrupted boot leaves either the request and
the state it covers, so that the next boot asks again, or neither.

**PIN change.** At the next boot released by the PIN:

1. Before the cap, the selector prints `td: a TPM PIN change was
   requested` and the PIN's key-position line ("PIN and
   dictionary-attack policy"), and prompts `td new PIN (empty to
   cancel): `. An empty entry declines: nothing more is asked, and the
   plan removes the request after the cap.
2. It asks for the new PIN again, seals a fresh secret under it to the
   observed PCR values, and verifies the seal with one Unseal. With a
   Secure Boot db key present, it changes that key's authorization from
   the old PIN to the new (TPM2_ObjectChangeAuth). If the seal or its
   verification fails, the old PIN and the request stay, and the next
   PIN boot asks again.
3. After the cap it checks the tag. If the tag fails, it discards the
   sealed object and any new db-key blob before the plan's first write,
   and the old PIN stays.
4. Otherwise the plan runs where a confirmed reseal's would, under the
   reseal's anchor rule ("Bus"):
   1. it adds the new keyslot under the old secret;
   2. it removes the request;
   3. it imports and tests the new token;
   4. it replaces the db key's blob;
   5. it retires the old tpm-pin keyslot and token.

On other boots:

- A boot by another protector leaves the request for a PIN boot.
- If that boot's confirmed reseal plan runs, the reseal sets a new PIN
  itself, and its plan removes the request. If the reseal's take or
  proof fails, its plan never runs, and the request stays.

If the boot is interrupted:

- After the new keyslot is added and before its token is imported: the
  old PIN still works and the new keyslot is an orphan. If the cut came
  before the request's removal, the request remains and the next PIN
  boot repeats the change; otherwise the request is gone.
- After the import: both PINs work until a boot's plan retires the
  protector that did not release, and the db key is under whichever PIN
  changed it last.

A forged request costs the owner one typed PIN and nothing else: the
prompt comes before the tag can be checked, but the object was sealed
under the recorded primary, to the TPM the PIN release just proved. The
old PIN is the boot half's fresh authentication; the request's proof is
the running half's.

**TPM clear.** Clearing the TPM destroys every object under its storage
hierarchy: the tpm-pin protector, the Secure Boot db key and
td-secret's TPM objects. After a release and the cap, with the tag
verified:

1. The selector prints `td: a TPM clear was requested: it destroys the
   TPM PIN protector, the Secure Boot key and every key the TPM holds
   for this system`, then the `ANSWER_KEYS` key-position line, and
   asks `td: type clear to clear the TPM: `.
2. Exactly `clear` confirms. Any other answer declines, and the plan
   removes the request.

Only a request whose tag verifies is asked. Otherwise a disk writer
could, with one confirmation from the owner, destroy those objects and
reopen trust on first use at the next take ("Bus").

Confirmed, on the TPM whose storage primary the header records
(otherwise see the first row of the table below):

1. TPM2_Clear runs under `L` once this boot's lockout step has
   succeeded, by a take or a proof. Before it, an object a staged
   selector update predicted this boot is discarded; the update stays
   staged, as on a TPM td cannot anchor ("Selector update"), until a
   PIN boot after the reseal.
2. The plan kills the tpm-pin keyslots, removes the request, then
   retires the tpm-pin tokens and the lockout token: the kills change
   nothing the tag covers.

After a PIN release, the tpm-pin keyslot is the one that opened the
volume, and td-luks kills a keyslot only with another keyslot's key.
So only its token is retired. The keyslot becomes an orphan, which the
reseal boot's plan kills beside the marker.

After the clear:

- The next boot needs a security key or the recovery key. It offers no
  reseal, and takes the lockout anew, writing a lockout token for the
  cleared TPM's primary.
- The boot after, also by a security key or the recovery key, offers
  the reseal, anchored to that token ("Bus").

Other outcomes:

| Situation | What happens |
| --- | --- |
| The TPM's storage primary is not the recorded one: a clear whose TPM2_Clear answer was lost, or a replaced TPM | The selector asks re-enrollment's question instead, `td: this TPM's storage primary is not the one td recorded` and `td: type reenroll to enroll this TPM: `. Confirmed, it runs no TPM2_Clear and retires the tokens and removes the request where re-enrollment does; that boot's lockout step takes this TPM's lockout. |
| On the recorded primary, the lockout step or TPM2_Clear is refused with `TPM_RC_LOCKOUT`, or the lockout step's DictionaryAttackParameters is refused after its proof | Nothing was cleared; the request stays for a later boot. |
| A TPM td cannot prove, or TPM2_Clear itself refused, `TPM_RC_DISABLED` among the reasons (`td: the TPM refuses to be cleared; clear it from firmware setup`) | The request is removed at that step, with the reason printed, and nothing is retired: the firmware's own clear is then the way. |
| TPM2_Clear's answer is lost, or a command before it in the same exchange is refused | The request stays. The next boot finds the recorded primary and asks again, or another primary and asks as in the first row. |
| A crash during the retirements | A stale token is left and no request. The owner requests re-enrollment, which that token admits. |

No reseal is offered while a clear or re-enrollment request is pending,
since carrying out the request would retire it. A forged request costs
that one offer, and is removed that boot.

**TPM re-enrollment.** A cleared or replaced TPM has a storage primary
that is not the one the header's tpm-pin and lockout tokens record. At
boot it gets no reseal and no lockout take ("Changed boot chains and
updates"). Re-enrollment adopts it:

1. The owner, booted by a security key or the recovery key, requests
   re-enrollment, authorized and tagged as every request is.
2. At the next boot released by a security key or the recovery key,
   after the cap, the selector carries it out only if the tag verifies
   and this TPM's storage primary is not the recorded one: the chain
   check found another primary, or the lockout token verifies but names
   another. A request that fails either check, at a PIN release
   included, is removed with no prompt, so neither a planted request
   nor one on a TPM td still recognises can retire the anchor.
3. It prints `td: this TPM's storage primary is not the one td
   recorded` and the `ANSWER_KEYS` line, and asks `td: type reenroll to
   enroll this TPM: `. Exactly `reenroll` confirms; any other answer
   declines, and the plan removes the request.
4. Confirmed, the plan kills the stale tpm-pin keyslots, removes the
   request, then retires the stale tpm-pin tokens and lockout token.
5. That boot's lockout step takes this TPM's lockout with a fresh token
   ("Lockout"): trust on first use on the new primary.
6. The next boot by a security key or the recovery key offers the
   reseal, whose keyslot is added only under the primary that token
   records ("Bus"); the seal waits a boot because no boot anchors a
   seal to its own take. The boot after takes the new PIN. No second
   TPM clear is needed.

The releasing boot's protector is the boot half's fresh authentication:
a security key's is hardware-backed, and the recovery key's is
acceptable for TOKEN-LOGIN.md's reason above.

If it fails:

- A TPM td cannot prove refuses the take, naming the reason. The
  request is removed, with the stale tokens already retired.
- A crash after the retirements and before the take leaves no lockout
  token, so the next boot takes, as after a TPM clear.
- A crash during the retirements leaves a stale token and no request.
  The owner requests re-enrollment again, which that stale token still
  admits.

**Typed answers.** `clear` and `reenroll` are read as the reseal's
answer is ("Keyboard console"): at their US key positions, after the
`ANSWER_KEYS` line that says so (td-protector's, which td-boot's
reseal prints as `RESEAL_KEYS`). A mistyped answer declines, which is
the safe outcome.

**Threat and limits.**

- A removed protector stays in old header copies. TPM2_ObjectChangeAuth
  leaves the db key's old blob valid under the old PIN wherever a copy
  of it survives.
- Only a holder of the volume key can make a request the selector
  honours: the storage worker, under td-authd's consent and a disk
  proof, which reads the key only under the proof's secret, and also
  root on the running system, which can read the key
  from the device-mapper table with no proof. A compromised running
  system can therefore request a TPM clear or re-enrollment, which the
  owner then confirms with one answer at a later boot; it already holds
  the volume key.
- A request left for a later boot stops verifying when that boot's own
  writes change the state its tag covers: its plan retiring a selector
  update's second tpm-pin token, or its lockout step replacing or
  removing the lockout token. The next boot removes it as one that does
  not verify, and the owner requests it again.
- A declined or replaced request stays valid in old header copies until
  a like operation changes the state its tag covers. If such a copy is
  restored, the request asks again, and declining it again costs
  nothing.
- Re-enrollment is still trust on first use: an interposer present at
  the confirming boot of a genuine request, on a TPM that really
  changed, takes the anchor, as at the first take ("Bus"). Confirming a
  clear on a TPM whose primary already changed is the same choice.
- A forged PIN-change request still shows its prompt before the cap,
  and is discarded only after it.
