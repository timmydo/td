//! Parse the broker's named layouts and sequence supervised launches.
//! The host binds and continuously revalidates opaque window handles.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum App {
    Firefox,
    Mail,
    News,
    Term,
    Installed([u8; 64]),
}

impl App {
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "firefox" => Some(Self::Firefox),
            "mail" => Some(Self::Mail),
            "news" => Some(Self::News),
            "term" => Some(Self::Term),
            _ => Self::installed(word.strip_prefix('@')?),
        }
    }

    pub fn installed(name: &str) -> Option<Self> {
        if !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
            || matches!(name, "mail" | "news" | "term" | "firefox")
        {
            return None;
        }
        let mut bytes = [0; 64];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(Self::Installed(bytes))
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Firefox => "firefox",
            Self::Mail => "mail",
            Self::News => "news",
            Self::Term => "term",
            Self::Installed(bytes) => {
                core::str::from_utf8(bytes.split(|b| *b == 0).next().unwrap_or_default())
                    .unwrap_or_default()
            }
        }
    }

    pub fn matches(self, id: &str) -> bool {
        matches!(
            (self, id),
            (Self::Firefox, "firefox" | "org.mozilla.firefox")
                | (Self::Mail, "td-mail")
                | (Self::News, "td-news")
                | (Self::Term, "td-term")
        )
    }
}

pub struct AppRequest([Option<App>; 3]);

impl AppRequest {
    pub fn parse(command: &str) -> Option<Self> {
        let mut words = command.split(' ');
        let verb = words.next()?;
        let mut apps = [None; 3];
        for (index, word) in words.enumerate() {
            let app = App::parse(word)?;
            if apps.contains(&Some(app)) {
                return None;
            }
            *apps.get_mut(index)? = Some(app);
        }
        matches!(
            (verb, apps.iter().flatten().count()),
            ("OPEN", 1) | ("SPLIT", 2 | 3)
        )
        .then_some(Self(apps))
    }

    pub fn bind<T>(self, workspace: u8, mut find: impl FnMut(App) -> Option<T>) -> AppLayout<T> {
        AppLayout {
            slots: self.0.map(|slot| slot.map(|app| (app, find(app)))),
            workspace,
            destination: workspace,
            starting: None,
        }
    }
}

pub struct AppLayout<T> {
    slots: [Option<(App, Option<T>)>; 3],
    pub workspace: u8,
    destination: u8,
    starting: Option<App>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum AppStep<T> {
    Wait,
    Start(App),
    Focus(T),
    Split(u8, T, T, Option<T>),
}

impl<T: Copy> AppLayout<T> {
    pub fn starting(&self) -> Option<App> {
        self.starting
    }

    fn missing(&self) -> Option<App> {
        self.slots
            .iter()
            .flatten()
            .find(|(_, t)| t.is_none())
            .map(|(app, _)| *app)
    }

    pub fn refresh(
        &mut self,
        windows: usize,
        mut validate: impl FnMut(App, Option<T>) -> Result<Option<T>, &'static [u8]>,
        spare: impl FnOnce() -> Option<u8>,
    ) -> Result<(), &'static [u8]> {
        let mut reused = 0;
        for (app, tile) in self.slots.iter_mut().flatten() {
            *tile = validate(*app, *tile)?;
            reused += usize::from(tile.is_some());
        }
        // Mapping can precede the app ID. Ignore transient extra tiles.
        if self.starting.is_some() && self.missing().is_some() {
            return Ok(());
        }
        self.destination = if self.slots.iter().flatten().count() > 1 && windows > reused {
            spare().ok_or(b"No empty workspace for these windows.".as_slice())?
        } else {
            self.workspace
        };
        Ok(())
    }

    pub fn advance(&mut self, waiting: bool, idle: bool) -> Result<AppStep<T>, &'static [u8]> {
        let missing = self.missing();
        if self.starting.is_some() && self.starting == missing {
            return if waiting {
                Ok(AppStep::Wait)
            } else {
                Err(b"App did not open. Check the launcher and try again.")
            };
        }
        if !idle {
            return Err(b"Input busy. Ask again.");
        }
        if let Some(app) = missing {
            self.starting = Some(app);
            return Ok(AppStep::Start(app));
        }
        match self.slots.map(|s| s?.1) {
            [Some(a), None, None] => Ok(AppStep::Focus(a)),
            [Some(a), Some(b), c] => Ok(AppStep::Split(self.destination, a, b, c)),
            _ => Err(b"Could not arrange windows."),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn split_reuses_then_launches_one_at_a_time_and_keeps_unrelated_windows() {
        let mut plan = AppRequest::parse("SPLIT firefox mail news")
            .unwrap()
            .bind(1, |app| app.matches("org.mozilla.firefox").then_some(10));
        plan.refresh(2, |_, t| Ok(t), || Some(2)).unwrap();
        assert_eq!(plan.advance(false, true), Ok(AppStep::Start(App::Mail)));
        assert_eq!(plan.advance(true, true), Ok(AppStep::Wait));
        plan.refresh(
            3,
            |app, t| Ok(t.or((app == App::Mail).then_some(20))),
            || None,
        )
        .unwrap();
        assert_eq!(plan.advance(false, true), Ok(AppStep::Start(App::News)));
        plan.refresh(4, |_, t| Ok(t.or(Some(30))), || Some(3))
            .unwrap();
        assert_eq!(
            plan.advance(false, true),
            Ok(AppStep::Split(3, 10, 20, Some(30)))
        );
    }

    #[test]
    fn invalid_or_failed_launch_stops_before_later_apps() {
        for cmd in [
            "OPEN",
            "OPEN mail term",
            "SPLIT @web",
            "SPLIT mail mail",
            "OPEN @term",
            "OPEN @bad/name",
            "SPLIT mail term news firefox",
        ] {
            assert!(AppRequest::parse(cmd).is_none());
        }
        let mut split = AppRequest::parse("SPLIT @web news")
            .unwrap()
            .bind(2, |_| None::<u8>);
        assert!(split.refresh(1, |_, t| Ok(t), || None).is_err());
        assert!(split.advance(false, false).is_err());
        assert_eq!(
            split.advance(false, true),
            Ok(AppStep::Start(App::installed("web").unwrap()))
        );
        assert!(split.advance(false, true).is_err());
        let mut focus = AppRequest::parse("OPEN term").unwrap().bind(3, |_| Some(5));
        assert_eq!(focus.advance(false, true), Ok(AppStep::Focus(5)));
    }
}
