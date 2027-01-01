//! Display hints for a PTY. Never used to decide where a command runs.
//! td-sh also compiles this file directly.
use std::ffi::OsStr;
use std::fmt;
use std::io::Read;

pub use crate::title::Title;

/// Room for the color escapes, shell escapes and both full-length names.
pub const PROMPT_BYTES: usize = 256;

/// A relay carries only this bit into a sandbox, never the connection details.
pub fn via_ssh<V: AsRef<OsStr>>(lookup: impl Fn(&'static str) -> Option<V>) -> bool {
    ["SSH_TTY", "SSH_CONNECTION"]
        .into_iter()
        .any(|key| lookup(key).is_some_and(|value| !value.as_ref().is_empty()))
        || lookup("TD_SSH").is_some_and(|value| value.as_ref() == "1")
}

/// A Linux hostname and the newline procfs adds to it.
pub fn hostname(storage: &mut [u8; 65]) -> &str {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        let Ok(n) = std::fs::File::open(path).and_then(|mut file| file.read(storage)) else {
            continue;
        };
        let Some(name) = storage.get(..n).and_then(|b| std::str::from_utf8(b).ok()) else {
            continue;
        };
        let name = name.trim_end();
        if !name.is_empty() && name.len() <= 64 && !name.contains(char::is_control) {
            return std::str::from_utf8(storage.get(..name.len()).unwrap_or_default())
                .unwrap_or("?");
        }
    }
    "?"
}

/// Only plain labels can go into a prompt template. In particular, no
/// shell syntax, backslash escapes or terminal control bytes.
fn label(text: &str, limit: usize) -> bool {
    text.len() <= limit
        && text
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Context<'a> {
    pub ssh: bool,
    pub mux: Option<&'a str>,
    pub sandbox: Option<&'a str>,
}

impl<'a> Context<'a> {
    pub fn checked(self) -> Self {
        Self {
            ssh: self.ssh,
            mux: self.mux.filter(|s| label(s, 32)),
            sandbox: self.sandbox.filter(|s| {
                label(s, 64)
                    && s.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                    && !s.bytes().any(|c| c.is_ascii_uppercase())
            }),
        }
    }

    fn labels(self, f: &mut fmt::Formatter<'_>, color: bool) -> fmt::Result {
        let labels = self.checked();
        for (tag, value, ink) in [
            ("ssh", labels.ssh.then_some(""), "35"),
            ("mux", labels.mux, "32"),
            ("sandbox", labels.sandbox, "33"),
        ] {
            if let Some(name) = value {
                f.write_str(" ")?;
                if color {
                    write!(f, r"\[\e[1;{ink}m\]")?;
                }
                let space = if name.is_empty() { "" } else { " " };
                write!(f, "[{tag}{space}{name}]")?;
                if color {
                    f.write_str(r"\[\e[0m\]")?;
                }
            }
        }
        Ok(())
    }

    /// Shell escapes stay live across directory and host name changes.
    pub fn prompt(self, color: bool) -> impl fmt::Display + 'a {
        struct Prompt<'a>(Context<'a>, bool);
        impl fmt::Display for Prompt<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(if self.1 {
                    r"\[\e[1;36m\]\u@\H\[\e[0m\]"
                } else {
                    r"\u@\H"
                })?;
                self.0.labels(f, self.1)?;
                f.write_str(r" \w\$ ")
            }
        }
        Prompt(self, color)
    }
}

impl fmt::Display for Context<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.labels(f, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_plain_in_both_spellings() {
        let tags = Context {
            ssh: true,
            mux: Some("task-1"),
            sandbox: Some("tools"),
        };
        assert_eq!(tags.to_string(), " [ssh] [mux task-1] [sandbox tools]");
        assert_eq!(
            tags.prompt(false).to_string(),
            r"\u@\H [ssh] [mux task-1] [sandbox tools] \w\$ "
        );
        for bad in [
            "",
            "with space",
            r"bad\e",
            "\x1b]52;c;",
            "$x",
            "a\x07",
            &"x".repeat(65),
        ] {
            let tags = Context {
                ssh: false,
                mux: Some(bad),
                sandbox: Some(bad),
            };
            assert_eq!(tags.to_string(), "");
            assert_eq!(
                tags.prompt(true).to_string(),
                Context::default().prompt(true).to_string()
            );
        }
    }

    #[test]
    fn the_longest_colored_prompt_fits_both_shells() {
        let task = "X".repeat(32);
        let sandbox = "s".repeat(64);
        let context = Context {
            ssh: true,
            mux: Some(&task),
            sandbox: Some(&sandbox),
        };
        let prompt = context.prompt(true).to_string();
        assert!(prompt.contains(&task) && prompt.contains(&sandbox));
        assert!(prompt.len() <= PROMPT_BYTES);
    }
}
