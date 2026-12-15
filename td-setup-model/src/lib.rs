//! Display-independent pages and navigation for the offline installer.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod destination;
mod listbox;
pub mod nav;
pub mod outcome;
pub mod qr;
pub mod review;
pub mod settings;
pub mod welcome;

use td_widgets::raster::Surface;

/// Smallest common installer view within the compositor's 800x600 output.
pub const MIN_PAGE_WIDTH: usize = 752;
/// Minimum height shared by installer pages.
pub const MIN_PAGE_HEIGHT: usize = 480;

pub fn supported_page(surface: Surface) -> Option<()> {
    surface.check().ok()?;
    let scale = surface.scale.value();
    let width = MIN_PAGE_WIDTH.checked_mul(scale)?;
    let height = MIN_PAGE_HEIGHT.checked_mul(scale)?;
    (surface.width >= width && surface.height >= height).then_some(())
}
