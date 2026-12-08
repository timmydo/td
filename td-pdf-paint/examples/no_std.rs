//! The painter compiled without std, with a panic handler of its own:
//! were std linked anywhere in its closure (td-pdf, td-coverage, td-font,
//! td-math, td-alloc, td-std, td-inflate, td-jpeg), the two handlers
//! would clash (E0152), so every test build holds the closure to core
//! and alloc, as a bare-metal target has them.
#![no_std]

pub use td_pdf_paint::{draw_tile, extent, page_matrix, Faces};

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
