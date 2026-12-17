//! Per-turn action catalog. Only the numbered list supplies capabilities.
//! The seat independently checks the live target and frame.
use td_ui::window::NativeAction;

#[derive(Default, Clone, Copy)]
pub(super) struct Offers([Option<(u64, u16)>; 8]);

impl Offers {
    pub(super) fn read(windows: &str) -> Self {
        let mut offers = Self::default();
        if !(windows.starts_with("\nWorkspace ") || windows.starts_with("Navigation choices\n")) {
            return offers;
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
                .and_then(|i| offers.0.get_mut(i))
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

    pub(super) fn command(
        self,
        admission: &td_alloc::Alloc,
        tool: &str,
        args: &td_json::Json,
    ) -> Option<String> {
        use NativeAction::*;
        let fields = args.as_obj()?.len();
        let n = usize::try_from(args.get("window")?.as_u64()?).ok()?;
        let (revision, mask) = (*self.0.get(n.checked_sub(1)?)?)?;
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
        if mask & 1u16.checked_shl(action as u32)? == 0 || !action.accepts(text) {
            return None;
        }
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
        assert!(cmd("mail_draft", r#"{"window":2,"action":"send","text":""}"#).is_none());
        assert!(cmd("app_navigate", r#"{"window":3,"action":"send"}"#).is_none());
        assert!(cmd("app_search", r#"{"window":2,"query":"x\ny"}"#).is_none());
        assert!(cmd("app_search", r#"{"window":9,"query":"x"}"#).is_none());
        assert!(cmd("mail_draft", r#"{"window":3,"action":"send","text":"x"}"#).is_none());
    }
}
