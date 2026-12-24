# Firmware authentication (optional)

One part of `td-install/ENCRYPTION.md`, which holds the scope, the
authentication and recovery policy and the index of parts; read it
first. A quoted section name in these parts names the part or section
that index lists.

UEFI Secure Boot under keys the machine generates is an optional
strengthening and does not gate item 9. It is offered only in the
TPM-primary shape.

- **Image.** Authenticode on `BOOTX64.EFI` alone would leave the
  external `INITRD`, which holds the selector and its PIN prompt,
  unauthenticated: the EFI stub loads and measures it but verifies
  nothing. Under Secure Boot the selector is instead one signed PE, the
  sealed selector image: a second build of td's kernel with the stock
  selector initramfs built in (`INITRAMFS_SOURCE`) and a built-in
  command line that firmware cannot change (`CMDLINE_OVERRIDE`) and
  that names `noinitrd`. `CMDLINE_OVERRIDE` alone is not enough: in
  Linux 7.3.11 `efi_load_initrd` (`efi-stub-helper.c` in
  `drivers/firmware/efi/libstub`) loads an initrd offered through the
  `LINUX_EFI_INITRD_MEDIA_GUID` LoadFile2 device path whatever the
  command line says, and the kernel unpacks an external initramfs over
  the built-in one, where it can replace `/init`. The x86 stub parses
  `CONFIG_CMDLINE` with `efi_parse_options` before it loads an initrd
  (`x86-stub.c`), and `noinitrd` there sets `efi_noinitrd`, which makes
  `efi_load_initrd` return before either the LoadFile2 or the
  `initrd=` path; the firmware's load options are never parsed. The
  recipe's configuration check pins all three, and the image carries
  the kernel and every line of selector code under firmware's check.
  The deployment's root image ships the unsigned sealed image as
  `/lib/td-boot/selector.efi`, beside the template. The recipe graph
  builds it, a second kernel compile; a third-party stub that reads
  embedded sections is excluded by D6, and relinking per installation
  would need a toolchain on the running system.
- **Configuration.** The per-installation values `prepare-selector`
  appends today (volume UUID, measurement policy) become
  the data file `EFI/BOOT/TDCONFIG`, written by the same
  `engine/src/cpio.rs` writer as a cpio archive. The selector reads it
  once, extends its SHA-256 into PCR 9 with TPM2_PCR_Extend before
  parsing it, and keeps that digest for prediction ("Selector update",
  "Prediction"); tpm-pin seals bind it through PCR 9. A replaced
  `TDCONFIG` changes PCR 9, so the PIN releases nothing, but a token or
  the recovery key still releases after the warning, and the attacker's
  `TDCONFIG` would then name another volume or drop the measurement
  policy. So the volume authenticates it: a `config` token holds one or two
  HMAC-SHA256 tags over `TDCONFIG`'s bytes under a key HKDF-SHA256
  derives from the volume key with the info `td/disk-protector/config/v1`,
  a zero byte and the volume UUID. After every release and the volume
  key's retrieval, before the selector selects or verifies anything,
  the selector requires `TDCONFIG`'s tag to be in the token, compared in
  constant time; otherwise it zeroes the key and halts, saying the
  ESP's configuration is not this volume's. A staged update's
  `TDCONFIG.NEW` must equal what this selector writes from its own
  authenticated values; when its bytes differ, the commit adds its tag
  to the token before the sector write and the next boot's plan drops
  the old one, so a crash between them leaves both pairs valid. While
  both tags are valid, a one-boot rollback to the old `TDCONFIG` is
  possible, only when the measurement policy changed,
  and only through a token or recovery-key boot, since PCR 9 refuses
  the PIN.
- **Enrollment** is `storage-operation`'s `secure-boot-enroll`, with
  the PIN in the PIN field, in two steps around one boot, because only a
  selector holding the volume key can write the first `config` tag:
  1. The running system requires the firmware in setup mode
     (`SetupMode` 1, no PK). Before kexec the selector checks the PCR 2
     event log against the TPM. The next kernel ignores the inherited
     EFI TPM log. Increment 8i must carry the result through the same
     private, in-memory boot path as the verified account handoff,
     separately from the admission record. Enrollment requires that
     trusted path from this boot and the selected deployment. It refuses
     a missing, stale or unverifiable result, or an option ROM driver
     (`EV_EFI_BOOT_SERVICES_DRIVER` or `EV_EFI_RUNTIME_SERVICES_DRIVER`),
     which a td-only db would stop from loading. It creates the db key,
     signs the root's `/lib/td-boot/selector.efi` with it and stages the
     signed image and `TDCONFIG.NEW` as a staged selector update.
     The next PIN boot
     authenticates them as any staged update (the image by its
     Authenticode SHA-256 against the root's unsigned image,
     `TDCONFIG.NEW` against this selector's own values), predicts PCR 4
     from the image and PCR 9 without the stub's initrd event and with
     the configuration extension, writes the first `config` tag, and
     commits; the selector-update sector write renames `INITRD`'s entry
     to `TDCONFIG`. Secure Boot is still off, so the signed image boots
     as an unsigned one would and the PIN releases.
  2. The running system then mounts efivarfs with td-init's `mount` for
     the operation alone and, accepting whatever KEK and db the
     firmware kept through its PK clear, replaces both whole with
     non-append writes: db (signed by KEK), then KEK (signed by PK),
     then PK (self-signed), whose creation ends setup mode. dbx is left
     as the firmware has it. It reads back db, KEK and PK as exactly
     td's lists and `SetupMode` 0. The next boot, with Secure Boot on,
     moves PCR 7, shows the warning, and needs a token or the recovery
     key and a reseal, which binds PCR 7; the consent screen says so.
  td enrolls no Microsoft or vendor certificate, so firmware dbx
  updates signed by them no longer apply.
- **Keys.** PK and KEK are RSA-2048 keys created in the TPM, used to
  sign their enrollment payloads, flushed, and never stored: they are
  discarded after enrollment. The db key is an RSA-2048 signing key
  under the storage primary (fixedTPM, fixedParent, sensitiveDataOrigin,
  sign, adminWithPolicy; userWithAuth and noDA clear) whose policy is
  PolicyOR of PolicyAuthValue then PolicyCommandCode(Sign) and
  PolicyAuthValue then PolicyCommandCode(ObjectChangeAuth), its
  authValue derived from the TPM PIN under its own salt; a PIN change
  rebinds it. Its blob lives in the `secure-boot` token, so the selector
  can rebind it before the cap, and its certificate in
  `/var/lib/td/secure-boot`, root-only on the volume. td writes the
  self-signed X.509 v3 certificates, the EFI signature lists and
  authenticated variable payloads in DER itself, the TPM signing each
  SHA-256 digest (TPM2_Sign, RSASSA); no key is downloaded, published
  or held anywhere else (principle 5).
- **PCR 7.** A tpm-pin seal names PCR 7 exactly when the event log,
  replayed to the PCR 7 value read, records `SecureBoot` enabled; no
  header field decides it. Turning Secure Boot off moves PCR 7, which
  fails the chain check with the warning.
- **Updates.** A staged selector update signs the new image with the db
  key, the PIN in the PIN field authorizing TPM2_Sign, and stages it
  with `TDCONFIG.NEW`. The commit authenticates the image by its
  Authenticode SHA-256 against `current`'s `/lib/td-boot/selector.efi`
  and `TDCONFIG.NEW` against this selector's own authenticated values,
  as "Selector update" does the unsigned pair. Authenticode's
  hash leaves out the certificate table, so the pre-seal predicts PCR 4
  from the image as for an unsigned one, PCR 9 by replacing the
  configuration extension's digest, and keeps PCR 7, whose authority
  event names the same db certificate.
- **Kernel.** `EFIVAR_FS` is built in and mounted by nothing but
  enrollment; lockdown stays off (no lockdown LSM: the LSM framework is
  built for securityfs alone, "Prediction") and `KEXEC_SIG` stays
  off, since td-boot verifies deployments itself.

**Threat and limits.** With Secure Boot and a firmware setup password,
firmware runs only the td-signed image, which holds every line of the
selector and loads no initramfs from outside it, and `TDCONFIG` is
authenticated by the volume before it selects anything, so a PIN prompt
on that machine is td's. Without the password, anyone holding the
machine can turn Secure Boot off; PCR 7 then refuses release and the
genuine selector warns, but a look-alike prompt can again record the
PIN, as without Secure Boot. A cleared TPM loses the db key: the signed
image keeps booting, but no new one can be signed until Secure Boot is
reset in setup and enrolled again.
