//! Only the desktop owns authority. The on-disk record never grants a lease.
use super::*;
use crate::config;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf, time::SystemTime};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Permissions {
    pub observation: bool,
    pub screenshots: bool,
    pub control: bool,
}
#[derive(Clone, Copy)]
pub(crate) enum Permission {
    Observation,
    Screenshots,
    Control,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct History {
    permissions: Permissions,
    stopped: bool,
    clean_exit: bool,
    last_force_stop: Option<ForceStop>,
    revoked: Vec<Revocation>,
}

#[derive(Default)]
pub(crate) struct Authority {
    path: Option<PathBuf>,
    history: History,
    holder: Option<String>,
    pub observers: HashSet<String>,
    pub viewers: HashSet<String>,
}

impl Authority {
    pub fn open(path: PathBuf) -> Result<Self> {
        let mut history: History = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).context("Reading external access settings")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => History::default(),
            Err(e) => return Err(e).context("Opening external access settings"),
        };
        anyhow::ensure!(
            history.revoked.len() <= 64 && !(history.stopped && history.permissions.control),
            "Invalid control history"
        );
        // Consume a persistent grant before accepting calls. If a later
        // revocation cannot reach disk, a crash must still fail closed.
        if !history.clean_exit {
            history.permissions = Permissions::default();
        }
        history.clean_exit = false;
        let authority = Self {
            path: Some(path),
            history,
            ..Self::default()
        };
        if authority.permissions() != Permissions::default() {
            authority.save()?;
        }
        Ok(authority)
    }
    pub fn shutdown(&mut self) -> Result<()> {
        self.history.clean_exit = true;
        self.save()
    }
    fn save(&self) -> Result<()> {
        let path = self
            .path
            .as_deref()
            .context("Control storage unavailable")?;
        config::write_atomic(path, &toml::to_string(&self.history)?)
            .context("Recording external access")
    }
    pub fn permissions(&self) -> Permissions {
        self.history.permissions
    }
    pub fn latest(&self) -> Option<ForceStop> {
        self.history.last_force_stop
    }
    pub fn holder(&self) -> Option<&str> {
        self.holder.as_deref()
    }
    pub fn attached(&self) -> bool {
        self.holder.is_some() || !self.observers.is_empty() || !self.viewers.is_empty()
    }
    pub fn set(&mut self, permission: Permission, on: bool) -> Result<()> {
        let before = self.permissions();
        let stopped = self.history.stopped;
        match permission {
            Permission::Observation => {
                self.history.permissions.observation = on;
                if !on {
                    self.observers.clear();
                }
            }
            Permission::Screenshots => {
                self.history.permissions.screenshots = on;
                if !on {
                    self.viewers.clear();
                }
            }
            Permission::Control => {
                self.history.permissions.control = on;
                if on {
                    self.history.stopped = false;
                }
            }
        }
        self.save().inspect_err(|_| {
            if on {
                self.history.permissions = before;
                self.history.stopped = stopped;
            }
        })
    }
    pub fn acquire(&mut self, peer: &str) -> Result<LeaseId, Failure> {
        if self.history.stopped {
            return Err(Failure::Revoked(Reason::ForceStop));
        }
        if !self.permissions().control {
            return Err(Failure::PermissionDenied);
        }
        if self.holder.is_some() {
            return Err(Failure::Busy);
        }
        let lease_id = LeaseId::new();
        // Write the crash outcome before acknowledging the lease. A clean
        // interruption replaces that same entry, preserving its original cause.
        let old = self.history.revoked.clone();
        self.history.revoked.insert(
            0,
            Revocation {
                lease_id,
                reason: Reason::ControllerLost,
                event_id: None,
            },
        );
        self.history.revoked.truncate(64);
        if let Err(e) = self.save() {
            self.history.revoked = old;
            crate::failure::report("recording lease", None, &e);
            return Err(Failure::Unavailable);
        }
        self.holder = Some(peer.to_owned());
        Ok(lease_id)
    }
    pub fn status(&self, peer: &str, id: LeaseId) -> Result<Option<Revocation>, Failure> {
        let index = self
            .history
            .revoked
            .iter()
            .position(|r| r.lease_id == id)
            .ok_or(Failure::InvalidLease)?;
        if index == 0
            && let Some(owner) = self.holder()
        {
            return if owner == peer {
                Ok(None)
            } else {
                Err(Failure::InvalidLease)
            };
        }
        Ok(Some(self.history.revoked[index]))
    }
    pub fn check(&self, peer: &str, id: LeaseId) -> Result<(), Failure> {
        if let Some(r) = self.status(peer, id)? {
            return Err(Failure::Revoked(r.reason));
        }
        Ok(())
    }
    pub fn interrupt(&mut self, reason: Reason) -> (Option<(String, Revocation)>, Result<()>) {
        let event_id = if reason == Reason::ForceStop {
            let event_id = StopId::new();
            self.history.stopped = true;
            self.history.permissions.control = false;
            self.history.last_force_stop = Some(ForceStop {
                event_id,
                timestamp_ms: SystemTime::UNIX_EPOCH
                    .elapsed()
                    .unwrap_or_default()
                    .as_millis() as u64,
            });
            Some(event_id)
        } else {
            None
        };
        let revoked = self.holder.take().map(|peer| {
            let record = &mut self.history.revoked[0];
            record.reason = reason;
            record.event_id = event_id;
            (peer, *record)
        });
        if reason == Reason::PermissionWithdrawn {
            self.history.permissions.control = false;
        }
        (revoked, self.save())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durable_latch_and_bounded_history_never_restore_authority() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let open = || Authority::open(dir.path().join("control.toml"));
        let mut a = open()?;
        a.set(Permission::Control, true)?;
        let old = a.acquire(":1").unwrap();
        assert_eq!(a.check(":2", old), Err(Failure::InvalidLease));
        let mut a = open()?;
        assert_eq!(
            a.check(":1", old),
            Err(Failure::Revoked(Reason::ControllerLost))
        );
        a.interrupt(Reason::ForceStop).1?;
        let first = a.latest().unwrap();
        let mut a = open()?;
        assert_eq!(a.acquire(":2"), Err(Failure::Revoked(Reason::ForceStop)));
        a.interrupt(Reason::ForceStop).1?;
        assert_ne!(a.latest().unwrap().event_id, first.event_id);
        a.set(Permission::Control, true)?;
        for _ in 0..64 {
            let lease = a.acquire(":2").unwrap();
            a.interrupt(Reason::LocalTakeover).1?;
            assert_eq!(
                a.check(":2", lease),
                Err(Failure::Revoked(Reason::LocalTakeover))
            );
        }
        assert_eq!(open()?.check(":1", old), Err(Failure::InvalidLease));
        Ok(())
    }

    #[test]
    fn a_failed_revocation_cannot_restore_read_access_after_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("control.toml");
        let mut a = Authority::open(path.clone())?;
        a.set(Permission::Observation, true)?;
        a.set(Permission::Screenshots, true)?;
        a.shutdown()?;
        let mut a = Authority::open(path.clone())?;
        assert!(a.permissions().observation && a.permissions().screenshots);
        a.path = None;
        assert!(a.set(Permission::Observation, false).is_err());
        assert!(a.set(Permission::Screenshots, false).is_err());
        assert_eq!(a.permissions(), Permissions::default());
        assert_eq!(Authority::open(path)?.permissions(), Permissions::default());
        Ok(())
    }

    #[test]
    fn unavailable_storage_fails_closed() -> Result<()> {
        let mut a = Authority::default();
        assert!(a.set(Permission::Control, true).is_err());
        assert_eq!(a.acquire(":1"), Err(Failure::PermissionDenied));
        assert!(a.interrupt(Reason::ForceStop).1.is_err());
        assert_eq!(a.acquire(":1"), Err(Failure::Revoked(Reason::ForceStop)));
        Ok(())
    }

    #[test]
    fn viewers_are_visible_until_access_is_withdrawn() {
        let mut a = Authority::default();
        a.viewers.insert(":1".into());
        assert!(a.attached());
        assert!(a.set(Permission::Screenshots, false).is_err());
        assert!(!a.attached());
    }
}
