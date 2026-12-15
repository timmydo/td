//! Expand path components against a caller's directory entries.
use crate::allocation::{self, Error, Reservations};
use crate::pattern::{self, QChar};
use td_std::prelude::*;

/// Pathname expansion. With no match (or `set -f`) the field is used as written,
/// which is what POSIX requires and what scripts rely on.
pub fn expand(
    a: &impl Reservations,
    field: &[QChar],
    noglob: bool,
    visit: impl FnMut(&str, &mut dyn FnMut(&str) -> Result<(), Error>) -> Result<(), Error>,
    keep: impl FnMut(&str, bool) -> bool,
) -> Result<Vec<String>, Error> {
    let mut matched = if noglob {
        Vec::new()
    } else {
        walk(a, field, visit, keep)?
    };
    if matched.is_empty() {
        let literal = QChar::text(a, field)?;
        allocation::push_in(a, &mut matched, literal)?;
    }
    matched.sort_unstable();
    Ok(matched)
}

fn walk(
    a: &impl Reservations,
    field: &[QChar],
    mut visit: impl FnMut(&str, &mut dyn FnMut(&str) -> Result<(), Error>) -> Result<(), Error>,
    mut keep: impl FnMut(&str, bool) -> bool,
) -> Result<Vec<String>, Error> {
    let chars = pattern::preglob(a, field)?;
    if !pattern::has_meta_chars(&chars) {
        return Ok(Vec::new());
    }
    // A trailing separator selects directories only. Belt-and-braces on Linux,
    // where the trailing slash left ON the path below makes the kernel refuse to
    // stat anything else -- this states the rule locally instead of resting on
    // that, and on the slash surviving `resolve`.
    let trailing_slash = chars.last() == Some(&'/');

    // The result is built out of the ORIGINAL text, separators included, as
    // ash's `expmeta` builds `expdir`. Repeated slashes are therefore copied
    // rather than normalised -- `dir//*` lists `dir//f1` -- and an EMPTY
    // component is exactly what carries the extra one. A leading empty
    // component is what roots the walk, so absoluteness needs no flag.
    let mut results = Vec::new();
    allocation::push_in(a, &mut results, String::new())?;
    let mut globbed = false;
    for (i, comp) in pattern::path_components(&chars).enumerate() {
        if i > 0 {
            for r in &mut results {
                allocation::push_str_in(a, r, "/")?;
            }
        }
        if !pattern::has_meta_chars(comp) {
            // The literal components are PATHS, not patterns, so their escapes
            // are spent here rather than handed to the matcher.
            let lit = pattern::unescape(a, comp)?;
            for r in &mut results {
                allocation::push_str_in(a, r, &lit)?;
            }
            continue;
        }
        globbed = true;
        let units = pattern::compile_chars(a, comp)?;
        // A leading `.` is only matched by an explicit literal `.`, and ash
        // steps over ONE leading backslash before asking (ash.c:7957), so `\.f*`
        // reaches dotfiles exactly as `.f*` does.
        let dot_at = usize::from(comp.first() == Some(&'\\'));
        let literal_dot = comp.get(dot_at) == Some(&'.');
        let mut next = Vec::new();
        for base in &results {
            visit(base, &mut |name| {
                if (!name.starts_with('.') || literal_dot) && pattern::matches(&units, name) {
                    let mut path = allocation::string_in(a, base)?;
                    allocation::push_str_in(a, &mut path, name)?;
                    allocation::push_in(a, &mut next, path)?;
                }
                Ok(())
            })?;
        }
        results = next;
    }
    if !globbed {
        return Ok(Vec::new());
    }
    // The trailing separator is already on the path, the empty final component
    // having carried it, so this only decides WHICH results survive.
    results.retain(|p| keep(p, trailing_slash));
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use allocation::Alloc;

    fn paths(a: &Alloc, pat: &str) -> Result<Vec<String>, Error> {
        expand(
            a,
            &QChar::literal_str(pat),
            false,
            |dir, add| {
                match dir {
                    "dir//" => {
                        add("z")?;
                        add(".hidden")?;
                        add("a")?;
                        add("file")?;
                    }
                    "dir//z/" => add("leaf")?,
                    _ => {}
                }
                Ok(())
            },
            |path, dir| !dir || !path.ends_with("file/"),
        )
    }
    #[test]
    fn separators_hidden_names_and_literal_fallback() {
        let a = Alloc::UNLIMITED;
        assert_eq!(
            paths(&a, r"dir\//*").unwrap(),
            ["dir//a", "dir//file", "dir//z"]
        );
        assert_eq!(paths(&a, "dir//*/").unwrap(), ["dir//a/", "dir//z/"]);
        assert_eq!(paths(&a, r"dir//\.*").unwrap(), ["dir//.hidden"]);
        assert_eq!(paths(&a, "dir//*/*").unwrap(), ["dir//z/leaf"]);
        assert_eq!(paths(&a, "dir//x*").unwrap(), ["dir//x*"]);
        assert_eq!(
            expand(
                &a,
                &QChar::literal_str("*"),
                true,
                |_, _| panic!(),
                |_, _| panic!()
            )
            .unwrap(),
            ["*"]
        );
    }
    #[test]
    fn refusal_never_returns_a_prefix_or_the_input_pattern() {
        for limit in 0..128 {
            if let Ok(value) = paths(&Alloc::new(limit), "dir//*") {
                assert!(limit > 0);
                assert_eq!(value, ["dir//a", "dir//file", "dir//z"]);
                return;
            }
        }
        panic!("no successful walk");
    }
}
