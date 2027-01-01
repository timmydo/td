# Pulling a mail backup

`td-mail-backup` runs on the desktop that keeps the backup. It uses
the person's `mail-backup` SSH alias and a private directory reserved
for these copies. No address, key or job is built into the image.
[The operator's guide](../td-mta/OPERATING.md#pull-a-backup-every-day)
owns setup and [the server](../td-mta/SERVER.md#backup-and-restore)
owns the two commands this key may run.

`pull DIRECTORY [--key FILE]` saves a copy, readable or encrypted for the
public key in FILE. `verify` checks a copy of either kind, `key` makes a
key and `open` writes the backup in an encrypted copy to standard output.

## A pull

`pull` requires an existing private directory
so that a missing destination is visible. Serialize pulls in that
directory. Check the clock against existing copies, both destinations
and hard-link support before asking for a backup. The server records a
whole transfer even if the desktop cannot save it.

The stream goes to a private temporary file and must pass the stream
checker behind `td-db-server verify-backup` (td-db/DESIGN.md §17). SSH
must exit successfully.

- A readable copy is downloaded, synced and then read back with the
  checker.
- An encrypted copy is checked while it is encrypted, in one pass over
  memory. Only encrypted bytes reach the disk, in the temporary file too.
  Its last piece is written once the checker and SSH have agreed, so
  nothing that stopped earlier is a whole file. After the sync the file
  is read back. Its length and digest must be those that were counted as
  it was written.

Check the directory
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

With `--key` there is no way to a readable copy: a key file that is
missing, damaged, somebody else's or open to changes by others ends the
pull before it asks the server. Without `--key`, a directory that holds
an encrypted copy is refused, so that a forgotten option cannot put a
readable copy in the place of an encrypted one. Both kinds have the same
names, rotate together and are told apart by their first eight bytes.

## The key and its secret

`key FILE` makes one. It needs a terminal and a name that does not exist.
The secret is shown on the terminal's alternate screen, which then goes,
so that it is not left to scroll back to. It is asked for without echo
until it is given back. Only then is the public part written to FILE. td
writes the secret to no file, and no command takes it as an argument or
from the environment. `verify --secret` and `open` read the head of the
file first, and refuse one that is cut or of another format. Then they
name the key that it needs and ask for the secret at `/dev/tty`. With
`--secret-stdin` both read it from standard input, which
may not be a terminal. They stop there at the first character that no
secret has, and after 1,024 bytes.

A program in the same pipe can use `/dev/tty` too, as ssh does when it asks
for a passphrase or about a host key. It takes some of the keys, and can
turn the echo on. td looks at the terminal's mode after every read, which
takes at most a tenth of a second. If the mode is not its own, it sets it
again, drops what is still typed and gives up with the reason. A key
pressed in that tenth of a second can be seen. So the documented pipes do
not let ssh ask at the terminal: `BatchMode=yes` refuses every question,
and `SSH_ASKPASS_REQUIRE=force` has another program ask. td has no such
program, so there the operator key of a restore has no passphrase.
td-ssh's tests hold both ways to leaving the terminal alone.

The secret is 32 random bytes. As text it is 56 symbols of Crockford's
base 32 (`0123456789ABCDEFGHJKMNPQRSTVWXYZ`), the highest bits first: the
32 bytes, then the first 3 bytes of SHA-256 over `td-mail-backup text 1`
and the 32 bytes. It is shown in groups of four. A reader ignores the
case, white space and dashes, and takes O for 0 and I and L for 1.

The public key file is text of three lines: `td-mail-backup public key 1`,
the key's name as 16 lowercase hexadecimal digits, and the 1,216 bytes of
the public key in the same way. The name is checked against the key at
every pull, because a copy made for a damaged key could never be opened.

Every buffer of the program that holds the secret, a private key, a file
key or an unsent piece is cleared after use, best effort
(td-primitives/DESIGN.md, "What is claimed about side channels"). The
checker's own block and the kernel's pipe are not cleared, and nothing
keeps memory out of swap.

## The encrypted copy

All cryptography is td-primitives'. Integers are little endian, strings
are their ASCII bytes without a terminator, `‖` joins bytes, and
`HKDF(salt, secret, info)` is the first 32 bytes of HKDF-SHA256
(RFC 5869).

The keys follow from the 32 bytes `S` of the secret:

```text
xs   HKDF("td-mail-backup secret 1", S, "x25519")       X25519 secret
d    HKDF("td-mail-backup secret 1", S, "ml-kem-768 d")
z    HKDF("td-mail-backup secret 1", S, "ml-kem-768 z")
xp   X25519 public key of xs, 32 bytes
ek   ML-KEM-768.KeyGen(d, z), encapsulation key, 1,184 bytes
name the first 8 bytes of SHA-256("td-mail-backup public 1" ‖ xp ‖ ek)
```

A file is a header, one or more pieces, and a digest:

```text
   0     8  "TDSEALED"
   8     4  version, 1
  12     4  bytes of the backup in a full piece, 65,536
  16     8  name of the key
  24    32  e, an X25519 public key made for this file
  56  1088  c, an ML-KEM-768 ciphertext made for this file
1144        pieces: each the encrypted bytes, then a tag of 16 bytes
  -32    32 SHA-256 of everything before it
```

The writer draws an X25519 secret and the 32 bytes of ML-KEM.Encaps(ek)
afresh for each file. The file key is

```text
HKDF("td-mail-backup sealed 1", ss ‖ dh, header ‖ xp ‖ ek)
```

with `ss` the ML-KEM shared secret, `dh` the X25519 one, which may not be
all zero, and `header` the 1,144 bytes above. So both exchanges have to
fall before a copy can be read, and the key depends on everything that
was exchanged.

Each piece but the last holds 65,536 bytes of the backup, and the last 1
to 65,536. It is sealed with ChaCha20-Poly1305 (RFC 8439) under the file
key, without additional data. Its nonce is the piece's number from 0 in 8
bytes, then one byte that is 1 for the last piece and 0 for any other,
then three zeros. A file key is used for one file, so no nonce repeats.
Hence a piece that is changed, moved, repeated, left out or taken from
another file does not open, and neither does a last piece that stands
elsewhere or another piece at the end.

The reader takes the pieces' length from the file's, and nothing may
follow the digest. The digest has no key: it lets anybody find damage
and a cut, which the tags show only to the holder of the secret. Whoever
changes a file on purpose can make it right again. Then a tag fails.

A change to any of this is a new version, and the programs after it read
the old ones. `known.key` and the digests in the tests pin version 1.

## Opening

`open` checks the whole file first: the digest, every tag and the backup
in it. Then it reads the file again and writes each piece only after its
tag held. If the file changes in between, if the disk fails or the
program is stopped, the output is a beginning of the backup without its
last byte or more. A backup ends with a trailer that counts and chains
what came before, and the server's `restore` stores its whole input
before it looks at it and refuses one without a trailer. So a pipe from
`open` into `restore` cannot put half a mail store in place, whatever
the shell makes of the exit status of `open`.

## What it protects

Who has a copy but not the secret reads nothing in it but the name of the
key and the length of the backup: a disk that was discarded, stolen or
sent in for repair, and a copy of the copies kept elsewhere.

It does not protect

- from who can act on the desktop that pulls. Its SSH key can fetch a
  backup at any time, readable, and its memory holds one during a pull;
- what a mail program keeps of the mail on any machine;
- readable copies made before, or that `open` was told to write to a file;
- from a backup that somebody else made. Anyone who has the public key can
  write a file that opens, and no secret on the desktop could prevent it,
  as who acts there could use that too. Keep the public key file off the
  disks that hold the copies. An `open` proves that the file is whole and
  was made for this key, not by whom;
- from the loss of the secret. Nobody can open the copies then.
