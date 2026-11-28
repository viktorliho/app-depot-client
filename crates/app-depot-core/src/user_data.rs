//! Device-side adapters for UserDataManifestV1.
#[cfg(any(target_os = "linux", windows))]
pub mod apply;
pub mod capture;
pub mod ini;
#[cfg(any(target_os = "linux", windows))]
pub mod installed;
#[cfg(any(target_os = "linux", windows))]
mod roots;
pub mod snapshot;
pub mod state;
