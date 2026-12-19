use super::*;
use crate::wake::{Chime, WakeEvent, WakeHandle, WakeKind, WakePhase};
impl Desktop {
    pub(super) fn chime(&self, chime: Chime) {
        if self.opts.wake_config().chimes {
            crate::wake::play_chime(chime, self.opts.speaker_device());
        }
    }
    pub(super) fn set_wake_phase(&self) {
        if let Some(wake) = &self.wake {
            wake.set_phase(if self.state.run().is_some() {
                WakePhase::Active
            } else {
                WakePhase::Standby
            });
        }
    }
    pub(super) fn restart_wake(&mut self, sender: &ComponentSender<Self>) {
        self.wake_epoch += 1;
        let epoch = self.wake_epoch;
        self.listening = false;
        if let Some(old) = self.wake.take() {
            relm4::spawn(old.stop());
        }
        if !self.state.signed_in() || self.state.blocked() || !self.opts.wake_word_enabled() {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let wake = WakeHandle::start(
            self.opts.wake_config(),
            self.opts.mic_device(),
            WakePhase::Standby,
            tx,
        );
        match wake {
            Ok(wake) => self.wake = Some(wake),
            Err(error) => {
                self.fail(tr("Wake detection unavailable"), error);
                return;
            }
        }
        self.set_wake_phase();
        sender.command(move |input, shutdown| {
            shutdown
                .register(async move {
                    while let Some(event) = rx.recv().await {
                        if input.send(Msg::Wake(epoch, event)).is_err() {
                            break;
                        }
                    }
                })
                .drop_on_shutdown()
        });
    }
    pub(super) fn wake_event(
        &mut self,
        event: WakeEvent,
        sender: &ComponentSender<Self>,
    ) -> Result<()> {
        match event {
            WakeEvent::Status(text) => {
                self.listening = false;
                self.record(text);
            }
            WakeEvent::Listening => self.listening = true,
            WakeEvent::Error(e) => {
                self.listening = false;
                self.wake = None;
                self.fail(tr("Wake listener stopped"), e);
            }
            WakeEvent::Triggered(d) => match d.kind {
                WakeKind::Start if matches!(self.state, AppState::Ready(_)) => {
                    self.take_over();
                    self.chime(Chime::Wake);
                    self.start(None, sender)?;
                }
                WakeKind::Stop => {
                    self.chime(Chime::Stop);
                    self.interrupt(Reason::ForceStop)?;
                }
                _ => {}
            },
        }
        Ok(())
    }
}
