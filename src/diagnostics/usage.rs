//! Authenticated quota checks with redaction before display.
use super::report::{AccountUsageSummary, ProbeCheck, ProbeSeverity};
use crate::auth::Credentials;
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::time::Duration;
pub(super) fn format_endpoint_error(creds: &Credentials, status: StatusCode, body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = creds.redact(&collapsed);
    if redacted.is_empty() {
        return format!("HTTP {status}");
    }
    const MAX_LEN: usize = 200;
    let snippet = if redacted.chars().count() > MAX_LEN {
        let truncated: String = redacted.chars().take(MAX_LEN).collect();
        format!("{truncated}...")
    } else {
        redacted
    };
    format!("HTTP {status}: {snippet}")
}

fn json_value_display(v: &Value) -> Option<String> {
    if v.is_null() {
        None
    } else if let Some(s) = v.as_str() {
        Some(s.to_owned())
    } else {
        Some(v.to_string())
    }
}

pub(super) fn parse_wham_usage(
    creds: &Credentials,
    data: &Value,
    account: &mut AccountUsageSummary,
) -> ProbeCheck {
    let limits = &data["rate_limit"];
    let plan_type = json_value_display(&data["plan_type"]).map(|s| creds.redact(&s));
    let used_percent = limits["primary_window"]["used_percent"]
        .as_u64()
        .or_else(|| {
            limits["primary_window"]["used_percent"]
                .as_f64()
                .map(|v| v.round().clamp(0.0, 100.0) as u64)
        });
    let limit_reached = limits["limit_reached"].as_bool();
    let credits_balance = json_value_display(&data["credits"]["balance"]).map(|s| creds.redact(&s));

    account.plan_type = plan_type;
    account.used_percent = used_percent;
    account.limit_reached = limit_reached;
    account.credits_balance = credits_balance;

    let summary = format!(
        "plan={} used={}% limit_reached={} balance={}",
        data["plan_type"],
        limits["primary_window"]["used_percent"],
        limits["limit_reached"],
        data["credits"]["balance"]
    );
    let severity = if limit_reached == Some(true) {
        ProbeSeverity::Warn
    } else {
        ProbeSeverity::Ok
    };
    ProbeCheck::new("wham/usage", creds.redact(&summary), severity)
}

pub(super) fn parse_tbo_primary(
    creds: &Credentials,
    data: &Value,
    account: &mut AccountUsageSummary,
) -> ProbeCheck {
    let available = data["selection"]["available"].as_bool();
    account.skydive_available = available;
    let summary = format!("available={}", data["selection"]["available"]);
    let severity = match available {
        Some(true) => ProbeSeverity::Ok,
        Some(false) => ProbeSeverity::Warn,
        None => ProbeSeverity::Info,
    };
    ProbeCheck::new("tbo/primary", creds.redact(&summary), severity)
}

pub(super) async fn probe_endpoint(
    http: &Client,
    creds: &Credentials,
    path: &str,
    account: &mut AccountUsageSummary,
) -> ProbeCheck {
    let mut request = http
        .get(format!("https://chatgpt.com/backend-api/{path}"))
        .timeout(Duration::from_secs(15));
    if path == "tbo/primary" {
        request = request.header("X-OpenAI-Product-Sku", "aeon");
    }
    let response = match request.send().await {
        Ok(resp) => resp,
        Err(e) => {
            return ProbeCheck::new(path, creds.redact(&e.to_string()), ProbeSeverity::Error);
        }
    };
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return ProbeCheck::new(
            path,
            format_endpoint_error(creds, status, &body),
            ProbeSeverity::Error,
        );
    }
    let data = match response.json::<Value>().await {
        Ok(data) => data,
        Err(e) => {
            return ProbeCheck::new(path, creds.redact(&e.to_string()), ProbeSeverity::Error);
        }
    };
    if path == "wham/usage" {
        parse_wham_usage(creds, &data, account)
    } else {
        parse_tbo_primary(creds, &data, account)
    }
}
