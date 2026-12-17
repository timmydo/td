#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]
use std::time::Instant;
use td_draw::Surface;
use td_js::{Host, StrView};
use td_js_web::PageHost;
use td_page::view::Pane;
pub fn surface() -> Surface {
    Surface::new(400, 300, Default::default()).unwrap()
}
pub fn pane() -> Pane {
    Pane {
        rect: surface().bounds(),
        inset: 0,
        scale: 1,
        zoom: Default::default(),
        line: 16,
    }
}

pub struct Clock(Instant, pub u64);
impl Clock {
    pub fn new() -> Self {
        Self(Instant::now(), 15000)
    }
    pub fn renew(&mut self) {
        self.1 = self.now().saturating_add(15000);
    }
}
impl PageHost for Clock {}
impl Host for Clock {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn random_u64(&mut self) -> u64 {
        42
    }
    fn now(&mut self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
    fn deadline(&self) -> Option<u64> {
        Some(self.1)
    }
    fn cancelled(&self) -> bool {
        false
    }
}
