//! Interactive HTML preview and page capture through a local Edge, Chrome, Chromium or Brave
//! running headless, driven over the DevTools pipe (never a TCP debugging port).
//!
//! The pipe transport and the Windows launch are adapted from `graiz/KittyBrowser` v0.4.0
//! (MIT License, Copyright (c) 2026 Gregory Raiz).

#![deny(unsafe_code)]

mod browser;
mod local_server;
mod session;
#[cfg(unix)]
mod spawn_unix;
#[cfg(windows)]
mod spawn_windows;
mod transport;

#[cfg(unix)]
use spawn_unix as spawn;
#[cfg(windows)]
use spawn_windows as spawn;

pub use browser::find_browser;
pub use session::{
    CancelHandle, CapturedPage, CdpSession, HtmlInput, KeyEventInput, KeyKind, MAX_FRAME_HEIGHT,
    MAX_FRAME_WIDTH, MouseButton, MouseEventInput, MouseKind, NetworkPolicy, RenderedFrame,
    Viewport, capture_html_page,
};
