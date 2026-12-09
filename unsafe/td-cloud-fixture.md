# td-cloud-fixture guest metadata addresses

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

A single function-scoped allowance in `td-cloud-fixture/src/address.rs`
calls Linux x86-64 `ioctl(SIOCSIFADDR)` (0x8916) on a borrowed UDP
socket. Its 40-byte, eight-byte-aligned ifreq contains one fixed alias
name, AF_INET, a zero port and the corresponding IPv4 octets. The only
callers set 169.254.169.254 on lo:imds and, for Azure, 168.63.129.16 on
lo:wire. All storage lives through the call. The integration-only binary
runs inside the private peer VM. Its source confinement test pins the
request, call sites and raw boundary.
