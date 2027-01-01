# Personal jobs

The desktop starts `td-jobs serve` through `td-login exec-primary` in
the session group. Only this unprivileged program reads a person's jobs.
The supervisor already owns restart and shutdown. Giving it timers would
make root parse commands from home. A headless session could supply its
own start and notice policy later.

## One file per job

Create a directory `~/.config/td-jobs`. Here is a file named `mail-backup`.

```text
every = day
run = sh bin/backup.sh
```

The directory and its regular files must belong to you and exclude
writes from other users. One 128 KiB buffer reads a file, as large as
one Linux argument. Longer commands go in a script.

The name starts with an ASCII letter or digit and otherwise takes ASCII
letters, digits, dash, underscore and dot. Dot files are for staging.
The list shows every bad name. A bad name or unreadable directory
gets one service log warning until a clean scan.

Use exactly one `every` (`hour`, `day` or `week`) and one `run`. Blank
lines and lines beginning with `#` are ignored. Words separated by white
space are literal arguments. Put quoting, expansions and pipelines in a
script. The working directory is home, stdin is empty and the command
inherits the primary account's environment and ordinary rights. Treat
write access here like write access to your shell startup files.

## When it runs

There is no service on a server and the live installer skips it. New
runs wait for the compositor to answer `unlocked` on its human control
socket. Locking leaves running work alone. On td's single desktop the
session ends with the service. Its stop at logout or shutdown sends TERM
and then KILL to the service group, jobs included (td-svc/DESIGN.md §4).
Run foreground commands that stay in that group. Removing a file retires
the job on the next scan, allowing a run in progress to finish. There is
no run timeout.

The service scans every ten seconds. A new job is due immediately.
A regular start sets the next one 1, 24 or 168 hours ahead. A late
start covers all missed turns. A manual start resets the interval. A
run that outlasts its interval can be due again as soon as it finishes.

Retry 15 minutes after a failed run ends to give the network time to
return. If the retry fails, wait six hours between attempts. That
leaves another chance within the twelve hours between a daily backup
coming due and the server's stale alarm, without repeating a full
transfer every 15 minutes during a persistent warning. The next
regular turn always wins if earlier. A retry never shifts it.

If the clock moves behind a recorded time, restart the delays once on
the new clock. Keep the actual dates for display. A forward jump costs
at most one catch-up.

## State and notices

`td-jobs` lists the last start, result and due time, including a running
job's start and a bad file's reason. `td-jobs run NAME` asks the session
service for an immediate start. Both paths lock the same directory
before dispatch. One worker per active job inherits that locked handle,
drains the pipe and records completion. It stays in the service group
and can outlive a dispatcher crash even when the command closes stdin.
A running record without its lock means an interrupted run and is due
again. Repairing a broken job file also makes it due.

`td-jobs log NAME` prints the tail of combined stdout and stderr. Keep
just the latest run, up to 64 KiB, so a chatty job cannot fill the disk.
State and logs live under private `~/.local/state/td-jobs` and remain
after removing a job file.

The first failure, including an unreadable or malformed file, asks the
compositor for a named bar notice. Only a job name crosses the control
socket. A sleeping display or locked desktop defers the notice. Record
delivery through retries and restarts until success clears the failure
and any matching notice. The bar is transient. The list and log are the
durable account.

If the state directory is unsafe or a record is damaged, leave it
untouched and refuse the start. The dispatcher remembers a stalled
job's notice in memory while the record is unusable. It can recur
after restarting the service in that state. Restore private permissions
or move a damaged record aside to reset the schedule. Once the record
is usable again it takes over the notice until success.
