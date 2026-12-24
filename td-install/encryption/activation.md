# Activation

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

`serve` takes no storage operand. Once its admission checks pass and
before its greeting, it runs two probes, each once, and records both
outcomes in every plan (INSTALLER.md "Storage choice"):

- the TPM probe: PCR_Read of PCRs 4 and 9 in the SHA-256 bank answers
  that bank, and neither value is zero. It records rather than refuses,
  and runs under a 3-second deadline, so that a slow TPM cannot outlast
  the installer's ten-second greeting wait: a read still unanswered then
  is abandoned and recorded as not passed, and that service makes no
  further TPM use, since its plans are unencrypted.
- the keyboard-console probe of the running live system, through sysfs:
  some `/sys/class/vtconsole/vtcon*` whose `name` reads exactly
  `(M) frame buffer device` and a newline and whose `bind` reads `1` and
  a newline (fbcon is bound to the VT; Linux 7.3.11's `vt.c` prints `(M)`
  for every driver `do_register_con_driver` registers, fbcon built in
  included, and `(S)` only for the boot console, such as `(S) dummy
  device`), and some
  `/sys/class/input/input*` whose `capabilities/key` bitmap sets
  `KEY_ENTER` (28) and `KEY_1` to `KEY_0` (2 to 11), the keys an entry
  needs. That bitmap is Linux 7.3.11's `input_print_bitmap` on a 64-bit
  kernel: one to twelve words (`KEY_MAX` is 767), each 1 to 16 lowercase
  hexadecimal digits without `0x` and, as `%lx` writes them, without a
  leading zero digit, separated by single spaces and ended by one
  newline; the most significant word comes first, leading zero words
  are omitted, a later zero word is written `0`, the last word holds
  bits 0 to 63, and an empty bitmap is `0` alone. The needed keys must
  all be set on one device. Each attribute is read up to 4096 bytes,
  one sysfs page; one that is missing, longer, unreadable or outside
  those grammars is malformed and counts as absent, never present, and
  a listing that fails, or that holds more than 64 `vtconsole` or 4096
  `input` entries, fails the probe. Power and sleep buttons, lid
  switches and the PC speaker advertise none of the needed keys, so
  they never pass it.

Every plan of that service names device-bound storage when both probes
passed and unencrypted storage otherwise, unless its proposal chose
unencrypted storage, which any basis admits; no request can choose
device-bound storage. Neither outcome refuses a start, a proposal or an
execution: a machine without a usable TPM, or without a keyboard
console, installs unencrypted under the disclosed plan, and one with
both installs device-bound unless the person chose otherwise on the
review. Execution does not probe again; the TPM's state may change
before execution, which seals under its own policy.

The keyboard-console probe is a proxy for the selector. The live medium
boots the kernel an installed selector runs, with the same built-in
command line, on the same hardware, and every driver is built in, so a
framebuffer console and a keyboard the live system has at the probe are
ones the selector will find. It sees only what is attached then. A
display or keyboard removed or changed between installation and a later
recovery (a USB keyboard unplugged, a display moved to a GPU with
neither UEFI GOP nor a td driver) leaves a recovery the keyboard console
cannot take; the serial console remains where the machine has one, and
the live medium with the recovery key opens the volume for data access.
The review discloses that limit. A keyboard attached only after the
probe is not seen, and the plan stays unencrypted. The keyboard half
reads advertised keys, not a keyboard a person types on: a HID device
that advertises a keyboard's keys without being one, such as a security
token's one-time-password interface, a wireless receiver with no
keyboard paired or a barcode scanner, passes it, and the disclosed
limit then applies. A Logitech receiver's keyboard comes up just after
its receiver does, and is not seen if that is after the probe.

Automatic login remains and is disclosed, and td-authd passes no
storage operand: there is none. What remains deferred is hardware the
probe refuses and so installs unencrypted: a display with neither a UEFI
GOP framebuffer simple-framebuffer can describe nor a td driver, and a
keyboard td's kernel has no driver for (Bluetooth and SPI keyboards, and
I2C-HID ones on a controller, or an interrupt's GPIO controller, it does
not drive); and a keymap other than US. The installed selector on an
unencrypted volume makes no TPM contact, and the live selector caps as
MEDIA.md says.
