//! Wire errors must never retain response bodies, model arguments or SDP.
use anyhow::Result;
use serde::de::DeserializeOwned;

#[derive(Debug)]
pub(crate) struct InvalidPayload {
    pub path: String,
    pub category: serde_json::error::Category,
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for InvalidPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Invalid JSON at {} ({:?}, line {}, column {})",
            self.path, self.category, self.line, self.column
        )
    }
}
impl std::error::Error for InvalidPayload {}

impl InvalidPayload {
    fn at(path: String, source: &serde_json::Error) -> Self {
        Self {
            path,
            category: source.classify(),
            line: source.line(),
            column: source.column(),
        }
    }
}

pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T> {
    let mut reader = serde_json::Deserializer::from_slice(payload);
    let value = serde_path_to_error::deserialize(&mut reader).map_err(|err| {
        // Map keys and enum variants are supplied by the peer. Report only
        // schema field names from a static allowlist and numeric indices.
        use serde_path_to_error::Segment;
        let mut path = String::from("$");
        for segment in err.path() {
            match segment {
                Segment::Seq { index } => path.push_str(&format!("[{index}]")),
                Segment::Map { key }
                    if matches!(
                        key.as_str(),
                        "transport"
                            | "type"
                            | "sdp"
                            | "dcid"
                            | "item"
                            | "response"
                            | "output"
                            | "arguments"
                            | "memory"
                            | "text"
                            | "status"
                            | "updates"
                            | "command"
                            | "command_id"
                            | "op"
                            | "kind"
                            | "event"
                            | "raw"
                            | "level"
                            | "state"
                            | "error"
                            | "code"
                    ) =>
                {
                    path.push('.');
                    path.push_str(key);
                }
                _ => path.push_str(".*"),
            }
        }
        InvalidPayload::at(path, err.inner())
    })?;
    reader
        .end()
        .map_err(|e| InvalidPayload::at("$".into(), &e))?;
    Ok(value)
}
