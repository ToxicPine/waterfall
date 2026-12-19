//! The only process-environment boundary. Each binary forces this snapshot
//! before starting workers. Tests can construct snapshots without mutating libc.
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    path::PathBuf,
    sync::LazyLock,
};

use crate::{
    auth::{Credentials, ENV_ACCESS_TOKEN, ENV_ACCOUNT_ID},
    wake::model::{MissingAssets, ModelFiles},
};

type Variables = BTreeMap<OsString, OsString>;
#[derive(Clone, Copy, Debug)]
pub(crate) struct InvalidSetting {
    pub key: &'static str,
    pub reason: &'static str,
}
impl std::fmt::Display for InvalidSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.key, self.reason)
    }
}
impl std::error::Error for InvalidSetting {}

static STARTUP: LazyLock<Result<Environment, InvalidSetting>> =
    LazyLock::new(|| Environment::parse(env::vars_os().collect()));

/// Called by every executable, before parsing settings or constructing a runtime.
pub fn initialize() -> anyhow::Result<()> {
    LazyLock::force(&STARTUP)
        .as_ref()
        .map(|_| ())
        .map_err(|error| (*error).into())
}

pub(crate) fn get() -> &'static Environment {
    STARTUP.as_ref().expect("invalid startup environment")
}

#[cfg(feature = "appimage")]
pub(crate) struct AppImage {
    pub path: PathBuf,
    pub root: PathBuf,
    pub update_dir: Option<PathBuf>,
}

// Deliberately no Debug. The snapshot contains credentials and process secrets.
pub(crate) struct Environment {
    pub credentials: Option<Credentials>,
    pub home: Option<PathBuf>,
    #[cfg(feature = "appimage")]
    pub appimage: Option<AppImage>,
    pub codex_home: Option<PathBuf>,
    pub config_home: Option<PathBuf>,
    pub config_dirs: Vec<PathBuf>,
    pub data_home: Option<PathBuf>,
    pub state_home: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
    pub temp_dir: PathBuf,
    pub wake_model: Result<ModelFiles, MissingAssets>,
    pub ydotool_socket: Option<PathBuf>,
    pub display: Display,
    pub search_path: Vec<PathBuf>,
    child: Variables,
}

#[derive(Default)]
pub(crate) struct Display {
    pub wayland: Option<String>,
    pub wayland_path: Option<PathBuf>,
    pub x11: Option<String>,
    pub desktop: Option<String>,
    pub session: Option<String>,
    pub session_type: Option<String>,
    pub sway: bool,
    pub hyprland: bool,
    pub inherited_socket: bool,
    pub niri: Option<PathBuf>,
    pub umbriel: Option<PathBuf>,
}

impl Environment {
    fn parse(mut vars: Variables) -> Result<Self, InvalidSetting> {
        let text = |key: &'static str| -> Result<Option<&str>, InvalidSetting> {
            vars.get(OsStr::new(key))
                .map(|value| {
                    value.to_str().ok_or(InvalidSetting {
                        key,
                        reason: "must be valid UTF-8",
                    })
                })
                .transpose()
        };
        let credentials = text(ENV_ACCESS_TOKEN)?
            .map(|token| Credentials::from_environment(token, text(ENV_ACCOUNT_ID)?))
            .transpose()?;
        let string = |key| text(key).map(|v| v.filter(|s| !s.is_empty()).map(str::to_owned));
        let nonempty = |key: &str| vars.get(OsStr::new(key)).filter(|v| !v.is_empty());
        let path = |key| nonempty(key).map(PathBuf::from);
        // The XDG specification ignores relative base directories.
        let absolute = |key| path(key).filter(|p| p.is_absolute());
        let home = absolute("HOME");
        let xdg = |key, fallback: &str| {
            absolute(key).or_else(|| home.as_ref().map(|dir| dir.join(fallback)))
        };
        let config_dirs = nonempty("XDG_CONFIG_DIRS")
            .map(|v| {
                env::split_paths(v)
                    .filter(|dir| dir.is_absolute())
                    .collect()
            })
            .unwrap_or_else(|| vec![PathBuf::from("/etc/xdg")]);
        let runtime_dir = absolute("XDG_RUNTIME_DIR");
        let wayland = string("WAYLAND_DISPLAY")?;
        let wayland_path = wayland.as_deref().and_then(|name| {
            let path = std::path::Path::new(name);
            if path.is_absolute() {
                Some(path.to_owned())
            } else {
                runtime_dir.as_ref().map(|dir| dir.join(path))
            }
        });
        let display = Display {
            wayland,
            wayland_path,
            x11: string("DISPLAY")?,
            desktop: string("XDG_CURRENT_DESKTOP")?,
            session: string("DESKTOP_SESSION")?,
            session_type: string("XDG_SESSION_TYPE")?,
            sway: nonempty("SWAYSOCK").is_some(),
            hyprland: nonempty("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
            inherited_socket: text("WAYLAND_SOCKET")?
                .map(|socket| {
                    socket
                        .parse::<i32>()
                        .ok()
                        .filter(|fd| *fd >= 0)
                        .ok_or(InvalidSetting {
                            key: "WAYLAND_SOCKET",
                            reason: "must be a nonnegative descriptor",
                        })
                })
                .transpose()?
                .is_some(),
            niri: path("NIRI_SOCKET"),
            umbriel: path("UMBRIEL_SOCKET"),
        };
        Ok(Self {
            credentials,
            #[cfg(feature = "appimage")]
            appimage: absolute("WATERFALL_APPIMAGE")
                .zip(absolute("WATERFALL_APPDIR"))
                .map(|(path, root)| AppImage {
                    path,
                    root,
                    update_dir: absolute("WATERFALL_UPDATE_DIR"),
                }),
            config_home: xdg("XDG_CONFIG_HOME", ".config"),
            data_home: xdg("XDG_DATA_HOME", ".local/share"),
            state_home: xdg("XDG_STATE_HOME", ".local/state"),
            runtime_dir,
            temp_dir: path("TMPDIR").unwrap_or_else(|| "/tmp".into()),
            config_dirs,
            home,
            codex_home: path("CODEX_HOME"),
            wake_model: ModelFiles::from_paths(path),
            ydotool_socket: path("YDOTOOL_SOCKET"),
            display,
            search_path: vars
                .get(OsStr::new("PATH"))
                .into_iter()
                .flat_map(env::split_paths)
                .collect(),
            child: {
                // Credentials belong to the signaling process only. An inherited
                // Wayland file descriptor is also specific to this process.
                for key in [ENV_ACCESS_TOKEN, ENV_ACCOUNT_ID, "WAYLAND_SOCKET"] {
                    vars.remove(OsStr::new(key));
                }
                #[cfg(feature = "appimage")]
                for key in [
                    "WATERFALL_APPIMAGE",
                    "WATERFALL_UPDATE_DIR",
                    "WATERFALL_APPDIR",
                ] {
                    vars.remove(OsStr::new(key));
                }
                vars
            },
        })
    }

    pub fn child_variables(&self) -> &Variables {
        &self.child
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(vars: &[(&str, &str)]) -> Result<Environment, InvalidSetting> {
        Environment::parse(vars.iter().map(|&(k, v)| (k.into(), v.into())).collect())
    }

    #[test]
    fn canonicalizes_xdg_defaults_and_preserves_path_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let path = OsString::from_vec(vec![b'/', 0xf0]);
        let snapshot = Environment::parse(
            [
                ("HOME".into(), "/users/me".into()),
                ("XDG_CONFIG_HOME".into(), "relative".into()),
                ("XDG_CONFIG_DIRS".into(), "/a:relative:/b".into()),
                ("XDG_STATE_HOME".into(), "".into()),
                ("PATH".into(), path.clone()),
            ]
            .into(),
        )
        .unwrap();
        assert_eq!(snapshot.config_home, Some("/users/me/.config".into()));
        assert_eq!(snapshot.state_home, Some("/users/me/.local/state".into()));
        assert_eq!(
            snapshot.config_dirs,
            [PathBuf::from("/a"), PathBuf::from("/b")]
        );
        assert_eq!(snapshot.search_path, [PathBuf::from(path)]);
    }

    #[test]
    fn wake_assets_are_optional_and_only_explicit_paths_count() {
        let absent = parse(&[("XDG_DATA_HOME", "/data")]).unwrap();
        assert!(absent.wake_model.unwrap_err().unconfigured());
        let partial = parse(&[
            ("WATERFALL_WAKE_ENCODER", "/private/model"),
            ("WATERFALL_WAKE_JOINER", ""),
        ])
        .unwrap()
        .wake_model
        .unwrap_err();
        assert!(!partial.unconfigured());
        let message = partial.to_string();
        assert!(
            message.contains("WATERFALL_WAKE_DECODER")
                && message.contains("WATERFALL_WAKE_JOINER")
                && message.contains("WATERFALL_WAKE_TOKENIZER")
        );
        assert!(!message.contains("private") && !message.contains("ENCODER"));
        let complete = parse(&[
            ("WATERFALL_WAKE_ENCODER", "/a/first"),
            ("WATERFALL_WAKE_DECODER", "/b/second"),
            ("WATERFALL_WAKE_JOINER", "/c/third"),
            ("WATERFALL_WAKE_TOKENIZER", "/d/fourth"),
        ])
        .unwrap()
        .wake_model
        .unwrap();
        assert_eq!(complete.encoder, PathBuf::from("/a/first"));
        assert_eq!(complete.decoder, PathBuf::from("/b/second"));
        assert_eq!(complete.joiner, PathBuf::from("/c/third"));
        assert_eq!(complete.tokenizer, PathBuf::from("/d/fourth"));
    }

    #[test]
    fn wayland_paths_are_resolved_at_startup() {
        let env = parse(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_RUNTIME_DIR", "/run/user/42"),
        ])
        .unwrap();
        assert_eq!(
            env.display.wayland_path,
            Some("/run/user/42/wayland-1".into())
        );
        let env = parse(&[("WAYLAND_DISPLAY", "/tmp/private")]).unwrap();
        assert_eq!(env.display.wayland_path, Some("/tmp/private".into()));
        assert!(
            parse(&[("WAYLAND_DISPLAY", "wayland-1")])
                .unwrap()
                .display
                .wayland_path
                .is_none()
        );
    }

    #[test]
    fn helpers_never_inherit_signaling_credentials() {
        let snapshot = parse(&[
            (ENV_ACCESS_TOKEN, "token"),
            (ENV_ACCOUNT_ID, "acct"),
            ("PATH", "/bin"),
            ("OTHER", "private"),
            ("WAYLAND_SOCKET", "3"),
        ])
        .unwrap();
        assert_eq!(
            snapshot.credentials.as_ref().unwrap().account_id(),
            Some("acct")
        );
        assert_eq!(snapshot.child_variables().len(), 2);
    }

    #[test]
    fn invalid_overrides_are_rejected_without_echoing_values() {
        assert!(parse(&[("WAYLAND_SOCKET", "-1")]).is_err());
        for value in ["   ", "private\nvalue"] {
            let err = parse(&[(ENV_ACCESS_TOKEN, value)]).err().unwrap();
            assert!(err.to_string().contains(ENV_ACCESS_TOKEN));
            assert!(!format!("{err:#}").contains("private"));
        }
        assert!(parse(&[(ENV_ACCESS_TOKEN, "good"), (ENV_ACCOUNT_ID, "a\nb")]).is_err());
    }
}
