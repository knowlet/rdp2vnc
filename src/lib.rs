//! Protocol and framebuffer primitives for the rdp2vnc CLI.
pub mod auth;
pub mod bridge;
#[cfg(feature = "experimental-egfx")]
pub mod egfx;
pub mod framebuffer;
pub mod input;
pub mod rfb;
pub mod transport;
