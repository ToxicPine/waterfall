//! The credential-free media worker and parent share this private wire format.
//! The first parent packet configures audio. Only an answer may follow an offer.
use crate::protocol::ice::IceState;
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    pub report_voice: bool,
    pub mic: bool,
    pub system_audio: bool,
    pub play: bool,
    pub mic_device: Option<String>,
    pub speaker_device: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Signaling {
    Answer { sdp: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Control {
    DcSend { event: super::ClientEvent },
    Mic { enabled: bool },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerEvent {
    Offer {
        sdp: String,
    },
    Fatal {
        message: String,
    },
    IceState {
        state: IceState,
    },
    Log {
        message: String,
    },
    DcOpen,
    DcClosed,
    DcRecv {
        raw: String,
    },
    VoiceActivity,
    MicLevel {
        level: f64,
    },
    Stats {
        #[serde(rename = "final")]
        done: bool,
        audio_tx: u64,
        audio_rx: u64,
        tx_peak: u64,
        rx_peak: u64,
        rx_samples: u64,
    },
}
