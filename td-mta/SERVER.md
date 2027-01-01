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

`td-mta serve` runs the six services of this server. It receives mail over
SMTP, serves td-mail, hands outgoing mail to the smart host and reports what
was not delivered, fills the search index, gets and renews the certificate,
and copies accounts from other servers. The operator commands set it up, back
it up and restore it.

A server that still runs the release before this one keeps its mail in
PostgreSQL. No release updates it or converts it in place: its accounts are
copied ([Moving an account in](#moving-an-account-in)). The revision that
stands for such a server
is `f1e6bf3872899ffb0c745863176fd8b0145018b6`, the last of main that holds
that service together with its deploy tool. An urgent fix for it is made on
a branch from there.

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
store what became of it and never sends it again blindly. Only if the store
does not say so before the job's time is over does the sender hear that it
should try again, and the message can then be there twice. When a transaction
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

A mail program asks what changed since it last looked. The server can say so
for an account's last 50,000 changes, and `mta-upkeep` forgets the older ones
as new ones come. A program further behind is told so and reads its lists of
mail and folders afresh. No message is lost by it.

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

A search for one or two letters has to look at every message, and so has one
for a word that is in very many of them, if all are to be counted. Neither
fails for the size of the account. td-mail takes the answer in steps of about
five seconds, shows what each found and goes on by itself until it has a
screenful. Where the count of all matches is not finished in that time, the
answer comes without it.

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
the server does not rewrite messages. What td-mail and the server's own reports
say is always sent as ASCII, whatever language it is in. Only a message that
td-mail forwards as an attachment stays as it was received.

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

The store's clock never goes back: what a clock that ran ahead once left in it
stays, and until that time has come nothing that failed is tried again. So no
service and no command writes under a clock that is more than five minutes
ahead of the network's time, or that the time service finds more than a day
off. That stays so when the network is silent afterwards. Nobody can set the
clock on the machine itself: put the clock of its host right, and restart it.

A service looks at the clock again every second while it works, the one that
fills the search index before each text, and the one that gets the certificate
before each time that it writes. The one that copies an account does it every
second, and before each time that it writes. When the clock can no longer be
used, the service ends its work and waits as it did at the start: other
servers are told to come again later, td-mail gets no connection, and nothing
more is sent or copied. Only what was under way is finished: a message that
another server completes within five seconds is still taken, the relay
finishes the message it is sending and records the answer, since otherwise it
could go out twice, and a text that is being added to the search index is
completed. An answer of the certificate authority is not kept then, and asked
for again. The services go on by themselves once the clock can be used, a copy
with what is not here yet.

The store's own server writes the clock too, from when the store is made. When
the clock jumps ahead by more than five minutes while it runs, it writes no time
from after the jump. It ends, and `td-mta` starts it again once the clock can be
used, which is at once when the time service put a late clock right. A server
that has not heard the time from the network since it started cannot tell which
of the two times is right, and goes on with the new one.

So after a start of the machine too, the store is not opened before the clock
can be used, and `status` names `machine-clock` until then. With a network that
takes seconds. A machine that starts while the network is down waits for ten
minutes and then uses its own clock, unless the time service refused it in this
start: nobody can reach the mail for those ten minutes, and other servers send
again what they could not deliver.

## Not supported

- Replicas and a second live copy. Backups are the protection against loss.
- IMAP, POP and SMTP submission. td-mail over JMAP is the only client.
- Delivering straight to other mail servers. Outgoing mail always goes
  through a smart host, which also signs it.
- Sending from a further address of an account. What it sends has the address
  that it was created with.
- Filters, forwarding, catch-all addresses and vacation replies.
- A gateway in front of the server.
- Looking at the MTA-STS policies of others: the smart host delivers, and it is
  the one to do that. The [policies of the domains here](#mta-sts) are served.
- Deleting an account.
- Converting the store of the release before this one.

## The image

`mail-server-x86-64` is the server image with the mail service added, in the
way `forge-server-x86-64` is with the forge
([td server profile](../td-forge/DESIGN.md#td-server-profile)). It is a
machine of its own: the forge and mail do not share one, since each would
then be exposed to the other's Internet-facing code.

```text
./build-server-image --mail PROFILE --user NAME --authorized-keys FILE \
    --admin-key FILE --vhd --out FILE
```

The system disk has 64 GiB, or what `--size` says. It needs them for the
updates that the server builds itself, and cannot grow later without another
image. Two installed systems and a third being installed take less than 1 GiB.
A machine that builds all of td, the desktop too, had 15 GiB of build outputs,
3 GiB of sources and 4 GiB of build tools; a server builds one image of those.

PROFILE is a directory of public inputs, never secrets:

| File | Contents |
| --- | --- |
| `operator.pub` | Ed25519 keys that may run operator commands |
| `mail` | one line: host name, ACME contact address, ACME directory URL |

Updates are the server's ordinary ones, `td-admin update-from-source` and a
reboot. The services start only on a store with the version of the schema that
they were built for. The next section says how a store gets there.

A store takes only the very text that it was made with, comments included, and
a test holds the digest of that text. **From the first server on, a trial
server too, every change of the text takes the next version number, and the way
of the next section is tried with it.** Only while no server holds a store may
version 3 change as it is.

### A new version of the store

A system whose schema is one version newer changes the store by itself after
the restart:

1. It waits until it has found itself well, which takes minutes, and 27 at
   most. One that does not come up goes back to the system before by itself
   until then, and that one finds the store as it was.
2. The store's server compares what the new indexes may take with what the
   store and its disk have left. If that is too little it does not begin, and
   the store stays as it was.
3. It builds the indexes. That takes the longer the more mail there is.
4. It changes over to the new version in one step.

No service works from the restart to the end. Other servers keep their mail and
try again, and td-mail shows what it has. `status` says how far the store is. A
restart or a power cut loses nothing: the change goes on from where it was.

**After the last step the system before refuses the store.** `rollback` then
gives a server that takes no mail, and its `status` says `newer`. The way out
is to update again: the store is whole, and serves as soon as the newer system
runs. Whoever has to stay with the system before restores a backup from before
the update on a new server, and loses what came since. So a backup is pulled
before each update. Until the last step `rollback` does what it always does:
the system before drops what was begun and works on.

`restore` takes a backup of the version before too, and changes the store
before it puts it in its place. If it cannot, it says why and restores
nothing. A backup from a newer system needs that system.
A system knows only the way from the version before. A store that is further
behind needs a system from in between first.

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
| `mta-upkeep` | `td-mta-upkeep` | `upkeep` | search index, length of the change history |
| `mta-copy` | `td-mta-copy` | `copy` | copies an account from another server while the operator wants that |

Each of the last six runs `td-mta serve` with `acme`, `receive`, `web`,
`relay`, `upkeep` or `copy`. It prints one JSON line when it is ready, or when
it waits and for what, and ends in order on SIGTERM. What the first four note
of their work goes to the application log in the store; `upkeep` and `copy`
note nothing there.

Every unit uses `restart=always` and `stop=leaf`, logs under `/var/log/svc`
and requires the disk of the store. The last six start after `mta-db`, and
wait for it themselves if it answers late. There is one relay for all
accounts. td-svc has no timers, so `mta-upkeep` is one process that schedules
its own bounded work.

`mta-upkeep` reads every message to index it, and strangers write those. So its
role can read messages, which of them the index lacks and the numbers of each
account's changes, and can write the index, the length of the change history
and its own sign of life. It reads no password, key, configuration, queue or
log, and changes no message: whoever took it over could read mail, make
searches find the wrong messages, and make mail programs read their lists
afresh.

`mta-copy` reads what another server says. The store lets its role reach an
account only while the operator has the copy of that very account open, asks
for that in each statement, and has one copy open at most. Whoever took it over
could until then add folders and messages there until the store is full, rename
and move its folders so that td-mail cannot show them, move its messages into
other folders and change their flags, and say false things of the copy.
One of these outlasts the copy: a false id of the account at the other server.
Once something was copied, every later copy of the true one ends with `another
account than before`, and only the backup from before helps.
They could read the names of its folders, the ids of its messages, which
folders and flags each has, and what was noted of the copy.
In no account could they read or delete a message, take one out of its last
folder, or take the inbox away. They would reach no password of this
server, key, configuration, queue or log, and could open no copy.
`account-copy-stop` ends their reach at once, whatever they said of the copy
and whether or not the service answers, and then the copy of another account
can be opened. The account that they reached is not to be trusted after that:
restore a backup from before on a new server.

The commands reach `mta-copy` at `/run/td-mta-copy/desk`, a socket that only
root and the operator's account can open, and that a fixed launcher makes as
root. There it gets the password for the other server, keeps it in memory only
and forgets it when the copy ends.

The three listening units start as root in a fixed launcher that binds its
one port and passes the listener to the service account through
`td-login exec-service-as`, as the forge's HTTPS gateway does. Service
processes hold no privilege and cannot bind another port. `mta-receive` and
`mta-web` wait for the first certificate instead of failing. Until they can
work, `mta-receive` turns everybody away with a temporary error, so that no
sender waits for an answer that does not come, and `mta-web` closes each
connection at once.

`/run/td-mta` belongs to `td-mta`. Each role's socket in it admits the one
group of its account. A role's runtime directory is private to it.

### Ports

| Direction | Port | For |
| --- | --- | --- |
| in | TCP 25 | mail from other servers |
| in | TCP 80 | HTTP-01 challenges only |
| in | TCP 443 | JMAP, and the MTA-STS policies |
| in | TCP 22 | operator, administrator and backup keys |
| out | TCP 465 or 587 | the smart host |
| out | TCP 443, port 53, UDP 123 | the certificate authority and updates, DNS, the time |

The provider's firewall admits TCP 25, 80 and 443 from anywhere and TCP 22
from the operator's and the backup machine's addresses only. Outgoing TCP 25 is
never used: Azure blocks it for most subscriptions, and the firewall denies it.

### Storage and memory

The store is `/var/home/td-mta/mail.store`, on the data disk, which is mounted
at `/var/home/td-mta`. The first boot formats a data disk that is wholly blank.
A disk that holds anything else is mounted if it carries this server's
filesystem and refused otherwise, never formatted. Mounting it takes seconds,
and longer after a power cut or when the disk is large. The server waits for
it up to an hour, and no mail service runs before: other servers send again
later. `/var/log/svc/mta-disk.log` says that it is mounting. Without its data
disk the server starts no mail service, so it cannot take mail into an empty
store on the system disk.

The store is created at 256 MiB and grows as mail comes, up to 256 GiB, so its
disk is what ends it. Give the data disk at least twice the room of the mail:
a backup is first written whole beside the store, and the archive of an account
being moved in needs its room as well. 100 GiB is enough for 45 GiB of mail.
While the store grows, a message that has no room yet waits up to 20 seconds.
When the store is full or its disk is, incoming mail is refused after that with
a temporary error and nothing is lost at the sender. The store admits 64
connections and caches 64 MiB.

Each service process plans its buffers against its own 704 MiB budget
([RESOURCES.md](RESOURCES.md)), most of it for messages of the largest size.
Give the machine 4 GiB. The units' `memory-max` values are set from a
measured run before the first domain moves.

### How much it takes

No limit here loses a message. What another server cannot deliver now, it is
told to bring again; what td-mail asks beyond a limit is refused and nothing of
it is done. The numbers are fixed in the image: a larger one takes a new image,
and where it says so more memory or disk.

| What | At most | It protects | Beyond it | Seen before |
| --- | --- | --- | --- | --- |
| The whole store | its disk, and 256 GiB | | new mail waits at its senders, for days if need be; reading, deleting and searching go on | `store-nearly-full`, when the disk has no room for a backup or four fifths are used |
| One account | the whole store | | as above | `account-nearly-full` |
| Folders of an account | 10,000 | the size of one answer | `overQuota`; mail comes as before | |
| One message, in or out | 50 MiB as it is sent, so about 36 MB of attachments | memory: four arrive at once | the sender gets it back at once; td-mail is told `maxSizeUpload` before it tries | the limit is announced to senders and to td-mail |
| Attachments uploaded in a day | 1 GiB an account; td-mail takes files of at most 32 MiB | the disk | refused (HTTP 507) until the oldest is a day old | |
| Recipients of a message going out | 1,000 | one answer | `tooManyRecipients` | |
| Recipients of a message coming in | 100 at a time | memory | the sender brings it again for the others | |
| Messages that wait to be sent | 10,000, or 4 GiB, an account | the disk | `overQuota` until some are sent | `unsent-mail` |
| Messages from one address on the Internet | 1,000 at once, then 1,200 an hour; 2 GiB at once, then 10 GiB a day | the store, against a flood | the sender is told to come again | |
| Senders connected at once | 32, and 6 from one address | memory | the sender is told to come again | |
| td-mail's connections | 32, and 32 that wait for news; one household 31 | memory | td-mail tries again after a second | |
| One request of td-mail | 256 messages or folders, 16 methods, 1 MiB; a change also what one transaction holds | the time of one answer | refused; td-mail knows the first three and asks in parts. `requestTooLarge` says that fewer at once will do, and `storageBusy` that a later time may | |
| Changes remembered for a device that was away | the last 50,000 | the store | the device reads its list again from the start | |
| Words of a message that can be searched | the first 8 MiB of its text | the index | the rest is not found, and the answer to a search says that it was not complete | |
| Accounts | 16 | memory | the command says so | |
| Addresses of all accounts, and domains that they are in | 4,096, and 256 | memory | the command says so and what makes room; mail to the others comes as before | `account-list` |
| Domains with an MTA-STS policy | 15 | the 16 certificates that the store has room for | `mta-sts-set` says so; mail to the other domains comes as before, without a policy | `mta_sts` in `status` |
| Lines in the report of an account's copy | 8 MiB each for messages, for folders and for deletions, some 60,000 lines | memory | the report says how many more there are; its numbers count all of them | |
| Devices of an account | 256 that are not revoked | | the command says so | `device-list` |

A mailbox of ten years with 500,000 messages, 1,000 folders and 50 GB meets
none of these on a disk of 128 GiB. A backup, its check and a restore read or
write the whole store, so they grow with it. More than 256 GiB takes one line
of the image, `max-size` of the mail database, up to 1 TiB: the store server
keeps 96 KiB of memory for every GiB it may grow to. The search index of one
store counts up to four thousand million word parts, about three to four
million messages; beyond that mail still comes, but searching it grows slow.

### Configuration

The store holds one text with the domains, the accounts, their addresses and
the smart host. Only operator commands write it. Each reads the selected text,
makes its change, loads the whole result as the services will, with the secrets
it names, and selects it, all together or not at all. When a service could not
work with it, or another command was faster, nothing is changed and the command
says why.

The store keeps the last 32 texts that were in use, each with the time of its
selection: enough to see what the last commands changed when something is wrong,
and what was there before. A text that a command stored and did not get to
select has no such time, and takes no place of the 32. Older ones go with the
next change, and so does a password that the text in use does not name.
No command shows them yet. To undo a change, give the command that does the
opposite.

Passwords and the certificates of a smart host's own authority are stored
apart from the text, which names them by number, and certificate keys with the
certificate. The schema gives the smart host's password to the relay only, and
the certificate's key to the two services that show it.

What belongs to the machine and not to the mail comes from the machine: the
host name, the ACME contact and directory from the image's `mail` file, and
the DNS servers from `/etc/resolv.conf`. A service whose machine has other DNS
servers than at its start ends within seconds, and td-svc starts it with those.
Ports are fixed. Mail to `postmaster` at any served domain goes to the account
that was created first. No account has to be made for it, and
`account-create postmaster@DOMAIN` is refused once there is one.

A service that finds no account or no certificate waits for it and looks again
every few seconds. Only the relay waits for a smart host: without one the
server receives mail and serves td-mail, and what is sent stays in the queue
until there is one. The five days after which a message is given up count from
when it was sent, here too. Every 30 seconds each service looks for a newer
configuration or certificate, finishes what it is doing, and goes on with that
one. It does the same when the store was replaced by a restored one.
No command and no restart is needed for any of them.

### Certificates

The certificate names the host name in `mail` and nothing else. All served
domains name that one host in their MX records, and clients use it in the
JMAP address, so moving a domain in needs no new certificate. Only a domain
with an [MTA-STS policy](#mta-sts) gets one of its own, for the host that
serves the policy.

The server contacts no certificate authority until the operator accepts its
terms once with `accept-terms`, and again if the host name, the contact or the
authority changes. `mta-acme` then asks for the certificate. It keeps what it
does in the store before it does it, so a restart goes on where it ended and
asks for nothing twice. It renews about halfway through the certificate's life
and tries again after a failure, at first after a minute and later after up to
six hours, or when the authority says. The other services use a new certificate
within 30 seconds. The name can change as often as it has to: accepting the
terms for a new one forgets the certificate of the one before.

The server accepts no mail and serves no client before it has a certificate. A
failed renewal keeps the current certificate, notes the reason in the
application log, and shows in `status`. After expiry the server refuses mail
temporarily.

### MTA-STS

A domain can tell other servers to deliver its mail only over TLS and only to
this server's name, so that nobody between them can turn that off (RFC 8461).
They read that in two places: a TXT record at `_mta-sts.DOMAIN` says that there
is a policy, and `https://mta-sts.DOMAIN/.well-known/mta-sts.txt` has it. This
server serves that page, for the domains that `mta-sts-set` names. Without the
command a domain has no policy, and its mail comes as before. `mta-sts-set`
refuses a domain that is too long for the page's address or ends in a number.

The policy names this server as the only one, the mode, and for how many
seconds others remember it: a day, unless the command says otherwise, and at
most a year. The modes:

| Mode | What other servers do when TLS or the name is wrong |
| --- | --- |
| `testing` | deliver all the same, and report it to whoever asked for reports |
| `enforce` | keep the mail and try again, and give it back in the end |
| `none` | deliver: the policy is taken back |
| `off` | the server serves no policy any more |

Each policy host has its own certificate, which `mta-acme` gets as it gets the
server's: from the same authority under the same terms, once the name leads
here. The server's own always comes first, and one that a policy host cannot
get changes nothing for mail and td-mail: only that policy is not served.
`status` has the days left and the failed attempts of each under `mta_sts`; the
log is about the server's own only. While attempts fail the next one waits
longer, up to six hours. After its DNS was put right, `off` and the mode again
let it begin at once.

The id in the TXT record is made from the policy, so it changes exactly when
the policy does, and other servers then read the page again. `dns` shows it, and
whether DNS has it. [OPERATING.md](OPERATING.md#announce-that-mail-comes-over-tls)
has the order of the steps.

### Operator commands

`ssh operator COMMAND` runs one command as `td-mta`. A command prints one
JSON line, takes secrets on standard input only and never prints one, except
that a new device's password is shown once. A command that changed nothing
says why, and what to do. [OPERATING.md](OPERATING.md) says in which order to
use them.

| Command | Work |
| --- | --- |
| `accept-terms` | allow certificate issuance |
| `smart-host-set HOST PORT USER` | sign in to the smart host as the relay will, and use it if that works |
| `account-create ADDRESS [NAME]` | an account with its address, its domain, the folders that td-mail files mail in and a password for td-mail |
| `account-list` | every address and its account |
| `address-add ACCOUNT-ADDRESS NEW-ADDRESS` | the account receives for the new address too, and for its domain |
| `address-remove ADDRESS` | mail to it is refused from now on; what came for it stays in the account |
| `device-create ADDRESS LABEL`, `device-list ADDRESS`, `device-revoke ADDRESS ID` | td-mail passwords |
| `account-copy ADDRESS URL USER [--new-address] [--trash NUMBER]` | copy the account of USER at another server into that of ADDRESS. `--new-address`: it is the same server as before at another URL. `--trash`: so many messages that were deleted there may go to the Trash here |
| `account-copy ADDRESS URL USER --only-new [--without NUMBER]` | the account has moved here: from now on, add only messages that are new there. `--without`: although so many were not copied |
| `account-copy ADDRESS URL USER --back-to-copying` | take that back, and copy as before |
| `account-copy-stop ADDRESS` | end that copy, or be done with one that failed; what is here stays |
| `account-copy-report ADDRESS` | what the last copy that came to its end found, as text |
| `mta-sts-set DOMAIN testing\|enforce\|none\|off [SECONDS]` | the domain's [MTA-STS policy](#mta-sts), and for how long others remember it |
| `route-repair` | try the smart host again after it refused a password or showed a wrong certificate |
| `dns` | the records the domains need, and whether DNS has them |
| `status`, `logs [COUNT]` | health and the application log |
| `backup-key-set` | let the public key on standard input pull backups, in place of the one before |
| `backup` | a verified copy of the store, on standard output |
| `restore` | take the store from a backup on standard input |

`smart-host-set` reads the password from the first line of its standard input,
which it reads to its end. Certificates after the password are who vouches for
the smart host, if no public authority does. The store forgets the password
before it, which then only older backups still have.

**Mail to an address that no account has is refused at once and for good.** The
sender does not try again. An address belongs to one account, and a command
that would give it to another says whose it is. A domain is received for as
soon as an account has an address in it, and no longer once its last address
was removed. `dns` names the records of each. The address that an account was
created with stays with it, as it signs in and sends with that. A change is in
use within half a minute.

### Backup and restore

One key has the `backup` role. It may run exactly two commands: `backup` and
`status`. It gets no shell, and every other command and any argument is
refused.

A machine elsewhere pulls a backup once a day. It keeps the last seven, and one
of each of the last eight weeks, so that a fault noticed late can be undone. The
backup contains all mail and all credentials, so that machine is trusted as
the server is. It can [encrypt its copies](OPERATING.md#encrypt-the-copies)
with a key that cannot open them, which protects the copies and not the
machine. `restore` takes only the opened backup. A backup is taken while the
server works. It is first written
whole to the data disk, which therefore needs as much free space as the store
uses and one GiB more. If there is less, `backup` refuses at once and leaves the
room to the mail. Every block of the copy is checked before the first byte
leaves. So a slow connection does not hold the store. `status` alarms when the last backup that
left whole is older than a day and a half.

**A provider's snapshot of the disk is not a backup.** A server started from
one does not know that it is old: it sends again what waited when the snapshot
was taken, and passwords revoked since work again. Only `restore` prevents
that. For the same reason nobody opens a backup by hand with td-db's own tools:
td-db refuses every service on such a store until its barrier is cleared, and
`restore` is what clears it safely.

If the disk is lost, mail and changes since the last backup are lost with
it, up to one day.

`restore` puts a backup on a new server. It refuses one that has an account
already, so it never replaces mail. It opens the copy where no service can
reach it, changes there what a copy from the past must not keep, and only then
looks once more for an account and puts it in the place of the empty store. No
command can make an account in that moment. After a failure the server is as
empty as before, and the command can be repeated. One error is different,
`restart`: the backup is in its place, but the store server still has the empty
store open and ends with the machine's next restart. What it changes:

- **A message that still waited in the backup is never sent again.** The old
  server may have sent it after the backup was made, and nothing in the backup
  can tell. So none of them stays in the queue: each is closed as undecided,
  and its sender finds a report in the Inbox and sends it again if it is
  missing. No command releases them. However many there are, the restore goes on
  while the store takes each change within a minute.
- Every device password is revoked, since one may have been revoked after the
  backup. Make new ones with `device-create`.
- The store gets a new identity, so nothing that a service of the old server
  still wants to write is accepted.

Switch the old machine off first, if it still runs. The new one sends and
receives as soon as the restore is done.

### Monitoring

`status` reports what each service said last, the certificate's remaining
days, how long the oldest message has waited to be sent, whether the smart host
was refused, whether the time service has heard the time from the network, and
when it last did if not, which account is fullest and how full it is in
percent, how full the store and its disk are, when the last backup was given
out and how far each [copy of an account](#moving-an-account-in) is.
`attention` names what needs a person, and the command fails if it names
anything. The machine that pulls the backups runs it on a schedule and raises
the alert. The server sends no mail about itself: a mail server that is down
cannot report that it is.
Each service writes its state into the store once a minute and whenever it
changes: `starting`, `ready`, or what it waits for, as in the line it prints.
Its role in the store gives it its name there, so none can speak for another.
`status` calls one `silent` that has written nothing for five minutes. It also
connects to ports 25 and 443 itself, and calls the service there `unreachable`
if it does not greet or answer TLS although it says that it is ready. `copy`
writes no state: it is `ready` if it answers the command, and `unreachable` if
nobody is there. It sees to one command after the other, so it is `no-answer`
if it says nothing for five seconds. Then `copies` has what the store knows,
and nobody is called: ask again in a minute. If it stays so, the service is
stuck, and a restart of the machine helps.

A start takes seconds, and is cut off within two minutes when the store or the
certificate authority is slow. So `starting` needs a person once it has lasted
for more than five minutes. A service on a server that is not set up yet does
not start for longer: it says what it waits for. `status` calls a service
`restarting` that has started five times, each time within ten minutes of the
time before, until it has run for ten minutes. It then ends again and again,
which updates, reboots and changed settings do not explain.

The files in `/var/log/svc` are not for `operator`, which runs the server's own
commands only. The machine's login reads them, the `--user` that
[its image](#the-image) was built for, and can change nothing there. The name
of the file is that of the service, as in `mta-web.log` or `mta-relay.log`:

```text
ssh NAME@HOST /bin/cat /var/log/svc/mta-web.log
```

| `attention` | What to do |
| --- | --- |
| `no-smart-host` | nothing can be sent yet: `smart-host-set` |
| `no-account`, `terms-not-accepted` | the setup is not finished |
| `no-certificate` | `logs` has the reason; port 80 must be reachable from anywhere |
| `certificate-renewal` | the certificate ends within two weeks: as before |
| `mta-sts` | a policy host has no certificate, or one that ends within two weeks: `mta_sts` says which. Its name must lead to this server, which `dns` shows; [MTA-STS](#mta-sts) says how it begins anew |
| `unsent-mail` | a message waits for more than four hours: `logs` says why |
| `route-repair` | `smart-host-set` with the right password, or `route-repair` |
| `machine-clock` | nothing works before the clock is known, ten minutes after a start at most. If it stays, the clock runs ahead or is more than a day off: put the clock of the machine's host right, then restart the machine. While the store is not open, `status` says only this, and `no-network-time` if the time service heard none |
| `no-network-time` | mail comes and goes, but what cannot be sent is never given up; `network_time_last_heard` says since when; see the time service |
| `account-nearly-full` | an account has used four fifths of what it may hold, and a full one takes no mail: delete mail there, and empty its Trash |
| `store-clock-ahead` | the store has seen a time that is still to come, so nothing refused is tried again before then |
| `services` | a service is silent, unreachable, does not get past its start, starts again and again, or cannot reach the store: `services` says which one, and [its file](#monitoring) in `/var/log/svc` why |
| `configuration-refused` | a service cannot use the configuration: [its file](#monitoring) in `/var/log/svc` says why, and the operator command that set it can set it again |
| `store-nearly-full` | four fifths of the store are used, or the disk has less room than a backup needs |
| `backup` | the last backup is older than a day and a half, or there is none |
| `account-copy` | the copy of an account needs a person, or nothing of it has moved for an hour: `copies` has its state, and [Running a copy](#running-a-copy) says what each means |

After an update that brings [a new version of the store](#a-new-version-of-the-store)
`status` leaves out what only an open store knows. It says `store_version`,
`system_version` and in `store_change` what the store does:
`waiting-for-system` until the system has found itself well, then `waiting`,
`starting`, `building` and `built`. `store_change_rows` counts the rows read for the new
indexes, of `store_change_rows_most`; both are 0 before it builds. No time is
set for that. `network_time` is there as always, and `attention` names only
`no-network-time`. The command fails, and its `help` names the way out, if a
person has to do something:

| `error` | What it means |
| --- | --- |
| `newer` | the system went back, and the store has the newer one's version: update again |
| `older` | a system from in between has to come first |
| `no-room` | the store and its disk may not have the room for the new indexes, and `help` says how much is missing. With more on the data disk it goes on by itself |
| `refused` | the store's server does not begin for another reason: go back with `rollback` |
| `failed` | what is stored does not fit the new version: go back with `rollback` |
| `stuck` | nothing has moved for half an hour |

## Moving an account in

The source is any server that speaks JMAP, a td-mta one included. It keeps
running and is never written to.

1. Create the account, its addresses and a device password on this server.
   Mail for the domain still goes to the old server.
2. Run `account-copy`, with the address of the source's JMAP session, which
   is `https://HOST/.well-known/jmap`, the user there, and the password that
   td-mail uses for it on standard input. The server copies folders and
   messages in the background. `status` shows how far it is.
3. Compare both accounts with `td-mail --compare OLD NEW --read-all`
   (`td-mail/README.md`, "Comparing two accounts"), and look at the new one in
   td-mail. The comparison asks the two servers alone and knows nothing of the
   copy, so it also finds what the copy would not know that it did wrong.
4. Lower the DNS lifetime a day ahead and run `account-copy` again. When that
   has come to its end, compare them again. Then run it with
   [`--only-new`](#the-switch), and point the domain's MX at this server and
   td-mail at the new account.
5. Repeat `account-copy` with `--only-new` until it copies nothing and the old
   records' lifetime has passed. The old server accepts mail until then, so
   nothing is refused on either side.

Going back is a DNS change as long as no mail has arrived here. After that,
the new mail has to be copied back first.

### Running a copy

The command returns as soon as the copy has begun. One account is copied at a
time. While the copy of an account is open, also one that was interrupted, that
of another is refused, and the answer names the open one: `account-copy` for it
goes on, `account-copy-stop` ends it.

A wrong URL or user is corrected by the right command. Once something was
copied, an account is copied from that server and that account there only. If
the server got another URL, as when this one takes over its name, say so with
`--new-address`: what is here already is not copied again. If mail of a wrong
account was copied, nothing takes it out again as a whole: restore a backup
from before on a new server.

A copy first adds up the messages that are not here yet, and refuses to
begin if the store and a backup beside it have no room for them. The state in
`status` then says by how much the disk is too small for both.

While the other server or the store is away, a copy waits and asks again after
one second to five minutes, however long that takes. `status` says
`waiting for the other server`, and `attention` names `account-copy` if nothing
has moved for an hour. The version of this server that used PostgreSQL answers
three requests at a time and refuses a fourth. If td-mail is used there while
the copy runs, one of the copy's is refused now and then, which costs it that
second and nothing else.

Nothing of a copy is lost if it is cut off, and `account-copy` goes on with
what is missing. The password is kept nowhere, so after a restart of the
service or the machine the command has to be given again: `status` says
`interrupted, repeat account-copy`, and `attention` names it. The same command
while the copy runs begins it anew with the password given last.

`attention` names `account-copy` for each state that needs a person. It ends
with `account-copy-stop`, also if the copy cannot be repeated or need not be
better than it is.

| State | What it means |
| --- | --- |
| `starting`, `adding up what is there`, `copying`, `looking for what is left` | it goes on |
| `waiting for the other server` | it goes on once that answers. If it never did, look at the URL: a name that is wrong and a server that is away look the same |
| `complete` | all that is there is here, and the same |
| `complete, see the report` | all messages are here, and not all is the same |
| `not complete, see the report` | some messages could not be copied, or the other server has more than it showed: repeat the command |
| `asks before moving to the Trash` | much was deleted there, or that server is mistaken: read the report, look there, and [agree to the number](#what-a-copy-does) or leave it. All else that could be copied was, and the report counts what failed |
| `sign-in refused`, `address not found`, `answer not understood` | what the other server said: correct the command and repeat it |
| `has more folders than it lists` | the other server does not list more than so many folders at once, and has no way to ask for the rest: it cannot be copied from until there are fewer. The version of this server that used PostgreSQL lists 256 |
| `takes one call at a time` | the other server wants each question in a request of its own, and a copy asks two at once: it cannot be copied from |
| `no room: N MiB more` | the disk has to be bigger by so much first |
| `more than the store may hold` | the store ends at 256 GiB: something has to be deleted there or here first |
| `another account than before` | the user there has another account than the one that was copied |
| `failed` | the store did not take it: look into [`/var/log/svc/mta-copy.log`](#monitoring) |
| `stopped` | by `account-copy-stop`, or by a restore in the middle of it: `account-copy` goes on with it |

### The switch

With `--only-new` the account has moved here, and the old server no longer
counts for what is here. Each run adds the messages and folders there that
never came here, by the same rules as [below](#what-a-copy-does), and gives a
message with very many folders or flags the rest of them if a run was cut off
in the middle of it. If that message was changed here since, it stays as it is,
and each report says so. Nothing else that was changed or deleted there is
taken over, and what was changed or deleted here stays so. `status` shows
`only_new` for such an account.

The store keeps that from the moment the command is taken, whatever comes of
the run. A later `account-copy` without `--only-new` is refused as `switched`,
so an old command that is repeated undoes nothing. Only `--back-to-copying`
takes it back: then the old server counts again for all that nobody changed
here, as described below, and mail that arrived here stays.

The first `--only-new` is refused as `not-ended` if the last copy has not come
to its end, and as `not-complete` if messages there are not here, or if nobody
knows whether there are any. The answer names their number, and `--without`
with that number goes on all the same. Each later run tries them again. If the
last copy ended with something to read in the report, the answer says so under
`know`, as the switch leaves that as it is.

### What a copy does

Every source message and folder has a durable receipt, so a repeated copy
never duplicates it. The receipt says how the copy left the object here. Each
run compares the source with the receipts:

- something new at the source is added;
- a folder that changed there is changed here, if nobody changed it here
  since it was copied;
- a message that was put into other folders there or got other flags does so
  here, if nobody changed it here since it was copied;
- a folder or message that was changed here stays as it is here, whatever it
  is there. The report names it if it is another way there: a folder always,
  and a message if it changed there as well;
- a message that was deleted here is not brought back, and the report says
  how many those are;
- a message that was deleted there goes to the Trash here, if nobody changed it
  here since it was copied, else it stays and the report names it. If that
  server has it again later, it leaves the Trash again;
- a folder that was deleted there stays here, and the report names it. One
  that has another name there is the same one;
- what did not come from the source is never touched, so mail that already
  arrives here is safe. Only a folder with a role, such as the inbox, becomes
  that of the first folder there with this role.

Message bytes, received dates, folders, memberships, keywords, read state,
drafts and sent mail are kept exactly.

The source is asked for one thing at a time, and for at most 256 messages at
once, or as many as it says that it takes. If it refuses that all the same,
it is asked for fewer, one at least. The folders come all at once, or in such
parts from a source that does not give so many and knows `Mailbox/query`.
From one that does not know it, such an account is not copied.

A run goes through the source's list of messages twice, as mail that is
deleted there meanwhile moves the others. Then it compares the number of
messages that the source says it has with those that have a receipt, and asks
for each of these by its id. If the source has more than were copied or
failed, the list did not show them: the run goes through it again, four times
at most in all. A run is complete only if that number is right. Otherwise the
report says how many are missing, or that the source gave no number.

### What comes changed or not at all

What this server cannot hold of a message or folder is left out, and the
rest comes. The report names each: the message's id there, its folder and
what is missing.

| There | Here |
| --- | --- |
| A flag that JMAP does not allow | the message without it |
| A folder that is not in the list, or that the account has no room for | the message in its other folders, else in the nearest around it that is here, else in the inbox, until a later run finds that folder. One that was copied before stays where it is if none of its folders is here, and leaves none if the list lacks one |
| Folders or flags that are not understood | the message in the inbox or without flags. One that was copied before keeps those that it has |
| More than 1,024 flags or more than 256 folders | the message with the first of them |
| No time that can be read | that of the message before it |
| No thread id | a thread of its own |
| A folder name that is not allowed, or that two folders in one place have | another name: without what is not allowed, or with a number |
| A role or a place in the order that no folder may have, or a role that two folders have | the folder without the role, or behind the others |
| A role that a folder made or changed here has | the folder with the role it has here already, or with none |
| A folder in one that is not here | in the nearest around it that is here, else at the top |
| A folder in one that is not there, or in itself | at the top |
| A name that a folder made here has | the name it has here already, or one with a number, until its own is free |
| A folder in one that lies in it here, as it was moved here | at the top, until that is no longer so |
| Another role for the folder that is the inbox here | still the inbox, unless another folder there is it |

Every folder there has one of its own here: the one with its role, else a new
one. A folder that was made here is never taken for one of there because of
its name.

A folder that was deleted here is never made again. New mail in it there goes
to the nearest folder around it that is here, else to the inbox. A message that
is here already stays where it is if it was moved into that folder there, and
only its flags follow; if it is in the Trash here, it goes where new mail would.
A new folder in it there is made in the nearest one that is here, else at the
top. The report has one line for each folder that was deleted here: how many
messages that are in it there are elsewhere here, and where new ones go. So
repeating the copy does not bring back a folder that was deleted by mistake.
Make one by hand then and move the mail there, also what
later runs bring.

Whoever uses the account while a copy runs does not disturb it. Where a message
goes is worked out from the folders that are here at that moment, so a folder
that is deleted between two steps is one that was deleted here, and what the
owner did last holds. What cannot be settled in that run is named in the report
and left for the next one.

The copy deletes no message, and the store gives it no right to. A message in
the Trash stays there until somebody empties the Trash: nothing here does that
by age. If no folder here has the role of the Trash, what was deleted there
stays where it is, and the report says so.

A message is taken for deleted only if the old server says of its id that it has
none. That a list does not show it says nothing. The messages that the server
still has by their ids, with those that failed, must also be exactly as many as
it says that there are in all; else none goes to the Trash.

A server that was emptied, or that a backup set back, says the same as one where
somebody cleaned up. So 20 messages may go to the Trash without a word, or one
in twenty of the copied ones that were there until now if that is more. This
counts over all runs, also those that were interrupted. If more would go, none
does: the state is `asks before moving to the Trash`, `attention` names it, and
the report says how many they are, out of which folders, and how many went
before. It cannot name the messages, as the copy may not read the mail here. To
see them, compare these folders in td-mail with the same ones at the old server:
what is here and not there would go. If that is right, repeat the command with
`--trash` and that number: so many may go in that run, and the count begins
anew. What went is taken off your number, so a run that pauses and starts again
does not use it twice. The number ends with the run. A message that is in the
Trash here already does not count, so an emptied Trash there asks nothing.

The store keeps the count and your number, and only the use of your number
lowers the count. But the service that copies says what it moves, so this is a
brake for a mistaken server, not for somebody who took over the service.

A run that does not come to its end leaves the report of the last one that
did.

A message is not copied if it is longer than 64 MiB, has no bytes, if the
old server does not give its id or its bytes, or if this server has no memory
at that moment for it or for one of its folders. The others go on, the
report says why, and every run tries it again.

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
