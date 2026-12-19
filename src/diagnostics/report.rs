//! Human-readable diagnostics and concise desktop summaries.
use crate::auth::Credentials;
use std::fmt;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeSeverity {
    Ok,
    Warn,
    Error,
    Info,
}

impl ProbeSeverity {
    pub fn max(self, other: Self) -> Self {
        let rank = |s: Self| match s {
            Self::Info => 0,
            Self::Ok => 1,
            Self::Warn => 2,
            Self::Error => 3,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeCheck {
    pub key: String,
    pub value: String,
    pub severity: ProbeSeverity,
}

impl ProbeCheck {
    pub fn new(key: impl Into<String>, value: impl Into<String>, severity: ProbeSeverity) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            severity,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSection {
    pub title: String,
    pub key_width: usize,
    pub checks: Vec<ProbeCheck>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountUsageSummary {
    pub plan_type: Option<String>,
    pub used_percent: Option<u64>,
    pub limit_reached: Option<bool>,
    pub credits_balance: Option<String>,
    pub skydive_available: Option<bool>,
}

impl AccountUsageSummary {
    pub fn format_concise_usage(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(plan) = &self.plan_type {
            parts.push(format!("plan {plan}"));
        }
        if let Some(used) = self.used_percent {
            if self.limit_reached == Some(true) {
                parts.push(format!("{used}% used (limit reached)"));
            } else {
                parts.push(format!("{used}% used"));
            }
        } else if self.limit_reached == Some(true) {
            parts.push("limit reached".into());
        }
        if let Some(balance) = &self.credits_balance {
            parts.push(format!("balance {balance}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeCounts {
    pub ok: usize,
    pub warn: usize,
    pub error: usize,
    pub info: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSummaryRow {
    pub group: &'static str,
    pub label: &'static str,
    pub value: String,
    pub severity: ProbeSeverity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeReport {
    pub sections: Vec<ProbeSection>,
    pub account: AccountUsageSummary,
}

impl ProbeReport {
    pub fn format_text(&self) -> String {
        self.to_string()
    }

    pub fn redact_with(&mut self, creds: &Credentials) {
        for section in &mut self.sections {
            for check in &mut section.checks {
                check.key = creds.redact(&check.key);
                check.value = creds.redact(&check.value);
            }
        }
        if let Some(plan) = &mut self.account.plan_type {
            *plan = creds.redact(plan);
        }
        if let Some(balance) = &mut self.account.credits_balance {
            *balance = creds.redact(balance);
        }
    }

    pub fn counts(&self) -> ProbeCounts {
        let mut counts = ProbeCounts::default();
        for section in &self.sections {
            for check in &section.checks {
                match check.severity {
                    ProbeSeverity::Ok => counts.ok += 1,
                    ProbeSeverity::Warn => counts.warn += 1,
                    ProbeSeverity::Error => counts.error += 1,
                    ProbeSeverity::Info => counts.info += 1,
                }
            }
        }
        counts
    }

    pub fn section(&self, title: &str) -> Option<&ProbeSection> {
        self.sections.iter().find(|s| s.title == title)
    }

    pub fn check(&self, section_title: &str, key: &str) -> Option<&ProbeCheck> {
        self.section(section_title)?
            .checks
            .iter()
            .find(|c| c.key == key)
    }

    /// Concise status rows for GUI summaries, derived from the same `ProbeReport` data.
    pub fn summary_rows(&self) -> Vec<ProbeSummaryRow> {
        let mut rows = Vec::new();

        // Display & Overlay
        if let Some(display) = self.check("System & Display", "display_mode") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Display",
                value: display.value.clone(),
                severity: display.severity,
            });
        }
        if let Some(input) = self.check("System & Display", "input") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Input",
                value: input.value.clone(),
                severity: input.severity,
            });
        }
        if let Some(gnome_ext) = self.check("System & Display", "gnome-overlay-ext") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Overlay",
                value: format!("GNOME extension {}", gnome_ext.value),
                severity: gnome_ext.severity,
            });
        } else if let Some(layer) = self.check("System & Display", "wlr-layer-shell") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Overlay",
                value: format!("wlr-layer-shell: {}", layer.value),
                severity: layer.severity,
            });
        } else if let Some(overlay) = self.check("System & Display", "overlay") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Overlay",
                value: overlay.value.clone(),
                severity: overlay.severity,
            });
        }
        if let (Some(sc), Some(rd)) = (
            self.check("System & Display", "portal ScreenCast"),
            self.check("System & Display", "portal RemoteDesktop"),
        ) {
            let severity = sc.severity.max(rd.severity);
            let value = if sc.severity == ProbeSeverity::Ok && rd.severity == ProbeSeverity::Ok {
                "ScreenCast & RemoteDesktop available".into()
            } else {
                format!("ScreenCast: {} · RemoteDesktop: {}", sc.value, rd.value)
            };
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Portals",
                value,
                severity,
            });
        }
        if let Some(audio) = self.check("System & Display", "audio_backend") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Audio",
                value: audio.value.clone(),
                severity: audio.severity,
            });
        }

        // Helpers & Tools
        if let Some(helpers) = self.section("Helpers")
            && !helpers.checks.is_empty()
        {
            let failing: Vec<&ProbeCheck> = helpers
                .checks
                .iter()
                .filter(|c| matches!(c.severity, ProbeSeverity::Warn | ProbeSeverity::Error))
                .collect();
            let (value, severity) = if failing.is_empty() {
                let names: Vec<&str> = helpers.checks.iter().map(|c| c.key.as_str()).collect();
                (format!("{} ready", names.join(", ")), ProbeSeverity::Ok)
            } else {
                let severity = failing
                    .iter()
                    .fold(ProbeSeverity::Info, |acc, c| acc.max(c.severity));
                let desc: Vec<String> = failing
                    .iter()
                    .map(|c| format!("{}: {}", c.key, c.value))
                    .collect();
                (desc.join(" · "), severity)
            };
            rows.push(ProbeSummaryRow {
                group: "Helpers & Tools",
                label: "Helpers",
                value,
                severity,
            });
        }
        if let Some(tools) = self.section("Tools") {
            let tool_checks: Vec<&ProbeCheck> = tools
                .checks
                .iter()
                .filter(|c| c.key != "wake_model" && c.key != "YDOTOOL_SOCKET")
                .collect();
            if !tool_checks.is_empty() {
                let found = tool_checks
                    .iter()
                    .filter(|c| c.severity == ProbeSeverity::Ok)
                    .count();
                let warned: Vec<&str> = tool_checks
                    .iter()
                    .filter(|c| matches!(c.severity, ProbeSeverity::Warn | ProbeSeverity::Error))
                    .map(|c| c.key.as_str())
                    .collect();
                let (value, severity) = if warned.is_empty() {
                    (
                        format!("{found}/{} detected", tool_checks.len()),
                        if found > 0 {
                            ProbeSeverity::Ok
                        } else {
                            ProbeSeverity::Info
                        },
                    )
                } else {
                    let severity = tool_checks
                        .iter()
                        .filter(|c| {
                            matches!(c.severity, ProbeSeverity::Warn | ProbeSeverity::Error)
                        })
                        .fold(ProbeSeverity::Info, |acc, c| acc.max(c.severity));
                    (
                        format!(
                            "missing {} ({found}/{} detected)",
                            warned.join(", "),
                            tool_checks.len()
                        ),
                        severity,
                    )
                };
                rows.push(ProbeSummaryRow {
                    group: "Helpers & Tools",
                    label: "Tools",
                    value,
                    severity,
                });
            }
        }

        // Wake model
        if let Some(wake) = self.check("Tools", "wake_model") {
            rows.push(ProbeSummaryRow {
                group: "Wake model",
                label: "Files",
                value: wake.value.clone(),
                severity: wake.severity,
            });
        }

        // Auth & Account
        if let Some(auth_check) = self.check("Account", "auth") {
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Auth",
                value: auth_check.value.clone(),
                severity: auth_check.severity,
            });
        }
        if let Some(hint) = self.check("Account", "hint") {
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Hint",
                value: hint.value.clone(),
                severity: hint.severity,
            });
        }
        if let Some(http_err) = self.check("Account", "http_client") {
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "HTTP client",
                value: http_err.value.clone(),
                severity: http_err.severity,
            });
        }
        if let Some(usage) = self.check("Account", "wham/usage") {
            let value = if usage.severity == ProbeSeverity::Error {
                usage.value.clone()
            } else {
                self.account
                    .format_concise_usage()
                    .unwrap_or_else(|| usage.value.clone())
            };
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Usage",
                value,
                severity: usage.severity,
            });
        }
        if let Some(tbo) = self.check("Account", "tbo/primary") {
            let value = match self.account.skydive_available {
                Some(true) => "available".into(),
                Some(false) => "unavailable".into(),
                None => tbo.value.clone(),
            };
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Skydive",
                value,
                severity: tbo.severity,
            });
        }

        rows
    }
}

impl fmt::Display for ProbeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "=== Waterfall Probe (local diagnostics and account checks, no WebRTC session) ==="
        )?;
        for section in &self.sections {
            writeln!(f, "[{}]", section.title)?;
            let width = section.key_width;
            for check in &section.checks {
                writeln!(f, "  {:width$}: {}", check.key, check.value)?;
            }
        }
        Ok(())
    }
}
