//! One bounded record of zoom overrides, newest first. Never consult the
//! normal profile in private mode.
use super::*;
use td_layout::viewport::Zoom;

const KEY: &[u8] = b"sites";
const SIZE: usize = 3000;
const _: () = assert!(SIZE + KEY.len() + 13 + profile::ZOOM.name.len() <= profile::ZOOM.bytes);

#[derive(Clone, Copy)]
pub(super) struct Sites {
    bytes: [u8; SIZE],
    used: usize,
    local: Zoom,
}

impl Default for Sites {
    fn default() -> Self {
        Self {
            bytes: [0; SIZE],
            used: 0,
            local: Zoom::NORMAL,
        }
    }
}

impl Sites {
    fn entries(&self) -> impl Iterator<Item = (&[u8], Zoom)> {
        self.encoded()
            .split_inclusive(|&b| b == 0)
            .filter_map(|row| {
                let (&percent, origin) = row.strip_suffix(&[0])?.split_first()?;
                if !percent.is_multiple_of(10) {
                    return None;
                }
                Some((origin, Zoom::new(percent)?))
            })
    }

    fn encoded(&self) -> &[u8] {
        self.bytes.get(..self.used).unwrap_or_default()
    }

    fn put_origin(&mut self, origin: &[u8], value: Zoom) -> bool {
        let end = self.used + origin.len() + 2;
        let Some([percent, name @ .., zero]) = self.bytes.get_mut(self.used..end) else {
            return false;
        };
        *percent = value.percent();
        name.copy_from_slice(origin);
        *zero = 0;
        self.used = end;
        true
    }

    fn set(&mut self, origin: &[u8], value: Zoom) {
        let mut next = Self {
            local: self.local,
            ..Self::default()
        };
        if value != Zoom::NORMAL {
            next.put_origin(origin, value);
        }
        for (site, zoom) in self.entries() {
            if site != origin && !next.put_origin(site, zoom) {
                break;
            }
        }
        *self = next;
    }

    pub(super) fn get(&self, url: Option<&Url>) -> Zoom {
        let Some(url) = url else { return self.local };
        self.entries()
            .find(|(site, _)| *site == url.origin().as_bytes())
            .map_or(Zoom::NORMAL, |(_, zoom)| zoom)
    }

    fn save(&self, profile: &Profile) -> Result<(), Unkept> {
        let mut write = profile.writing();
        write.clear(&profile::ZOOM);
        if self.used != 0 {
            write.put(&profile::ZOOM, KEY, self.encoded());
        }
        write.commit()
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Step {
    In,
    Out,
    Reset,
}

impl App {
    pub(super) fn load_zoom(&mut self) {
        self.zooms = Sites::default();
        if self.private {
            return;
        }
        if let Ok(profile) = &self.profile {
            profile.each(&profile::ZOOM, |key, value| {
                if key == KEY && value.last() == Some(&0) {
                    if let Some(dst) = self.zooms.bytes.get_mut(..value.len()) {
                        dst.copy_from_slice(value);
                        self.zooms.used = value.len();
                    }
                }
            });
        }
    }

    pub(super) fn zoom_level(&self) -> Zoom {
        self.zooms.get(self.current.visible_url())
    }

    pub(super) fn can_reset_zoom(&self) -> bool {
        (self.current.doc.page().is_some() || matches!(self.current.doc.body, Body::Resources))
            && self.zoom_level() != Zoom::NORMAL
    }

    pub(super) fn zoom(&mut self, step: Step) {
        // The navigation already owns its viewport and origin overrides.
        if self.loading.is_some() {
            self.message = Some(Cow::Borrowed("Wait for the page to load before zooming"));
            return;
        }
        if self.current.doc.page().is_none()
            && !(matches!(step, Step::Reset) && self.can_reset_zoom())
        {
            return;
        }
        let level = self.zoom_level();
        let percent = match step {
            Step::In => (level.percent() + 10).min(200),
            Step::Out => (level.percent() - 10).max(50),
            Step::Reset => 100,
        };
        let Some(next) = Zoom::new(percent) else {
            return;
        };
        if next != level {
            let mut failed = false;
            if let Some(url) = self.current.visible_url() {
                self.zooms.set(url.origin().as_bytes(), next);
                if !self.private {
                    if let Ok(profile) = &self.profile {
                        failed = self.zooms.save(profile).is_err();
                    }
                }
            } else {
                self.zooms.local = next;
            }
            self.gesture.cancel();
            self.relayout();
            if failed {
                self.message = Some(Cow::Borrowed("zoom changed but could not be saved"));
                return;
            }
        }
        self.message = Some(status_message(
            &self.window_budget,
            format_args!("Zoom {percent}%"),
            "zoom changed",
        ));
    }
}
