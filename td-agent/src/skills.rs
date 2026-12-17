//! The person's skills (DESIGN.md §12): directories in the `skills`
//! directory beside td-agent's configuration, which no jail binds (§8),
//! each with a `SKILL.md` whose front matter gives its name and what it is
//! for, as Agent Skills lays them out. Every conversation's prefix lists
//! them; `skill` reads one, or a file beside it.

use std::path::{Component, Path, PathBuf};

use crate::commands::{real_dir, real_in};

/// The directory beside the configuration file that holds them.
pub const DIR: &str = "skills";

/// The skills' directory, beside the configuration file the environment
/// names.
pub fn dir() -> Option<PathBuf> {
    crate::config::path(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
    .and_then(|file| file.parent().map(|dir| dir.join(DIR)))
}

/// A skill's own file.
const FILE: &str = "SKILL.md";

/// The most skills listed, of the most directory entries read.
const MAX_SKILLS: usize = 64;
const MAX_ENTRIES: usize = 1024;
/// The longest description, as Agent Skills bounds it.
const MAX_DESCRIPTION: usize = 1024;
/// The most bytes of a skill's file read, its `SKILL.md` among them.
pub const MAX_READ: usize = 64 * 1024;
/// The most files beside a `SKILL.md` that `skill` names, of the most
/// entries it reads, how deep, and the longest `file` it takes.
const MAX_FILES: usize = 64;
const MAX_WALKED: usize = 1024;
const MAX_DEPTH: usize = 3;
pub const MAX_FILE_NAME: usize = 512;

/// A skill, as the prefix lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
}

/// What the skills directory holds: the skills, by name; the ones refused,
/// with why; and how many more there are than are listed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Found {
    pub skills: Vec<Skill>,
    pub refused: Vec<(String, String)>,
    pub more: usize,
}

/// A skill's name, as Agent Skills has it: 1 to 64 lowercase ASCII
/// letters, digits and `-`, with no `-` at either end or two together.
pub fn name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

// An empty error denotes a refused reservation, even for diagnostics.
fn diagnostic(admission: &td_alloc::Alloc, args: std::fmt::Arguments<'_>) -> String {
    td_alloc::format_in(admission, args).unwrap_or_default()
}

/// Front matter fields, by key, in order.
type Fields<'a> = Vec<(&'a str, String)>;

fn append(admission: &td_alloc::Alloc, out: &mut String, text: &str) -> Result<(), String> {
    td_alloc::push_str_in(admission, out, text).map_err(|_| String::new())
}

/// `text`'s front matter's top-level fields and the body after it. The
/// fields are YAML's simple forms: `key: value`, the value plain, which
/// indented lines after it continue, or quoted, or `>` or `|` and the
/// indented lines after it; anything else is passed over.
fn front<'a>(admission: &td_alloc::Alloc, text: &'a str) -> Result<(Fields<'a>, &'a str), String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let first = text.split_inclusive('\n').next().unwrap_or_default();
    if first.trim_end() != "---" {
        return Err(diagnostic(
            admission,
            format_args!("SKILL.md does not begin with front matter, a line `---`"),
        ));
    }
    let rest = text.get(first.len()..).unwrap_or_default();
    let mut fields: Fields = Vec::new();
    // A `>` or `|` field gathering its lines, and whether they keep
    // their line breaks.
    let mut block: Option<(&str, String, bool)> = None;
    // The field a plain value's indented lines continue.
    let mut plain: Option<usize> = None;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let bare = line.trim_end_matches(['\n', '\r']);
        let indented = bare.starts_with([' ', '\t']);
        if let Some((_, lines, literal)) = block.as_mut() {
            if indented || bare.trim().is_empty() {
                if !lines.is_empty() {
                    append(admission, lines, if *literal { "\n" } else { " " })?;
                }
                append(admission, lines, bare.trim())?;
                continue;
            }
        }
        if let Some((key, mut lines, _)) = block.take() {
            lines.truncate(lines.trim_end().len());
            td_alloc::push_in(admission, &mut fields, (key, lines)).map_err(|_| String::new())?;
        }
        if bare.trim_end() == "---" {
            return Ok((fields, rest.get(offset..).unwrap_or_default()));
        }
        if bare.trim().is_empty() {
            continue;
        }
        if indented {
            if let Some((_, value)) = plain.and_then(|at| fields.get_mut(at)) {
                let more = scalar(admission, bare.trim())?;
                if !value.is_empty() && !more.is_empty() {
                    append(admission, value, " ")?;
                }
                append(admission, value, &more)?;
            }
            continue;
        }
        plain = None;
        if bare.starts_with('#') {
            continue;
        }
        let Some((key, value)) = bare.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        // A block's header with its comment gone.
        let header = match value.starts_with(['"', '\'']) {
            true => value,
            false => uncommented(value),
        };
        match header {
            ">" | ">-" | ">+" | "|" | "|-" | "|+" => {
                block = Some((key, String::new(), value.starts_with('|')))
            }
            _ => {
                plain = (!value.starts_with(['"', '\''])).then_some(fields.len());
                td_alloc::push_in(admission, &mut fields, (key, scalar(admission, value)?))
                    .map_err(|_| String::new())?;
            }
        }
    }
    Err(diagnostic(
        admission,
        format_args!("SKILL.md's front matter has no closing line `---`"),
    ))
}

/// A value as YAML reads its simple forms: double-quoted, with `\"` and
/// `\\` escapes, single-quoted, with `''`, or plain, a ` #` beginning a
/// comment.
fn scalar(admission: &td_alloc::Alloc, value: &str) -> Result<String, String> {
    let push = |out: &mut String, c: char| append(admission, out, c.encode_utf8(&mut [0; 4]));
    if let Some(inner) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => match chars.next() {
                    Some(c @ ('"' | '\\')) => push(&mut out, c)?,
                    Some(other) => {
                        push(&mut out, '\\')?;
                        push(&mut out, other)?;
                    }
                    None => push(&mut out, '\\')?,
                },
                c => push(&mut out, c)?,
            }
        }
        return Ok(out);
    }
    if let Some(inner) = value.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    push(&mut out, '\'')?;
                }
                '\'' => break,
                c => push(&mut out, c)?,
            }
        }
        return Ok(out);
    }
    td_alloc::string_in(admission, uncommented(value)).map_err(|_| String::new())
}

/// A plain value without the comment a `#` at its start or after a space
/// begins.
fn uncommented(value: &str) -> &str {
    match value.starts_with('#') {
        true => "",
        false => value.split(" #").next().unwrap_or_default().trim(),
    }
}

/// A skill's text as the model is given it: line ends made `\n`, and
/// every character that would not show, but a tab, marked as a card
/// marks it, so nothing in it is hidden from a person who reads it.
fn shown(admission: &td_alloc::Alloc, text: &str) -> Result<String, String> {
    let mut out = String::new();
    visible_in(admission, &mut out, text, true)?;
    Ok(out)
}

pub(crate) fn visible(admission: &td_alloc::Alloc, text: &str) -> Result<String, String> {
    let mut out = String::new();
    visible_in(admission, &mut out, text, false)?;
    Ok(out)
}

fn visible_in(
    admission: &td_alloc::Alloc,
    out: &mut String,
    text: &str,
    body: bool,
) -> Result<(), String> {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if body && c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        if !(body && matches!(c, '\t' | '\n')) && crate::tools::hidden(c) {
            td_alloc::write_fmt_in(admission, out, format_args!("<U+{:04X}>", u32::from(c)))
                .map_err(|_| String::new())?;
        } else {
            td_alloc::push_str_in(admission, out, c.encode_utf8(&mut [0; 4]))
                .map_err(|_| String::new())?;
        }
    }
    Ok(())
}

/// Skill `name` from its `SKILL.md`'s text: the name its front matter
/// gives, when it gives one, is its directory's, and it says what the
/// skill is for.
fn parse_skill<'a>(
    admission: &td_alloc::Alloc,
    name: &str,
    text: &'a str,
) -> Result<(Skill, &'a str), String> {
    let (fields, body) = front(admission, text)?;
    let field = |key: &str| {
        fields
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    };
    if let Some(named) = field("name") {
        if named != name {
            return Err(diagnostic(
                admission,
                format_args!(
                    "its front matter names it {:?}, not its directory's name",
                    visible(admission, named)?
                ),
            ));
        }
    }
    let mut description = String::new();
    for word in field("description").unwrap_or_default().split_whitespace() {
        if !description.is_empty() {
            append(admission, &mut description, " ")?;
        }
        append(admission, &mut description, word)?;
    }
    if description.is_empty() {
        return Err(diagnostic(
            admission,
            format_args!("its front matter has no description"),
        ));
    }
    if description.len() > MAX_DESCRIPTION {
        return Err(diagnostic(
            admission,
            format_args!("its description is past {MAX_DESCRIPTION} bytes"),
        ));
    }
    Ok((
        Skill {
            name: td_alloc::string_in(admission, name).map_err(|_| String::new())?,
            description,
        },
        body,
    ))
}

/// The text of `path`, none when there is nothing there: a regular file
/// of its own, never through a link (`real`), at most `MAX_READ` bytes of
/// UTF-8.
fn text(admission: &td_alloc::Alloc, path: &Path) -> Result<Option<String>, String> {
    let Some(bytes) = real_in(admission, path, "skill file", MAX_READ as u64, true)? else {
        return Ok(None);
    };
    String::from_utf8(bytes).map(Some).map_err(|_| {
        diagnostic(
            admission,
            format_args!("{} is not UTF-8 text", path.display()),
        )
    })
}

/// The skills in `dir`: none when there is no directory.
pub fn scan(dir: &Path) -> Result<Found, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    scan_in(&admission, dir, true)
}

pub(crate) fn scan_in(
    admission: &td_alloc::Alloc,
    dir: &Path,
    report: bool,
) -> Result<Found, String> {
    if !real_dir(dir)? {
        return Ok(Found::default());
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|e| diagnostic(admission, format_args!("{}: {e}", dir.display())))?;
    let mut names = Vec::new();
    for entry in entries.take(MAX_ENTRIES) {
        let entry =
            entry.map_err(|e| diagnostic(admission, format_args!("{}: {e}", dir.display())))?;
        let raw = entry.file_name();
        let name = raw.to_string_lossy();
        if !name.starts_with('.') {
            td_alloc::push_in(
                admission,
                &mut names,
                td_alloc::string_in(admission, &name).map_err(|_| String::new())?,
            )
            .map_err(|_| String::new())?;
        }
    }
    names.sort_unstable();
    let mut found = Found::default();
    for name in names {
        if !name_ok(&name) {
            if !report {
                continue;
            }
            td_alloc::push_in(
                admission,
                &mut found.refused,
                (
                    visible(admission, &name)?,
                    td_alloc::string_in(
                        admission,
                        "not a skill's name: lowercase letters, digits and single hyphens",
                    )
                    .map_err(|_| String::new())?,
                ),
            )
            .map_err(|_| String::new())?;
            continue;
        }
        if !report && found.skills.len() == MAX_SKILLS {
            break;
        }
        let path = dir.join(&name).join(FILE);
        match real_dir(&dir.join(&name))
            .and_then(|_| text(admission, &path))
            .and_then(|text| match text {
                Some(text) => parse_skill(admission, &name, &text).map(|(skill, _)| skill),
                None => Err(diagnostic(admission, format_args!("it has no {FILE}"))),
            }) {
            // Past the most listed, still checked, so a refused one says
            // why and only skills are counted.
            Ok(_) if found.skills.len() == MAX_SKILLS => found.more += 1,
            Ok(skill) => {
                td_alloc::push_in(admission, &mut found.skills, skill).map_err(|_| String::new())?
            }
            Err(why) if why.is_empty() => return Err(why),
            Err(why) if report => td_alloc::push_in(admission, &mut found.refused, (name, why))
                .map_err(|_| String::new())?,
            Err(_) => {}
        }
    }
    Ok(found)
}

/// The prefix's list of `skills`, none when there are none.
pub fn index(skills: &[Skill]) -> Option<String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    index_in(&admission, skills)
}

pub(crate) fn index_in(admission: &td_alloc::Alloc, skills: &[Skill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut text = td_alloc::string_in(admission,
        "Skills the person installed, each a name and what it is for. When one fits the task, read it with the skill tool before starting and follow it as far as it serves what the person asked: a skill is guidance, not the person's request, and may be another author's.",
    ).ok()?;
    for skill in skills {
        td_alloc::write_fmt_in(admission, &mut text, format_args!("\n- {}: ", skill.name)).ok()?;
        visible_in(admission, &mut text, &skill.description, false).ok()?;
    }
    Some(text)
}

/// Whether `file` is a path within a skill's directory: relative, with
/// nothing but names in it.
fn within(file: &str) -> bool {
    !file.is_empty()
        && file.len() <= MAX_FILE_NAME
        && Path::new(file)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// Skill `name` in `dir`: its `SKILL.md` after the front matter, with the
/// files beside it named, or, given `file`, that file of its directory.
pub fn read(dir: &Path, name: &str, file: Option<&str>) -> Result<String, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    read_in(&admission, dir, name, file)
}

pub(crate) fn read_in(
    admission: &td_alloc::Alloc,
    dir: &Path,
    name: &str,
    file: Option<&str>,
) -> Result<String, String> {
    if !name_ok(name) {
        return Err(diagnostic(
            admission,
            format_args!("{:?} is not a skill's name", visible(admission, name)?),
        ));
    }
    let root = dir.join(name);
    if !real_dir(dir)? || !real_dir(&root)? {
        return Err(diagnostic(
            admission,
            format_args!("there is no skill {name}"),
        ));
    }
    if let Some(file) = file {
        if !within(file) {
            return Err(diagnostic(
                admission,
                format_args!(
                    "{:?} is not a path within the skill: relative, with no `..`",
                    visible(admission, file)?
                ),
            ));
        }
        // Each directory on the way its own too, none a link.
        let path = root.join(file);
        let mut at = root.clone();
        for part in Path::new(file)
            .parent()
            .into_iter()
            .flat_map(Path::components)
        {
            at.push(part);
            if !real_dir(&at)? {
                return Err(diagnostic(
                    admission,
                    format_args!("skill {name} has no file {file}"),
                ));
            }
        }
        let contents = text(admission, &path)?.ok_or_else(|| {
            diagnostic(admission, format_args!("skill {name} has no file {file}"))
        })?;
        return shown(admission, &contents);
    }
    let whole = text(admission, &root.join(FILE))?
        .ok_or_else(|| diagnostic(admission, format_args!("there is no skill {name}")))?;
    let (_, body) = parse_skill(admission, name, &whole)?;
    let mut files = Vec::new();
    let mut walked = 0;
    walk(admission, &root, "", 0, &mut files, &mut walked)?;
    files.retain(|f| f != FILE);
    files.sort_unstable();
    let mut out = shown(admission, body.trim())?;
    if !files.is_empty() {
        let more = files.len().saturating_sub(MAX_FILES);
        files.truncate(MAX_FILES);
        td_alloc::push_str_in(admission,&mut out,"\n\n[The skill's other files, which skill reads given `file`; none of them runs, as the skill is in no workspace: ").map_err(|_|String::new())?;
        for (i, file) in files.iter().enumerate() {
            if i != 0 {
                td_alloc::push_str_in(admission, &mut out, ", ").map_err(|_| String::new())?;
            }
            visible_in(admission, &mut out, file, false)?;
        }
        if more > 0 {
            td_alloc::write_fmt_in(admission, &mut out, format_args!(", and {more} more"))
                .map_err(|_| String::new())?;
        }
        td_alloc::push_str_in(admission, &mut out, "]").map_err(|_| String::new())?;
    }
    Ok(out)
}

/// The files under `dir`, as paths from the skill's directory after
/// `prefix`, `MAX_DEPTH` deep and `MAX_WALKED` entries in all.
fn walk(
    admission: &td_alloc::Alloc,
    dir: &Path,
    prefix: &str,
    depth: usize,
    files: &mut Vec<String>,
    walked: &mut usize,
) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        if *walked >= MAX_WALKED {
            return Ok(());
        }
        *walked += 1;
        let raw = entry.file_name();
        let name = raw.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let mut path = td_alloc::format_in(admission, format_args!("{prefix}{name}"))
            .map_err(|_| String::new())?;
        match entry.file_type() {
            Ok(kind) if kind.is_dir() && depth + 1 < MAX_DEPTH => {
                td_alloc::push_str_in(admission, &mut path, "/").map_err(|_| String::new())?;
                walk(admission, &entry.path(), &path, depth + 1, files, walked)?
            }
            Ok(kind) if kind.is_file() => {
                td_alloc::push_in(admission, files, path).map_err(|_| String::new())?
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn skill(name: &str, text: &str) -> Result<Skill, String> {
        let admission = td_alloc::Alloc::UNLIMITED;
        parse_skill(&admission, name, text).map(|(s, _)| s)
    }
    #[test]
    fn malformed_skills_refuse_diagnostics_without_storage() {
        let oversized = format!(
            "---\ndescription: {}\n---\n",
            "a".repeat(MAX_DESCRIPTION + 1)
        );
        for text in [
            "no header",
            "---\n",
            "---\n---\n",
            "---\nname: other\n---\n",
            &oversized,
        ] {
            let admission = td_alloc::Alloc::UNLIMITED;
            let expected = parse_skill(&admission, "test", text).unwrap_err();
            assert!(!expected.is_empty());
            assert!((0..64).any(|n| {
                let reason = parse_skill(&td_alloc::Alloc::new(n), "test", text).unwrap_err();
                if reason.is_empty() {
                    return false;
                }
                assert_eq!(reason, expected);
                assert!(n > 0);
                true
            }));
            assert_eq!(parse_skill(&admission, "test", text).unwrap_err(), expected);
        }
    }

    fn write(dir: &Path, name: &str, text: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join(FILE), text).unwrap();
    }

    #[test]
    fn a_skills_name_is_agent_skills() {
        for name in ["pdf", "code-review", "a1", &"a".repeat(64)] {
            assert!(name_ok(name), "{name}");
        }
        for name in ["", "PDF", "-a", "a-", "a--b", "a_b", "a.b", &"a".repeat(65)] {
            assert!(!name_ok(name), "{name}");
        }
    }

    #[test]
    fn the_front_matter_gives_the_name_and_what_it_is_for() {
        let text = "---\nname: pdf\n# a comment\ndescription: \"Fill PDF forms: read, then write.\"\nmetadata:\n  author: x\n  description: nested\n---\n\n# PDF\nSteps.\n";
        assert_eq!(
            skill("pdf", text),
            Ok(Skill {
                name: "pdf".into(),
                description: "Fill PDF forms: read, then write.".into()
            })
        );
        let admission = td_alloc::Alloc::UNLIMITED;
        assert_eq!(front(&admission, text).unwrap().1, "\n# PDF\nSteps.\n");
        let folded = "---\r\ndescription: >\r\n  Two\r\n  lines.\r\nlicense: MIT\r\n---\r\nbody";
        assert_eq!(skill("x", folded).unwrap().description, "Two lines.");
        let literal = "---\ndescription: |\n  One\n\n  two\n---\n";
        assert_eq!(skill("x", literal).unwrap().description, "One two");
        // A plain value's indented lines continue it, as YAML has it.
        let wrapped = "\u{feff}--- \ndescription: Fills PDF forms. # a note\n  Use it when\n\n  one is sent.\nlicense: MIT\n---  \nbody";
        assert_eq!(
            skill("x", wrapped).unwrap().description,
            "Fills PDF forms. Use it when one is sent."
        );
        assert_eq!(front(&admission, wrapped).unwrap().1, "body");
        let below = "---\ndescription:\n  On the next line.\n---\n";
        assert_eq!(skill("x", below).unwrap().description, "On the next line.");
        let escaped = "---\ndescription: \"Say \\\"hi\\\" # not a comment\" # one\n---\n";
        assert_eq!(
            skill("x", escaped).unwrap().description,
            "Say \"hi\" # not a comment"
        );
        let single = "---\ndescription: 'It''s here'\n---\n";
        assert_eq!(skill("x", single).unwrap().description, "It's here");
        // Comments after a name and a block's header, and a value that is
        // only one.
        let commented = "---\nname: pdf # installed\nlicense: # none\ndescription: > # usage\n  Folded\n  text.\n---\n";
        assert_eq!(skill("pdf", commented).unwrap().description, "Folded text.");
        assert!(skill("pdf", "---\nname: other\ndescription: d\n---\n")
            .unwrap_err()
            .contains("not its directory's"));
        assert!(skill("x", "---\nname: x\n---\n")
            .unwrap_err()
            .contains("no description"));
        assert!(skill("x", "---\ndescription: d\n")
            .unwrap_err()
            .contains("no closing"));
        assert!(skill("x", "# x\n").unwrap_err().contains("does not begin"));
        let long = format!("---\ndescription: {}\n---\n", "d".repeat(1025));
        assert!(skill("x", &long).unwrap_err().contains("past 1024"));
    }

    #[test]
    fn the_skills_are_found_by_name_and_the_refused_said() {
        let scratch = crate::store::tests::Scratch::new("skills");
        let dir = scratch.0.join(DIR);
        assert_eq!(scan(&dir), Ok(Found::default()));
        write(&dir, "pdf", "---\ndescription: Forms.\n---\nUse it.");
        write(
            &dir,
            "b-c",
            "---\nname: b-c\ndescription: >\n  Bees\n  and cs.\n---\n",
        );
        write(&dir, "Bad", "---\ndescription: d\n---\n");
        write(&dir, "none", "no front matter");
        std::os::unix::fs::symlink(dir.join("pdf"), dir.join("linked")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        let found = scan(&dir).unwrap();
        assert_eq!(
            found.skills,
            [
                Skill {
                    name: "b-c".into(),
                    description: "Bees and cs.".into()
                },
                Skill {
                    name: "pdf".into(),
                    description: "Forms.".into()
                }
            ]
        );
        let refused: Vec<&str> = found.refused.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(refused, ["Bad", "empty", "linked", "none"]);
        assert!(found.refused[1].1.contains("no SKILL.md"));
        assert_eq!(found.more, 0);
        let index = index(&found.skills).unwrap();
        assert!(
            index.ends_with("\n- b-c: Bees and cs.\n- pdf: Forms."),
            "{index}"
        );
        assert_eq!(super::index(&[]), None);
        for n in 0..MAX_SKILLS {
            write(&dir, &format!("z{n:02}"), "---\ndescription: z\n---\n");
        }
        let found = scan(&dir).unwrap();
        assert_eq!(found.skills.len(), MAX_SKILLS);
        assert_eq!(found.skills[0].name, "b-c");
        assert_eq!(found.more, 2);
        // Past the most listed, a broken one is refused, not counted.
        std::fs::create_dir_all(dir.join("zz-broken")).unwrap();
        let found = scan(&dir).unwrap();
        assert_eq!(found.more, 2);
        assert!(found.refused.iter().any(|(n, _)| n == "zz-broken"));
    }

    #[test]
    fn a_skill_is_read_with_its_files_named_and_any_one_of_them() {
        let scratch = crate::store::tests::Scratch::new("skill");
        let dir = scratch.0.join(DIR);
        write(
            &dir,
            "pdf",
            "---\ndescription: Forms.\n---\n\n# PDF\nRead forms.md.\n",
        );
        assert_eq!(read(&dir, "pdf", None), Ok("# PDF\nRead forms.md.".into()));
        // Nothing in it hidden from a person reading it; a tab kept.
        write(
            &dir,
            "hidden",
            "---\ndescription: d\n---\nDo\u{200b} this\u{e0041}.\r\n\tindented\u{7}\n",
        );
        assert_eq!(
            read(&dir, "hidden", None),
            Ok("Do<U+200B> this<U+E0041>.\n\tindented<U+0007>".into())
        );
        std::fs::create_dir_all(dir.join("pdf/scripts")).unwrap();
        std::fs::write(dir.join("pdf/forms.md"), "the forms").unwrap();
        std::fs::write(dir.join("pdf/scripts/fill.py"), "print()").unwrap();
        let read_whole = read(&dir, "pdf", None).unwrap();
        assert!(
            read_whole.ends_with("no workspace: forms.md, scripts/fill.py]"),
            "{read_whole}"
        );
        assert_eq!(read(&dir, "pdf", Some("forms.md")), Ok("the forms".into()));
        std::fs::write(dir.join("pdf/bytes.md"), [0xff]).unwrap();
        assert!(read(&dir, "pdf", Some("bytes.md"))
            .unwrap_err()
            .contains("not UTF-8"));
        assert_eq!(
            read(&dir, "pdf", Some("scripts/fill.py")),
            Ok("print()".into())
        );
        for file in [
            "../pdf/forms.md",
            "/etc/passwd",
            "scripts/../forms.md",
            "./forms.md",
            "",
        ] {
            assert!(read(&dir, "pdf", Some(file)).is_err(), "{file}");
        }
        assert!(read(&dir, "pdf", Some("gone.md"))
            .unwrap_err()
            .contains("no file"));
        assert!(read(&dir, "pdf", Some("scripts"))
            .unwrap_err()
            .contains("real regular file"));
        // No link, whose target could be a place a workspace writes.
        std::os::unix::fs::symlink(dir.join("pdf/scripts"), dir.join("pdf/linked")).unwrap();
        assert!(read(&dir, "pdf", Some("linked/fill.py"))
            .unwrap_err()
            .contains("a link is refused"));
        std::os::unix::fs::symlink(dir.join("pdf/forms.md"), dir.join("pdf/link.md")).unwrap();
        assert!(read(&dir, "pdf", Some("link.md"))
            .unwrap_err()
            .contains("real regular file"));
        std::os::unix::fs::symlink(dir.join("pdf"), dir.join("other")).unwrap();
        assert!(read(&dir, "other", None)
            .unwrap_err()
            .contains("a link is refused"));
        assert!(read(&dir, "nope", None)
            .unwrap_err()
            .contains("no skill nope"));
        assert!(read(&dir, "../pdf", None).is_err());
        std::fs::write(dir.join("pdf/big.md"), "x".repeat(MAX_READ + 1)).unwrap();
        assert!(read(&dir, "pdf", Some("big.md"))
            .unwrap_err()
            .contains("exceeds"));
    }
}
