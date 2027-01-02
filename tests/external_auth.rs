//! External logins end to end against a provider served by the test: an
//! OpenID Connect provider (discovery, authorize, token, userinfo) and a
//! plain OAuth2 one (token and user JSON), on loopback. The browser's side
//! is played by hand: /auth/:provider's redirect is read for its state and
//! nonce, and the provider's answer is the callback the browser would
//! follow.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{TestDb, config, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// A browser: keeps cookies between requests.
struct Browser {
    state: AppState,
    cookies: Vec<(String, String)>,
}

struct Reply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn location(&self) -> String {
        self.headers
            .iter()
            .find(|(k, _)| k == "location")
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }
}

impl Browser {
    async fn send(&mut self, method: Method, path: &str, body: &str) -> Reply {
        self.send_with(method, path, body, &[]).await
    }

    async fn send_with(
        &mut self,
        method: Method,
        path: &str,
        body: &str,
        headers: &[(&str, &str)],
    ) -> Reply {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "test.localhost");
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        if !self.cookies.is_empty() {
            let cookie: Vec<String> = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            request = request.header(header::COOKIE, cookie.join("; "));
        }
        if !body.is_empty() {
            request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        let response = discourse_rs::app(self.state.clone())
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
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
        self.send(Method::GET, path, "").await
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.cookies
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }

    /// The authentication_data cookie, decoded.
    fn authentication_data(&self) -> Value {
        let raw = self
            .cookie("authentication_data")
            .expect("authentication_data");
        let decoded = form_urlencoded::parse(format!("v={raw}").as_bytes())
            .next()
            .unwrap()
            .1
            .into_owned();
        serde_json::from_str(&decoded).unwrap()
    }
}

fn query_param(url: &str, name: &str) -> String {
    url.split_once('?')
        .and_then(|(_, q)| {
            form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default()
}

/// What the fake provider saw and answers with.
#[derive(Default)]
struct Provider {
    base: String,
    /// The nonce the authorize request carried, put in the ID token.
    nonce: String,
    token_requests: Vec<(HeaderMap, Vec<(String, String)>)>,
    userinfo_auths: Vec<String>,
    email: String,
}

type Shared = Arc<Mutex<Provider>>;

fn jwt(claims: Value) -> String {
    use base64::Engine;
    let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.unsigned",
        e.encode(json!({"alg": "RS256", "typ": "JWT"}).to_string()),
        e.encode(claims.to_string())
    )
}

async fn discovery(State(p): State<Shared>) -> Json<Value> {
    let base = p.lock().unwrap().base.clone();
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "userinfo_endpoint": format!("{base}/userinfo"),
        "end_session_endpoint": format!("{base}/logout"),
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
    }))
}

async fn token(
    State(p): State<Shared>,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> (StatusCode, Json<Value>) {
    let mut p = p.lock().unwrap();
    p.token_requests.push((headers, form.clone()));
    let code = form
        .iter()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.as_str());
    if code != Some("good-code") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        );
    }
    let now = chrono::Utc::now().timestamp();
    (
        StatusCode::OK,
        Json(json!({
            "access_token": "access-1",
            "token_type": "Bearer",
            "expires_in": 3600,
            "id_token": jwt(json!({
                "iss": p.base,
                "aud": "oidc-client",
                "sub": "sub-1",
                "exp": now + 600,
                "iat": now,
                "nonce": p.nonce,
            })),
        })),
    )
}

async fn userinfo(State(p): State<Shared>, headers: HeaderMap) -> Json<Value> {
    let mut p = p.lock().unwrap();
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    p.userinfo_auths.push(auth);
    Json(json!({
        "sub": "sub-1",
        "email": p.email,
        "email_verified": true,
        "name": "Oidc Person",
        "preferred_username": "oidcperson",
    }))
}

async fn user_json(State(p): State<Shared>, headers: HeaderMap) -> Json<Value> {
    let mut p = p.lock().unwrap();
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    p.userinfo_auths.push(auth);
    Json(json!({
        "user": {"id": 4242, "login": "oauthperson", "name": "Oauth Person", "mail": p.email},
        "verified": true,
    }))
}

async fn serve_provider(email: &str) -> Shared {
    let shared: Shared = Arc::new(Mutex::new(Provider {
        email: email.to_string(),
        ..Default::default()
    }));
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/token", post(token))
        .route("/userinfo", get(userinfo))
        .route("/user.json", get(user_json))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    shared.lock().unwrap().base = format!("http://{addr}");
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    shared
}

/// A setting as SiteSetting.set stores it, typed by its definition.
async fn set(state: &AppState, name: &str, value: &str) {
    let data_type = state
        .site_setting_defs
        .get(name)
        .unwrap_or_else(|| panic!("unknown setting {name}"))
        .data_type as i32;
    common::set_setting(&state.pool, name, data_type, value).await;
}

async fn oidc_site(db: &TestDb, email: &str) -> (AppState, Shared) {
    let provider = serve_provider(email).await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let base = provider.lock().unwrap().base.clone();
    set(
        &state,
        "openid_connect_discovery_document",
        &format!("{base}/.well-known/openid-configuration"),
    )
    .await;
    set(&state, "openid_connect_client_id", "oidc-client").await;
    set(&state, "openid_connect_client_secret", "oidc-secret").await;
    set(&state, "openid_connect_enabled", "t").await;
    set(&state, "allowed_internal_hosts", "127.0.0.1").await;
    set(&state, "auth_require_interaction", "f").await;
    (state, provider)
}

/// The provider's half: the authorize redirect's state and nonce read,
/// the browser sent back with a code.
async fn round_trip(browser: &mut Browser, provider: &Shared, path: &str, code: &str) -> Reply {
    let start = browser.get(path).await;
    assert_eq!(start.status, StatusCode::FOUND, "{}", start.body);
    let authorize = start.location();
    let base = provider.lock().unwrap().base.clone();
    assert!(authorize.starts_with(&base), "{authorize}");
    provider.lock().unwrap().nonce = query_param(&authorize, "nonce");
    let state_param = query_param(&authorize, "state");
    let name = path.trim_start_matches("/auth/");
    browser
        .get(&format!(
            "/auth/{name}/callback?code={code}&state={state_param}"
        ))
        .await
}

#[tokio::test]
async fn oidc_login_of_a_new_user_leaves_signup_data() {
    let db = TestDb::new().await;
    let (state, provider) = oidc_site(&db, "Oidc.Person@Example.com").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/oidc").await;
    let authorize = start.location();
    // Faraday's sorted query: the client, the nonce, the callback, the
    // response type, the scope and the state.
    assert_eq!(query_param(&authorize, "client_id"), "oidc-client");
    assert_eq!(
        query_param(&authorize, "redirect_uri"),
        "http://test.localhost/auth/oidc/callback"
    );
    assert_eq!(query_param(&authorize, "response_type"), "code");
    assert_eq!(query_param(&authorize, "scope"), "openid");
    assert_eq!(query_param(&authorize, "state").len(), 48);
    assert_eq!(query_param(&authorize, "nonce").len(), 64);
    let keys: Vec<String> = form_urlencoded::parse(authorize.split_once('?').unwrap().1.as_bytes())
        .map(|(k, _)| k.into_owned())
        .collect();
    assert_eq!(
        keys,
        [
            "client_id",
            "nonce",
            "redirect_uri",
            "response_type",
            "scope",
            "state"
        ]
    );
    provider.lock().unwrap().nonce = query_param(&authorize, "nonce");
    let back = browser
        .get(&format!(
            "/auth/oidc/callback?code=good-code&state={}",
            query_param(&authorize, "state")
        ))
        .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert_eq!(back.location(), "http://test.localhost/");
    // The token request: Basic auth, the code and the callback.
    {
        let p = provider.lock().unwrap();
        let (headers, form) = &p.token_requests[0];
        assert_eq!(
            headers.get(header::AUTHORIZATION).unwrap(),
            "Basic b2lkYy1jbGllbnQ6b2lkYy1zZWNyZXQ="
        );
        let get = |k: &str| form.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("grant_type").as_deref(), Some("authorization_code"));
        assert_eq!(
            get("redirect_uri").as_deref(),
            Some("http://test.localhost/auth/oidc/callback")
        );
        assert_eq!(p.userinfo_auths, ["Bearer access-1"]);
    }
    let data = browser.authentication_data();
    assert_eq!(data["email"], "oidc.person@example.com");
    assert_eq!(data["username"], "oidcperson");
    assert_eq!(data["auth_provider"], "oidc");
    assert_eq!(data["email_valid"], true);
    assert_eq!(data["name"], "Oidc Person");
    assert_eq!(data["destination_url"], "/");
    assert!(browser.cookie("_t").is_none());
    let (user_id, info): (Option<i32>, Value) = sqlx::query_as(
        "SELECT user_id, info FROM user_associated_accounts WHERE provider_name = 'oidc' AND provider_uid = 'sub-1'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(user_id, None);
    assert_eq!(info["nickname"], "oidcperson");
}

// Auth::Result#resolve_username: UserNameSuggester's candidates go
// through UsernameValidator, watched words included (Rails a3c292a9b97).
#[tokio::test]
async fn oidc_suggests_a_username_past_a_watched_word() {
    let db = TestDb::new().await;
    sqlx::query(
        "INSERT INTO watched_words (word, action, case_sensitive, created_at, updated_at) \
         VALUES ('oidcperson', 1, false, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let (state, provider) = oidc_site(&db, "Oidc.Person@Example.com").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let back = round_trip(&mut browser, &provider, "/auth/oidc", "good-code").await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert_eq!(browser.authentication_data()["username"], "oidcperson1");
}

#[tokio::test]
async fn oidc_signup_creates_an_active_account_without_a_password() {
    let db = TestDb::new().await;
    let (state, provider) = oidc_site(&db, "Signup.Person@Example.com").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/oidc").await;
    let authorize = start.location();
    provider.lock().unwrap().nonce = query_param(&authorize, "nonce");
    let back = browser
        .get(&format!(
            "/auth/oidc/callback?code=good-code&state={}",
            query_param(&authorize, "state")
        ))
        .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert_eq!(browser.authentication_data()["email_valid"], true);

    let page = browser.get("/signup").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("id=\"new-account-email\""),
        "{}",
        page.body
    );
    assert!(!page.body.contains("[en."), "{}", page.body);
    let csrf = page
        .body
        .split_once("\"csrf\":\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(token, _)| token.to_string())
        .unwrap();

    let hp = browser.get("/session/hp.json").await;
    let hp: Value = serde_json::from_str(&hp.body).unwrap();
    let challenge: String = hp["challenge"].as_str().unwrap().chars().rev().collect();
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("authenticity_token", &csrf)
        .append_pair("email", "signup.person@example.com")
        .append_pair("username", "signupperson")
        .append_pair("name", "Signup Person")
        .append_pair("password_confirmation", hp["value"].as_str().unwrap())
        .append_pair("challenge", &challenge)
        .finish();
    let created = browser.send(Method::POST, "/u.json", &body).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    let created: Value = serde_json::from_str(&created.body).unwrap();
    assert_eq!(created["success"], true, "{created}");
    assert_eq!(created["active"], true, "{created}");
    assert!(browser.cookie("_t").is_some());

    let (user_id, active, password): (i32, bool, Option<String>) = sqlx::query_as(
        "SELECT u.id, u.active, \
                (SELECT password_hash FROM user_passwords WHERE user_id = u.id) \
         FROM users u WHERE username = 'signupperson'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(active);
    assert_eq!(password, None);
    let linked: Option<i32> = sqlx::query_scalar(
        "SELECT user_id FROM user_associated_accounts WHERE provider_name = 'oidc' AND provider_uid = 'sub-1'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(linked, Some(user_id));

    // Logged in now, the signup page sends the reader home.
    let again = browser.get("/signup").await;
    assert_eq!(again.status, StatusCode::FOUND);
    assert_eq!(again.location(), "http://test.localhost/");
}

#[tokio::test]
async fn oidc_login_matches_a_verified_email_and_logs_on() {
    let db = TestDb::new().await;
    let (state, provider) = oidc_site(&db, "user1@example.com").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let back = round_trip(&mut browser, &provider, "/auth/oidc", "good-code").await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    let data = browser.authentication_data();
    assert_eq!(data["authenticated"], true, "{data}");
    assert!(browser.cookie("_t").is_some());
    let (user_id,): (Option<i32>,) = sqlx::query_as(
        "SELECT user_id FROM user_associated_accounts WHERE provider_name = 'oidc' AND provider_uid = 'sub-1'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(user_id, Some(3));
    let oauth: bool = sqlx::query_scalar(
        "SELECT authenticated_with_oauth FROM user_auth_tokens WHERE user_id = 3 ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(oauth);
    let current = browser.get("/session/current.json").await;
    assert_eq!(current.status, StatusCode::OK, "{}", current.body);
}

#[tokio::test]
async fn oidc_refuses_a_bad_state_and_a_bad_code() {
    let db = TestDb::new().await;
    let (state, provider) = oidc_site(&db, "user1@example.com").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/oidc").await;
    provider.lock().unwrap().nonce = query_param(&start.location(), "nonce");
    let back = browser
        .get("/auth/oidc/callback?code=good-code&state=not-the-state")
        .await;
    assert_eq!(back.status, StatusCode::FOUND);
    assert_eq!(
        back.location(),
        "/auth/failure?message=csrf_detected&strategy=oidc"
    );
    let failure = browser.get(&back.location()).await;
    assert!(
        failure.body.contains("the authorization timed out"),
        "{}",
        failure.body
    );
    let back = round_trip(&mut browser, &provider, "/auth/oidc", "bad-code").await;
    assert_eq!(
        back.location(),
        "/auth/failure?message=invalid_credentials&strategy=oidc"
    );
    assert!(browser.cookie("_t").is_none());
}

#[tokio::test]
async fn oidc_refuses_a_replayed_nonce() {
    let db = TestDb::new().await;
    let (state, provider) = oidc_site(&db, "user1@example.com").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/oidc").await;
    // The provider signs a nonce other than the one sent.
    provider.lock().unwrap().nonce = "someone-elses".into();
    let back = browser
        .get(&format!(
            "/auth/oidc/callback?code=good-code&state={}",
            query_param(&start.location(), "state")
        ))
        .await;
    assert_eq!(
        back.location(),
        "/auth/failure?message=jwt_nonce_verify_failed&strategy=oidc"
    );
}

#[tokio::test]
async fn oauth2_basic_fetches_the_user_json() {
    let db = TestDb::new().await;
    let provider = serve_provider("user2@example.com").await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let base = provider.lock().unwrap().base.clone();
    for (k, v) in [
        ("oauth2_client_id", "basic-client"),
        ("oauth2_client_secret", "basic-secret"),
        ("oauth2_authorize_url", &format!("{base}/authorize")),
        ("oauth2_token_url", &format!("{base}/token")),
        ("oauth2_user_json_url", &format!("{base}/user.json")),
        ("oauth2_json_user_id_path", "user.id"),
        ("oauth2_json_username_path", "user.login"),
        ("oauth2_json_name_path", "user.name"),
        ("oauth2_json_email_path", "user.mail"),
        ("oauth2_json_email_verified_path", "verified"),
        ("oauth2_scope", "read"),
        ("oauth2_enabled", "t"),
        ("allowed_internal_hosts", "127.0.0.1"),
        ("auth_require_interaction", "f"),
    ] {
        set(&state, k, v).await;
    }
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/oauth2_basic").await;
    assert_eq!(start.status, StatusCode::FOUND, "{}", start.body);
    assert_eq!(query_param(&start.location(), "scope"), "read");
    assert!(query_param(&start.location(), "nonce").is_empty());
    let back = browser
        .get(&format!(
            "/auth/oauth2_basic/callback?code=good-code&state={}",
            query_param(&start.location(), "state")
        ))
        .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    {
        let p = provider.lock().unwrap();
        let (headers, form) = &p.token_requests[0];
        // Header and body both, the plugin's default.
        assert_eq!(
            headers.get(header::AUTHORIZATION).unwrap(),
            "Basic YmFzaWMtY2xpZW50OmJhc2ljLXNlY3JldA=="
        );
        let get = |k: &str| form.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("client_id").as_deref(), Some("basic-client"));
        assert_eq!(get("client_secret").as_deref(), Some("basic-secret"));
        assert_eq!(p.userinfo_auths, ["Bearer access-1"]);
    }
    let data = browser.authentication_data();
    assert_eq!(data["authenticated"], true, "{data}");
    let (uid, user_id): (String, Option<i32>) = sqlx::query_as(
        "SELECT provider_uid, user_id FROM user_associated_accounts WHERE provider_name = 'oauth2_basic'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(uid, "4242");
    assert_eq!(user_id, Some(4));
}

#[tokio::test]
async fn interaction_required_shows_the_confirmation_page() {
    let db = TestDb::new().await;
    let (state, _provider) = oidc_site(&db, "user1@example.com").await;
    set(&state, "auth_require_interaction", "t").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let page = browser.get("/auth/oidc").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("Log in with OpenID Connect"),
        "{}",
        page.body
    );
    assert!(page.body.contains("name=\"authenticity_token\""));
    // A POST without the token is a CSRF failure.
    let post = browser.send(Method::POST, "/auth/oidc", "x=1").await;
    assert_eq!(
        post.location(),
        "/auth/failure?message=csrf_detected&strategy=oidc"
    );
    let unknown = browser.get("/auth/github").await;
    assert_eq!(unknown.status, StatusCode::FORBIDDEN);
}

/// What the fake GitHub and Google saw.
#[derive(Default)]
struct Hosted {
    base: String,
    /// Each token request's headers and form.
    token_requests: Vec<(HeaderMap, Vec<(String, String)>)>,
    /// The Accept header of the emails request.
    emails_accept: Option<String>,
    /// The service account's JWT, checked against this key.
    service_key: Option<rsa::RsaPublicKey>,
    group_pages: Vec<String>,
}

type SharedHosted = Arc<Mutex<Hosted>>;

async fn hosted_token(
    State(p): State<SharedHosted>,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> (StatusCode, Json<Value>) {
    let mut p = p.lock().unwrap();
    p.token_requests.push((headers, form.clone()));
    let get = |k: &str| form.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    if get("grant_type").as_deref() == Some("urn:ietf:params:oauth:grant-type:jwt-bearer") {
        use base64::Engine;
        use sha2::Digest;
        let jwt = get("assertion").unwrap_or_default();
        let (input, signature) = jwt.rsplit_once('.').unwrap();
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(signature)
            .unwrap();
        let mut digest_info = vec![
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
            0x01, 0x05, 0x00, 0x04, 0x20,
        ];
        digest_info.extend_from_slice(&sha2::Sha256::digest(input.as_bytes()));
        let key = p.service_key.clone().unwrap();
        if key
            .verify(
                rsa::Pkcs1v15Sign::new_unprefixed(),
                &digest_info,
                &signature,
            )
            .is_err()
        {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad jwt"})));
        }
        let claims: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(input.split_once('.').unwrap().1)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["sub"], "admin@example.com");
        assert_eq!(
            claims["scope"],
            "https://www.googleapis.com/auth/admin.directory.group.readonly"
        );
        return (
            StatusCode::OK,
            Json(json!({"access_token": "service-token", "token_type": "Bearer"})),
        );
    }
    if get("code").as_deref() != Some("good-code") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "bad_verification_code"})),
        );
    }
    (
        StatusCode::OK,
        Json(
            json!({"access_token": "hosted-token", "token_type": "bearer", "scope": "user:email"}),
        ),
    )
}

async fn hosted_github_user() -> Json<Value> {
    Json(json!({"id": 77, "login": "octo", "name": null, "avatar_url": null}))
}

async fn hosted_github_emails(State(p): State<SharedHosted>, headers: HeaderMap) -> Json<Value> {
    p.lock().unwrap().emails_accept = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Json(json!([
        {"email": "nobody-here@example.com", "primary": true, "verified": true},
        {"email": "user2@example.com", "primary": false, "verified": true},
    ]))
}

async fn hosted_google_userinfo() -> Json<Value> {
    Json(json!({
        "sub": "g-77",
        "email": "user3@example.com",
        "email_verified": true,
        "hd": "example.com",
        "picture": "https://lh3.example/p=s96-c",
    }))
}

async fn hosted_google_tokeninfo() -> Json<Value> {
    Json(json!({"aud": "gclient", "scope": "email profile"}))
}

async fn hosted_google_groups(
    State(p): State<SharedHosted>,
    axum::extract::Query(q): axum::extract::Query<Vec<(String, String)>>,
) -> Json<Value> {
    let page = q
        .iter()
        .find(|(k, _)| k == "pageToken")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    p.lock().unwrap().group_pages.push(page.clone());
    if page.is_empty() {
        Json(json!({
            "groups": [{"id": "g1", "name": "Engineering", "directMembersCount": "3"}],
            "nextPageToken": "page-2",
        }))
    } else {
        Json(json!({"groups": [{"id": "g2", "name": "Support"}]}))
    }
}

/// A site whose GitHub and Google are the test's.
async fn hosted_site(db: &TestDb) -> (AppState, SharedHosted) {
    let shared: SharedHosted = Arc::new(Mutex::new(Hosted::default()));
    let app = Router::new()
        .route("/gh/login/oauth/access_token", post(hosted_token))
        .route("/gh-api/user", get(hosted_github_user))
        .route("/gh-api/user/emails", get(hosted_github_emails))
        .route("/g-oauth/token", post(hosted_token))
        .route("/g-apis/oauth2/v3/userinfo", get(hosted_google_userinfo))
        .route("/g-apis/oauth2/v3/tokeninfo", post(hosted_google_tokeninfo))
        .route(
            "/g-admin/admin/directory/v1/groups",
            get(hosted_google_groups),
        )
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    shared.lock().unwrap().base = base.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = config(RailsEnv::Test, &[]);
    config.auth_provider_hosts = vec![
        ("https://github.com".into(), format!("{base}/gh")),
        ("https://api.github.com".into(), format!("{base}/gh-api")),
        (
            "https://oauth2.googleapis.com".into(),
            format!("{base}/g-oauth"),
        ),
        (
            "https://www.googleapis.com".into(),
            format!("{base}/g-apis"),
        ),
        (
            "https://admin.googleapis.com".into(),
            format!("{base}/g-admin"),
        ),
    ];
    let state = state(db.pool.clone(), config).await;
    set(&state, "allowed_internal_hosts", "127.0.0.1").await;
    set(&state, "auth_require_interaction", "f").await;
    (state, shared)
}

#[tokio::test]
async fn github_logs_on_by_a_verified_secondary_email() {
    let db = TestDb::new().await;
    let (state, hosted) = hosted_site(&db).await;
    set(&state, "github_client_id", "ghclient").await;
    set(&state, "github_client_secret", "abc123").await;
    set(&state, "enable_github_logins", "t").await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/github").await;
    let authorize = start.location();
    assert!(
        authorize.starts_with("https://github.com/login/oauth/authorize?"),
        "{authorize}"
    );
    assert_eq!(query_param(&authorize, "scope"), "user:email");
    let back = browser
        .get(&format!(
            "/auth/github/callback?code=good-code&state={}",
            query_param(&authorize, "state")
        ))
        .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert_eq!(back.location(), "http://test.localhost/");
    {
        let h = hosted.lock().unwrap();
        // request_body: the client's id and secret in the form, no header.
        let (headers, form) = &h.token_requests[0];
        assert!(headers.get(header::AUTHORIZATION).is_none());
        let get = |k: &str| form.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("client_id").as_deref(), Some("ghclient"));
        assert_eq!(get("client_secret").as_deref(), Some("abc123"));
        assert_eq!(
            h.emails_accept.as_deref(),
            Some("application/vnd.github.v3")
        );
    }
    assert!(browser.cookie("_t").is_some());
    let (user_id, info): (Option<i32>, Value) = sqlx::query_as(
        "SELECT user_id, info FROM user_associated_accounts WHERE provider_name = 'github'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(user_id, Some(4));
    assert_eq!(info["email"], "nobody-here@example.com");
    assert_eq!(info["nickname"], "octo");
}

#[tokio::test]
async fn google_reads_groups_through_the_service_account() {
    use rsa::pkcs8::EncodePrivateKey;
    let db = TestDb::new().await;
    let (state, hosted) = hosted_site(&db).await;
    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
    hosted.lock().unwrap().service_key = Some(key.to_public_key());
    let pem = key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF).unwrap();
    let account = json!({"client_email": "svc@example.iam", "private_key": pem.as_str()});
    for (k, v) in [
        ("google_oauth2_client_id", "gclient"),
        ("google_oauth2_client_secret", "gsecret"),
        ("google_oauth2_hd", "example.com"),
        ("google_oauth2_hd_groups", "t"),
        (
            "google_oauth2_hd_groups_service_account_admin_email",
            "admin@example.com",
        ),
        (
            "google_oauth2_hd_groups_service_account_json",
            &account.to_string(),
        ),
        ("enable_google_oauth2_logins", "t"),
    ] {
        set(&state, k, v).await;
    }
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/google_oauth2").await;
    let authorize = start.location();
    assert_eq!(query_param(&authorize, "hd"), "example.com");
    assert_eq!(query_param(&authorize, "scope"), "email profile");
    assert_eq!(query_param(&authorize, "access_type"), "offline");
    let back = browser
        .get(&format!(
            "/auth/google_oauth2/callback?code=good-code&state={}",
            query_param(&authorize, "state")
        ))
        .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert!(browser.cookie("_t").is_some());
    {
        let h = hosted.lock().unwrap();
        // The code exchanged with Basic auth, then the service account's.
        assert_eq!(
            h.token_requests[0].0.get(header::AUTHORIZATION).unwrap(),
            "Basic Z2NsaWVudDpnc2VjcmV0"
        );
        assert_eq!(h.token_requests.len(), 2);
        assert_eq!(h.group_pages, ["", "page-2"]);
    }
    let (extra, credentials): (Value, Value) = sqlx::query_as(
        "SELECT extra, credentials FROM user_associated_accounts WHERE provider_name = 'google_oauth2'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(extra["raw_groups"][0]["direct_members_count"], "3");
    assert_eq!(credentials["scope"], "email profile");
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT g.name FROM user_associated_groups ug \
         JOIN associated_groups g ON g.id = ug.associated_group_id \
         WHERE ug.user_id = 5 ORDER BY g.name",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(names, ["Engineering", "Support"]);
}

/// The fake Twitter's view of a signed request.
#[derive(Default)]
struct Tweeter {
    /// Each request's path and its Authorization params.
    seen: Vec<(String, Vec<(String, String)>)>,
}

type SharedTweeter = Arc<Mutex<Tweeter>>;

/// RFC 5849's escaping.
fn rfc3986(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The header's params, and whether its signature holds for the
/// request as the consumer addressed it (https://api.x.com).
fn check_signature(
    method: &str,
    url: &str,
    query: &[(String, String)],
    header: &str,
    token_secret: &str,
) -> (Vec<(String, String)>, bool) {
    use base64::Engine;
    use hmac::{Hmac, Mac};
    let params: Vec<(String, String)> = header
        .trim_start_matches("OAuth ")
        .split(", ")
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| {
            let v = v.trim_matches('"');
            (
                k.to_string(),
                form_urlencoded::parse(format!("v={}", v.replace('+', "%2B")).as_bytes())
                    .next()
                    .unwrap()
                    .1
                    .into_owned(),
            )
        })
        .collect();
    let signature = params
        .iter()
        .find(|(k, _)| k == "oauth_signature")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let mut signed: Vec<(String, String)> = params
        .iter()
        .filter(|(k, _)| k != "oauth_signature")
        .chain(query.iter())
        .map(|(k, v)| (rfc3986(k), rfc3986(v)))
        .collect();
    signed.sort();
    let normalized = signed
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let base = format!("{method}&{}&{}", rfc3986(url), rfc3986(&normalized));
    let key = format!("{}&{}", rfc3986("tw-secret"), rfc3986(token_secret));
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(base.as_bytes());
    let expected = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    (params, expected == signature)
}

fn auth_header(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn tw_request_token(
    State(p): State<SharedTweeter>,
    headers: HeaderMap,
) -> (StatusCode, String) {
    let (params, ok) = check_signature(
        "POST",
        "https://api.x.com/oauth/request_token",
        &[],
        &auth_header(&headers),
        "",
    );
    p.lock()
        .unwrap()
        .seen
        .push(("request_token".into(), params));
    if !ok {
        return (StatusCode::UNAUTHORIZED, String::new());
    }
    (
        StatusCode::OK,
        "oauth_token=req-tok&oauth_token_secret=req-sec&oauth_callback_confirmed=true".into(),
    )
}

async fn tw_access_token(
    State(p): State<SharedTweeter>,
    headers: HeaderMap,
) -> (StatusCode, String) {
    let (params, ok) = check_signature(
        "POST",
        "https://api.x.com/oauth/access_token",
        &[],
        &auth_header(&headers),
        "req-sec",
    );
    p.lock().unwrap().seen.push(("access_token".into(), params));
    if !ok {
        return (StatusCode::UNAUTHORIZED, String::new());
    }
    (
        StatusCode::OK,
        "oauth_token=acc-tok&oauth_token_secret=acc-sec&user_id=99&screen_name=birdie".into(),
    )
}

async fn tw_verify(
    State(p): State<SharedTweeter>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<Vec<(String, String)>>,
) -> (StatusCode, Json<Value>) {
    let (params, ok) = check_signature(
        "GET",
        "https://api.x.com/1.1/account/verify_credentials.json",
        &q,
        &auth_header(&headers),
        "acc-sec",
    );
    p.lock().unwrap().seen.push(("verify".into(), params));
    if !ok {
        return (StatusCode::UNAUTHORIZED, Json(json!({"errors": []})));
    }
    (
        StatusCode::OK,
        Json(json!({
            "screen_name": "birdie",
            "name": "Birdie",
            "email": "birdie@example.com",
            "description": "",
            "location": null,
        })),
    )
}

#[tokio::test]
async fn twitter_signs_each_step_and_leaves_signup_data() {
    let db = TestDb::new().await;
    let shared: SharedTweeter = Arc::new(Mutex::new(Tweeter::default()));
    let app = Router::new()
        .route("/oauth/request_token", post(tw_request_token))
        .route("/oauth/access_token", post(tw_access_token))
        .route("/1.1/account/verify_credentials.json", get(tw_verify))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = config(RailsEnv::Test, &[]);
    config.auth_provider_hosts = vec![("https://api.x.com".into(), base)];
    let state = state(db.pool.clone(), config).await;
    for (k, v) in [
        ("twitter_consumer_key", "tw-key"),
        ("twitter_consumer_secret", "tw-secret"),
        ("enable_twitter_logins", "t"),
        ("auth_require_interaction", "f"),
    ] {
        set(&state, k, v).await;
    }
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/twitter?lang=fr").await;
    assert_eq!(start.status, StatusCode::FOUND, "{}", start.body);
    assert_eq!(
        start.location(),
        "https://api.x.com/oauth/authenticate?lang=fr&oauth_token=req-tok"
    );
    let back = browser
        .get("/auth/twitter/callback?oauth_token=req-tok&oauth_verifier=ver-1")
        .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    {
        let seen = &shared.lock().unwrap().seen;
        let names: Vec<&str> = seen.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["request_token", "access_token", "verify"]);
        let get = |i: usize, k: &str| {
            seen[i]
                .1
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            get(0, "oauth_callback").as_deref(),
            Some("http://test.localhost/auth/twitter/callback?lang=fr")
        );
        assert_eq!(get(1, "oauth_verifier").as_deref(), Some("ver-1"));
        assert_eq!(get(1, "oauth_token").as_deref(), Some("req-tok"));
        assert_eq!(get(2, "oauth_token").as_deref(), Some("acc-tok"));
    }
    let data = browser.authentication_data();
    assert_eq!(data["email"], "birdie@example.com");
    assert_eq!(data["username"], "birdie");
    assert_eq!(data["email_valid"], true);
    // The request token was taken from the session: a replay has none.
    let replay = browser
        .get("/auth/twitter/callback?oauth_token=req-tok&oauth_verifier=ver-1")
        .await;
    assert_eq!(
        replay.location(),
        "/auth/failure?message=invalid_credentials&strategy=twitter"
    );
}

/// An RS256 JWT signed with `key`.
fn signed_jwt(claims: &Value, key: &rsa::RsaPrivateKey) -> String {
    use base64::Engine;
    use sha2::Digest;
    let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let input = format!(
        "{}.{}",
        e.encode(json!({"alg": "RS256", "typ": "JWT"}).to_string()),
        e.encode(claims.to_string())
    );
    let mut digest_info = vec![
        0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
        0x05, 0x00, 0x04, 0x20,
    ];
    digest_info.extend_from_slice(&sha2::Sha256::digest(input.as_bytes()));
    let signature = key
        .sign(rsa::Pkcs1v15Sign::new_unprefixed(), &digest_info)
        .unwrap();
    format!("{input}.{}", e.encode(signature))
}

async fn lti_site(db: &TestDb) -> (AppState, rsa::RsaPrivateKey) {
    use rsa::pkcs8::EncodePublicKey;
    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
    let public = key
        .to_public_key()
        .to_public_key_pem(rsa::pkcs8::LineEnding::LF)
        .unwrap();
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    for (k, v) in [
        ("lti_client_ids", "client-a"),
        ("lti_authorization_endpoint", "https://lms.example/auth"),
        ("lti_platform_issuer_id", "https://lms.example"),
        ("lti_platform_public_key", public.as_str()),
        ("lti_email_verified", "t"),
        ("lti_enabled", "t"),
    ] {
        set(&state, k, v).await;
    }
    (state, key)
}

/// The platform's launch: initiate, then the ID token posted back
/// across sites and resubmitted from the tool's page.
async fn lti_launch(
    browser: &mut Browser,
    key: &rsa::RsaPrivateKey,
    sub: &str,
    email: &str,
    custom: Value,
) -> Reply {
    let start = browser
        .get("/auth/lti/initiate?iss=https%3A%2F%2Flms.example&login_hint=hint&target_link_uri=%2Ft%2Fwelcome%2F5")
        .await;
    assert_eq!(start.status, StatusCode::FOUND, "{}", start.body);
    let authorize = start.location();
    assert!(
        authorize.starts_with("https://lms.example/auth?client_id=client-a&login_hint=hint&nonce=")
    );
    assert_eq!(query_param(&authorize, "response_mode"), "form_post");
    let now = chrono::Utc::now().timestamp();
    let token = signed_jwt(
        &json!({
            "iss": "https://lms.example",
            "aud": "client-a",
            "sub": sub,
            "exp": now + 300,
            "nbf": now - 10,
            "nonce": query_param(&authorize, "nonce"),
            "email": email,
            "name": "Lti Learner",
            "https://purl.imsglobal.org/spec/lti/claim/custom": custom,
        }),
        key,
    );
    let state_param = query_param(&authorize, "state");
    let form = |samesite: bool| {
        let mut s = form_urlencoded::Serializer::new(String::new());
        if samesite {
            s.append_pair("samesite", "true");
        }
        s.append_pair("state", &state_param)
            .append_pair("id_token", &token)
            .finish()
    };
    // The platform's POST comes without the session: the page resubmits it.
    let page = browser
        .send(Method::POST, "/auth/lti/callback", &form(false))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body
            .contains("<input type='hidden' name='samesite' value='true'/>")
    );
    assert!(page.body.contains("submit-on-load-lti.js"));
    browser
        .send(Method::POST, "/auth/lti/callback", &form(true))
        .await
}

#[tokio::test]
async fn lti_launch_signs_up_with_the_invite_as_destination() {
    let db = TestDb::new().await;
    let (state, key) = lti_site(&db).await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let back = lti_launch(
        &mut browser,
        &key,
        "learner-1",
        "learner@example.com",
        json!({"discourse_invite_link": "/invites/abc123"}),
    )
    .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    let data = browser.authentication_data();
    assert_eq!(data["email"], "learner@example.com");
    assert_eq!(data["email_valid"], true);
    assert_eq!(data["destination_url"], "/invites/abc123");
    let extra: Value = sqlx::query_scalar(
        "SELECT extra FROM user_associated_accounts WHERE provider_name = 'lti' AND provider_uid = 'learner-1'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(extra["raw_info"]["name"], "Lti Learner");
    // A token signed by another key is refused.
    let other = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
    let refused = lti_launch(
        &mut browser,
        &other,
        "learner-2",
        "x@example.com",
        json!({}),
    )
    .await;
    assert_eq!(
        refused.location(),
        "/auth/failure?message=token_invalid&strategy=lti"
    );
}

#[tokio::test]
async fn lti_launch_for_a_logged_in_user_connects_the_account() {
    let db = TestDb::new().await;
    let (state, key) = lti_site(&db).await;
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let csrf = browser.get("/session/csrf.json").await;
    let csrf: Value = serde_json::from_str(&csrf.body).unwrap();
    let login = form_urlencoded::Serializer::new(String::new())
        .append_pair("login", "user1")
        .append_pair("password", "password")
        .append_pair("authenticity_token", csrf["csrf"].as_str().unwrap())
        .finish();
    let logged_in = browser
        .send_with(
            Method::POST,
            "/session",
            &login,
            &[("x-requested-with", "XMLHttpRequest")],
        )
        .await;
    assert!(browser.cookie("_t").is_some(), "{}", logged_in.body);
    let back = lti_launch(
        &mut browser,
        &key,
        "learner-9",
        "elsewhere@example.com",
        json!({}),
    )
    .await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert!(
        back.location()
            .starts_with("http://test.localhost/associate/"),
        "{}",
        back.location()
    );
}

/// The fake Apple: the client secret checked against the team's key,
/// an ID token signed with the key its JWKS lists.
struct FakeApple {
    team_key: p256::ecdsa::VerifyingKey,
    id_token: String,
    jwks: Value,
    secret_ok: Vec<bool>,
}

type SharedApple = Arc<Mutex<FakeApple>>;

async fn apple_token(
    State(p): State<SharedApple>,
    Form(form): Form<Vec<(String, String)>>,
) -> Json<Value> {
    use base64::Engine;
    use p256::ecdsa::signature::Verifier;
    let mut p = p.lock().unwrap();
    let secret = form
        .iter()
        .find(|(k, _)| k == "client_secret")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let (input, sig) = secret.rsplit_once('.').unwrap();
    let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let sig = p256::ecdsa::Signature::from_slice(&e.decode(sig).unwrap()).unwrap();
    let claims: Value =
        serde_json::from_slice(&e.decode(input.split_once('.').unwrap().1).unwrap()).unwrap();
    let ok = p.team_key.verify(input.as_bytes(), &sig).is_ok()
        && claims["iss"] == "TEAM1"
        && claims["sub"] == "com.example.app";
    p.secret_ok.push(ok);
    Json(json!({"access_token": "apple-access", "token_type": "Bearer", "id_token": p.id_token}))
}

async fn apple_keys(State(p): State<SharedApple>) -> Json<Value> {
    Json(p.lock().unwrap().jwks.clone())
}

#[tokio::test]
async fn apple_signs_its_secret_and_checks_the_id_token() {
    use base64::Engine;
    use p256::pkcs8::EncodePrivateKey;
    use rsa::traits::PublicKeyParts;
    use sha2::Digest;
    let db = TestDb::new().await;
    let team = p256::ecdsa::SigningKey::random(&mut rand::thread_rng());
    let team_pem = team.to_pkcs8_pem(p256::pkcs8::LineEnding::LF).unwrap();
    let rsa_key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
    let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let jwks = json!({"keys": [{
        "kty": "RSA", "kid": "k1", "alg": "RS256",
        "n": e.encode(rsa_key.n().to_bytes_be()),
        "e": e.encode(rsa_key.e().to_bytes_be()),
    }]});
    let now = chrono::Utc::now().timestamp();
    let input = format!(
        "{}.{}",
        e.encode(json!({"alg": "RS256", "kid": "k1"}).to_string()),
        e.encode(
            json!({
                "iss": "https://appleid.apple.com",
                "aud": "com.example.app",
                "sub": "apple-1",
                "exp": now + 600,
                "email": "apple.person@example.com",
            })
            .to_string()
        )
    );
    let mut digest_info = vec![
        0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
        0x05, 0x00, 0x04, 0x20,
    ];
    digest_info.extend_from_slice(&sha2::Sha256::digest(input.as_bytes()));
    let signature = rsa_key
        .sign(rsa::Pkcs1v15Sign::new_unprefixed(), &digest_info)
        .unwrap();
    let shared: SharedApple = Arc::new(Mutex::new(FakeApple {
        team_key: *team.verifying_key(),
        id_token: format!("{input}.{}", e.encode(signature)),
        jwks,
        secret_ok: Vec::new(),
    }));
    let app = Router::new()
        .route("/auth/token", post(apple_token))
        .route("/auth/keys", get(apple_keys))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = config(RailsEnv::Test, &[]);
    config.auth_provider_hosts = vec![("https://appleid.apple.com".into(), base)];
    let state = state(db.pool.clone(), config).await;
    for (k, v) in [
        ("apple_client_id", "com.example.app"),
        ("apple_team_id", "TEAM1"),
        ("apple_key_id", "KEY1"),
        ("apple_pem", team_pem.as_str()),
        ("sign_in_with_apple_enabled", "t"),
        ("auth_require_interaction", "f"),
    ] {
        set(&state, k, v).await;
    }
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let start = browser.get("/auth/apple").await;
    let authorize = start.location();
    assert_eq!(query_param(&authorize, "response_mode"), "form_post");
    let state_param = query_param(&authorize, "state");
    // Apple posts back; the post comes back as a GET.
    let posted = browser
        .send(
            Method::POST,
            "/auth/apple/callback",
            &format!("code=good-code&state={state_param}&user=%7B%22name%22%3A%7B%22firstName%22%3A%22Ann%22%2C%22lastName%22%3A%22Apple%22%7D%7D"),
        )
        .await;
    assert_eq!(posted.status, StatusCode::FOUND);
    let again = posted.location();
    assert!(again.starts_with("http://test.localhost/auth/apple/callback?code=good-code&state="));
    let path = again.trim_start_matches("http://test.localhost");
    let back = browser.get(path).await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert_eq!(shared.lock().unwrap().secret_ok, [true]);
    let data = browser.authentication_data();
    assert_eq!(data["email"], "apple.person@example.com");
    assert_eq!(data["name"], "Ann Apple");
    assert_eq!(data["email_valid"], true);
}

#[tokio::test]
async fn the_associate_page_leads_to_the_account_tab() {
    let db = TestDb::new().await;
    let (state, _provider) = oidc_site(&db, "user1@example.com").await;
    let token = "0123456789abcdef0123456789abcdef";
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let html = [("accept", "text/html")];
    let logged_out = browser
        .send_with(Method::GET, &format!("/associate/{token}"), "", &html)
        .await;
    assert_eq!(logged_out.status, StatusCode::FOUND);
    assert_eq!(logged_out.location(), "/login");
    assert_eq!(
        browser.cookie("destination_url").as_deref(),
        Some("%2Fassociate%2F0123456789abcdef0123456789abcdef")
    );
    let csrf = browser.get("/session/csrf.json").await;
    let csrf: Value = serde_json::from_str(&csrf.body).unwrap();
    let login = form_urlencoded::Serializer::new(String::new())
        .append_pair("login", "user1")
        .append_pair("password", "password")
        .append_pair("authenticity_token", csrf["csrf"].as_str().unwrap())
        .finish();
    browser
        .send_with(
            Method::POST,
            "/session",
            &login,
            &[("x-requested-with", "XMLHttpRequest")],
        )
        .await;
    let logged_in = browser
        .send_with(Method::GET, &format!("/associate/{token}"), "", &html)
        .await;
    assert_eq!(
        logged_in.location(),
        format!("/u/user1/preferences/account?associate={token}")
    );
    let page = browser
        .send_with(Method::GET, "/u/user1/preferences/account", "", &html)
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("data-associate="), "{}", page.body);
    assert!(page.body.contains("Connect %{provider} Account"));
}

#[tokio::test]
async fn discourse_id_revoke_ends_the_users_sessions() {
    use hmac::{Hmac, Mac};
    use sha2::Digest;
    let db = TestDb::new().await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    for (k, v) in [
        ("discourse_id_client_id", "did-client"),
        ("discourse_id_client_secret", "did-secret"),
        ("enable_discourse_id", "t"),
    ] {
        set(&state, k, v).await;
    }
    sqlx::query(
        "INSERT INTO user_associated_accounts (provider_name, provider_uid, user_id, info, credentials, extra, created_at, updated_at) \
         VALUES ('discourse_id', 'did-1', 3, '{}', '{}', '{}', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO user_auth_tokens (user_id, auth_token, prev_auth_token, rotated_at, created_at, updated_at) \
         VALUES (3, 'a', 'b', now(), now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO push_subscriptions (user_id, data, created_at, updated_at) \
         VALUES (3, '{}', now(), now()), (2, '{}', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let sign = |timestamp: i64| {
        let key = format!("{:x}", sha2::Sha256::digest(b"did-secret"));
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key.as_bytes()).unwrap();
        mac.update(format!("did-client:did-1:{timestamp}").as_bytes());
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let now = chrono::Utc::now().timestamp();
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let forged = browser
        .send(
            Method::POST,
            "/auth/discourse_id/revoke",
            &format!(
                "identifier=did-1&timestamp={now}&signature={}",
                sign(now + 1)
            ),
        )
        .await;
    assert_eq!(forged.status, StatusCode::BAD_REQUEST);
    assert!(
        forged
            .body
            .contains("Signature is invalid for user id did-1")
    );
    let tokens = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM user_auth_tokens WHERE user_id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap()
    };
    assert_eq!(tokens().await, 1);
    let revoked = browser
        .send(
            Method::POST,
            "/auth/discourse_id/revoke",
            &format!("identifier=did-1&timestamp={now}&signature={}", sign(now)),
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK, "{}", revoked.body);
    assert_eq!(revoked.body, r#"{"success":true}"#);
    assert_eq!(tokens().await, 0);
    let pushed: Vec<i32> = sqlx::query_scalar("SELECT user_id FROM push_subscriptions")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(pushed, [2]);
}

#[tokio::test]
async fn a_suspended_users_login_says_why() {
    let db = TestDb::new().await;
    let (state, provider) = oidc_site(&db, "user1@example.com").await;
    sqlx::query(
        "UPDATE users SET suspended_till = '2031-03-05 10:00', suspended_at = now() WHERE id = 3",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO user_histories (action, acting_user_id, target_user_id, details, created_at, updated_at) \
         VALUES (10, 1, 3, 'Spamming the forum\nmore detail', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let back = round_trip(&mut browser, &provider, "/auth/oidc", "good-code").await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    let data = browser.authentication_data();
    assert_eq!(data["suspended"], true, "{data}");
    assert_eq!(
        data["suspended_message"],
        "Account suspended until March 5, 2031: Spamming the forum"
    );
}

/// An account registered with someone else's address, its password and
/// another provider's login with it, when the address's owner comes in by
/// a provider that verifies it: theirs alone from then on, with the
/// messages held back for the address.
#[tokio::test]
async fn a_provider_login_takes_over_an_unconfirmed_registration() {
    let db = TestDb::new().await;
    let (state, provider) = oidc_site(&db, "user1@example.com").await;
    for sql in [
        "UPDATE users SET active = FALSE, last_seen_at = NULL WHERE id = 3",
        "DELETE FROM email_tokens WHERE user_id = 3",
        "DELETE FROM single_sign_on_records WHERE user_id = 3",
        "DELETE FROM topic_allowed_users WHERE topic_id = 43 AND user_id = 3",
        "INSERT INTO user_associated_accounts (provider_name, provider_uid, user_id, last_used, info, credentials, extra, created_at, updated_at) \
         VALUES ('github', 'someone-else', 3, now(), '{}', '{}', '{}', now(), now())",
        "INSERT INTO invites (id, invite_key, email, invited_by_id, created_at, updated_at, emailed_status, max_redemptions_allowed, redemption_count, expires_at) \
         VALUES (910, 'Fixture910', 'user1@example.com', 1, now(), now(), 4, 1, 0, now() + interval '9 days')",
        "INSERT INTO topic_invites (topic_id, invite_id, deferred_recipient_id, created_at, updated_at) VALUES (43, 910, 3, now(), now())",
        "INSERT INTO invites (id, invite_key, invited_by_id, created_at, updated_at, emailed_status, max_redemptions_allowed, redemption_count, expires_at) \
         VALUES (900, 'Fixture900', 1, now(), now(), 0, 5, 1, now() + interval '9 days')",
        "INSERT INTO invited_users (user_id, invite_id, redeemed_at, created_at, updated_at) VALUES (3, 900, now(), now(), now())",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    let passwords = "SELECT count(*) FROM user_passwords WHERE user_id = 3";
    let before: i64 = sqlx::query_scalar(passwords)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(before, 1);
    let mut browser = Browser {
        state: state.clone(),
        cookies: Vec::new(),
    };
    let back = round_trip(&mut browser, &provider, "/auth/oidc", "good-code").await;
    assert_eq!(back.status, StatusCode::FOUND, "{}", back.body);
    assert_eq!(browser.authentication_data()["authenticated"], true);
    let after: i64 = sqlx::query_scalar(passwords)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(after, 0);
    let providers: Vec<String> =
        sqlx::query_scalar("SELECT provider_name FROM user_associated_accounts WHERE user_id = 3")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(providers, ["oidc"]);
    let (active, allowed): (bool, bool) = sqlx::query_as(
        "SELECT active, EXISTS (SELECT 1 FROM topic_allowed_users WHERE topic_id = 43 AND user_id = 3) \
         FROM users WHERE id = 3",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(active);
    assert!(allowed);
}

/// A developer's address makes its user an admin, so staff cannot
/// activate a signup that used it.
#[tokio::test]
async fn staff_do_not_activate_a_developers_address() {
    let db = TestDb::new().await;
    for sql in [
        "UPDATE users SET active = FALSE WHERE id IN (3, 4)",
        "INSERT INTO api_keys (user_id, created_by_id, created_at, updated_at, key_hash, truncated_key, scope_mode) \
         VALUES (NULL, 1, now(), now(), encode(sha256('all-key'), 'hex'), 'all-', 0)",
    ] {
        sqlx::query(sql).execute(&db.pool).await.unwrap();
    }
    let state = state(
        db.pool.clone(),
        config(RailsEnv::Test, &[("developer_emails", "user1@example.com")]),
    )
    .await;
    for (user, expected) in [(3, StatusCode::FORBIDDEN), (4, StatusCode::OK)] {
        let request = Request::builder()
            .method(Method::PUT)
            .uri(format!("/admin/users/{user}/activate.json"))
            .header(header::HOST, "test.localhost")
            .header("Api-Key", "all-key")
            .header("Api-Username", "admin")
            .body(Body::empty())
            .unwrap();
        let response = discourse_rs::app(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{user}");
        let active: bool = sqlx::query_scalar("SELECT active FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(active, expected == StatusCode::OK, "{user}");
    }
}
