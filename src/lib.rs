//! Shared session and desktop support for Waterfall.

pub(crate) const APP_ID: &str = "io.github.ToxicPine.Waterfall";

pub mod audio;
pub mod auth;
pub mod backend;
pub mod config;
pub mod control;
mod cursor;
pub mod desktop;
pub mod diagnostics;
pub mod environment;
pub mod failure;
pub mod frame;
mod ink;
#[cfg(test)]
#[path = "backend/input_fixture.rs"]
mod input_fixture;
pub mod options;
mod tasks;

pub use backend::wayland::overlay::WaylandOutputs;
mod media;
mod process;
pub mod protocol;
mod renderer;
pub mod session;
pub mod wake;

async fn interrupt() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}
