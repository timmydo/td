# Operating the td mail server

What the person who runs the server does, and what each step proves.
[SERVER.md](SERVER.md) says how the server works. `operator` below is an SSH
host entry for the server with the user `td-mta` and the operator's key.

## Set a server up

You need a td mail server with a public address, a domain whose DNS you can
change, and, to send mail, an account at a smart host with a user name and a
password for SMTP.

1. **Name.** Point an A record for the server's host name at its address. The
   host name is the one in the image's `mail` file.
2. **Certificate.** Read the terms of the certificate authority named in that
   file. Then:

   ```text
   ssh operator accept-terms
   ```

   The server asks for its certificate within half a minute. If it cannot get
   one, `status` shows `no-certificate`, and `logs` has an entry
   `certificate_renewal_failed` with the reason.
3. **Smart host.** This can come later: without it the server receives mail,
   `status` shows `no-smart-host`, and what you send waits, for five days at
   most. The command signs in with what you give it, and changes nothing if
   that fails. It reads the password from the first line of its input, and the
   input to its end. Start it, paste the password, press Enter and then Ctrl-D:

   ```text
   ssh operator smart-host-set smtp.example.com 465 USER
   ```

   So the password is in no command line and not in the shell's history. It
   does show in the terminal: close that afterwards, or run `stty -echo`
   before and `stty echo` after where the system has `stty`.

   Add at your DNS provider the SPF and DKIM records that the smart host's
   own pages show for your domain. They belong to the smart host, which signs
   the mail, so this server cannot know them.
4. **Account.** This also makes the server receive for the domain:

   ```text
   ssh operator account-create you@example.com Your Name
   ```

   It prints the address of the server, the user name and a password, once.
   Save the password as an entry of td-pass, and close the terminal. The rest
   goes into td-mail's configuration, `~/.config/td-mail/config.toml`:

   ```text
   [account.mail]
   well_known_url = "https://mail.example.com/.well-known/jmap"
   username = "you@example.com"
   secret = "td-pass"

   [mail]
   reply_from = "you@example.com"
   ```

   Open td-mail, which cannot sign in yet. Then open the password notebook
   from the launcher, unlock it, select the entry and choose Mail. It shows
   the account, the server and the user name: approve them, and let td-mail
   connect again. The notebook must be unlocked whenever td-mail signs in.

   td-pass gives a password to td-mail on td only. On another system save the
   password in a file beside `config.toml` that only you can read
   (`chmod 600`), and name it in place of the `secret` line:
   `password_file = "mail.password"`.

   Send a message from td-mail to an address elsewhere. When it arrives, the
   certificate, the account and the smart host all work.
5. **Mail to you.** `ssh operator dns` lists the records of your domains.
   `found` says what DNS has: compare the addresses of the A record with the
   server's own, which it cannot know itself. Add the MX record it names. From
   then on other servers deliver here; answer the message from step 4 to see
   it.

Then check:

```text
ssh operator status
```

`attention` is empty but for `backup`, until the first one was pulled.

## Announce that mail comes over TLS

This is for a domain whose mail comes here, and it is optional.
[MTA-STS](SERVER.md#mta-sts) says what it does. Keep to this order, since a
policy that others cannot read, or that is wrong, can hold up mail:

1. Add an address record for `mta-sts.example.com` with the server's address.
2. Announce the policy without consequences, and wait until `attention` in
   `status` no longer names `mta-sts`, a few minutes:

   ```text
   ssh operator mta-sts-set example.com testing
   ```

   Then open `https://mta-sts.example.com/.well-known/mta-sts.txt` from
   elsewhere. It says `mode: testing` and names the server.
3. Add the TXT record that `ssh operator dns` names for `_mta-sts.example.com`.
   A day later `dns` succeeds, and mail still comes.
4. Give the command with `enforce`, and put the new id from `dns` into the TXT
   record. Later give it with a longer time, such as 1209600 seconds for two
   weeks: `enforce 1209600`. That is a new id again.

A domain that had a policy at another server takes the same steps, and the MX
record comes after the third. Others may still remember the policy that names
the old server. With the new id in DNS they read this one before they give mail
back.

To end it, set `none` and put the new id into DNS. Once the time has passed that
the policy before it named, remove both records and set `off`. Do that before
the last address of a domain goes, or before the domain moves elsewhere.

## Copy an account from another server

The other server has to speak JMAP over HTTPS, as td's do. It keeps running
and is never written to. Create the account here first, as in step 4 above, and
give it the other addresses that it has at the other server:

```text
ssh operator address-add you@example.com info@example.com
ssh operator account-list
```

Mail to an address that is not in that list is refused for good. So before the
domain's mail comes here, the list has to have every address that receives mail
at the other server. `postmaster` needs none: its mail goes to the first
account.

Then start this, type the password that td-mail uses at the other server,
press Enter and then Ctrl-D:

```text
ssh operator account-copy you@example.com https://OLD/.well-known/jmap USER
```

It returns at once, and `ssh operator status` shows under `copies` how far the
copy is. When its state begins with `complete`, read what was found:

```text
ssh operator account-copy-report you@example.com
```

If it says anything else for long, or `attention` names `account-copy`,
[Running a copy](SERVER.md#running-a-copy) says what each state asks for.
Repeat the command whenever you like: it adds what is not here yet, and takes
over what changed there in what is here. What was deleted there goes to the
Trash here; if that is much, the state is `asks before moving to the Trash`,
and the report says how to agree. It also has to be repeated when
`status` says `interrupted`, which a restart of the server does.
[What a copy does](SERVER.md#what-a-copy-does) says what becomes of what
changed on either side since.

When the domain's mail is to come here, let a copy come to its end once more.
Then give the command with `--only-new` behind the user, and use only that
from then on. It adds the mail that still arrives at the other server and
changes nothing else here. [The switch](SERVER.md#the-switch) says more.

## Pull a backup every day

A td desktop includes `td-mail-backup` and [td-jobs](../td-jobs/DESIGN.md).
A copy contains all mail and credentials. Protect the machine that keeps
it as carefully as the server.

Make an Ed25519 key without a passphrase on that machine and give its
public part to the server. This replaces the previous backup key. The
key can run only `backup` and `status`.

```text
ssh operator backup-key-set < mail-backup.pub
```

Make an SSH host entry named `mail-backup` with that key and user
`td-mta`, like `operator`. Check the server's host key against the one
you recorded and put it in `known_hosts` on this machine. The job
refuses an unknown key and cannot ask questions.

Reserve a private directory on a filesystem that supports hard links.
Run these commands as yourself.

```text
mkdir -m 700 "$HOME/mail-copies"
mkdir -p -m 700 "$HOME/.config/td-jobs"
```

Save these two lines in `~/.config/td-jobs/mail-backup`. Jobs start in
your home directory.

```text
every = day
run = td-mail-backup pull mail-copies
```

The first pull starts within a scan of the unlocked desktop. If you
miss several days, the next login catches up once. See its progress
and last result with `td-jobs`, read the last output with
`td-jobs log mail-backup` and request a fresh copy with
`td-jobs run mail-backup`. The desktop reports a failure once. A job
that fails retries after 15 minutes. If that fails, retries are six
hours apart. An earlier regular run always takes precedence.

The pull checks for a newer copy and a blocked destination before
asking the server for a backup. It checks the downloaded file before
replacing a copy or removing old ones. It keeps seven daily copies and
the last copy of each of eight weeks, named `mail-YYYY-MM-DD` and
`mail-week-YYYY-WW` in UTC. The ISO week year can differ from the
calendar year.

The final `status` fails the job if `attention` is nonempty. The new
copy stays in place. The server reports a missing backup or one older
than 36 hours. It counts from the last complete transfer. Check the
local result too, since the server cannot tell whether the desktop
saved it.

To check a saved file again on the desktop, run
`td-mail-backup verify "$HOME/mail-copies/mail-2026-01-31"`, substituting
its date. A successful check is still only a check of the backup stream.
Practise a restore too.

## Restore

Practise this once before mail that matters depends on it.

1. Switch the old machine off, if it still runs.
2. Start a new server with the same host name and an empty data disk. It has
   a new SSH host key: compare it, and put it in the place of the old one in
   the `known_hosts` of the operator and of the machine that keeps the
   backups.
3. Give it the newest backup, and create no account before:

   ```text
   ssh operator restore < mail-2026-01-31
   ```

   If it fails, nothing has changed and it can be repeated. Only the error
   `restart` means that the backup is in its place already: then restart the
   machine instead.
4. Give it the backup key again, with `backup-key-set` as above. It was on
   the old data disk.
5. Make a new password for each person with
   `ssh operator device-create ADDRESS LABEL`, and give it to td-mail as in
   step 4 of the setup.
6. If the address of the server is another one, change its A record. `dns`
   shows what DNS has.
7. `ssh operator status` names nothing but `backup`, and not even that once
   the next backup was pulled.

Messages that waited to be sent when the backup was made are not sent. Their
sender finds a report for each in the Inbox, and sends again what did not
arrive. Mail that came after the backup is lost.

## Update and go back

The server builds and installs the newest td by itself, for the key given as
`--admin-key` when its image was built:

```text
ssh td-admin@mail.example.com update-from-source --no-reboot
ssh td-admin@mail.example.com status
```

When `status` says that the update is installed, pull a backup, and restart:

```text
ssh td-admin@mail.example.com reboot
ssh operator status
```

While the machine restarts, other servers keep their mail and try again.
Going back to the version before is one command, which restarts it too. Mail
stays as it is, since the store is on its own disk:

```text
ssh td-admin@mail.example.com rollback
```

An update may bring a new version of the store. The new system then changes the
store after the restart, and takes no mail until that is done. `status` says in
`store_change` how far it is. Once it is done the version before cannot use the
store any more: after a `rollback`, `status` says `newer`, and the server works
again when you update again. [SERVER.md](SERVER.md#a-new-version-of-the-store)
says more. If `status` fails, its `help` says what to do.

A server that cannot update itself gets a new image instead
([td-infra](../td-infra/MAIL.md#flows), "Replace").

## A lost device

`ssh operator device-list ADDRESS` shows its ID,
`ssh operator device-revoke ADDRESS ID` ends its access within five seconds.
