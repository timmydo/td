# `td-netd` — the network bring-up daemon

One surface record of `UNSAFE.md`, which holds the rule and the
roster; read it first.

The `td-netd` network bring-up daemon is confined to one raw entry
point, `syscall6` in `td-netd/src/sys.rs`, carrying exactly twelve
syscalls. Its confinement tests (`src/confinement.rs`, through
`td-source-scan`) pin each x86_64 number, every call site whole, every
named value a call site passes, and the asm block register for
register:

- `ioctl(2)` (16). Through `sys::ioctl`, the interface-config requests
  SIOCGIFFLAGS, SIOCSIFFLAGS, SIOCSIFADDR, SIOCSIFNETMASK,
  SIOCGIFHWADDR, SIOCADDRT and SIOCDELRT on an AF_INET datagram socket
  (SIOCDELRT takes only the limited-broadcast host route, so DHCP's
  broadcasts leave by the interface acquiring, and SIOCADDRT adds that
  route, the default route and, for a router outside the leased subnet
  as GCE's /32 leases have, a host route to it on the leased interface);
  that wrapper takes its request from the caller, so the tests pin its
  eight call sites, the one SIOCDELRT site's route and the router route
  whole, and the two requests `set_addr` may forward. And TCGETS/TCSETS,
  fixed to descriptor 0 over the kernel's 36-byte `struct termios`
  (`unsafe/td-init.md`'s length), for `td-netd wifi join`'s passphrase
  prompt, which turns echo off and back on; ENOTTY leaves a piped
  standard input as it is.
- `socket(2)` (41) fixed to AF_NETLINK, SOCK_RAW|SOCK_CLOEXEC and
  NETLINK_GENERIC; `setsockopt(2)` (54) fixed to
  SOL_NETLINK/NETLINK_ADD_MEMBERSHIP with a four-byte group;
  `sendto(2)` (44) with no address, so to the kernel; `recvfrom(2)` (45)
  with MSG_DONTWAIT|MSG_TRUNC, refusing a datagram longer than its
  buffer and discarding one whose 12-byte `sockaddr_nl` is not the
  kernel's (port 0); and `close(2)` (3) of that socket on drop.
  `sys.rs`'s `GenlSocket` owns the descriptor and alone closes it; it
  derives nothing, so no copy can close it twice, and `fd()` lends the
  number only for `poll2`. nl80211 rides it:
  the watcher scans, connects, installs keys and authorizes the
  station, and EAPOL travels over nl80211's control port, so Wi-Fi
  needs no AF_PACKET socket either.
- `poll(2)` (7) over a fixed two-entry array: that socket and the
  owner's control listener.
- The one credential change, `sys::drop_credentials`, called once, from
  `privilege.rs`, before `up` or `watch` does anything else: `prctl(2)`
  (157) with PR_SET_KEEPCAPS, `setgroups(2)` (116) to the empty list,
  `setgid(2)` (106), `setuid(2)` (105), `capset(2)` (126) with version
  3's header and data words on the stack, and `prctl(2)` with
  PR_SET_NO_NEW_PRIVS, in that order. These calls change one thread, so
  `privilege.rs` refuses a process with a second one and the tests hold
  the crate to starting none, and to executing nothing. It reads
  `/proc/self/status` after, and refuses unless every uid and gid column
  is td-netd's, the supplementary groups are empty, the permitted and
  effective sets are exactly CAP_NET_ADMIN and CAP_NET_BIND_SERVICE, the
  inheritable and ambient sets are empty and no-new-privs is set. Below
  root there is nothing to change and none of this runs.

DHCP and DNS ride `std`'s `UdpSocket`/`TcpStream`: bringing the link up
and an explicit limited-broadcast host route make the DHCP broadcasts
egress the chosen interface, so DHCP needs no AF_PACKET socket. The
owner's control socket is `std`'s `UnixListener`. td-fido's
`fido_aes.rs`, compiled in by `#[path]` for the WPA2 group-key unwrap,
forbids `unsafe` in its own crate; the confinement tests hold the
compiled copy to no `unsafe` and admit that one `#[path]` alone.
