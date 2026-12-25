# Run td-infra as an agent

td-infra runs on the **operator computer**: a trusted td desktop that
holds the context registry (`~/.td-infra`), the private desktop OAuth
client file and the trusted td-infra and td-net binaries. A coding agent
runs every td-infra command there, over SSH. The human signs in to
Google in the desktop's Firefox and approves each live step. Nothing
else is the human's to type.

## Who does what

The agent:

- runs every command on the operator computer over SSH: plans, context
  registration, packaging, sign-ins and each live step;
- before each live step, shows the human the command and the plan or
  receipt it rests on, and waits for approval;
- tells the human which Google account to choose when a command signs in;
- reads every receipt and stops on any error, inspecting provider state
  before a retry. No command retries a write by itself.

The human:

- keeps a td desktop session signed in on the operator computer, with
  Firefox open;
- approves each live step: any command that contacts Google or
  Cloudflare or changes cloud state;
- chooses the Google account in that Firefox when td-infra asks, and
  approves Google's consent screen.

Two Google identities sign in, each chosen by the human in Firefox:

- the **project administrator**, for `apply bootstrap`, for `inventory`
  and `apply forge teardown` given a client file, and for
  `operator-session`, whose commands run on that account's own token;
- the **agent Google account**, the recipient
  [bootstrap](BOOTSTRAP.md) allowed to impersonate the deployment service
  account, for `login`.

For a mail server the two are Azure accounts instead: the subscription's
owner for `apply bootstrap` and a separate daily account for `login`
([sign-in](MAIL.md#sign-in)). The rest of this page applies to both.

td-infra names the account on stderr each time; the agent relays it.

The owner chose this split: the agent Google account signs in for
`login`, and the project administrator for bootstrap and
`operator-session`.

### The trust trade-off

The agent holds an ordinary SSH login to the operator account, so every
process it starts runs with the operator's full authority. The owner
accepted that. This is not the
[restricted delegation key](DESIGN.md#delegating-to-an-agent), which
lets unattended automation run a fixed read-only command with no human
present.

The human's approval of each live step, and the agent rules on this
page, are procedure, not enforcement. One `login` authorizes every
deployment-account command for 55 minutes, and one operator session
every session command for 45, whoever issues them. An agent with the
operator's uid could read `gcp.token`, pass `--browser print`, or run a
live step without asking. The handoff keeps a sign-in URL out of a
transcript by accident; it does not stop an agent that misbehaves.
Trust the agent's SSH key and session as much as the operator account,
keep its transcript private, and give the account no untrusted build or
submission work: the agent works there outside untrusted builds.

## The sign-in handoff

A command given the desktop client file signs in to Google: `login`,
`operator-session`, and `apply bootstrap`, `inventory forge` and
`apply forge teardown` without `--session`. A [mail server's](MAIL.md#sign-in)
`login` and `apply bootstrap` sign in to Microsoft in the same way. The
provider returns the authorization to a one-time listener on the operator
computer's IPv4 loopback ([login](LOGIN.md#log-in)), so the browser must
run there.

td-infra hands the sign-in page to Firefox through the desktop portal's
`OpenURI` on the invoking user's session bus
([portals](../applications/portals.md), the `.OpenURI` row). It writes
the sign-in URL to no stream, so the URL never reaches the SSH session
or the agent's transcript. Once Firefox has the page, td-infra prints
the account to choose and waits up to five minutes. The code comes back
on the loopback listener and goes to td-net on a private pipe; the user
token stays in td-infra's memory and its td-net children, and the
deployment token in the context's private `gcp.token`. Only receipts and
fixed diagnostics are printed.

Choose where the page opens with `--browser`, right after
`--context NAME`:

- `--browser desktop` hands the page to Firefox, or fails without
  printing the URL. **An agent always passes it.**
- `--browser print` writes the URL to stderr, for a person at a terminal
  on the operator computer. An agent never passes it.
- Without the option, td-infra uses the desktop when this user's session
  bus is present, else prints when stderr is a terminal, else refuses.

td-infra finds the session bus at `/run/td-bus/UID/bus`, or at the
`unix:path=` address in `DBUS_SESSION_BUS_ADDRESS` when that is set.
Over SSH nothing needs setting. A `DBUS_SESSION_BUS_ADDRESS` naming no
usable socket counts as no session bus by default, and
`--browser desktop` refuses it by name. The portal opens a link only in
a Firefox that is already running; it never starts one. When it cannot,
td-infra fails with "open Firefox on this computer and retry": ask the
human to open Firefox, then repeat the same command. No consent was
requested, and the repeat starts a fresh sign-in.

## How long one sign-in lasts

`login` stores a deployment service account token that Google issues for
one hour; td-infra refuses it 55 minutes after it was written. It covers
every command that uses the deployment account: `preflight forge`,
`status forge`, `verify-upload forge`, `schedule-status forge`, every
`apply forge` action except teardown, and the restricted `agent`
commands.

`operator-session` holds the administrator's user token in a foreground
process for 45 minutes from the exchange, idle time included. It covers
`operator-status`, `inventory forge --session`,
`apply forge teardown --session` and, when started with
`--bootstrap USER_EMAIL`, `apply bootstrap --session USER_EMAIL`. Start
it in its own SSH session and keep that connection open while it is in
use. Wait for its ready receipt on stdout, then run the session commands
from other SSH sessions. End it with `operator-logout`, not by dropping
the connection.

`apply bootstrap`, `inventory forge` and `apply forge teardown` given the
client file sign in for that one command; its token ends with it.

Neither sign-in refreshes. Requests never extend them. The Cloudflare
token in `cloudflare.token` is separate and needs no sign-in.

## The environment

Run td-infra with a known environment on the operator computer:

- `TD_INFRA_HOME`: the registry, `$HOME/.td-infra` by default;
- `TD_INFRA_NET`: the absolute path of the trusted td-net, `/bin/td-net`
  by default;
- the trusted td-infra and td-net built from the same trusted checkout
  ([cloud driver](DESIGN.md#cloud-driver)), or installed under `/bin`;
- `--context NAME` first on every command, and `--browser desktop` on
  every command that signs in;
- the desktop client file by absolute path, private to the operator.

Clear the rest, so a stray `DBUS_SESSION_BUS_ADDRESS` or `TD_INFRA_*`
from a login profile cannot redirect the handoff or the registry. For
example, from the agent's computer:

```sh
ssh operator-computer env -i HOME=/home/OPERATOR \
  TD_INFRA_HOME=/home/OPERATOR/.td-infra \
  TD_INFRA_NET=/home/OPERATOR/td/net/target/release/td-net \
  /home/OPERATOR/td/td-infra/target/release/td-infra \
  --context forge-test --browser desktop login /home/OPERATOR/private/desktop.json
```

The agent keeps no token, client file or registry of its own. It never
copies `gcp.token`, the client file or a sign-in URL off the operator
computer.

## Daily disk snapshots

Google copies the forge's whole disk every day and keeps 14 copies
([contract](DESIGN.md#daily-disk-backups)).

### Turn them on

Once per deployment, with a td-infra and td-net built from the same
trusted checkout:

1. End any operator session and read the plan. Its two `schedule` rows
   are the policy and its attachment.

   ```sh
   td-infra --context prod plan forge
   td-infra --context prod plan bootstrap USER_EMAIL
   ```

2. Repeat [bootstrap](BOOTSTRAP.md) with the same recipient, unless it
   already granted the `backup` role. The human signs in as the project
   administrator. On a deployment set up without that role it adds the
   role and its grant, and nothing else.

   ```sh
   td-infra --context prod --browser desktop apply bootstrap /absolute/desktop.json USER_EMAIL
   ```

3. Log in with the agent Google account, attach the schedule and look.
   Google can take minutes to apply a new grant: if the first command
   fails, inspect the state before repeating it.

   ```sh
   td-infra --context prod --browser desktop login /absolute/desktop.json
   td-infra --context prod apply forge schedule
   td-infra --context prod status forge
   ```

   The state is `pending`. Save the receipt with its disk and policy IDs
   outside the forge.
4. Run `status forge` again after two days and require `current`, then
   whenever you are signed in. Report any `WARNING, daily backup` line to
   the human.

### Try a restore

**These steps are untried.** They start a second machine from a copy, in a
network of its own that cannot reach out, and leave the live forge, its
disk, address, network and DNS name alone. The copy holds the forge's
host, publisher and TLS keys and starts its publishers at boot, so the
network must be closed before the machine exists. The project
administrator does the cloud steps in the Google console: the deployment
account cannot read a snapshot. The human approves each step.

1. Run `status forge` and note the newest snapshot's name and age. From
   the live forge save `ssh operator host-key`, `show-ref`, `main-policy`,
   `agents`, `list-keys`, `issues` and `landing-log`.
2. Create a VPC network `forge-trial` with a custom subnet
   `10.43.0.0/24` in the forge's region and no peering. Give it exactly two
   firewall rules: deny **all egress** to `0.0.0.0/0` with priority 0, and
   allow ingress on TCP 22 from your own address alone. Check that both
   name the network `forge-trial`.
3. Create a balanced disk `forge-trial` from that snapshot, in the
   forge's zone.
4. Create a VM `forge-trial` of the forge's machine type with that disk as
   its boot disk, on that network, with a gVNIC interface, an ephemeral
   external address, no service account and Secure Boot off. Never select
   the forge's reserved address. Note the time.
5. Read the VM's serial console until the login prompt. On the operator
   computer add an SSH alias `forge-trial` with the VM's ephemeral
   address, user `td-git`, the operator key and a known-hosts file of its
   own that pins the saved host key to that address. A different key
   means the wrong machine: stop.
6. Compare with what step 1 saved. Main, issues and landings may lag by
   the copy's age and must otherwise agree.

   ```sh
   ssh forge-trial main-policy
   ssh forge-trial show-ref
   ssh forge-trial agents
   ssh forge-trial list-keys
   ssh forge-trial issues
   ssh forge-trial landing-log
   ssh forge-trial db-stats
   ssh forge-trial mirrors
   ```

   The database answers only after its own recovery. The mirrors must
   show no newer publication than the copy. Then clone main through an
   agent key and an alias with that address, and run
   `git fsck --strict --full` in the clone.
7. Note how long it took from step 4 until the forge answered, and which
   snapshot it was.
8. Delete the VM `forge-trial`, then the disk, the two firewall rules, the
   subnet and the network of that name, and the two SSH aliases. Read each
   name before confirming. Delete no snapshot. Finish with `status forge`,
   which must report the live machine as before.

To replace a lost forge from a copy, follow
[Deploy and replace a cloud VM](../td-forge/OPERATOR.md#deploy-and-replace-a-cloud-vm):
fence the old machine first. Everything after the copy is lost.

## On expiry

- `stale credential, repeat login`, or a Google refusal after a
  long pause: ask the human, repeat `login` with `--browser desktop`, and
  have the human choose the agent Google account again. Inspect provider
  state with `status forge` or `verify-upload forge` before repeating a
  write that failed.
- `operator session expired` or `private operator session unavailable`:
  start a new `operator-session` with the administrator. Repeat
  `inventory forge --session` before any teardown, and review the new
  digest; a teardown accepts only the digest of the current inventory.
- `sign-in expired`: nobody answered within five minutes. Repeat
  the command.
- `open Firefox on this computer and retry`, or `no td desktop session`:
  ask the human to sign in to the desktop and open Firefox, then repeat
  the command.

After any failure in a live step, read [login](LOGIN.md) and the
command's own runbook before retrying.
