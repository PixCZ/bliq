//! OS integration (windowing, clipboard, process introspection) behind one module path.
//!
//! Each platform file exposes the functions its callers use with the same signatures; callers
//! keep `#[cfg]` only around features that exist on one platform alone.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
