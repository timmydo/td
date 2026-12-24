# Milestone names

Source comments and the mail, MIME and crypto documents cite td-mta's work
by milestone names such as `M07c2`: the number names the subject below and
the letters a part of it. The names carry no order, status or plan. The
documents DESIGN.md lists own each contract, and CONFORMANCE.md the current
evidence and its limits.

| Name | Subject | Owning document |
| --- | --- | --- |
| M01 | Service skeleton, limits and conformance inventory | CONFORMANCE.md |
| M02 | Store, queue and protocol contracts | POLICY.md, WIRE.md, FORMAT.md, QUEUE.md |
| M03 | Local crypto boundary, backend and gate | td-crypto/DESIGN.md, td-crypto/PORTABLE.md |
| M04 | Bounded primitives, configuration and event records | CONFIG.md, SCHEMA.md, OBSERVABILITY.md |
| M05 | PostgreSQL storage | POSTGRES.md |
| M06 | Streaming message and MIME representation | API.md, td-mime/UNICODE.md |
| M07 | TLS and mail transport adapters | td-crypto/TLS.md |
| M08 | Store policy and maintenance | POSTGRES.md, STORAGE.md |
| M09 | Bounded DNS and outbound HTTPS | DESIGN.md |
| M10 | SMTP core with durable local delivery | DESIGN.md |
| M11 | Direct receiving and admission limits | DESIGN.md, ADMISSION.md |
| M12 | Gateway receiving policy | DESIGN.md |
| M13 | HTTPS, authentication and JMAP Core | DESIGN.md, ADMISSION.md |
| M14 | JMAP mail reads, changes and queries | POLICY.md |
| M15 | JMAP mail writes and message creation | POLICY.md |
| M16 | Durable JMAP submission | QUEUE.md |
| M17 | Smart-host SMTP client and queue worker | QUEUE.md, POSTGRES.md |
| M18 | ACME issuance and renewal, MTA-STS | ACME.md |
| M19 | Administration, logs, health and reload | DEPLOYMENT.md, OBSERVABILITY.md |
| M20 | PostgreSQL operations | POSTGRES.md, DEPLOYMENT.md |
| M21 | Stalwart export, import and cutover | MIGRATION.md |
| M22 | td-mail end-to-end acceptance | CONFORMANCE.md |
| M23 | Memory, allocation, fairness and disk pressure | RESOURCES.md |
| M24 | Crash matrix and protocol robustness | CONFORMANCE.md |
| M25 | Portable artifact and operator documentation | td-crypto/PORTABLE.md, DEPLOYMENT.md |
| F01 | SPF | DESIGN.md |
| F02 | DKIM and DMARC verification | DESIGN.md |
| F03 | Catch-all addresses, not built | CONFIG.md |
| F04 | Cryptography owned by td | td-crypto/DESIGN.md |
