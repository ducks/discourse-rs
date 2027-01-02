//! Local login and the session cookie: CSRF, POST /session, the `_t`
//! cookie resolving to a user, rotation, logout, and what the login gate
//! does for a logged-in user. The seeded users' password is "password".

use crate::common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use discourse_rs::session::token::hash_token;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const BOOL: i32 = 5;

/// A browser-ish client: keeps cookies between requests.
struct Client {
    state: AppState,
    cookies: Vec<(String, String)>,
    csrf: Option<String>,
}

struct Reply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    fn set_cookies(&self) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k == "set-cookie")
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

impl Client {
    fn new(state: AppState) -> Client {
        Client {
            state,
            cookies: Vec::new(),
            csrf: None,
        }
    }

    async fn send(
        &mut self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Reply {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "test.localhost");
        if !self.cookies.is_empty() {
            let cookie: Vec<String> = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            request = request.header(header::COOKIE, cookie.join("; "));
        }
        if let Some(token) = &self.csrf {
            request = request.header("x-csrf-token", token.as_str());
        }
        for (k, v) in headers {
            request = request.header(*k, *v);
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
        self.send(Method::GET, path, &[], "").await
    }

    async fn fetch_csrf(&mut self) -> Reply {
        let reply = self.get("/session/csrf.json").await;
        self.csrf = reply.json()["csrf"].as_str().map(str::to_string);
        reply
    }

    async fn login(&mut self, login: &str, password: &str) -> Reply {
        if self.csrf.is_none() {
            self.fetch_csrf().await;
        }
        self.send(
            Method::POST,
            "/session",
            &[("x-requested-with", "XMLHttpRequest")],
            &format!("login={login}&password={password}"),
        )
        .await
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        self.cookies
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

#[tokio::test]
async fn csrf_and_current_for_an_anonymous_visitor() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body, "");
    assert!(
        reply
            .headers
            .iter()
            .any(|(k, v)| k == "content-type" && v.starts_with("text/plain"))
    );

    let reply = client.fetch_csrf().await;
    assert_eq!(reply.status, StatusCode::OK);
    let token = reply.json()["csrf"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 86);
    assert!(
        reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("_forum_session=")
                && c.contains("HttpOnly")
                && c.contains("SameSite=Lax"))
    );
    // A second call issues a new mask on the same session, no new cookie.
    let again = client.fetch_csrf().await;
    assert_ne!(again.json()["csrf"], token);
    assert!(again.set_cookies().is_empty());

    // Without a token the login is refused the way Rails does it.
    client.csrf = None;
    let reply = client
        .send(
            Method::POST,
            "/session",
            &[("x-requested-with", "XMLHttpRequest")],
            "login=user1&password=password",
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.body, "[\"BAD CSRF\"]");
}

#[tokio::test]
async fn logs_in_and_sets_a_rails_compatible_auth_cookie() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let json = reply.json();
    assert!(json.get("error").is_none(), "{}", reply.body);
    assert_eq!(json["user"]["username"], "user1");
    assert!(
        reply
            .headers
            .iter()
            .any(|(k, v)| k == "x-discourse-username" && v == "user1")
    );
    let auth = reply
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("_t="))
        .expect("_t cookie")
        .to_string();
    assert!(
        auth.contains("; path=/")
            && auth.contains("HttpOnly")
            && auth.contains("SameSite=Lax")
            && auth.contains("expires="),
        "{auth}"
    );

    // The cookie decrypts with our key and names the token row.
    let raw = client.cookie("_t").unwrap();
    let map = app_state.keys.codec.decrypt("_t", raw).unwrap();
    let token = map["token"].as_str().unwrap();
    assert_eq!(token.len(), 32);
    assert_eq!(map["user_id"].as_i64(), Some(3));
    let stored: (String, String, bool) =
        sqlx::query_as("SELECT auth_token, prev_auth_token, auth_token_seen FROM user_auth_tokens WHERE user_id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored.0, hash_token(token, &app_state.keys.secret_key_base));
    assert_eq!(stored.0, stored.1);
    assert!(!stored.2);
    let logged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM user_auth_token_logs WHERE action = 'generate' AND user_id = 3",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(logged, 1);

    // The session now resolves, and the first use marks the token seen.
    let reply = client.get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["current_user"]["username"], "user1");
    assert_eq!(reply.json()["current_user"]["login_method"], "local");
    let seen: bool =
        sqlx::query_scalar("SELECT auth_token_seen FROM user_auth_tokens WHERE user_id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(seen);

    // Logout deletes the row and clears the cookie.
    let reply = client
        .send(
            Method::DELETE,
            "/session/user1",
            &[("x-requested-with", "XMLHttpRequest")],
            "",
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["redirect_url"], "/");
    assert!(
        reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("_t=;") && c.contains("max-age=0"))
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM user_auth_tokens WHERE user_id = 3")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert!(client.cookie("_t").is_none());
    let reply = client.get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

/// The account's own second factor limit refuses only whoever has its
/// password: to anyone else it would tell that the login exists.
#[tokio::test]
async fn the_accounts_second_factor_limit_needs_its_password() {
    let db = TestDb::new().await;
    let mut cfg = config(RailsEnv::Test, &[]);
    cfg.rate_limits = true;
    let mut client = Client::new(state(db.pool.clone(), cfg).await);
    let limiter =
        discourse_rs::rate_limiter::RateLimiter::new(None, "second-factor-min-user1", 6, 60);
    for _ in 0..6 {
        assert!(limiter.performed(&db.pool, true).await.unwrap().is_ok());
    }
    let with_code = |password: &str| format!("{password}&second_factor_token=000000");
    let reply = client.login("user1", &with_code("wrong")).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        reply.json()["error"],
        "Incorrect username, email or password"
    );
    let reply = client.login("user1", &with_code("password")).await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        reply.body
    );
}

#[tokio::test]
async fn login_errors_match_rails() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    for (login, password) in [
        ("user1", "wrong"),
        ("nobody", "password"),
        ("user1", &"x".repeat(201)),
    ] {
        let reply = client.login(login, password).await;
        assert_eq!(reply.status, StatusCode::OK, "{login}");
        assert_eq!(
            reply.json()["error"],
            "Incorrect username, email or password",
            "{login}"
        );
        assert!(
            reply.set_cookies().iter().all(|c| !c.starts_with("_t=")),
            "{login}"
        );
    }
    let reply = client.login("user1", "").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json()["errors"][0],
        "param is missing or the value is empty or invalid: password"
    );

    // Leading @, surrounding spaces, and the email all log in.
    let email: String =
        sqlx::query_scalar("SELECT email FROM user_emails WHERE user_id = 3 AND \"primary\"")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    for login in ["%40user1", "+user1+", &email.replace('@', "%40"), "USER1"] {
        let reply = client.login(login, "password").await;
        assert_eq!(
            reply.json()["user"]["username"],
            "user1",
            "{login}: {}",
            reply.body
        );
    }

    // Deactivated users are told to activate; unapproved ones to wait.
    sqlx::query("UPDATE users SET active = false WHERE id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.json()["reason"], "not_activated");
    assert_eq!(reply.json()["current_email"], email);
    sqlx::query("UPDATE users SET active = true WHERE id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    set_setting(&db.pool, "must_approve_users", BOOL, "t").await;
    let reply = client.login("user1", "password").await;
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap()
            .contains("hasn't been approved"),
        "{}",
        reply.body
    );
    let reply = client.login("admin", "password").await;
    assert_eq!(
        reply.json()["user"]["username"],
        "admin",
        "admins skip approval"
    );
    set_setting(&db.pool, "must_approve_users", BOOL, "f").await;

    // An expired password matches but is reported expired.
    sqlx::query("UPDATE user_passwords SET password_expired_at = now() WHERE user_id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    let reply = client.login("user1", "password").await;
    assert_eq!(
        reply.json(),
        serde_json::json!({"error": "expired", "reason": "expired"})
    );

    set_setting(&db.pool, "enable_local_logins", BOOL, "f").await;
    let reply = client.login("admin", "password").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.json()["error_type"], "invalid_access");
}

#[tokio::test]
async fn sessions_rotate_expire_and_drop_suspended_users() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let first = client.cookie("_t").unwrap().to_string();
    client.get("/session/current.json").await; // marks seen

    // Eleven minutes after a seen rotation, the next request rotates.
    sqlx::query(
        "UPDATE user_auth_tokens SET rotated_at = now() - interval '11 minutes' WHERE user_id = 3",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let reply = client.get("/latest.json").await;
    assert_eq!(reply.status, StatusCode::OK);
    let rotated = reply
        .set_cookies()
        .into_iter()
        .find(|c| c.starts_with("_t="))
        .expect("rotated cookie")
        .to_string();
    assert_ne!(rotated.split(';').next().unwrap(), format!("_t={first}"));
    let (auth, prev, seen): (String, String, bool) =
        sqlx::query_as("SELECT auth_token, prev_auth_token, auth_token_seen FROM user_auth_tokens WHERE user_id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_ne!(auth, prev);
    assert!(!seen);
    let old_token = app_state.keys.codec.decrypt("_t", &first).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        prev,
        hash_token(&old_token, &app_state.keys.secret_key_base)
    );

    // The previous cookie still authenticates until the new one is seen.
    let mut stale = Client::new(app_state.clone());
    stale.cookies.push(("_t".into(), first.clone()));
    let reply = stale.get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    // A cookie older than maximum_session_age is dead, and gets cleared.
    sqlx::query(
        "UPDATE user_auth_tokens SET rotated_at = now() - interval '61 days' WHERE user_id = 3",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let reply = client.get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(
        reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("_t=;") && c.contains("max-age=0")),
        "{:?}",
        reply.set_cookies()
    );

    // A suspended user with a valid token is anonymous.
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    sqlx::query("UPDATE users SET suspended_till = now() + interval '2 days' WHERE id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    let reply = client.get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    // A tampered cookie is anonymous too.
    let mut bad = Client::new(app_state.clone());
    let mut chars: Vec<char> = first.chars().collect();
    chars.swap(5, 6);
    bad.cookies.push(("_t".into(), chars.into_iter().collect()));
    assert_eq!(
        bad.get("/session/current.json").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn logged_in_users_pass_the_login_gate_and_update_last_seen() {
    let db = TestDb::new().await;
    // The seed may already hold a visit for today (the reference was
    // browsed the day it was snapshotted); the test wants a first visit.
    sqlx::query("DELETE FROM user_visits WHERE user_id = 3 AND visited_at = now()::date")
        .execute(&db.pool)
        .await
        .unwrap();
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;

    // Logging in records nothing; a plain navigation records the visit;
    // XHR without Discourse-Present does not.
    let before: (Option<chrono::NaiveDateTime>, i32) =
        sqlx::query_as("SELECT u.last_seen_at, s.days_visited FROM users u JOIN user_stats s ON s.user_id = u.id WHERE u.id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    client
        .send(
            Method::GET,
            "/latest.json",
            &[("x-requested-with", "XMLHttpRequest")],
            "",
        )
        .await;
    let mid: (Option<chrono::NaiveDateTime>, i32) =
        sqlx::query_as("SELECT u.last_seen_at, s.days_visited FROM users u JOIN user_stats s ON s.user_id = u.id WHERE u.id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        before, mid,
        "xhr without Discourse-Present leaves last seen alone"
    );
    client.get("/latest").await;
    let after: (Option<chrono::NaiveDateTime>, i32) =
        sqlx::query_as("SELECT u.last_seen_at, s.days_visited FROM users u JOIN user_stats s ON s.user_id = u.id WHERE u.id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(after.0 > before.0, "{before:?} -> {after:?}");
    assert_eq!(after.1, before.1 + 1);
    let visits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM user_visits WHERE user_id = 3 AND visited_at = now()::date",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(visits, 1);

    // POST /login is the hidden form the client submits afterwards.
    // The gate lets a session through and still lets others log in.
    set_setting(&db.pool, "login_required", BOOL, "t").await;
    assert_eq!(client.get("/latest.json").await.status, StatusCode::OK);
    let mut anon = Client::new(app_state.clone());
    assert_eq!(anon.get("/latest.json").await.status, StatusCode::FORBIDDEN);
    let reply = anon.login("user0", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let reply = client
        .send(
            Method::POST,
            "/login",
            &[],
            "username=user1&password=x&redirect=%2Ft%2Ffoo%2F5",
        )
        .await;
    assert_eq!(reply.status, StatusCode::FOUND);
    assert!(
        reply
            .headers
            .iter()
            .any(|(k, v)| k == "location" && v == "http://test.localhost/t/foo/5")
    );
    let reply = client
        .send(
            Method::POST,
            "/login",
            &[],
            "redirect=https%3A%2F%2Fevil.test%2F",
        )
        .await;
    assert!(
        reply
            .headers
            .iter()
            .any(|(k, v)| k == "location" && v == "http://test.localhost/")
    );
}

#[tokio::test]
async fn pages_carry_the_viewer_and_the_logout_form_works() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;

    // Anonymous: the anon class, a login link, no CSRF meta, cacheable.
    let mut anon = Client::new(app_state.clone());
    let reply = anon.get("/latest").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply.body.contains(
            r#"<html lang="en" class="text-size-normal anon no-touch discourse-no-touch desktop-view not-mobile-device">"#
        ),
        "{}",
        reply.body
    );
    assert!(
        reply
            .body
            .contains(r#"class="btn btn-icon-text btn-primary btn-small login-button""#)
    );
    assert!(!reply.body.contains("csrf-token"));
    assert!(
        !reply
            .headers
            .iter()
            .any(|(k, _)| k == "x-discourse-username")
    );

    // Logged in: the viewer block with a masked CSRF token and no caching.
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let reply = client.get("/t/parity-fixture-replies-and-posters/35").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply.body.contains(
            r#"<html lang="en" class="text-size-normal no-touch discourse-no-touch desktop-view not-mobile-device">"#
        ),
        "{}",
        reply.body
    );
    // The avatar button, with the avatar Rails shows user1 (the reference's
    // header).
    assert!(reply.body.contains(r#"id="toggle-current-user""#));
    assert!(
        reply
            .body
            .contains(r#"src="/letter_avatar_proxy/v4/letter/u/5daacb/48.png" class="avatar""#),
        "{}",
        reply.body
    );
    let token = reply
        .body
        .split(r#"<meta name="csrf-token" content=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("csrf meta")
        .to_string();
    assert_eq!(token.len(), 86, "{token}");
    assert!(
        reply
            .headers
            .contains(&("x-discourse-username".into(), "user1".into()))
    );
    assert!(
        reply
            .headers
            .contains(&("cache-control".into(), "no-cache, no-store".into()))
    );

    // The logout form posts _method=delete with the page's token.
    let reply = client
        .send(
            Method::POST,
            "/session/user1",
            &[("content-type", "application/x-www-form-urlencoded")],
            &format!("_method=delete&authenticity_token={token}"),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    let tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM user_auth_tokens WHERE user_id = 3")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(tokens, 0);
}

#[tokio::test]
async fn recent_notifications_bump_the_seen_id_unless_silent() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;

    let reply = client
        .get("/notifications.json?recent=true&silent=true")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let json = reply.json();
    assert_eq!(json["seen_notification_id"], 0);
    let ids: Vec<i64> = json["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_i64().unwrap())
        .collect();
    // Unread high priority first (the bookmark reminder is the newest),
    // then unread non-likes, the like, the read one.
    assert_eq!(ids, vec![29, 26, 24, 23, 32, 30, 27, 12, 28, 9]);

    // Without `silent` the newest visible id is recorded on the user.
    let reply = client.get("/notifications.json?recent=true&limit=3").await;
    let json = reply.json();
    assert_eq!(json["seen_notification_id"], 32);
    assert_eq!(json["notifications"].as_array().unwrap().len(), 3);
    let seen: i64 = sqlx::query_scalar("SELECT seen_notification_id FROM users WHERE id = 3")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(seen, 32);
    // And the counters current.json derives from it follow.
    let reply = client
        .send(
            Method::GET,
            "/session/current.json",
            &[("x-requested-with", "XMLHttpRequest")],
            "",
        )
        .await;
    let current = reply.json();
    assert_eq!(current["current_user"]["unread_notifications"], 0);
    assert_eq!(
        current["current_user"]["unread_high_priority_notifications"],
        4
    );
    assert_eq!(current["current_user"]["seen_notification_id"], 32);

    // Anonymous: 403 not_logged_in, like Rails' requires_login.
    let mut anon = Client::new(app_state);
    let reply = anon.get("/notifications.json").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.json()["error_type"], "not_logged_in");
}

#[tokio::test]
async fn private_messages_open_for_participants_only() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;

    let mut user1 = Client::new(app_state.clone());
    user1.login("user1", "password").await;
    let reply = user1
        .get("/t/parity-fixture-pm-admin-to-user1-and-user2/43.json")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let json = reply.json();
    // details.allowed_users: the direct members, order left to Postgres.
    let mut allowed: Vec<i64> = json["details"]["allowed_users"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["id"].as_i64().unwrap())
        .collect();
    allowed.sort_unstable();
    assert_eq!(allowed, vec![1, 3, 4]);
    assert_eq!(json["details"]["allowed_groups"], serde_json::json!([]));
    assert_eq!(json["details"]["can_remove_self_id"], 3);
    assert_eq!(json["message_archived"], false);
    assert_eq!(json["suggested_group_name"], Value::Null);
    // The archived one is flagged as such for its archiver only.
    let reply = user1
        .get("/t/parity-fixture-pm-user2-to-user1-archived/44.json")
        .await;
    assert_eq!(reply.json()["message_archived"], true);

    // user0 is not in 43: a 404 with the not-found extras. The
    // InvalidAccess rescue's Notification.remove_for(user, ex.obj.id)
    // deletes the viewer's notifications on the refused topic only.
    let mut user0 = Client::new(app_state.clone());
    user0.login("user0", "password").await;
    sqlx::query(
        "INSERT INTO notifications (notification_type, user_id, data, topic_id, post_number, created_at, updated_at) \
         VALUES (1, 2, '{}', 43, 1, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM notifications WHERE user_id = 2")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let reply = user0.get("/t/43.json").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.json()["error_type"], "not_found");
    let (notifications, on_topic): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE topic_id = 43) FROM notifications WHERE user_id = 2",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(on_topic, 0);
    assert_eq!(notifications, before - 1);

    // Anonymous: the same 404.
    let mut anon = Client::new(app_state);
    let reply = anon
        .get("/t/parity-fixture-pm-user1-to-user0/42.json")
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn own_profile_lists_auth_tokens_with_the_current_one_active() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let reply = client
        .send(
            Method::GET,
            "/u/user1.json",
            &[(
                "user-agent",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/120.0 Safari/537.36",
            )],
            "",
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let user = &reply.json()["user"];
    let tokens = user["user_auth_tokens"].as_array().unwrap();
    assert_eq!(tokens.len(), 1);
    let t = &tokens[0];
    assert_eq!(
        t.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "id",
            "client_ip",
            "location",
            "browser",
            "device",
            "os",
            "icon",
            "created_at",
            "seen_at",
            "is_active"
        ]
    );
    assert_eq!(t["is_active"], true);
    assert_eq!(t["location"], "unknown");
    // The token records the login's user agent, which the test client
    // doesn't send; Rails' strings for that case.
    assert_eq!(t["browser"], "Unknown browser");
    assert_eq!(t["device"], "unknown device");
    assert_eq!(t["os"], "unknown operating system");
    assert_eq!(t["icon"], "question");
    assert_eq!(user["email"], "user1@example.com");
    assert_eq!(user["can_edit"], true);
    assert_eq!(user["group_users"][0]["owner"], false);

    // Another user's view carries none of the private block.
    let mut other = Client::new(app_state);
    other.login("user0", "password").await;
    let user = &other.get("/u/user1.json").await.json()["user"];
    assert!(user.get("email").is_none());
    assert!(user.get("user_auth_tokens").is_none());
    assert!(user.get("user_option").is_none());
}

/// The session layer has nothing to do for a request without the `_t`
/// cookie; a pool that can't connect proves it doesn't try. (A static
/// asset: controllers' requests read the read-only keys.)
#[tokio::test]
async fn requests_without_a_token_cookie_do_not_touch_the_pool() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgresql://127.0.0.1:1/nowhere")
        .unwrap();
    // The bus needs a database at start; the app's pool is the one tested.
    let db = TestDb::new().await;
    let app_state =
        common::state_with_bus_on(db.pool.clone(), pool, config(RailsEnv::Test, &[])).await;

    let mut client = Client::new(app_state.clone());
    let reply = client.get("/assets/page.js").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.set_cookies().is_empty());

    // With the cookie the layer has a token to look up, and needs the pool.
    let mut client = Client::new(app_state);
    client.cookies.push(("_t".into(), "0".repeat(32)));
    let reply = client.get("/assets/page.js").await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

/// The ids of a bookmark list document, in order (empty for the bare
/// `{"bookmarks": []}` an empty list renders).
fn bookmark_ids(json: &Value) -> Vec<i64> {
    let list = if json["user_bookmark_list"].is_object() {
        &json["user_bookmark_list"]["bookmarks"]
    } else {
        &json["bookmarks"]
    };
    list.as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_i64().unwrap())
        .collect()
}

/// lib/bookmark_query_spec.rb: what drops out of a list as the viewer
/// loses sight of the bookmarked thing. user1's seeded bookmarks: 4
/// (pinned, a post in the PM 42), 3 (reminder, post 36), 5 (post 52),
/// 2 (topic 35) and 1 (post 40 in topic 37).
#[tokio::test]
async fn bookmark_lists_follow_what_the_viewer_can_see() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let mut admin = Client::new(app_state.clone());
    admin.login("admin", "password").await;
    let path = "/u/user1/bookmarks.json";

    // Pinned first, then by reminder, then most recently updated.
    let reply = client.get(path).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(bookmark_ids(&reply.json()), vec![4, 3, 5, 2, 1]);

    // Search matches the bookmark's name, the post's text or its topic's
    // title ("pinned" is in bookmark 4's name and topic 37's title).
    let reply = client.get(&format!("{path}?q=pinned")).await;
    assert_eq!(bookmark_ids(&reply.json()), vec![4, 1]);
    let reply = client.get(&format!("{path}?q=repliers")).await;
    assert_eq!(bookmark_ids(&reply.json()), vec![2]);

    // A hidden post of someone else takes its bookmark out of the list
    // (Post.secured); the admin reading user1's list still sees it.
    sqlx::query("UPDATE posts SET hidden = TRUE WHERE id = 52")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        bookmark_ids(&client.get(path).await.json()),
        vec![4, 3, 2, 1]
    );
    assert_eq!(
        bookmark_ids(&admin.get(path).await.json()),
        vec![4, 3, 5, 2, 1]
    );

    // A whisper is not for a regular user.
    sqlx::query("UPDATE posts SET post_type = 4 WHERE id = 52")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        bookmark_ids(&client.get(path).await.json()),
        vec![4, 3, 2, 1]
    );

    // A deleted post takes its bookmark out of the list.
    sqlx::query("UPDATE posts SET deleted_at = now() WHERE id = 36")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(bookmark_ids(&client.get(path).await.json()), vec![4, 2, 1]);

    // So does a topic moved into a category the viewer can't read; an
    // admin reading user1's list still sees it, and the whisper too
    // (Post.secured leaves admins unfiltered).
    sqlx::query("UPDATE topics SET category_id = 3 WHERE id = 37")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(bookmark_ids(&client.get(path).await.json()), vec![4, 2]);
    assert_eq!(
        bookmark_ids(&admin.get(path).await.json()),
        vec![4, 5, 2, 1]
    );

    // And a private message the owner is no longer in, for the admin too:
    // the messages are the owner's, not the viewer's.
    sqlx::query("DELETE FROM topic_allowed_users WHERE topic_id = 42 AND user_id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(bookmark_ids(&client.get(path).await.json()), vec![2]);
    assert_eq!(bookmark_ids(&admin.get(path).await.json()), vec![5, 2, 1]);

    // A topic bookmark goes with its topic's first post.
    sqlx::query("UPDATE posts SET deleted_at = now() WHERE topic_id = 35 AND post_number = 1")
        .execute(&db.pool)
        .await
        .unwrap();
    let reply = client.get(path).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), serde_json::json!({"bookmarks": []}));

    // Chat lists the bookmarks typed with its polymorphic name
    // (ChatMessage) of messages that exist: neither holds here.
    sqlx::query(
        "INSERT INTO bookmarks (user_id, bookmarkable_id, bookmarkable_type, created_at, updated_at) \
         VALUES (3, 1, 'Chat::Message', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let reply = client.get(path).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), serde_json::json!({"bookmarks": []}));
}

/// users_controller_spec.rb #user_menu_bookmarks: unread reminders first,
/// then the bookmarks they are not about.
#[tokio::test]
async fn the_user_menu_pairs_unread_reminders_with_the_other_bookmarks() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let path = "/u/user1/user-menu-bookmarks.json";
    let ids = |json: &Value, key: &str| -> Vec<i64> {
        json[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_i64().unwrap())
            .collect()
    };

    // Notification 29 is the fired reminder of bookmark 5.
    let reply = client.get(path).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let json = reply.json();
    assert_eq!(ids(&json, "notifications"), vec![29]);
    assert_eq!(ids(&json, "bookmarks"), vec![4, 3, 2, 1]);
    // The topic bookmark links to the first unread post (2 read, so 3).
    let topic = json["bookmarks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"] == 2)
        .unwrap();
    assert!(
        topic["bookmarkable_url"]
            .as_str()
            .unwrap()
            .ends_with("/t/parity-fixture-replies-and-posters/35/3")
    );

    // Only one's own menu.
    assert_eq!(
        client.get("/u/user0/user-menu-bookmarks.json").await.status,
        StatusCode::FORBIDDEN
    );

    // The reminder outlives its bookmark while the post is visible.
    sqlx::query("DELETE FROM bookmarks WHERE id = 5")
        .execute(&db.pool)
        .await
        .unwrap();
    let json = client.get(path).await.json();
    assert_eq!(ids(&json, "notifications"), vec![29]);
    assert_eq!(ids(&json, "bookmarks"), vec![4, 3, 2, 1]);

    // And goes once the viewer can't see the post any more.
    sqlx::query("UPDATE posts SET post_type = 4 WHERE id = 52")
        .execute(&db.pool)
        .await
        .unwrap();
    let json = client.get(path).await.json();
    assert_eq!(ids(&json, "notifications"), Vec::<i64>::new());
    assert_eq!(ids(&json, "bookmarks"), vec![4, 3, 2, 1]);

    // A read reminder is no longer listed, and frees its bookmark.
    sqlx::query("UPDATE posts SET post_type = 1 WHERE id = 52")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO bookmarks (id, user_id, name, bookmarkable_id, bookmarkable_type, created_at, updated_at) \
         VALUES (5, 3, 'back', 52, 'Post', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let json = client.get(path).await.json();
    assert_eq!(ids(&json, "notifications"), vec![29]);
    assert_eq!(ids(&json, "bookmarks"), vec![4, 3, 2, 1]);
    sqlx::query("UPDATE notifications SET read = TRUE WHERE id = 29")
        .execute(&db.pool)
        .await
        .unwrap();
    let json = client.get(path).await.json();
    assert_eq!(ids(&json, "notifications"), Vec::<i64>::new());
    assert_eq!(ids(&json, "bookmarks"), vec![4, 3, 5, 2, 1]);
}

/// Marking notifications read publishes the user's notification state
/// (User#publish_notifications_state) to them alone, and their poll gets it.
#[tokio::test(flavor = "multi_thread")]
async fn notification_state_goes_live_to_its_user_only() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let user_id: i32 = sqlx::query_scalar(
        "UPDATE users SET last_seen_at = now() WHERE username = 'user1' RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let notification_id: i64 = sqlx::query_scalar(
        "INSERT INTO notifications (notification_type, user_id, data, read, high_priority, \
                                    created_at, updated_at) \
         VALUES (1, $1, '{}', FALSE, FALSE, now(), now()) RETURNING id",
    )
    .bind(user_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let from = app_state.bus.now().await.unwrap();

    let reply = client
        .send(Method::PUT, "/notifications/mark-read.json", &[], "")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let channel = format!("/notification/{user_id}");
    let reply = client
        .get(&format!("/bus/poll?channels={channel}&position={from}"))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let poll = reply.json();
    let messages = poll["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1, "{poll}");
    assert_eq!(messages[0]["channel"], channel.as_str());
    let data = &messages[0]["data"];
    assert_eq!(data["unread_notifications"], 0, "{data}");
    assert_eq!(data["all_unread_notifications_count"], 0, "{data}");
    // Counts alone since eed278d3901 (no recent list, no last
    // notification), and the mark read moved the seen id to the newest.
    assert!(data.get("recent").is_none(), "{data}");
    assert!(data.get("last_notification").is_none(), "{data}");
    assert_eq!(data["seen_notification_id"], notification_id, "{data}");
    assert_eq!(poll["position"], messages[0]["id"]);

    // Nobody else holds the user's tag: not an anonymous viewer, not
    // another user.
    let mut conn = db.pool.acquire().await.unwrap();
    let other: i32 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'user2'")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    let settings = discourse_rs::site_settings::SiteSettings::load(
        &mut conn,
        &app_state.site_setting_defs,
        &app_state.config.globals,
    )
    .await
    .unwrap();
    for viewer in [None, Some(other)] {
        let tags = discourse_rs::bus::tags(&mut conn, &settings, viewer)
            .await
            .unwrap();
        let heard = app_state
            .bus
            .backlog(
                from,
                &pg_bus::Filter {
                    channels: vec![channel.clone()],
                    tags,
                },
                10,
            )
            .await
            .unwrap();
        assert!(heard.is_empty(), "{viewer:?} heard {heard:?}");
    }

    // A malformed position is refused rather than read as "now".
    let reply = client
        .get(&format!("/bus/poll?channels={channel}&position=nope"))
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

/// A member's topic page carries the composer and their CSRF token, and
/// posting as composer.js does (form fields, the token and XHR headers)
/// makes the reply, which the live stream then delivers.
#[tokio::test(flavor = "multi_thread")]
async fn members_reply_from_the_topic_page() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let page = client.get("/t/parity-fixture-replies-and-posters/35").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"id="reply-control""#), "{}", page.body);
    assert!(page.body.contains(r#"data-topic-id="35" id="topic""#));
    // hx-headers is single-quoted JSON; only the token itself is escaped.
    let marker = r#""X-CSRF-Token": ""#;
    let at = page.body.find(marker).expect("the body carries the token");
    let rest = &page.body[at + marker.len()..];
    let token = html_escape::decode_html_entities(&rest[..rest.find('"').unwrap()]).into_owned();

    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM posts WHERE topic_id = 35")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    client.csrf = Some(token);
    let reply = client
        .send(
            Method::POST,
            "/posts",
            &[
                ("x-requested-with", "XMLHttpRequest"),
                ("hx-request", "true"),
            ],
            "topic_id=35&raw=A+reply+from+the+topic+page%2C+long+enough+to+pass.",
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM posts WHERE topic_id = 35")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(after, before + 1);
}

/// The token the login page's script sends, from its #login-data.
fn form_token(html: &str) -> String {
    let marker = r#""csrf":""#;
    let at = html.find(marker).expect("the form carries a token");
    let rest = &html[at + marker.len()..];
    html_escape::decode_html_entities(&rest[..rest.find('"').unwrap()]).into_owned()
}

/// Logging in from the page as its script does: the form's token on
/// POST /session, then static#enter to where the reader was going.
#[tokio::test(flavor = "multi_thread")]
async fn the_login_page_logs_in() {
    for login_required in [false, true] {
        let db = TestDb::new().await;
        if login_required {
            set_setting(&db.pool, "login_required", BOOL, "t").await;
        }
        let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);

        let page = client.get("/login").await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains(r#"id="login-form""#), "{}", page.body);
        assert!(
            client.cookie("_forum_session").is_some(),
            "the token lives in the session the page started"
        );
        // htmx is served even while reading needs an account.
        assert_eq!(
            client.get("/assets/htmx.min.js").await.status,
            StatusCode::OK
        );

        client.csrf = Some(form_token(&page.body));
        let refused = client
            .send(
                Method::POST,
                "/session",
                &[("x-requested-with", "XMLHttpRequest")],
                "login=user1&password=wrong",
            )
            .await;
        assert_eq!(refused.status, StatusCode::OK, "Rails answers 200");
        assert!(refused.json()["error"].is_string(), "{}", refused.body);

        let reply = client
            .send(
                Method::POST,
                "/session",
                &[("x-requested-with", "XMLHttpRequest")],
                "login=user1&password=password",
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.json()["user"]["username"], "user1", "{}", reply.body);

        let enter = client
            .send(Method::POST, "/login", &[], "redirect=%2Flatest")
            .await;
        assert_eq!(
            enter.status,
            StatusCode::FOUND,
            "login_required={login_required}"
        );
        assert!(
            enter
                .headers
                .iter()
                .any(|(k, v)| k == "location" && v == "http://test.localhost/latest"),
            "{:?}",
            enter.headers
        );
    }
}

#[tokio::test]
async fn no_login_form_without_local_logins() {
    let db = TestDb::new().await;
    set_setting(&db.pool, "enable_local_logins", BOOL, "f").await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let page = client.get("/login").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains(r#"id="login-form""#), "{}", page.body);
}

impl Client {
    /// A GET whose body is streamed (an event stream), with the client's
    /// cookies.
    async fn open(&self, path: &str) -> Body {
        let cookie: Vec<String> = self
            .cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let response = discourse_rs::app(self.state.clone())
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "test.localhost")
                    .header(header::COOKIE, cookie.join("; "))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        response.into_body()
    }
}

/// A member's list pages show their new and unread counts from their
/// tracking state, as the reference does: in the New pill (with unified
/// new, which folds unread into it and drops the Unread pill; the count is
/// the /new list's) and as dots on the sidebar's Topics, category and tag
/// links. The page's stream sends them again, for the pill and sidebar it
/// names.
#[tokio::test(flavor = "multi_thread")]
async fn list_pages_show_the_members_unread_and_new_counts() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let new_list = client.get("/new.json").await.json();
    assert_eq!(
        new_list["topic_list"]["topics"].as_array().unwrap().len(),
        2
    );
    let page = client.get("/latest").await.body;
    assert!(page.contains(
        r#"<li class="new nav-item_new" title="topics created or replied to in the last few days">"#
    ));
    assert!(page.contains(r#"href="/new">New (2)</a>"#));
    assert!(!page.contains("nav-item_unread"));
    assert!(
        page.contains("&#38;sidebar=discovery") && page.contains("&#38;nav=latest"),
        "{page}"
    );
    let dot = r#"<span class="sidebar-section-link-suffix icon unread">"#;
    let link = |page: &str, marker: &str| -> String {
        let start = page.find(marker).unwrap_or_else(|| panic!("{marker}"));
        page[start..start + page[start..].find("</li>").unwrap()].to_string()
    };
    // Topic 34 (Sub General's definition) is new, topic 35 in General,
    // tagged guide, unread.
    assert!(link(&page, r#"data-list-item-name="everything""#).contains(dot));
    assert!(link(&page, r#"data-category-id="4""#).contains(dot));
    assert!(!link(&page, r#"data-category-id="2""#).contains(dot));

    let mut body = client.open("/live?nav=latest&sidebar=discovery").await;
    let mut buffer = String::new();
    let html = common::next_sse_event(&mut body, &mut buffer, "list").await;
    assert!(html.starts_with(
        r#"<a hx-swap-oob="innerHTML:#navigation-bar > li.nav-item_new > a">New (2)</a>"#
    ));
    let everything = link(
        &html,
        r#"hx-swap-oob="outerHTML:#d-sidebar li[data-list-item-name='everything']""#,
    );
    assert!(everything.contains(r#"class="active sidebar-section-link sidebar-row""#));
    assert!(everything.contains(dot));
    assert!(link(&html, "li[data-category-id='4']").contains(dot));

    // The new list's toggle (`new_list`: category, no_subcategories,
    // tag): its Topics and Replies labels, counted in that scope.
    for (scope, topics, replies) in [
        (".0.", "Topics (1)", "Replies (1)"),
        ("4.0.", "Topics", "Replies (1)"),
        ("34.0.", "Topics (1)", "Replies"),
        (".0.2", "Topics", "Replies (1)"),
    ] {
        let mut body = client.open(&format!("/live?new_list={scope}")).await;
        let mut buffer = String::new();
        let html = common::next_sse_event(&mut body, &mut buffer, "list").await;
        assert_eq!(
            html,
            format!(
                r#"<button hx-swap-oob="innerHTML:.topic-replies-toggle-wrapper > .topics-replies-toggle.--topics">{topics}</button><button hx-swap-oob="innerHTML:.topic-replies-toggle-wrapper > .topics-replies-toggle.--replies">{replies}</button>"#
            ),
            "{scope}"
        );
    }

    // In the mobile view the stream keeps the nav trigger's label (latest
    // counting new and unread there) and the sheet's items.
    client.cookies.push(("mobile_view".into(), "1".into()));
    let mut body = client.open("/live?nav=latest&sidebar=discovery").await;
    let mut buffer = String::new();
    let html = common::next_sse_event(&mut body, &mut buffer, "list").await;
    assert!(
        html.starts_with(
            r#"<span hx-swap-oob="innerHTML:#navigation-bar .list-control-toggle-link__text">Latest (2)</span>"#
        ),
        "{html}"
    );
    assert!(html.contains(
        r#"<template class="list-control-toggle-link-menu" hx-swap-oob="outerHTML:#navigation-bar template.list-control-toggle-link-menu"><ul class="dropdown-menu"><li class="active latest nav-item_latest""#
    ));
    assert!(!html.contains("li.nav-item_new > a"));
}

/// DiscoveryTopics' footer under a member's lists: the spinner's container
/// under a list with topics, and EmptyTopicFilter's education in an empty
/// one (with its script), whose call to action under unified new offers
/// the other /new subset while the list's category has some of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_members_empty_list_footer_draws_the_education() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let page = client.get("/unread").await.body;
    assert!(page.contains(
        r#"</div>
   <footer class="topic-list-bottom"><div class="loading-container"></div></footer>
  </div>"#
    ));
    assert!(!page.contains("empty-topic-filter.js"));

    // Topic 35, user1's one unread, is in General.
    let page = client.get("/c/general/sub-general/34/l/unread").await.body;
    assert!(!page.contains(r#"<table class="topic-list">"#));
    assert!(page.contains(
        r#"<div class="empty-state__container --empty-topic-filter --with-image"><div class="empty-state"><div class="empty-state__image">"#
    ));
    assert!(page.contains(
        r#"<div class="empty-state__title" data-test-title="">Nothing left unread... impressive!</div><div class="empty-state__cta"><button class="btn btn-primary" type="button"><span class="d-button-label">Browse latest topics</span></button></div><div class="empty-state__tip">"#
    ));
    assert!(page.contains(r#"<a href="/my/preferences/tracking">your preferences</a>"#));
    assert!(page.contains("/assets/empty-topic-filter.js?v="));

    // Sub General's new topic is its definition (topic 34); it has no
    // new replies.
    let page = client
        .get("/c/general/sub-general/34/l/new?subset=replies")
        .await
        .body;
    assert!(page.contains(
        r#"<div class="empty-state__title" data-test-title="">Nothing new at the moment... check back soon!</div><div class="empty-state__cta"><button class="btn btn-primary" type="button" data-subset="topics"><span class="d-button-label">Browse new topics</span></button></div>"#
    ), "{page}");
}

/// TopicDismissButtons on a member's new and unread lists, with their
/// script, and the lists, pills and sidebar once topic-dismiss.js has sent
/// what Ember sends (the bodies recorded from rs-ref-a's clicks): the
/// refreshed page has nothing left to dismiss.
#[tokio::test(flavor = "multi_thread")]
async fn a_members_new_and_unread_lists_dismiss() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    // Nothing to dismiss on latest: the row is there, empty.
    let page = client.get("/latest").await.body;
    assert!(page.contains(r#"<div class="row dismiss-container-top"></div>"#));
    assert!(!page.contains("topic-dismiss.js"));

    let page = client.get("/new").await.body;
    assert!(page.contains(
        r#"<div class="row dismiss-container-top"><div class="d-combo-button --has-menu topic-dismiss-buttons__combo" role="group"><button class="btn d-combo-button-button btn-default dismiss-read topic-dismiss-buttons__button" id="dismiss-new-top" type="button"><span class="d-button-label">Dismiss all</span></button><button aria-expanded="false" aria-label="Dismiss options""#
    ), "{page}");
    assert!(page.contains("/assets/topic-dismiss.js?v="));
    assert!(
        page.contains("&#34;topics.bulk.also_dismiss_topics&#34;:&#34;Stop tracking these topics")
    );
    assert!(page.contains(">New (2)</a>"));

    let page = client.get("/unread").await.body;
    assert!(page.contains(
        r#"<div class="row dismiss-container-top"><button class="btn btn-default dismiss-read" id="dismiss-topics-top" title="Dismiss just new posts or stop tracking topics" type="button"><span class="d-button-label">Dismiss…</span></button></div>"#
    ));
    let page = client.get("/c/general/4/l/unread").await.body;
    assert!(page.contains(r#"<div class="row dismiss-container-top" data-category-id="4">"#));

    // Dismiss… with "Stop tracking these topics" checked.
    let reply = client
        .send(
            Method::PUT,
            "/topics/bulk",
            &[("x-requested-with", "XMLHttpRequest")],
            "filter=unread&operation%5Btype%5D=change_notification_level&operation%5Bnotification_level_id%5D=1&tracked=false&include_subcategories=true",
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["topic_ids"], serde_json::json!([35]));
    let page = client.get("/unread").await.body;
    assert!(page.contains(r#"<div class="row dismiss-container-top"></div>"#));
    assert!(page.contains("Nothing left unread... impressive!"));
    // Topic 35 is no longer tracked, so it no longer counts as new.
    assert!(page.contains(">New (1)</a>"));

    // Dismiss all.
    let reply = client
        .send(
            Method::PUT,
            "/topics/reset-new",
            &[("x-requested-with", "XMLHttpRequest")],
            "tracked=false&dismiss_posts=true&dismiss_topics=true",
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let page = client.get("/new").await.body;
    assert!(page.contains(r#"<div class="row dismiss-container-top"></div>"#));
    assert!(page.contains(">New</a>"));
    assert!(!page.contains(r#"<table class="topic-list">"#));
}

/// A member's header: every page connects, the unread notification count
/// arrives first and follows their notification state, and alerts show
/// with their user content escaped.
#[tokio::test(flavor = "multi_thread")]
async fn members_hear_their_notifications_on_every_page() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let user_id: i32 = sqlx::query_scalar(
        "UPDATE users SET last_seen_at = now() WHERE username = 'user1' RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    // Their message notifications read, as the new messages badge would
    // come first, and one unread notification newer than the last seen.
    sqlx::query(
        "UPDATE notifications SET read = TRUE WHERE user_id = $1 AND notification_type = 6",
    )
    .bind(user_id)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO notifications (notification_type, user_id, data, read, high_priority, \
                                    created_at, updated_at) \
         VALUES (1, $1, '{}', FALSE, FALSE, now(), now())",
    )
    .bind(user_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let mut conn = db.pool.acquire().await.unwrap();
    let settings = discourse_rs::site_settings::SiteSettings::load(
        &mut conn,
        &app_state.site_setting_defs,
        &app_state.config.globals,
    )
    .await
    .unwrap();
    let unread = discourse_rs::notifications::Feed::load(&mut conn, &settings, user_id)
        .await
        .unwrap()
        .unwrap()
        .counts(&mut conn)
        .await
        .unwrap()
        .unseen(None);
    drop(conn);
    assert!(unread > 0);
    let badge = format!(
        r##"<a aria-label="Notifications" class="badge-notification unread-notifications" href="#" title="{unread} unseen notification{}">{unread}</a></button>"##,
        if unread == 1 { "" } else { "s" }
    );

    // Drawn with the page.
    let page = client.get("/categories").await;
    assert!(page.body.contains(&badge), "{}", page.body);
    assert!(
        page.body.contains(r#"sse-connect="/live?position="#),
        "{}",
        page.body
    );

    // And on connecting, the button's contents swapped.
    let mut body = client.open("/live").await;
    let mut buffer = String::new();
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        header.starts_with(r#"<button id="toggle-current-user" hx-swap-oob="innerHTML"><img alt="" width="48" height="48" src=""#),
        "{header}"
    );
    assert!(header.ends_with(&badge), "{header}");
    // The counts static/js/document-title.js sums for the tab title.
    assert!(
        header.contains(&format!(
            r#"class="avatar" data-all-unread="{unread}" data-unseen-reviewables="0">"#
        )),
        "{header}"
    );

    // An alert, its user content escaped.
    let mut tx = db.pool.begin().await.unwrap();
    discourse_rs::bus::publish_notification_alert(
        &app_state.bus,
        &mut tx,
        user_id,
        &serde_json::json!({
            "notification_type": 2,
            "username": "user2",
            "topic_title": "A <b>bold</b> title",
            "excerpt": "<script>alert(1)</script>",
            "post_url": "/t/a-topic/35/2",
        }),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let alert = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        alert.starts_with(r#"<div id="notification-alert""#),
        "{alert}"
    );
    assert!(alert.contains(r#"href="/t/a-topic/35/2""#), "{alert}");
    assert!(
        alert.contains("<strong>user2</strong> replied in"),
        "{alert}"
    );
    assert!(alert.contains("&lt;script&gt;"), "{alert}");
    assert!(!alert.contains("<script>"), "{alert}");
    assert!(!alert.contains("<b>"), "{alert}");
    // And onAlert's payload as published, for
    // static/js/desktop-notifications.js.
    let event = common::next_sse_event(&mut body, &mut buffer, "notification-alert").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&event).unwrap(),
        serde_json::json!({
            "notification_type": 2,
            "username": "user2",
            "topic_title": "A <b>bold</b> title",
            "excerpt": "<script>alert(1)</script>",
            "post_url": "/t/a-topic/35/2",
        }),
    );

    // Reading them all clears the count.
    let reply = client
        .send(Method::PUT, "/notifications/mark-read.json", &[], "")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        header.ends_with(
            r#"class="avatar" data-all-unread="0" data-unseen-reviewables="0"></button>"#
        ),
        "{header}"
    );
}

/// A member likes a post from the topic page as its button does, and the
/// post comes back on their stream as liked, with the button to undo it.
#[tokio::test(flavor = "multi_thread")]
async fn members_like_from_the_topic_page() {
    let db = TestDb::new().await;
    // Core's like button, where discourse-reactions doesn't replace it.
    common::set_setting(&db.pool, "discourse_reactions_enabled", 5, "f").await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let (post_id, post_number): (i32, i32) = sqlx::query_as(
        "SELECT p.id, p.post_number FROM posts p JOIN users u ON u.id = p.user_id \
         WHERE p.topic_id = 35 AND p.post_type = 1 AND p.deleted_at IS NULL \
           AND u.username <> 'user1' \
           AND NOT EXISTS (SELECT 1 FROM post_actions a WHERE a.post_id = p.id \
                             AND a.post_action_type_id = 2 AND a.user_id = \
                               (SELECT id FROM users WHERE username = 'user1')) \
         ORDER BY p.post_number LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let page = client.get("/t/parity-fixture-replies-and-posters/35").await;
    assert!(
        page.body.contains(&format!(
            r#"hx-vals='{{"id": {post_id}, "post_action_type_id": 2}}'"#
        )),
        "{}",
        page.body
    );
    let marker = r#""X-CSRF-Token": ""#;
    let at = page.body.find(marker).expect("the body carries the token");
    let rest = &page.body[at + marker.len()..];
    client.csrf =
        Some(html_escape::decode_html_entities(&rest[..rest.find('"').unwrap()]).into_owned());

    let from = {
        let marker = r#"<meta name="bus-position" content=""#;
        let at = page.body.find(marker).unwrap() + marker.len();
        page.body[at..at + page.body[at..].find('"').unwrap()].to_string()
    };
    let mut body = client
        .open(&format!("/live?topic=35&tail=1&position={from}"))
        .await;
    let mut buffer = String::new();

    let reply = client
        .send(
            Method::POST,
            "/post_actions",
            &[
                ("x-requested-with", "XMLHttpRequest"),
                ("hx-request", "true"),
            ],
            &format!("id={post_id}&post_action_type_id=2"),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let html = common::next_sse_event(&mut body, &mut buffer, "post").await;
    assert!(html.contains(&post_swap(post_number)), "{html}");
    assert!(
        html.contains(&format!(r#"hx-delete="/post_actions/{post_id}""#)),
        "the member's own render shows their like: {html}"
    );
    assert!(
        html.contains("post-action-menu__like toggle-like btn-icon has-like btn-flat"),
        "{html}"
    );
}

/// The topic controller's "created" for the tab title
/// (incrementBackgroundContextCount): a post by someone else ends its
/// `post` event with a marker, and is the whole event on a page that does
/// not draw the topic's end; the member's own post has none.
#[tokio::test(flavor = "multi_thread")]
async fn posts_by_others_are_marked_for_the_tab_title() {
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(st.clone());
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let posts: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM posts WHERE topic_id = 35 AND post_number > 1 AND post_type = 1 \
           AND deleted_at IS NULL \
           AND user_id <> (SELECT id FROM users WHERE username = 'user1') \
         ORDER BY post_number LIMIT 2",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let (own, others) = (posts[0], posts[1]);
    sqlx::query(
        "UPDATE posts SET user_id = (SELECT id FROM users WHERE username = 'user1') WHERE id = $1",
    )
    .bind(own)
    .execute(&db.pool)
    .await
    .unwrap();
    let settings = discourse_rs::site_settings::SiteSettings::load(
        &mut db.pool.acquire().await.unwrap(),
        &st.site_setting_defs,
        &st.config.globals,
    )
    .await
    .unwrap();
    let host = discourse_rs::pretty_text::Host::from_state(&st);
    let ctx = discourse_rs::posting::Ctx {
        host: &host,
        settings: &settings,
        config: &st.config,
        i18n: &st.i18n,
        bus: &st.bus,
    };
    let marker = "<template data-created-by-other></template>";
    for (tail, whole) in [("", true), ("&tail=1", false)] {
        let from = st.bus.now().await.unwrap();
        let mut body = client
            .open(&format!("/live?topic=35{tail}&position={from}"))
            .await;
        let mut buffer = String::new();
        for id in [own, others] {
            let mut tx = db.pool.begin().await.unwrap();
            discourse_rs::bus::publish_post_change(
                &ctx,
                &mut tx,
                id,
                "created",
                Default::default(),
                true,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let mut html = common::next_sse_event(&mut body, &mut buffer, "post").await;
        if !whole {
            // The end of the topic draws the member's own post, unmarked.
            assert!(!html.contains(marker), "{html}");
            html = common::next_sse_event(&mut body, &mut buffer, "post").await;
        }
        assert!(html.ends_with(marker), "{html}");
        assert_eq!(html == marker, whole, "{html}");
    }
}

/// A member bookmarks a post from the topic page as its button does: the
/// bookmark, then the post fetched again as they now see it.
#[tokio::test(flavor = "multi_thread")]
async fn members_bookmark_from_the_topic_page() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let (post_id, post_number): (i32, i32) = sqlx::query_as(
        "SELECT p.id, p.post_number FROM posts p WHERE p.topic_id = 35 AND p.post_type = 1 \
           AND p.deleted_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM bookmarks b WHERE b.bookmarkable_type = 'Post' \
                             AND b.bookmarkable_id = p.id \
                             AND b.user_id = (SELECT id FROM users WHERE username = 'user1')) \
         ORDER BY p.post_number LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let page = client.get("/t/parity-fixture-replies-and-posters/35").await;
    assert!(
        page.body.contains(&format!(
            r#"hx-post="/bookmarks" hx-vals="{{&quot;reminder_at&quot;:&quot;&quot;,&quot;name&quot;:&quot;&quot;,&quot;id&quot;:&quot;&quot;,&quot;auto_delete_preference&quot;:&quot;3&quot;,&quot;bookmarkable_id&quot;:{post_id},&quot;bookmarkable_type&quot;:&quot;Post&quot;}}""#
        )),
        "{}",
        page.body
    );
    let marker = r#""X-CSRF-Token": ""#;
    let at = page.body.find(marker).expect("the body carries the token");
    let rest = &page.body[at + marker.len()..];
    client.csrf =
        Some(html_escape::decode_html_entities(&rest[..rest.find('"').unwrap()]).into_owned());

    let headers = [
        ("x-requested-with", "XMLHttpRequest"),
        ("hx-request", "true"),
    ];
    let made = client
        .send(
            Method::POST,
            "/bookmarks",
            &headers,
            &format!(
                "reminder_at=&name=&id=&auto_delete_preference=3&bookmarkable_id={post_id}&bookmarkable_type=Post"
            ),
        )
        .await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let bookmark_id = made.json()["id"].as_i64().expect("the new bookmark's id");

    let html = client.get(&format!("/live/post/{post_id}")).await;
    assert_eq!(html.status, StatusCode::OK);
    assert!(html.body.contains(&post_swap(post_number)), "{}", html.body);
    assert!(
        html.body
            .contains(&format!(r#"hx-delete="/bookmarks/{bookmark_id}""#)),
        "{}",
        html.body
    );
    assert!(
        html.body
            .contains("bookmark-menu__trigger btn-icon no-text bookmarked")
    );

    let removed = client
        .send(
            Method::DELETE,
            &format!("/bookmarks/{bookmark_id}"),
            &headers,
            "",
        )
        .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    let html = client.get(&format!("/live/post/{post_id}")).await;
    assert!(
        html.body.contains(r#"hx-post="/bookmarks""#),
        "{}",
        html.body
    );
}

/// The footer's bookmark button counts every bookmark the member holds in
/// the topic (TopicBookmarksMenu): with a post's among them it is the
/// grouped menu's trigger and the page carries the menu's content; the
/// topic's alone is BookmarkMenu's toggle. A single bookmark with a
/// reminder titles the footer's and the post's buttons with it, in the
/// member's zone.
#[tokio::test]
async fn the_footer_bookmark_button_counts_the_topics_bookmarks() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let footer = |body: &str| {
        let from = body
            .find(r#"id="topic-footer-buttons""#)
            .expect("the footer");
        let at = from
            + body[from..]
                .find("bookmark widget-button")
                .expect("the bookmark button");
        let start = body[..at].rfind("<button").unwrap();
        let end = at + body[at..].find("</button>").unwrap();
        body[start..end].to_string()
    };
    let menu = |body: &str| {
        let start = body
            .find(r#"<template class="topic-bookmarks-menu-template""#)
            .expect("the menu's template");
        let end = start + body[start..].find("</template>").unwrap();
        body[start..end].to_string()
    };

    // The topic's bookmark and two of its posts', one with a reminder.
    let page = client.get("/t/parity-fixture-replies-and-posters/35").await;
    let button = footer(&page.body);
    assert!(button.starts_with(
        r#"<button class="btn btn-icon-text fk-d-menu__trigger topic-bookmarks-menu-trigger bookmark widget-button bookmark-menu__trigger btn-icon-text btn-default topic-footer-button bookmarked with-reminder" title="Edit bookmarks" aria-expanded="false" data-identifier="topic-bookmarks-menu" data-trigger="" type="button"><svg class="fa d-icon d-icon-bookmark "#
    ), "{button}");
    assert!(
        button.ends_with(r#"<span class="d-button-label">Edit bookmarks</span>"#),
        "{button}"
    );
    assert!(!button.contains("hx-"), "{button}");
    assert!(page.body.contains("/assets/topic-bookmarks-menu.js?v="));
    // The posts' rows by post number, then the topic's bookmark to edit
    // or delete, then Delete all bookmarks.
    let content = menu(&page.body);
    let rows: Vec<&str> = content
        .match_indices("data-menu-option-id=\"")
        .map(|(i, m)| {
            let rest = &content[i + m.len()..];
            &rest[..rest.find('"').unwrap()]
        })
        .collect();
    assert_eq!(
        rows,
        [
            "post-2",
            "post-5",
            "edit-topic-bookmark",
            "delete-topic-bookmark",
            "clear-all",
            "jump",
            "edit",
            "delete"
        ],
        "{content}"
    );
    assert!(content.contains(
        r#"<li class="dropdown-menu__item bookmark-menu__row --post-bookmark --has-name" data-menu-option-id="post-2"><button aria-label="Post #2" class="bookmark-menu__row-btn btn no-text btn-icon" type="button"><svg class="fa d-icon d-icon-bookmark "#
    ), "{content}");
    assert!(content.contains(
        r#"<span class="bookmark-menu__row-texts"><span class="bookmark-menu__row-label">Post #2</span><span class="bookmark-menu__row-description">Parity fixture: with a reminder</span></span><span class="d-button__suffix-icon"><svg class="fa d-icon d-icon-angle-right "#
    ), "{content}");
    assert!(content.contains(
        r#"<span class="bookmark-menu__row-label">Edit topic bookmark</span><span class="bookmark-menu__row-description">Parity fixture: topic bookmark</span>"#
    ), "{content}");
    assert!(content.contains(
        r#"<button class="bookmark-menu__row-btn --danger btn btn-icon-text" type="button"><svg class="fa d-icon d-icon-trash-can "#
    ), "{content}");
    assert!(content.contains(r#"<span class="d-button-label">Delete all bookmarks</span>"#));
    assert!(content.contains("&quot;confirmClear&quot;:&quot;Are you sure you want to delete all your bookmarks from this topic?&quot;"), "{content}");

    // A post's bookmark alone: Bookmark topic, nothing to clear.
    let slug: String = sqlx::query_scalar("SELECT slug FROM topics WHERE id = 37")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let page = client.get(&format!("/t/{slug}/37")).await;
    let button = footer(&page.body);
    assert!(button.contains(r#"topic-footer-button bookmarked --post-bookmarked-only" title="You&#x27;ve bookmarked this. " "#), "{button}");
    assert!(
        button.ends_with(r#"<span class="d-button-label">Edit bookmark</span>"#),
        "{button}"
    );
    let content = menu(&page.body);
    assert!(content.contains(r#"<li class="dropdown-menu__item bookmark-menu__row --post-bookmark" data-menu-option-id="post-1">"#), "{content}");
    assert!(content.contains(r#"data-menu-option-id="bookmark-topic"><button class="bookmark-menu__row-btn btn btn-icon-text" type="button"><svg class="fa d-icon d-icon-bookmark "#), "{content}");
    assert!(!content.contains("clear-all"), "{content}");
    // Bookmark topic sends BookmarkFormData's saveData.
    assert!(content.contains("&quot;newBookmark&quot;:{&quot;reminder_at&quot;:&quot;&quot;,&quot;name&quot;:&quot;&quot;,&quot;id&quot;:&quot;&quot;,&quot;auto_delete_preference&quot;:&quot;3&quot;,&quot;bookmarkable_id&quot;:37,&quot;bookmarkable_type&quot;:&quot;Topic&quot;}"), "{content}");

    // With a reminder: created_with_reminder_generic, the date as
    // formattedReminderTime has it, in the browser's zone without the
    // member's (UTC here), on the footer's and the post's buttons.
    sqlx::query(
        "UPDATE bookmarks SET reminder_at = '2031-01-15 09:30:00', name = 'Later' \
         WHERE bookmarkable_type = 'Post' AND bookmarkable_id = \
           (SELECT id FROM posts WHERE topic_id = 37 AND post_number = 1)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let title = r#"title="You&#x27;ve bookmarked this with a reminder at Jan 15, 2031 9:30 am. Later" data-tz-title="You&#x27;ve bookmarked this with a reminder %{1926235800000:@reminder-time}. Later""#;
    let page = client.get(&format!("/t/{slug}/37")).await;
    let button = footer(&page.body);
    assert!(
        button.contains(&format!(
            r#"with-reminder --post-bookmarked-only" {title} aria-expanded"#
        )),
        "{button}"
    );
    let post = &page.body[page.body.find("post-action-menu__bookmark").unwrap()..];
    let post = &post[..post.find("</button>").unwrap()];
    assert!(
        post.contains(&format!(r#" {title} type="button""#)),
        "{post}"
    );
    // In the member's zone, which the script keeps.
    sqlx::query(
        "UPDATE user_options SET timezone = 'America/Denver' \
         WHERE user_id = (SELECT id FROM users WHERE username = 'user1')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let page = client.get(&format!("/t/{slug}/37")).await;
    let button = footer(&page.body);
    assert!(
        button.contains(r#"title="You&#x27;ve bookmarked this with a reminder at Jan 15, 2031 2:30 am. Later" data-tz-title="You&#x27;ve bookmarked this with a reminder %{1926235800000:@reminder-time}. Later" data-tz-zone="America/Denver""#),
        "{button}"
    );

    // The topic's alone: BookmarkMenu, which removes it; no grouped menu.
    sqlx::query(
        "DELETE FROM bookmarks WHERE bookmarkable_type = 'Post' \
           AND user_id = (SELECT id FROM users WHERE username = 'user1') \
           AND bookmarkable_id IN (SELECT id FROM posts WHERE topic_id = 35)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let page = client.get("/t/parity-fixture-replies-and-posters/35").await;
    let button = footer(&page.body);
    assert!(
        button.contains(r#"fk-d-menu__trigger bookmark-menu-trigger bookmark widget-button"#),
        "{button}"
    );
    assert!(
        button
            .contains(r#"data-identifier="bookmark-menu" data-trigger="" hx-delete="/bookmarks/"#),
        "{button}"
    );
    assert!(
        button.ends_with(r#"<span class="d-button-label">Edit bookmark</span>"#),
        "{button}"
    );
    assert!(!page.body.contains("topic-bookmarks-menu-template"));
}

/// The post endpoint shows what the viewer may see: no bookmark button for
/// an anonymous reader, and nothing at all of a post they cannot see.
#[tokio::test]
async fn post_fragments_follow_what_the_viewer_may_see() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let public: i32 =
        sqlx::query_scalar("SELECT id FROM posts WHERE topic_id = 35 AND post_number = 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let html = client.get(&format!("/live/post/{public}")).await;
    assert_eq!(html.status, StatusCode::OK);
    assert!(!html.body.contains("bookmark"), "{}", html.body);

    let private: i32 = sqlx::query_scalar(
        "SELECT p.id FROM posts p JOIN topics t ON t.id = p.topic_id \
         WHERE t.archetype = 'private_message' ORDER BY p.id LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        client.get(&format!("/live/post/{private}")).await.status,
        StatusCode::NOT_FOUND
    );
}

/// The header's user menu: a member's recent notifications, each linking
/// to its post; opening it marks them seen, which clears the header's
/// count over the live stream.
#[tokio::test(flavor = "multi_thread")]
async fn the_user_menu_lists_notifications_and_clears_the_count() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    assert_ne!(
        client.get("/user-menu").await.status,
        StatusCode::OK,
        "members only"
    );
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let user_id: i32 = sqlx::query_scalar(
        "UPDATE users SET last_seen_at = now() WHERE username = 'user1' RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO notifications (notification_type, user_id, topic_id, post_number, data, read, \
                                    high_priority, created_at, updated_at) \
         VALUES (1, $1, 35, 2, $2, FALSE, FALSE, now(), now())",
    )
    .bind(user_id)
    .bind(
        serde_json::json!({
            "topic_title": "Parity fixture: replies and posters",
            "display_username": "user2",
            "original_post_id": 1,
        })
        .to_string(),
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let page = client.get("/latest").await;
    assert!(
        page.body.contains(r#"data-user-menu="/user-menu""#),
        "{}",
        page.body
    );
    let mut body = client.open("/live").await;
    let mut buffer = String::new();
    let count = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        count.contains(r#"class="badge-notification "#),
        "something unread before the menu opens: {count}"
    );

    let menu = client.get("/user-menu").await;
    assert_eq!(menu.status, StatusCode::OK);
    assert!(
        menu.body
            .contains(r#"<li class="notification unread mentioned" data-notification-id="#),
        "{}",
        menu.body
    );
    assert!(menu.body.contains(
        r#"<a href="/t/parity-fixture-replies-and-posters/35/2" title="mentioned"><svg class="fa d-icon d-icon-at svg-icon"#
    ));
    assert!(menu.body.contains(r#"<span class="item-label ">user2</span><span class="item-description " data-topic-id="35">Parity fixture: replies and posters</span>"#));
    assert!(menu.body.contains("notifications-dismiss"));
    // The tabs, with their unread counts.
    assert!(menu.body.contains(r#"<div class="user-menu revamped menu-panel drop-down" data-max-width="320" data-tab-id="all-notifications">"#));
    assert!(menu.body.contains(r#"title="Replies - 2 unread replies""#));
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        header.ends_with(
            r#"class="avatar" data-all-unread="0" data-unseen-reviewables="0"></button>"#
        ),
        "seen now: {header}"
    );
}

/// A member's sidebar: their community links, their own categories, a dot
/// on My posts while they have drafts; an admin's review and admin links.
#[tokio::test]
async fn members_get_their_own_sidebar() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;

    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let page = client.get("/latest").await.body;
    assert!(
        page.contains(r#"<div class="sidebar-sections"><div class="sidebar-custom-sections">"#)
    );
    assert!(page.contains(
        r#"<a class="sidebar-section-link sidebar-row" title="My recent topic activity" data-link-name="my-posts" href="/u/user1/activity">"#
    ));
    assert!(page.contains(r#"data-link-name="my-messages" href="/u/user1/messages""#));
    assert!(page.contains(r#"data-link-name="invite""#));
    assert!(!page.contains(r#"data-link-name="review""#));
    assert!(!page.contains(r#"data-link-name="admin""#));
    assert!(!page.contains("configure-default-navigation-menu"));

    // The section follows their own category links (General and Site
    // Feedback in the fixture).
    sqlx::query(
        "DELETE FROM sidebar_section_links WHERE linkable_type = 'Category' AND linkable_id = 4 \
         AND user_id = (SELECT id FROM users WHERE username = 'user1')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    // Drafts move My posts to them, with a dot; with unified new (on in
    // the fixture) it reads My drafts.
    sqlx::query(
        "UPDATE user_stats SET draft_count = 2 WHERE user_id = (SELECT id FROM users WHERE username = 'user1')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let page = client.get("/latest").await.body;
    assert!(page.contains(r#"<li class="sidebar-section-link-wrapper" data-category-id="2">"#));
    assert!(!page.contains(r#"<li class="sidebar-section-link-wrapper" data-category-id="4">"#));
    assert!(page.contains(
        r#"title="My unposted drafts" data-link-name="my-posts" href="/u/user1/activity/drafts">"#
    ));
    assert!(page.contains(
        r#"My drafts</span><span class="sidebar-section-link-suffix icon unread"><svg class="fa d-icon d-icon-circle "#
    ));

    let mut admin = Client::new(app_state.clone());
    admin.login("admin", "password").await;
    let page = admin.get("/latest").await.body;
    assert!(page.contains(r#"data-link-name="review" href="/review""#));
    assert!(page.contains(r#"title="Admin" data-link-name="admin" href="/admin""#));
    assert!(
        page.contains(r#"<li class="sidebar-section-link-wrapper" data-category-id="3">"#),
        "Staff"
    );
    assert!(page.contains(
        r#"data-link-name="configure-default-navigation-menu-tags" href="/admin/site_settings/category/sidebar?filter=default_navigation_menu_tags""#
    ));
}

/// PostMenuShareButton, where post_menu lists it.
#[tokio::test]
async fn the_post_menu_draws_share_where_the_setting_lists_it() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user0", "password").await;
    let path = "/t/parity-fixture-replies-and-posters/35";
    assert!(
        !client
            .get(path)
            .await
            .body
            .contains("post-action-menu__share")
    );

    set_setting(&db.pool, "post_menu", 8, "read|like|share|copyLink|reply").await;
    let page = client.get(path).await.body;
    assert!(
        page.contains(
            r#"<button aria-label="share a link to this post" class="btn no-text btn-icon post-action-menu__share share btn-flat" title="share a link to this post" type="button"><svg class="fa d-icon d-icon-d-post-share svg-icon"#
        ),
        "{page}"
    );
}

/// A member's topic: the post menu collapses its hidden items behind show
/// more, the footer has flag, defer and the notification level with its
/// reason, and the browse-more line counts what is left to read.
#[tokio::test]
async fn members_get_the_topic_controls() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user0", "password").await;
    let page = client
        .get("/t/parity-fixture-replies-and-posters/35")
        .await
        .body;

    // post_menu_hidden_items: flag, bookmark and (their own reply's)
    // delete hide behind show more; their own first post offers the
    // delete-topic-disallowed button.
    assert!(page.contains(r#"<nav class="post-controls collapsed" role="none">"#));
    assert!(page.contains(
        r#"class="btn no-text btn-icon post-action-menu__show-more show-more-actions btn-flat""#
    ));
    assert!(page.contains(r#"<div hidden class="double-button"><button aria-label="privately flag this post for attention or send a personal message about it" class="btn no-text btn-icon post-action-menu__flag create-flag btn-flat""#));
    assert!(page.contains(
        r#"<button hidden aria-label="you don&#x27;t have permission to delete this topic""#
    ));
    assert!(page.contains(r#"<button hidden aria-label="delete this post" class="btn no-text btn-icon post-action-menu__delete delete btn-flat" hx-delete="/posts/52""#));

    // The footer.
    assert!(page.contains(r#"id="topic-footer-button-flag""#));
    // Mark unread unreads the last post, then goes home.
    assert!(page.contains(
        r#"id="topic-footer-button-defer" title="Mark topic as unread" data-defer-url="/t/35/timings.json?last=1" data-defer-to="/""#
    ));
    assert!(page.contains(r#"data-level-id="3" data-level-name="watching""#));
    assert!(page.contains(
        r#"<span class="text">You will receive notifications because you created this topic.</span>"#
    ));
    // The level menu: each option posts its level, the current selected,
    // and carries the reason it shows once chosen (the reason cleared).
    assert!(page.contains(
        r#"<button class="btn no-text notifications-tracking-btn -selected" data-level-id="3" data-level-name="watching""#
    ));
    assert!(page.contains(
        r#"data-reason="You will see a count of new replies because you &lt;a href&#x3D;&quot;/u/user0/preferences/notifications&quot;&gt;read this topic&lt;/a&gt;." hx-post="/t/35/notifications" hx-vals='{"notification_level": 2}'"#
    ));
    // This topic counts as read; the others are new.
    assert!(page.contains(r#"There are <a href="/new?subset=topics">3 new</a> topics remaining,"#));

    // Anonymous readers keep the plain line and no controls.
    let mut anon = Client::new(app_state.clone());
    let page = anon
        .get("/t/parity-fixture-replies-and-posters/35")
        .await
        .body;
    assert!(!page.contains("post-action-menu__show-more"));
    assert!(!page.contains("notifications-tracking-trigger"));
    assert!(page.contains("Want to read more?"));
}

/// One's own profile opens the activity stream (user/index); its filters
/// load their user actions, and others' profiles keep the summary.
#[tokio::test]
async fn own_profile_opens_the_activity_stream() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user0", "password").await;

    let page = client.get("/u/user0").await.body;
    assert!(page.contains(" user-activity-page\""));
    assert!(page.contains(
        r#"<li aria-current="page" class="user-nav__activity"><a class="active" href="/u/user0/activity">"#
    ));
    assert!(page.contains(
        r#"<li class="user-nav__personal-messages"><a class="" href="/u/user0/messages">"#
    ));
    assert!(page.contains(
        r#"<li aria-current="location" class="user-nav__activity-all"><a class="active" href="/u/user0/activity">"#
    ));
    assert!(page.contains(r#"class="user-nav__activity-drafts""#));
    // My posts is the current sidebar link.
    assert!(page.contains(
        r#"<a class="active sidebar-section-link sidebar-row" title="My recent topic activity" data-link-name="my-posts""#
    ));
    // Topics and replies, newest first, linked to the post.
    assert!(page.contains(r#"<div class="post-list user-stream">"#));
    assert!(page.contains(
        r#"<a aria-label="Parity fixture: replies and posters - post #5" href="/t/parity-fixture-replies-and-posters/35/5">"#
    ));
    assert!(page.contains(
        r#"<div class="excerpt" data-post-id="52" data-topic-id="35" data-user-id="2">"#
    ));
    assert!(page.contains(r#"<span class="topic-status --archived""#));
    // The collapsed summary (no about panel) and no summary stats.
    assert!(page.contains(r#"<section class="collapsed-info about no-background">"#));
    assert!(!page.contains("stats-section"));

    // Replies are the user's own posts (TYPES.posts), not responses.
    let page = client.get("/u/user0/activity/replies").await.body;
    assert!(page.contains(r#"<div class="post-list user-stream filter-5">"#));
    assert!(page.contains("Reply from user0 mentioning"));
    assert!(!page.contains("Reply one from user1"));

    // Likes collapse onto the liked post, with the liker under a heart.
    let page = client.get("/u/user0/activity/likes-given").await.body;
    assert!(page.contains(r#"<div class="post-list user-stream filter-1">"#));
    assert!(
        page.contains(
            r#"<div class="user-stream-item-actions"><svg class="fa d-icon d-icon-heart "#
        )
    );
    assert!(page.contains(r#"<a class="avatar-link" data-user-card="user0" href="/u/user0"><div class="avatar-wrapper"><img alt="" width="24" height="24""#));

    // Another member's profile: the summary, no Messages or Drafts.
    let page = client.get("/u/user1").await.body;
    assert!(page.contains(" user-summary-page\""));
    assert!(!page.contains("user-nav__personal-messages"));
    let page = client.get("/u/user1/activity").await.body;
    assert!(page.contains(r#"class="post-list user-stream""#));
    assert!(!page.contains("user-nav__activity-drafts"));
    assert!(!page.contains(
        r#"class="active sidebar-section-link sidebar-row" title="My recent topic activity""#
    ));
}

/// How a live update replaces a post on the page: the post's wrapper, or
/// the first post's main row, which keeps its topic map.
fn post_swap(post_number: i32) -> String {
    if post_number == 1 {
        r#"hx-swap-oob="outerHTML:#post_1 > .post__row:has(> .post__body)""#.to_string()
    } else {
        format!(r#"hx-swap-oob="outerHTML:#posts > [data-post-number='{post_number}']""#)
    }
}

/// The rich editor (docs/rich-editor.md): its loader in the head of a
/// member's pages, ahead of every module (lightbox.js imports its own),
/// and the composer drawn in the member's composition mode with d-editor's
/// toggle first in the button bar.
#[tokio::test]
async fn the_composer_draws_the_rich_editor_toggle_in_the_composition_mode() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut anon = Client::new(app_state.clone());
    let page = anon.get("/latest").await.body;
    assert!(!page.contains("rich-editor.js"));

    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    // The seed has user1 on the rich editor (default_composition_mode 1).
    let page = client.get("/latest").await.body;
    let head = between(&page, "<head>", "</head>");
    let loader = head
        .find(&format!(
            r#"<script src="{}" data-assets=""#,
            discourse_rs::assets::url("", "rich-editor.js")
        ))
        .expect("the loader, not deferred");
    assert!(loader < head.find("lightbox.js").unwrap());
    let attr = &head[loader..];
    let attr = &attr[attr.find(r#"data-assets=""#).unwrap() + r#"data-assets=""#.len()..];
    let assets = attr[..attr.find('"').unwrap()].replace("&#34;", "\"");
    let assets: Value = serde_json::from_str(&assets).unwrap();
    assert_eq!(
        assets["rich-editor/editor.js"],
        discourse_rs::assets::url("", "rich-editor/editor.js")
    );
    assert_eq!(
        assets["prosemirror/prosemirror-model.js"],
        discourse_rs::assets::url("", "prosemirror/prosemirror-model.js")
    );
    assert!(head[loader..].contains(r#"data-base-path=""></script>"#));

    let composer = between(&page, r#"<div id="reply-control""#, "</textarea>");
    assert!(composer.contains(
        r#"data-label-switch-to-markdown="Switch to Markdown editor (%{keyboardShortcut})""#
    ));
    assert!(
        composer
            .contains(r#"data-label-switch-to-rich-text-no-shortcut="Switch to rich text editor""#)
    );
    assert!(composer.contains(r#"data-label-unsupported-token="The rich text editor doesn’t support all features used in this post; switching you to the Markdown editor.""#));
    assert!(composer.contains(r#"data-allow-preview="false" data-composition-mode="1""#));
    assert!(composer.contains(r#"<div class="d-editor-container --rich-editor-enabled">"#));
    assert!(composer.contains(r#"role="toolbar"><button aria-checked="true" aria-keyshortcuts="Ctrl+M" aria-label="Switch to Markdown editor (Ctrl M)" class="composer-toggle-switch --rte" data-rich-editor="true" role="switch" title="Switch to Markdown editor (Ctrl M)" type="button"><span class="composer-toggle-switch__slider"><span aria-hidden="true" class="composer-toggle-switch__left-icon"><svg class="fa d-icon d-icon-fab-markdown"#));
    assert!(composer.contains(r#"<span aria-hidden="true" class="composer-toggle-switch__right-icon --active"><svg class="fa d-icon d-icon-a "#));

    // In markdown mode: the preview, and the switch the other way.
    sqlx::query(
        "UPDATE user_options SET composition_mode = 0 \
         WHERE user_id = (SELECT id FROM users WHERE username = 'user1')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let page = client.get("/latest").await.body;
    let composer = between(&page, r#"<div id="reply-control""#, "</textarea>");
    assert!(composer.contains(r#"data-allow-preview="true" data-composition-mode="0""#));
    assert!(composer.contains(r#"<div class="d-editor-container --markdown-editor-enabled">"#));
    assert!(composer.contains(r#"role="toolbar"><button aria-checked="false" aria-keyshortcuts="Ctrl+M" aria-label="Switch to rich text editor (Ctrl M)" class="composer-toggle-switch --markdown" data-rich-editor="false""#));
    assert!(composer.contains(r#"class="composer-toggle-switch__left-icon --active"><svg"#));

    // Both icons are in the sprite.
    for name in ["fab-markdown", "a"] {
        assert!(
            !discourse_rs::svg_sprite::raw_svg(name).unwrap().is_empty(),
            "{name}"
        );
    }
}

/// A member's pages carry the composer (and the lists a New Topic button);
/// /raw serves a post's markdown to edit, only to who can see it.
#[tokio::test]
async fn members_get_the_composer_and_raw_posts() {
    let db = TestDb::with_clock().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    // Inside user1's tl2_post_edit_time_limit (30 days) for the fixture's
    // replies, seeded 2026-09-30, so the edit button below renders.
    db.pin_clock(Some(
        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 10, 1, 12, 0, 0).unwrap(),
    ))
    .await;

    let mut anon = Client::new(app_state.clone());
    let page = anon.get("/latest").await.body;
    assert!(!page.contains(r#"id="reply-control""#));
    assert!(!page.contains(r#"id="create-topic""#));

    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let page = client.get("/latest").await.body;
    assert!(page.contains(r#"<div id="reply-control" class="closed hide-preview""#));
    assert!(page.contains(&format!(
        r#"<script src="{}" defer></script>"#,
        discourse_rs::assets::url("", "composer.js")
    )));
    assert!(page.contains(r#"id="create-topic" type="button">"#));
    // The chooser: the categories user1 may create topics in, the
    // default_composer_category selected.
    assert!(
        page.contains(r#"class="select-kit single-select combobox combo-box category-chooser"#)
    );
    assert!(page.contains(r#"class="category-row select-kit-row" data-name="Site Feedback""#));

    // Their own post can be edited from its menu.
    let page = client
        .get("/t/parity-fixture-replies-and-posters/35")
        .await
        .body;
    assert!(page.contains(r#"class="btn no-text btn-icon post-action-menu__edit edit btn-flat" data-post-id="36" data-post-number="2""#));
    assert!(page.contains(r#"<section class="topic-area" data-topic-id="35" id="topic">"#));
    // A member's reading is timed (static/js/screen-track.js).
    assert!(page.contains(&format!(
        r#"<script src="{}" defer></script>"#,
        discourse_rs::assets::url("", "screen-track.js")
    )));
    let anon_topic = anon
        .get("/t/parity-fixture-replies-and-posters/35")
        .await
        .body;
    assert!(!anon_topic.contains("screen-track.js"));
    assert_eq!(
        client.get("/assets/screen-track.js").await.status,
        StatusCode::OK
    );
    assert!(
        !page.contains(r#"<form class="reply""#),
        "the composer replaces the form"
    );

    let raw = client.get("/raw/35/2").await;
    assert_eq!(raw.status, StatusCode::OK);
    assert!(
        raw.headers
            .iter()
            .any(|(k, v)| k == "content-type" && v.starts_with("text/plain"))
    );
    assert!(raw.body.starts_with("Reply one from user1"), "{}", raw.body);
    assert_eq!(client.get("/raw/35/99").await.status, StatusCode::NOT_FOUND);
}

/// The progress bar's back button (TopicProgress#goBack) jumps to the
/// reader's last read post: static/js/topic.js looks it up by the holder
/// id Ember's DiscourseURL.jumpToPost uses, `#post_N`, which the page
/// draws inside the stream's `[data-post-number]` wrapper.
#[tokio::test]
async fn the_back_button_names_a_post_the_page_draws() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state);
    client.login("admin", "password").await;
    client.cookies.push(("mobile_view".into(), "1".into()));
    let page = client
        .get("/t/parity-fixture-replies-and-posters/35/2")
        .await
        .body;
    assert!(page.contains(r#"<div class="with-topic-progress topic-navigation">"#));
    // The admin read up to the fourth post (seed/fresh_install.sql).
    assert!(
        page.contains(r#" data-last-read-number="4" data-back-label="Back""#),
        "{page}"
    );
    let wrapper = page
        .find(r#" data-post-number="4"><h2 "#)
        .expect("the fourth post");
    assert!(page[wrapper..].contains(r#" id="post_4">"#));
}

/// The composer's preview: its toggle and where it loads the renderer and
/// the settings from, which cook as the server does.
#[tokio::test]
async fn the_composer_preview_loads_the_renderer_and_settings() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let page = client.get("/latest").await.body;
    assert!(page.contains(r#"class="btn no-text btn-icon btn-transparent btn-mini-toggle toggle-preview" title="hide preview""#));
    let wasm_url = page
        .split(r#"data-preview-wasm=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the composer names the renderer")
        .replace("&#x3D;", "=");
    assert!(
        wasm_url.starts_with("/assets/markdown.wasm?v="),
        "{wasm_url}"
    );
    assert!(page.contains(r#"data-preview-settings="/assets/markdown-settings.json" data-max-oneboxes="50" data-label-show-preview="show preview" data-label-hide-preview="hide preview""#));

    let wasm = client.get(&wasm_url).await;
    assert_eq!(wasm.status, StatusCode::OK);
    assert!(wasm.body.starts_with("\0asm"));
    assert!(
        wasm.headers
            .iter()
            .any(|(k, v)| k == "content-type" && v == "application/wasm")
    );

    let settings = client.get("/assets/markdown-settings.json").await;
    assert_eq!(settings.status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&settings.body).unwrap();
    assert_eq!(json["emoji_set"], "twitter");
    assert_eq!(json["breaks"], true);
    assert!(
        json.get("linkify").is_none(),
        "compiled where it is received"
    );
    // What the preview renders with them is what the post cooks to.
    let render =
        serde_json::from_str::<discourse_rs::pretty_text::render::RenderSettings>(&settings.body)
            .unwrap()
            .compiled()
            .unwrap();
    let (html, _) = discourse_rs::pretty_text::render::render(
        "**hi** :smile: https://example.com",
        &render,
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        html,
        r#"<p><strong>hi</strong> <img src="/images/emoji/twitter/smile.png?v=16" title=":smile:" class="emoji" alt=":smile:" loading="lazy" width="20" height="20"> <a href="https://example.com">https://example.com</a></p>"#
    );
}

/// GET /drafts.json: the member's drafts as the reference serializes the
/// same four (Draft.stream through DraftSerializer, recorded with the
/// drafts made and rolled back): a reply's (shown under the topic's
/// author), a long new topic's (excerpt cut, truncated), an edit's (the
/// post's author) and one on a topic they cannot see (no topic fields).
#[tokio::test]
async fn the_drafts_list_matches_the_reference() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    client.login("user1", "password").await;
    let post_id: i32 =
        sqlx::query_scalar("SELECT id FROM posts WHERE topic_id = 38 AND post_number = 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(post_id, 42, "the reference's post");
    let long = "x".repeat(350);
    let drafts = [
        (
            "topic_35",
            r#"{"reply":"Hello **world** :smile:","action":"reply","reply_to_post_number":null}"#
                .to_string(),
        ),
        (
            "new_topic_1",
            format!(r#"{{"reply":"{long}","title":"T","action":"createTopic","categoryId":4}}"#),
        ),
        (
            "topic_38",
            r#"{"reply":"edit","action":"edit","postId":42}"#.to_string(),
        ),
        (
            "topic_2",
            r#"{"reply":"staff","action":"reply"}"#.to_string(),
        ),
    ];
    for (key, data) in &drafts {
        let current = client.get(&format!("/drafts/{key}.json")).await.json()["draft_sequence"]
            .as_i64()
            .unwrap();
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("draft_key", key)
            .append_pair("sequence", &current.to_string())
            .append_pair("data", data)
            .append_pair("owner", "test")
            .finish();
        let reply = client
            .send(
                Method::POST,
                "/drafts.json",
                &[("x-requested-with", "XMLHttpRequest")],
                &body,
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }

    let reply = client.get("/drafts.json").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let list = reply.json()["drafts"].as_array().unwrap().clone();
    let by_key = |key: &str| -> Value {
        let mut d = list
            .iter()
            .find(|d| d["draft_key"] == key)
            .unwrap_or_else(|| panic!("{key}"))
            .clone();
        assert!(d["created_at"].is_string());
        d.as_object_mut().unwrap().remove("created_at");
        d
    };
    let avatar = "/letter_avatar_proxy/v4/letter/u/5daacb/{size}.png";
    let mut reply_draft = by_key("topic_35");
    // The reference's user1 has posted to the topic more often.
    assert!(reply_draft["sequence"].is_i64());
    reply_draft["sequence"] = json!(3);
    assert_eq!(
        reply_draft,
        json!({"excerpt":"Hello **world** :smile:","draft_key":"topic_35","sequence":3,"draft_username":"user1","avatar_template":avatar,"data":drafts[0].1,"topic_id":35,"username":"user0","username_lower":"user0","name":"User0","user_id":3,"title":"Parity fixture: replies and posters","slug":"parity-fixture-replies-and-posters","category_id":4,"archetype":"regular"})
    );
    assert_eq!(
        by_key("new_topic_1"),
        json!({"excerpt":format!("{}&hellip;", "x".repeat(300)),"truncated":true,"draft_key":"new_topic_1","sequence":0,"draft_username":"user1","avatar_template":avatar,"data":drafts[1].1,"topic_id":null,"username":"user1","username_lower":"user1","name":"User1","user_id":3,"title":null,"archetype":null})
    );
    assert_eq!(
        by_key("topic_38"),
        json!({"excerpt":"edit","draft_key":"topic_38","sequence":0,"draft_username":"user1","avatar_template":avatar,"data":drafts[2].1,"topic_id":38,"username":"user1","username_lower":"user1","name":"User1","user_id":3,"title":"Parity fixture: tagged in a subcategory","slug":"parity-fixture-tagged-in-a-subcategory","category_id":34,"archetype":"regular"})
    );
    assert_eq!(
        by_key("topic_2"),
        json!({"excerpt":"staff","draft_key":"topic_2","sequence":0,"draft_username":"user1","avatar_template":avatar,"data":drafts[3].1,"topic_id":2,"username":"user1","username_lower":"user1","name":"User1","user_id":3,"title":null,"archetype":null})
    );
    assert_eq!(
        client.get("/drafts.json?limit=51").await.status,
        StatusCode::BAD_REQUEST
    );
}

/// The composer's drafts: the New Topic button gains its drafts menu once
/// the member has a draft, and a new topic posted with its draft's key
/// (PostCreator's draft_key) takes the draft with it.
#[tokio::test]
async fn a_new_topic_takes_its_draft_and_the_drafts_menu_follows_the_count() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    client.login("user1", "password").await;
    let page = client.get("/latest").await.body;
    assert!(page.contains(r#"<div class="d-combo-button topic-create-button__combo""#));
    assert!(!page.contains("topic-drafts-menu-trigger"));
    assert!(page.contains(r#"<div id="draft-status" hidden><span class="draft-error" title="">"#));

    let key = "new_topic_1791297368548";
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("draft_key", key)
        .append_pair("sequence", "0")
        .append_pair(
            "data",
            r#"{"reply":"A body long enough to be a post here.","action":"createTopic","title":"A drafted topic title","categoryId":4}"#,
        )
        .append_pair("owner", "test")
        .finish();
    let reply = client
        .send(
            Method::POST,
            "/drafts.json",
            &[("x-requested-with", "XMLHttpRequest")],
            &body,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let page = client.get("/latest").await.body;
    assert!(page.contains(r#"<div class="d-combo-button --has-menu topic-create-button__combo""#));
    assert!(page.contains(r#"<button aria-expanded="false" aria-label="Open the latest drafts menu" class="btn no-text btn-icon fk-d-menu__trigger topic-drafts-menu-trigger d-combo-button-menu btn-primary" title="Open the latest drafts menu" data-identifier="topic-drafts-menu" data-trigger="" type="button" data-draft-count="1""#));

    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("raw", "A body long enough to be a post here.")
        .append_pair("title", "A drafted topic title")
        .append_pair("category", "4")
        .append_pair("draft_key", key)
        .finish();
    let reply = client
        .send(
            Method::POST,
            "/posts.json",
            &[("x-requested-with", "XMLHttpRequest")],
            &body,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM drafts WHERE draft_key = $1 AND user_id = (SELECT id FROM users WHERE username = 'user1')",
    )
    .bind(key)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    assert!(
        !client
            .get("/latest")
            .await
            .body
            .contains("topic-drafts-menu-trigger")
    );
}

/// `Upload.base62_sha1`
fn base62(sha1: &str) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut n: Vec<u8> = (0..sha1.len() / 2)
        .map(|i| u8::from_str_radix(&sha1[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    let mut out = Vec::new();
    while n.iter().any(|b| *b != 0) {
        let mut rem = 0u32;
        for b in n.iter_mut() {
            let acc = (rem << 8) | u32::from(*b);
            *b = (acc / 62) as u8;
            rem = acc % 62;
        }
        out.push(DIGITS[rem as usize]);
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

/// The composer's uploads: the toolbar button, the file picker with the
/// extensions a member may send, the progress line; none of them when
/// nothing may be uploaded. POST /uploads/lookup-urls answers the
/// preview's upload:// urls with the ones that exist, for members only.
#[tokio::test]
async fn the_composer_uploads_and_resolves_short_urls() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let page = client.get("/latest").await.body;
    assert!(page.contains(r#"<button class="btn no-text btn-icon toolbar__button upload" data-action="upload" tabindex="-1" title="Upload" type="button">"#), "{page}");
    assert!(page.contains(r#"<div class="pick-files-button"><input accept=".jpg,.jpeg,.png,.gif,.heic,.heif,.webp,.avif,.svg,.jxl" id="file-uploader" multiple type="file"></div>"#));
    assert!(page.contains(r#"<div id="file-uploading" hidden><div class="spinner small"></div><span></span><a href id="cancel-file-upload">"#));
    assert!(page.contains(r#"data-label-uploading-filename="Uploading: %{filename}…""#));

    let sha1 = "e9d71f5ee7c92d6dc9e92ffdad17b8bd49418f98";
    sqlx::query(
        "INSERT INTO uploads (user_id, original_filename, filesize, sha1, url, extension, created_at, updated_at) \
         VALUES (3, 'a.png', 10, $1, $2, 'png', now(), now())",
    )
    .bind(sha1)
    .bind(format!("/uploads/default/original/1X/{sha1}.png"))
    .execute(&db.pool)
    .await
    .unwrap();
    let short = format!("upload://{}.png", base62(sha1));
    let unknown = format!(
        "upload://{}.png",
        base62("0000000000000000000000000000000000000001")
    );
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("short_urls[]", &short)
        .append_pair("short_urls[]", &unknown)
        .finish();
    let reply = client
        .send(
            Method::POST,
            "/uploads/lookup-urls",
            &[("x-requested-with", "XMLHttpRequest")],
            &body,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        reply.json(),
        json!([{
            "short_url": short,
            "url": format!("/uploads/default/original/1X/{sha1}.png"),
            "short_path": format!("/uploads/short-url/{}.png", base62(sha1)),
        }])
    );

    let mut anon = Client::new(app_state.clone());
    anon.fetch_csrf().await;
    let reply = anon
        .send(
            Method::POST,
            "/uploads/lookup-urls",
            &[("x-requested-with", "XMLHttpRequest")],
            &body,
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    set_setting(&db.pool, "authorized_extensions", 8, "").await;
    let page = client.get("/latest").await.body;
    assert!(!page.contains("file-uploader"));
    assert!(!page.contains("toolbar__button upload"));
}

/// The mobile view's composer (ComposerToggles, composer-container): the
/// toolbar toggle instead of the preview and fullscreen ones, the icon
/// discard and the upload button.
#[tokio::test]
async fn the_mobile_composer_has_its_own_controls() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    client.login("user1", "password").await;
    let desktop = client.get("/latest").await.body;
    assert!(desktop.contains("toggle-fullscreen"));
    assert!(!desktop.contains("toggle-toolbar"));
    client.cookies.push(("mobile_view".into(), "1".into()));
    let page = client.get("/latest").await.body;
    assert!(page.contains(
        r#"<button class="btn no-text btn-icon btn-transparent toggle-toolbar btn-small" title="Hide composer toolbar" type="button">"#
    ), "{page}");
    assert!(!page.contains("toggle-fullscreen"));
    assert!(!page.contains("toggle-preview"));
    assert!(page.contains(
        r#"<button class="btn no-text btn-icon discard-button btn-transparent" title="Discard" type="button"><svg class="fa d-icon d-icon-trash-can"#
    ));
    assert!(page.contains(
        r#"<a aria-label="Upload" class="btn btn-default no-text mobile-file-upload" id="mobile-file-upload">"#
    ));
}

fn between<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
    let from = html
        .find(start)
        .unwrap_or_else(|| panic!("{start} in {html}"));
    let to = from
        + html[from..]
            .find(end)
            .unwrap_or_else(|| panic!("{end} in {html}"));
    &html[from..to]
}

/// Crossing 40rem redraws the page in place (page.js): the body and the
/// `<html>` classes come from the page asked for again, the head stays as
/// it is, so both layouts must load the same one.
#[tokio::test]
async fn both_layouts_load_the_same_head() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let mut anon = Client::new(client.state.clone());
    client.login("user1", "password").await;
    for path in [
        "/latest",
        "/categories",
        "/c/general/4",
        "/t/parity-fixture-replies-and-posters/35",
    ] {
        for c in [&mut client, &mut anon] {
            c.cookies.retain(|(n, _)| n != "mobile_view");
            c.cookies.push(("mobile_view".into(), "0".into()));
            let desktop = c.get(path).await.body;
            c.cookies.retain(|(n, _)| n != "mobile_view");
            c.cookies.push(("mobile_view".into(), "1".into()));
            let mobile = c.get(path).await.body;
            assert!(
                desktop.contains(r#" desktop-view not-mobile-device"#),
                "{desktop}"
            );
            assert!(mobile.contains(r#" mobile-view mobile-device"#), "{mobile}");
            // The CSRF token is masked afresh for each page, and the bus
            // position moves with any transaction on the server between
            // the two requests.
            let head = |html: &str| {
                let mut head = between(html, "<head>", "</head>").to_string();
                if let Some(at) = head.find(r#"<meta name="csrf-token""#) {
                    head = head.replace(between(&head[at..], "<meta", "/>"), "");
                }
                if let Some(at) = head.find(r#"<meta name="bus-position""#) {
                    head = head.replace(between(&head[at..], "<meta", ">"), "");
                }
                head
            };
            assert_eq!(head(&desktop), head(&mobile), "{path}");
        }
    }
}

/// What a redraw changes in the composer it keeps (composer.js'
/// discourse:redraw): ComposerToggles and the submit panel's buttons
/// before the upload line. The rest is the same in both layouts.
#[tokio::test]
async fn the_composer_differs_by_layout_only_in_its_controls() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    client.login("user1", "password").await;
    let desktop = client.get("/latest").await.body;
    client.cookies.push(("mobile_view".into(), "1".into()));
    let mobile = client.get("/latest").await.body;
    let rest = |html: &str| {
        let composer = between(html, r#"<div id="reply-control""#, "<script");
        let controls = between(
            composer,
            r#"<div class="composer-controls">"#,
            r#"<div class="toolbar-visible wmd-controls">"#,
        );
        let lead = between(
            composer,
            r#"<div class="submit-panel">"#,
            r#"<div id="file-uploading""#,
        );
        composer.replace(controls, "").replace(lead, "")
    };
    assert!(
        between(&desktop, r#"<div id="reply-control""#, "<script").contains("toggle-fullscreen")
    );
    assert!(
        between(&mobile, r#"<div id="reply-control""#, "<script").contains("mobile-file-upload")
    );
    assert_eq!(rest(&desktop), rest(&mobile));
}

/// The mobile view's topic footer (TopicFooterButtons' mobile branch):
/// Flag and Mark unread behind the "..." DMenu, the notifications button
/// in the actions without its reason; and the progress bar's fullscreen
/// timeline, ready in its template.
#[tokio::test]
async fn the_mobile_topic_footer_has_its_menu() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    client.login("user1", "password").await;
    client.cookies.push(("mobile_view".into(), "1".into()));
    let page = client
        .get("/t/parity-fixture-replies-and-posters/35")
        .await
        .body;
    assert!(page.contains(
        r#"<button aria-expanded="false" class="btn no-text fk-d-menu__trigger topic-footer-mobile-dropdown-trigger topic-footer-button btn-default" data-identifier="topic-footer-mobile-dropdown" data-trigger="" type="button">"#
    ), "{page}");
    assert!(page.contains(
        r#"<li class="dropdown-menu__item"><button aria-label="Flag" class="btn btn-icon-text topic-footer-button flag-topic" id="topic-footer-button-flag""#
    ));
    assert!(!page.contains("notifications-button-footer"));
    assert!(!page.contains("notifications-tracking-btn__caret\""));
    assert!(page.contains(r#"<template class="topic-timeline-fullscreen"><div class="timeline-container timeline-fullscreen""#));
    assert!(page.contains(r#"<h2><a class="fancy-title" href="/t/parity-fixture-replies-and-posters/35/1">Parity fixture: replies and posters</a></h2>"#));
}

#[tokio::test]
async fn the_composer_stays_across_pages() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    // hx-preserve keeps it open while pages swap (page.js); the default
    // category is the one attribute that follows the page.
    let page = client.get("/latest").await;
    assert!(page.body.contains(
        r#"<div id="reply-control" class="closed hide-preview" hx-preserve="true" data-page-attrs="data-default-category""#
    ), "{}", page.body);
    // The profile tab logs out (user-menu.js).
    let menu = client.get("/user-menu?tab=profile").await;
    assert!(
        menu.body
            .contains(r#"<li class="logout"><button class="btn no-text btn-flat profile-tab-btn" type="button">"#),
        "{}",
        menu.body
    );
    // Paused notifications show their end (dAgeWithTooltip), drawn in the
    // viewer's zone by dates.js; never for DoNotDisturb.forever.
    sqlx::query(
        "INSERT INTO do_not_disturb_timings (user_id, starts_at, ends_at, scheduled) \
         SELECT id, now(), '2099-03-04 05:06:00', false FROM users WHERE username = 'user1'",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let menu = client.get("/user-menu?tab=profile").await;
    assert!(
        menu.body.contains(
            "<span>Pause notifications</span> <span class=\"relative-date\" title=\"Mar 4, 2099 5:06 am\" data-tz-title=\"%{4076283960000:MMM D, YYYY h:mm a}\" data-time=\"4076283960000\" data-format=\"tiny\">"
        ),
        "{}",
        menu.body
    );
    sqlx::query(
        "UPDATE do_not_disturb_timings SET ends_at = '3000-01-01 00:00:00' \
         WHERE user_id = (SELECT id FROM users WHERE username = 'user1')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let menu = client.get("/user-menu?tab=profile").await;
    assert!(
        menu.body
            .contains("<span>Pause notifications</span></span>"),
        "{}",
        menu.body
    );
}

/// A member who chats: every page keeps chat's header icon and sidebar
/// sections current from their channels' new messages.
#[tokio::test(flavor = "multi_thread")]
async fn chat_unread_state_goes_live_on_every_page() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    sqlx::query("UPDATE users SET last_seen_at = now() WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let page = client.get("/latest").await.body;
    assert!(page.contains("&#38;chat=discovery"), "{page}");

    let from = app_state.bus.now().await.unwrap();
    let mut body = client
        .open(&format!("/live?chat=discovery&position={from}"))
        .await;
    let mut buffer = String::new();
    // user0 writes in General, which user1 follows.
    sqlx::query(
        "INSERT INTO chat_messages (id, chat_channel_id, user_id, created_at, updated_at, message, cooked, cooked_version, last_editor_id) \
         VALUES (1, 2, 2, now(), now(), 'hi', '<p>hi</p>', 1, 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE chat_channels SET last_message_id = 1 WHERE id = 2")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    app_state
        .bus
        .publish(
            &mut conn,
            "/chat/2/new-messages",
            &serde_json::json!({ "type": "channel", "channel_id": 2 }),
            Some(&[discourse_rs::bus::group_tag(10)]),
        )
        .await
        .unwrap();
    let html = common::next_sse_event(&mut body, &mut buffer, "chat").await;
    assert!(
        html.starts_with(r#"<li hx-swap-oob="outerHTML:.chat-header-icon" class="header-dropdown-toggle chat-header-icon">"#),
        "{html}"
    );
    assert!(html.contains(r#"<div class="chat-channel-unread-indicator"></div>"#));
    assert!(html.contains(r#"<div hx-swap-oob="outerHTML:.sidebar-section[data-section-name='chat-channels']" class="sidebar-section"#));
    assert!(
        html.contains("sidebar-section-link-content-badge icon unread"),
        "{html}"
    );
}

/// An admin page draws the admin panel, not chat's sidebar sections: its
/// live stream keeps the header icon current and sends no section swaps,
/// whose missing targets htmx would log as console errors.
#[tokio::test(flavor = "multi_thread")]
async fn chat_sections_stay_off_admin_pages() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut admin = Client::new(app_state.clone());
    admin.login("admin", "password").await;
    let page = admin.get("/admin").await.body;
    assert!(page.contains("&#38;admin_panel=1"), "{page}");
    assert!(page.contains("&#38;chat="), "{page}");

    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    sqlx::query("UPDATE users SET last_seen_at = now() WHERE username = 'user1'")
        .execute(&db.pool)
        .await
        .unwrap();
    let from = app_state.bus.now().await.unwrap();
    let mut body = client
        .open(&format!(
            "/live?chat=discovery&admin_panel=1&position={from}"
        ))
        .await;
    let mut buffer = String::new();
    sqlx::query(
        "INSERT INTO chat_messages (id, chat_channel_id, user_id, created_at, updated_at, message, cooked, cooked_version, last_editor_id) \
         VALUES (1, 2, 2, now(), now(), 'hi', '<p>hi</p>', 1, 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE chat_channels SET last_message_id = 1 WHERE id = 2")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    app_state
        .bus
        .publish(
            &mut conn,
            "/chat/2/new-messages",
            &serde_json::json!({ "type": "channel", "channel_id": 2 }),
            Some(&[discourse_rs::bus::group_tag(10)]),
        )
        .await
        .unwrap();
    let html = common::next_sse_event(&mut body, &mut buffer, "chat").await;
    assert!(
        html.starts_with(r#"<li hx-swap-oob="outerHTML:.chat-header-icon" class="header-dropdown-toggle chat-header-icon">"#),
        "{html}"
    );
    assert!(!html.contains(".sidebar-section"), "{html}");
}

/// Chat's client notifications (static/js/chat-drawer.js): the page
/// carries ChatTrackingStateManager's totals and the member's chat_sound
/// and header indicator preference, the stream keeps the totals current
/// and passes /chat/notification-alert on (ChatNotificationManager), none
/// in do not disturb.
#[tokio::test(flavor = "multi_thread")]
async fn chat_alerts_and_totals_reach_the_page() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let user_id: i32 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'user1'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET last_seen_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let totals = |unread: i32| {
        format!(
            r#" hidden data-urgent-count="0" data-mention-count="0" data-unread-count="{unread}"></span>"#
        )
    };
    sqlx::query("UPDATE user_options SET chat_sound = NULL WHERE user_id = $1")
        .bind(user_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let page = client.get("/latest").await.body;
    assert!(
        page.contains(&format!(r#"<span id="chat-tracking-state"{}"#, totals(0))),
        "{page}"
    );
    let script = |page: &str| {
        let at = page.find("/assets/chat-drawer").expect("chat-drawer.js");
        page[at..page[at..].find('>').unwrap() + at].to_string()
    };
    assert!(
        script(&page).ends_with(r#" data-indicator-preference="all_new" defer"#),
        "{}",
        script(&page)
    );
    sqlx::query(
        "UPDATE user_options SET chat_sound = 'soft', chat_header_indicator_preference = 3 WHERE user_id = $1",
    )
    .bind(user_id)
    .execute(&db.pool)
    .await
    .unwrap();
    let page = client.get("/latest").await.body;
    assert!(
        script(&page).ends_with(
            r#" data-indicator-preference="only_mentions" data-chat-sound="soft" defer"#
        ),
        "{}",
        script(&page)
    );

    // Paused before the stream opens.
    let xhr = [("x-requested-with", "XMLHttpRequest")];
    let reply = client
        .send(Method::POST, "/do-not-disturb.json", &xhr, "duration=30")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let from = app_state.bus.now().await.unwrap();
    let mut body = client
        .open(&format!("/live?chat=discovery&position={from}"))
        .await;
    let mut buffer = String::new();
    let alert = |excerpt: &'static str| {
        let (pool, st) = (db.pool.clone(), app_state.clone());
        async move {
            let mut conn = pool.acquire().await.unwrap();
            st.bus
                .publish(
                    &mut conn,
                    &format!("/chat/notification-alert/{user_id}"),
                    &json!({
                        "notification_type": 30,
                        "chat_message_id": 1,
                        "channel_id": 2,
                        "is_direct_message_channel": false,
                        "excerpt": excerpt,
                    }),
                    Some(&[discourse_rs::bus::user_tag(user_id)]),
                )
                .await
                .unwrap();
        }
    };
    // The stream starts as it is first read: paused.
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(header.contains("do-not-disturb-background"), "{header}");
    alert("paused").await;
    let reply = client
        .send(Method::DELETE, "/do-not-disturb.json", &xhr, "")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    common::next_sse_event(&mut body, &mut buffer, "header").await;
    alert("heard").await;
    // The payload as published; the paused one was never sent.
    let event = common::next_sse_event(&mut body, &mut buffer, "chat-notification-alert").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&event).unwrap(),
        json!({
            "notification_type": 30,
            "chat_message_id": 1,
            "channel_id": 2,
            "is_direct_message_channel": false,
            "excerpt": "heard",
        }),
    );

    // user0 writes in General, which user1 follows: the totals follow.
    sqlx::query(
        "INSERT INTO chat_messages (id, chat_channel_id, user_id, created_at, updated_at, message, cooked, cooked_version, last_editor_id) \
         VALUES (1, 2, 2, now(), now(), 'hi', '<p>hi</p>', 1, 2)",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE chat_channels SET last_message_id = 1 WHERE id = 2")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    app_state
        .bus
        .publish(
            &mut conn,
            "/chat/2/new-messages",
            &json!({ "type": "channel", "channel_id": 2 }),
            Some(&[discourse_rs::bus::group_tag(10)]),
        )
        .await
        .unwrap();
    let html = common::next_sse_event(&mut body, &mut buffer, "chat").await;
    assert!(
        html.contains(&format!(
            r#"<span id="chat-tracking-state" hx-swap-oob="true"{}"#,
            totals(1)
        )),
        "{html}"
    );

    // A page without chat hears no chat alerts.
    let mut body = client.open(&format!("/live?position={from}")).await;
    let mut buffer = String::new();
    alert("not for this page").await;
    let mut tx = db.pool.begin().await.unwrap();
    discourse_rs::bus::publish_notification_alert(
        &app_state.bus,
        &mut tx,
        user_id,
        &json!({ "notification_type": 2, "username": "user2", "topic_title": "A topic", "excerpt": "core's", "post_url": "/t/a-topic/35/2" }),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    common::next_sse_event(&mut body, &mut buffer, "notification-alert").await;
    assert!(!buffer.contains("chat-notification-alert"), "{buffer}");
}

#[tokio::test]
async fn tokens_that_find_no_user_are_limited_per_ip() {
    let db = TestDb::new().await;
    let mut cfg = config(RailsEnv::Test, &[]);
    cfg.rate_limits = true;
    let app_state = state(db.pool.clone(), cfg).await;
    let mut client = Client::new(app_state.clone());
    client.login("user1", "password").await;
    let good = client.cookie("_t").unwrap().to_string();
    // Another login's cookie, its token then gone: a bad token.
    let mut other = Client::new(app_state.clone());
    other.login("user2", "password").await;
    let bad = other.cookie("_t").unwrap().to_string();
    sqlx::query("DELETE FROM user_auth_tokens WHERE user_id = 4")
        .execute(&db.pool)
        .await
        .unwrap();
    let with_cookie = |cookie: &str| {
        let mut c = Client::new(app_state.clone());
        c.cookies.push(("_t".into(), cookie.to_string()));
        c
    };
    // Ten lookups that find nobody are anonymous (the cookie cleared).
    for _ in 0..10 {
        let reply = with_cookie(&bad).get("/session/current.json").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    }
    // The eleventh is InvalidAccess, the cookie deleted.
    let reply = with_cookie(&bad).get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert_eq!(reply.json()["error_type"], "invalid_access");
    assert!(
        reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("_t=;") && c.contains("max-age=0"))
    );
    // Past the limit no token is looked up: a good one from the same
    // address is refused too.
    let reply = with_cookie(&good).get("/session/current.json").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn admin_api_keys_share_one_limit() {
    use sha2::{Digest, Sha256};
    let db = TestDb::new().await;
    let mut cfg = config(RailsEnv::Test, &[("max_admin_api_reqs_per_minute", "2")]);
    cfg.rate_limits = true;
    let app_state = state(db.pool.clone(), cfg).await;
    for (id, key) in [(9601, "first-key"), (9602, "second-key")] {
        sqlx::query(
            "INSERT INTO api_keys (id, user_id, created_by_id, created_at, updated_at, key_hash, truncated_key, scope_mode) \
             VALUES ($1, 1, 1, now(), now(), $2, 'abcd', 0)",
        )
        .bind(id)
        .bind(format!("{:x}", Sha256::digest(key.as_bytes())))
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let mut client = Client::new(app_state.clone());
    let get = |key: &'static str| [("api-key", key), ("api-username", "admin")];
    for key in ["first-key", "second-key"] {
        let reply = client
            .send(Method::GET, "/latest.json", &get(key), "")
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }
    // A third request, by either key, is over the site's budget.
    let reply = client
        .send(Method::GET, "/latest.json", &get("first-key"), "")
        .await;
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        reply.body
    );
    assert_eq!(reply.json()["error_type"], "rate_limit");
    assert!(
        reply
            .headers
            .iter()
            .any(|(k, v)| k == "discourse-rate-limit-error-code" && v == "admin_api_key_rate_limit")
    );
}

/// An unknown user API key is invalid access, never anonymous; one sent
/// with an auth cookie (which Rails looks up first, then overrides) is
/// refused rather than guessed at.
#[tokio::test]
async fn user_api_keys_unknown_or_with_a_cookie() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut client = Client::new(app_state);
    let reply = client.get("/latest.json").await;
    assert_eq!(reply.status, StatusCode::OK);
    let reply = client
        .send(Method::GET, "/latest.json", &[("user-api-key", "abc")], "")
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.json()["error_type"], "invalid_access");
    let reply = client
        .send(
            Method::GET,
            "/latest.json",
            &[("user-api-key", "abc"), ("cookie", "_t=abc")],
            "",
        )
        .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

/// The cases' private key (parity/writes/files), for what the
/// authorization encrypts to its public half.
fn decrypt_with_case_key(base64_text: &str) -> String {
    use base64::Engine;
    use rsa::pkcs1::DecodeRsaPrivateKey;
    let pem = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("parity/writes/files/user_api_key_private.pem"),
    )
    .unwrap();
    let key = rsa::RsaPrivateKey::from_pkcs1_pem(&pem).unwrap();
    let compact: String = base64_text.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .unwrap();
    String::from_utf8(key.decrypt(rsa::Pkcs1v15Encrypt, &bytes).unwrap()).unwrap()
}

/// The authorization page as HTML, its form posted back (a redirect to
/// the application with the key and a one-time password), the key used,
/// and the one-time password logging the member in once.
#[tokio::test]
async fn user_api_key_authorization_and_one_time_password() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let pem = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("parity/writes/files/user_api_key_public.pem"),
    )
    .unwrap();
    let fields = [
        ("nonce", "n1"),
        ("scopes", "read,one_time_password"),
        ("client_id", "test-app"),
        ("application_name", "Test App"),
        ("public_key", pem.as_str()),
        ("auth_redirect", "discourse://auth_redirect"),
    ];
    let query: String = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();

    // Anonymous: off to the login page, the request kept for after it.
    let mut anonymous = Client::new(app_state.clone());
    let reply = anonymous.get(&format!("/user-api-key/new?{query}")).await;
    assert_eq!(reply.status, StatusCode::FOUND);
    assert!(
        reply
            .set_cookies()
            .iter()
            .any(|c| c.starts_with("destination_url=%2Fuser-api-key%2Fnew%3F"))
    );

    let mut member = Client::new(app_state.clone());
    assert_eq!(
        member.login("user1", "password").await.status,
        StatusCode::OK
    );
    let reply = member.get(&format!("/user-api-key/new?{query}")).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(
        reply.body.contains("Authorize &quot;Test App&quot;")
            || reply.body.contains("Authorize &#34;Test App&#34;"),
        "{}",
        reply.body
    );
    assert!(
        reply
            .body
            .contains("<li>Create a one-time login token</li>")
    );
    assert!(reply.body.contains(r#"name="authenticity_token""#));
    assert!(
        reply
            .headers
            .iter()
            .any(|(k, v)| k == "cache-control" && v == "no-store")
    );

    let reply = member
        .send(
            Method::POST,
            "/user-api-key",
            &[("accept", "text/html")],
            &query,
        )
        .await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    let location = reply
        .headers
        .iter()
        .find(|(k, _)| k == "location")
        .map(|(_, v)| v.clone())
        .unwrap();
    let (base, params) = location.split_once('?').unwrap();
    assert_eq!(base, "discourse://auth_redirect");
    let params: std::collections::HashMap<String, String> =
        form_urlencoded::parse(params.as_bytes())
            .into_owned()
            .collect();
    let payload: Value = serde_json::from_str(&decrypt_with_case_key(&params["payload"])).unwrap();
    assert_eq!(payload["nonce"], "n1");
    assert_eq!(payload["api"], 4);
    let key = payload["key"].as_str().unwrap().to_string();
    let otp = decrypt_with_case_key(&params["oneTimePassword"]);

    // `otp_<token>` holds User#one_time_password_payload for 10 minutes.
    let (stored, ttl): (String, f64) = sqlx::query_as(
        "SELECT value, extract(epoch FROM expires_at - clock_timestamp())::float8 \
         FROM discourse_rs.cached_values WHERE key = $1",
    )
    .bind(format!("otp_{otp}"))
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let salt: Option<String> =
        sqlx::query_scalar("SELECT password_salt FROM user_passwords WHERE user_id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        serde_json::json!({"user_id": 3, "password_salt": salt}).to_string()
    );
    assert!((590.0..=600.0).contains(&ttl), "{ttl}");

    // The key reads as its member.
    let mut app = Client::new(app_state.clone());
    let reply = app
        .send(
            Method::GET,
            "/session/current.json",
            &[("user-api-key", key.as_str())],
            "",
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["current_user"]["username"], "user1");

    // The one-time password: a confirmation page, then the login.
    let mut browser = Client::new(app_state.clone());
    let reply = browser.get(&format!("/session/otp/{otp}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("Logging in as user1"), "{}", reply.body);
    browser.fetch_csrf().await;
    let reply = browser
        .send(
            Method::POST,
            &format!("/session/otp/{otp}"),
            &[],
            "commit=1",
        )
        .await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    assert!(reply.set_cookies().iter().any(|c| c.starts_with("_t=")));
    let reply = browser.get("/session/current.json").await;
    assert_eq!(reply.json()["current_user"]["username"], "user1");
    // Used once.
    let mut again = Client::new(app_state);
    let reply = again.get(&format!("/session/otp/{otp}")).await;
    assert!(reply.body.contains("alert-error"), "{}", reply.body);
}

/// `otp_<token>` read as Rails reads it: JSON naming the user by id and
/// bound to the password salt. A bare username (the old shape) or a salt
/// from before a password change is an invalid token, and logs no one in.
#[tokio::test]
async fn one_time_password_token_shapes() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let salt: Option<String> =
        sqlx::query_scalar("SELECT password_salt FROM user_passwords WHERE user_id = 3")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let seed = |token: &'static str, value: String| {
        let pool = db.pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            discourse_rs::owned_schema::cached_setex(
                &mut conn,
                &format!("otp_{token}"),
                600,
                &value,
            )
            .await
            .unwrap();
        }
    };
    let rails_shape = serde_json::json!({"user_id": 3, "password_salt": salt}).to_string();

    async fn refused(app_state: &discourse_rs::AppState, token: &str) {
        let mut browser = Client::new(app_state.clone());
        let reply = browser.get(&format!("/session/otp/{token}")).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert!(reply.body.contains("alert-error"), "{}", reply.body);
        assert!(!reply.body.contains("Logging in as"), "{}", reply.body);
        browser.fetch_csrf().await;
        let reply = browser
            .send(
                Method::POST,
                &format!("/session/otp/{token}"),
                &[],
                "commit=1",
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert!(reply.body.contains("alert-error"), "{}", reply.body);
        assert!(!reply.set_cookies().iter().any(|c| c.starts_with("_t=")));
    }

    // The plain-username value an older port wrote.
    seed("aa01", "user1".into()).await;
    refused(&app_state, "aa01").await;
    // A string id fails Ruby's ==.
    seed(
        "aa02",
        serde_json::json!({"user_id": "3", "password_salt": salt}).to_string(),
    )
    .await;
    refused(&app_state, "aa02").await;

    // The Rails shape logs in, once.
    seed("aa03", rails_shape.clone()).await;
    let mut browser = Client::new(app_state.clone());
    let reply = browser.get("/session/otp/aa03").await;
    assert!(reply.body.contains("Logging in as user1"), "{}", reply.body);
    browser.fetch_csrf().await;
    let reply = browser
        .send(Method::POST, "/session/otp/aa03", &[], "commit=1")
        .await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    assert!(reply.set_cookies().iter().any(|c| c.starts_with("_t=")));
    let reply = browser.get("/session/current.json").await;
    assert_eq!(reply.json()["current_user"]["username"], "user1");
    let left: Option<String> =
        sqlx::query_scalar("SELECT value FROM discourse_rs.cached_values WHERE key = 'otp_aa03'")
            .fetch_optional(&db.pool)
            .await
            .unwrap();
    assert_eq!(left, None);

    // A password change since the token was issued invalidates it.
    seed("aa04", rails_shape).await;
    sqlx::query("UPDATE user_passwords SET password_salt = 'changed' WHERE user_id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    refused(&app_state, "aa04").await;
}

/// The device flow through the activation page's HTML: the request link
/// shows the grant, its form authorizes with the user code, and the
/// application's poll gets the key once.
#[tokio::test]
async fn user_api_key_device_flow_through_the_page() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let pem = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("parity/writes/files/user_api_key_public.pem"),
    )
    .unwrap();
    let json = [
        ("accept", "application/json"),
        ("content-type", "application/json"),
    ];
    let mut app = Client::new(app_state.clone());
    let body = json!({
        "nonce": "n2", "scopes": "read", "client_id": "cli", "application_name": "CLI",
        "public_key": pem,
    });
    let reply = app
        .send(
            Method::POST,
            "/user-api-key/device.json",
            &json,
            &body.to_string(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let device = reply.json();
    let device_code = device["device_code"].as_str().unwrap().to_string();
    let user_code = device["user_code"].as_str().unwrap().to_string();
    let link = device["verification_uri_with_request"].as_str().unwrap();
    let request = link.rsplit_once("request=").unwrap().1.to_string();

    let mut member = Client::new(app_state.clone());
    assert_eq!(
        member.login("user1", "password").await.status,
        StatusCode::OK
    );
    let reply = member.get("/user-api-key/activate").await;
    assert!(
        reply.body.contains(r#"action="/user-api-key/activate""#),
        "{}",
        reply.body
    );
    let reply = member
        .get(&format!("/user-api-key/activate?request={request}"))
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("CLI"), "{}", reply.body);
    assert!(
        reply
            .body
            .contains(r#"action="/user-api-key/device/authorize""#)
    );

    let poll = json!({"device_code": device_code}).to_string();
    let reply = app
        .send(Method::POST, "/user-api-key/device/poll.json", &json, &poll)
        .await;
    assert_eq!(reply.json()["status"], "authorization_pending");

    let form = format!("request={request}&code={user_code}");
    let reply = member
        .send(Method::POST, "/user-api-key/device/authorize", &[], &form)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(
        reply.body.contains("Authorization complete"),
        "{}",
        reply.body
    );

    let reply = app
        .send(Method::POST, "/user-api-key/device/poll.json", &json, &poll)
        .await;
    assert_eq!(reply.json()["status"], "authorized", "{}", reply.body);
    let payload: Value = serde_json::from_str(&decrypt_with_case_key(
        reply.json()["payload"].as_str().unwrap(),
    ))
    .unwrap();
    assert_eq!(payload["nonce"], "n2");
    let reply = app
        .send(Method::POST, "/user-api-key/device/poll.json", &json, &poll)
        .await;
    assert_eq!(reply.json()["status"], "expired_token");
}

/// Granting admin with a second factor: the 403 nonce, the TOTP code at
/// /session/2fa, then the replayed PUT; what the reference cannot record
/// (the code follows the clock).
#[tokio::test]
async fn grant_admin_through_the_second_factor_challenge() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut admin = Client::new(app_state.clone());
    let reply = admin.login("admin", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    // Enabled after the login, which would ask for it too.
    let secret = "JBSWY3DPEHPK3PXP";
    sqlx::query(
        "INSERT INTO user_second_factors (user_id, method, data, enabled, name, created_at, updated_at) \
         VALUES (1, 1, $1, true, 'test', now(), now())",
    )
    .bind(secret)
    .execute(&db.pool)
    .await
    .unwrap();
    let xhr = [("x-requested-with", "XMLHttpRequest")];

    let reply = admin
        .send(Method::PUT, "/admin/users/3/grant_admin.json", &xhr, "")
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    let nonce = reply.json()["second_factor_challenge_nonce"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(nonce.len(), 32);

    let now = chrono::Utc::now().timestamp();
    let code = discourse_rs::second_factor::code_at(secret, now).unwrap();
    let form = format!("nonce={nonce}&second_factor_method=1&second_factor_token={code}");
    let reply = admin
        .send(Method::POST, "/session/2fa.json", &xhr, &form)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        reply.json(),
        json!({
            "ok": true,
            "callback_method": "PUT",
            "callback_path": "/admin/users/3/grant_admin.json",
            "redirect_url": "/admin/users/3/user1",
        })
    );
    let last_used: Option<chrono::NaiveDateTime> =
        sqlx::query_scalar("SELECT last_used FROM user_second_factors WHERE user_id = 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(last_used.is_some());

    let replay = format!("second_factor_nonce={nonce}");
    let reply = admin
        .send(
            Method::PUT,
            "/admin/users/3/grant_admin.json",
            &xhr,
            &replay,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json(), json!({ "success": "OK" }));
    let (admin_now, logged): (bool, i64) = sqlx::query_as(
        "SELECT admin, (SELECT count(*) FROM user_histories WHERE action = 32 AND acting_user_id = 1 \
                          AND target_user_id = 3) FROM users WHERE id = 3",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(admin_now);
    assert_eq!(logged, 1);

    // The challenge is spent.
    let reply = admin
        .send(
            Method::PUT,
            "/admin/users/3/grant_admin.json",
            &xhr,
            &replay,
        )
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
}

/// auth_manager_spec.rb: a challenge belongs to the login that started it,
/// answers only its own action and scope, gives way to a newer one and is
/// spent once.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_factor_challenge_is_bound_to_its_login_and_action() {
    use discourse_rs::second_factor_auth::{self as auth, Action, Initiator, Required};
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let action = |name: &'static str, scope: Value| Action { name, scope };
    let required = || Required {
        callback_method: "POST",
        callback_path: "/abc",
        callback_params: json!({ "call_me_back": 4314 }),
        target_user_id: 3,
        description: None,
        redirect_url: None,
    };
    let me = Initiator {
        user_id: Some(3),
        token_id: Some(71),
    };
    let mut conn = st.pool.acquire().await.unwrap();
    let old = auth::start(&mut conn, "s", me, action("A", json!(1)), required())
        .await
        .unwrap();
    let challenge = auth::find(&mut conn, "s", &old, me)
        .await
        .unwrap()
        .ok()
        .unwrap();
    for other in [
        Initiator {
            user_id: Some(4),
            ..me
        },
        Initiator {
            token_id: Some(72),
            ..me
        },
        Initiator::default(),
    ] {
        let found = auth::find(&mut conn, "s", &old, other).await.unwrap();
        assert_eq!(found.err().unwrap().status, StatusCode::NOT_FOUND);
    }

    // A newer challenge takes its place, and the late answer changes nothing.
    let nonce = auth::start(&mut conn, "s", me, action("A", json!(1)), required())
        .await
        .unwrap();
    let late = auth::mark_successful(&mut conn, "s", &challenge, 1)
        .await
        .unwrap();
    assert_eq!(late.err().unwrap().status, StatusCode::NOT_FOUND);
    let pending = auth::complete(&mut conn, "s", &nonce, me, action("A", json!(1)), 3)
        .await
        .unwrap();
    assert_eq!(pending.err().unwrap().status, StatusCode::UNAUTHORIZED);

    let challenge = auth::find(&mut conn, "s", &nonce, me)
        .await
        .unwrap()
        .ok()
        .unwrap();
    assert!(
        auth::mark_successful(&mut conn, "s", &challenge, 1)
            .await
            .unwrap()
            .is_ok()
    );
    for (name, scope, target) in [("B", json!(1), 3), ("A", json!(2), 3), ("A", json!(1), 4)] {
        let wrong = auth::complete(&mut conn, "s", &nonce, me, action(name, scope), target)
            .await
            .unwrap();
        assert_eq!(wrong.err().unwrap().status, StatusCode::NOT_FOUND);
    }

    // Two requests at once: one of them gets it.
    let spend = || {
        let (pool, nonce) = (st.pool.clone(), nonce.clone());
        tokio::spawn(async move {
            let mut conn = pool.acquire().await.unwrap();
            let action = Action {
                name: "A",
                scope: json!(1),
            };
            auth::complete(&mut conn, "s", &nonce, me, action, 3)
                .await
                .unwrap()
                .ok()
        })
    };
    let (a, b) = (spend(), spend());
    let got: Vec<_> = [a.await.unwrap(), b.await.unwrap()]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["call_me_back"], 4314);
}

/// users_email_controller_spec.rb: the second factor given for one email
/// change doesn't confirm another.
#[tokio::test]
async fn a_second_factor_for_one_email_change_does_not_confirm_another() {
    let db = TestDb::new().await;
    let mut member = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    member.login("user1", "password").await;
    let secret = "JBSWY3DPEHPK3PXP";
    sqlx::query(
        "INSERT INTO user_second_factors (user_id, method, data, enabled, name, created_at, updated_at) \
         VALUES (3, 1, $1, true, 'test', now(), now())",
    )
    .bind(secret)
    .execute(&db.pool)
    .await
    .unwrap();
    for (id, token) in [(9601, "first-change"), (9602, "second-change")] {
        sqlx::query(
            "INSERT INTO email_tokens (id, user_id, email, token_hash, scope, expired, confirmed, created_at, updated_at) \
             VALUES ($1, 3, $2 || '@example.com', encode(sha256(convert_to($2, 'UTF8')), 'hex'), 4, false, false, now(), now())",
        )
        .bind(id)
        .bind(token)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO email_change_requests (user_id, old_email, new_email, new_email_token_id, change_state, created_at, updated_at) \
             VALUES (3, 'user1@example.com', $2 || '@example.com', $1, 2, now(), now())",
        )
        .bind(id)
        .bind(token)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let xhr = [("x-requested-with", "XMLHttpRequest")];
    let first = "/u/confirm-new-email/first-change.json";
    let reply = member.send(Method::PUT, first, &xhr, "").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    let nonce = reply.json()["second_factor_challenge_nonce"]
        .as_str()
        .unwrap()
        .to_string();
    let now = chrono::Utc::now().timestamp();
    let code = discourse_rs::second_factor::code_at(secret, now).unwrap();
    let form = format!("nonce={nonce}&second_factor_method=1&second_factor_token={code}");
    let reply = member
        .send(Method::POST, "/session/2fa.json", &xhr, &form)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    let replay = format!("second_factor_nonce={nonce}");
    let second = "/u/confirm-new-email/second-change.json";
    let reply = member.send(Method::PUT, second, &xhr, &replay).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    let email = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT email FROM user_emails WHERE user_id = 3 AND \"primary\"",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    assert_eq!(email().await, "user1@example.com");

    // It still confirms its own.
    let reply = member.send(Method::PUT, first, &xhr, &replay).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(email().await, "first-change@example.com");
}

/// A DiscourseConnect request answered by the login itself (the
/// `sso_payload` cookie): the challenge it starts is the new login's, so
/// the member can go on to complete it. A backup code leaves it to ask.
#[tokio::test]
async fn a_challenge_started_by_the_login_itself_can_be_completed() {
    use discourse_rs::{discourse_connect, second_factor};
    let db = TestDb::new().await;
    common::set_setting(&db.pool, "enable_discourse_connect_provider", 5, "t").await;
    common::set_setting(
        &db.pool,
        "discourse_connect_provider_secrets",
        8,
        "provider.example.com|prov-secret",
    )
    .await;
    let secret = "JBSWY3DPEHPK3PXP";
    sqlx::query(
        "INSERT INTO user_second_factors (user_id, method, data, enabled, name, created_at, updated_at) \
         VALUES (3, 1, $1, true, 'test', now(), now())",
    )
    .bind(secret)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut conn = db.pool.acquire().await.unwrap();
    let codes = second_factor::generate_backup_codes(
        &mut conn,
        3,
        second_factor::backup_code_iterations(RailsEnv::Test),
    )
    .await
    .unwrap();
    drop(conn);
    let mut member = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);

    let fields = form_urlencoded::Serializer::new(String::new())
        .append_pair("nonce", "provider-nonce")
        .append_pair("return_sso_url", "https://provider.example.com/sso_return")
        .append_pair("require_2fa", "true")
        .finish();
    let sso = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, fields);
    let sig = discourse_connect::sign(&sso, "prov-secret");
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("sso", &sso)
        .append_pair("sig", &sig)
        .finish();
    let reply = member.get(&format!("/session/sso_provider?{query}")).await;
    assert_eq!(reply.status, StatusCode::FOUND, "{}", reply.body);
    member.fetch_csrf().await;

    let xhr = [("x-requested-with", "XMLHttpRequest")];
    let form = format!(
        "login=user1&password=password&second_factor_method=2&second_factor_token={}",
        codes[0]
    );
    let reply = member
        .send(Method::POST, "/session.json", &xhr, &form)
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    let nonce = reply.json()["second_factor_challenge_nonce"]
        .as_str()
        .unwrap()
        .to_string();

    let code = second_factor::code_at(secret, chrono::Utc::now().timestamp()).unwrap();
    let form = format!("nonce={nonce}&second_factor_method=1&second_factor_token={code}");
    let reply = member
        .send(Method::POST, "/session/2fa.json", &xhr, &form)
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let reply = member
        .get(&format!(
            "/session/sso_provider?second_factor_nonce={nonce}"
        ))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let reply = reply.json();
    let location = reply["redirect_url"].as_str().unwrap();
    assert!(
        location.starts_with("https://provider.example.com/sso_return?sso="),
        "{location}"
    );
}

/// The 2FA page once the member's allowed methods are gone.
#[tokio::test]
async fn the_second_factor_page_says_when_no_method_is_left() {
    let db = TestDb::new().await;
    let mut admin = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    admin.login("admin", "password").await;
    sqlx::query(
        "INSERT INTO user_second_factors (user_id, method, data, enabled, name, created_at, updated_at) \
         VALUES (1, 1, 'JBSWY3DPEHPK3PXP', true, 'test', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let reply = admin
        .send(
            Method::PUT,
            "/admin/users/3/grant_admin.json",
            &[("x-requested-with", "XMLHttpRequest")],
            "",
        )
        .await;
    let nonce = reply.json()["second_factor_challenge_nonce"]
        .as_str()
        .unwrap()
        .to_string();
    sqlx::query("DELETE FROM user_second_factors")
        .execute(&db.pool)
        .await
        .unwrap();
    let html = admin.get(&format!("/session/2fa?nonce={nonce}")).await.body;
    assert!(
        html.contains("None of your current two-factor methods can be used for this request."),
        "{html}"
    );
}

/// The tags a /bus subscriber holds follow MessageBus.group_ids_lookup:
/// an admin holds every group, a member their own plus logged_in_users
/// and everyone (only logged_in_users with granular permissions), and an
/// anonymous viewer anonymous_users.
#[tokio::test(flavor = "multi_thread")]
async fn bus_tags_follow_message_bus_group_ids() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let tags = |viewer: Option<i32>| {
        let app_state = &app_state;
        async move {
            let mut conn = app_state.pool.acquire().await.unwrap();
            let settings = discourse_rs::site_settings::SiteSettings::load(
                &mut conn,
                &app_state.site_setting_defs,
                &app_state.config.globals,
            )
            .await
            .unwrap();
            discourse_rs::bus::tags(&mut conn, &settings, viewer)
                .await
                .unwrap()
        }
    };
    let ids = |sql: &'static str| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, i32>(sql)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let group_tags = |tags: &[String]| -> Vec<String> {
        let mut g: Vec<String> = tags
            .iter()
            .filter(|t| t.starts_with("group:") && !t.contains("chat-restricted"))
            .cloned()
            .collect();
        g.sort();
        g.dedup();
        g
    };
    let sorted = |ids: Vec<i32>| -> Vec<String> {
        let mut g: Vec<String> = ids.into_iter().map(discourse_rs::bus::group_tag).collect();
        g.sort();
        g.dedup();
        g
    };

    assert_eq!(tags(None).await, vec!["group:4".to_string()]);

    let admin = ids("SELECT id FROM users WHERE admin AND id > 0 ORDER BY id LIMIT 1").await[0];
    let mut every = ids("SELECT id FROM groups").await;
    every.extend([5, 0]);
    let held = tags(Some(admin)).await;
    assert!(held.contains(&format!("user:{admin}")), "{held:?}");
    assert_eq!(group_tags(&held), sorted(every));

    let member =
        ids("SELECT id FROM users WHERE NOT admin AND id > 0 ORDER BY id LIMIT 1").await[0];
    let mut own: Vec<i32> =
        sqlx::query_scalar("SELECT group_id FROM group_users WHERE user_id = $1")
            .bind(member)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    own.push(5);
    for (granular, everyone) in [("t", false), ("f", true)] {
        set_setting(
            &db.pool,
            "granular_anonymous_and_logged_in_groups_permissions",
            BOOL,
            granular,
        )
        .await;
        let mut want = own.clone();
        if everyone {
            want.push(0);
        }
        let held = tags(Some(member)).await;
        assert!(held.contains(&format!("user:{member}")), "{held:?}");
        assert_eq!(group_tags(&held), sorted(want), "granular {granular}");
    }
}

/// TopicStatus' pin toggle (topic-status.gjs): a member's pinned status is
/// `a.pin-toggle-button`, a visitor's the span. TopicsController#clear_pin
/// and #re_pin set and clear the member's `cleared_pinned_at`, and the
/// lists and the topic follow (PinnedCheck).
#[tokio::test]
async fn members_clear_and_restore_a_topics_pin() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let mut anon = Client::new(client.state.clone());
    anon.fetch_csrf().await;
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    client.fetch_csrf().await;
    let xhr = [("x-requested-with", "XMLHttpRequest")];
    let cleared = |topic_id: i32| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<chrono::NaiveDateTime>>(
                "SELECT cleared_pinned_at FROM topic_users WHERE topic_id = $1 \
                   AND user_id = (SELECT id FROM users WHERE username = 'user1')",
            )
            .bind(topic_id)
            .fetch_optional(&pool)
            .await
            .unwrap()
        }
    };
    let topic = |list: &Value, id: i64| -> Value {
        list["topic_list"]["topics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("topic {id} in {list}"))
    };
    let row = |page: &str, id: i64| -> String {
        let marker = format!(r#"data-topic-id="{id}">"#);
        let start = page.find(&marker).unwrap_or_else(|| panic!("{marker}"));
        page[start..start + page[start..].find("</tr>").unwrap()].to_string()
    };
    let thumbtack = |class: &str| {
        format!(
            r##"<svg class="fa d-icon d-icon-thumbtack svg-icon fa-width-auto{class} svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#thumbtack"></use></svg>"##
        )
    };
    let pinned_help = "This topic is pinned for you; it will display at the top of its category";
    let unpinned_help = "This topic is unpinned for you; it will display in regular order";
    let pinned_link = format!(
        r#"<span class="topic-statuses"><a class="topic-status --pinned pin-toggle-button" href="" title="{pinned_help}">{}</a></span>"#,
        thumbtack("")
    );
    let unpinned_link = format!(
        r#"<span class="topic-statuses"><a class="topic-status --unpinned pin-toggle-button" href="" title="{unpinned_help}">{}</a></span>"#,
        thumbtack(" unpinned")
    );
    let pinned_span = format!(
        r#"<span class="topic-statuses"><span class="topic-status --pinned" title="{pinned_help}">{}</span></span>"#,
        thumbtack("")
    );

    // Topic 5 is pinned globally; user1 has no topic user for it.
    assert_eq!(cleared(5).await, None);
    let page = client.get("/latest").await.body;
    assert!(row(&page, 5).contains(&pinned_link), "{}", row(&page, 5));
    // topic-status.js, with the titles it swaps.
    assert!(page.contains(&format!(
        r#"" data-pinned="{pinned_help}" data-unpinned="{unpinned_help}"></script>"#
    )));
    let visitor = anon.get("/latest").await.body;
    assert!(
        row(&visitor, 5).contains(&pinned_span),
        "{}",
        row(&visitor, 5)
    );
    assert!(!visitor.contains("pin-toggle-button"));
    assert!(!visitor.contains("topic-status.js"));
    // The topic's title and the docked header's copy.
    let page = client.get("/t/welcome-to-discourse/5").await.body;
    assert_eq!(page.matches(&pinned_link).count(), 2, "{page}");
    let visitor = anon.get("/t/welcome-to-discourse/5").await.body;
    assert_eq!(visitor.matches(&pinned_span).count(), 2);
    assert!(!visitor.contains("pin-toggle-button"));

    // requires_login
    let reply = anon.send(Method::PUT, "/t/5/clear-pin", &xhr, "").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.json()["error_type"], "not_logged_in");
    let reply = anon.send(Method::PUT, "/t/5/re-pin", &xhr, "").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.json()["error_type"], "not_logged_in");

    // clear_pin: `render body: nil`, and the topic user it makes.
    let before = chrono::Utc::now().naive_utc();
    let reply = client.send(Method::PUT, "/t/5/clear-pin", &xhr, "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body, "");
    let at = cleared(5).await.flatten().expect("cleared_pinned_at");
    assert!(at >= before - chrono::Duration::seconds(1), "{at}");
    let list = client.get("/latest.json").await.json();
    assert_eq!(topic(&list, 5)["pinned"], false);
    assert_eq!(topic(&list, 5)["unpinned"], true);
    // No longer held at the top.
    assert_ne!(list["topic_list"]["topics"][0]["id"], 5);
    let view = client.get("/t/5.json").await.json();
    assert_eq!(view["pinned"], false);
    assert_eq!(view["unpinned"], true);
    let page = client.get("/latest").await.body;
    assert!(row(&page, 5).contains(&unpinned_link), "{}", row(&page, 5));
    let page = client.get("/t/welcome-to-discourse/5").await.body;
    assert_eq!(page.matches(&unpinned_link).count(), 2, "{page}");
    // The pin is the member's own.
    let visitor = anon.get("/latest").await.body;
    assert!(row(&visitor, 5).contains(&pinned_span));
    assert_eq!(
        anon.get("/latest.json").await.json()["topic_list"]["topics"][0]["id"],
        5
    );

    // re_pin
    let reply = client.send(Method::PUT, "/t/5/re-pin.json", &xhr, "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body, "");
    assert_eq!(cleared(5).await, Some(None));
    let list = client.get("/latest.json").await.json();
    assert_eq!(list["topic_list"]["topics"][0]["id"], 5);
    assert_eq!(topic(&list, 5)["pinned"], true);
    assert_eq!(topic(&list, 5)["unpinned"], Value::Null);
    let page = client.get("/latest").await.body;
    assert!(row(&page, 5).contains(&pinned_link));

    // A topic that isn't pinned takes the time all the same, and shows
    // neither status; re_pin on a topic with no topic user makes one.
    assert_eq!(cleared(35).await, Some(None));
    let reply = client.send(Method::PUT, "/t/35/clear-pin", &xhr, "").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(cleared(35).await.flatten().is_some());
    let list = client.get("/latest.json").await.json();
    assert_eq!(topic(&list, 35)["pinned"], false);
    assert_ne!(topic(&list, 35)["unpinned"], true);
    assert!(!row(&client.get("/latest").await.body, 35).contains("pin-toggle-button"));
    assert_eq!(cleared(4).await, None);

    // ensure_can_see!: another's message, a restricted category's topic,
    // a deleted topic and none at all are InvalidAccess.
    for id in [36, 4, 40, 999_999] {
        for action in ["clear-pin", "re-pin"] {
            let path = format!("/t/{id}/{action}");
            let reply = client.send(Method::PUT, &path, &xhr, "").await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(reply.json()["error_type"], "invalid_access", "{path}");
        }
        assert_eq!(cleared(id).await, None);
    }
    // Without the CSRF token nothing is written.
    client.csrf = None;
    let reply = client.send(Method::PUT, "/t/5/clear-pin", &xhr, "").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(cleared(5).await, Some(None));
}

/// The user menu's "Pause notifications" (UserMenuProfileTabContent's
/// doNotDisturbClick): the item carries what DoNotDisturbModal draws
/// while notifications aren't paused; DoNotDisturbController#create takes
/// each of the modal's durations and #destroy ends the active timing; the
/// current user's do_not_disturb_until and the header's moon follow, the
/// moon going on its own as the timing ends.
#[tokio::test(flavor = "multi_thread")]
async fn the_user_menu_pauses_notifications() {
    let db = TestDb::new().await;
    let mut client = Client::new(state(db.pool.clone(), config(RailsEnv::Test, &[])).await);
    let mut anon = Client::new(client.state.clone());
    anon.fetch_csrf().await;
    let reply = client.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    client.fetch_csrf().await;
    let xhr = [("x-requested-with", "XMLHttpRequest")];
    let timings = || {
        let pool = db.pool.clone();
        async move {
            sqlx::query_as::<_, (chrono::NaiveDateTime, chrono::NaiveDateTime, bool)>(
                "SELECT starts_at, ends_at, scheduled FROM do_not_disturb_timings \
                 WHERE user_id = (SELECT id FROM users WHERE username = 'user1') ORDER BY id",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let clear = || {
        let pool = db.pool.clone();
        async move {
            sqlx::query("DELETE FROM do_not_disturb_timings")
                .execute(&pool)
                .await
                .unwrap();
        }
    };

    // Not paused: the modal's title, tiles and schedule button.
    let menu = client.get("/user-menu?tab=profile").await.body;
    assert!(
        menu.contains(
            "<li class=\"do-not-disturb\" data-modal=\"{&quot;title&quot;:&quot;Pause notifications for…&quot;,&quot;options&quot;:[[&quot;30&quot;,&quot;30 minutes&quot;],[&quot;60&quot;,&quot;1 hour&quot;],[&quot;120&quot;,&quot;2 hours&quot;],[&quot;tomorrow&quot;,&quot;Until tomorrow&quot;]],&quot;set_schedule&quot;:&quot;Set a notification schedule&quot;,&quot;schedule_url&quot;:&quot;/u/user1/preferences/notifications&quot;}\"><button class=\"btn no-text btn-flat profile-tab-btn\" type=\"button\">"
        ),
        "{menu}"
    );
    let current = client.get("/session/current.json").await.json();
    assert_eq!(current["current_user"]["do_not_disturb_until"], Value::Null);

    // requires_login
    for method in [Method::POST, Method::DELETE] {
        let reply = anon
            .send(method, "/do-not-disturb.json", &xhr, "duration=30")
            .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert_eq!(reply.json()["error_type"], "not_logged_in");
    }
    // Discourse::InvalidParameters: no duration, or one that is neither
    // minutes nor "tomorrow".
    for body in ["", "duration=", "duration=later"] {
        let reply = client
            .send(Method::POST, "/do-not-disturb.json", &xhr, body)
            .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(reply.json()["error_type"], "invalid_parameters", "{body}");
    }
    // ends_at_greater_than_starts_at
    let reply = client
        .send(Method::POST, "/do-not-disturb.json", &xhr, "duration=-5")
        .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.json()["errors"], json!(["Ends at is invalid"]));
    assert!(timings().await.is_empty());

    // The modal's minutes.
    for minutes in [30, 60, 120] {
        let before = chrono::Utc::now().naive_utc();
        let reply = client
            .send(
                Method::POST,
                "/do-not-disturb.json",
                &xhr,
                &format!("duration={minutes}"),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let rows = timings().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let (starts_at, ends_at, scheduled) = rows[0];
        assert!(!scheduled);
        let slack = chrono::Duration::seconds(5);
        assert!(
            starts_at >= before - slack && starts_at <= before + slack,
            "{starts_at}"
        );
        let length = ends_at - starts_at;
        assert!(
            (length - chrono::Duration::minutes(minutes)).abs() < slack,
            "{minutes}: {length}"
        );
        // The answer's ends_at is the current user's do_not_disturb_until.
        let answered = reply.json()["ends_at"].clone();
        assert!(answered.is_string(), "{}", reply.body);
        let current = client.get("/session/current.json").await.json();
        assert_eq!(current["current_user"]["do_not_disturb_until"], answered);
        clear().await;
    }

    // "tomorrow": Time.now.end_of_day.
    let reply = client
        .send(
            Method::POST,
            "/do-not-disturb.json",
            &xhr,
            "duration=tomorrow",
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let rows = timings().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (starts_at, ends_at, _) = rows[0];
    // Unless the day turned between the request and here.
    assert!(
        ends_at.date() == starts_at.date() || ends_at.date() == chrono::Utc::now().date_naive(),
        "{ends_at}"
    );
    assert_eq!(
        ends_at.format("%H:%M:%S%.6f").to_string(),
        "23:59:59.999999"
    );

    // Paused: the item is on with its end, and has no modal to open.
    let menu = client.get("/user-menu?tab=profile").await.body;
    assert!(
        menu.contains("<li class=\"do-not-disturb enabled\"><button class=\"btn no-text btn-flat profile-tab-btn\" type=\"button\"><svg class=\"fa d-icon d-icon-toggle-on "),
        "{menu}"
    );
    assert!(
        menu.contains("<span>Pause notifications</span> <span class=\"relative-date\""),
        "{menu}"
    );
    assert!(!menu.contains("data-modal"), "{menu}");

    // The header's moon, with the page and live; #destroy takes it away.
    let moon = r#"<div class="do-not-disturb-background" title="Notifications paused">"#;
    assert!(client.get("/latest").await.body.contains(moon));
    let mut body = client.open("/live").await;
    let mut buffer = String::new();
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(header.contains(moon), "{header}");
    let reply = client
        .send(Method::DELETE, "/do-not-disturb.json", &xhr, "")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json(), json!({ "success": "OK" }));
    assert!(timings().await.is_empty());
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(!header.contains(moon), "{header}");
    let reply = client
        .send(Method::POST, "/do-not-disturb.json", &xhr, "duration=30")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(header.contains(moon), "{header}");
    // canUserReceiveNotifications: an alert isn't shown while paused.
    let user_id: i32 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'user1'")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let alert_state = client.state.clone();
    let alert = |excerpt: &'static str| {
        let (pool, st) = (db.pool.clone(), alert_state.clone());
        async move {
            let mut tx = pool.begin().await.unwrap();
            discourse_rs::bus::publish_notification_alert(
                &st.bus,
                &mut tx,
                user_id,
                &json!({
                    "notification_type": 2,
                    "username": "user2",
                    "topic_title": "A topic",
                    "excerpt": excerpt,
                    "post_url": "/t/a-topic/35/2",
                }),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
    };
    alert("A reply").await;
    let reply = client
        .send(Method::DELETE, "/do-not-disturb.json", &xhr, "")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        header.starts_with(r#"<button id="toggle-current-user""#),
        "{header}"
    );
    assert!(!header.contains(moon), "{header}");
    alert("A reply").await;
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(
        header.starts_with(r#"<div id="notification-alert""#),
        "{header}"
    );
    // The desktop notification's event goes with it, and not while
    // paused: the next one the stream holds is the one sent after.
    let excerpt = |event: String| {
        serde_json::from_str::<serde_json::Value>(&event).unwrap()["excerpt"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let event = common::next_sse_event(&mut body, &mut buffer, "notification-alert").await;
    assert_eq!(excerpt(event), "A reply");
    let reply = client
        .send(Method::POST, "/do-not-disturb.json", &xhr, "duration=30")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    alert("paused").await;
    let reply = client
        .send(Method::DELETE, "/do-not-disturb.json", &xhr, "")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    alert("shown").await;
    let event = common::next_sse_event(&mut body, &mut buffer, "notification-alert").await;
    assert_eq!(excerpt(event), "shown");
    drop(body);
    let from = client.state.bus.now().await.unwrap();
    let reply = client
        .send(Method::POST, "/do-not-disturb.json", &xhr, "duration=30")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let current = client.get("/session/current.json").await.json();
    assert!(current["current_user"]["do_not_disturb_until"].is_string());
    assert!(!client.get("/latest").await.body.contains("data-modal"));
    // The pause's message is waited for before its end is changed below: a
    // stream it reached after opening would take the later end from it.
    common::heard(
        &client.state,
        from,
        &format!("/do-not-disturb/{user_id}"),
        user_id,
        1,
    )
    .await;

    // The notifications service's timer: the moon goes as the timing ends,
    // with no message.
    sqlx::query("UPDATE do_not_disturb_timings SET ends_at = now() + interval '2 seconds'")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut body = client.open("/live").await;
    let mut buffer = String::new();
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(header.contains(moon), "{header}");
    let header = common::next_sse_event(&mut body, &mut buffer, "header").await;
    assert!(!header.contains(moon), "{header}");
}

/// A message's page keeps its browse more line counted
/// (BrowseMore#privateMessageBrowseMoreMessage over pmTopicTrackingState):
/// a reply the reader has not read counts as unread, and their read of it
/// takes it off again. Message 42 is user1's to user0, whose reply is
/// post 49; user1 has read its first post.
#[tokio::test(flavor = "multi_thread")]
async fn a_messages_browse_more_line_follows_the_readers_tracking_state() {
    use discourse_rs::pm_tracking_state as pm;
    const USER1: i32 = 3;
    let db = TestDb::new().await;
    let st = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let settings = {
        let mut conn = st.pool.acquire().await.unwrap();
        discourse_rs::site_settings::SiteSettings::load(
            &mut conn,
            &st.site_setting_defs,
            &st.config.globals,
        )
        .await
        .unwrap()
    };
    let mut client = Client::new(st.clone());
    client.login("user1", "password").await;
    let from = st.bus.now().await.unwrap();
    // The page drawn with the first post alone.
    let mut body = client
        .open(&format!("/live?topic=42&posts=1-1&position={from}"))
        .await;
    let mut buffer = String::new();
    let swap = r#"<h3 class="more-topics__browse-more" hx-swap-oob="outerHTML:.more-topics__browse-more">"#;

    let mut tx = db.pool.begin().await.unwrap();
    pm::publish_unread(&st.bus, &settings, &mut tx, 49)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // The message format's own line breaks, collapsed. user1 has two new
    // messages besides.
    let line = |html: &str| html.split_whitespace().collect::<Vec<_>>().join(" ");
    let html = line(&common::next_sse_event(&mut body, &mut buffer, "more-topics").await);
    assert_eq!(
        html,
        format!(
            r#"{swap} There is <a href="/u/user1/messages/unread">1 unread</a> and <a href="/u/user1/messages/new">2 new</a> messages remaining, or browse other <a href="/u/user1/messages">personal messages</a> </h3>"#
        )
    );

    // A read that leaves the line as it is sends nothing: the next line
    // is the reply's read.
    let mut tx = db.pool.begin().await.unwrap();
    pm::publish_read(&st.bus, &settings, &mut tx, 42, Some(1), USER1, Some(3))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query(
        "UPDATE topic_users SET last_read_post_number = 2 WHERE topic_id = 42 AND user_id = $1",
    )
    .bind(USER1)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    pm::publish_read(&st.bus, &settings, &mut tx, 42, Some(2), USER1, Some(3))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let html = line(&common::next_sse_event(&mut body, &mut buffer, "more-topics").await);
    assert_eq!(
        html,
        format!(
            r#"{swap} There are <a href="/u/user1/messages/new">2 new</a> messages remaining, or browse other <a href="/u/user1/messages">personal messages</a> </h3>"#
        )
    );

    // A topic that is not a message has no such line to keep.
    let from = st.bus.now().await.unwrap();
    let mut body = client
        .open(&format!("/live?topic=35&posts=1-5&position={from}"))
        .await;
    let mut buffer = String::new();
    let mut tx = db.pool.begin().await.unwrap();
    pm::publish_read(&st.bus, &settings, &mut tx, 42, Some(1), USER1, Some(3))
        .await
        .unwrap();
    discourse_rs::bus::publish_post_change(
        &discourse_rs::posting::Ctx {
            host: &discourse_rs::pretty_text::Host::from_state(&st),
            settings: &settings,
            config: &st.config,
            i18n: &st.i18n,
            bus: &st.bus,
        },
        &mut tx,
        36,
        "revised",
        Default::default(),
        true,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    common::next_sse_event(&mut body, &mut buffer, "post").await;
    assert!(!buffer.contains("more-topics"), "{buffer}");
}

/// An admin API key's source IP allowlist (b5847f48434): its own entries,
/// the site default when it includes it, then its expiry (157bde306cf).
#[tokio::test]
async fn admin_api_keys_check_source_ip_and_expiry() {
    use sha2::{Digest, Sha256};
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    sqlx::query(
        "INSERT INTO site_settings (name, data_type, value, created_at, updated_at) \
         VALUES ('api_key_default_allowed_ips', 8, '198.51.100.0/24', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let keys: [(i32, &str, Option<&str>, bool, &str); 5] = [
        (9611, "own-match", Some("{203.0.113.0/24}"), false, "NULL"),
        (9612, "own-miss", Some("{198.51.100.0/24}"), false, "NULL"),
        (9613, "default-miss", None, true, "NULL"),
        (9614, "blocked", Some("{}"), false, "NULL"),
        (
            9615,
            "expired",
            Some("{203.0.113.0/24}"),
            false,
            "now() - interval '1 minute'",
        ),
    ];
    for (id, key, ips, include_default, expires) in keys {
        sqlx::query(&format!(
            "INSERT INTO api_keys (id, user_id, created_by_id, created_at, updated_at, key_hash, \
                                   truncated_key, scope_mode, allowed_ips, allowed_ips_include_default, expires_at) \
             VALUES ($1, 1, 1, now(), now(), $2, 'abcd', 0, $3::inet[], $4, {expires})"
        ))
        .bind(id)
        .bind(format!("{:x}", Sha256::digest(key.as_bytes())))
        .bind(ips)
        .bind(include_default)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let mut client = Client::new(app_state.clone());
    for (key, ok) in [
        ("own-match", true),
        ("own-miss", false),
        ("default-miss", false),
        ("blocked", false),
        ("expired", false),
    ] {
        let headers = [
            ("api-key", key),
            ("api-username", "admin"),
            ("x-forwarded-for", "203.0.113.7"),
        ];
        let reply = client
            .send(Method::GET, "/session/current.json", &headers, "")
            .await;
        assert_eq!(reply.status == StatusCode::OK, ok, "{key}: {}", reply.body);
    }
}

/// A password change that commits while a key is being asked for: the key's
/// request waits for the same lock, then finds its session revoked
/// (`with_revalidated_credential`).
#[tokio::test(flavor = "multi_thread")]
async fn a_key_asked_for_during_a_password_change_is_refused() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    let mut member = Client::new(app_state.clone());
    let reply = member.login("user1", "password").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    member.fetch_csrf().await;

    let mut change = db.pool.begin().await.unwrap();
    let revoked =
        discourse_rs::session::credentials::revoke_after_password_change(&mut change, 3, true)
            .await
            .unwrap();
    assert_eq!(revoked.details(), None);
    let asking = tokio::spawn(async move {
        member
            .send(Method::POST, "/calendar-subscriptions.json", &[], "")
            .await
    });
    let started = std::time::Instant::now();
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
               WHERE datname = current_database() AND wait_event_type = 'Lock')",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        if waiting {
            break;
        }
        assert!(!asking.is_finished(), "the request waits for the change");
        assert!(started.elapsed().as_secs() < 30, "never waited");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    change.commit().await.unwrap();
    let reply = asking.await.unwrap();
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    let keys: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_api_keys WHERE user_id = 3 AND revoked_at IS NULL",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(keys, 0);

    // A session of its own gets one.
    let mut member = Client::new(app_state);
    member.login("user1", "password").await;
    member.fetch_csrf().await;
    let reply = member
        .send(Method::POST, "/calendar-subscriptions.json", &[], "")
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}
