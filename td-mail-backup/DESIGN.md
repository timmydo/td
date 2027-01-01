# Pulling a mail backup

`td-mail-backup` runs on the desktop that keeps the backup. It uses
the person's `mail-backup` SSH alias and a private directory reserved
for these copies. No address, key or job is built into the image.
[The operator's guide](../td-mta/OPERATING.md#pull-a-backup-every-day)
owns setup and [the server](../td-mta/SERVER.md#backup-and-restore)
owns the two commands this key may run.

`td-mail-backup verify FILE` checks an existing copy.
`td-mail-backup pull DIRECTORY` requires an existing private directory
so that a missing destination is visible. Serialize pulls in that
directory. Check the clock against existing copies, both destinations
and hard-link support before asking for a backup. The server records a
whole transfer even if the desktop cannot save it.

Download to a private temporary file, wait for a successful SSH exit,
sync it and read it back with the stream checker behind
`td-db-server verify-backup` (td-db/DESIGN.md §17). Check the directory
again for changes during the download. Only then publish
the daily file and a hard link for its ISO week, replacing each name
atomically. Use UTC throughout. The week belongs to the year of its
Thursday, including across New Year. Refuse to rotate behind a newer
dated copy until the clock or the names are corrected.

Reserve `.mail-backup.part` and `.mail-week.part` in this directory.
The next pull can discard either after an interruption. A stop between
the two renames may leave the verified daily copy beside the previous
weekly copy. No pruning has begun and repeating the pull is safe.

Prune only after both names are durable, keeping the latest seven days
and the last copy of each of eight weeks. Only complete names in those
two formats participate. The final SSH command is `status`, whose exit
status makes the job fail when the server reports anything in
`attention`. That failure keeps the new backup.
