//! Fetch only official, stable releases. Never forward session credentials to
//! GitHub or accept a download URL supplied by release notes.
use anyhow::{Context, Result, ensure};
use reqwest::Client;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt, BufWriter},
};

const LATEST: &str = "https://api.github.com/repos/ToxicPine/waterfall/releases/latest";
const MAX_IMAGE: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    prerelease: bool,
    draft: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Clone)]
pub(in crate::desktop) struct Update {
    pub version: Version,
    url: String,
    size: u64,
    digest: String,
    delta: bool,
}

impl Release {
    fn select(self, current: &Version, arch: &str) -> Result<Option<Update>> {
        let version = Version::parse(
            self.tag_name
                .strip_prefix('v')
                .context("Missing version tag")?,
        )?;
        if self.prerelease
            || self.draft
            || !version.pre.is_empty()
            || !version.cmp_precedence(current).is_gt()
        {
            return Ok(None);
        }
        let name = format!("Waterfall-{version}-{arch}.AppImage");
        let asset = self
            .assets
            .iter()
            .find(|a| a.name == name)
            .context("Missing AppImage for this CPU")?;
        ensure!(
            (1..=MAX_IMAGE).contains(&asset.size),
            "Invalid AppImage size"
        );
        let digest = asset
            .digest
            .as_deref()
            .and_then(|s| s.strip_prefix("sha256:"))
            .context("Missing SHA-256 digest")?;
        ensure!(
            digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
            "Invalid SHA-256 digest"
        );
        let sidecar = format!("{name}.zsync");
        Ok(Some(Update {
            url: format!(
                "{}/releases/download/v{version}/{name}",
                env!("CARGO_PKG_REPOSITORY")
            ),
            version,
            size: asset.size,
            digest: digest.to_owned(),
            delta: self.assets.iter().any(|a| a.name == sidecar),
        }))
    }
}

fn client(timeout: Duration) -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("Waterfall/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()?)
}

pub(super) async fn check() -> Result<Option<Update>> {
    let release: Release = client(Duration::from_secs(20))?
        .get(LATEST)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    release.select(
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
        std::env::consts::ARCH,
    )
}

impl Update {
    async fn verify(&self, path: &Path) -> Result<()> {
        let mut file = fs::File::open(path).await?;
        ensure!(
            file.metadata().await?.len() == self.size,
            "Unexpected AppImage size"
        );
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 256 * 1024];
        loop {
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        self.check_digest(hash)
    }

    fn check_digest(&self, hash: Sha256) -> Result<()> {
        ensure!(
            format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&self.digest),
            "AppImage checksum mismatch"
        );
        Ok(())
    }

    async fn delta(&self, image: &Path, tool: &Path, path: &Path) -> Result<()> {
        let mut cmd = crate::process::command(tool);
        cmd.current_dir(path.parent().unwrap())
            .arg("-q")
            .arg("--force-update")
            .arg("-i")
            .arg(image)
            .arg("-o")
            .arg(path)
            .arg("-u")
            .arg(&self.url)
            .arg(format!("{}.zsync", self.url));
        crate::process::output(&mut cmd, Duration::from_secs(300)).await?;
        self.verify(path).await
    }

    async fn full(&self, client: &Client, path: &Path) -> Result<()> {
        let mut response = client.get(&self.url).send().await?.error_for_status()?;
        let mut output = BufWriter::with_capacity(256 * 1024, fs::File::create_new(path).await?);
        let mut remaining = self.size;
        let mut hash = Sha256::new();
        while let Some(bytes) = response.chunk().await? {
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .context("Oversized AppImage")?;
            hash.update(&bytes);
            output.write_all(&bytes).await?;
        }
        ensure!(remaining == 0, "Incomplete AppImage");
        self.check_digest(hash)?;
        output.flush().await?;
        Ok(())
    }

    pub(super) async fn download(&self) -> Result<PathBuf> {
        let image = crate::environment::get()
            .appimage
            .as_ref()
            .context("Missing AppImage")?;
        let dir = image
            .update_dir
            .as_deref()
            .context("Missing update directory")?;
        self.stage(dir, &image.path, Some(&image.root.join("zsync2")))
            .await
    }

    async fn stage(&self, dir: &Path, image: &Path, tool: Option<&Path>) -> Result<PathBuf> {
        self.stage_with(&client(Duration::from_secs(900))?, dir, image, tool)
            .await
    }

    async fn stage_with(
        &self,
        client: &Client,
        dir: &Path,
        image: &Path,
        tool: Option<&Path>,
    ) -> Result<PathBuf> {
        // Never expose a partial file to AppRun. A failed or interrupted delta
        // can leave auxiliary files, so isolate each attempt.
        let scratch = tempfile::tempdir_in(dir)?;
        let delta = scratch.path().join("delta");
        let path = if self.delta
            && let Some(tool) = tool
            && self.delta(image, tool, &delta).await.is_ok()
        {
            delta
        } else {
            let full = scratch.path().join("full");
            self.full(client, &full).await?;
            full
        };
        fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).await?;
        let ready = dir.join("ready");
        fs::rename(path, &ready).await?;
        Ok(ready)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release() -> Release {
        let name = "Waterfall-0.10.0-aarch64.AppImage";
        Release {
            tag_name: "v0.10.0".into(),
            prerelease: false,
            draft: false,
            assets: vec![
                Asset {
                    name: name.into(),
                    size: 4,
                    digest: Some(format!("sha256:{:x}", Sha256::digest(b"test"))),
                },
                Asset {
                    name: format!("{name}.zsync"),
                    size: 1,
                    digest: None,
                },
            ],
        }
    }

    #[test]
    fn only_newer_stable_releases_for_this_cpu_are_offered() -> Result<()> {
        let old = Version::new(0, 9, 0);
        let new = Version::new(0, 10, 0);
        assert!(release().select(&old, "aarch64")?.unwrap().delta);
        assert!(release().select(&old, "x86_64").is_err());
        assert!(release().select(&new, "aarch64")?.is_none());
        assert!(
            release()
                .select(&Version::new(1, 0, 0), "aarch64")?
                .is_none()
        );
        let mut preview = release();
        preview.tag_name = "v0.10.0-beta.1".into();
        assert!(preview.select(&old, "aarch64")?.is_none());
        let mut unverified = release();
        unverified.assets[0].digest = None;
        assert!(unverified.select(&old, "aarch64").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn only_verified_images_can_be_staged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let seed = dir.path().join("seed");
        let tool = dir.path().join("delta-tool");
        let mut update = release()
            .select(&Version::new(0, 1, 0), "aarch64")?
            .unwrap();
        // A broken delta helper must fail locally, never fetch a real release.
        update.url = "http://127.0.0.1:1/unused".into();
        fs::write(&seed, b"bad").await?;
        assert!(update.verify(&seed).await.is_err());
        fs::write(&seed, b"fake").await?;
        assert!(update.verify(&seed).await.is_err());
        fs::write(&seed, b"test").await?;
        fs::write(&tool, "#!/bin/sh\ncp \"$4\" \"$6\"\n").await?;
        fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).await?;
        let ready = update.stage(dir.path(), &seed, Some(&tool)).await?;
        assert_eq!(fs::read(&ready).await?, b"test");
        assert_eq!(fs::read(&seed).await?, b"test");
        assert!(!dir.path().join("restart").exists());
        Ok(())
    }

    #[tokio::test]
    async fn failed_delta_falls_back_and_corrupt_downloads_never_become_ready() -> Result<()> {
        use axum::{Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/image", listener.local_addr()?);
        let routes = Router::new().route("/image", get(|| async { "test" }));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let dir = tempfile::tempdir()?;
        let client = Client::builder().no_proxy().build()?;
        let mut update = release()
            .select(&Version::new(0, 1, 0), "aarch64")?
            .unwrap();
        update.url = url;
        let seed = dir.path().join("installed");
        fs::write(&seed, b"original").await?;
        let missing = dir.path().join("missing");
        let ready = update
            .stage_with(&client, dir.path(), &seed, Some(&missing))
            .await?;
        assert_eq!(fs::read(&ready).await?, b"test");
        fs::remove_file(&ready).await?;
        for size in [3, 5] {
            update.size = size;
            assert!(
                update
                    .stage_with(&client, dir.path(), &seed, None)
                    .await
                    .is_err()
            );
            assert!(!ready.exists());
        }
        update.size = 4;
        update.digest = "0".repeat(64);
        assert!(
            update
                .stage_with(&client, dir.path(), &seed, None)
                .await
                .is_err()
        );
        assert!(!ready.exists());
        assert_eq!(fs::read(&seed).await?, b"original");
        server.abort();
        Ok(())
    }
}
