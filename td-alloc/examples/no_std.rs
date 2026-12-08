//! Compile the owned library and the source-mounted helpers without std.
#![no_std]

pub use td_alloc::Budget;

// The engine supplies td_std from alloc. Expose only the three heap types
// the mounted helpers share with the standalone library.
extern crate alloc as heap;
extern crate self as td_std;
pub mod collections {
    pub use heap::collections::VecDeque;
}
pub mod string {
    pub use heap::string::String;
}
pub mod vec {
    pub use heap::vec::Vec;
}
#[cfg(not(test))]
#[path = "../src/lib.rs"]
pub mod mounted;

#[cfg(not(test))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
