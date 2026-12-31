//! Immutable review data, not a device claim, validated source or consent.

use td_std::prelude::*;

/// Input admission ceiling, checked before parsing or allocating fields.
/// The largest current valid encoding is 1194 bytes.
pub const MAX_BYTES: usize = 2048;
const MAGIC: &[u8; 8] = b"TDPLAN05";
const CANDIDATES_MAGIC: &[u8; 8] = b"TDCAND02";
const ZONES_MAGIC: &[u8; 8] = b"TDZONE01";
pub const MAX_CANDIDATES: usize = 64;
/// The catalog reader's own ceiling, UTC included.
pub const MAX_ZONES: usize = 1024;
const NAME_BYTES: usize = 64;
const LABEL_BYTES: usize = 256;
const USERNAME_BYTES: usize = 32;
const HOSTNAME_BYTES: usize = 63;
const KEYBOARD_BYTES: usize = 64;
pub const TIMEZONE_BYTES: usize = 64;
const DESTINATION_BYTES: usize = 4 + 4 + 8 + 8 + 4 + 1 + 2 + NAME_BYTES + 3 * (1 + 2 + LABEL_BYTES);
const ENCODED_BYTES: usize = 8
    + 32
    + 32
    + 16
    + 1
    + DESTINATION_BYTES
    + 2
    + 4 * 2
    + USERNAME_BYTES
    + HOSTNAME_BYTES
    + KEYBOARD_BYTES
    + TIMEZONE_BYTES;
/// Keeps the widest catalog the widest reply.
const CONTENTS_BYTES: usize = 160;
pub const MAX_CANDIDATE_BYTES: usize =
    8 + 1 + MAX_CANDIDATES * (DESTINATION_BYTES + 1 + 2 + CONTENTS_BYTES);
pub const MAX_ZONE_BYTES: usize = 8 + 2 + MAX_ZONES * (2 + TIMEZONE_BYTES);

/// Unvalidated caller observations. Construction copies admitted values.
#[derive(Debug)]
pub struct DestinationObservation<'a> {
    pub name: &'a str,
    pub major: u32,
    pub minor: u32,
    pub sequence: u64,
    pub capacity: u64,
    pub sector: u32,
    pub removable: bool,
    pub model: Option<&'a str>,
    pub serial: Option<&'a str>,
    pub wwid: Option<&'a str>,
}

/// Observations captured by the authority, never proof of hardware identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Destination {
    name: String,
    major: u32,
    minor: u32,
    sequence: u64,
    capacity: u64,
    sector: u32,
    removable: bool,
    model: Option<String>,
    serial: Option<String>,
    wwid: Option<String>,
}

impl Destination {
    /// Wire admission only. The caller must establish whole-disk eligibility.
    pub fn new(observed: DestinationObservation<'_>) -> Result<Self, String> {
        let DestinationObservation {
            name,
            major,
            minor,
            sequence,
            capacity,
            sector,
            removable,
            model,
            serial,
            wwid,
        } = observed;
        if name.is_empty()
            || name.len() > NAME_BYTES
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err("invalid installation destination kernel name".into());
        }
        if major == 0
            || sequence == 0
            || capacity == 0
            || !matches!(sector, 512 | 4096)
            || !capacity.is_multiple_of(u64::from(sector))
        {
            return Err("invalid installation destination identity or geometry".into());
        }
        for label in [model, serial, wwid].into_iter().flatten() {
            if label.len() > LABEL_BYTES {
                return Err("installation destination label exceeds byte bound".into());
            }
        }
        Ok(Self {
            name: name.into(),
            major,
            minor,
            sequence,
            capacity,
            sector,
            removable,
            model: model.map(str::to_owned),
            serial: serial.map(str::to_owned),
            wwid: wwid.map(str::to_owned),
        })
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn number(&self) -> (u32, u32) {
        (self.major, self.minor)
    }
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    pub fn capacity(&self) -> u64 {
        self.capacity
    }
    pub fn sector(&self) -> u32 {
        self.sector
    }
    pub fn removable(&self) -> bool {
        self.removable
    }
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }
    pub fn serial(&self) -> Option<&str> {
        self.serial.as_deref()
    }
    pub fn wwid(&self) -> Option<&str> {
        self.wwid.as_deref()
    }
}

/// Words that `Contents::named` admitted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Named(String);

/// What a disk was seen to hold when it was listed: words for a person,
/// never identity, eligibility or authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Contents {
    /// Nothing known, and both ends of the disk are blank.
    Empty,
    /// Something, of no known kind.
    Unknown,
    /// The disk could not be read.
    Unread,
    /// Named in the service's own words, which may quote a cleaned label.
    Named(Named),
}

impl Contents {
    pub fn named(words: &str) -> Result<Self, String> {
        text(words, CONTENTS_BYTES)?;
        Ok(Self::Named(Named(words.into())))
    }

    pub fn words(&self) -> &str {
        match self {
            Self::Empty => "looks empty",
            Self::Unknown => "something td does not know",
            Self::Unread => "could not be read; it may hold data",
            Self::Named(Named(words)) => words,
        }
    }

    fn code(&self) -> u8 {
        match self {
            Self::Empty => 0,
            Self::Unknown => 1,
            Self::Unread => 2,
            Self::Named(_) => 3,
        }
    }

    fn read(code: u8, reader: &mut Reader<'_>) -> Result<Self, String> {
        match code {
            0 => Ok(Self::Empty),
            1 => Ok(Self::Unknown),
            2 => Ok(Self::Unread),
            3 => Self::named(reader.string(CONTENTS_BYTES)?),
            _ => Err("invalid candidates contents".into()),
        }
    }
}

/// One listed disk and what it was seen to hold.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub disk: Destination,
    pub contents: Contents,
}

/// Bounded advisory observations for the destination page. The root service
/// must independently establish eligibility, source identity and a held disk
/// claim before proposing or executing an installation. Decoding these bytes
/// grants no such authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidates {
    disks: Vec<Candidate>,
}

impl Candidates {
    pub fn new(disks: Vec<Candidate>) -> Result<Self, String> {
        if disks.len() > MAX_CANDIDATES {
            return Err("too many installation candidates".into());
        }
        for (index, disk) in disks.iter().enumerate() {
            if disks.iter().take(index).any(|other| {
                other.disk.name() == disk.disk.name()
                    || other.disk.number() == disk.disk.number()
                    || other.disk.sequence() == disk.disk.sequence()
            }) {
                return Err("duplicate installation candidate identity".into());
            }
        }
        Ok(Self { disks })
    }

    pub fn as_slice(&self) -> &[Candidate] {
        &self.disks
    }

    /// Canonical bounded bytes for a read-only service reply.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + 1 + self.disks.len() * DESTINATION_BYTES);
        out.extend_from_slice(CANDIDATES_MAGIC);
        out.push(self.disks.len() as u8);
        for candidate in &self.disks {
            let contents = &candidate.contents;
            put_destination_with(&mut out, &candidate.disk, &[contents.code()]);
            if let Contents::Named(Named(words)) = contents {
                put(&mut out, words);
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_CANDIDATE_BYTES {
            return Err("installation candidates exceed wire bound".into());
        }
        let mut reader = Reader(bytes, "candidates");
        if &reader.array::<8>()? != CANDIDATES_MAGIC {
            return Err("unsupported installation candidates version".into());
        }
        let [count] = reader.array::<1>()?;
        let count = usize::from(count);
        if count > MAX_CANDIDATES {
            return Err("too many installation candidates".into());
        }
        let mut disks = Vec::with_capacity(count);
        for _ in 0..count {
            let (disk, code) = read_destination_with(&mut reader, |reader| {
                reader.array::<1>().map(|[code]| code)
            })?;
            disks.push(Candidate {
                disk,
                contents: Contents::read(code, &mut reader)?,
            });
        }
        reader.finish()?;
        Self::new(disks)
    }
}

/// The time zone choices the service's catalog offers, as identifiers in
/// strictly ascending order. Each is a plan timezone token; whether it is
/// in the catalog is the service's check, on the catalog, not on these
/// bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Zones {
    ids: Vec<String>,
}

impl Zones {
    pub fn new(ids: Vec<String>) -> Result<Self, String> {
        if ids.is_empty() || ids.len() > MAX_ZONES {
            return Err("installation time zones outside their bound".into());
        }
        for id in &ids {
            token(id, TIMEZONE_BYTES)?;
        }
        if ids.windows(2).any(|pair| pair.first() >= pair.get(1)) {
            return Err("installation time zones are not strictly ascending".into());
        }
        Ok(Self { ids })
    }

    pub fn as_slice(&self) -> &[String] {
        &self.ids
    }

    /// Canonical bounded bytes for a read-only service reply.
    pub fn encode(&self) -> Vec<u8> {
        let length = self.ids.iter().map(|id| 2 + id.len()).sum::<usize>();
        let mut out = Vec::with_capacity(8 + 2 + length);
        out.extend_from_slice(ZONES_MAGIC);
        // Construction bounds the count to MAX_ZONES.
        out.extend_from_slice(&(self.ids.len() as u16).to_be_bytes());
        for id in &self.ids {
            put(&mut out, id);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_ZONE_BYTES {
            return Err("installation time zones exceed wire bound".into());
        }
        let mut reader = Reader(bytes, "time zones");
        if &reader.array::<8>()? != ZONES_MAGIC {
            return Err("unsupported installation time zones version".into());
        }
        let count = usize::from(u16::from_be_bytes(reader.array()?));
        if count == 0 || count > MAX_ZONES {
            return Err("installation time zones outside their bound".into());
        }
        let mut ids = Vec::with_capacity(count);
        for _ in 0..count {
            ids.push(reader.string(TIMEZONE_BYTES)?.to_string());
        }
        reader.finish()?;
        Self::new(ids)
    }
}

/// Bounded choices. Account policy and catalog membership are caller checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    username: String,
    hostname: String,
    keyboard: String,
    timezone: String,
}

impl Settings {
    pub fn new(
        username: &str,
        hostname: &str,
        keyboard: &str,
        timezone: &str,
    ) -> Result<Self, String> {
        for (value, limit) in [
            (username, USERNAME_BYTES),
            (hostname, HOSTNAME_BYTES),
            (keyboard, KEYBOARD_BYTES),
            (timezone, TIMEZONE_BYTES),
        ] {
            token(value, limit)?;
        }
        Ok(Self {
            username: username.into(),
            hostname: hostname.into(),
            keyboard: keyboard.into(),
            timezone: timezone.into(),
        })
    }
    pub fn username(&self) -> &str {
        &self.username
    }
    pub fn hostname(&self) -> &str {
        &self.hostname
    }
    pub fn keyboard(&self) -> &str {
        &self.keyboard
    }
    pub fn timezone(&self) -> &str {
        &self.timezone
    }
}

/// How the installed volume is stored: what the plan's basis allows
/// (`Basis::storage`), or unencrypted where the person chose it, which
/// any basis admits. Device-bound storage needs both probes; no request
/// can ask for it where they failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Storage {
    Unencrypted,
    /// LUKS2 released by this machine's TPM and boot chain
    /// (ENCRYPTION.md "Device-bound default"); not lost-laptop protection.
    DeviceBound,
}

impl Storage {
    pub const ALL: &[Self] = &[Self::Unencrypted, Self::DeviceBound];

    fn code(self) -> u8 {
        match self {
            Self::Unencrypted => 0,
            Self::DeviceBound => 1,
        }
    }

    // A repeated code would silently shadow a variant.
    #[deny(unreachable_patterns)]
    fn from_code(code: u8) -> Result<Self, String> {
        match code {
            0 => Ok(Self::Unencrypted),
            1 => Ok(Self::DeviceBound),
            _ => Err("invalid plan storage".into()),
        }
    }
}

/// What the service's own probes found when it started (ENCRYPTION.md
/// "Activation"): a usable TPM 2.0, and a keyboard console. Every plan of
/// that service records it, and only a basis with both admits
/// device-bound storage; no request carries it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Basis {
    tpm: bool,
    keyboard_console: bool,
}

impl Basis {
    pub const fn new(tpm: bool, keyboard_console: bool) -> Self {
        Self {
            tpm,
            keyboard_console,
        }
    }
    /// The TPM probe passed: PCRs 4 and 9 read, measured, from the SHA-256
    /// bank.
    pub fn tpm(self) -> bool {
        self.tpm
    }
    /// The keyboard-console probe passed: fbcon bound to the VT, and an
    /// input device advertising Enter and the top-row digits.
    pub fn keyboard_console(self) -> bool {
        self.keyboard_console
    }
    /// The storage a plan with this basis names unless the person chose
    /// unencrypted: device-bound exactly when both probes passed,
    /// unencrypted otherwise (ENCRYPTION.md "Activation"). Neither outcome
    /// refuses.
    pub fn storage(self) -> Storage {
        if self.tpm && self.keyboard_console {
            Storage::DeviceBound
        } else {
            Storage::Unencrypted
        }
    }

    fn code(self) -> u8 {
        u8::from(self.tpm) | (u8::from(self.keyboard_console) << 1)
    }

    fn from_code(code: u8) -> Result<Self, String> {
        if code & !0b11 != 0 {
            return Err("invalid plan storage basis".into());
        }
        Ok(Self::new(code & 1 != 0, code & 2 != 0))
    }
}

/// Whether execution may replace the disk layout or must retain it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Erase,
    Preserve,
}

impl Mode {
    fn code(self) -> u8 {
        match self {
            Self::Erase => 0,
            Self::Preserve => 1,
        }
    }

    fn from_code(code: u8) -> Result<Self, String> {
        match code {
            0 => Ok(Self::Erase),
            1 => Ok(Self::Preserve),
            _ => Err("invalid installation mode".into()),
        }
    }
}

/// One proposed installation, with the basis
/// the service's probes found and the storage it names. A fresh nonce
/// distinguishes otherwise equal proposals. Equality binds all fields;
/// cloning copies a proposal and never creates another authorization.
///
/// ```compile_fail,E0616
/// fn change(plan: &mut td_install_plan::installation_plan::Plan) {
///     plan.nonce = [0; 32];
/// }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    mode: Mode,
    nonce: [u8; 32],
    destination: Destination,
    deployment: [u8; 32],
    volume_uuid: [u8; 16],
    basis: Basis,
    storage: Storage,
    settings: Settings,
}

impl Plan {
    /// The authority generates the nonce and version-4 UUID and verifies the
    /// source and settings independently. No entropy or I/O occurs here.
    pub fn new(
        nonce: [u8; 32],
        destination: Destination,
        deployment: [u8; 32],
        volume_uuid: [u8; 16],
        basis: Basis,
        settings: Settings,
    ) -> Result<Self, String> {
        if nonce == [0; 32]
            || volume_uuid.get(6).map(|b| b >> 4) != Some(4)
            || volume_uuid.get(8).map(|b| b >> 6) != Some(2)
        {
            return Err("installation plan requires a nonce and version-4 volume UUID".into());
        }
        Ok(Self {
            mode: Mode::Erase,
            nonce,
            destination,
            deployment,
            volume_uuid,
            basis,
            storage: basis.storage(),
            settings,
        })
    }
    pub fn nonce(&self) -> &[u8; 32] {
        &self.nonce
    }
    /// The authority supplies the existing volume identity and saved settings.
    /// This changes review data only and grants no permission to write.
    pub fn preserving(mut self) -> Self {
        self.mode = Mode::Preserve;
        self
    }

    /// The person chose unencrypted storage, which any basis admits; the
    /// review discloses it as chosen (INSTALLER.md "Storage choice").
    pub fn unencrypted(mut self) -> Self {
        self.storage = Storage::Unencrypted;
        self
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }
    pub fn destination(&self) -> &Destination {
        &self.destination
    }
    pub fn deployment(&self) -> &[u8; 32] {
        &self.deployment
    }
    /// Compare with the canonical manifest ID printed by td-boot. This is
    /// data equality, not proof that the source was validated or retained.
    pub fn matches_deployment_id(&self, id: &str) -> bool {
        if id.len() != 64 {
            return false;
        }
        id.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .zip(self.deployment)
            .all(|([high, low], expected)| {
                let digit = |byte| match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    _ => None,
                };
                digit(*high)
                    .zip(digit(*low))
                    .is_some_and(|(high, low)| high * 16 + low == expected)
            })
    }
    pub fn volume_uuid(&self) -> &[u8; 16] {
        &self.volume_uuid
    }
    /// The storage the plan's basis names, or unencrypted as chosen.
    pub fn storage(&self) -> Storage {
        self.storage
    }
    pub fn basis(&self) -> Basis {
        self.basis
    }
    /// Reuse the exact disk and settings when reviewing a different storage choice.
    pub fn into_proposal(self) -> (Destination, Settings) {
        (self.destination, self.settings)
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Canonical bytes, independent of locale, host endianness or path lookup.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ENCODED_BYTES);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&self.deployment);
        out.extend_from_slice(&self.volume_uuid);
        out.push(self.mode.code());
        // The storage and basis bytes follow the destination's removable
        // flag.
        put_destination_with(
            &mut out,
            &self.destination,
            &[self.storage().code(), self.basis.code()],
        );
        put_settings(&mut out, &self.settings);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES {
            return Err("installation plan exceeds wire bound".into());
        }
        let mut r = Reader(bytes, "plan");
        if &r.array::<8>()? != MAGIC {
            return Err("unsupported installation plan version".into());
        }
        let nonce = r.array()?;
        let deployment = r.array()?;
        let uuid = r.array()?;
        let [mode] = r.array()?;
        let mode = Mode::from_code(mode)?;
        let (destination, (storage, basis)) = read_destination_with(&mut r, |r| {
            let [storage, basis] = r.array()?;
            let storage = Storage::from_code(storage)?;
            let basis = Basis::from_code(basis)?;
            // Unencrypted is admitted with any basis, as chosen; device-bound
            // only with the basis that names it.
            if storage == Storage::DeviceBound && basis.storage() != Storage::DeviceBound {
                return Err("plan storage does not follow its basis".into());
            }
            Ok((storage, basis))
        })?;
        let settings = read_settings(&mut r)?;
        r.finish()?;
        let mut plan = Self::new(nonce, destination, deployment, uuid, basis, settings)?;
        plan.mode = mode;
        plan.storage = storage;
        Ok(plan)
    }
}

pub(crate) fn put_settings(out: &mut Vec<u8>, settings: &Settings) {
    for value in [
        &settings.username,
        &settings.hostname,
        &settings.keyboard,
        &settings.timezone,
    ] {
        put(out, value);
    }
}

pub(crate) fn read_settings(reader: &mut Reader<'_>) -> Result<Settings, String> {
    let username = reader.string(USERNAME_BYTES)?;
    let hostname = reader.string(HOSTNAME_BYTES)?;
    let keyboard = reader.string(KEYBOARD_BYTES)?;
    let timezone = reader.string(TIMEZONE_BYTES)?;
    Settings::new(username, hostname, keyboard, timezone)
}

pub(crate) fn put_destination(out: &mut Vec<u8>, disk: &Destination) {
    put_destination_with(out, disk, &[]);
}

/// The destination with `after_removable` between its fixed fields and its
/// names, where the plan carries its storage and basis bytes.
fn put_destination_with(out: &mut Vec<u8>, disk: &Destination, after_removable: &[u8]) {
    out.extend_from_slice(&disk.major.to_be_bytes());
    out.extend_from_slice(&disk.minor.to_be_bytes());
    out.extend_from_slice(&disk.sequence.to_be_bytes());
    out.extend_from_slice(&disk.capacity.to_be_bytes());
    out.extend_from_slice(&disk.sector.to_be_bytes());
    out.push(u8::from(disk.removable));
    out.extend_from_slice(after_removable);
    put(out, &disk.name);
    for label in [&disk.model, &disk.serial, &disk.wwid] {
        out.push(u8::from(label.is_some()));
        if let Some(label) = label {
            put(out, label);
        }
    }
}

pub(crate) fn read_destination(reader: &mut Reader<'_>) -> Result<Destination, String> {
    read_destination_with(reader, |_| Ok(())).map(|(destination, ())| destination)
}

/// The destination and what `after_removable` reads between its fixed fields
/// and its names.
fn read_destination_with<'a, T>(
    reader: &mut Reader<'a>,
    after_removable: impl FnOnce(&mut Reader<'a>) -> Result<T, String>,
) -> Result<(Destination, T), String> {
    let major = u32::from_be_bytes(reader.array()?);
    let minor = u32::from_be_bytes(reader.array()?);
    let sequence = u64::from_be_bytes(reader.array()?);
    let capacity = u64::from_be_bytes(reader.array()?);
    let sector = u32::from_be_bytes(reader.array()?);
    let removable = reader.flag()?;
    let between = after_removable(reader)?;
    let name = reader.string(NAME_BYTES)?;
    let model = reader.optional()?;
    let serial = reader.optional()?;
    let wwid = reader.optional()?;
    let destination = Destination::new(DestinationObservation {
        name,
        major,
        minor,
        sequence,
        capacity,
        sector,
        removable,
        model,
        serial,
        wwid,
    })?;
    Ok((destination, between))
}

fn text(value: &str, limit: usize) -> Result<(), String> {
    if value.is_empty() || value.len() > limit || !value.bytes().all(|b| (32..=126).contains(&b)) {
        return Err(format!(
            "plan text requires 1..={limit} printable ASCII bytes"
        ));
    }
    Ok(())
}
fn token(value: &str, limit: usize) -> Result<(), String> {
    text(value, limit)?;
    if value.contains(' ') {
        return Err("plan choice cannot contain spaces".into());
    }
    Ok(())
}
fn put(out: &mut Vec<u8>, value: &str) {
    // Private constructors bound every string to 256 bytes.
    out.extend_from_slice(&(value.len() as u16).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
}
/// Positional reader over one bounded record; the label names it in errors.
pub(crate) struct Reader<'a>(&'a [u8], &'static str);
impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8], label: &'static str) -> Self {
        Self(bytes, label)
    }
    pub(crate) fn finish(self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(format!("trailing installation {} bytes", self.1))
        }
    }
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let (value, remaining) = self
            .0
            .split_at_checked(count)
            .ok_or_else(|| format!("truncated installation {}", self.1))?;
        self.0 = remaining;
        Ok(value)
    }
    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        self.take(N)?
            .try_into()
            .map_err(|_| format!("invalid fixed {} field", self.1))
    }
    fn flag(&mut self) -> Result<bool, String> {
        match self.array::<1>()? {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => Err(format!("invalid {} flag", self.1)),
        }
    }
    fn string(&mut self, limit: usize) -> Result<&'a str, String> {
        let count = usize::from(u16::from_be_bytes(self.array()?));
        if count > limit {
            return Err(format!("invalid {} string length", self.1));
        }
        core::str::from_utf8(self.take(count)?)
            .map_err(|_| format!("invalid {} text encoding", self.1))
    }
    fn optional(&mut self) -> Result<Option<&'a str>, String> {
        if self.flag()? {
            self.string(LABEL_BYTES).map(Some)
        } else {
            Ok(None)
        }
    }
}

/// The host supplies canonical paths and their parents. Keep their native
/// ordering even when a directory component is not valid UTF-8.
pub struct Identity<'a, P: ?Sized> {
    pub name: &'a str,
    pub number: &'a str,
    pub path: &'a P,
    pub partition: bool,
    pub parent_path: Option<&'a P>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InventoryError<'a> {
    Storage,
    Duplicate(&'a str),
    Parent(&'a str),
}

/// Devices arrive in name order. Sort indices by device number, then by
/// path for parent lookup. Use the parent indices only after success.
pub fn inventory<'a, T, P: Ord + ?Sized + 'a>(
    devices: &'a [T],
    view: impl Fn(&'a T) -> Identity<'a, P>,
    order: &mut [u16],
    parents: &mut [Option<u16>],
) -> Result<(), InventoryError<'a>> {
    use InventoryError::*;
    let order = order.get_mut(..devices.len()).ok_or(Storage)?;
    let parents = parents.get_mut(..devices.len()).ok_or(Storage)?;
    let at = |i: u16| devices.get(usize::from(i)).map(&view);
    let mut duplicate = None;
    let mut previous = None;
    for (i, (slot, device)) in order.iter_mut().zip(devices).enumerate() {
        *slot = u16::try_from(i).map_err(|_| Storage)?;
        let name = view(device).name;
        if previous.is_some_and(|prior| prior >= name) {
            duplicate.get_or_insert(*slot);
        }
        previous = Some(name);
    }
    // Ties are in observation order so the first duplicate is reported
    // consistently across all three keys.
    fn repeated<'a, K: Ord + ?Sized + 'a>(
        order: &mut [u16],
        key: impl Fn(u16) -> Option<&'a K>,
        duplicate: &mut Option<u16>,
    ) {
        order.sort_unstable_by_key(|&i| (key(i), i));
        for pair in order.windows(2) {
            if let [a, b] = pair {
                if key(*a) == key(*b) && duplicate.is_none_or(|d| *b < d) {
                    *duplicate = Some(*b);
                }
            }
        }
    }
    repeated(order, |i| at(i).map(|d| d.number), &mut duplicate);
    repeated(order, |i| at(i).map(|d| d.path), &mut duplicate);
    if let Some(i) = duplicate {
        return Err(Duplicate(at(i).ok_or(Storage)?.name));
    }
    for (dest, device) in parents.iter_mut().zip(devices) {
        let d = view(device);
        *dest = if d.partition {
            let path = d.parent_path.ok_or(Parent(d.name))?;
            let index = order
                .binary_search_by(|&i| at(i).map(|v| v.path).cmp(&Some(path)))
                .ok()
                .and_then(|n| order.get(n))
                .copied()
                .filter(|i| at(*i).is_some_and(|v| !v.partition))
                .ok_or(Parent(d.name))?;
            Some(index)
        } else {
            None
        };
    }
    Ok(())
}

/// Borrowed sysfs observations. Eligibility alone never authorizes a write.
#[derive(Clone, Copy)]
pub struct Block<'a> {
    pub name: &'a str,
    pub number: &'a str,
    pub parent: Option<&'a str>,
    pub sector: Option<u64>,
    pub bytes: u64,
    pub read_only: bool,
    pub holders: &'a [String],
    pub slaves: &'a [String],
}

fn supported_disk_name(name: &str) -> bool {
    if let Some(suffix) = name.strip_prefix("vd").or_else(|| name.strip_prefix("sd")) {
        return !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_lowercase());
    }
    let Some((controller, namespace)) = name.strip_prefix("nvme").and_then(|s| s.split_once('n'))
    else {
        return false;
    };
    [controller, namespace]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

impl<'a> Block<'a> {
    pub fn candidate(
        self,
        peers: impl Iterator<Item = Self>,
        fits: impl FnOnce(u64, u64) -> bool,
    ) -> bool {
        let Some(sector @ (512 | 4096)) = self.sector else {
            return false;
        };
        supported_disk_name(self.name)
            && !self.read_only
            && fits(sector, self.bytes)
            && self.holders.is_empty()
            && self.slaves.is_empty()
            && peers
                .filter(|peer| peer.name == self.name || peer.parent == Some(self.name))
                .all(|peer| peer.holders.is_empty() && peer.slaves.is_empty())
    }
    /// Links in the bounded inventory have already been sorted by name.
    fn reciprocates(self, other: Self, holder: bool) -> bool {
        let reverse = if holder { other.slaves } else { other.holders };
        self.name != other.name
            && reverse
                .binary_search_by(|s| s.as_str().cmp(self.name))
                .is_ok()
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum RelationshipError<'a, E> {
    Missing(&'a str, &'a str),
    Inconsistent(&'a str, &'a str),
    Observe(E),
}

/// The inventory and each link list are sorted by name. Require both
/// the observed target and the reverse edge before accepting a link.
pub fn relationships<'a, T, E>(
    devices: &'a [T],
    block: impl Fn(&'a T) -> Block<'a>,
    mut observes: impl FnMut(&T, &str, &str, &T) -> Result<bool, E>,
) -> Result<(), RelationshipError<'a, E>> {
    for device in devices {
        let source = block(device);
        for (links, holders, directory) in [
            (source.holders, true, "holders"),
            (source.slaves, false, "slaves"),
        ] {
            for link in links {
                let peer = devices
                    .binary_search_by(|d| block(d).name.cmp(link))
                    .ok()
                    .and_then(|i| devices.get(i))
                    .ok_or(RelationshipError::Missing(source.name, link))?;
                if !observes(device, directory, link, peer).map_err(RelationshipError::Observe)?
                    || !source.reciprocates(block(peer), holders)
                {
                    return Err(RelationshipError::Inconsistent(source.name, link));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
pub enum BackingError<'a> {
    Missing,
    Parent(&'a str),
    Unsupported(&'a str),
}
pub fn backing_disk<'a, I: Iterator<Item = Block<'a>>>(
    devices: impl Fn() -> I,
    number: &str,
) -> Result<&'a str, BackingError<'a>> {
    let device = devices()
        .find(|d| d.number == number)
        .ok_or(BackingError::Missing)?;
    let disk = match device.parent {
        Some(parent) => devices()
            .find(|d| d.name == parent)
            .ok_or(BackingError::Parent(device.name))?,
        None => device,
    };
    let optical = disk
        .name
        .strip_prefix("sr")
        .is_some_and(|unit| !unit.is_empty() && unit.bytes().all(|b| b.is_ascii_digit()));
    if !(supported_disk_name(disk.name) || optical) || !disk.slaves.is_empty() {
        return Err(BackingError::Unsupported(disk.name));
    }
    Ok(disk.name)
}

/// Where the two partitions go, in sectors.
#[derive(Debug, Eq, PartialEq)]
pub struct Layout {
    pub sector_size: u64,
    /// Partition alignment in SECTORS, computed and validated once. Carried
    /// rather than recomputed at the call site for the reason the layout
    /// constants live in `protocol.rs`: two expressions of one value can
    /// disagree.
    pub align_sectors: u64,
    pub disk_sectors: u64,
    pub esp_start: u64,
    pub esp_end: u64,
    pub volume_start: u64,
    pub volume_end: u64,
}

impl Layout {
    pub fn esp_offset(&self) -> Option<u64> {
        self.esp_start.checked_mul(self.sector_size)
    }

    pub fn esp_sectors(&self) -> Option<u64> {
        self.esp_end.checked_sub(self.esp_start)?.checked_add(1)
    }

    pub fn volume_bytes(&self) -> Option<u64> {
        self.volume_end
            .checked_sub(self.volume_start)?
            .checked_add(1)?
            .checked_mul(self.sector_size)
    }
}

/// Round `sectors` up to the next multiple of the alignment.
pub fn align_up(sectors: u64, align: u64) -> Option<u64> {
    if align == 0 {
        return None;
    }
    let remainder = sectors % align;
    if remainder == 0 {
        return Some(sectors);
    }
    sectors.checked_add(align - remainder)
}

/// Where the volume partition ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VolumeEnd {
    /// At the last usable LBA: an unencrypted volume, Btrfs over the whole
    /// partition.
    LastUsable,
    /// At the last usable LBA that leaves the partition whole 4 KiB
    /// encryption sectors: a device-bound volume, whose LUKS2 segment is
    /// the rest of the partition, which dm-crypt maps only in whole
    /// sectors (DESIGN.md "Device-bound formatting").
    EncryptionSectors,
}

impl VolumeEnd {
    pub fn of(storage: Storage) -> Self {
        match storage {
            Storage::Unencrypted => Self::LastUsable,
            Storage::DeviceBound => Self::EncryptionSectors,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum LayoutError {
    Invalid(&'static str),
    EspTooLarge(u64, u64),
    Sector(u64, u64),
    Start(u64, u64),
    VolumeTooSmall(u64, u64),
}

/// Inclusive GPT limits from the caller's disk geometry.
pub struct Bounds {
    pub sector_size: u64,
    pub disk_sectors: u64,
    pub first_usable: u64,
    pub last_usable: u64,
    pub align: u64,
    pub esp_bytes: u64,
    pub minimum_volume: u64,
    pub encryption_sector: u64,
}
impl Bounds {
    pub fn layout(self, end: VolumeEnd) -> Result<Layout, LayoutError> {
        let Self {
            sector_size,
            disk_sectors,
            first_usable,
            last_usable,
            align,
            esp_bytes,
            minimum_volume,
            encryption_sector,
        } = self;
        if sector_size == 0
            || last_usable >= disk_sectors
            || first_usable > last_usable
            || disk_sectors.checked_mul(sector_size).is_none()
            || esp_bytes < sector_size
            || !esp_bytes.is_multiple_of(sector_size)
        {
            return Err(LayoutError::Invalid("invalid disk bounds"));
        }
        let esp_start = align_up(first_usable, align)
            .ok_or(LayoutError::Invalid("aligning the ESP start overflowed"))?;
        let esp_sectors = esp_bytes / sector_size;
        let esp_end = esp_start
            .checked_add(esp_sectors)
            .and_then(|end| end.checked_sub(1))
            .ok_or(LayoutError::Invalid("the ESP does not fit in an LBA"))?;

        let volume_start = align_up(
            esp_end
                .checked_add(1)
                .ok_or(LayoutError::Invalid("the volume start overflowed"))?,
            align,
        )
        .ok_or(LayoutError::Invalid("aligning the volume start overflowed"))?;
        if volume_start > last_usable {
            return Err(LayoutError::EspTooLarge(esp_end, last_usable));
        }
        let mut volume_sectors = last_usable
            .checked_sub(volume_start)
            .and_then(|s| s.checked_add(1))
            .unwrap_or(0);
        if end == VolumeEnd::EncryptionSectors {
            // The start is already 1 MiB-aligned; only the end moves, and never
            // past the last usable LBA.
            let granule = encryption_sector / sector_size;
            if granule == 0 || !encryption_sector.is_multiple_of(sector_size) {
                return Err(LayoutError::Sector(sector_size, encryption_sector));
            }
            let start = volume_start.saturating_mul(sector_size);
            if !start.is_multiple_of(encryption_sector) {
                return Err(LayoutError::Start(start, encryption_sector));
            }
            volume_sectors -= volume_sectors % granule;
        }
        let volume_end = volume_start
            .checked_add(volume_sectors)
            .and_then(|end| end.checked_sub(1))
            .ok_or(LayoutError::Invalid("the destination holds no volume"))?;
        let volume_bytes = volume_sectors.saturating_mul(sector_size);
        if volume_sectors == 0 || volume_bytes < minimum_volume {
            return Err(LayoutError::VolumeTooSmall(volume_bytes, minimum_volume));
        }
        Ok(Layout {
            sector_size,
            align_sectors: align,
            disk_sectors,
            esp_start,
            esp_end,
            volume_start,
            volume_end,
        })
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    #[test]
    fn inventory_requires_unique_observations_and_a_whole_disk_parent() {
        let mut devices = [
            ("a", "3", "/disk/1", Some("/disk")),
            ("b", "2", "/disk", None),
            ("c", "1", "/other", None),
        ];
        let mut order = [0; 3];
        let mut parents = [None; 3];
        fn view<'a>(d: &'a (&str, &str, &str, Option<&str>)) -> Identity<'a, str> {
            Identity {
                name: d.0,
                number: d.1,
                path: d.2,
                partition: d.3.is_some(),
                parent_path: d.3,
            }
        }
        assert_eq!(
            inventory(&devices, view, &mut [], &mut parents),
            Err(InventoryError::Storage)
        );
        assert_eq!(inventory(&devices, view, &mut order, &mut parents), Ok(()));
        assert_eq!(parents, [Some(1), None, None]);
        devices[2].3 = Some("/disk/1");
        assert_eq!(
            inventory(&devices, view, &mut order, &mut parents),
            Err(InventoryError::Parent("c"))
        );
        devices[2].1 = "2";
        assert_eq!(
            inventory(&devices, view, &mut order, &mut parents),
            Err(InventoryError::Duplicate("c"))
        );
        devices[1].2 = "/disk/1";
        assert_eq!(
            inventory(&devices, view, &mut order, &mut parents),
            Err(InventoryError::Duplicate("b"))
        );
    }

    fn disk() -> Bounds {
        Bounds {
            sector_size: 512,
            disk_sectors: 10000,
            first_usable: 34,
            last_usable: 9900,
            align: 2048,
            esp_bytes: 1 << 20,
            minimum_volume: 1024,
            encryption_sector: 4096,
        }
    }
    #[test]
    fn volume_ends_stay_inside_the_usable_range() {
        assert!(Bounds {
            esp_bytes: (1 << 20) + 1,
            ..disk()
        }
        .layout(VolumeEnd::LastUsable)
        .is_err());
        let plain = disk().layout(VolumeEnd::LastUsable);
        let bound = disk().layout(VolumeEnd::EncryptionSectors);
        assert_eq!(
            plain.map(|p| (p.esp_start, p.esp_end, p.volume_start, p.volume_end)),
            Ok((2048, 4095, 4096, 9900))
        );
        assert_eq!(bound.map(|p| p.volume_end), Ok(9895));
        assert!(Bounds {
            sector_size: 0,
            ..disk()
        }
        .layout(VolumeEnd::LastUsable)
        .is_err());
        assert!(Bounds {
            encryption_sector: 0,
            ..disk()
        }
        .layout(VolumeEnd::EncryptionSectors)
        .is_err());
    }
}

#[cfg(test)]
mod topology_tests {
    use super::*;
    #[test]
    fn a_held_partition_excludes_the_disk_and_optical_is_source_only() {
        let disk = Block {
            name: "sda",
            number: "8:0",
            parent: None,
            sector: Some(512),
            bytes: 1 << 32,
            read_only: false,
            holders: &[],
            slaves: &[],
        };
        let holders = [String::from("dm-0")];
        let child = Block {
            name: "sda1",
            number: "8:1",
            parent: Some("sda"),
            sector: None,
            holders: &holders,
            ..disk
        };
        let sr = Block {
            name: "sr0",
            number: "11:0",
            ..disk
        };
        let devices = [disk, child, sr];
        let observed = |_: &Block<'_>, _: &str, _: &str, _: &Block<'_>| Ok::<_, ()>(true);
        assert_eq!(
            relationships(&devices, |d| *d, observed),
            Err(RelationshipError::Missing("sda1", "dm-0"))
        );
        let holder = Block {
            name: "dm-0",
            ..disk
        };
        assert_eq!(
            relationships(&[holder, child], |d| *d, observed),
            Err(RelationshipError::Inconsistent("sda1", "dm-0"))
        );
        let slaves = [String::from("sda1")];
        let pair = [
            Block {
                slaves: &slaves,
                ..holder
            },
            child,
        ];
        assert_eq!(relationships(&pair, |d| *d, observed), Ok(()));
        assert_eq!(
            relationships(&pair, |d| *d, |_, dir, _, _| Ok::<_, ()>(dir == "holders")),
            Err(RelationshipError::Inconsistent("dm-0", "sda1"))
        );
        assert_eq!(
            relationships(&pair, |d| *d, |_, _, _, _| Err(7)),
            Err(RelationshipError::Observe(7))
        );
        assert!(!disk.candidate(devices.into_iter(), |_, _| true));
        assert!(!sr.candidate(devices.into_iter(), |_, _| true));
        assert_eq!(backing_disk(|| devices.into_iter(), "11:0"), Ok("sr0"));
        assert_eq!(backing_disk(|| devices.into_iter(), "8:1"), Ok("sda"));
        assert_eq!(
            backing_disk(|| [child].into_iter(), "8:1"),
            Err(BackingError::Parent("sda1"))
        );
    }
}
