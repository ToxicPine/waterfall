//! ChatGPT's desktop session envelope. The public Live endpoint has a
//! different session contract and does not negotiate a data channel ID.
use crate::config::ReasoningEffort;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use webrtc::sdp::description::session::SessionDescription;

pub const DATA_CHANNEL_ID: u16 = 0;
const MAX_SDP: usize = 1024 * 1024;

#[derive(Serialize)]
pub struct SessionSpec {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    computer: Computer,
    pub context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) state_snapshot: Option<crate::tasks::Snapshot>,
}

#[derive(Serialize)]
struct Computer {
    platform: &'static str,
    command_extensions: [&'static str; 1],
    reasoning_effort: ReasoningEffort,
    timing: Timing,
    #[serde(skip_serializing_if = "Option::is_none")]
    drawing: Option<Drawing>,
}

#[derive(Serialize)]
struct Timing {
    sleep_mode: &'static str,
    client_monotonic: bool,
    client_action_freshness: bool,
}

#[derive(Serialize)]
struct Drawing {
    supported: [&'static str; 2],
}

impl SessionSpec {
    pub(super) fn new(
        context: String,
        model: Option<&str>,
        effort: ReasoningEffort,
        ink: bool,
    ) -> Self {
        Self {
            kind: "skydive",
            model: model.filter(|id| !id.is_empty()).map(str::to_owned),
            computer: Computer {
                // Wire compatibility identifier. The context describes Linux.
                platform: "macos",
                command_extensions: ["hangup"],
                reasoning_effort: effort,
                timing: Timing {
                    sleep_mode: "relative",
                    client_monotonic: true,
                    client_action_freshness: true,
                },
                drawing: ink.then_some(Drawing {
                    supported: ["ink", "annotations.clear"],
                }),
            },
            context,
            state_snapshot: None,
        }
    }
}

#[derive(Serialize)]
pub(super) struct Request<'a> {
    pub session: SessionSpec,
    pub transport: Offer<'a>,
}

#[derive(Serialize)]
pub(super) struct Offer<'a> {
    #[serde(rename = "type")]
    kind: Transport,
    dcid: u16,
    sdp: &'a str,
}

#[derive(Serialize, Deserialize, Default)]
enum Transport {
    #[default]
    #[serde(rename = "webrtc")]
    WebRtc,
}

impl<'a> Offer<'a> {
    pub fn parse(sdp: &'a str) -> Result<Self> {
        validate(sdp)?;
        Ok(Self {
            kind: Transport::WebRtc,
            dcid: DATA_CHANNEL_ID,
            sdp,
        })
    }
}

#[derive(Deserialize)]
struct Reply {
    session: Option<crate::tasks::Created>,
    transport: Answer,
}

#[derive(Deserialize)]
struct Answer {
    // Older answers contain only the SDP. If echoed, both fields must match.
    #[serde(default, rename = "type")]
    _kind: Transport,
    #[serde(default)]
    dcid: u16,
    sdp: String,
}

fn validate(sdp: &str) -> Result<SessionDescription> {
    ensure!(
        (1..=MAX_SDP).contains(&sdp.len()) && !sdp.contains('\0'),
        "Invalid SDP size or encoding"
    );
    // SDP parser errors can embed the offending line (including ICE credentials).
    let parsed = SessionDescription::unmarshal(&mut std::io::Cursor::new(sdp.as_bytes()))
        .map_err(|_| anyhow::anyhow!("Invalid WebRTC session description"))?;
    ensure!(
        parsed
            .media_descriptions
            .iter()
            .any(|media| media.media_name.media == "application"
                && media
                    .media_name
                    .protos
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case("SCTP"))),
        "Missing WebRTC data channel"
    );
    Ok(parsed)
}

// Log only known media names and direction attributes. Never include ICE
// candidates, arbitrary attribute values, session IDs or track labels.
fn directions(description: &SessionDescription) -> Value {
    let mut directions = serde_json::Map::new();
    let mut audio = false;
    for media in &description.media_descriptions {
        let name = match media.media_name.media.as_str() {
            "audio" if audio => "system_audio",
            "audio" => {
                audio = true;
                "audio"
            }
            "video" => "video",
            _ => continue,
        };
        if let Some(direction) = ["sendrecv", "sendonly", "recvonly", "inactive"]
            .into_iter()
            .find(|key| media.attribute(key).is_some())
        {
            directions.insert(name.into(), Value::from(direction));
        }
    }
    Value::Object(directions)
}

fn parse_answer(body: &[u8]) -> Result<(String, Value, Option<String>)> {
    let Reply {
        transport: answer,
        session,
    } = super::decode(body).context("Invalid WebRTC answer")?;
    ensure!(
        answer.dcid == DATA_CHANNEL_ID,
        "Unexpected WebRTC data channel"
    );
    let description = validate(&answer.sdp)?;
    Ok((answer.sdp, directions(&description), session.map(|s| s.id)))
}

pub(super) async fn read_answer(
    mut reply: reqwest::Response,
) -> Result<(String, Value, Option<String>)> {
    let mut body = Vec::new();
    while let Some(chunk) = reply
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("Reading WebRTC answer")?
    {
        ensure!(
            body.len() + chunk.len() <= 2 * MAX_SDP,
            "WebRTC answer too large"
        );
        body.extend_from_slice(&chunk);
    }
    parse_answer(&body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SDP: &str = concat!(
        "v=0\r\no=- 7 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n",
        "c=IN IP4 0.0.0.0\r\na=sctp-port:5000\r\n"
    );

    #[test]
    fn data_channel_offer_and_both_answer_forms() -> Result<()> {
        let offer = json!(Offer::parse(SDP)?);
        assert_eq!(offer, json!({"type":"webrtc","dcid":0,"sdp":SDP}));
        for transport in [offer, json!({"sdp":SDP,"extension":true})] {
            assert_eq!(
                parse_answer(&serde_json::to_vec(&json!({"transport":transport}))?)?.0,
                SDP
            );
        }
        Ok(())
    }

    #[test]
    fn log_directions_without_identifiers() -> Result<()> {
        let sdp = format!(
            "{SDP}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=inactive\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=recvonly\r\na=ice-pwd:private\r\n"
        );
        assert_eq!(
            directions(&validate(&sdp)?),
            json!({"audio":"sendrecv","system_audio":"inactive","video":"recvonly"})
        );
        Ok(())
    }

    #[test]
    fn reject_malformed_or_incompatible_negotiation_without_echoing_sdp() {
        for transport in [
            json!({"type":"other","sdp":SDP}),
            json!({"dcid":1,"sdp":SDP}),
            json!({"dcid":null,"sdp":SDP}),
            json!({"sdp":"private-ice-password"}),
            json!({"sdp":SDP.split("m=").next().unwrap()}),
            json!({"sdp":""}),
            json!({"sdp":42}),
            json!({}),
        ] {
            let err =
                parse_answer(json!({"transport":transport}).to_string().as_bytes()).unwrap_err();
            assert!(!format!("{err:#}").contains("private-ice-password"));
        }
        assert!(Offer::parse(&"x".repeat(MAX_SDP + 1)).is_err());
    }
}
