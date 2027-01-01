# Mail server on Azure

td-infra provisions one td mail server per context on Microsoft Azure: the
machine, its network and its data disk. What runs on the machine belongs to
the mail server's own contract. The [forge](DESIGN.md) is the other
deployment kind and runs on Google Cloud.

## Two kinds, two providers

A profile's `provider` fixes its deployment: `gcp` holds a `forge`,
`azure` holds a `mail`. No profile combines them otherwise, and there is
no interface a further provider would implement. The profile parser returns
one of the two kinds, and each command matches on it once.

Shared by both: strict JSON profiles, the context registry with its locks,
conflict checks and explicit `--context`, the browser handoff and loopback
callback with PKCE, private short-lived token files, the
[td-net](../net/INFRA.md) helper that alone opens a network connection,
and the rule that a write is read back and compared.

Owned by each provider: its settings, the resources and their order,
request bodies, readback, roles, sign-in endpoints and image transfer. The
Azure half is `src/providers/azure.rs` and the files under it.

## Boundary

A context owns one resource group, named `td-infra-NAMESPACE` and tagged
`td-infra: NAMESPACE`. Every write names a resource in that group. td-infra
builds each write URL from the context's subscription and namespace, never
from a reply, and td-net refuses a write whose group lacks the `td-infra-`
prefix. A group that exists without the matching tag and location is
refused, not adopted.

Two reads look outside the group and change nothing: which resource groups
an account can see, and the public endpoint of a sign-in. td-infra registers
no resource provider, since that changes the subscription, and does not ask
about one: the answer lists every region and can exceed any fixed reply
limit. Without the provider, creating the first resource of its kind fails
with `HTTP 409`. It never deletes a resource group, an image, an address or a data disk. It deletes
two things, both of them its own: an upload's temporary disk, and the
machine being replaced.

The network is not joined to any other. Another server in the same
subscription shares nothing with this one but the bill and the quota.

## Profile

[mail.example.json](mail.example.json) holds placeholders. Replace them
in a private copy outside the source tree. It contains no secret, but it
names the subscription and the operator's addresses. The size limit and the
refusal of unknown keys are those of the [forge profile](DESIGN.md#plan).

* `environment` is `production` or `rehearsal`. A rehearsal's `host` ends
  in `.invalid`. Give it a namespace of its own.
* `namespace` names the resource group, the machine and everything beside
  it.
* `azure` holds the `subscription` and `tenant` identifiers, the `client`
  identifier of the [app registration](#sign-in), which is not a secret,
  and the `location`, such as `eastus2`.
* `mail.machine` is a VM size and `mail.image` an image name starting with
  the namespace and a hyphen. Give every image a new name.
* `mail.disk_gib` is the data disk, 32 to 4095.
* `mail.host` is the name in the MX records.
* `mail.ssh_sources` lists one to eight IPv4 ranges that may reach port 22:
  the operator's, and the address of the machine that pulls backups.
* `mail.login_key` is the operator's Ed25519 public key.

Two contexts may not share a resource group in one subscription, or a
`host`. An all-zero identifier marks a placeholder.
Offline plans accept it; every command that contacts Azure refuses it.

## Resources

This is everything td-infra creates. All of it is in the context's group.

| Resource | Made by | Settings |
| --- | --- | --- |
| resource group | bootstrap | tag `td-infra` |
| data disk `NAMESPACE-data` | bootstrap | empty, Standard SSD, no network export |
| delete lock `keep` on that disk | bootstrap | `CanNotDelete` |
| role assignment | bootstrap | Contributor on this group, for the daily account |
| temporary disk `IMAGE-upload` | upload | receives the VHD, deleted once the image exists |
| image `IMAGE` | upload | Linux, generation 2, generalized |
| security group | provision | see below |
| virtual network and one subnet | provision | private, no default outbound access |
| public address | provision | Standard, static IPv4 |
| network interface | provision | joins the four above |
| machine `NAMESPACE` | provision | see below |

The security group admits TCP 25, 80 and 443 from anywhere and TCP 22 only
from `ssh_sources`; Azure's default rules drop other traffic from the
internet. Outgoing TCP 25 is denied, since the server sends through a smart
host. Other outgoing traffic uses the public address.

The machine boots the image from a Standard SSD system disk named
`IMAGE-os` and gets the data disk at LUN 0, uncached. Its host name is the
namespace and its login key the profile's, both read at first boot from
Azure's metadata ([cloud images](../td-svc/DESIGN.md)). The administrator
name Azure requires is ignored by td. Password login, the Azure agent and
extensions are off. The security type is Standard, because Trusted Launch
needs a signed boot chain that td does not have. Boot diagnostics keep the
serial console in storage Azure manages, so no storage account exists.
Every disk and the interface are attached with `Detach`: deleting the
machine deletes nothing else.

Deleting the machine is a power cut for the guest, since td has no
Hyper-V shutdown service. The mail store is built to survive one.

## Size and cost

`Standard_B2als_v2` has two shared processors and the 4 GiB the mail
server asks for. It is not a fast machine: it accumulates processor credit
while idle, which suits a personal mail server. A data disk of 128 GiB
holds the 100 GiB the contract asks for and costs the same, because
Standard SSD is charged by size class.

`plan mail budget FILE` estimates a 744-hour month offline from the rates
in a file like [mail-budget.example.json](mail-budget.example.json), and
says whether the total stays below the limit. Obtain current rates from
Azure's price list for the exact location, size and disk classes. Hourly
rates are in millionths of a US dollar, the others in cents. The estimate
sets no cap. An Azure budget only sends messages, and td-infra creates none.
A replaced image and system disk are charged until someone deletes them.

## Sign-in

td-infra signs in as a user, in the browser, by the authorization code flow
with PKCE S256. The password and second factor go to Microsoft's page only.
The page returns to a one-time listener on IPv4 loopback under
`http://localhost:PORT`; the [handoff](OPERATING.md#the-sign-in-handoff)
and its `--browser` option are those of the forge, except that the prompts
name Microsoft. td-infra requests access to Azure's management interface
only, and no refresh token.

Prepare once in the Azure portal, by hand:

1. Register an application for this directory alone, with the *Mobile and
   desktop applications* platform and the redirect address
   `http://localhost`. Add the delegated permission *Azure Service
   Management, user_impersonation*. Create no client secret. Its
   application identifier is the profile's `client`. An application of this
   kind has no rights of its own: it acts as whoever signs in.
2. Create a second user in the directory for daily operation, with its own
   second factor and no role anywhere. Note its object identifier.
3. Check that `Microsoft.Compute` and `Microsoft.Network` are registered in
   the subscription. A subscription that already runs a machine has both.

The **administrator** is the subscription's Owner. This account signs in
for `apply bootstrap` alone, and its token stays in the memory of that
process. The **daily account** is the second user. Bootstrap gives it the
Contributor role on the context's resource group and nothing else. That
role can change and delete what is in the group, but it can neither assign
roles nor remove the lock on the data disk.

`login` stores the daily account's token in `NAME/azure.token` under the
rules of [the Google token](LOGIN.md#log-in): private, replaced atomically,
refused 55 minutes after it was written, removed by `logout`. Before
storing it, td-infra lists the resource groups the account can see. The
list must hold this context's group and no other. An account that can see
another server's group, such as the administrator, is refused.

An agent runs these commands and a person signs in and approves, as for
the forge ([Run td-infra as an agent](OPERATING.md)).

## Flows

```text
td-infra context create NAME PROFILE
td-infra --context NAME plan bootstrap OBJECT_ID
td-infra --context NAME apply bootstrap OBJECT_ID
td-infra --context NAME login | logout
td-infra --context NAME plan mail
td-infra --context NAME apply mail upload ABS_IMAGE.vhd
td-infra --context NAME apply mail
td-infra --context NAME status mail
td-infra --context NAME status mail records DOMAIN
td-infra context set-image NAME IMAGE
td-infra --context NAME apply mail replace MACHINE_ID
```

`plan` changes nothing and contacts nobody. It writes a header and one JSON
line per resource with its phase, address and body. `$BYTES` stands for the
size of the VHD, known at upload. Only `apply` writes to Azure.

Each `apply` step reads the resource first. If it is absent, td-infra
creates it, waits for Azure to finish and reads it back. An existing
resource must already carry every planned setting; a different one stops
the command. Nothing is updated in place, since an Azure `PUT` would
silently replace what it finds. A repeated command therefore continues
after an interruption. Errors name the step and a fixed category, never
the provider's words; the group's activity log in the portal has those.

**Bootstrap** creates the group, the data disk, its lock and the daily
account's role. `OBJECT_ID` is the daily user's.

**Upload** takes the fixed VHD that `./build-server-image --mail PROFILE
--vhd` makes ([the image](../td-mta/SERVER.md#the-image) has the whole command),
under the name `IMAGE.vhd`. It checks the footer and size, creates the
temporary disk, has td-net write the file into it, makes the image from it
and deletes the temporary disk. td-net alone sees the signed address of the
transfer. All-zero stretches are skipped, as a new disk reads as zeros. A
failed transfer starts over with a new temporary disk. The transfer may take
40 minutes, so sign in at most 15 minutes before it. An existing image is
never replaced.

**Provision** (`apply mail`) creates the network, the address and the
machine. The machine counts as created once td has reported itself ready to
Azure. It refuses to run beside a machine made from another image and names
`replace` instead.

**Status** compares every resource with the profile and reports the public
address, the machine's identifier and image, and whether it runs. Read the
SSH host key from the serial log in the portal's boot diagnostics, where td
prints `TD-FIRSTBOOT-HOSTKEY`, and compare it at the first connection.

**Replace** puts a new image under the same address and data. td updates
itself from source, so this is for a machine that cannot. Upload the new
image after `context set-image`, read the old machine's identifier from
`status mail`, and pass it. td-infra checks that the new image exists and
has served no machine before, that the identifier matches, and that the
disks and the interface detach. Then it deletes that one machine, waits
until the data disk is free and creates the machine again. Mail servers
retry, so mail arriving in between is late, not lost. If the command stops
after the deletion, `apply mail` finishes it. The old image and system disk
stay. An image serves one machine once, since its system disk's name is
then taken: to go back, upload the older image under a new name.

The new machine has a new SSH host key, so compare it as at the first
connection, and put it in the place of the old one in the `known_hosts` of
the operator and of the machine that pulls the backups, whose daily run fails
until then. The backup key itself stays: it is on the data disk. After the
mail server's `restore` onto a new data disk both have to be done again.

The first boot formats the blank data disk. If the machine loses power in
that minute, the disk is neither blank nor a mail disk, and every later boot
refuses it: `ssh operator status` answers that the store does not, and
`/var/log/svc/mta-disk.log` says that the disk is refused. No mail can be on
it. The administrator then deletes the lock and the resource group in the
portal, and bootstrap begins again; the address is a new one, so the `A`
record changes with it.

The image must keep the mail store on the disk at LUN 0. An image that
keeps it on the system disk loses the store from service on replacement,
though not from the retained system disk. Verify this with a rehearsal
before the first real domain.

To remove a rehearsal, the administrator deletes the lock and then the
resource group in the portal.

## DNS

The zones stay outside td-infra. `status mail records DOMAIN` reads the
machine's address and prints the records to set, one JSON line each:

* an `A` record from `host` to the address. Set it before `accept-terms`,
  since the certificate is proved over port 80;
* an `MX` record from the domain to `host` with preference 10. Set it last:
  this is what moves the mail.

Replace the domain's other MX records. SPF and DKIM records come from the
smart host's provider, because its servers do the sending. Reverse DNS does
not matter for the same reason: other mail servers never see this address
send. The address survives replacing the machine, so records do not change
with it.

## Port 25

Azure blocks outgoing port 25 for most subscriptions and documents no
block on incoming port 25, which the security group alone decides. The
server never uses outgoing port 25, so no exception is needed. The first
message received from outside is the proof for the incoming side.

## Backup

The machine that pulls the daily backup is outside this subscription and
belongs to the operator; the mail server's own contract describes both
sides. td-infra provides what it needs to connect: its address in
`ssh_sources`, a stable name and address to pull from, and the host key
above. The operator sets the key with the `backup` role on the mail server
with `backup-key-set`. That machine also runs the mail server's `status` and
raises the alert.

td-infra makes no disk snapshots of a mail server. The lock keeps the data
disk from being deleted by mistake; it does not protect the data in it.
