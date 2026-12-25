//! What the suite tests that td-tls does not have, by the flags it asks a shim
//! for it with. A flag that is neither here nor served in `shim` fails its test,
//! so one that a newer suite brings is noticed.

/// Each goes with the flag that names it, whatever else a test asks.
const TRANSPORTS: &[(&str, &str)] = &[("-dtls", "DTLS"), ("-quic", "QUIC")];

const FEATURES: &[(&str, &[&str])] = &[
    (
        "QUIC",
        &[
            "-expect-quic-transport-params",
            "-quic-early-data-context",
            "-quic-transport-params",
            "-quic-use-legacy-codepoint",
        ],
    ),
    (
        "resumption",
        &[
            "-expect-no-session",
            "-expect-no-session-id",
            "-expect-not-resumable-across-names",
            "-expect-resumable-across-names",
            "-expect-session-id",
            "-expect-sha256-client-cert",
            "-expect-ticket-age-skew",
            "-expect-ticket-renewal",
            "-expect-ticket-supports-early-data",
            "-renew-ticket",
            "-resume-count",
            "-resumption-across-names-enabled",
            "-resumption-delay",
            "-retain-only-sha256-client-cert",
            "-reverify-on-resume",
            "-session-id-context",
            "-skip-ticket",
            "-ticket-key",
            "-use-ticket-aead-callback",
            "-use-ticket-callback",
        ],
    ),
    (
        "early data",
        &[
            "-early-write-after-message",
            "-enable-early-data",
            "-expect-accept-early-data",
            "-expect-early-data-reason",
            "-expect-no-offer-early-data",
            "-expect-reject-early-data",
        ],
    ),
    (
        "keys shared beforehand",
        &[
            "-new-psk-credential",
            "-psk",
            "-psk-identity",
            "-psk-importer-context",
            "-psk-importer-identity",
            "-psk-importer-key",
            "-psk-importer-sha256",
            "-psk-importer-sha384",
        ],
    ),
    (
        "passwords as keys",
        &[
            "-new-spake2plusv1-credential",
            "-pake-client-id",
            "-pake-context",
            "-pake-password",
            "-pake-server-id",
            "-wrong-pake-role",
        ],
    ),
    (
        "raw public keys",
        &[
            "-accepted-peer-cert-types",
            "-available-client-cert-types",
            "-expect-certificate-types",
            "-expect-peer-certificate-type",
            "-expect-peer-rpk-sha256",
            "-new-rpk-credential",
        ],
    ),
    (
        "delegated credentials",
        &["-delegated-credential", "-new-delegated-credential"],
    ),
    (
        "a client that shows a certificate, a server key off P-256",
        &["-key-file"],
    ),
    (
        "a choice among a side's certificates",
        &[
            "-cert-properties",
            "-expect-selected-credential",
            "-must-match-issuer",
            "-new-x509-credential",
        ],
    ),
    (
        "word of the authorities a side trusts",
        &[
            "-available-trust-anchors",
            "-expect-client-ca-list",
            "-expect-no-peer-match-trust-anchor",
            "-expect-peer-available-trust-anchors",
            "-expect-peer-match-trust-anchor",
            "-requested-trust-anchors",
            "-use-client-ca-list",
        ],
    ),
    (
        "stapled OCSP and certificate timestamps",
        &[
            "-decline-ocsp-callback",
            "-enable-ocsp-stapling",
            "-enable-signed-cert-timestamps",
            "-expect-ocsp-response",
            "-expect-signed-cert-timestamps",
            "-fail-ocsp-callback",
            "-ocsp-response",
            "-set-ocsp-in-callback",
            "-signed-cert-timestamps",
            "-use-ocsp-callback",
        ],
    ),
    (
        "certificate compression",
        &[
            "-install-cert-compression-algs",
            "-install-one-cert-compression-alg",
        ],
    ),
    (
        "encrypted hellos",
        &[
            "-ech-config-list",
            "-ech-is-retry-config",
            "-ech-server-config",
            "-ech-server-key",
            "-enable-ech-grease",
            "-expect-ech-accept",
            "-expect-ech-name-override",
            "-expect-ech-retry-configs",
            "-expect-no-ech-name-override",
            "-expect-no-ech-retry-configs",
            "-fail-early-callback-ech-rewind",
            "-reject-unusable-ech-config",
        ],
    ),
    (
        "application protocols but h2 and http/1.1, and their settings",
        &[
            "-advertise-alpn",
            "-advertise-empty-npn",
            "-advertise-npn",
            "-allow-false-start-without-alpn",
            "-allow-unknown-alpn-protos",
            "-alps-use-new-codepoint",
            "-application-settings",
            "-decline-alpn",
            "-defer-alps",
            "-expect-advertised-alpn",
            "-expect-alpn",
            "-expect-next-proto",
            "-expect-no-next-proto",
            "-expect-peer-application-settings",
            "-false-start",
            "-reject-alpn",
            "-select-alpn",
            "-select-empty-alpn",
            "-select-empty-next-proto",
            "-select-next-proto",
        ],
    ),
    (
        "channel IDs",
        &[
            "-enable-channel-id",
            "-expect-channel-id",
            "-send-channel-id",
        ],
    ),
    (
        "keys and bindings for the caller",
        &[
            "-export-context",
            "-export-keying-material",
            "-export-label",
            "-export-traffic-secrets",
            "-tls-unique",
            "-use-export-context",
            "-use-exporter-between-reads",
        ],
    ),
    (
        "renegotiation",
        &[
            "-expect-no-secure-renegotiation",
            "-expect-secure-renegotiation",
            "-expect-total-renegotiations",
            "-forbid-renegotiation-after-handshake",
            "-renegotiate-explicit",
            "-renegotiate-freely",
            "-renegotiate-ignore",
            "-renegotiate-once",
        ],
    ),
    (
        "algorithms and versions the caller picks",
        &[
            "-cipher",
            "-cnsa-202407",
            "-cnsa1-202603",
            "-cnsa2-202603",
            "-curves",
            "-curves-flags",
            "-expect-cipher",
            "-expect-cipher-aes",
            "-expect-cipher-no-aes",
            "-expect-peer-verify-pref",
            "-expect-version",
            "-fallback-scsv",
            "-fips-202205",
            "-fips-202609",
            "-key-shares",
            "-max-version",
            "-no-key-shares",
            "-no-tls13",
            "-server-supported-groups-hint",
            "-signing-prefs",
            "-tls13-ciphers",
            "-tls13-ciphers-flags",
            "-verify-prefs",
            "-wpa-202304",
        ],
    ),
    (
        "extensions and forms td does not send",
        &[
            "-cbc-record-splitting",
            "-enable-grease",
            "-expect-server-sent-requested-padding",
            "-jdk11-workaround",
            "-permute-extensions",
            "-request-server-padding",
            "-server-supports-padding",
            "-srtp-profiles",
        ],
    ),
    (
        "BoringSSL's own interface",
        &[
            "-allow-hint-mismatch",
            "-expect-no-peer-cert",
            "-expect-no-server-name",
            "-expect-peer-cert-file",
            "-expect-verify-result",
            "-fail-cert-callback",
            "-fail-cert-callback-alert",
            "-fail-ddos-callback",
            "-fail-early-callback",
            "-handshake-never-done",
            "-handshake-twice",
            "-host-name",
            "-initial-timeout-duration-ms",
            "-install-ddos-callback",
            "-key-update",
            "-key-update-before-read",
            "-max-cert-list",
            "-max-send-fragment",
            "-mtu",
            "-no-legacy-server-connect",
            "-no-op-extra-handshake",
            "-no-server-name-ack",
            "-partial-write",
            "-peek-then-read",
            "-private-key-delay-ms",
            "-read-with-unfinished-write",
            "-repeat-shim-initial-write",
            "-send-alert",
            "-shim-initial-write",
        ],
    ),
];

/// A flag for one connection of several, or for one of two processes, and what
/// it is without that.
const PARTS: &[(&str, &str)] = &[
    ("-on-initial", "resumption"),
    ("-on-resume", "resumption"),
    ("-on-retry", "early data"),
    ("-on-shim", "half a handshake in another process"),
    ("-on-handshaker", "half a handshake in another process"),
];

pub fn transport(args: &[String]) -> Option<&'static str> {
    let asked = |(flag, _): &&(&str, _)| args.iter().any(|arg| arg == flag);
    TRANSPORTS.iter().find(asked).map(|(_, name)| *name)
}

/// The feature that this flag is for.
pub fn of(flag: &str) -> Option<&'static str> {
    let part = PARTS
        .iter()
        .find_map(|(prefix, feature)| Some((flag.strip_prefix(prefix)?, *feature)));
    let plain = part.map_or(flag, |(rest, _)| rest);
    FEATURES
        .iter()
        .find(|(_, flags)| flags.contains(&plain))
        .map(|(feature, _)| *feature)
        .or(part.map(|(_, feature)| feature))
}
