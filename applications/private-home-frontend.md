# Private-home development frontend

One part of `APPLICATIONS.md`, which holds the model, premises and
trust boundary and lists every part; read it first.

`td-sandbox` is the named, persistent development-sandbox frontend specified in
`td-sandbox/DESIGN.md`. Each sandbox runs as a ledger account of its own,
which root's workspace launch intake starts in the workspace kind
(td-authd/DESIGN.md, "Workspace launch intake"); td-sandbox launches no
jail and holds no application identity or package-registry authority.
The optional exact `profile=development-offline`, which root's spec names
for a sandbox without a network row, selects the development syscall and
executable home policy with an isolated network namespace and loopback up;
td's account may not name it. `profile=development` shares networking;
omitted profile selects the confined review policy. Profile spelling is
exact and ordered as before.

Development workspace instances include the generic /dev/tty character
node (5,0), bound with the device flags and verified in both mount
stages. No controlling terminal is inherited: the socket channel
contract and stage-2 no-terminal check hold. An entry may create its own PTY and
session; /dev/tty then resolves only that session's controlling terminal.
The frontend's terminal bridge does exactly that over the intake's
connection, with no host terminal file descriptor passed through the jail.
Its records are outside every mounted directory, and its host-network
limitation is the workspace kind's. Runtime installations in its executable private home are
not target build inputs. No foreign runtime acquisition is added here.

For the mail application, `secret = "td-pass"` selects the trusted
notebook credential path. Its packaged td-secret helper sends the exact
account name, configured discovery URL and username through the authenticated
secret portal. In td-pass, opened from the launcher, unlock the
notebook, select a saved entry with a password/token, choose Mail and approve
the displayed tuple. Retry mail after approval. The binding is remembered;
a changed tuple needs new approval. The jail needs no password-file mount,
shell command, vault directory, or direct connection to the vault service.

## Using a website passkey in Firefox

Plug in a USB security key before the website asks to create or use a
passkey, choose the browser's security key option and follow its PIN and
touch prompts. A key can be plugged in, removed and plugged in again while
the browser runs; if the website had already asked, ask again. td-web
needs exactly one key plugged in; Firefox supports several. A hardware
passkey stays on its key. To replace a site credential
previously stored in td-pass, sign in with another method and register
a new passkey on a hardware key.

For both installed browsers, Firefox and td-web, td-jail shows every attached
physical USB FIDO hidraw interface that presents the unnumbered 64-byte
CTAP HID report profile, within about a second. There is no vendor filter
or single-key selection. The jail exposes each device and its read-only
hidraw sysfs leaf for discovery. Keyboard, OTP, smart card and other HID
interfaces are outside this grant, also when one gets the number an
unplugged key had. See WORKLOADS.md, "Browser hardware security keys".

Each browser can send raw commands to the keys and receives any PIN entered
in its own UI. A key's firmware enforces its PIN, touch and credential
rules. td's secure attention path still governs td's own system operations.
