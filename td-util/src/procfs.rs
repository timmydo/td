//! Shared `/proc` access. Centralising the read keeps every applet's error
//! string in one shape (`<path>: <errno text>`).

pub fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}
