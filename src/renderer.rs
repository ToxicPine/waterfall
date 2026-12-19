//! Keep rendering and platform overlay handles on one dedicated thread.
//! Acknowledge requests after the overlay commits the change.
use std::{thread, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::ink::View;
use crate::{backend::wayland::overlay::OutputTarget, ink::Tone, protocol::Screen};

/// Keep safety events distinct from labels and confirmation prompts even when
/// they have the same tone or an empty message.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StatusKind {
    Message(Tone),
    SafetyCheck,
    SafetyBlocked,
    SafetyFinished,
}

impl StatusKind {
    pub fn tone(self) -> Tone {
        match self {
            Self::Message(tone) => tone,
            Self::SafetyCheck => Tone::Warning,
            Self::SafetyBlocked => Tone::Error,
            Self::SafetyFinished => Tone::Info,
        }
    }
}
pub(crate) enum Request {
    Apply(Value, oneshot::Sender<Result<()>>),
    Status(String, StatusKind, oneshot::Sender<Result<()>>),
    Visible(bool, oneshot::Sender<Result<()>>),
    Reset(oneshot::Sender<Result<()>>),
    Typewriter(bool, oneshot::Sender<Result<()>>),
}

#[derive(Clone)]
pub struct Renderer {
    send: mpsc::Sender<Request>,
}

impl Renderer {
    pub(crate) fn is_closed(&self) -> bool {
        self.send.is_closed()
    }

    pub(crate) fn channel() -> (Self, mpsc::Receiver<Request>) {
        let (send, requests) = mpsc::channel(8);
        (Self { send }, requests)
    }

    #[cfg(test)]
    pub(crate) fn recording() -> (Self, mpsc::UnboundedReceiver<Value>) {
        let (renderer, mut requests) = Self::channel();
        let (record, recorded) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                let reply = match request {
                    Request::Apply(cmd, reply) => {
                        let _ = record.send(cmd);
                        reply
                    }
                    Request::Status(_, _, reply)
                    | Request::Reset(reply)
                    | Request::Visible(_, reply)
                    | Request::Typewriter(_, reply) => reply,
                };
                let _ = reply.send(Ok(()));
            }
        });
        (renderer, recorded)
    }

    pub(crate) async fn x11(
        desktop: std::sync::Arc<crate::backend::x11::Desktop>,
        opts: &crate::options::Options,
    ) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let bounds = desktop.layout.bounds;
        let offset = (bounds.x, bounds.y);
        let size = bounds.size();
        let screen = desktop.layout.screen;
        let runtime = Handle::current();
        let mic = opts.mic();
        let (started, ready) = oneshot::channel();
        thread::Builder::new()
            .name("x11-overlay".into())
            .spawn(
                move || match crate::backend::x11::overlay::X11Overlay::open(offset, size) {
                    Ok(mut overlay) => {
                        overlay.attach(desktop, mic);
                        if started.send(Ok(())).is_ok() {
                            overlay.run(screen, requests, runtime);
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                },
            )?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("X11 overlay startup timed out")???;
        Ok(renderer)
    }

    pub async fn wayland(
        screen: Screen,
        target: Option<OutputTarget>,
        typewriter: bool,
    ) -> Result<Self> {
        Self::wayland_view(screen, target, None, typewriter).await
    }

    /// One layer surface per output, each showing its part of the shared video.
    pub async fn wayland_outputs(
        screen: Screen,
        outputs: Vec<(String, View)>,
        typewriter: bool,
    ) -> Result<Self> {
        anyhow::ensure!(!outputs.is_empty(), "No Wayland outputs to share");
        let mut children = Vec::with_capacity(outputs.len());
        for (name, view) in outputs {
            children.push(
                Self::wayland_view(
                    screen,
                    Some(OutputTarget::Name(name.clone())),
                    Some(view),
                    typewriter,
                )
                .await
                .with_context(|| format!("Overlay on {name}"))?,
            );
        }
        Ok(Self::fan_out(children))
    }

    fn fan_out(children: Vec<Self>) -> Self {
        use futures_util::future::{select_all, try_join_all};

        let (renderer, mut requests) = Self::channel();
        tokio::spawn(async move {
            loop {
                let request = tokio::select! {
                    request = requests.recv() => request,
                    _ = select_all(children.iter().map(|c| Box::pin(c.send.closed()))) => None,
                };
                let Some(request) = request else { break };
                match request {
                    Request::Apply(cmd, reply) => {
                        let results = try_join_all(children.iter().map(|c| c.apply(&cmd))).await;
                        let _ = reply.send(results.map(drop));
                    }
                    Request::Status(text, tone, reply) => {
                        let results =
                            try_join_all(children.iter().map(|c| c.display_status(&text, tone)))
                                .await;
                        let _ = reply.send(results.map(drop));
                    }

                    Request::Typewriter(enabled, reply) => {
                        let results =
                            try_join_all(children.iter().map(|c| c.set_typewriter(enabled))).await;
                        let _ = reply.send(results.map(drop));
                    }
                    Request::Visible(visible, reply) => {
                        let results =
                            try_join_all(children.iter().map(|c| c.set_visible(visible))).await;
                        let _ = reply.send(results.map(drop));
                    }
                    Request::Reset(reply) => {
                        let results = try_join_all(children.iter().map(Self::reset)).await;
                        let _ = reply.send(results.map(drop));
                    }
                }
            }
        });
        renderer
    }

    async fn wayland_view(
        screen: Screen,
        target: Option<OutputTarget>,
        view: Option<View>,
        typewriter: bool,
    ) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(move || {
                match crate::backend::wayland::overlay::Overlay::open(
                    screen,
                    target.as_ref(),
                    view,
                    true,
                    typewriter,
                ) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(requests))
                        {
                            crate::failure::report("rendering overlay", None, &e);
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Overlay startup timed out")???;
        Ok(renderer)
    }

    pub async fn gnome_dbus(screen: Screen, rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("gnome-overlay".into())
            .spawn(move || {
                match runtime.block_on(crate::backend::wayland::gnome::GnomeOverlay::open(
                    screen, rect,
                )) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(requests))
                        {
                            crate::failure::report("rendering overlay", None, &e);
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("GNOME overlay startup timed out")???;
        Ok(renderer)
    }

    async fn request<T>(
        &self,
        message: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        timeout(Duration::from_secs(3), async {
            let (reply, wait) = oneshot::channel();
            if self.send.send(message(reply)).await.is_err() {
                bail!("Renderer unavailable");
            }
            wait.await.context("Renderer closed")?
        })
        .await
        .context("Renderer timed out")?
    }

    pub async fn apply(&self, cmd: &Value) -> Result<()> {
        self.request(|reply| Request::Apply(cmd.clone(), reply))
            .await
    }

    pub async fn status(&self, text: &str, tone: Tone) -> Result<()> {
        self.display_status(text, StatusKind::Message(tone)).await
    }
    pub(crate) async fn display_status(&self, text: &str, kind: StatusKind) -> Result<()> {
        self.request(|reply| Request::Status(text.to_owned(), kind, reply))
            .await
    }

    pub async fn set_visible(&self, visible: bool) -> Result<()> {
        self.request(|reply| Request::Visible(visible, reply)).await
    }

    pub async fn set_typewriter(&self, enabled: bool) -> Result<()> {
        self.request(|reply| Request::Typewriter(enabled, reply))
            .await
    }

    pub async fn reset(&self) -> Result<()> {
        self.request(Request::Reset).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child() -> (Renderer, tokio::task::JoinHandle<usize>) {
        let (renderer, mut requests) = Renderer::channel();
        let served = tokio::spawn(async move {
            let mut served = 0;
            while let Some(request) = requests.recv().await {
                served += 1;
                match request {
                    Request::Apply(_, reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    Request::Typewriter(enabled, reply) => {
                        assert!(enabled);
                        let _ = reply.send(Ok(()));
                    }
                    Request::Reset(reply) => {
                        return served + usize::from(reply.send(Ok(())).is_ok());
                    }
                    _ => {}
                }
            }
            served
        });
        (renderer, served)
    }

    #[tokio::test]
    async fn fan_out_reaches_every_output_and_closes_with_any_of_them() -> Result<()> {
        let (a, a_served) = child();
        let (b, b_served) = child();
        let renderer = Renderer::fan_out(vec![a, b]);
        renderer.apply(&serde_json::json!({})).await?;
        renderer.set_typewriter(true).await?;
        renderer.reset().await?;
        assert_eq!((a_served.await?, b_served.await?), (4, 4));
        timeout(Duration::from_secs(1), renderer.send.closed()).await?;
        Ok(())
    }
}
