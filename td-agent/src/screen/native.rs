//! Per-turn action catalog. Only the numbered list supplies capabilities.
//! The seat independently checks the live target and frame.
use td_ui::window::NativeAction;

#[derive(Clone, Copy)]
enum Browser {
    Firefox,
    Web,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Offers {
    actions: [Option<(u64, u16)>; 8],
    browsers: [Option<Browser>; 8],
}

impl Offers {
    pub(super) fn read(windows: &str) -> Self {
        let mut offers = Self::default();
        if !(windows.starts_with("\nWorkspace ") || windows.starts_with("Navigation choices\n")) {
            return offers;
        }
        for line in windows.lines() {
            let mut words = line.split_ascii_whitespace();
            let Some(slot) = words
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| offers.browsers.get_mut(i))
            else {
                continue;
            };
            *slot = match words.next() {
                Some("firefox" | "org.mozilla.firefox") => Some(Browser::Firefox),
                Some("td-web") => Some(Browser::Web),
                _ => None,
            };
        }
        for line in windows
            .split_inclusive('\n')
            .filter_map(|s| s.strip_suffix('\n')?.strip_prefix("Actions "))
        {
            let mut words = line.split_ascii_whitespace();
            let Some(slot) = words
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| offers.actions.get_mut(i))
            else {
                continue;
            };
            let Some(rev) = words
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|v| *v != 0)
            else {
                continue;
            };
            let mask = words.filter_map(NativeAction::named).fold(0, |bits, a| {
                bits | 1u16.checked_shl(a as u32).unwrap_or_default()
            });
            *slot = Some((rev, mask));
        }
        offers
    }

    pub(super) fn chord(self, key: &str) -> Option<(usize, &'static str)> {
        let (index, name) = key.split_once(' ')?;
        let [digit @ b'1'..=b'8'] = index.as_bytes() else {
            return None;
        };
        let n = usize::from(*digit - b'0');
        let browser = (*self.browsers.get(n - 1)?)?;
        let chord = match name {
            "ADDRESS" => "C-l",
            "ENTER" => "Return",
            "NEWTAB" => "C-t",
            "FIND" if matches!(browser, Browser::Firefox) => "C-f",
            "FINDNEXT" if matches!(browser, Browser::Firefox) => "C-g",
            "FINDPREV" if matches!(browser, Browser::Firefox) => "C-S-g",
            "ESCAPE" if matches!(browser, Browser::Firefox) => "Escape",
            "BACK" => "M-Left",
            "FORWARD" => "M-Right",
            "RELOAD" => "C-r",
            "NEXTTAB" if matches!(browser, Browser::Web) => "C-Tab",
            "PREVTAB" if matches!(browser, Browser::Web) => "C-S-Tab",
            "NEXTTAB" => "C-PageDown",
            "PREVTAB" => "C-PageUp",
            _ => return None,
        };
        Some((n, chord))
    }

    pub(super) fn command(
        self,
        admission: &td_alloc::Alloc,
        tool: &str,
        args: &td_json::Json,
    ) -> Option<String> {
        use NativeAction::*;
        let fields = args.as_obj()?.len();
        let n = usize::try_from(args.get("window")?.as_u64()?).ok()?;
        let offer = *self.actions.get(n.checked_sub(1)?)?;
        let action = || NativeAction::named(args.get("action")?.as_str()?);
        let (action, text) = match tool {
            "app_search" if fields == 2 => (Search, args.get("query")?.as_str()?),
            "app_navigate" if fields == 2 => match action()? {
                a @ (Next | Previous | Open | Back | OpenLink) => (a, ""),
                _ => return None,
            },
            "mail_draft" if fields == 3 => match action()? {
                a @ (Compose | Reply | Recipient | Subject | FirstLine | Insert | Newline
                | Save | Send) => (a, args.get("text")?.as_str()?),
                _ => return None,
            },
            _ => return None,
        };
        if !action.accepts(text) {
            return None;
        }
        let bit = 1u16.checked_shl(action as u32)?;
        let Some((revision, _)) = offer.filter(|(_, mask)| mask & bit != 0) else {
            // This internal step requests fresh choices, never the action itself.
            return td_alloc::string_in(admission, "MORE RELIST").ok();
        };
        let name = action.name();
        td_alloc::format_in(
            admission,
            format_args!("MORE APP {n} {revision} {name} {text}|"),
        )
        .ok()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn browser_shortcuts_follow_the_observed_window() {
        let offers = Offers::read("Navigation choices\n1 firefox x=0\n2 td-web x=1\n3 org.mozilla.firefox x=2\n4 td-news x=3\nRound 2/4\n");
        assert_eq!(offers.chord("1 NEXTTAB"), Some((1, "C-PageDown")));
        assert_eq!(offers.chord("2 NEXTTAB"), Some((2, "C-Tab")));
        for (name, chord) in [
            ("FIND", "C-f"),
            ("FINDNEXT", "C-g"),
            ("FINDPREV", "C-S-g"),
            ("ESCAPE", "Escape"),
        ] {
            assert_eq!(offers.chord(&format!("1 {name}")), Some((1, chord)));
            assert_eq!(offers.chord(&format!("3 {name}")), Some((3, chord)));
            assert!(offers.chord(&format!("2 {name}")).is_none());
            assert!(offers.chord(&format!("4 {name}")).is_none());
        }
        assert_eq!(offers.chord("2 PREVTAB"), Some((2, "C-S-Tab")));
        assert_eq!(offers.chord("3 PREVTAB"), Some((3, "C-PageUp")));
        assert_eq!(offers.chord("3 ADDRESS"), Some((3, "C-l")));
        assert!(offers.chord("4 ADDRESS").is_none());
        assert!(offers.chord("2 C-x").is_none());
        assert!(offers.chord("0 ENTER").is_none());
        assert!(offers.chord("01 ENTER").is_none());
        assert!(offers.chord("+1 ENTER").is_none());
    }

    #[test]
    fn only_listed_actions_with_typed_arguments_are_routed() {
        let offers =
            Offers::read("\nWorkspace 1\nActions 2 41 open search\nActions 3 58 insert send\n");
        let admission = td_alloc::Alloc::UNLIMITED;
        let cmd = |name, raw: &str| offers.command(&admission, name, &td_json::parse(raw).unwrap());
        assert_eq!(
            cmd("app_search", r#"{"window":2,"query":"project"}"#).as_deref(),
            Some("MORE APP 2 41 search project|")
        );
        assert_eq!(
            cmd("app_navigate", r#"{"window":2,"action":"open"}"#).as_deref(),
            Some("MORE APP 2 41 open |")
        );
        assert_eq!(
            cmd(
                "mail_draft",
                r#"{"window":3,"action":"insert","text":" a| "}"#
            )
            .as_deref(),
            Some("MORE APP 3 58 insert  a| |")
        );
        assert_eq!(
            cmd("mail_draft", r#"{"window":2,"action":"send","text":""}"#).as_deref(),
            Some("MORE RELIST")
        );
        assert!(cmd("app_navigate", r#"{"window":3,"action":"send"}"#).is_none());
        assert!(cmd("app_search", r#"{"window":2,"query":"x\ny"}"#).is_none());
        assert!(cmd("app_search", r#"{"window":9,"query":"x"}"#).is_none());
        assert!(cmd("mail_draft", r#"{"window":3,"action":"send","text":"x"}"#).is_none());
    }
}
