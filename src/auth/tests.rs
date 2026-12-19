use super::*;
use axum::{Json, routing::post};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn refresh_rejection_requires_an_authentication_error() {
    assert!(refresh_rejected(StatusCode::UNAUTHORIZED, ""));
    assert!(refresh_rejected(
        StatusCode::BAD_REQUEST,
        r#"{"error":"invalid_grant"}"#
    ));
    assert!(refresh_rejected(
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"refresh_token_revoked"}}"#
    ));
    assert!(!refresh_rejected(
        StatusCode::BAD_REQUEST,
        r#"{"error":"invalid_request"}"#
    ));
    assert!(!refresh_rejected(
        StatusCode::TOO_MANY_REQUESTS,
        "invalid_token"
    ));
    assert!(!refresh_rejected(StatusCode::BAD_GATEWAY, ""));
}

pub(super) async fn resolve_with(env: &ResolveEnv) -> Result<Credentials> {
    super::resolve_with(env, &Accounts::default()).await
}

fn write_fixture(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}

fn write_executable_script(dir: &Path, name: &str, script: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    fs::write(&path, script)?;
    let mut perms = fs::metadata(&path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms)?;
    Ok(path)
}

pub(super) fn make_jwt(payload: &Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    format!("{header}.{body}.signature")
}

pub(super) fn base_env() -> ResolveEnv {
    ResolveEnv {
        profile: None,
        environment: None,
        local_auth_path: None,
        codex_home: None,
        home: None,
        codex_bin: None,
        app_server_timeout: Duration::from_secs(1),
        oauth: OAuthConfig::default(),
        now_secs: Some(1_700_000_000),
    }
}

#[tokio::test]
async fn env_override_takes_priority_over_auth_json() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("auth.json");
    write_fixture(
        &auth_path,
        r#"{"tokens":{"access_token":"file-token","account_id":"file-acct"}}"#,
    )?;
    let local_auth = dir.path().join("waterfall-auth.json");
    save_stored_tokens(
        &local_auth,
        &StoredTokens {
            id_token: String::new(),
            access_token: "waterfall-stored-token".into(),
            refresh_token: String::new(),
            account_id: Some("acct-local".into()),
            email: None,
            plan: None,
            expires_at: 0,
        },
    )?;

    let with_account = resolve_with(&ResolveEnv {
        environment: Some(Credentials::from_environment(
            "  env-secret-token  ",
            Some(" env-acct-123 "),
        )?),
        local_auth_path: Some(local_auth.clone()),
        codex_home: Some(dir.path().to_path_buf()),
        ..base_env()
    })
    .await?;
    assert_eq!(with_account.access_token(), "env-secret-token");
    assert_eq!(with_account.account_id(), Some("env-acct-123"));
    assert_eq!(with_account.source(), &AuthSource::Env);

    let without_account = resolve_with(&ResolveEnv {
        environment: Some(Credentials::from_environment(
            "env-only-token",
            Some("   "),
        )?),
        local_auth_path: Some(local_auth),
        codex_home: Some(dir.path().to_path_buf()),
        ..base_env()
    })
    .await?;
    assert_eq!(without_account.access_token(), "env-only-token");
    assert_eq!(without_account.account_id(), None);
    assert_eq!(without_account.source(), &AuthSource::Env);
    assert!(without_account.client().is_ok());
    Ok(())
}

#[test]
fn empty_env_token_is_rejected_without_falling_back() {
    let error = Credentials::from_environment("   ", None).unwrap_err();
    assert!(error.to_string().contains(ENV_ACCESS_TOKEN));
}

#[tokio::test]
async fn codex_owns_refresh_and_waterfall_follows_rotated_access_tokens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("auth.json");
    let env = ResolveEnv {
        codex_home: Some(dir.path().to_owned()),
        ..base_env()
    };
    for token in ["first", "rotated"] {
        let data = json!({"tokens": {
            "access_token": token, "account_id": "same-account", "refresh_token": "codex-only"
        }})
        .to_string();
        write_fixture(&file, &data)?;
        let credentials = resolve_with(&env).await?;
        assert_eq!(credentials.access_token(), token);
        assert_eq!(credentials.account_id(), Some("same-account"));
        assert_eq!(std::fs::read_to_string(&file)?, data);
    }
    Ok(())
}

#[tokio::test]
async fn auth_json_resolution_prefers_codex_home_over_home() -> Result<()> {
    let codex_home = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let codex_auth = codex_home.path().join("auth.json");
    let home_auth = home.path().join(".codex").join("auth.json");
    write_fixture(
        &codex_auth,
        r#"{"tokens":{"access_token":"codex-home-tok","account_id":"acct-codex-home"}}"#,
    )?;
    write_fixture(
        &home_auth,
        r#"{"tokens":{"access_token":"home-tok","account_id":"acct-home"}}"#,
    )?;

    let from_codex_home = resolve_with(&ResolveEnv {
        codex_home: Some(codex_home.path().to_path_buf()),
        home: Some(home.path().to_path_buf()),
        ..base_env()
    })
    .await?;
    assert_eq!(from_codex_home.access_token(), "codex-home-tok");
    assert_eq!(from_codex_home.account_id(), Some("acct-codex-home"));
    assert_eq!(
        from_codex_home.source(),
        &AuthSource::AuthFile(codex_auth.clone())
    );

    let from_home = resolve_with(&ResolveEnv {
        home: Some(home.path().to_path_buf()),
        ..base_env()
    })
    .await?;
    assert_eq!(from_home.access_token(), "home-tok");
    assert_eq!(from_home.account_id(), Some("acct-home"));
    assert_eq!(from_home.source(), &AuthSource::AuthFile(home_auth));
    Ok(())
}

#[tokio::test]
async fn malformed_or_incomplete_auth_json_errors_cleanly() -> Result<()> {
    for (name, payload) in [
        ("invalid json", "{not valid json"),
        ("missing tokens", r#"{"other": true}"#),
        ("missing account_id", r#"{"tokens":{"access_token":"abc"}}"#),
        (
            "empty access_token",
            r#"{"tokens":{"access_token":"   ","account_id":"acct"}}"#,
        ),
        (
            "empty account_id",
            r#"{"tokens":{"access_token":"tok","account_id":""}}"#,
        ),
    ] {
        let dir = tempfile::tempdir()?;
        write_fixture(&dir.path().join("auth.json"), payload)?;
        let err = resolve_with(&ResolveEnv {
            codex_home: Some(dir.path().to_path_buf()),
            ..base_env()
        })
        .await
        .unwrap_err();
        assert!(
            err.is::<AccountUnavailable>(),
            "{name}: unexpected error {err:#}"
        );
        let detail = format!("{err:#}");
        assert!(detail.contains("auth.json") || detail.contains("Incomplete Codex account"));
    }
    Ok(())
}

#[tokio::test]
async fn fallback_to_codex_app_server_parses_json_rpc_and_ignores_notifications() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = write_executable_script(
        dir.path(),
        "codex",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"codexHome":"/nonexistent/codex"}}'
      printf '%s\n' '{"method":"remoteControl/status/changed","params":{"status":"disabled"}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"id":2,"result":{"tokens":{"access_token":"rpc-secret-tok","account_id":"rpc-acct-42"}}}'
      exit 0
      ;;
  esac
done
"#,
    )?;

    // Both paths must select the app-server even if a broken file exists.
    write_fixture(&dir.path().join("auth.json"), "{broken")?;
    let env = ResolveEnv {
        codex_home: Some(dir.path().to_owned()),
        codex_bin: Some(script),
        app_server_timeout: Duration::from_secs(3),
        ..base_env()
    };
    let mut accounts = Accounts::default();
    let status = inspect_status_with(&env).await;
    accounts.bind(status.summary().unwrap());
    let creds = super::resolve_with(&env, &accounts).await?;
    assert_eq!(creds.access_token(), "rpc-secret-tok");
    assert_eq!(creds.account_id(), Some("rpc-acct-42"));
    assert_eq!(creds.source(), &AuthSource::CodexAppServer);
    Ok(())
}

#[tokio::test]
async fn fallback_to_codex_app_server_can_discover_auth_json_via_codex_home() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let alt_home = dir.path().join("alt-codex-home");
    write_fixture(
        &alt_home.join("auth.json"),
        r#"{"tokens":{"access_token":"discovered-tok","account_id":"discovered-acct"}}"#,
    )?;
    let script = write_executable_script(
        dir.path(),
        "codex",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"id":1,"result":{{"codexHome":"{}"}}}}\n'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{{"id":2,"result":{{"account":{{"type":"chatgpt","email":"a@example.com","planType":"pro"}},"requiresOpenaiAuth":true}}}}'
      exit 0
      ;;
  esac
done
"#,
            alt_home.display()
        ),
    )?;

    let creds = resolve_with(&ResolveEnv {
        codex_home: Some(dir.path().join("missing-home")),
        codex_bin: Some(script),
        app_server_timeout: Duration::from_secs(3),
        ..base_env()
    })
    .await?;
    assert_eq!(creds.access_token(), "discovered-tok");
    assert_eq!(creds.account_id(), Some("discovered-acct"));
    assert_eq!(creds.source(), &AuthSource::CodexAppServer);
    Ok(())
}

#[tokio::test]
async fn fallback_to_codex_app_server_times_out_and_tears_down_child() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = write_executable_script(dir.path(), "codex", "#!/bin/sh\nsleep 10\n")?;

    let started = std::time::Instant::now();
    let err = resolve_with(&ResolveEnv {
        codex_home: Some(dir.path().join("missing-home")),
        codex_bin: Some(script),
        app_server_timeout: Duration::from_millis(150),
        ..base_env()
    })
    .await
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    assert!(err.is::<AccountUnavailable>());
    assert!(!err.is::<SignInRequired>());
    Ok(())
}

#[tokio::test]
async fn missing_codex_and_no_login_is_an_ordinary_signed_out_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let env = ResolveEnv {
        codex_home: Some(dir.path().join("missing")),
        ..base_env()
    };
    assert!(matches!(
        inspect_status_with(&env).await,
        AuthStatus::SignedOut
    ));
    let error = resolve_with(&env).await.unwrap_err();
    assert!(error.is::<SignInRequired>());
    assert!(!format!("{error:#}").contains("Codex"));
    Ok(())
}

#[tokio::test]
async fn a_codex_api_key_is_not_a_chatgpt_login() -> Result<()> {
    let dir = tempfile::tempdir()?;
    write_fixture(
        &dir.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"fixture"}"#,
    )?;
    let env = ResolveEnv {
        codex_home: Some(dir.path().to_owned()),
        ..base_env()
    };
    assert!(matches!(
        inspect_status_with(&env).await,
        AuthStatus::SignedOut
    ));
    assert!(resolve_with(&env).await.unwrap_err().is::<SignInRequired>());
    Ok(())
}

#[tokio::test]
async fn provider_failure_is_distinct_from_sign_out_and_recovery_respects_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("auth.json");
    let env = ResolveEnv {
        codex_home: Some(dir.path().to_owned()),
        ..base_env()
    };
    let write_account = |id: &str| {
        write_fixture(
            &file,
            &json!({"tokens":{"access_token":"fixture","account_id":id}}).to_string(),
        )
    };
    write_account("original")?;
    let mut accounts = Accounts::default();
    accounts.bind(inspect_status_with(&env).await.summary().unwrap());
    write_fixture(&file, r#"{"tokens":"private-sentinel"}"#)?;
    assert!(matches!(
        inspect_status_with(&env).await,
        AuthStatus::Unavailable(_)
    ));
    let error = super::resolve_with(&env, &accounts).await.unwrap_err();
    assert!(!error.is::<SignInRequired>());
    assert!(!format!("{error:#}").contains("private-sentinel"));
    write_account("original")?;
    assert!(super::resolve_with(&env, &accounts).await.is_ok());
    write_account("other")?;
    assert!(
        super::resolve_with(&env, &accounts)
            .await
            .unwrap_err()
            .is::<SignInRequired>()
    );
    Ok(())
}

#[tokio::test]
async fn app_server_distinguishes_no_account_from_provider_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = write_executable_script(
        dir.path(),
        "codex",
        r#"#!/bin/sh
read -r init
echo '{"id":1,"result":{}}'
read -r initialized
read -r account
cat "$0.reply"
"#,
    )?;
    let env = ResolveEnv {
        codex_bin: Some(script.clone()),
        ..base_env()
    };
    let reply = script.with_extension("reply");
    write_fixture(&reply, r#"{"id":2,"result":{"account":null}}"#)?;
    assert!(matches!(
        inspect_status_with(&env).await,
        AuthStatus::SignedOut
    ));
    write_fixture(
        &reply,
        r#"{"id":2,"error":{"code":-32001,"message":"private-sentinel"}}"#,
    )?;
    let AuthStatus::Unavailable(error) = inspect_status_with(&env).await else {
        panic!("Unexpected sign-out");
    };
    let detail = format!("{error:#}");
    assert!(detail.contains("-32001") && !detail.contains("private-sentinel"));
    Ok(())
}

#[test]
fn credentials_redact_and_debug_hide_secrets_including_edge_cases() {
    let jwt = Credentials::new(
        "eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig",
        Some("acct_123".into()),
        AuthSource::Env,
    )
    .unwrap();
    let leaked = "Authorization: Bearer eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig (copy: eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig)";
    let redacted = jwt.redact(leaked);
    assert_eq!(
        redacted,
        "Authorization: Bearer <redacted> (copy: <redacted>)"
    );
    assert!(!redacted.contains(jwt.access_token()));

    let debug = format!("{jwt:?}");
    assert!(!debug.contains(jwt.access_token()));
    assert!(debug.contains("<redacted>"));

    let stored = StoredTokens {
        id_token: "id-secret-1".into(),
        access_token: "acc-secret-2".into(),
        refresh_token: "ref-secret-3".into(),
        account_id: Some("acct_123".into()),
        email: Some("alice@example.com".into()),
        plan: Some("pro".into()),
        expires_at: 2_000_000_000,
    };
    let stored_dbg = format!("{stored:?}");
    assert!(!stored_dbg.contains("id-secret-1"));
    assert!(!stored_dbg.contains("acc-secret-2"));
    assert!(!stored_dbg.contains("ref-secret-3"));
    assert!(stored_dbg.contains("alice@example.com"));

    // Empty and whitespace-only tokens must be a no-op (never corrupt input text).
    for empty in ["", "   "] {
        assert!(Credentials::new(empty, None, AuthSource::Env).is_err());
        assert_eq!(
            redact_secrets("HTTP 401 Unauthorized", &[empty]),
            "HTTP 401 Unauthorized"
        );
    }

    // Short and multi-byte UTF-8 tokens redact cleanly without panicking.
    let short = Credentials::new("tok", None, AuthSource::Env).unwrap();
    assert_eq!(
        short.redact("Bearer tok failed"),
        "Bearer <redacted> failed"
    );
    let single = Credentials::new("x", None, AuthSource::Env).unwrap();
    assert_eq!(single.redact("key=x"), "key=<redacted>");
    assert_eq!(
        redact_secrets("token=秘密!", &["秘密"]),
        "token=<redacted>!"
    );
    assert!(Credentials::new("秘密", None, AuthSource::Env).is_err());

    // Invalid header characters in token must not echo the token in credential errors.
    let invalid = Credentials::new("bad\nsecret-value", None, AuthSource::Env);
    let err = invalid.unwrap_err().to_string();
    assert!(!err.contains("secret-value"), "{err}");
}

#[test]
fn jwt_claims_and_form_encoding_and_url_validation() -> Result<()> {
    let id_token = make_jwt(&json!({
        "email": "user@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_jwt_1",
            "chatgpt_plan_type": "plus"
        }
    }));
    let access_token = make_jwt(&json!({
        "exp": 1_800_000_000u64,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_jwt_1"
        }
    }));
    let claims = extract_jwt_claims(&id_token, &access_token);
    assert_eq!(claims.account_id.as_deref(), Some("acct_jwt_1"));
    assert_eq!(claims.email.as_deref(), Some("user@example.com"));
    assert_eq!(claims.plan.as_deref(), Some("plus"));
    assert_eq!(claims.expires_at, Some(1_800_000_000));

    let encoded = encode_form(&[
        ("grant_type", "authorization_code"),
        (
            "redirect_uri",
            "http://localhost:1455/auth/callback?a=1&b=2",
        ),
        ("code", "abc+def/="),
    ]);
    assert_eq!(
        encoded,
        "grant_type=authorization_code&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback%3Fa%3D1%26b%3D2&code=abc%2Bdef%2F%3D"
    );

    assert!(validate_browser_url("https://auth.openai.com/oauth/authorize?x=1").is_ok());
    assert!(validate_browser_url("http://example.com").is_err());
    assert!(validate_browser_url("javascript:alert(1)").is_err());
    assert!(validate_browser_url("https://auth.openai.com/\nfoo").is_err());

    let pkce = Pkce::generate();
    assert!((43..=128).contains(&pkce.verifier.len()));
    assert_eq!(
        pkce.challenge,
        URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()))
    );
    Ok(())
}

#[test]
fn stored_tokens_save_with_private_permissions_and_clear_cleanly() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("waterfall").join("auth.json");
    let id_token = make_jwt(&json!({
        "email": "ada@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_ada",
            "chatgpt_plan_type": "pro"
        }
    }));
    let access_token = make_jwt(&json!({ "exp": 1_900_000_000u64 }));
    save_stored_tokens(
        &path,
        &StoredTokens {
            id_token,
            access_token: access_token.clone(),
            refresh_token: "rt_secret".into(),
            account_id: None,
            email: None,
            plan: None,
            expires_at: 0,
        },
    )?;

    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(path.parent().unwrap())?.permissions().mode() & 0o777,
        0o700
    );

    let loaded = load_stored_tokens(&path)?;
    assert_eq!(loaded.access_token, access_token);
    assert_eq!(loaded.account_id.as_deref(), Some("acct_ada"));
    assert_eq!(loaded.email.as_deref(), Some("ada@example.com"));
    assert_eq!(loaded.plan.as_deref(), Some("pro"));
    assert_eq!(loaded.expires_at, 1_900_000_000);

    assert!(clear_stored_tokens_at(&path)?);
    assert!(!path.exists());
    assert!(!clear_stored_tokens_at(&path)?);
    Ok(())
}

#[tokio::test]
async fn browser_pkce_oauth_flow_exchanges_code_and_persists_credentials() -> Result<()> {
    let expected_code = "auth-code-9876";
    let id_token = make_jwt(&json!({
        "email": "browser@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_browser",
            "chatgpt_plan_type": "pro"
        }
    }));
    let access_token = make_jwt(&json!({ "exp": 1_999_000_000u64 }));

    let captured_verifier = Arc::new(Mutex::new(None::<String>));
    let captured_clone = captured_verifier.clone();
    let id_clone = id_token.clone();
    let access_clone = access_token.clone();

    let mock_issuer = Router::new().route(
        "/oauth/token",
        post(move |body: String| {
            let captured = captured_clone.clone();
            let id_t = id_clone.clone();
            let acc_t = access_clone.clone();
            async move {
                let parsed = Url::parse(&format!("http://localhost/?{body}")).unwrap();
                let form: std::collections::HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                assert_eq!(
                    form.get("grant_type").map(String::as_str),
                    Some("authorization_code")
                );
                assert_eq!(form.get("code").map(String::as_str), Some(expected_code));
                assert_eq!(
                    form.get("client_id").map(String::as_str),
                    Some(OAUTH_CLIENT_ID)
                );
                let redirect_uri = form.get("redirect_uri").unwrap();
                assert!(redirect_uri.starts_with("http://localhost:"));
                assert!(redirect_uri.ends_with(OAUTH_REDIRECT_PATH));
                *captured.lock().unwrap() = form.get("code_verifier").cloned();
                Json(json!({
                    "id_token": id_t,
                    "access_token": acc_t,
                    "refresh_token": "rt_browser_1",
                }))
            }
        }),
    );

    let issuer_listener = TcpListener::bind("127.0.0.1:0").await?;
    let issuer_addr = issuer_listener.local_addr()?;
    let issuer_task = tokio::spawn(async move {
        let _ = axum::serve(issuer_listener, mock_issuer).await;
    });

    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("waterfall").join("auth.json");
    let config = OAuthConfig {
        issuer: format!("http://{issuer_addr}"),
        allow_http: true,
        browser_timeout: Duration::from_secs(5),
        device_window_secs: 5,
        poll_override: Some(Duration::from_millis(10)),
    };

    let (url_tx, url_rx) = oneshot::channel::<String>();
    let url_tx = Arc::new(Mutex::new(Some(url_tx)));
    let cancel = CancellationToken::new();

    let sign_in_task = {
        let config = config.clone();
        let auth_path = auth_path.clone();
        let url_tx = url_tx.clone();
        tokio::spawn(async move {
            sign_in_with(
                &config,
                (&auth_path, &Accounts::default()),
                SignInMethod::Browser,
                0,
                false,
                cancel,
                move |progress| {
                    if let SignInProgress::BrowserPending { auth_url } = progress
                        && let Some(tx) = url_tx.lock().unwrap().take()
                    {
                        let _ = tx.send(auth_url);
                    }
                },
            )
            .await
        })
    };

    let auth_url = timeout(Duration::from_secs(3), url_rx).await??;
    let parsed = Url::parse(&auth_url)?;
    let params: std::collections::HashMap<String, String> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    assert_eq!(
        params.get("client_id").map(String::as_str),
        Some(OAUTH_CLIENT_ID)
    );
    assert_eq!(
        params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    let redirect_uri = params.get("redirect_uri").unwrap();
    let state = params.get("state").unwrap();
    let challenge = params.get("code_challenge").unwrap().clone();

    // Simulate browser redirect back to loopback callback.
    let callback_url = format!("{redirect_uri}?code={expected_code}&state={state}");
    let resp = Client::new().get(&callback_url).send().await?;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert!(resp.text().await?.contains("Signed in to Waterfall"));

    let summary = sign_in_task.await??;
    issuer_task.abort();

    assert_eq!(summary.email.as_deref(), Some("browser@example.com"));
    assert_eq!(summary.plan.as_deref(), Some("pro"));
    assert_eq!(summary.account_id.as_deref(), Some("acct_browser"));
    assert!(summary.can_sign_out);
    assert_eq!(summary.display_label(), "ChatGPT Pro · browser@example.com");

    // Verify PKCE S256 challenge matched verifier sent to /oauth/token.
    let verifier = captured_verifier.lock().unwrap().clone().unwrap();
    assert_eq!(
        challenge,
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    );

    // Verify resolve_with picks up stored Waterfall credentials over Codex auth.json.
    let codex_dir = tempfile::tempdir()?;
    write_fixture(
        &codex_dir.path().join("auth.json"),
        r#"{"tokens":{"access_token":"codex-fallback","account_id":"acct-codex"}}"#,
    )?;
    let creds = resolve_with(&ResolveEnv {
        local_auth_path: Some(auth_path.clone()),
        codex_home: Some(codex_dir.path().to_path_buf()),
        oauth: config,
        ..base_env()
    })
    .await?;
    assert_eq!(creds.access_token(), access_token);
    assert_eq!(creds.source(), &AuthSource::LocalAuth(auth_path.clone()));

    // After signing out of Waterfall, Codex fallback takes over cleanly.
    assert!(clear_stored_tokens_at(&auth_path)?);
    let fallback = resolve_with(&ResolveEnv {
        local_auth_path: Some(auth_path),
        codex_home: Some(codex_dir.path().to_path_buf()),
        ..base_env()
    })
    .await?;
    assert_eq!(fallback.access_token(), "codex-fallback");
    Ok(())
}

#[tokio::test]
async fn device_code_flow_polls_pending_and_exchanges_tokens() -> Result<()> {
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_clone = polls.clone();
    let id_token = make_jwt(&json!({
        "email": "device@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_device",
            "chatgpt_plan_type": "plus"
        }
    }));
    let access_token = make_jwt(&json!({ "exp": 1_999_000_000u64 }));
    let id_clone = id_token.clone();
    let access_clone = access_token.clone();

    let mock_issuer = Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(|| async {
                Json(json!({
                    "user_code": "WXYZ-1234",
                    "device_auth_id": "dev-id-1",
                    "interval": "1"
                }))
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(move || {
                let polls = polls_clone.clone();
                async move {
                    let n = polls.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        (StatusCode::NOT_FOUND, Json(json!({ "error": "pending" })))
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "authorization_code": "dev-auth-code",
                                "code_verifier": "dev-verifier-secret"
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/oauth/token",
            post(move || {
                let id_t = id_clone.clone();
                let acc_t = access_clone.clone();
                async move {
                    Json(json!({
                        "id_token": id_t,
                        "access_token": acc_t,
                        "refresh_token": "rt_device_1"
                    }))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_issuer).await;
    });

    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("waterfall").join("auth.json");
    let config = OAuthConfig {
        issuer: format!("http://{addr}"),
        allow_http: true,
        browser_timeout: Duration::from_secs(5),
        device_window_secs: 10,
        poll_override: Some(Duration::from_millis(15)),
    };

    let accounts = Accounts::load_at(Some(&auth_path), Some("Studio"), true)?;
    assert!(!auth_path.exists());
    let seen_code = Arc::new(Mutex::new(None::<String>));
    let seen_code_cb = seen_code.clone();
    let summary = sign_in_with(
        &config,
        (&auth_path, &accounts),
        SignInMethod::DeviceCode,
        0,
        false,
        CancellationToken::new(),
        move |progress| {
            if let SignInProgress::DeviceCode { user_code, .. } = progress {
                *seen_code_cb.lock().unwrap() = Some(user_code);
            }
        },
    )
    .await?;
    server.abort();

    assert_eq!(seen_code.lock().unwrap().as_deref(), Some("WXYZ-1234"));
    assert_eq!(polls.load(Ordering::SeqCst), 3);
    assert_eq!(summary.email.as_deref(), Some("device@example.com"));
    assert_eq!(summary.plan.as_deref(), Some("plus"));
    assert_eq!(summary.account_id.as_deref(), Some("acct_device"));
    let selected = Accounts::load_at(Some(&auth_path), Some("Studio"), false)?;
    assert_eq!(selected.current, accounts.current);
    assert!(
        Accounts::load_at(Some(&auth_path), None, false)?
            .current
            .is_none()
    );
    let status = inspect_status_with(&ResolveEnv {
        local_auth_path: Some(auth_path),
        profile: selected.current,
        environment: Some(Credentials::from_environment("other-token", None)?),
        ..base_env()
    })
    .await;
    assert_eq!(status.summary().unwrap().email, summary.email);
    assert_eq!(status.summary().unwrap().plan, summary.plan);
    Ok(())
}

#[tokio::test]
async fn auto_sign_in_uses_device_code_when_callback_or_browser_is_unavailable() -> Result<()> {
    let occupied = TcpListener::bind((OAUTH_LOOPBACK_HOST, 0)).await?;
    let busy_port = occupied.local_addr()?.port();

    let id_token = make_jwt(&json!({
        "email": "fallback@example.com",
        "https://api.openai.com/auth": { "chatgpt_account_id": "acct_fb" }
    }));
    let access_token = make_jwt(&json!({ "exp": 1_999_000_000u64 }));
    let id_clone = id_token.clone();
    let access_clone = access_token.clone();

    let mock_issuer = Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(|| async {
                Json(json!({
                    "user_code": "FALL-BACK",
                    "device_auth_id": "dev-fb",
                    "interval": 1
                }))
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(|| async {
                Json(json!({
                    "authorization_code": "fb-code",
                    "code_verifier": "fb-verifier"
                }))
            }),
        )
        .route(
            "/oauth/token",
            post(move || {
                let id_t = id_clone.clone();
                let acc_t = access_clone.clone();
                async move {
                    Json(json!({
                        "id_token": id_t,
                        "access_token": acc_t,
                        "refresh_token": "rt_fb"
                    }))
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_issuer).await;
    });

    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("waterfall").join("auth.json");
    let config = OAuthConfig {
        issuer: format!("http://{addr}"),
        allow_http: true,
        browser_timeout: Duration::from_secs(5),
        device_window_secs: 10,
        poll_override: Some(Duration::from_millis(10)),
    };

    // The mock issuer is HTTP, so URL validation reliably fails before
    // any desktop browser can launch, even on a developer workstation.
    for (port, open_browser) in [(busy_port, false), (0, true)] {
        let mut saw_device = false;
        let summary = sign_in_with(
            &config,
            (&auth_path, &Accounts::default()),
            SignInMethod::Auto,
            port,
            open_browser,
            CancellationToken::new(),
            |progress| {
                if let SignInProgress::DeviceCode { browser_opened, .. } = progress {
                    assert!(!browser_opened);
                    saw_device = true;
                }
            },
        )
        .await?;
        assert!(saw_device);
        assert_eq!(summary.email.as_deref(), Some("fallback@example.com"));
    }
    server.abort();
    drop(occupied);
    Ok(())
}

#[tokio::test]
async fn expired_waterfall_token_refreshes_automatically_and_updates_disk() -> Result<()> {
    check_refresh(false).await?;
    check_refresh(true).await
}

async fn check_refresh(named: bool) -> Result<()> {
    let old_access = make_jwt(&json!({ "exp": 1_699_999_900u64 }));
    let new_access = make_jwt(&json!({ "exp": 1_800_000_000u64 }));
    let new_id = make_jwt(&json!({
        "email": "refreshed@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct_ref",
            "chatgpt_plan_type": "pro"
        }
    }));
    let new_access_clone = new_access.clone();
    let new_id_clone = new_id.clone();

    let mock_issuer = Router::new().route(
        "/oauth/token",
        post(move |Json(body): Json<Value>| {
            let acc = new_access_clone.clone();
            let id = new_id_clone.clone();
            async move {
                assert_eq!(body["grant_type"], "refresh_token");
                assert_eq!(body["refresh_token"], "rt_old");
                Json(json!({
                    "id_token": id,
                    "access_token": acc,
                    "refresh_token": "rt_new"
                }))
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_issuer).await;
    });

    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("waterfall").join("auth.json");
    let profile = if named {
        Accounts::default()
            .edit_at(&auth_path, AccountEdit::Add("Work".into()))?
            .current
    } else {
        None
    };
    let slot = TokenSlot {
        path: &auth_path,
        profile: profile.as_ref(),
    };
    slot.save_login(
        &StoredTokens {
            id_token: String::new(),
            access_token: old_access,
            refresh_token: "rt_old".into(),
            account_id: Some("acct_ref".into()),
            email: Some("old@example.com".into()),
            plan: None,
            expires_at: 1_699_999_900,
        },
        false,
    )?;

    let config = OAuthConfig {
        issuer: format!("http://{addr}"),
        allow_http: true,
        ..OAuthConfig::default()
    };

    // Passive status reports refreshable without contacting the network.
    let status = inspect_status_with(&ResolveEnv {
        profile: profile.clone(),
        local_auth_path: Some(auth_path.clone()),
        oauth: config.clone(),
        now_secs: Some(1_700_000_000),
        ..base_env()
    })
    .await;
    match status {
        AuthStatus::SignedIn(summary) => {
            assert!(summary.needs_refresh);
            assert!(!summary.expired);
            assert!(summary.can_sign_out);
        }
        other => panic!("expected SignedIn, got {other:?}"),
    }

    // Active resolve refreshes and writes the new tokens to disk.
    let creds = resolve_with(&ResolveEnv {
        profile: profile.clone(),
        local_auth_path: Some(auth_path.clone()),
        oauth: config,
        now_secs: Some(1_700_000_000),
        ..base_env()
    })
    .await?;
    server.abort();

    assert_eq!(creds.access_token(), new_access);
    let persisted = slot.load()?.unwrap();
    assert_eq!(persisted.refresh_token, "rt_new");
    assert_eq!(persisted.email.as_deref(), Some("refreshed@example.com"));
    assert_eq!(persisted.plan.as_deref(), Some("pro"));
    Ok(())
}

#[tokio::test]
async fn browser_sign_in_rejects_state_mismatch_and_supports_cancellation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("waterfall").join("auth.json");
    let config = OAuthConfig {
        issuer: "http://127.0.0.1:9".into(),
        allow_http: true,
        browser_timeout: Duration::from_secs(5),
        ..OAuthConfig::default()
    };

    // 1. State mismatch fails cleanly.
    let (url_tx, url_rx) = oneshot::channel::<String>();
    let url_tx = Arc::new(Mutex::new(Some(url_tx)));
    let task = {
        let config = config.clone();
        let auth_path = auth_path.clone();
        tokio::spawn(async move {
            sign_in_with(
                &config,
                (&auth_path, &Accounts::default()),
                SignInMethod::Browser,
                0,
                false,
                CancellationToken::new(),
                move |progress| {
                    if let SignInProgress::BrowserPending { auth_url } = progress
                        && let Some(tx) = url_tx.lock().unwrap().take()
                    {
                        let _ = tx.send(auth_url);
                    }
                },
            )
            .await
        })
    };
    let auth_url = timeout(Duration::from_secs(2), url_rx).await??;
    let parsed = Url::parse(&auth_url)?;
    let redirect_uri = parsed
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .unwrap()
        .1
        .into_owned();
    let resp = Client::new()
        .get(format!("{redirect_uri}?code=abc&state=wrong-state"))
        .send()
        .await?;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let err = task.await?.unwrap_err();
    assert!(err.to_string().contains("state mismatch"), "{err:#}");

    // 2. Cancellation tears down the listener promptly.
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let (started_tx, started_rx) = oneshot::channel::<()>();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let task = tokio::spawn(async move {
        sign_in_with(
            &config,
            (&auth_path, &Accounts::default()),
            SignInMethod::Browser,
            0,
            false,
            cancel_bg,
            move |progress| {
                if matches!(progress, SignInProgress::BrowserPending { .. })
                    && let Some(tx) = started_tx.lock().unwrap().take()
                {
                    let _ = tx.send(());
                }
            },
        )
        .await
    });
    timeout(Duration::from_secs(2), started_rx).await??;
    cancel.cancel();
    let err = timeout(Duration::from_secs(2), task).await??.unwrap_err();
    assert!(err.to_string().contains("canceled"), "{err:#}");
    Ok(())
}

#[tokio::test]
async fn inspect_status_reports_env_waterfall_codex_and_signed_out() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let missing_status = inspect_status_with(&ResolveEnv {
        local_auth_path: Some(dir.path().join("missing-local.json")),
        codex_home: Some(dir.path().join("missing-codex")),
        ..base_env()
    })
    .await;
    assert!(matches!(missing_status, AuthStatus::SignedOut));

    // Codex auth.json
    let codex_dir = dir.path().join("codex");
    let id_token = make_jwt(&json!({
        "email": "codex@example.com",
        "https://api.openai.com/auth": { "chatgpt_plan_type": "team" }
    }));
    write_fixture(
        &codex_dir.join("auth.json"),
        &json!({
            "tokens": {
                "id_token": id_token,
                "access_token": "codex-tok",
                "account_id": "acct-codex"
            }
        })
        .to_string(),
    )?;
    let codex_status = inspect_status_with(&ResolveEnv {
        local_auth_path: Some(dir.path().join("missing-local.json")),
        codex_home: Some(codex_dir.clone()),
        ..base_env()
    })
    .await;
    match codex_status {
        AuthStatus::SignedIn(s) => {
            assert!(!s.can_sign_out);
            assert_eq!(s.email.as_deref(), Some("codex@example.com"));
            assert_eq!(s.plan.as_deref(), Some("team"));
            assert_eq!(s.display_label(), "ChatGPT Team · codex@example.com");
        }
        other => panic!("expected Codex SignedIn, got {other:?}"),
    }

    // Env token overrides everything
    let env_status = inspect_status_with(&ResolveEnv {
        environment: Some(Credentials::from_environment("env-tok", Some("acct-env"))?),
        codex_home: Some(codex_dir),
        ..base_env()
    })
    .await;
    match env_status {
        AuthStatus::SignedIn(s) => {
            assert_eq!(s.source, AuthSource::Env);
            assert!(!s.can_sign_out);
        }
        other => panic!("expected Env SignedIn, got {other:?}"),
    }
    Ok(())
}
