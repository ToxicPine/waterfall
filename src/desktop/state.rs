//! The active state owns the session. A late account lookup cannot replace it,
//! and the only way back to Ready is after the worker has finished cleanup.
use super::account::Watching;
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

/// Where an unsuccessful sign-in leaves the desktop.
#[derive(Clone, Copy)]
pub(super) enum SignInFallback {
    SignedOut,
    Unavailable,
    RequiresSignIn,
}

pub(super) enum AppState {
    Checking,
    SignedOut,
    RequiresSignIn,
    Unavailable,
    SigningIn(SignInFallback),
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

    pub fn watching(&self) -> Option<Watching> {
        match self {
            Self::Unavailable => Some(Watching::Unavailable),
            _ if self.signed_in() => Some(Watching::SignedIn),
            _ => None,
        }
    }

    pub fn begin_sign_in(&mut self) -> bool {
        let fallback = match self {
            Self::RequiresSignIn => SignInFallback::RequiresSignIn,
            Self::Unavailable => SignInFallback::Unavailable,
            Self::SignedOut | Self::Ready(_) | Self::Blocked(_) => SignInFallback::SignedOut,
            _ => return false,
        };
        *self = Self::SigningIn(fallback);
        true
    }

    pub fn abort_sign_in(&mut self) -> bool {
        let Self::SigningIn(fallback) = self else {
            return false;
        };
        *self = match fallback {
            SignInFallback::RequiresSignIn => Self::RequiresSignIn,
            SignInFallback::Unavailable => Self::Unavailable,
            SignInFallback::SignedOut => Self::SignedOut,
        };
        true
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
                | Self::Unavailable
                | Self::SigningIn(_)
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
                | Self::Unavailable
                | Self::SigningIn(_)
                | Self::Ready(_)
                | Self::Blocked(_)
        ) {
            return false;
        }
        *self = match status.usable() {
            Some(s) => {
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
            None if matches!(status, AuthStatus::Unavailable(_)) => Self::Unavailable,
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
            Command => self.signed_in() && self.phase() == Phase::Live,
            Toggle if self.blocked() || self.phase() == Phase::Stopping => false,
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
            Self::Ready(_) | Self::Blocked(_) | Self::SigningIn(_) => *self = Self::RequiresSignIn,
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
            AfterStop::Recheck => Self::Unavailable,
        };
        true
    }
}
