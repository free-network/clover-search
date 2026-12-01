//! Render Freenet websites in headless Chromium behind a read-only proxy to the node
//! (DESIGN.md §13). [`proxy`] forwards HTTP and filters the WebSocket API; [`driver`]
//! loads a site through it, explores its views and returns a [`Render`].

pub mod driver;
pub mod proxy;

pub use clover_extract::render::{Render, View};
