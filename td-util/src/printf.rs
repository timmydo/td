//! `printf` — the `'%s\n' ARG` the boot scripts write markers with.
//!
//! Not a general printf. `%s`, `%%` and the backslash escapes are supported;
//! numeric conversions are REFUSED rather than approximated, because a marker
//! written by a format this misread is a boot state recorded wrong.

use std::io::Write;

pub fn run(args: &[String]) -> Result<u8, String> {
    let usage = "usage: printf FORMAT [ARG...]";
    let Some((format, operands)) = args.split_first() else {
        return Err(usage.to_string());
    };
    use crate::model_printf::Error;
    let mut text = String::new();
    let a = crate::allocation::Alloc::UNLIMITED;
    match crate::model_printf::render(&a, format, operands, &mut text) {
        Ok(()) => {}
        Err(Error::Trailing) => return Err("trailing '%' in format".to_string()),
        Err(Error::Unsupported(other)) => {
            return Err(format!(
                "unsupported conversion '%{other}' (only %s and %% are served)"
            ))
        }
        Err(Error::Memory) => {
            crate::emit_err("printf: out of memory\n");
            return Ok(1);
        }
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    out.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn render(format: &str, operands: &[String]) -> Result<String, crate::model_printf::Error> {
        let a = crate::allocation::Alloc::UNLIMITED;
        let mut out = String::new();
        crate::model_printf::render(&a, format, operands, &mut out)?;
        Ok(out)
    }
    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| (*a).to_string()).collect()
    }

    /// The one form every boot marker is written with.
    #[test]
    fn the_marker_form_renders_exactly() {
        assert_eq!(
            render("%s\\n", &s(&["td-rootcheck-v1"])),
            Ok("td-rootcheck-v1\n".to_string())
        );
        assert_eq!(
            render("%s\\n", &s(&["waiting"])),
            Ok("waiting\n".to_string())
        );
    }

    /// The format REPEATS while operands remain, and runs once with none.
    #[test]
    fn the_format_is_reused_until_the_operands_run_out() {
        assert_eq!(render("%s\\n", &s(&["a", "b"])), Ok("a\nb\n".to_string()));
        assert_eq!(render("%s\\n", &s(&[])), Ok("\n".to_string()));
        // No conversion: one pass, not an infinite loop on an unconsumed operand.
        assert_eq!(render("hi\\n", &s(&["a", "b"])), Ok("hi\n".to_string()));
    }

    /// A numeric conversion is refused, not guessed at.
    #[test]
    fn unsupported_conversions_are_refused() {
        for bad in ["%d", "%i\\n", "%x", "%"] {
            assert!(render(bad, &s(&["1"])).is_err(), "'{bad}' was accepted");
        }
        assert_eq!(render("100%%\\n", &s(&[])), Ok("100%\n".to_string()));
    }

    #[test]
    fn a_format_is_required() {
        assert!(run(&s(&[])).is_err());
    }
}
