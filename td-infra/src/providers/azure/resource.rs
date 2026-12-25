//! Every Azure resource, in dependency order, which is also the restart
//! order. All addresses come from the validated profile, never from a reply.
use super::{Profile, Result};
use crate::providers::Resource;
pub use crate::signin::syntax::AZURE_GROUP as GROUP;
use core::fmt;
use td_alloc::format_into;
use td_json::arena::Value;
use td_primitives::sha::{Digest, Sha256};

pub const API: &str = "https://management.azure.com";
const CONTRIBUTOR: &str = "b24988ac-6180-42a0-ab88-20f7382dd24c";
const SPACE: &str = "resource exceeds buffer";
/// Azure demands an administrator name; td ignores it.
const ADMIN: &str = "td-operator";

pub struct Storage {
    url: [u8; 1024],
    body: [u8; 4096],
}

impl Storage {
    pub const EMPTY: Self = Self {
        url: [0; 1024],
        body: [0; 4096],
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step<'a> {
    Group,
    Data,
    Lock,
    /// Contributor on the group for the account with this object identifier.
    Role(&'a str),
    /// The temporary disk for a VHD of this many bytes, not yet known in a
    /// plan.
    Upload(Option<u64>),
    Image,
    /// The machine's system disk, which Azure makes with the machine.
    System,
    Firewall,
    Network,
    Address,
    Interface,
    Machine,
}
use Step::*;

pub fn bootstrap(user: &str) -> [Step<'_>; 4] {
    [Group, Data, Lock, Role(user)]
}
pub const UPLOAD: &[Step<'static>] = &[Upload(None), Image];
pub const PROVISION: &[Step<'static>] = &[Firewall, Network, Address, Interface, Machine];

/// A role assignment's name: one identifier per group and account, so a
/// repeated bootstrap finds the assignment it made.
fn assignment<'b>(p: &Profile<'_>, user: &str, buf: &'b mut [u8]) -> Result<&'b str> {
    let mut hash = Sha256::new();
    for part in [p.subscription, "/", p.namespace, "/", user] {
        hash.update(part.as_bytes());
    }
    let digest = hash.finalize();
    let (head, _) = digest.split_first_chunk::<16>().ok_or(SPACE)?;
    // Version 8, variant 1: an identifier of the writer's own making.
    let bits = u128::from_be_bytes(*head) & !(0xf << 76) & !(3 << 62) | (8 << 76) | (2 << 62);
    format_into(
        buf,
        format_args!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            bits >> 96,
            bits >> 80 & 0xffff,
            bits >> 64 & 0xffff,
            bits >> 48 & 0xffff,
            bits & 0xffff_ffff_ffff
        ),
    )
    .map_err(|_| SPACE)
}

/// A resource's identifier within Azure: its address without the host.
struct Id<'a, 'p> {
    p: &'a Profile<'p>,
    kind: &'a str,
    name: &'a str,
    suffix: &'a str,
}

impl fmt::Display for Id<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "/subscriptions/{}/resourceGroups/{GROUP}{}/providers/{}/{}{}",
            self.p.subscription, self.p.namespace, self.kind, self.name, self.suffix
        )
    }
}

fn id<'a, 'p>(p: &'a Profile<'p>, step: Step<'_>) -> Id<'a, 'p> {
    let (kind, name, suffix) = match step {
        Upload(_) => ("Microsoft.Compute/disks", p.image, "-upload"),
        Image => ("Microsoft.Compute/images", p.image, ""),
        System => ("Microsoft.Compute/disks", p.image, "-os"),
        Firewall => ("Microsoft.Network/networkSecurityGroups", p.namespace, ""),
        Network => ("Microsoft.Network/virtualNetworks", p.namespace, ""),
        Address => ("Microsoft.Network/publicIPAddresses", p.namespace, ""),
        Interface => ("Microsoft.Network/networkInterfaces", p.namespace, ""),
        Machine => ("Microsoft.Compute/virtualMachines", p.namespace, ""),
        Group | Data | Lock | Role(_) => ("Microsoft.Compute/disks", p.namespace, "-data"),
    };
    Id {
        p,
        kind,
        name,
        suffix,
    }
}

/// A resource's identifier, as other resources refer to it.
pub fn identity<'b>(p: &Profile<'_>, step: Step<'_>, buf: &'b mut [u8]) -> Result<&'b str> {
    format_into(buf, format_args!("{}", id(p, step))).map_err(|_| SPACE)
}

/// Which resource groups the signing account can see.
pub fn groups_url<'b>(p: &Profile<'_>, buf: &'b mut [u8]) -> Result<&'b str> {
    let version = Group.version();
    format_into(
        buf,
        format_args!(
            "{API}/subscriptions/{}/resourcegroups?api-version={version}",
            p.subscription
        ),
    )
    .map_err(|_| SPACE)
}

/// Whether the subscription has a resource provider registered.
pub fn provider_url<'b>(p: &Profile<'_>, provider: &str, buf: &'b mut [u8]) -> Result<&'b str> {
    let version = Group.version();
    format_into(
        buf,
        format_args!(
            "{API}/subscriptions/{}/providers/{provider}?api-version={version}",
            p.subscription
        ),
    )
    .map_err(|_| SPACE)
}

/// Ends the write grant on a temporary disk.
pub fn revoke_url<'b>(p: &Profile<'_>, disk: Step<'_>, buf: &'b mut [u8]) -> Result<&'b str> {
    let version = disk.version();
    format_into(
        buf,
        format_args!("{API}{}/endGetAccess?api-version={version}", id(p, disk)),
    )
    .map_err(|_| SPACE)
}

/// The machine with what it is doing now.
pub fn running_url<'b>(p: &Profile<'_>, buf: &'b mut [u8]) -> Result<&'b str> {
    let version = Machine.version();
    format_into(
        buf,
        format_args!(
            "{API}{}?api-version={version}&$expand=instanceView",
            id(p, Machine)
        ),
    )
    .map_err(|_| SPACE)
}

/// What must stay behind when a machine is deleted, whatever its image.
/// Returns the length written.
pub fn attachments(p: &Profile<'_>, buf: &mut [u8]) -> Result<usize> {
    format_into(
        buf,
        format_args!(
            concat!(
                r#"{{"properties":{{"storageProfile":{{"osDisk":{{"deleteOption":"Detach"}},"#,
                r#""dataDisks":[{{"lun":0,"deleteOption":"Detach","managedDisk":{{"id":"{}"}}}}]}},"#,
                r#""networkProfile":{{"networkInterfaces":[{{"id":"{}","properties":{{"deleteOption":"Detach"}}}}]}}}}}}"#
            ),
            id(p, Data),
            id(p, Interface)
        ),
    )
    .map(str::len)
    .map_err(|_| SPACE)
}

impl Step<'_> {
    pub fn kind(self) -> &'static str {
        match self {
            Group => "resource-group",
            Data => "data-disk",
            Lock => "data-disk-lock",
            Role(_) => "daily-account-role",
            Upload(_) => "upload-disk",
            Image => "image",
            System => "system-disk",
            Firewall => "security-group",
            Network => "network",
            Address => "address",
            Interface => "interface",
            Machine => "machine",
        }
    }

    fn version(self) -> &'static str {
        match self {
            Group => "2021-04-01",
            Data | Upload(_) | System => "2026-03-02",
            Lock => "2016-09-01",
            Role(_) => "2022-04-01",
            Image | Machine => "2026-04-01",
            Firewall | Network | Address | Interface => "2026-03-01",
        }
    }

    pub fn resource<'b>(self, p: &Profile<'_>, buf: &'b mut Storage) -> Result<Resource<'b>> {
        let url = self.url(p, &mut buf.url)?;
        let body = self.body(p, &mut buf.body)?;
        Ok(Resource {
            kind: self.kind(),
            read: url,
            create: url,
            body,
        })
    }

    pub fn url<'b>(self, p: &Profile<'_>, buf: &'b mut [u8]) -> Result<&'b str> {
        let version = self.version();
        match self {
            Group => format_into(
                buf,
                format_args!(
                    "{API}/subscriptions/{}/resourcegroups/{GROUP}{}?api-version={version}",
                    p.subscription, p.namespace
                ),
            ),
            Lock => format_into(
                buf,
                format_args!(
                    "{API}{}/providers/Microsoft.Authorization/locks/keep?api-version={version}",
                    id(p, Data)
                ),
            ),
            Role(user) => {
                let mut name = [0; 36];
                let name = assignment(p, user, &mut name)?;
                format_into(
                    buf,
                    format_args!("{API}/subscriptions/{}/resourceGroups/{GROUP}{}/providers/Microsoft.Authorization/roleAssignments/{name}?api-version={version}",p.subscription, p.namespace),
                )
            }
            _ => format_into(
                buf,
                format_args!("{API}{}?api-version={version}", id(p, self)),
            ),
        }
        .map_err(|_| SPACE)
    }

    fn body<'b>(self, p: &Profile<'_>, buf: &'b mut [u8]) -> Result<&'b str> {
        let at = p.location;
        match self {
            Group => format_into(
                buf,
                format_args!(
                    r#"{{"location":"{at}","tags":{{"td-infra":"{}"}}}}"#,
                    p.namespace
                ),
            ),
            Data => format_into(
                buf,
                format_args!(
                    r#"{{"location":"{at}","sku":{{"name":"StandardSSD_LRS"}},"properties":{{"creationData":{{"createOption":"Empty"}},"diskSizeGB":{},"networkAccessPolicy":"DenyAll","publicNetworkAccess":"Disabled"}}}}"#,
                    p.disk_gib
                ),
            ),
            Lock => format_into(
                buf,
                format_args!(r#"{{"properties":{{"level":"CanNotDelete","notes":"holds the mail store"}}}}"#),
            ),
            Role(user) => format_into(
                buf,
                format_args!(
                    r#"{{"properties":{{"roleDefinitionId":"/subscriptions/{}/providers/Microsoft.Authorization/roleDefinitions/{CONTRIBUTOR}","principalId":"{user}","principalType":"User"}}}}"#,
                    p.subscription
                ),
            ),
            Upload(bytes) => {
                let mut digits = [0; 20];
                let bytes = match bytes {
                    Some(n) => format_into(&mut digits, format_args!("{n}")).map_err(|_| SPACE)?,
                    None => r#""$BYTES""#,
                };
                format_into(
                    buf,
                    format_args!(
                        r#"{{"location":"{at}","sku":{{"name":"Standard_LRS"}},"properties":{{"osType":"Linux","hyperVGeneration":"V2","creationData":{{"createOption":"Upload","uploadSizeBytes":{bytes}}}}}}}"#
                    ),
                )
            }
            // Azure names it from the machine's own body.
            System => return Err("a system disk is not created by itself"),
            Image => format_into(
                buf,
                format_args!(
                    r#"{{"location":"{at}","properties":{{"hyperVGeneration":"V2","storageProfile":{{"osDisk":{{"osType":"Linux","osState":"Generalized","managedDisk":{{"id":"{}"}}}}}}}}}}"#,
                    id(p, Upload(None))
                ),
            ),
            Firewall => format_into(
                buf,
                format_args!(
                    concat!(
                        r#"{{"location":"{at}","properties":{{"securityRules":["#,
                        r#"{{"name":"mail","properties":{{"priority":100,"direction":"Inbound","access":"Allow","protocol":"Tcp","sourceAddressPrefix":"*","sourcePortRange":"*","destinationAddressPrefix":"*","destinationPortRanges":["25","80","443"]}}}},"#,
                        r#"{{"name":"ssh","properties":{{"priority":110,"direction":"Inbound","access":"Allow","protocol":"Tcp","sourceAddressPrefixes":{ssh},"sourcePortRange":"*","destinationAddressPrefix":"*","destinationPortRange":"22"}}}},"#,
                        r#"{{"name":"no-direct-smtp","properties":{{"priority":100,"direction":"Outbound","access":"Deny","protocol":"Tcp","sourceAddressPrefix":"*","sourcePortRange":"*","destinationAddressPrefix":"*","destinationPortRange":"25"}}}}]}}}}"#
                    ),
                    at = at,
                    ssh = Json(p.ssh)
                ),
            ),
            Network => format_into(
                buf,
                format_args!(
                    r#"{{"location":"{at}","properties":{{"addressSpace":{{"addressPrefixes":["10.0.0.0/24"]}},"subnets":[{{"name":"mail","properties":{{"addressPrefix":"10.0.0.0/24","defaultOutboundAccess":false}}}}]}}}}"#
                ),
            ),
            Address => format_into(
                buf,
                format_args!(
                    r#"{{"location":"{at}","sku":{{"name":"Standard","tier":"Regional"}},"properties":{{"publicIPAllocationMethod":"Static","publicIPAddressVersion":"IPv4"}}}}"#
                ),
            ),
            Interface => format_into(
                buf,
                format_args!(
                    r#"{{"location":"{at}","properties":{{"networkSecurityGroup":{{"id":"{}"}},"ipConfigurations":[{{"name":"mail","properties":{{"subnet":{{"id":"{}/subnets/mail"}},"publicIPAddress":{{"id":"{}"}}}}}}]}}}}"#,
                    id(p, Firewall),
                    id(p, Network),
                    id(p, Address)
                ),
            ),
            Machine => format_into(
                buf,
                format_args!(
                    concat!(
                        r#"{{"location":"{at}","properties":{{"hardwareProfile":{{"vmSize":"{size}"}},"securityProfile":{{"securityType":"Standard"}},"#,
                        r#""storageProfile":{{"imageReference":{{"id":"{image}"}},"osDisk":{{"name":"{name}-os","createOption":"FromImage","caching":"ReadOnly","deleteOption":"Detach","managedDisk":{{"storageAccountType":"StandardSSD_LRS"}}}},"#,
                        r#""dataDisks":[{{"lun":0,"createOption":"Attach","caching":"None","deleteOption":"Detach","managedDisk":{{"id":"{data}"}}}}]}},"#,
                        r#""osProfile":{{"computerName":"{host}","adminUsername":"{admin}","allowExtensionOperations":false,"linuxConfiguration":{{"disablePasswordAuthentication":true,"provisionVMAgent":false,"ssh":{{"publicKeys":[{{"path":"/home/{admin}/.ssh/authorized_keys","keyData":"{key}"}}]}}}}}},"#,
                        r#""networkProfile":{{"networkInterfaces":[{{"id":"{nic}","properties":{{"primary":true,"deleteOption":"Detach"}}}}]}},"diagnosticsProfile":{{"bootDiagnostics":{{"enabled":true}}}}}}}}"#
                    ),
                    at = at,
                    size = p.machine,
                    image = id(p, Image),
                    name = p.image,
                    data = id(p, Data),
                    host = p.namespace,
                    admin = ADMIN,
                    key = p.login_key,
                    nic = id(p, Interface)
                ),
            ),
        }
        .map_err(|_| SPACE)
    }
}

/// A profile value written back as JSON.
struct Json<'a>(Value<'a>);

impl fmt::Display for Json<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.write_json(f)
    }
}
