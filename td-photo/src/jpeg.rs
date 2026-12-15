//! JPEG export and thumbnail work on the shared pool.
use crate::image::Rgb8;
pub use td_photo_core::jpeg::{Error, QUALITY};

/// td-jpeg's encoder's pieces over `develop`'s bands, on at most this
/// many threads.
pub struct Bands(pub usize);

impl td_jpeg::Runner for Bands {
    fn run<T: Send>(&self, items: Vec<T>, work: &(dyn Fn(T) + Sync)) {
        crate::develop::bands(items, self.0, work);
    }
}

pub fn thumbnail(data: &[u8], long_edge: usize, threads: usize) -> Result<Rgb8, Error> {
    td_photo_core::jpeg::thumbnail::<crate::develop::Workers>(data, long_edge, threads)
}
