//! Super+A shares the ordinary skill directory, front matter and file reader.
//! The catalog belongs to one task. Read bodies only on a model request.

use crate::skills;
use std::path::Path;

const PAGE: usize = 3000;

#[derive(Default)]
pub(super) struct Catalog {
    listed: Vec<skills::Skill>,
    index: String,
    requested: bool,
}

impl Catalog {
    pub(super) fn load(
        &mut self,
        admission: &td_alloc::Alloc,
        dir: Option<&Path>,
    ) -> Result<(), &'static str> {
        let error = "Could not prepare desktop skills.";
        let Some(dir) = dir else { return Ok(()) };
        match skills::scan_in(admission, dir, false) {
            Ok(found) if !found.skills.is_empty() => {
                self.index = skills::index_in(admission, &found.skills).ok_or(error)?;
                self.listed = found.skills;
            }
            Err(why) if why.is_empty() => return Err(error),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn append_index(
        &self,
        admission: &td_alloc::Alloc,
        out: &mut String,
        offset: usize,
    ) -> Option<bool> {
        if self.index.is_empty() {
            td_alloc::push_str_in(admission, out, "No installed skills available.\n").ok()?;
            return Some(offset == 0);
        }
        td_alloc::write_fmt_in(
            admission,
            out,
            format_args!("\nSkill catalog at offset {offset}\n"),
        )
        .ok()?;
        append_page(
            admission,
            out,
            &self.index,
            offset,
            "skill without name or file",
        )
    }

    pub(super) fn available(&self) -> bool {
        !self.requested && !self.listed.is_empty()
    }
}

fn append_page(
    admission: &td_alloc::Alloc,
    out: &mut String,
    text: &str,
    offset: usize,
    next: &str,
) -> Option<bool> {
    let Some(rest) = text.get(offset..).filter(|s| !s.is_empty() || offset == 0) else {
        td_alloc::push_str_in(
            admission,
            out,
            "Invalid skill offset. Use the suggested offset.\n",
        )
        .ok()?;
        return Some(false);
    };
    let end = rest.floor_char_boundary(PAGE.min(rest.len()));
    td_alloc::push_str_in(admission, out, rest.get(..end)?).ok()?;
    td_alloc::push_str_in(admission, out, "\n").ok()?;
    if end < rest.len() {
        td_alloc::write_fmt_in(
            admission,
            out,
            format_args!("[More. Call {next} with offset {}.]\n", offset + end),
        )
        .ok()?;
    }
    Some(true)
}

pub(super) struct Query<'a> {
    name: Option<&'a str>,
    file: Option<&'a str>,
    offset: usize,
}

impl<'a> Query<'a> {
    pub(super) fn parse(args: &'a td_json::Json) -> Option<Self> {
        if args
            .as_obj()?
            .iter()
            .any(|(key, _)| !matches!(key.as_str(), "name" | "file" | "offset"))
        {
            return None;
        }
        let name = match args.get("name") {
            Some(value) => Some(value.as_str().filter(|s| skills::name_ok(s))?),
            None => None,
        };
        let file = match args.get("file") {
            Some(value) => Some(value.as_str().filter(|s| {
                name.is_some()
                    && !s.is_empty()
                    && s.len() <= skills::MAX_FILE_NAME
                    && !s.contains(char::is_control)
            })?),
            None => None,
        };
        let offset = match args.get("offset") {
            Some(n) => usize::try_from(n.as_u64()?).ok()?,
            None => 0,
        };
        Some(Self { name, file, offset })
    }
}

impl super::Instructions {
    pub(super) fn skill(
        &self,
        admission: &td_alloc::Alloc,
        serial: u64,
        query: Query<'_>,
    ) -> Option<()> {
        let mut result = String::new();
        {
            let mut current = self.current.lock().ok()?;
            let progress = &mut current
                .as_mut()
                .filter(|s| s.last == serial && s.waiting.is_some())?
                .progress;
            let Some(name) = query.name else {
                let valid = progress
                    .skills
                    .append_index(admission, &mut result, query.offset)?;
                progress.activity.last_mut()?.error = !valid;
                progress.skills.requested = true;
                return progress.remember(admission, &result);
            };
            if !progress.skills.listed.iter().any(|s| s.name == name) {
                progress.activity.last_mut()?.error = true;
                td_alloc::write_fmt_in(
                    admission,
                    &mut result,
                    format_args!("\nSkill {name} is not in this task's catalog.\n"),
                )
                .ok()?;
                return progress.remember(admission, &result);
            }
        }
        // Never hold the broker lock across a filesystem read.
        let name = query.name?;
        let dir = self.skill_dir.as_deref()?;
        td_alloc::write_fmt_in(
            admission,
            &mut result,
            format_args!("\nSkill guidance name={name} offset={}", query.offset),
        )
        .ok()?;
        if let Some(file) = query.file {
            td_alloc::write_fmt_in(admission, &mut result, format_args!(" file={file}\n")).ok()?;
        } else {
            td_alloc::push_str_in(admission, &mut result, " (body, omit file)\n").ok()?;
        }
        let valid = match skills::read_in(admission, dir, name, query.file) {
            Ok(text) => append_page(
                admission,
                &mut result,
                &text,
                query.offset,
                "skill with the same arguments",
            )?,
            Err(why) if why.is_empty() => return None,
            Err(_) => {
                td_alloc::push_str_in(
                    admission,
                    &mut result,
                    "Unavailable skill or file. Check the listed names.\n",
                )
                .ok()?;
                false
            }
        };
        let mut current = self.current.lock().ok()?;
        let s = current
            .as_mut()
            .filter(|s| s.last == serial && s.waiting.is_some())?;
        s.progress.activity.last_mut()?.error = !valid;
        s.progress.remember(admission, &result)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::screen::{source::Repository, tool_command, Instructions, Mode};

    #[test]
    fn desktop_skills_catalog_and_references_are_local_to_a_task() {
        let owned = td_fs::TempDir::new("desktop-skills").unwrap();
        let root = owned.path();
        let dir = root.join("skills");
        let skill = dir.join("setup");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\ndescription: arrange tiles\n---\nRead plan.md first.",
        )
        .unwrap();
        std::fs::write(skill.join("plan.md"), "Mail above News").unwrap();
        std::fs::write(root.join("hidden"), "never expose").unwrap();
        std::os::unix::fs::symlink(root.join("hidden"), skill.join("link")).unwrap();
        let instructions = Instructions::shared(Some(dir)).unwrap();
        let a = td_alloc::Alloc::UNLIMITED;
        let step = |serial, round| {
            let context = format!("Navigation choices\nRound {round}/9\nResult ok 0\n");
            instructions.view(&a, root, serial, round, context)
        };
        let call = |serial: u64, arguments: &str| {
            let response = crate::client::Completion {
                finish: "tool_calls".into(),
                calls: vec![crate::store::Call {
                    id: "1".into(),
                    name: "skill".into(),
                    arguments: arguments.into(),
                }],
                ..Default::default()
            };
            tool_command(
                (root, serial.to_be_bytes()),
                (root, &Repository::installed(), None),
                &instructions,
                &a,
                &response,
                Mode::Prompt,
                || true,
            )
        };
        let first = step(1, 1);
        assert!(first.contains("setup: arrange tiles"));
        assert!(!first.contains("Read plan.md") && !first.contains("Mail above"));
        assert_eq!(call(1, r#"{"name":"setup"}"#).unwrap(), "MORE CONTINUE");
        let second = step(2, 2);
        assert!(second.contains("Read plan.md first.") && !second.contains("Mail above"));
        assert_eq!(
            call(2, r#"{"name":"setup","file":"plan.md"}"#).unwrap(),
            "MORE CONTINUE"
        );
        assert!(step(3, 3).contains("Mail above News"));
        for (n, file) in [(3, "link"), (4, "../../hidden")] {
            assert_eq!(
                call(n, &format!(r#"{{"name":"setup","file":"{file}"}}"#)).unwrap(),
                "MORE CONTINUE"
            );
            let next = step(n + 1, n + 1);
            assert!(next.contains("skill - Tool failed."));
            assert!(next.contains("Unavailable skill") && !next.contains("never expose"));
        }
        std::fs::remove_file(skill.join("SKILL.md")).unwrap();
        assert!(call(4, r#"{"name":"setup"}"#).is_err());
        assert_eq!(call(5, "{}").unwrap(), "MORE CONTINUE");
        let listed = step(6, 6);
        let (_, result) = listed.rsplit_once("skill - ").unwrap();
        assert_eq!(result.matches("setup: arrange tiles").count(), 1);
        let fresh = step(7, 1);
        assert!(!fresh.contains("setup") && !fresh.contains("Mail above"));
        assert_eq!(
            call(7, r#"{"name":"setup","file":"plan.md"}"#).unwrap(),
            "MORE CONTINUE"
        );
        assert!(!step(8, 2).contains("Mail above"));
        assert!(call(8, r#"{"file":"plan.md"}"#).is_err());
    }

    #[test]
    fn desktop_skills_admit_discovery_and_reference_storage() {
        let owned = td_fs::TempDir::new("desktop-skill-admission").unwrap();
        let root = owned.path();
        std::fs::create_dir(root.join("sample")).unwrap();
        std::fs::write(
            root.join("sample/SKILL.md"),
            "---\ndescription: Print a note\n---\nSee note.",
        )
        .unwrap();
        std::fs::write(root.join("sample/note"), "a\r\nb\t\u{202e}").unwrap();
        for (op, expected) in ["Print a note", "See note.", "a\nb\t<U+202E>"]
            .iter()
            .enumerate()
        {
            let run = |admission: &td_alloc::Alloc| -> Result<String, String> {
                if op == 0 {
                    let mut catalog = Catalog::default();
                    catalog.load(admission, Some(root)).map_err(|why| {
                        assert_eq!(why, "Could not prepare desktop skills.");
                        String::new()
                    })?;
                    assert!(catalog.available());
                    return Ok(catalog.index);
                }
                skills::read_in(admission, root, "sample", (op == 2).then_some("note"))
            };
            let mut success = false;
            for n in 0..64 {
                match run(&td_alloc::Alloc::new(n)) {
                    Ok(result) => {
                        assert!(n > 0 && result.contains(*expected));
                        success = true;
                        break;
                    }
                    Err(reason) => assert!(reason.is_empty(), "{reason}"),
                }
            }
            let admission = td_alloc::Alloc::UNLIMITED;
            assert!(success && run(&admission).is_ok());
        }
    }

    #[test]
    fn desktop_skill_pages_are_bounded_and_continue_at_a_character_boundary() {
        let a = td_alloc::Alloc::UNLIMITED;
        let text = format!("{}界end", "a".repeat(PAGE - 1));
        let mut out = String::new();
        assert!(append_page(&td_alloc::Alloc::new(0), &mut out, &text, 0, "skill").is_none());
        append_page(&a, &mut out, &text, 0, "skill").unwrap();
        assert!(out.contains(&format!("offset {}", PAGE - 1)) && !out.contains('界'));
        out.clear();
        append_page(&a, &mut out, &text, PAGE - 1, "skill").unwrap();
        assert_eq!(out, "界end\n");
        out.clear();
        assert!(!append_page(&a, &mut out, &text, PAGE, "skill").unwrap());
        assert!(out.contains("Invalid skill offset"));
    }
}
