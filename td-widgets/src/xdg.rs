//! XDG directory selection over borrowed Unix path bytes.

use td_alloc::Reservations;
use td_std::{string::String, vec::Vec};

/// One of the per-user base directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    /// `XDG_CONFIG_HOME`, else `HOME/.config`.
    Config,
    /// `XDG_DATA_HOME`, else `HOME/.local/share`.
    Data,
    /// `XDG_STATE_HOME`, else `HOME/.local/state`.
    State,
    /// `XDG_CACHE_HOME`, else `HOME/.cache`.
    Cache,
}

impl Base {
    /// The environment variable that names this directory.
    pub fn variable(self) -> &'static str {
        match self {
            Base::Config => "XDG_CONFIG_HOME",
            Base::Data => "XDG_DATA_HOME",
            Base::State => "XDG_STATE_HOME",
            Base::Cache => "XDG_CACHE_HOME",
        }
    }

    /// The directory under `HOME` when the variable does not count.
    pub fn fallback(self) -> &'static str {
        match self {
            Base::Config => ".config",
            Base::Data => ".local/share",
            Base::State => ".local/state",
            Base::Cache => ".cache",
        }
    }

    /// The selected absolute root and any suffix required under HOME.
    pub fn parts<'a>(
        self,
        value: Option<&'a [u8]>,
        home: Option<&'a [u8]>,
    ) -> Option<(&'a [u8], Option<&'static str>)> {
        match value.filter(|p| p.starts_with(b"/")) {
            Some(root) => Some((root, None)),
            None => Some((home.filter(|p| p.starts_with(b"/"))?, Some(self.fallback()))),
        }
    }

    /// Preserve non-UTF-8 bytes in the directory selected by `parts`.
    pub fn dir_in(
        self,
        admission: &dyn Reservations,
        value: Option<&[u8]>,
        home: Option<&[u8]>,
    ) -> Result<Option<Vec<u8>>, td_alloc::Error> {
        self.path_in(admission, value, home, &[])
    }

    /// The caller has already validated each extra component.
    pub(crate) fn path_in(
        self,
        admission: &dyn Reservations,
        value: Option<&[u8]>,
        home: Option<&[u8]>,
        components: &[&str],
    ) -> Result<Option<Vec<u8>>, td_alloc::Error> {
        let Some((root, fallback)) = self.parts(value, home) else {
            return Ok(None);
        };
        let names = || fallback.into_iter().chain(components.iter().copied());
        let capacity = names().fold(root.len(), |size, name| {
            size.saturating_add(1).saturating_add(name.len())
        });
        let mut bytes = td_alloc::with_capacity_in(admission, capacity)?;
        td_alloc::extend_from_slice_in(admission, &mut bytes, root)?;
        for name in names() {
            crate::endpoint::append_in(admission, &mut bytes, name.as_bytes())?;
        }
        Ok(Some(bytes))
    }

    pub fn missing_in(self, admission: &dyn Reservations) -> Result<String, td_alloc::FormatError> {
        let kind = match self {
            Base::Config => "configuration",
            Base::Data => "data",
            Base::State => "state",
            Base::Cache => "cache",
        };
        td_alloc::format_in(
            admission,
            format_args!(
                "no {kind} directory: neither {} nor HOME is an absolute path",
                self.variable()
            ),
        )
    }

    /// Why there is no such directory, for a caller to report.
    pub fn missing(self) -> String {
        let admission = td_alloc::Alloc::UNLIMITED;
        self.missing_in(&admission).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[test]
    fn only_an_owned_directory_needs_storage() -> Result<(), td_alloc::Error> {
        let none = Alloc::new(0);
        let base = Base::Data;
        let home = Some(b"/a/\xff/".as_slice());
        assert_eq!(
            base.parts(Some(b"relative"), home),
            Some((b"/a/\xff/".as_slice(), Some(".local/share")))
        );
        assert_eq!(base.dir_in(&none, Some(b""), Some(b"relative"))?, None);
        assert!(base.dir_in(&none, None, home).is_err());
        assert!(base.missing_in(&none).is_err());
        assert_eq!(
            base.dir_in(&Alloc::new(1), None, home)?.as_deref(),
            Some(b"/a/\xff/.local/share".as_slice())
        );
        assert_eq!(
            base.dir_in(&Alloc::new(1), Some(b"/a//"), home)?.as_deref(),
            Some(b"/a//".as_slice())
        );
        Ok(())
    }
}
