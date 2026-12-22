//! Rift's Accessibility layer: AX elements and observers, running apps
//! (including ones still launching) and native window ids.
//!
//! Split out of `rift-wm`'s `sys` module so that a program can read and
//! observe windows without linking the window manager. `rift-wm` re-exports
//! these modules from `crate::sys`.

pub mod accessibility;
pub mod app;
pub mod axuielement;
pub mod observer;
pub mod skylight;
pub mod window_server;
