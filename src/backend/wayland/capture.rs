//! Portal sessions use a permission-scoped PipeWire stream. Compositors with
//! the wlroots screencopy protocol can capture a pinned output through grim.
use super::monitor::Monitor;
use crate::{
    backend::capture::prepare_frame_from_ppm,
    frame::VideoFrame,
    process::{command, media_output},
};
use anyhow::{Result, ensure};
use std::time::Duration;

impl Monitor {
    pub(in crate::backend) async fn frame(&self) -> Result<VideoFrame> {
        if let Some(portal) = &self.portal {
            return portal.frame(self.screen, self.dimensions.clone()).await;
        }
        ensure!(
            !self.compositor.uses_portal(),
            "XDG Desktop Portal PipeWire capture session not initialized"
        );
        ensure!(
            self.compositor.is_wayland(),
            "Wayland display required for capture"
        );
        ensure!(
            crate::environment::get().display.wayland.is_some(),
            "Wayland display required for Linux capture"
        );
        let mut cmd = command("grim");
        // JPEG support in grim is optional. PPM also keeps native video lossless
        // until it reaches the H.264 encoder.
        cmd.args(["-c", "-t", "ppm"]);
        let scale = || self.screen.height as f64 / self.dimensions.read().unwrap().1 as f64;
        if let Some(output) = &self.output {
            cmd.arg("-o").arg(output).arg("-s").arg(scale().to_string());
        } else if let Some((x, y, w, h)) = self.logical_rect.filter(|_| !self.outputs.is_empty()) {
            cmd.arg("-g")
                .arg(format!("{x},{y} {w}x{h}"))
                .arg("-s")
                .arg(scale().to_string());
        }
        let bytes = media_output(cmd.arg("-"), Duration::from_millis(1500)).await?;
        let screen = self.screen;
        let dimensions =
            (self.output.is_none() && self.outputs.is_empty()).then(|| self.dimensions.clone());
        let frame =
            tokio::task::spawn_blocking(move || prepare_frame_from_ppm(bytes, screen, dimensions))
                .await??;
        Ok(frame)
    }
}
