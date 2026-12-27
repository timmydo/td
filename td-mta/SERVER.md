# The td mail server

The mail server is a machine of its own on Azure that runs td and nothing
but mail. It keeps all mail in one database file, sends outgoing mail
through a smart host, and is backed up once a day by another machine. An
account moves in by copying its mail from the old server, which keeps
running, and then changing DNS.

This document owns the server: what it consists of, what it leaves out, how
the image carries it and how an account moves in from another server. The
[td-db documentation](../td-db/README.md) owns the database engine,
[QUEUE.md](QUEUE.md) the outgoing queue, [ACME.md](ACME.md) certificates and
[MIGRATION.md](MIGRATION.md) the archive format.

## Status

`td-mta serve` runs the five services of this server. It receives mail over
SMTP, serves td-mail, hands outgoing mail to the smart host and reports what
was not delivered, fills the search index, and gets and renews the
certificate. Until the server can be used:

- there are no operator commands, so nothing sets a server up, and no image
  that runs it;
- the crate still holds the code and the `postgres` commands of the server
  before this one, which nothing serves any longer. The change that finishes
  this server deletes them;
- main gives a server that already runs the PostgreSQL release no update,
  and cannot convert it in place. The revision that stands for such a server
  is `f1e6bf3872899ffb0c745863176fd8b0145018b6`, the last of main that holds
  that service together with its deploy tool. An urgent fix for it is made on
  a branch from there;
- where another document of this crate describes PostgreSQL, it describes
  that service, and this document wins for anything new.

## What the server is

One machine receives mail for its domains, serves it to td-mail over JMAP
and hands outgoing mail to a smart host. It serves up to 16 accounts.

One `td-db-server` process owns the store. It holds messages, folders, the
queue, accounts, configuration, device passwords, smart host credentials,
certificates and the application log. No other database, body directory or
local registry exists. Each service process reaches the store through the
socket of its own role, and the schema grants each role only its own
statements.

A delivery or a JMAP write is acknowledged only after its transaction is
durable. When the answer to a transaction is lost, the process asks the
store what became of it and never sends it again blindly. When a transaction
is refused because something else changed the account first, nothing was
written: the process reads again and retries within its deadline, unless the
client named the state it expected.

A full account is refused when the sender names it, and the others still
receive the message. When an account turns out to be full only after the
message has arrived, the others receive theirs and the full account gets a
short notice in its place, all in one transaction. The notice may go over the
quota by its own size. When no account has room, or a full one not even for
the notice, the message is refused for all its accounts, temporarily, and
nothing is stored: no account gets it twice when the sender tries again.

What a device uploads is its own until a message uses it, and is removed after
a day if none does. An upload whose answer was lost and that the store cannot
tell about gets no answer: the client uploads again and the other copy
expires.

A search finds a message as soon as it has arrived. It uses an index of what
messages say, which `mta-upkeep` fills a little later; a message that is not
in the index yet is read whole, within an allowance of its own, and all such
messages together within a larger one. Of a message that cannot be read to its
end, or only at too great a cost, the index keeps the text up to there and
that the rest is missing. A search finds it by that text. Where it does not,
the rest might have: td-mail then shows what it found and says how many
messages it could not search; it does the same with those it had no allowance
left to read. Another program, which has not said that it can take a part,
gets an error. So one message, whatever is in it, costs a search or the index
only so much, and hides no other.

When a list of messages needs only their header fields, the server reads no
more than that of a message longer than 64 KiB. The digest it keeps covers the
whole message, so it is not compared then, as it is whenever a message is
opened, searched, downloaded or sent. That the store returns what was written
is checked in every case.

A request sees one state of the account from beginning to end if it can. One
that reads more messages than the store shows at once goes on in a new state
if nothing in the account has changed, and reads again if something has. A
search in many messages goes on in any case, since the text of a message never
changes. It answers with the state in which it began, so that td-mail asks for
what changed since.

An open td-mail hears of a new message, or of what another device changed,
within about five seconds, over a connection that the server keeps open to it.
A device that is revoked loses that connection in the same time.

A job, such as one received message or one JMAP request, has its own deadline;
a JMAP request has a minute, also one that uploads. Each request to the store
and its answer have ten seconds of that, or what is left of the job if that is
less, so a slow job is not cut off while the store keeps answering. The store
closes a connection that is idle for 60 seconds, or for 30 seconds inside a
snapshot. A job that has to wait for another server therefore holds no
snapshot while it waits, and connects again afterwards. The relay holds a
message under a lease of 30 seconds that it renews while the smart host is
still answering, so a long send neither ends at a fixed time nor lets a second
process take the message.

The relay notes in the store how far a message has got before the smart host
hears of it. After a crash it therefore knows whether the smart host can have
taken the message. If it cannot, the message is sent again and arrives once. If
only the smart host's last answer is missing, the message is sent again later
and may arrive twice, but is never lost.

What the smart host answered to the end of a message is recorded whatever
happens meanwhile: the store is away, full, busy or started again, its clock
goes back, another configuration is selected, the lease runs out, or the relay
is told to end. The relay tries for five minutes, and if the store does not
take the answer by then, the relay keeps it and records it before it sends
anything else from that account. So a message goes out twice only where SMTP
leaves it open whether the smart host has it:

- the connection to the smart host ends, or nothing arrives on it that is an
  answer, for ten minutes, or for one minute after the relay was told to end;
- the relay's process or the machine ends after the answer and before the
  store has it;
- another relay process took over the route after the lease had run out. The
  server runs only one.

Another configuration does not interrupt the message being sent; the next one
is sent under the new one. A smart host that refuses the password gets no more
messages until `route-repair` or another configuration releases it. One that
shows a wrong certificate is tried again every hour, since it gets no password
before its certificate is right. When the relay is told to end, it breaks off
a message whose end it has not sent yet, and waits up to a minute for the
answer to one that it has. The relay takes the accounts in turn, one message
each, so a full queue keeps nobody else waiting for more than the message
being sent.

A message goes to whichever smart host is set when its turn comes. So after a
change of the smart host, the messages that still wait go to the new one,
within an hour if they were tried before. td-mail shows that a message was
handed in, and not what became of it. A report in the Inbox says when it could
not be delivered.

Only the code of a smart host's answer counts. A character in its text that
is not plain ASCII is kept as `?`, so an answer in another language is
understood like any other.

A message that is not all ASCII goes only to a smart host that offers to take
such messages (8BITMIME), as the large providers do. Any other smart host
would refuse it every time, so it fails at once and the sender gets a report:
the server does not rewrite messages. The messages that td-mail writes are
always ASCII, whatever language they are in.

A message is tried again for five days. Then the relay gives up on it and
reports that to the sender. A clock that is wrong must not make it do so too
early, so it does it only while the time service has heard the time from the
network since the machine started, and the store's clock is within five
minutes of that time. Nobody has to confirm anything after a restart. Where
the time service gets no answer, mail comes and goes as always, and what could
not be sent for five days only waits longer.

Thirty days after the end the store forgets that it sent the message, or that
it gave up. It goes by its own clock for that, right or wrong: the sender's
copy stays, and what is over must never fill the account that new mail comes
to.

## Not supported

- Replicas and a second live copy. Backups are the protection against loss.
- IMAP, POP and SMTP submission. td-mail over JMAP is the only client.
- Delivering straight to other mail servers. Outgoing mail always goes
  through a smart host, which also signs it.
- Filters, forwarding, catch-all addresses and vacation replies.
- A gateway in front of the server, and MTA-STS.
- Deleting an account.
- PostgreSQL, and conversion of a PostgreSQL store.

## The image

`mail-server-x86-64` is the server image with the mail service added, in the
way `forge-server-x86-64` is with the forge
([td server profile](../td-forge/DESIGN.md#td-server-profile)). It is a
machine of its own: the forge and mail do not share one, since each would
then be exposed to the other's Internet-facing code.

```text
./build-server-image --mail PROFILE --user NAME --authorized-keys FILE --vhd --out FILE
```

PROFILE is a directory of public inputs, never secrets:

| File | Contents |
| --- | --- |
| `operator.pub` | Ed25519 keys that may run operator commands |
| `mail` | one line: host name, ACME contact address, ACME directory URL |

Updates are the server's ordinary ones, `td-admin update-from-source` and a
reboot. The database unit's readiness probe moves the store to the packaged
schema before anything else starts. A schema step does not run backward, so a
bad update is repaired by the next one.

### The machine

The server runs on Microsoft Azure, in a machine, network and address that
[td-infra](../td-infra/MAIL.md) creates and that share nothing with any other
server. Nothing in the
image depends on Azure beyond the metadata every td server image reads at
first boot ([cloud images](../td-svc/DESIGN.md#cloud-images)).

- The image is uploaded as a fixed-size VHD, which `--vhd` writes, and starts
  as a generation 2 machine of the Standard security type: td boots by UEFI and
  has no signed boot chain.
- The machine has 4 GiB of memory, a static IPv4 address and two disks. The
  system disk comes from the image and can be replaced. The data disk holds the
  store and outlives the machine.
- Azure's own agent is not installed, and its administrator name is ignored.

### Accounts and units

Each account is service-only, has a fixed numeric identity and no login
shell, except that `td-mta` has the operator commands as its shell.

| Unit | Account | Role | Work |
| --- | --- | --- | --- |
| `mta-db` | `td-mta` | | `td-db-server` on the store |
| `mta-acme` | `td-mta-acme` | `acme` | HTTP-01 on TCP 80, certificate renewal |
| `mta-receive` | `td-mta-in` | `receive` | SMTP on TCP 25 |
| `mta-web` | `td-mta-web` | `frontend` | JMAP over HTTPS on TCP 443 |
| `mta-relay` | `td-mta-out` | `relay` | the queue, to every smart host, and its retention |
| `mta-upkeep` | `td-mta` | `owner` | search index |

Each of the last five runs `td-mta serve` with `acme`, `receive`, `web`,
`relay` or `upkeep`. It prints one JSON line when it is ready, or when it
waits and for what, and ends in order on SIGTERM. What it notes of its work
goes to the application log in the store.

Every unit uses `restart=always` and `stop=leaf`, logs under `/var/log/svc`
and requires `mta-db`. There is one relay for all accounts. td-svc has no
timers, so `mta-upkeep` is one process that schedules its own bounded work.

The three listening units start as root in a fixed launcher that binds its
one port and passes the listener to the service account through
`td-login exec-service-as`, as the forge's HTTPS gateway does. Service
processes hold no privilege and cannot bind another port. `mta-receive` and
`mta-web` wait for the first certificate instead of failing.

`/run/td-mta` belongs to `td-mta`. Each role's socket in it admits the one
group of its account. A role's runtime directory is private to it.

### Ports

| Direction | Port | For |
| --- | --- | --- |
| in | TCP 25 | mail from other servers |
| in | TCP 80 | HTTP-01 challenges only |
| in | TCP 443 | JMAP |
| in | TCP 22 | operator, administrator and backup keys |
| out | TCP 465 or 587 | the smart host |
| out | TCP 443, port 53 | the certificate authority, DNS |

The provider's firewall admits TCP 25, 80 and 443 from anywhere and TCP 22
from the operator's and the backup machine's addresses only. Outgoing TCP 25 is
never used: Azure blocks it for most subscriptions, and the firewall denies it.

### Storage and memory

The store is `/var/home/td-mta/mail.store`, on the data disk, which is mounted
at `/var/home/td-mta`. The first boot formats a data disk that is wholly blank.
A disk that holds anything else is mounted if it carries this server's
filesystem and refused otherwise, never formatted. Without its data disk the
server starts no mail service, so it cannot take mail into an empty store on
the system disk.

The store is created at 256 MiB and grows to at most 32 GiB. The data disk must
hold the store at its limit, one backup being streamed and the archive of an
account being moved in: 100 GiB is enough for all three. When the store is
full, incoming mail is refused with a temporary error and nothing is lost at
the sender. The store admits 64 connections and caches 64 MiB.

Each service process plans its buffers against its own 512 MiB budget
([RESOURCES.md](RESOURCES.md)), most of it for messages of the largest size.
Give the machine 4 GiB. The units' `memory-max` values are set from a
measured run before the first domain moves.

### Configuration

The store holds one text with the domains, the accounts, their addresses and
the smart host. Only operator commands write it. Each reads the selected text,
makes its change, loads the whole result as the services will, with the secrets
it names, and selects it, all together or not at all. When a service could not
work with it, or another command was faster, nothing is changed and the command
says why.

Passwords and the certificates of a smart host's own authority are stored
apart from the text, which names them by number, and certificate keys with the
certificate. The schema gives the smart host's password to the relay only, and
the certificate's key to the two services that show it.

What belongs to the machine and not to the mail comes from the machine: the
host name, the ACME contact and directory from the image's `mail` file, and
the DNS servers from `/etc/resolv.conf`. A service whose machine has other DNS
servers than at its start ends within seconds, and td-svc starts it with those.
Ports are fixed. Mail to `postmaster` at any served domain goes to the account
that was created first.

A service that finds no smart host, no account or no certificate waits for it
and looks again every few seconds. Every 30 seconds each service looks for a
newer configuration or certificate, finishes what it is doing, and goes on
with that one. It does the same when the store was replaced by a restored one.
No command and no restart is needed for any of them.

### Certificates

The certificate names the host name in `mail` and nothing else. All served
domains name that one host in their MX records, and clients use it in the
JMAP address, so moving a domain in needs no new certificate.

The server contacts no certificate authority until the operator accepts its
terms once with `accept-terms`, and again if the host name, the contact or the
authority changes. `mta-acme` then asks for the certificate. It keeps what it
does in the store before it does it, so a restart goes on where it ended and
asks for nothing twice. It renews about halfway through the certificate's life
and tries again after a failure, at first after a minute and later after up to
six hours, or when the authority says. The other services use a new certificate
within 30 seconds.

The server accepts no mail and serves no client before it has a certificate. A
failed renewal keeps the current certificate and shows in `status`. After
expiry the server refuses mail temporarily.

### Operator commands

`ssh operator COMMAND` runs one command as `td-mta`. A command prints one
JSON line, takes secrets on standard input only and never prints one, except
that `device-create` prints the new password once.

| Command | Work |
| --- | --- |
| `accept-terms` | allow certificate issuance |
| `domain-add` | receive for a domain |
| `smart-host-set` | set a route's host, port and user, password on standard input |
| `account-create`, `account-update`, `account-list` | accounts and their names |
| `alias-add`, `alias-remove`, `identity-add`, `identity-remove` | receiving and sending addresses |
| `device-create`, `device-list`, `device-revoke` | td-mail passwords |
| `route-repair` | resume a route held for a refused password or certificate |
| `account-copy` | move an account in |
| `status`, `logs` | health and the application log |
| `backup-key-set` | set or replace the backup machine's Ed25519 public key, given on standard input |
| `release-restored` | open a restored store |

### Backup and restore

One key has the `backup` role. It may run exactly two commands: `backup`, which
streams a verified online backup of the store, and `status`. It gets no shell,
and every other command and any argument is refused. The operator sets the key
with `backup-key-set`, which replaces the one before it: a machine that no
longer pulls backups loses its access that way. The image carries no backup
key, and until one is set `status` reports that there is no backup.

A machine elsewhere pulls a backup once a day and keeps the last seven. The
backup contains all mail and all credentials, so that machine is trusted as
the server is. A provider's daily disk snapshot is a second copy, not a
replacement.

If the disk is lost, mail and changes since the last backup are lost with
it, up to one day.

A restored store has a new epoch and refuses every service until
`release-restored`. That command revokes all device passwords, closes the
messages that were waiting in the queue as undecided, since some may already
have been sent, and leaves a failure notice for each in its account; nothing is
resent by itself. It then selects the restored configuration again under the
new epoch. Fence the old machine first.

### Monitoring

`status` reports each unit, the certificate's remaining days, the age of the
oldest queued message, held routes, how full the store and disk are, the age
of the last backup and the last results of upkeep. It exits nonzero when any
of them needs attention. The machine that pulls the backups runs it on a
schedule and raises the alert. The server sends no mail about itself: a
mail server that is down cannot report that it is.

## Moving an account in

The source is any server that speaks JMAP, a td-mta one included. It keeps
running and is never written to.

1. Create the account, its addresses and a device password on this server.
   Mail for the domain still goes to the old server.
2. Run `account-copy` with the source's address, account and user, and its
   password on standard input. It copies folders and messages in the
   background and can be interrupted and repeated.
3. Check the account in td-mail beside the old one.
4. Lower the DNS lifetime a day ahead, run `account-copy` again, then point
   the domain's MX at this server and td-mail at the new account.
5. Repeat `account-copy` until it copies nothing and the old records'
   lifetime has passed. The old server accepts mail until then, so nothing
   is refused on either side.

Going back is a DNS change as long as no mail has arrived here. After that,
the new mail has to be copied back first.

### What a copy does

Every source message and folder has a durable receipt, so a repeated copy
never duplicates it. Each run compares the source with the receipts:

- something new at the source is added;
- a changed folder, keyword or folder membership is applied, if the local
  object has not changed since it was copied;
- a message the source confirms as deleted is deleted here under the same
  condition;
- an object changed here is left alone and counted in the report;
- an object that did not come from the source is never touched, so mail that
  already arrives here is safe.

A run refuses a source that lists no messages when an earlier run found some.
Message bytes, received dates, folders, memberships, keywords, read state,
drafts and sent mail are kept exactly.

### What a copy leaves out

| Not copied | What to do |
| --- | --- |
| Device passwords | create one here |
| Names, aliases and sending addresses | given when the account is created |
| Smart host credentials | `smart-host-set` |
| Messages still waiting to be sent | the old server sends them; leave it running until its queue is empty |
| Delivery status of sent mail | stays on the old server; the sent messages are copied |
| Stored sender check results | the `Authentication-Results` field in each message remains |

## Moving a first domain

A domain whose old mail does not matter needs only step 1 and the MX change.
Move one first: it proves receiving, sending, renewal, backup and a restore on
the real machine before an account that matters.
