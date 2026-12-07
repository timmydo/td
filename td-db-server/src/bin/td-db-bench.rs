//! td-db-bench: td-db's benchmark harness (DESIGN.md §20). The harness
//! is the library's `bench` module, which reaches the crate's own
//! extraction and intersection code; this is its command line.

#![deny(unsafe_code)]

fn main() -> std::process::ExitCode {
    td_db_server::bench::main()
}
