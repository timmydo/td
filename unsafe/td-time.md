# `td-time` — UTC system and hardware clock writes

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The library forbids unsafe code. The Linux x86-64 binary denies it,
with one function-scoped allowance around one private syscall instruction
in `clock_sys.rs`. Its two wrappers admit only clock_settime(227) with
CLOCK_REALTIME(0), a live sixteen-byte pair of signed seconds/nanoseconds,
and ioctl(16) with RTC_SET_TIME(0x4024700a), a borrowed RTC File and a live
36-byte array of nine signed calendar fields in Linux rtc_time order.
Both wrappers validate the supported 2020 through 2099 range; unused
fields are zero. The assembly accounts for rcx/r11 and memory effects.
There is no caller-selected clock, request, pointer or raw descriptor,
no mapping, adoption, FFI or process-wide environment mutation. Safe std
owns device opens, lock files, processes, bounded network I/O and status.
The safe runtime validates `/dev/rtc0` against sysfs's device number and
reads the RTC back through sysfs after writing. A failure is reported
separately from a successful system-clock correction.

Only the binary's runtime calls the wrappers, after either physical
consent or the automatic synchronization policy. Confinement tests pin
the complete raw module, instruction/allowance counts, constants, argument
layouts and caller inventory. Host tests never issue clock_settime or a
real RTC write. The td-vmm oracle owns the mutable clocks. Any additional
syscall, request, clock ID, caller or allowance amends this section and
`td-time/DESIGN.md` in the same landing.
