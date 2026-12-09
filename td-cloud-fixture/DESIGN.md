# Cloud metadata integration peer

The diskless KVM guest runs this binary as root after td-netd brings up
loopback and eth0. Its only link is a datagram pair with the test server.
The native server runner packs a fresh Ed25519 public key in the private
initramfs for each provider. The fixture recipe builds a static target
binary from the crate's source.

Both providers use 169.254.169.254 for instance metadata. Azure also
uses 168.63.129.16 for its wireserver. The guest configures these as
local addresses through the two fixed loopback aliases in
`unsafe/td-cloud-fixture.md`. The server routes off-subnet traffic to
this guest. The HTTP peer checks the local destination address, Host,
method, path, and provider headers before sending a reply. Each
connection carries one bounded request.

Azure's exchanges cover the hostname, first key, end of the key list,
goal state, and ready report. EC2's cover the IMDSv2 token, hostname,
public key listing and key. An immediate repeat of the preceding request
receives its original response. The completion record requires the full
sequence in order. The peer continues to answer repeats of the final request
until the server reaches steady health. The host then cuts the peer and checks
its console through EOF for a subsequent rejection. The host observes the server independently and checks
the resulting SSH authorization and host identity.
