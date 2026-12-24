//! Session confirmation's paths through the second factor, which the
//! write cases cannot follow (the 2FA page's nonce comes back in a
//! redirect): an emailed code for a user with a second factor
//! (users_controller_spec's confirm-session/second-factor examples) and
//! a login provider's confirmation where external logins must give the
//! second factor (omniauth_callbacks_controller_spec's
//! complete_confirm_session_second_factor examples), plus the refusals
//! around them.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const SECRET: &str = "JBSWY3DPEHPK3PXP";

struct Reply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    fn location(&self) -> String {
        self.headers
            .iter()
            .find(|(k, _)| k == "location")
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }
}

/// A browser: its cookies and CSRF token, its requests XHR.
struct Browser {
    state: AppState,
    cookies: Vec<(String, String)>,
    csrf: String,
}

impl Browser {
    async fn new(state: &AppState) -> Browser {
        let mut browser = Browser {
            state: state.clone(),
            cookies: Vec::new(),
            csrf: String::new(),
        };
        let csrf = browser.send(Method::GET, "/session/csrf.json", &[]).await;
        browser.csrf = csrf.json()["csrf"].as_str().unwrap().to_string();
        browser
    }

    async fn send(&mut self, method: Method, path: &str, form: &[(&str, &str)]) -> Reply {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "test.localhost")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("X-CSRF-Token", &self.csrf);
        if !self.cookies.is_empty() {
            let cookie: Vec<String> = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            request = request.header(header::COOKIE, cookie.join("; "));
        }
        let body = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        let response = discourse_rs::app(self.state.clone())
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        for (k, v) in &headers {
            if k != "set-cookie" {
                continue;
            }
            let (pair, attrs) = v.split_once(';').unwrap_or((v, ""));
            let (name, value) = pair.split_once('=').unwrap();
            self.cookies.retain(|(n, _)| n != name);
            if !attrs.contains("max-age=0") && !value.is_empty() {
                self.cookies.push((name.to_string(), value.to_string()));
            }
        }
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn get(&mut self, path: &str) -> Reply {
        self.send(Method::GET, path, &[]).await
    }

    async fn post(&mut self, path: &str, form: &[(&str, &str)]) -> Reply {
        self.send(Method::POST, path, form).await
    }

    /// A password login, its five minutes of trust then spent: the
    /// session needs confirming again.
    async fn login(&mut self, username: &str) {
        let pool = self.state.pool.clone();
        let salt: String = sqlx::query_scalar(
            "SELECT p.password_salt FROM user_passwords p JOIN users u ON u.id = p.user_id \
             WHERE u.username_lower = lower($1)",
        )
        .bind(username)
        .fetch_one(&pool)
        .await
        .unwrap();
        let algorithm = "$pbkdf2-sha256$i=1,l=32$";
        let hash =
            discourse_rs::session::token::hash_password("password", &salt, algorithm).unwrap();
        sqlx::query(
            "UPDATE user_passwords SET password_hash = $2, password_algorithm = $3 \
             WHERE user_id = (SELECT id FROM users WHERE username_lower = lower($1))",
        )
        .bind(username)
        .bind(hash)
        .bind(algorithm)
        .execute(&pool)
        .await
        .unwrap();
        let reply = self
            .post(
                "/session.json",
                &[("login", username), ("password", "password")],
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert!(self.trusted().await, "a fresh login is trusted");
        sqlx::query(
            "DELETE FROM discourse_rs.server_sessions WHERE key LIKE '%fresh-login-session'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(!self.trusted().await);
    }

    async fn trusted(&mut self) -> bool {
        self.get("/u/trusted-session.json").await.json()["success"] == "OK"
    }
}

async fn site() -> (TestDb, AppState) {
    let db = TestDb::new().await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    (db, state)
}

async fn set(state: &AppState, name: &str, value: &str) {
    let data_type = state
        .site_setting_defs
        .get(name)
        .unwrap_or_else(|| panic!("unknown setting {name}"))
        .data_type as i32;
    common::set_setting(&state.pool, name, data_type, value).await;
}

/// An authenticator app for the user.
async fn add_totp(state: &AppState, username: &str) {
    sqlx::query(
        "INSERT INTO user_second_factors (user_id, method, data, enabled, created_at, updated_at, name) \
         SELECT id, 1, $2, true, now(), now(), 'app' FROM users WHERE username = $1",
    )
    .bind(username)
    .bind(SECRET)
    .execute(&state.pool)
    .await
    .unwrap();
}

fn totp() -> String {
    discourse_rs::second_factor::code_at(SECRET, discourse_rs::clock::now().timestamp()).unwrap()
}

/// The last code send_session_confirmation_code was given.
async fn emailed_code(state: &AppState) -> String {
    sqlx::query_scalar(
        "SELECT args->>'code' FROM discourse_rs.jobs WHERE name = 'send_session_confirmation_code' \
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap()
}

/// /session/2fa with the authenticator's code.
async fn pass_second_factor(browser: &mut Browser, nonce: &str) {
    let code = totp();
    let done = browser
        .post(
            "/session/2fa.json",
            &[
                ("nonce", nonce),
                ("second_factor_method", "1"),
                ("second_factor_token", &code),
            ],
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.json()["ok"], true, "{}", done.body);
}

#[tokio::test]
async fn an_emailed_code_for_a_second_factor_user_goes_through_the_second_factor() {
    let (_db, state) = site().await;
    let mut browser = Browser::new(&state).await;
    browser.login("user1").await;
    add_totp(&state, "user1").await;
    let methods = browser.get("/u/trusted-session.json").await.json();
    assert_eq!(methods["methods"]["email_code"], true, "{methods}");

    let sent = browser
        .post("/u/confirm-session/email-code.json", &[])
        .await;
    assert_eq!(
        sent.json(),
        json!({"success": "OK", "email": "user1@example.com"})
    );
    let code = emailed_code(&state).await;
    let confirm = browser
        .post(
            "/u/confirm-session.json",
            &[
                ("login_code", &code),
                ("origin", "/u/user1/preferences/security"),
            ],
        )
        .await;
    assert_eq!(confirm.status, StatusCode::FORBIDDEN, "{}", confirm.body);
    let nonce = confirm.json()["second_factor_challenge_nonce"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!browser.trusted().await, "not before the second factor");

    // The continuation before the second factor is refused.
    let early = browser
        .post(
            "/u/confirm-session/second-factor.json",
            &[("second_factor_nonce", &nonce)],
        )
        .await;
    assert_eq!(early.status, StatusCode::UNAUTHORIZED, "{}", early.body);

    let show = browser
        .get(&format!("/session/2fa.json?nonce={nonce}"))
        .await;
    assert_eq!(show.status, StatusCode::OK, "{}", show.body);
    assert_eq!(
        show.json()["description"],
        "Confirm your two-factor authentication to verify your identity and continue.",
        "{}",
        show.body
    );
    pass_second_factor(&mut browser, &nonce).await;
    let done = browser
        .post(
            "/u/confirm-session/second-factor.json",
            &[("second_factor_nonce", &nonce)],
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(
        done.json(),
        json!({"redirect_url": "/u/user1/preferences/security"})
    );
    assert!(browser.trusted().await);

    // The challenge is spent.
    let again = browser
        .post(
            "/u/confirm-session/second-factor.json",
            &[("second_factor_nonce", &nonce)],
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_FOUND, "{}", again.body);
}

#[tokio::test]
async fn the_code_step_keeps_only_a_local_origin() {
    let (_db, state) = site().await;
    let mut browser = Browser::new(&state).await;
    browser.login("user1").await;
    add_totp(&state, "user1").await;
    for (origin, kept) in [
        ("https://evil.example.com/steal", "/"),
        ("//evil.example.com/x", "/"),
        ("/session/2fa?nonce=x", "/"),
        ("/login", "/"),
        ("/auth/github", "/"),
        ("/t/some-topic/12?page=2", "/t/some-topic/12?page=2"),
    ] {
        browser
            .post("/u/confirm-session/email-code.json", &[])
            .await;
        let code = emailed_code(&state).await;
        let confirm = browser
            .post(
                "/u/confirm-session.json",
                &[("login_code", &code), ("origin", origin)],
            )
            .await;
        let nonce = confirm.json()["second_factor_challenge_nonce"]
            .as_str()
            .unwrap_or_else(|| panic!("{}", confirm.body))
            .to_string();
        pass_second_factor(&mut browser, &nonce).await;
        let done = browser
            .post(
                "/u/confirm-session/second-factor.json",
                &[("second_factor_nonce", &nonce)],
            )
            .await;
        assert_eq!(done.json()["redirect_url"], kept, "{origin}");
        // The authenticator's code is spent for this window.
        sqlx::query("UPDATE user_second_factors SET last_used = NULL")
            .execute(&state.pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_email_code_needs_local_logins_by_email_and_a_browser_session() {
    let (_db, state) = site().await;
    let mut browser = Browser::new(&state).await;
    browser.login("user1").await;
    set(&state, "enable_local_logins_via_email", "f").await;
    let methods = browser.get("/u/trusted-session.json").await.json();
    assert_eq!(methods["methods"]["email_code"], false, "{methods}");
    let refused = browser
        .post("/u/confirm-session/email-code.json", &[])
        .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.body);
    let refused = browser
        .post("/u/confirm-session.json", &[("login_code", "123456")])
        .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.body);

    // An admin API key acting as the user has no browser session to trust.
    set(&state, "enable_local_logins_via_email", "t").await;
    use sha2::{Digest, Sha256};
    let key = "confirm-session-key";
    sqlx::query(
        "INSERT INTO api_keys (created_by_id, created_at, updated_at, key_hash, truncated_key) \
         VALUES (1, now(), now(), $1, 'conf')",
    )
    .bind(format!("{:x}", Sha256::digest(key.as_bytes())))
    .execute(&state.pool)
    .await
    .unwrap();
    let response = discourse_rs::app(state.clone())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/u/confirm-session/email-code.json")
                .header(header::HOST, "test.localhost")
                .header("Api-Key", key)
                .header("Api-Username", "user1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// A fake GitHub whose user is `uid` (GitHub's strategy carries the uid
/// into the callback, which a provider's confirmation checks before
/// after_authenticate).
#[derive(Default)]
struct Provider {
    uid: i64,
}

type Shared = Arc<Mutex<Provider>>;

async fn token() -> Json<Value> {
    Json(json!({"access_token": "gh-token", "token_type": "bearer", "scope": "user:email"}))
}

async fn github_user(State(p): State<Shared>, _headers: HeaderMap) -> Json<Value> {
    let uid = p.lock().unwrap().uid;
    Json(json!({"id": uid, "login": "user2-gh", "name": null, "avatar_url": null}))
}

async fn github_emails() -> Json<Value> {
    Json(json!([{"email": "user2@example.com", "primary": true, "verified": true}]))
}

async fn github_site(db: &TestDb, uid: i64) -> (AppState, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Provider { uid }));
    let app = Router::new()
        .route("/gh/login/oauth/access_token", post(token))
        .route("/gh-api/user", get(github_user))
        .route("/gh-api/user/emails", get(github_emails))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = config(RailsEnv::Test, &[]);
    config.auth_provider_hosts = vec![
        ("https://github.com".into(), format!("{base}/gh")),
        ("https://api.github.com".into(), format!("{base}/gh-api")),
    ];
    let state = state(db.pool.clone(), config).await;
    for (k, v) in [
        ("github_client_id", "ghclient1"),
        ("github_client_secret", "abc123"),
        ("enable_github_logins", "t"),
        ("allowed_internal_hosts", "127.0.0.1"),
        ("auth_require_interaction", "f"),
    ] {
        set(&state, k, v).await;
    }
    // user2's GitHub account.
    sqlx::query(
        "INSERT INTO user_associated_accounts (provider_name, provider_uid, user_id, info, credentials, extra, created_at, updated_at) \
         VALUES ('github', '1002', 4, '{}', '{}', '{}', now() - interval '1 day', now() - interval '1 day')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    (state, shared)
}

fn query_param(url: &str, name: &str) -> String {
    let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
    form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// ConfirmSession's provider button, then the provider's answer.
async fn confirm_with_provider(browser: &mut Browser, origin: &str) -> Reply {
    let start = browser
        .post(
            "/auth/github",
            &[("confirm_session", "true"), ("origin", origin)],
        )
        .await;
    assert_eq!(start.status, StatusCode::FOUND, "{}", start.body);
    let state_param = query_param(&start.location(), "state");
    browser
        .get(&format!(
            "/auth/github/callback?code=good-code&state={state_param}"
        ))
        .await
}

#[tokio::test]
async fn a_provider_confirms_the_session_after_the_second_factor() {
    let db = TestDb::new().await;
    let (state, _provider) = github_site(&db, 1002).await;
    let mut browser = Browser::new(&state).await;
    browser.login("user2").await;
    add_totp(&state, "user2").await;
    let methods = browser.get("/u/trusted-session.json").await.json();
    assert_eq!(methods["methods"]["external_providers"], json!(["github"]));

    let back = confirm_with_provider(&mut browser, "/u/user2/preferences/security").await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    let location = back.location();
    assert!(location.contains("/session/2fa?nonce="), "{location}");
    let nonce = query_param(&location, "nonce");
    assert!(!browser.trusted().await);

    pass_second_factor(&mut browser, &nonce).await;
    let done = browser
        .post(
            "/auth/confirm-session/second-factor.json",
            &[("second_factor_nonce", &nonce)],
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(
        done.json(),
        json!({"redirect_url": "/u/user2/preferences/security", "reload": true})
    );
    assert!(browser.trusted().await);
    // Still the same user, still logged in.
    let current = browser.get("/session/current.json").await.json();
    assert_eq!(current["current_user"]["username"], "user2");
}

#[tokio::test]
async fn the_provider_continuation_is_void_once_the_account_changed() {
    let db = TestDb::new().await;
    let (state, _provider) = github_site(&db, 1002).await;
    let mut browser = Browser::new(&state).await;
    browser.login("user2").await;
    add_totp(&state, "user2").await;
    let back = confirm_with_provider(&mut browser, "/").await;
    let nonce = query_param(&back.location(), "nonce");
    pass_second_factor(&mut browser, &nonce).await;
    // A password changed meanwhile.
    sqlx::query(
        "UPDATE user_passwords SET updated_at = now() + interval '1 second' WHERE user_id = 4",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let done = browser
        .post(
            "/auth/confirm-session/second-factor.json",
            &[("second_factor_nonce", &nonce)],
        )
        .await;
    assert_eq!(done.status, StatusCode::FORBIDDEN, "{}", done.body);
    assert!(!browser.trusted().await);
}

#[tokio::test]
async fn a_provider_confirmation_needs_the_same_browser_and_account() {
    let db = TestDb::new().await;
    let (state, provider) = github_site(&db, 1002).await;
    set(&state, "enforce_second_factor_on_external_auth", "f").await;

    // Another of the provider's accounts.
    provider.lock().unwrap().uid = 1003;
    let mut browser = Browser::new(&state).await;
    browser.login("user2").await;
    let back = confirm_with_provider(&mut browser, "/").await;
    assert_eq!(back.status, StatusCode::OK, "{}", back.body);
    assert!(
        back.body
            .contains("The GitHub account you signed in with does not match your current account."),
        "{}",
        back.body
    );
    assert!(!browser.trusted().await);

    // A new login on the way: another token than the one that asked.
    provider.lock().unwrap().uid = 1002;
    let start = browser
        .post("/auth/github", &[("confirm_session", "true")])
        .await;
    let state_param = query_param(&start.location(), "state");
    browser.login("user2").await;
    let back = browser
        .get(&format!(
            "/auth/github/callback?code=good-code&state={state_param}"
        ))
        .await;
    assert!(
        back.body
            .contains("Unable to confirm your identity. Please try again."),
        "{}",
        back.body
    );
    assert!(!browser.trusted().await);

    // The right account on the same browser: confirmed, back where asked.
    let back = confirm_with_provider(&mut browser, "/u/user2/preferences/security").await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert!(
        back.location().ends_with("/u/user2/preferences/security"),
        "{}",
        back.location()
    );
    assert!(browser.trusted().await);
}
