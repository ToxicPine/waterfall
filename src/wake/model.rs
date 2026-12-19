//! Wake detection uses one explicit set of local files. No discovery or download.
use std::{fmt, path::PathBuf};

use anyhow::{Context, Result, ensure};

const KEYS: [&str; 4] = [
    "WATERFALL_WAKE_ENCODER",
    "WATERFALL_WAKE_DECODER",
    "WATERFALL_WAKE_JOINER",
    "WATERFALL_WAKE_TOKENIZER",
];

#[derive(Debug)]
pub(crate) struct ModelFiles {
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joiner: PathBuf,
    pub tokenizer: PathBuf,
}

#[derive(Clone, Debug)]
pub(crate) struct MissingAssets(Vec<&'static str>);

impl MissingAssets {
    pub fn unconfigured(&self) -> bool {
        self.0.len() == KEYS.len()
    }
}

impl fmt::Display for MissingAssets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Set {} to local wake model files and restart Waterfall",
            self.0.join(", ")
        )
    }
}

impl std::error::Error for MissingAssets {}

impl ModelFiles {
    // Resolve the group once at startup, without touching files for a disabled listener.
    pub fn from_paths(
        path: impl Fn(&'static str) -> Option<PathBuf>,
    ) -> Result<Self, MissingAssets> {
        let paths = KEYS.map(path);
        let [Some(encoder), Some(decoder), Some(joiner), Some(tokenizer)] = paths else {
            let missing = KEYS
                .into_iter()
                .zip(paths)
                .filter_map(|(key, path)| path.is_none().then_some(key))
                .collect();
            return Err(MissingAssets(missing));
        };
        Ok(Self {
            encoder,
            decoder,
            joiner,
            tokenizer,
        })
    }

    // Files can be provisioned or removed while Waterfall is running.
    pub fn check(&self) -> Result<()> {
        for (key, file) in
            KEYS.into_iter()
                .zip([&self.encoder, &self.decoder, &self.joiner, &self.tokenizer])
        {
            let metadata = file.metadata().with_context(|| format!("Checking {key}"))?;
            ensure!(
                metadata.is_file() && metadata.len() > 0,
                "{key} must point to a nonempty file"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arbitrary_paths_are_used_exactly_as_supplied() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let files = ModelFiles::from_paths(|key| Some(dir.path().join(key)))?;
        let error = files.check().unwrap_err();
        assert_eq!(
            crate::failure::io_kind(&error),
            Some(std::io::ErrorKind::NotFound)
        );
        assert!(error.to_string().contains("WATERFALL_WAKE_ENCODER"));
        for key in KEYS {
            std::fs::write(dir.path().join(key), b"stub")?;
        }
        files.check()?;
        std::fs::write(&files.tokenizer, [])?;
        assert!(
            files
                .check()
                .unwrap_err()
                .to_string()
                .contains("WATERFALL_WAKE_TOKENIZER")
        );
        Ok(())
    }
}
