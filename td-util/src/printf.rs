//! printf formats the complete result before writing a boot marker.
use crate::{allocation::Alloc, model_printf};

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

#[derive(Debug, PartialEq, Eq)]
enum Error {
    Invalid,
    Memory,
}

fn strict<'a>(
    a: &Alloc,
    format: &[u8],
    args: &dyn Fn(usize) -> Option<&'a [u8]>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let start = out.len();
    let mut errors = Vec::new();
    model_printf::render(a, format, args, out, &mut errors, true).map_err(|_| Error::Memory)?;
    if errors.is_empty() {
        Ok(())
    } else {
        out.truncate(start);
        Err(Error::Invalid)
    }
}

pub fn run(a: &Alloc, args: &[OsString]) -> Result<u8, String> {
    if let Some(info) = crate::text::info(args, "printf", "FORMAT [ARG...]") {
        return info;
    }
    let args = match args {
        [first, rest @ ..] if first == "--" => rest,
        _ => args,
    };
    let Some((format, operands)) = args.split_first() else {
        crate::emit_err("printf: usage: printf FORMAT [ARG...]\n");
        return Ok(1);
    };
    let mut output = Vec::new();
    let problem = match strict(
        a,
        format.as_bytes(),
        &|i| operands.get(i).map(|s| s.as_bytes()),
        &mut output,
    ) {
        Ok(()) => {
            crate::emit_bytes(&output)?;
            return Ok(0);
        }
        Err(Error::Invalid) => "printf: invalid format or argument\n",
        Err(Error::Memory) => "printf: out of memory\n",
    };
    crate::emit_err(problem);
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn render(format: &str, args: &[&str]) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        let a = Alloc::UNLIMITED;
        strict(
            &a,
            format.as_bytes(),
            &|i| args.get(i).map(|s| s.as_bytes()),
            &mut out,
        )?;
        Ok(out)
    }
    #[test]
    fn the_marker_form_renders_exactly() {
        assert_eq!(
            render("%s\\n", &["td-rootcheck-v1"]),
            Ok(b"td-rootcheck-v1\n".to_vec())
        );
        assert_eq!(render("%s\\n", &["waiting"]), Ok(b"waiting\n".to_vec()));
    }
    #[test]
    fn the_format_is_reused_until_the_operands_run_out() {
        assert_eq!(render("%s\\n", &["a", "b"]), Ok(b"a\nb\n".to_vec()));
        assert_eq!(render("%s\\n", &[]), Ok(b"\n".to_vec()));
        assert_eq!(render("hi\\n", &["a", "b"]), Ok(b"hi\n".to_vec()));
    }
    #[test]
    fn numeric_fields_escapes_and_invalid_conversions() {
        assert_eq!(
            render("%04d:%02x:%.2f:%%:%b", &["-2", "15", "2.5", r"\0377\c"]),
            Ok(b"-002:0f:2.50:%:\xff".to_vec())
        );
        for bad in ["%d", "%q", "%"] {
            assert!(render(bad, &["bad"]).is_err())
        }
        let a = Alloc::UNLIMITED;
        assert_eq!(run(&a, &[]), Ok(1));
    }
    #[test]
    fn refusal_or_invalid_format_keeps_the_prefix() {
        let mut out = b"prefix".to_vec();
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(
            strict(&unlimited, b"ok%Z", &|_| None, &mut out),
            Err(Error::Invalid)
        );
        assert_eq!(out, b"prefix");
        let operands = ["🦀".repeat(32), "x".repeat(4096), "b".repeat(8192)];
        let expected = format!("prefix{}", operands.join(""));
        let mut success = false;
        for n in 0..64 {
            let mut out = b"prefix".to_vec();
            match strict(
                &Alloc::new(n),
                b"%s",
                &|i| operands.get(i).map(String::as_bytes),
                &mut out,
            ) {
                Err(err) => {
                    assert_eq!(err, Error::Memory);
                    assert_eq!(out, b"prefix");
                }
                Ok(()) => {
                    assert_eq!(out, expected.as_bytes());
                    success = true;
                    break;
                }
            }
        }
        assert!(success);
        assert_eq!(
            strict(
                &unlimited,
                b"%s",
                &|i| operands.get(i).map(String::as_bytes),
                &mut out
            ),
            Ok(())
        );
        assert_eq!(out, expected.as_bytes());
    }
}
