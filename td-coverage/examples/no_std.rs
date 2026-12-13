//! td-coverage compiled without std, with a panic handler of its own:
//! were std linked by any of its modules (atlas, face, coverage, stroke, math) or its
//! closure (td-alloc, td-font, td-math, td-std), the two handlers would
//! clash (E0152), so every test build holds it to core and alloc, as a
//! bare-metal target has them.
#![no_std]

pub use td_coverage::{atlas, coverage, face, stroke};

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
