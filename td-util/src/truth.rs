//! Exit immediately. Only a single help or version operand is special.
use crate::{allocation::Alloc, emit};
use std::ffi::OsString;

pub fn run(_: &Alloc, args: &[OsString]) -> Result<u8, String> {
    match args {
        [arg] if arg == "--help" => emit("Usage: true [ARG...]\nExit with status zero.\n")?,
        [arg] if arg == "--version" => emit("true (td-util) 0.1.0\n")?,
        _ => {}
    }
    Ok(0)
}

pub fn failure(_: &Alloc, args: &[OsString]) -> Result<u8, String> {
    match args {
        [arg] if arg == "--help" => emit("Usage: false [ARG...]\nExit with status one.\n")?,
        [arg] if arg == "--version" => emit("false (td-util) 0.1.0\n")?,
        _ => {}
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignores_operands_even_after_an_option() {
        assert_eq!(run(&Alloc::UNLIMITED, &[]), Ok(0));
        assert_eq!(
            run(&Alloc::UNLIMITED, &["--help".into(), "more".into()]),
            Ok(0)
        );
        assert_eq!(run(&Alloc::UNLIMITED, &["--unknown".into()]), Ok(0));
    }
}
