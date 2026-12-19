//! Subprocesses with explicit shutdown policies.
use std::{env, ffi::OsStr, path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

use crate::{backend::wayland::InputReply, options::executable};

pub fn sibling(name: &str) -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let file_name = format!("{name}{}", env::consts::EXE_SUFFIX);
    let path = exe.with_file_name(&file_name);
    if path.metadata().is_ok_and(|m| {
        use std::os::unix::fs::PermissionsExt;
        m.is_file() && m.permissions().mode() & 0o111 != 0
    }) {
        return Ok(path);
    }
    executable(name)
        .with_context(|| format!("Missing {file_name}. Build with cargo build --release --bins"))
}

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .envs(crate::environment::get().child_variables())
        .stdin(Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

    cmd
}

pub fn isolate_process_group(cmd: &mut Command) -> &mut Command {
    cmd.process_group(0)
}

pub async fn output(cmd: &mut Command, limit: Duration) -> Result<Vec<u8>> {
    checked_output(cmd, limit, false).await
}

/// Only for capture and inventory tools. Input helpers can echo private text
/// on stderr and must use `output` instead.
pub(crate) async fn media_output(cmd: &mut Command, limit: Duration) -> Result<Vec<u8>> {
    checked_output(cmd, limit, true).await
}

async fn checked_output(cmd: &mut Command, limit: Duration, diagnostic: bool) -> Result<Vec<u8>> {
    let name = cmd.as_std().get_program().to_string_lossy().into_owned();
    let result = timeout(limit, cmd.output())
        .await
        .with_context(|| format!("{name} timed out"))?
        .with_context(|| format!("Starting {name}"))?;
    if !result.status.success() {
        let message = format!("{name} exited with {}", result.status);
        if diagnostic {
            let stderr = String::from_utf8_lossy(&result.stderr);
            if let Some(line) = stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
                return Err(
                    anyhow::Error::msg(line.chars().take(512).collect::<String>()).context(message),
                );
            }
        }
        anyhow::bail!(message);
    }
    Ok(result.stdout)
}

pub async fn run(program: &str, args: &[&str]) -> Result<String> {
    let bytes = output(command(program).args(args), Duration::from_secs(3)).await?;
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

pub struct Worker {
    pub child: Child,
    pub writer: Option<ChildStdin>,
    pub reader: Lines<BufReader<ChildStdout>>,
}

impl Worker {
    pub fn media() -> Result<Self> {
        let mut cmd = command(sibling("waterfall-rtc")?);
        // The RTC worker emits only structured diagnostics here. Its media
        // subprocesses still have their own stderr disconnected.
        cmd.stderr(Stdio::inherit());
        Self::spawn(cmd, "waterfall-rtc")
    }

    pub fn wayland(output: Option<&str>) -> Result<Self> {
        let mut cmd = command(sibling("waterfall-wayland")?);
        if let Some(name) = output {
            cmd.args(["--output", name]);
        }
        // EOF gives the virtual devices a chance to release pending presses.
        cmd.kill_on_drop(false);
        Self::spawn(cmd, "waterfall-wayland")
    }

    fn spawn(mut cmd: Command, name: &str) -> Result<Self> {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        isolate_process_group(&mut cmd);
        let mut child = cmd.spawn().with_context(|| format!("Starting {name}"))?;
        let writer = child.stdin.take();
        let reader = BufReader::new(child.stdout.take().context("Missing worker output")?).lines();
        Ok(Self {
            child,
            writer,
            reader,
        })
    }

    pub fn stdin(&mut self) -> Result<&mut ChildStdin> {
        self.writer.as_mut().context("Worker stdin closed")
    }

    pub async fn expect(&mut self, expected: InputReply) -> Result<()> {
        let line = timeout(Duration::from_secs(2), self.reader.next_line())
            .await
            .context("Wayland input timed out")??;
        let line = line.context("Wayland input worker closed")?;
        let reply =
            crate::protocol::decode(line.as_bytes()).context("Decoding Wayland input reply")?;
        if let InputReply::Failed(message) = reply {
            anyhow::bail!("Wayland input failed: {message}");
        }
        ensure!(reply == expected, "Unexpected Wayland input reply");
        Ok(())
    }

    pub async fn input(&mut self, event: serde_json::Value) -> Result<()> {
        timeout(
            Duration::from_secs(2),
            self.stdin()?.write_all(format!("{event}\n").as_bytes()),
        )
        .await??;
        self.expect(InputReply::Applied).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_media_errors_preserve_tool_diagnostics() {
        for diagnostic in [false, true] {
            let mut cmd = command("sh");
            cmd.args(["-c", "echo 'format disabled' >&2; echo hidden >&2; exit 1"]);
            let error = checked_output(&mut cmd, Duration::from_secs(2), diagnostic)
                .await
                .unwrap_err();
            let report = format!("{error:#}");
            assert_eq!(report.contains("format disabled"), diagnostic);
            assert!(!report.contains("hidden"));
        }
    }
}
