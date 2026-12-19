//! Shared mono PCM capture and playback for the media worker and wake chimes.
use super::devices::{Inventory, ResolvedDevice, normalize_device_name, resolve_device};
use anyhow::{Context, Result, ensure};
use std::process::Stdio;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PulseStream {
    Microphone,
    Monitor,
    Playback,
}

impl PulseStream {
    pub(super) async fn resolve(self, requested: Option<&str>) -> ResolvedDevice {
        let inventory = match self {
            Self::Monitor => return ResolvedDevice::Selected("@DEFAULT_MONITOR@".into()),
            Self::Microphone => Inventory::Sources,
            Self::Playback => Inventory::Sinks,
        };
        let Some(name) = normalize_device_name(requested) else {
            return ResolvedDevice::SystemDefault;
        };
        match inventory.list().await {
            Ok(devices) => resolve_device(Some(&name), Some(&devices)),
            Err(error) => {
                // A server failure is not evidence that a saved device was unplugged.
                tracing::warn!(?inventory, io_kind = ?crate::failure::io_kind(&error), causes = error.chain().count(), "Audio discovery failed, retaining configured device");
                ResolvedDevice::Selected(name)
            }
        }
    }

    /// Bound teardown during cancellation or device recovery. Tokio kill also
    /// reaps the process. A failed cleanup must not replace the stream error.
    pub async fn stop(mut child: tokio::process::Child) {
        use std::time::Duration;
        drop(child.stdin.take());
        match tokio::time::timeout(Duration::from_millis(250), child.kill()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(io_kind=?error.kind(), "Could not stop pacat"),
            Err(_) => tracing::warn!("Timed out stopping pacat"),
        }
    }

    /// Open mono signed 16-bit PCM. Re-resolve saved IDs on every reconnect.
    pub async fn open(
        self,
        requested: Option<&str>,
        rate: u32,
        latency_ms: u32,
        client: &str,
    ) -> Result<tokio::process::Child> {
        let resolved = self.resolve(requested).await;
        if let ResolvedDevice::FallbackToDefault { .. } = &resolved {
            tracing::warn!(stream=?self, client, "Saved audio device unavailable, using the system default");
        }
        let mut cmd = crate::process::command("pacat");
        cmd.args(["--raw", "--format=s16le", "--channels=1"])
            .arg(format!("--rate={rate}"))
            .arg(format!("--latency-msec={latency_ms}"))
            .arg(format!("--client-name={client}"));
        if let Some(id) = resolved.device_arg() {
            cmd.arg(format!("--device={id}"));
        }
        match self {
            Self::Playback => cmd
                .arg("--playback")
                .stdin(Stdio::piped())
                .stdout(Stdio::null()),
            Self::Microphone | Self::Monitor => cmd
                .arg("--record")
                .stdin(Stdio::null())
                .stdout(Stdio::piped()),
        };
        cmd.spawn()
            .with_context(|| format!("Opening {client} {self:?} with pacat"))
    }
}

pub(crate) async fn play_pcm(
    bytes: &[u8],
    device: Option<&str>,
    rate: u32,
    latency_ms: u32,
    client: &str,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut child = PulseStream::Playback
        .open(device, rate, latency_ms, client)
        .await?;
    let mut input = child.stdin.take().context("Missing pacat playback pipe")?;
    input
        .write_all(bytes)
        .await
        .context("Writing PCM to pacat")?;
    drop(input);
    let status = child.wait().await.context("Waiting for pacat playback")?;
    ensure!(status.success(), "pacat playback exited with {status}");
    Ok(())
}
