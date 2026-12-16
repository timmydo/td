//! `free` — memory summary from /proc/meminfo, in procps' column set.

use crate::model_memory::{Report, Unit};
pub fn run(args: &[String]) -> Result<u8, String> {
    let mut unit = Unit::Kib;
    for a in args {
        match a.as_str() {
            "-b" | "--bytes" => unit = Unit::Bytes,
            "-k" | "--kibi" => unit = Unit::Kib,
            "-m" | "--mebi" => unit = Unit::Mib,
            "-g" | "--gibi" => unit = Unit::Gib,
            "-h" | "--human" => unit = Unit::Human,
            other => {
                return Err(format!(
                    "unrecognised option '{other}'\nusage: free [-b|-k|-m|-g|-h]"
                ))
            }
        }
    }
    let text = crate::procfs::read("/proc/meminfo")?;
    let report = Report::from_meminfo(&text)
        .map_err(|k| format!("/proc/meminfo: missing or malformed '{k}'"))?;
    // Nine values of at most twenty digits plus labels and headings.
    let mut buf = [0; 320];
    crate::emit(report.render(&unit, &mut buf).map_err(|_| String::new())?)?;
    Ok(0)
}
