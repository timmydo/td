# What proves this on a real image

One section of `td-login/THREAT-MODEL.md`, which holds the scope, how
far principle 7 holds, the authentication policy and the index of
sections; read it first.

- `cargo test` covers the parsers, the policy table, the ordering
  confinement, and the `/proc/self/status` reader against captured
  fixtures.
- The disposable `td-authd/tests/launch_vm.rs` td-vmm fixture exercises
  both primary selectors with `alice`, UID/GID 1000. Its child probes
  check all four UID/GID columns, supplementary groups, cleared held
  capabilities, environment replacement and working directories.
  A nonroot forced login, foreign-UID primary exec, locked/service-only
  password fields, missing UID 1000 and duplicate UID aliases must refuse.
  Its guest holds an unenrolled root-owned mode-0700 `/var/lib/td/login`,
  so the console gate admits its root `login-primary`.
  The foreign-UID case proves the credential gate itself refuses the
  switch. This fixture is a host diagnostic supplied with the target
  td-login binary, not image content.
- The boot exercises login's forced-session path through `login-primary`
  and credential health probes through `exec-primary`. Unit tests cover
  the login applet's basename route and refuse `su` by either entry
  form; the image shape check pins the login symlink and refuses a
  `/bin/su`. A recipe unit test holds every `exec-primary` probe body to
  the environment `td-login/threat-model/environment.md` gives it.
- `TD-LOGIN-RUN-OK` is the credential-specific evidence. `/etc/bootsuccess`
  runs `exec-primary` to the unprivileged user, and as root `exec-as` to
  the same account, and in each has `td-login verify-credentials` read
  `/proc/self/status` back, asserting the exact uid, gid and
  supplementary set. A switch that "worked" but left a residual group
  attached prints no marker and reds the boot oracle — which is the one
  failure mode every other check on the image would pass.
- Root's lockout (`applications/privilege-separation.md#elevation`) has
  two markers in the same `/etc/bootsuccess` run, under the autotest
  token. This is where their conditions are stated.
  `TD-ROOT-SSH-REFUSED` prints once root's record reads exactly
  `root:!:…` and `ssh -v` with the loopback root key the disposable
  volume seeds into the persistent authorization file exits 255, its
  output showing the client offering that key, by its pinned
  fingerprint, before `Permission denied (publickey)`: a connection that
  failed offers nothing, so it cannot pass. `TD-SU-ABSENT` prints once a
  listing of `/bin` holds `sh` and no `su`, so a dangling link counts as
  present. Either failure fails the deployment's health;
  `native-boot-system` and `native-install-system` require both markers. A
  recipe unit test pins root's generated record and that only the
  primary's field is empty, and a host test pins that the fixture's
  private and public halves are one key with that fingerprint. td-init's
  unit tests hold that neither PID-1 failure path, an applet returning
  or an unusable inittab, yields a job or starts a shell.
- The console refusal's host tests run the gate in spawned processes
  against temporary roots: for a caller root in some column, enrolled, a
  missing directory, a non-directory and a foreign owner each write the
  exact line last, waited for up to a 30-second deadline, and leave the
  gate alive past a grace period after it; unenrolled returns; a caller
  root in no column returns whatever the state. Every unavailable cause
  is refused by the decision, and the line is this section's. The
  handover's writes and the hand-back's (owner first, nothing written
  before a refused `chown`, and a wrong read-back refused) are watched
  on files the test owns. Its full-system evidence is
  `TOKEN-LOGIN.md`'s `native-login-system`.
- The jailed fixture is the cgroup-placement evidence. Its td-vmm marker is
  withheld unless td-jail observes the active per-instance sibling leaf with
  the exact configured caps; that migration can succeed only when the
  td-login-started session entered the delegated subtree first.

The trusted notebook's mail adapter admits portal UID 991 at a root-owned
session-generation endpoint; the portal must first authenticate the caller's
`mail` AppId through td-busd. A human UID or caller-supplied tuple alone is
insufficient. The tuple selects only a previously approved entry password,
while the notebook is unlocked. The adapter exposes neither notes nor vault
keys and cannot unlock the service. Closing or locking the notebook cancels
outstanding requests, but cannot revoke plaintext already released to mail.

## Direct access to website security keys

Confined Firefox and td-web have raw CTAP access to the physical USB FIDO interfaces
admitted at launch
(`applications/private-home-frontend.md#using-a-website-passkey-in-firefox`).
Either browser can open a key concurrently with td's workers, ignore their advisory
lock, solicit touches and issue any command the authenticator accepts.
Each browser handles PINs entered in its own prompt. They apply to
the whole key. The compositor's secure attention path protects the input
and prompts for td operations. It cannot arbitrate which raw command a
touch serves. This is a trust boundary for a plugged-in key shared with
login, storage, recovery or the notebook.
