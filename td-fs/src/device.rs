//! Linux device numbers as returned by stat and MetadataExt.

/// Split glibc's 64-bit dev_t into the two 32-bit gnu_dev_* fields.
/// Mask the extended minor to 32 bits so bits 44..63 stay in the major.
/// The kernel's 32-bit mknod encoding has narrower field limits.
pub fn device_numbers(raw: u64) -> (u64, u64) {
    let major = ((raw >> 8) & 0xfff) | ((raw >> 32) & 0xffff_f000);
    let minor = (raw & 0xff) | ((raw >> 12) & 0xffff_ff00);
    (major, minor)
}
