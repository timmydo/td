//! Checked startup reservations, not allocation or measured RSS guarantees.
use std::fmt;

// RESOURCES.md derives these pools from the per-slot reservations below.
pub(crate) const MAX_SMTP_SESSIONS: usize = 64;
pub(crate) const MAX_HTTPS_CONNECTIONS: usize = 64;
pub(crate) const MAX_EVENT_STREAMS: usize = 32;
/// Ordinary HTTPS connections and push streams have separate slots.
pub(crate) const MAX_HTTPS_SLOTS: usize = MAX_HTTPS_CONNECTIONS + MAX_EVENT_STREAMS;
/// A push stream holds TLS wire arrays, head, input and its frame, never a request arena.
pub const EVENT_STREAM_SLOT_BYTES: usize = 96 * KIB;

pub const KIB: usize = 1024;
pub const MIB: usize = 1024 * KIB;
/// The largest message this server takes, sends or keeps.
pub const MAX_MESSAGE_BYTES: usize = 50 * MIB;
/// Caller I/O step size, independent of the stored body layout.
pub const BODY_CHUNK_BYTES: usize = 64 * KIB;
/// QUEUE.md's fixed per-attempt ceiling, independent of inbound envelope size.
pub const OUTBOUND_RECIPIENT_BATCH: usize = 100;
/// Owned operation offsets/ordinal/type/kind, including Option layout.
pub const OPERATION_SLOT_BYTES: usize = 32;
pub const CHANGE_SLOT_BYTES: usize = 24;
/// Retained request IDs and their bounded duplicate lookup scratch.
pub(crate) const METHOD_OBJECT_BYTES: usize = 128;
/// Separate bounded row/result, key, cursor and retained change scratch.
pub const READ_VIEW_SCRATCH_BYTES: usize = 420 * KIB;
/// Planned provider session ceiling, not a measured worst-case bound.
pub const TLS_SESSION_BYTES: usize = 512 * KIB;
/// Planned provider construction/handshake ceiling; qualification remains required.
pub const TLS_HANDSHAKE_BYTES: usize = 4 * MIB;
/// Planned complete-generation ceiling, including construction temporaries.
pub const TLS_GENERATION_BYTES: usize = 8 * MIB;
/// Main-thread TLS work can decode control messages after Finished.
pub const TLS_ESTABLISHED_PROCESSING_BYTES: usize = 4 * MIB;
/// Aggregate retained account catalogs/Sessions and cold catalog copy overlap.
pub const ACCOUNT_METADATA_BYTES: usize = 20 * MIB;
/// Subreservation inside account metadata for persistent relay leases and copies.
pub const RELAY_ACCOUNT_METADATA_BYTES: usize = 128 * KIB;
/// Private per-account SMTP receipt buffers and retained fanout metadata copies.
pub const SMTP_FANOUT_METADATA_BYTES: usize = 2 * MIB;
/// Resident incoming DATA jobs; publication still uses one fixed worker.
pub const SMTP_DATA_JOBS: usize = 4;
/// Keep capacity for another socket peer independently of connection limits.
pub const SMTP_DATA_PER_PEER: usize = 2;
const _: () = assert!(SMTP_DATA_PER_PEER > 0 && SMTP_DATA_PER_PEER < SMTP_DATA_JOBS);
/// Remembered accepted-mail rate keys (DESIGN.md section 9).
pub const SMTP_RATE_PEERS: usize = 256;
/// Accepted messages per local account a peer may send at once ...
pub const SMTP_RATE_MESSAGE_BURST: u64 = 1_000;
/// ... then one more each interval: 1,200 an hour.
pub const SMTP_RATE_MESSAGE_MS: u64 = 3_000;
/// Byte charges round each accepted body up to whole blocks.
pub const SMTP_RATE_BLOCK: usize = 64 * KIB;
/// 2 GiB at once, then about 10 GiB a day.
pub const SMTP_RATE_BLOCK_BURST: u64 = 32_768;
pub const SMTP_RATE_BLOCK_MS: u64 = 527;
const _: () = assert!(
    SMTP_RATE_PEERS > 0
        && SMTP_RATE_MESSAGE_BURST > 0
        && SMTP_RATE_MESSAGE_MS > 0
        && SMTP_RATE_BLOCK > 0
        && SMTP_RATE_BLOCK_BURST > 0
        && SMTP_RATE_BLOCK_MS > 0
        && (SMTP_RATE_MESSAGE_BURST as u128) * (SMTP_RATE_MESSAGE_MS as u128) < u64::MAX as u128
        && (SMTP_RATE_BLOCK_BURST as u128) * (SMTP_RATE_BLOCK_MS as u128) < u64::MAX as u128
);
const _: () = assert!(
    crate::config::identities::MAX_ACCOUNTS * crate::format::row::MAX_RECEIPT_BYTES
        + 3 * (crate::format::row::MAX_RECEIPT_BYTES + 128 * KIB)
        + 256 * KIB
        <= SMTP_FANOUT_METADATA_BYTES
);
const _: () = assert!(
    2 * crate::identity_catalog::MAX_BYTES + 256 * KIB + RELAY_ACCOUNT_METADATA_BYTES
        <= ACCOUNT_METADATA_BYTES
);
const _: () = assert!(
    crate::identity_catalog::MAX_BYTES
        + crate::config::identities::MAX_ACCOUNTS
            * crate::config::endpoint::MAX_JMAP_ORIGINS
            * (crate::jmap_session::MAX_BYTES + 512)
        + 256 * KIB
        + RELAY_ACCOUNT_METADATA_BYTES
        <= ACCOUNT_METADATA_BYTES
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceError {
    OutOfRange {
        field: &'static str,
        min: usize,
        max: usize,
    },
    Inconsistent(&'static str),
    /// Defensive arithmetic guard; current validated profile bounds fit usize.
    Overflow(&'static str),
    MemoryBudget {
        required: usize,
        available: usize,
    },
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { field, min, max } => write!(f, "{field} must be in {min}..={max}"),
            Self::Inconsistent(rule) => write!(f, "inconsistent limits: {rule}"),
            Self::Overflow(component) => write!(f, "resource arithmetic overflow: {component}"),
            Self::MemoryBudget {
                required,
                available,
            } => write!(
                f,
                "memory reservation {required} exceeds budget {available}"
            ),
        }
    }
}

impl std::error::Error for ResourceError {}

macro_rules! limits {
    (configurable { $($field:ident: $default:expr, $min:expr, $max:expr;)+ } fixed { $($fixed:ident: $value:expr;)+ }) => {
        /// Untrusted configuration values. Use `plan` before allocating resources.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub struct Limits { $(pub $field: usize,)+ $(pub $fixed: usize,)+ }

        impl Default for Limits {
            fn default() -> Self { Self { $($field: $default,)+ $($fixed: $value,)+ } }
        }

        impl Limits {
            /// Configured and fixed ceilings, in declaration order.
            pub fn values(&self) -> impl Iterator<Item = (&'static str, usize)> {
                [$((stringify!($field), self.$field),)+ $((stringify!($fixed), self.$fixed),)+].into_iter()
            }
            pub(crate) const CONFIG_FIELDS: &'static [&'static str] = &[$(stringify!($field),)+];
            // Cold bounded string dispatch keeps declarations in one place.
            pub(crate) fn set_config(&mut self, index: usize, value: usize) -> bool {
                match Self::CONFIG_FIELDS.get(index).copied() {
                    $(Some(stringify!($field)) => { self.$field = value; true },)+
                    _ => false,
                }
            }
            fn validate_ranges(&self) -> Result<(), ResourceError> {
                $(if !($min..=$max).contains(&self.$field) {
                    return Err(ResourceError::OutOfRange { field: stringify!($field), min: $min, max: $max });
                })+
                $(if self.$fixed != $value {
                    return Err(ResourceError::OutOfRange { field: stringify!($fixed), min: $value, max: $value });
                })+
                Ok(())
            }
        }
    };
}

limits! {
    configurable {
        smtp_sessions: 32, 1, MAX_SMTP_SESSIONS;
        smtp_per_peer: 6, 1, 32;
        https_connections: 32, 1, MAX_HTTPS_CONNECTIONS;
        tls_handshakes: 2, 1, 8;
        event_streams: MAX_EVENT_STREAMS, 0, MAX_EVENT_STREAMS;
        body_jobs: 3, 1, 8;
        storage_views: 6, 1, 8;
        message_bytes: MAX_MESSAGE_BYTES, 1, MAX_MESSAGE_BYTES;
        header_bytes: 256 * KIB, 1, MIB;
        mime_depth: 32, 1, 64;
        mime_parts: 1024, 1, 4096;
        smtp_recipients: 100, 100, 1000;
        json_bytes: MIB, 1, 4 * MIB;
        json_methods: 16, 1, 64;
        json_depth: 32, 1, 64;
        json_tokens: 32768, 1, 131072;
        jmap_method_bytes: 2 * MIB, 64 * KIB, 32 * MIB;
        objects_per_method: 256, 1, 1024;
        query_page: 256, 1, 1024;
        index_cache_bytes: 4 * MIB, 1, 32 * MIB;
        upload_disk_bytes: 1024 * MIB, 1, 16 * 1024 * MIB;
        upload_expiry_seconds: 86400, 1, 604800;
        queue_disk_bytes: 4 * 1024 * MIB, 1, 64 * 1024 * MIB;
        queue_submissions: 10000, 1, 10000;
        sort_disk_bytes: 64 * MIB, 1, 256 * MIB;
        log_file_bytes: 8 * MIB, 1, 64 * MIB;
        retained_logs: 4, 1, 16;
        memory_budget_bytes: 704 * MIB, 1, usize::MAX;
    }
    fixed {
        outbound_deliveries: 1;
        transaction_bytes: MIB;
        transaction_operations: 4096;
    }
}

/// One separately accounted reservation. Sizes include each slot's overhead.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reservation {
    pub name: &'static str,
    pub count: usize,
    pub bytes_each: usize,
}

impl Reservation {
    pub fn bytes(self) -> Result<usize, ResourceError> {
        self.count
            .checked_mul(self.bytes_each)
            .ok_or(ResourceError::Overflow(self.name))
    }
}

/// Every entry is reserved at peak overlap; none is a mailbox-sized map.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourcePlan {
    limits: Limits,
    reservations: [Reservation; 28],
    total_bytes: usize,
    log_disk_bytes: usize,
}

impl ResourcePlan {
    pub fn limits(&self) -> &Limits {
        &self.limits
    }
    pub fn https_body_workers(&self) -> usize {
        self.limits
            .body_jobs
            .min(self.limits.storage_views / 2)
            .min(self.limits.https_connections)
            .min(3)
    }
    pub fn reservations(&self) -> &[Reservation] {
        &self.reservations
    }
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
    pub fn log_disk_bytes(&self) -> usize {
        self.log_disk_bytes
    }
}

fn sum(name: &'static str, values: &[usize]) -> Result<usize, ResourceError> {
    values.iter().try_fold(0usize, |total, n| {
        total.checked_add(*n).ok_or(ResourceError::Overflow(name))
    })
}

fn product(name: &'static str, count: usize, bytes: usize) -> Result<usize, ResourceError> {
    Reservation {
        name,
        count,
        bytes_each: bytes,
    }
    .bytes()
}

impl Limits {
    pub fn plan(self) -> Result<ResourcePlan, ResourceError> {
        self.validate_ranges()?;
        for (valid, rule) in [
            (
                std::mem::size_of::<Option<crate::ports::StagedOperation>>()
                    <= OPERATION_SLOT_BYTES,
                "operation index exceeds its staging slot",
            ),
            (
                self.smtp_per_peer <= self.smtp_sessions,
                "per-peer SMTP cap exceeds session pool",
            ),
            (
                self.header_bytes <= self.message_bytes,
                "headers exceed message limit",
            ),
            (
                self.json_depth <= self.json_tokens,
                "JSON depth exceeds token capacity",
            ),
            (
                self.mime_depth <= self.mime_parts,
                "MIME depth exceeds part capacity",
            ),
            (
                self.json_methods <= self.json_tokens,
                "method count exceeds token capacity",
            ),
        ] {
            if !valid {
                return Err(ResourceError::Inconsistent(rule));
            }
        }

        let sessions = sum(
            "TLS session count",
            &[
                self.smtp_sessions,
                self.https_connections,
                self.event_streams,
                self.outbound_deliveries,
            ],
        )?;
        if self.tls_handshakes > sessions {
            return Err(ResourceError::Inconsistent(
                "handshakes exceed transport slots",
            ));
        }
        let json_descriptors = product("JSON tokens", self.json_tokens, 16)?;
        let mime_descriptors = product("MIME parts and projections", self.mime_parts, 512)?;
        let recipient_bytes = product("SMTP recipients", self.smtp_recipients, 320)?;

        let outbound_recipients = product("outbound recipients", OUTBOUND_RECIPIENT_BATCH, 320)?;
        let outbound_replies = product(
            "outbound RCPT replies",
            OUTBOUND_RECIPIENT_BATCH,
            crate::format::row::MAX_SMTP_REPLY,
        )?;
        let response_ids = product(
            "method object scratch",
            self.objects_per_method.max(self.query_page),
            METHOD_OBJECT_BYTES,
        )?;

        let reservations = [
            Reservation {
                name: "smtp slots",
                count: self.smtp_sessions,
                bytes_each: sum(
                    "smtp slot",
                    // One KiB retains the author and policy domains through commit.
                    &[self.header_bytes, recipient_bytes, 64 * KIB, 16 * KIB, KIB],
                )?,
            },
            Reservation {
                name: "https slots",
                count: self.https_connections,
                bytes_each: sum(
                    "https slot",
                    &[self.json_bytes, json_descriptors, response_ids, 96 * KIB],
                )?,
            },
            Reservation {
                name: "event stream slots",
                count: self.event_streams,
                bytes_each: EVENT_STREAM_SLOT_BYTES,
            },
            Reservation {
                name: "JMAP method heap",
                count: self
                    .body_jobs
                    .min(self.storage_views / 2)
                    .min(self.https_connections)
                    .min(3),
                bytes_each: self.jmap_method_bytes,
            },
            Reservation {
                name: "body jobs",
                count: self.body_jobs,
                bytes_each: sum(
                    "body job",
                    &[self.header_bytes, mime_descriptors, 528 * KIB, 20 * MIB],
                )?,
            },
            Reservation {
                name: "read views",
                count: self.storage_views,
                bytes_each: sum("read view", &[READ_VIEW_SCRATCH_BYTES, 1408 * KIB])?,
            },
            Reservation {
                name: "index cache",
                count: 1,
                bytes_each: self.index_cache_bytes,
            },
            Reservation {
                name: "outbound slots",
                count: self.outbound_deliveries,
                bytes_each: sum(
                    "outbound slot",
                    &[outbound_recipients, outbound_replies, 128 * KIB],
                )?,
            },
            Reservation {
                name: "sort run and merge buffers",
                count: 1,
                bytes_each: MIB,
            },
            Reservation {
                name: "log queue and formatting",
                count: 1,
                bytes_each: 128 * KIB,
            },
            Reservation {
                name: "DNS/ACME/control scratch",
                count: 1,
                bytes_each: 512 * KIB,
            },
            Reservation {
                name: "direct SPF workers and scratch",
                count: crate::smtp_spf::WORKERS,
                bytes_each: crate::smtp_spf::STACK_BYTES + MIB,
            },
            Reservation {
                name: "direct DKIM and DMARC workers and scratch",
                count: crate::smtp_receiving::DKIM_WORKERS,
                bytes_each: crate::smtp_receiving::DKIM_STACK_BYTES + 3 * MIB,
            },
            Reservation {
                name: "slot queues and queue window",
                count: 1,
                bytes_each: 128 * KIB,
            },
            Reservation {
                name: "Unix connector stacks",
                count: td_fs::UNIX_CONNECTORS,
                bytes_each: td_fs::UNIX_CONNECT_STACK_BYTES,
            },
            Reservation {
                name: "worker stacks",
                count: 9 + self.tls_handshakes,
                bytes_each: 256 * KIB,
            },
            Reservation {
                name: "main stack allowance",
                count: 1,
                bytes_each: MIB,
            },
            Reservation {
                name: "TLS sessions",
                count: sessions,
                bytes_each: TLS_SESSION_BYTES,
            },
            Reservation {
                name: "TLS handshakes",
                count: self.tls_handshakes,
                bytes_each: TLS_HANDSHAKE_BYTES,
            },
            Reservation {
                name: "established TLS processing",
                count: 3,
                bytes_each: TLS_ESTABLISHED_PROCESSING_BYTES,
            },
            Reservation {
                name: "certificate generations",
                count: 2,
                bytes_each: TLS_GENERATION_BYTES,
            },
            Reservation {
                name: "SMTP fanout metadata",
                count: SMTP_DATA_JOBS,
                bytes_each: SMTP_FANOUT_METADATA_BYTES,
            },
            Reservation {
                name: "SMTP resident DATA",
                count: SMTP_DATA_JOBS,
                bytes_each: self.message_bytes,
            },
            Reservation {
                name: "SMTP prepared body",
                count: 1,
                bytes_each: sum("SMTP preparation", &[self.message_bytes, 256 * KIB])?,
            },
            Reservation {
                name: "upload ingress and retained body",
                count: 2,
                bytes_each: sum("upload preparation", &[self.message_bytes, 256 * KIB])?,
            },
            Reservation {
                name: "account metadata",
                count: 1,
                bytes_each: ACCOUNT_METADATA_BYTES,
            },
            Reservation {
                name: "cold reload overlap",
                count: 1,
                bytes_each: 2 * MIB,
            },
            Reservation {
                name: "process and allocator allowance",
                count: 1,
                bytes_each: 8 * MIB,
            },
        ];
        let total_bytes = reservations.iter().try_fold(0usize, |total, entry| {
            total
                .checked_add(entry.bytes()?)
                .ok_or(ResourceError::Overflow("total memory"))
        })?;
        if total_bytes > self.memory_budget_bytes {
            return Err(ResourceError::MemoryBudget {
                required: total_bytes,
                available: self.memory_budget_bytes,
            });
        }
        let log_count = sum("log generations", &[self.retained_logs, 1])?;
        let log_disk_bytes = product("log disk bytes", log_count, self.log_file_bytes)?;
        Ok(ResourcePlan {
            limits: self,
            reservations,
            total_bytes,
            log_disk_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ledger_pins_documented_budget() -> Result<(), ResourceError> {
        let plan = Limits::default().plan()?;
        assert_eq!(plan.total_bytes(), 681_901_312);
        const { assert!(crate::format::MAX_VALUE_BYTES + crate::format::MAX_KEY_BYTES + 48 <= 68 * KIB) };
        assert_eq!(
            READ_VIEW_SCRATCH_BYTES,
            68 * KIB
                + crate::format::MAX_VALUE_BYTES
                + crate::format::MAX_KEY_BYTES
                + 63 * KIB
                + 128 * KIB
                + CHANGE_SLOT_BYTES * crate::format::MAX_TRANSACTION_OPERATIONS
        );
        assert_eq!(plan.limits().memory_budget_bytes, 704 * MIB);
        assert!(plan.total_bytes() < plan.limits().memory_budget_bytes);
        assert_eq!(plan.log_disk_bytes(), 40 * MIB);
        Ok(())
    }

    #[test]
    fn default_pools_spend_headroom_but_keep_one_message_buffer() -> Result<(), ResourceError> {
        // RESOURCES.md sizes the pools from these per-slot entries plus a TLS session.
        let plan = Limits::default().plan()?;
        let slot = |name| {
            plan.reservations()
                .iter()
                .find(|r| r.name == name)
                .map(|r| r.bytes_each + TLS_SESSION_BYTES)
                .ok_or(ResourceError::Inconsistent("missing slot reservation"))
        };
        assert_eq!(slot("smtp slots")?, 901_376);
        assert_eq!(slot("https slots")?, 2_228_224);
        assert_eq!(slot("event stream slots")?, 622_592);
        let headroom = plan.limits().memory_budget_bytes - plan.total_bytes();
        assert!(headroom >= MAX_MESSAGE_BYTES);
        // The SMTP maximum fits the default budget; the HTTPS maximum needs more
        // unless its request arena shrinks.
        let smtp = Limits {
            smtp_sessions: MAX_SMTP_SESSIONS,
            ..Limits::default()
        }
        .plan()?;
        assert_eq!(smtp.total_bytes(), 710_745_344);
        let https = Limits {
            https_connections: MAX_HTTPS_CONNECTIONS,
            ..Limits::default()
        };
        assert_eq!(
            https.plan(),
            Err(ResourceError::MemoryBudget {
                required: 753_204_480,
                available: 704 * MIB,
            })
        );
        let shrunk = Limits {
            json_bytes: 256 * KIB,
            json_tokens: 4096,
            ..https
        }
        .plan()?;
        assert_eq!(shrunk.total_bytes(), 673_512_704);
        let streams = Limits {
            event_streams: MAX_EVENT_STREAMS,
            ..Limits::default()
        }
        .plan()?;
        assert_eq!(streams.total_bytes(), 681_901_312);
        Ok(())
    }

    #[test]
    fn tls_budget_keeps_concurrency_and_refuses_an_underfunded_plan() -> Result<(), ResourceError> {
        let defaults = Limits::default();
        assert_eq!(defaults.smtp_sessions, 32);
        assert_eq!(defaults.https_connections, 32);
        assert_eq!(defaults.tls_handshakes, 2);
        let required = defaults.plan()?.total_bytes();
        for available in [64 * MIB, required - 1] {
            assert_eq!(
                Limits {
                    memory_budget_bytes: available,
                    ..defaults
                }
                .plan(),
                Err(ResourceError::MemoryBudget {
                    required,
                    available,
                })
            );
        }
        assert!(Limits {
            memory_budget_bytes: required,
            ..defaults
        }
        .plan()
        .is_ok());
        assert_eq!(
            Limits {
                tls_handshakes: 3,
                memory_budget_bytes: required,
                ..defaults
            }
            .plan(),
            Err(ResourceError::MemoryBudget {
                required: required + 4 * MIB + 256 * KIB,
                available: required
            })
        );
        assert!(Limits {
            tls_handshakes: 3,
            index_cache_bytes: 512 * KIB,
            ..defaults
        }
        .plan()
        .is_ok());
        Ok(())
    }

    #[test]
    fn tls_slot_growth_does_not_multiply_serial_record_work() -> Result<(), ResourceError> {
        let defaults = Limits {
            index_cache_bytes: 512 * KIB,
            event_streams: 8,
            ..Limits::default()
        };
        let original = defaults.plan()?;
        for (limits, extra) in [
            (
                Limits {
                    smtp_sessions: defaults.smtp_sessions + 1,
                    ..defaults
                },
                377_088 + 512 * KIB,
            ),
            (
                Limits {
                    https_connections: defaults.https_connections + 1,
                    ..defaults
                },
                1_703_936 + 512 * KIB,
            ),
            (
                Limits {
                    event_streams: defaults.event_streams + 1,
                    ..defaults
                },
                EVENT_STREAM_SLOT_BYTES + 512 * KIB,
            ),
            (
                Limits {
                    tls_handshakes: 3,
                    ..defaults
                },
                4 * MIB + 256 * KIB,
            ),
        ] {
            let plan = limits.plan()?;
            assert_eq!(plan.total_bytes() - original.total_bytes(), extra);
            let record = plan
                .reservations()
                .iter()
                .find(|r| r.name == "established TLS processing")
                .ok_or(ResourceError::Inconsistent(
                    "missing TLS processing reservation",
                ))?;
            assert_eq!(record.count, 3);
            assert_eq!(record.bytes_each, 4 * MIB);
        }
        Ok(())
    }

    #[test]
    fn outbound_replies_have_capacity_independent_of_inbound_recipients(
    ) -> Result<(), ResourceError> {
        let plan = Limits::default().plan()?;
        let larger_inbound = Limits {
            smtp_recipients: 1000,
            index_cache_bytes: 2 * MIB,
            memory_budget_bytes: 704 * MIB,
            ..Limits::default()
        }
        .plan()?;
        for profile in [&plan, &larger_inbound] {
            let outbound = profile
                .reservations()
                .iter()
                .find(|r| r.name == "outbound slots")
                .ok_or(ResourceError::Inconsistent("missing outbound reservation"))?;
            assert_eq!(outbound.count, 1);
            assert_eq!(outbound.bytes_each, 572_672);
        }
        assert_eq!(
            larger_inbound.total_bytes() - plan.total_bytes(),
            Limits::default().smtp_sessions * 900 * 320 - 2 * MIB
        );
        Ok(())
    }

    #[test]
    fn operator_budget_can_fund_concurrency_without_relaxing_individual_bounds(
    ) -> Result<(), ResourceError> {
        let expanded = Limits {
            https_connections: 48,
            memory_budget_bytes: 768 * MIB,
            ..Limits::default()
        };
        let plan = expanded.plan()?;
        assert!(plan.total_bytes() > Limits::default().plan()?.total_bytes());
        assert!(plan.total_bytes() < expanded.memory_budget_bytes);
        assert!(matches!(
            Limits {
                memory_budget_bytes: plan.total_bytes() - 1,
                ..expanded
            }
            .plan(),
            Err(ResourceError::MemoryBudget { .. })
        ));
        assert!(matches!(
            Limits {
                https_connections: MAX_HTTPS_CONNECTIONS + 1,
                memory_budget_bytes: usize::MAX,
                ..expanded
            }
            .plan(),
            Err(ResourceError::OutOfRange {
                field: "https_connections",
                ..
            })
        ));
        assert_eq!(
            Limits {
                memory_budget_bytes: usize::MAX,
                ..Limits::default()
            }
            .plan()?
            .total_bytes(),
            Limits::default().plan()?.total_bytes()
        );
        Ok(())
    }

    #[test]
    fn larger_memory_budget_does_not_enable_parallel_relay_attempts() {
        let limits = Limits {
            outbound_deliveries: 2,
            memory_budget_bytes: 704 * MIB,
            ..Limits::default()
        };
        assert_eq!(
            limits.plan(),
            Err(ResourceError::OutOfRange {
                field: "outbound_deliveries",
                min: 1,
                max: 1,
            })
        );
    }

    #[test]
    fn bad_configuration_refuses_before_any_allocation() {
        let limits = Limits {
            smtp_sessions: 0,
            ..Limits::default()
        };
        assert!(matches!(
            limits.plan(),
            Err(ResourceError::OutOfRange {
                field: "smtp_sessions",
                ..
            })
        ));
        let limits = Limits {
            json_tokens: usize::MAX,
            ..Limits::default()
        };
        assert!(matches!(
            limits.plan(),
            Err(ResourceError::OutOfRange {
                field: "json_tokens",
                ..
            })
        ));
        let limits = Limits {
            smtp_sessions: 2,
            smtp_per_peer: 3,
            ..Limits::default()
        };
        assert!(matches!(limits.plan(), Err(ResourceError::Inconsistent(_))));
        // Push streams no longer borrow ordinary HTTPS slots.
        assert!(Limits {
            https_connections: 1,
            event_streams: 8,
            ..Limits::default()
        }
        .plan()
        .is_ok());
        assert!(matches!(
            Limits {
                event_streams: MAX_EVENT_STREAMS + 1,
                ..Limits::default()
            }
            .plan(),
            Err(ResourceError::OutOfRange {
                field: "event_streams",
                ..
            })
        ));
        let limits = Limits {
            memory_budget_bytes: MIB,
            ..Limits::default()
        };
        assert!(matches!(
            limits.plan(),
            Err(ResourceError::MemoryBudget { .. })
        ));
    }

    #[test]
    fn arithmetic_overflow_is_an_error() {
        assert_eq!(
            product("test", usize::MAX, 2),
            Err(ResourceError::Overflow("test"))
        );
        assert_eq!(
            sum("test", &[usize::MAX, 1]),
            Err(ResourceError::Overflow("test"))
        );
    }

    #[test]
    fn incompatible_capacities_are_rejected() {
        let defaults = Limits::default();
        let cases = [
            (
                Limits {
                    message_bytes: 1,
                    ..defaults
                },
                "headers exceed message limit",
            ),
            (
                Limits {
                    json_tokens: 1,
                    ..defaults
                },
                "JSON depth exceeds token capacity",
            ),
            (
                Limits {
                    json_depth: 1,
                    json_tokens: 1,
                    ..defaults
                },
                "method count exceeds token capacity",
            ),
            (
                Limits {
                    mime_parts: 1,
                    ..defaults
                },
                "MIME depth exceeds part capacity",
            ),
            (
                Limits {
                    smtp_sessions: 1,
                    smtp_per_peer: 1,
                    https_connections: 1,
                    event_streams: 0,
                    tls_handshakes: 4,
                    ..defaults
                },
                "handshakes exceed transport slots",
            ),
        ];
        for (limits, rule) in cases {
            assert_eq!(limits.plan(), Err(ResourceError::Inconsistent(rule)));
        }
    }

    #[test]
    fn resident_bodies_follow_message_size_but_disk_quotas_do_not() -> Result<(), ResourceError> {
        let original = Limits::default().plan()?;
        let disk_only = Limits {
            upload_disk_bytes: 256 * MIB,
            queue_submissions: 2000,
            ..Limits::default()
        }
        .plan()?;
        assert_eq!(original.total_bytes(), disk_only.total_bytes());
        let smaller = Limits {
            message_bytes: 16 * MIB,
            ..Limits::default()
        }
        .plan()?;
        assert_eq!(original.total_bytes() - smaller.total_bytes(), 7 * 34 * MIB);
        for (name, count, extra) in [
            ("SMTP resident DATA", SMTP_DATA_JOBS, 0),
            ("SMTP prepared body", 1, 256 * KIB),
            ("upload ingress and retained body", 2, 256 * KIB),
        ] {
            let row = smaller
                .reservations()
                .iter()
                .find(|row| row.name == name)
                .ok_or(ResourceError::Inconsistent(
                    "missing resident body reservation",
                ))?;
            assert_eq!(row.count, count);
            assert_eq!(row.bytes_each, 16 * MIB + extra);
        }
        assert!(matches!(
            Limits {
                memory_budget_bytes: 128 * MIB,
                ..Limits::default()
            }
            .plan(),
            Err(ResourceError::MemoryBudget { .. })
        ));
        Ok(())
    }

    #[test]
    fn larger_pool_requires_capacity_rebalancing() -> Result<(), ResourceError> {
        let limits = Limits {
            https_connections: Limits::default().https_connections + 2,
            memory_budget_bytes: Limits::default().plan()?.total_bytes(),
            ..Limits::default()
        };
        assert!(matches!(
            limits.plan(),
            Err(ResourceError::MemoryBudget { .. })
        ));
        let plan = Limits {
            memory_budget_bytes: 704 * MIB,
            ..limits
        }
        .plan()?;
        assert!(plan.total_bytes() > Limits::default().plan()?.total_bytes());
        let maximum_pool = Limits {
            https_connections: MAX_HTTPS_CONNECTIONS,
            ..Limits::default()
        };
        assert!(matches!(
            maximum_pool.plan(),
            Err(ResourceError::MemoryBudget { .. })
        ));
        assert!(Limits {
            json_bytes: 256 * KIB,
            json_tokens: 4096,
            ..maximum_pool
        }
        .plan()
        .is_ok());
        Ok(())
    }
}
