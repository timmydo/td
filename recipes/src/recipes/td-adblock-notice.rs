use crate::types::{Recipe, Step};

/// The notice of the filter lists td-adblock compiles into its consumers
/// (EasyList and EasyPrivacy, licensed GPL-3.0-or-later or CC BY-SA
/// 3.0-or-later at the recipient's option, which td distributes under
/// CC BY-SA, attributed to their authors), as data a
/// package copies beside what it ships: td-adblock's retained
/// `data/LICENSE-EASYLIST`, byte for byte (td-adblock/DESIGN.md, "The
/// pinned lists"). A recipe of its own because an application package's
/// validator admits only copies before it, not a written file. The step
/// expands only its own tokens (`{out}`, `{in:NAME}` and the like) and
/// passes any other brace through; the text holds no brace at all, which
/// the test keeps, so nothing in it can become one.
const NOTICE: &str = "{out}/share/licenses/td-adblock/LICENSE-EASYLIST";
const LICENSE: &str = include_str!("../../../td-adblock/data/LICENSE-EASYLIST");

pub fn recipe() -> Recipe {
    Recipe::mesboot("td-adblock-notice", "1").steps(vec![Step::WriteFile {
        path: NOTICE.into(),
        content: LICENSE.into(),
        exec: false,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notice_is_td_adblocks_retained_licence_byte_for_byte() {
        let retained: &[u8] = include_bytes!("../../../td-adblock/data/LICENSE-EASYLIST");
        assert!(retained.starts_with(b"EasyList and EasyPrivacy\n"));
        assert!(
            !retained.contains(&b'{'),
            "a brace could spell a token the step expands"
        );
        let recipe = recipe();
        assert_eq!(recipe.inputs, None);
        assert_eq!(recipe.native_inputs, None);
        let steps = recipe.steps.expect("steps");
        assert!(matches!(
            steps.as_slice(),
            [Step::WriteFile { path, content, exec: false }]
                if path == "{out}/share/licenses/td-adblock/LICENSE-EASYLIST"
                    && content.as_bytes() == retained
        ));
    }
}
