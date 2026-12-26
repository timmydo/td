# Operating the td mail server

What the person who runs the server does, and what each step proves.
[SERVER.md](SERVER.md) says how the server works. `operator` below is an SSH
host entry for the server with the user `td-mta` and the operator's key.

## Set a server up

You need a td mail server with a public address, a domain whose DNS you can
change, and an account at a smart host with a user name and a password for
SMTP.

1. **Name.** Point an A record for the server's host name at its address. The
   host name is the one in the image's `mail` file.
2. **Certificate.** Read the terms of the certificate authority named in that
   file. Then:

   ```text
   ssh operator accept-terms
   ```

   The server asks for its certificate within half a minute. If it cannot get
   one, `status` shows `no-certificate` and `logs` why.
3. **Smart host.** The command signs in with what you give it, and changes
   nothing if that fails. The password is read from the first line you type:

   ```text
   ssh operator smart-host-set smtp.example.com 465 USER
   ```

   Add at your DNS provider the SPF and DKIM records that the smart host's
   own pages show for your domain. They belong to the smart host, which signs
   the mail, so this server cannot know them.
4. **Account.** This also makes the server receive for the domain:

   ```text
   ssh operator account-create you@example.com Your Name
   ```

   It prints the address of the server, the user name and a password, once.
   Put them into td-mail's configuration:

   ```text
   [account.mail]
   well_known_url = "https://mail.example.com/.well-known/jmap"
   username = "you@example.com"
   password_command = "td-pass show mail"

   [mail]
   reply_from = "you@example.com"
   ```

   Send a message from td-mail to an address elsewhere. When it arrives, the
   certificate, the account and the smart host all work.
5. **Mail to you.** `ssh operator dns` lists the records that are still
   missing. Add the MX record it names. From then on other servers deliver
   here; answer the message from step 4 to see it.

Then check:

```text
ssh operator status
```

`attention` is empty but for `backup`, until the first one was pulled.

## Pull a backup every day

Make an Ed25519 key without a passphrase on the machine that will keep the
backups, and give its public part to the server. It replaces the one before,
and can run `backup` and `status` and nothing else:

```text
ssh operator backup-key-set < mail-backup.pub
```

`mail-backup` below is an SSH host entry with that key and the user `td-mta`,
like `operator`. On the machine that keeps the backups:

```text
set -e
umask 077
new=mail-$(date +%Y-%m-%d)
ssh mail-backup backup > "$new.part"
td-db-server verify-backup --in "$new.part"
mv "$new.part" "$new"
ls mail-????-??-?? | head -n -7 | xargs -r rm --
ssh mail-backup status
```

Run it from a scheduler that tells you when it fails. It fails when the copy
is damaged or cut short, and when `status` finds something wrong. It removes
an old backup only after a new one was verified.

## Restore

Practise this once before mail that matters depends on it.

1. Switch the old machine off, if it still runs.
2. Start a new server with the same host name and an empty data disk.
3. Give it the newest backup:

   ```text
   ssh operator restore < mail-2026-01-31
   ```
4. Make a new password for each person with
   `ssh operator device-create ADDRESS LABEL`, and put it into td-mail.
5. If the address of the server is another one, change its A record.

Messages that waited to be sent when the backup was made are not sent. Their
sender finds a report for each in the Inbox, and sends again what did not
arrive. Mail that came after the backup is lost.

## A lost device

`ssh operator device-list ADDRESS` shows its ID,
`ssh operator device-revoke ADDRESS ID` ends its access within five seconds.
