use std::fmt::{self, Write as _};

/// A version of the mail schema before the one given, for the tests that take
/// a store from one to the other. No store with mail ever had it: it lacks a
/// role, a table, an index and the statements that need them, and grants the
/// others to fewer.
pub struct Earlier<'a>(pub &'a str);

/// The lines that it lacks.
const LINES: &[&str] = &[
    "role upkeep;",
    "    index emails_received_asc (account, received_at, id),",
];
/// How the declarations begin that it lacks, each to a line with only `}`.
const DECLARATIONS: &[&str] = &[
    "table services ",
    "command service_seen(",
    "query services(",
    "query email_page_asc(",
    "query email_page_asc_in(",
    "query email_total(",
];

/// Fails when the schema given has not each of these once.
impl fmt::Display for Earlier<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mut versions, mut changes, mut inside) = (0, 0, false);
        for line in self.0.lines() {
            if inside {
                inside = line != "}";
            } else if DECLARATIONS.iter().any(|name| line.starts_with(name)) {
                changes += 1;
                inside = true;
            } else if LINES.contains(&line) {
                changes += 1;
            } else if line == "store mail version 2;" {
                versions += 1;
                out.write_str("store mail version 1;\n")?;
            } else {
                for (n, part) in line.split("for upkeep, owner").enumerate() {
                    if n > 0 {
                        out.write_str("for owner")?;
                    }
                    for kept in part.split(", upkeep") {
                        out.write_str(kept)?;
                    }
                }
                out.write_char('\n')?;
            }
        }
        if versions == 1 && changes == LINES.len() + DECLARATIONS.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}
