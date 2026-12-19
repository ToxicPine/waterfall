//! The active state owns the session. A late account lookup cannot replace it,
//! and the only way back to Ready is after the worker has finished cleanup.
use super::tr;
use super::{Action, ActiveSession, AuthStatus, Phase, SessionPhase};
use anyhow::{Result, bail, ensure};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    External,
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AfterStop {
    Ready(Access),
    SignIn,
    Recheck,
    Quit,
}

pub(super) enum AppState {
    Checking,
    SignedOut,
    RequiresSignIn,
    SigningIn {
        recovering: bool,
    },
    EditingProfile {
        access: Access,
        blocked: bool,
    },
    Blocked(Access),
    Ready(Access),
    Active {
        run: ActiveSession,
        after: AfterStop,
    },
    Exiting,
}

impl AppState {
    pub fn phase(&self) -> Phase {
        match self.run().map(|run| run.phase) {
            Some(SessionPhase::Connecting) => Phase::Connecting,
            Some(SessionPhase::Live) => Phase::Live,
            Some(SessionPhase::Stopping) => Phase::Stopping,
            None if self.blocked() => Phase::Blocked,
            None => Phase::Idle,
        }
    }

    pub fn signed_in(&self) -> bool {
        matches!(
            self,
            Self::Ready(_)
                | Self::Blocked(_)
                | Self::Active {
                    after: AfterStop::Ready(_),
                    ..
                }
        )
    }

    pub fn blocked(&self) -> bool {
        matches!(
            self,
            Self::Blocked(_) | Self::EditingProfile { blocked: true, .. }
        )
    }

    pub fn idle_access(&self) -> Option<Access> {
        match *self {
            Self::Ready(access) | Self::Blocked(access) => Some(access),
            _ => None,
        }
    }

    pub fn shows_login(&self) -> bool {
        matches!(
            self,
            Self::SignedOut
                | Self::RequiresSignIn
                | Self::SigningIn { .. }
                | Self::Active {
                    after: AfterStop::SignIn,
                    ..
                }
        )
    }

    pub fn account_changed(&mut self, status: &AuthStatus) -> bool {
        if let Self::Active {
            after: after @ AfterStop::Ready(_),
            ..
        } = self
            && matches!(status, AuthStatus::Unavailable(_))
        {
            *after = AfterStop::Recheck;
            return true;
        }
        if !matches!(
            self,
            Self::Checking
                | Self::SignedOut
                | Self::SigningIn { .. }
                | Self::Ready(_)
                | Self::Blocked(_)
        ) {
            return false;
        }
        *self = match status.summary() {
            Some(s) if !s.expired => {
                let access = if s.can_sign_out {
                    Access::Local
                } else {
                    Access::External
                };
                if self.blocked() {
                    Self::Blocked(access)
                } else {
                    Self::Ready(access)
                }
            }
            _ if matches!(self, Self::SigningIn { recovering: true }) => Self::RequiresSignIn,
            _ => Self::SignedOut,
        };
        true
    }

    pub fn live_ink(&self) -> Option<bool> {
        self.run()
            .filter(|run| run.phase == SessionPhase::Live)
            .and_then(|run| run.ink)
    }

    pub fn allows(&self, action: Action) -> bool {
        use Action::*;
        match action {
            Quit | Show | Dismiss | Stop => true,
            SignOut => self.idle_access() == Some(Access::Local),
            Toggle | Command if self.blocked() || self.phase() == Phase::Stopping => false,
            Ink | Clear => self.signed_in() && self.live_ink().is_some(),
            Mute => {
                self.signed_in()
                    && self
                        .run()
                        .is_none_or(|run| run.phase == SessionPhase::Live && run.mic.is_some())
            }
            SignIn => self.idle_access().is_some(),
            _ => self.signed_in(),
        }
    }

    pub fn start(&mut self, launch: impl FnOnce() -> ActiveSession) -> Result<()> {
        ensure!(self.signed_in(), tr("Sign in with ChatGPT first"));
        let Self::Ready(access) = *self else {
            bail!(tr("Wait for the session to finish"))
        };
        *self = Self::Active {
            run: launch(),
            after: AfterStop::Ready(access),
        };
        Ok(())
    }

    pub fn run(&self) -> Option<&ActiveSession> {
        match self {
            Self::Active { run, .. } => Some(run),
            _ => None,
        }
    }

    pub fn run_mut(&mut self) -> Option<&mut ActiveSession> {
        match self {
            Self::Active { run, .. } => Some(run),
            _ => None,
        }
    }

    pub fn owns(&self, id: u64) -> bool {
        self.run().is_some_and(|run| run.id == id)
    }

    // Revoke UI access immediately. An active worker still owns cleanup.
    pub fn lose_access(&mut self) -> bool {
        match self {
            Self::Ready(_) | Self::Blocked(_) | Self::SigningIn { .. } => {
                *self = Self::RequiresSignIn
            }
            Self::Active {
                after: after @ AfterStop::Ready(_),
                ..
            } => *after = AfterStop::SignIn,
            _ => return false,
        }
        true
    }

    pub fn request_quit(&mut self) {
        if let Self::Active { after, .. } = self {
            *after = AfterStop::Quit;
        } else {
            *self = Self::Exiting;
        }
    }

    pub fn finish(&mut self, id: u64) -> bool {
        if !self.owns(id) {
            return false;
        }
        let Self::Active { after, .. } = self else {
            return false;
        };
        *self = match *after {
            AfterStop::Ready(access) => Self::Ready(access),
            AfterStop::Quit => Self::Exiting,
            AfterStop::SignIn => Self::RequiresSignIn,
            AfterStop::Recheck => Self::SignedOut,
        };
        true
    }
}
