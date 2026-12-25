//! X.509 certificates as TLS needs them: strict DER, path validation to a
//! trust anchor, and server name checks. td-tls/DESIGN.md, "Certificates", is
//! normative. Everything here reads public bytes the caller lends and
//! allocates nothing itself; the clock is an argument.
//!
//! The modules name each other through `super`, as td-tls-provider's tests
//! mount this file as a module of their own.

mod certificate;
mod constraints;
mod der;
mod error;
mod key;
mod name;
mod path;
mod roots;

use error::Error;

pub use certificate::{Certificate, Purpose, MAX_CERTIFICATE};
pub use der::{Element, Reader};
// Named apart, for a crate that mounts these at a root with an `Error`.
pub use error::Error as X509Error;
pub use key::{Algorithm, PublicKey};
pub use name::{DnsName, ServerName};
pub use path::{public_roots, Anchor, Anchors, Chain, VerifiedLeaf, MAX_CERTIFICATES};
pub use roots::BUNDLE;
