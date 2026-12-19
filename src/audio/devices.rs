//! Device discovery and PCM streams for PulseAudio and PipeWire-Pulse.
use anyhow::{Context, Result, ensure};
use std::time::Duration;

pub const DEFAULT_DEVICE_VALUE: &str = "default";
const MAX_DEVICE_NAME_LEN: usize = 512;

/// An enumerated microphone (input) or speaker (output) device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    /// Stable identifier passed to `pacat --device=<id>`.
    pub id: String,
    /// Human-friendly display label for UI dropdowns.
    pub label: String,
}

/// Snapshot of available microphones and speakers on the local host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioDeviceList {
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
    pub warning: Option<String>,
}

/// Outcome of resolving a configured device name against currently available devices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedDevice {
    /// No custom device requested; use system default.
    SystemDefault,
    /// Use this specific device ID/name.
    Selected(String),
    /// The saved device was not found among currently available devices;
    /// callers should log a notice and fall back to the system default.
    FallbackToDefault { requested: String },
}

impl ResolvedDevice {
    pub fn device_arg(&self) -> Option<&str> {
        match self {
            Self::Selected(id) => Some(id.as_str()),
            Self::SystemDefault | Self::FallbackToDefault { .. } => None,
        }
    }
}

/// Normalize a configured or CLI device name.
/// Empty strings and `"default"` (case-insensitive) map to `None` (system default).
pub fn normalize_device_name(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(DEFAULT_DEVICE_VALUE) {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Validate that a device name is single-line printable text of reasonable length.
pub fn validate_device_name(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    ensure!(
        trimmed.len() <= MAX_DEVICE_NAME_LEN && !trimmed.chars().any(char::is_control),
        "Audio device names must be single-line text up to {MAX_DEVICE_NAME_LEN} characters"
    );
    Ok(())
}

/// Resolve a requested device name against an optional list of available devices.
///
/// - `None`, empty, or `"default"` resolves to [`ResolvedDevice::SystemDefault`].
/// - If `available` is `Some`, matches by exact `id` first and then by `label`;
///   if the saved device is missing (e.g. unplugged), returns
///   [`ResolvedDevice::FallbackToDefault`].
/// - If `available` is `None` (enumeration unavailable), passes the requested
///   name through as [`ResolvedDevice::Selected`].
pub fn resolve_device(
    requested: Option<&str>,
    available: Option<&[AudioDevice]>,
) -> ResolvedDevice {
    let Some(name) = normalize_device_name(requested) else {
        return ResolvedDevice::SystemDefault;
    };
    let Some(devices) = available else {
        return ResolvedDevice::Selected(name);
    };
    if let Some(found) = devices
        .iter()
        .find(|d| d.id == name)
        .or_else(|| devices.iter().find(|d| d.label == name))
    {
        ResolvedDevice::Selected(found.id.clone())
    } else {
        ResolvedDevice::FallbackToDefault { requested: name }
    }
}

// PulseAudio and PipeWire's Pulse server expose the same device inventory.
// pactl returns a sink name in monitor_source on *source* rows, and a
// monitor name on sink rows. Only the former identifies a recording monitor.
#[derive(serde::Deserialize)]
struct DeviceInfo {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    monitor_source: Option<String>,
    #[serde(default)]
    properties: Properties,
}

#[derive(Default, serde::Deserialize)]
struct Properties {
    #[serde(rename = "device.class")]
    class: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Inventory {
    Sources,
    Sinks,
}

impl Inventory {
    fn parse(self, bytes: &[u8]) -> Result<Vec<AudioDevice>> {
        let rows: Vec<DeviceInfo> =
            serde_json::from_slice(bytes).context("Invalid pactl device list")?;
        let mut devices = Vec::new();
        for row in rows {
            ensure!(!row.name.trim().is_empty(), "Missing PulseAudio device ID");
            if self == Self::Sources
                && (row.properties.class.as_deref() == Some("monitor")
                    || row
                        .monitor_source
                        .as_deref()
                        .is_some_and(|s| !matches!(s, "" | "n/a")))
            {
                continue;
            }
            let label = if row.description.trim().is_empty() {
                row.name.clone()
            } else {
                row.description
            };
            devices.push(AudioDevice {
                id: row.name,
                label,
            });
        }
        Ok(devices)
    }

    pub(super) async fn list(self) -> Result<Vec<AudioDevice>> {
        let kind = match self {
            Self::Sources => "sources",
            Self::Sinks => "sinks",
        };
        let bytes = crate::process::media_output(
            crate::process::command("pactl").args(["--format=json", "list", kind]),
            Duration::from_secs(2),
        )
        .await
        .with_context(|| format!("Listing PulseAudio {kind}"))?;
        self.parse(&bytes)
            .with_context(|| format!("Reading PulseAudio {kind}"))
    }
}

pub async fn enumerate_devices() -> Result<AudioDeviceList> {
    let (inputs, outputs) = tokio::join!(Inventory::Sources.list(), Inventory::Sinks.list());
    match (inputs, outputs) {
        (Ok(inputs), Ok(outputs)) => Ok(AudioDeviceList {
            inputs,
            outputs,
            warning: None,
        }),
        (Ok(inputs), Err(error)) => Ok(AudioDeviceList {
            inputs,
            warning: Some(format!("{error:#}")),
            ..Default::default()
        }),
        (Err(error), Ok(outputs)) => Ok(AudioDeviceList {
            outputs,
            warning: Some(format!("{error:#}")),
            ..Default::default()
        }),
        (Err(sources), Err(sinks)) => Err(sources.context(format!("{sinks:#}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::PulseStream;

    #[test]
    fn normalize_device_name_treats_blank_and_default_as_system_default() {
        assert_eq!(normalize_device_name(None), None);
        assert_eq!(normalize_device_name(Some("")), None);
        assert_eq!(normalize_device_name(Some("   ")), None);
        assert_eq!(normalize_device_name(Some("default")), None);
        assert_eq!(normalize_device_name(Some("DEFAULT")), None);
        assert_eq!(normalize_device_name(Some("  Default  ")), None);
        assert_eq!(
            normalize_device_name(Some("  alsa_input.usb-Mic  ")),
            Some("alsa_input.usb-Mic".to_owned())
        );
    }

    #[test]
    fn validate_device_name_rejects_control_chars_and_oversized_strings() {
        assert!(validate_device_name("alsa_input.pci-0000_00_1f.3.analog-stereo").is_ok());
        assert!(validate_device_name("Microphone (Blue Yeti USB)").is_ok());
        assert!(validate_device_name("default").is_ok());
        assert!(validate_device_name("bad\nname").is_err());
        assert!(validate_device_name("bad\0name").is_err());
        assert!(validate_device_name(&"a".repeat(MAX_DEVICE_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn inventory_uses_monitor_metadata_and_preserves_labels() -> Result<()> {
        let rows = br#"[
            {"name":"monitor-without-suffix","monitor_source":"speaker"},
            {"name":"other","properties":{"device.class":"monitor"}},
            {"name":"real.monitor","description":"USB Mic","monitor_source":""},
            {"name":"headset","monitor_source":null}
        ]"#;
        assert_eq!(
            Inventory::Sources.parse(rows)?,
            vec![
                AudioDevice {
                    id: "real.monitor".into(),
                    label: "USB Mic".into()
                },
                AudioDevice {
                    id: "headset".into(),
                    label: "headset".into()
                },
            ]
        );
        assert_eq!(
            Inventory::Sinks
                .parse(br#"[{"name":"speaker","monitor_source":"speaker.monitor"}]"#)?[0]
                .id,
            "speaker"
        );
        assert!(Inventory::Sources.parse(b"not json").is_err());
        assert!(
            Inventory::Sources
                .parse(br#"[{"description":"Unknown"}]"#)
                .is_err()
        );
        assert!(Inventory::Sources.parse(b"[]")?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn system_audio_cannot_be_redirected_to_a_microphone() {
        assert_eq!(
            PulseStream::Monitor.resolve(Some("mic")).await.device_arg(),
            Some("@DEFAULT_MONITOR@")
        );
        assert_eq!(
            PulseStream::Microphone.resolve(None).await,
            ResolvedDevice::SystemDefault
        );
    }

    #[test]
    fn resolve_device_falls_back_to_default_when_saved_device_is_unplugged() {
        let available = vec![
            AudioDevice {
                id: "alsa_input.builtin".into(),
                label: "Built-in Mic".into(),
            },
            AudioDevice {
                id: "alsa_input.usb".into(),
                label: "Blue Yeti".into(),
            },
        ];

        assert_eq!(
            resolve_device(None, Some(&available)),
            ResolvedDevice::SystemDefault
        );
        assert_eq!(
            resolve_device(Some("default"), Some(&available)),
            ResolvedDevice::SystemDefault
        );
        assert_eq!(
            resolve_device(Some("alsa_input.usb"), Some(&available)),
            ResolvedDevice::Selected("alsa_input.usb".into())
        );
        assert_eq!(
            resolve_device(Some("Blue Yeti"), Some(&available)),
            ResolvedDevice::Selected("alsa_input.usb".into())
        );

        let missing = resolve_device(Some("alsa_input.unplugged_headset"), Some(&available));
        assert_eq!(
            missing,
            ResolvedDevice::FallbackToDefault {
                requested: "alsa_input.unplugged_headset".into()
            }
        );
        assert_eq!(missing.device_arg(), None);

        // When enumeration is unavailable (e.g. pactl missing), pass through configured name.
        assert_eq!(
            resolve_device(Some("alsa_input.custom"), None),
            ResolvedDevice::Selected("alsa_input.custom".into())
        );
    }
}
