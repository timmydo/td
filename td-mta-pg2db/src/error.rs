//! Why a conversion or a comparison stopped. Nothing here allocates:
//! names are the schemas' own `'static` text.

use core::fmt;

/// Why a conversion or a comparison stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// PostgreSQL failed or refused a statement.
    Pg(td_postgres::Error),
    /// A PostgreSQL value is not of the type its column was mapped from.
    Decode(&'static str, &'static str),
    /// The PostgreSQL store is not the schema this converter maps:
    /// another ledger, a table or column it does not know, or a type
    /// other than the mapping's.
    Schema(&'static str),
    /// A row the mapping refuses: table, why, and its place among the
    /// table's rows from 1. The PostgreSQL store holds something td-db
    /// would not, or that is corrupt.
    Row(&'static str, &'static str, u64),
    /// A blob whose bytes are not what PostgreSQL's row says of them:
    /// table, why, and the row's place from 1.
    Blob(&'static str, &'static str, u64),
    /// td-db's encoder or reader refused.
    Store(td_db::error::Error),
    /// The export read back refused.
    Export(td_db::export::ExportError),
    /// The memory budget is spent: `--memory` is the remedy.
    Memory,
    /// A file operation failed.
    Io(&'static str, std::io::ErrorKind),
    /// The mapping itself is inconsistent with the td-db schema: a bug.
    Plan(&'static str),
    /// A command-line argument this tool cannot use, as it says.
    Argument(&'static str),
    /// The comparison found a difference, said before this is returned.
    Differs,
}

impl From<td_postgres::Error> for Error {
    fn from(e: td_postgres::Error) -> Self {
        Error::Pg(e)
    }
}

impl From<td_db::error::Error> for Error {
    fn from(e: td_db::error::Error) -> Self {
        match e {
            td_db::error::Error::Alloc => Error::Memory,
            e => Error::Store(e),
        }
    }
}

impl From<td_alloc::BudgetError> for Error {
    fn from(_: td_alloc::BudgetError) -> Self {
        Error::Memory
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Pg(e) => write!(f, "{e}"),
            Error::Decode(t, c) => write!(f, "{t}.{c}: a PostgreSQL value of another type"),
            Error::Schema(m) => write!(f, "not the PostgreSQL schema this converter maps: {m}"),
            Error::Row(t, m, n) => write!(f, "{t}: row {n}: {m}"),
            Error::Blob(t, m, n) => write!(f, "{t}: row {n}: {m}"),
            Error::Store(e) => write!(f, "td-db: {e}"),
            Error::Export(e) => write!(f, "{e}"),
            Error::Memory => f.write_str("the memory budget is spent: raise --memory"),
            Error::Io(what, k) => write!(f, "{what}: {k}"),
            Error::Plan(m) => write!(f, "the mapping does not fit the td-db schema: {m}"),
            Error::Argument(m) => f.write_str(m),
            Error::Differs => f.write_str("the store differs from PostgreSQL"),
        }
    }
}

impl std::error::Error for Error {}
