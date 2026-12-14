//! Shared message lists with synchronized measurement and picture caches.
use crate::picture::Fitted;
use crate::prose::Metrics;
use std::ops::DerefMut;
use std::sync::{Arc, Mutex, PoisonError};
use td_widgets::messages;
pub use td_widgets::messages::{
    Error, Event, Key, Outcome, Point, Shown, Side, Target, Tip, Tone, COPY_ICON, COPY_LABEL,
    COPY_TIP, EXCERPT_ROWS, GAP, ICON_CELLS, MAX_ACTION_CHARS, MAX_LABEL_BYTES, MAX_LINES,
    MAX_MESSAGES, MAX_PICTURE_BYTES, MAX_PICTURE_ROWS, MAX_SECTIONS, MAX_TEXT_BYTES,
    MAX_TIME_CHARS, MAX_TOTAL_BYTES, MIN_COLUMNS, MORE, MULTI_CLICK_MS,
};

pub type Controller = messages::Controller<Shared>;
pub type Message = messages::Message<Shared>;

#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct Shared;

impl messages::Caches for Shared {
    type Measures = Mutex<Metrics>;
    type Image = Mutex<Option<Arc<Fitted>>>;

    fn measures(value: Metrics) -> Self::Measures {
        Mutex::new(value)
    }

    fn measurements(cache: &Self::Measures) -> impl DerefMut<Target = Metrics> {
        cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn measures_mut(cache: &mut Self::Measures) -> &mut Metrics {
        cache.get_mut().unwrap_or_else(PoisonError::into_inner)
    }

    fn fitted(cache: &Self::Image) -> Option<impl DerefMut<Target = Option<Arc<Fitted>>>> {
        cache.lock().ok()
    }
}
