use std::fmt;

/// A version of the mail schema before the one given, for the tests that take
/// a store from one to the other. No store with mail ever had it: it lacks a
/// role, two tables, an index and the statements that need them, and grants
/// the others to fewer.
pub struct Earlier<'a>(pub &'a str);

/// The lines that it lacks. An index is built, all else is there at once. The
/// last two are one statement's.
const LINES: &[&str] = &[
    "role copy;",
    "    index emails_received_asc (account, received_at, id),",
    "    update copies set running = false, state = 'stopped', moved_at = now()",
    "        where account = $account and running;",
];
/// What holds the new role to an account with an open copy, in each statement
/// that it shares with others.
const GUARD: &[&str] = &[
    "            and (caller() != 'copy' or exists(select c.account",
    "                from copies as c where c.account = $account and c.running))",
];
/// How the declarations begin that it lacks, each to a line with only `}`.
const DECLARATIONS: &[&str] = &[
    "table copies ",
    "table copied ",
    "command copy_open(",
    "command copy_close(",
    "query copies(",
    "command copy_seen(",
    "query copy_trash(",
    "command copy_trashes(",
    "command copy_report_put(",
    "query copy_report(",
    "command copy_begin(",
    "query copied_rows(",
    "query copied_page(",
    "query copied_objects(",
    "command copied_put(",
    "command copied_drop(",
    "command copy_mailbox(",
    "command copy_email(",
    "command copy_unfile(",
    "command mailbox_edit(",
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
            } else if GUARD.contains(&line) {
            } else if LINES.contains(&line) {
                changes += 1;
            } else if line == "store mail version 3;" {
                versions += 1;
                out.write_str("store mail version 2;\n")?;
            } else {
                match line.strip_suffix(", copy {") {
                    Some(kept) => writeln!(out, "{kept} {{")?,
                    None => writeln!(out, "{line}")?,
                }
            }
        }
        if versions == 1 && changes == LINES.len() + DECLARATIONS.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}
