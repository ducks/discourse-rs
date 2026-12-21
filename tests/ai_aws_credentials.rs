//! The AWS SDK's default credential chain (plugins::ai::aws_credentials)
//! against loopback stubs for STS, ECS and the instance metadata service,
//! with shared credentials and config files in a scratch directory: each
//! provider's credentials, their refresh before expiry, a failing
//! provider giving way to the next, and the chain coming up empty.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use discourse_rs::config::{Config, RailsEnv};
use discourse_rs::plugins::ai::aws::{AwsEnvironment, Credentials};
use discourse_rs::plugins::ai::aws_credentials::resolve;

use crate::common::config;

/// A request the stub saw.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    target: String,
    headers: HeaderMap,
    body: String,
}

/// A status, headers and body.
type Answer = (u16, Vec<(String, String)>, String);
/// The same, borrowed, as a test writes it.
type Canned<'a> = (u16, &'a [(&'a str, &'a str)], &'a str);

/// What the stub answers per `METHOD target` (in turn, the last one
/// again once they run out; a 404 for anything else), and what it saw.
#[derive(Default)]
struct Stub {
    routes: HashMap<String, Vec<Answer>>,
    seen: Vec<Seen>,
}

type Shared = Arc<Mutex<Stub>>;

async fn answer(
    State(stub): State<Shared>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let mut stub = stub.lock().unwrap();
    stub.seen.push(Seen {
        method: method.to_string(),
        target: uri.to_string(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    let key = format!("{method} {uri}");
    let found = stub.routes.get_mut(&key).map(|answers| {
        if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers[0].clone()
        }
    });
    let (status, headers, body) = found.unwrap_or((404, vec![], String::new()));
    let mut response =
        axum::response::Response::builder().status(StatusCode::from_u16(status).unwrap());
    for (k, v) in headers {
        response = response.header(k, v);
    }
    response.body(axum::body::Body::from(body)).unwrap()
}

/// A stub on loopback and its base URL.
async fn stub() -> (Shared, String) {
    let shared: Shared = Arc::default();
    let app = Router::new()
        .fallback(axum::routing::any(answer))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (shared, base)
}

fn route(stub: &Shared, key: &str, answers: Vec<Canned<'_>>) {
    stub.lock().unwrap().routes.insert(
        key.to_string(),
        answers
            .into_iter()
            .map(|(status, headers, body)| {
                (
                    status,
                    headers
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    body.to_string(),
                )
            })
            .collect(),
    );
}

fn seen(stub: &Shared) -> Vec<Seen> {
    stub.lock().unwrap().seen.clone()
}

/// A scratch directory of the test's own.
fn scratch() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rs-aws-credentials-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &std::path::Path, name: &str, text: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

/// A Config with only these AWS variables (no HOME, so no
/// `~/.aws` files), STS's regional endpoint on the stub.
fn aws_config(vars: &[(&str, &str)], base: &str) -> Config {
    let mut c = config(RailsEnv::Development, &[]);
    c.aws_environment = AwsEnvironment::from_vars(vars.iter().copied());
    c.auth_provider_hosts = vec![
        (
            "https://sts.us-east-1.amazonaws.com".into(),
            base.to_string(),
        ),
        ("http://169.254.170.2".into(), base.to_string()),
        ("http://169.254.169.254".into(), base.to_string()),
    ];
    c
}

fn keys(id: &str, secret: &str, token: Option<&str>) -> Credentials {
    Credentials {
        access_key_id: id.into(),
        secret_access_key: secret.into(),
        session_token: token.map(str::to_string),
    }
}

/// An RFC 3339 time `secs` from now.
fn in_secs(secs: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(secs))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn sts_answer(action: &str, id: &str, expiration: &str) -> String {
    format!(
        "<{action}Response xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><{action}Result><Credentials><AccessKeyId>{id}</AccessKeyId><SecretAccessKey>{id}-secret</SecretAccessKey><SessionToken>{id}-token</SessionToken><Expiration>{expiration}</Expiration></Credentials></{action}Result></{action}Response>"
    )
}

const XML: &[(&str, &str)] = &[("Content-Type", "text/xml")];
const JSON: &[(&str, &str)] = &[("Content-Type", "application/json")];

#[tokio::test]
async fn the_environment_comes_first() {
    let (stub, base) = stub().await;
    let dir = scratch();
    let file = write(
        &dir,
        "credentials",
        "[default]\naws_access_key_id = AKIDFILE\naws_secret_access_key = file-secret\n",
    );
    let c = aws_config(
        &[
            ("AWS_ACCESS_KEY_ID", "AKIDENV"),
            ("AWS_SECRET_ACCESS_KEY", "env-secret"),
            ("AWS_SHARED_CREDENTIALS_FILE", &file),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        &base,
    );
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "AKIDENV");
    assert!(seen(&stub).is_empty());
}

#[tokio::test]
async fn the_shared_credentials_file_gives_the_profiles_keys() {
    let (_stub, base) = stub().await;
    let dir = scratch();
    let creds = write(
        &dir,
        "credentials",
        "[default]\naws_access_key_id = AKIDDEFAULT\naws_secret_access_key = default-secret ; a comment\n\
         [work]\naws_access_key_id = AKIDWORK\naws_secret_access_key = work-secret\naws_session_token = work-token\n",
    );
    let conf = write(
        &dir,
        "config",
        "[profile cfg]\naws_access_key_id = AKIDCFG\naws_secret_access_key = cfg-secret\n",
    );
    let files = [
        ("AWS_SHARED_CREDENTIALS_FILE", creds.as_str()),
        ("AWS_CONFIG_FILE", conf.as_str()),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let c = aws_config(&files, &base);
    assert_eq!(
        resolve(&c, Some("us-east-1")).await.unwrap(),
        Some(keys("AKIDDEFAULT", "default-secret", None))
    );
    let mut work = files.to_vec();
    work.push(("AWS_PROFILE", "work"));
    let c = aws_config(&work, &base);
    assert_eq!(
        resolve(&c, Some("us-east-1")).await.unwrap(),
        Some(keys("AKIDWORK", "work-secret", Some("work-token")))
    );
    // AWS_DEFAULT_PROFILE when AWS_PROFILE is unset; the config file's
    // `[profile name]` sections too.
    let mut cfg = files.to_vec();
    cfg.push(("AWS_DEFAULT_PROFILE", "cfg"));
    let c = aws_config(&cfg, &base);
    assert_eq!(
        resolve(&c, Some("us-east-1")).await.unwrap(),
        Some(keys("AKIDCFG", "cfg-secret", None))
    );
    // A profile neither file has: no credentials (nothing else on).
    let mut missing = files.to_vec();
    missing.push(("AWS_PROFILE", "nope"));
    let c = aws_config(&missing, &base);
    assert_eq!(resolve(&c, Some("us-east-1")).await.unwrap(), None);
    // AWS_SDK_CONFIG_OPT_OUT: the config file is not read.
    let mut opt_out = cfg.clone();
    opt_out.push(("AWS_SDK_CONFIG_OPT_OUT", "1"));
    let c = aws_config(&opt_out, &base);
    assert_eq!(resolve(&c, Some("us-east-1")).await.unwrap(), None);
}

#[tokio::test]
async fn a_profiles_role_is_assumed_with_its_source_profiles_keys() {
    let (stub, base) = stub().await;
    let dir = scratch();
    let creds = write(
        &dir,
        "credentials",
        "[base]\naws_access_key_id = AKIDBASE\naws_secret_access_key = base-secret\n",
    );
    let conf = write(
        &dir,
        "config",
        "[profile middle]\nrole_arn = arn:aws:iam::1:role/middle\nsource_profile = base\n\
         [profile dev]\nrole_arn = arn:aws:iam::1:role/dev\nsource_profile = middle\nrole_session_name = dev-session\nexternal_id = ext\n\
         [profile orphan]\nrole_arn = arn:aws:iam::1:role/orphan\n\
         [profile loop]\nrole_arn = arn:aws:iam::1:role/loop\nsource_profile = loop2\n\
         [profile loop2]\nrole_arn = arn:aws:iam::1:role/loop2\nsource_profile = loop\n",
    );
    route(
        &stub,
        "POST /",
        vec![
            (
                200,
                XML,
                &sts_answer("AssumeRole", "ASIAMIDDLE", &in_secs(3600)),
            ),
            (
                200,
                XML,
                &sts_answer("AssumeRole", "ASIADEV", &in_secs(3600)),
            ),
        ],
    );
    let vars = |profile: &'static str| {
        vec![
            ("AWS_SHARED_CREDENTIALS_FILE", creds.clone()),
            ("AWS_CONFIG_FILE", conf.clone()),
            ("AWS_EC2_METADATA_DISABLED", "true".into()),
            ("AWS_PROFILE", profile.into()),
        ]
    };
    let with = |v: Vec<(&str, String)>| {
        let v: Vec<(&str, &str)> = v.iter().map(|(k, v)| (*k, v.as_str())).collect();
        aws_config(&v, &base)
    };
    let got = resolve(&with(vars("dev")), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got,
        keys("ASIADEV", "ASIADEV-secret", Some("ASIADEV-token"))
    );
    let s = seen(&stub);
    assert_eq!(s.len(), 2);
    // The chained role first, signed with the base profile's keys ...
    assert_eq!(
        s[0].body,
        "Action=AssumeRole&RoleArn=arn%3Aaws%3Aiam%3A%3A1%3Arole%2Fmiddle&RoleSessionName=default_session&Version=2011-06-15"
    );
    let auth = |i: usize| s[i].headers["authorization"].to_str().unwrap().to_string();
    assert!(auth(0).contains("Credential=AKIDBASE/"));
    assert!(auth(0).contains("/us-east-1/sts/aws4_request"));
    // ... then the profile's, with the middle role's credentials.
    assert_eq!(
        s[1].body,
        "Action=AssumeRole&ExternalId=ext&RoleArn=arn%3Aaws%3Aiam%3A%3A1%3Arole%2Fdev&RoleSessionName=dev-session&Version=2011-06-15"
    );
    assert!(auth(1).contains("Credential=ASIAMIDDLE/"));
    assert_eq!(s[1].headers["x-amz-security-token"], "ASIAMIDDLE-token");

    // Kept until near their expiry.
    resolve(&with(vars("dev")), Some("us-east-1"))
        .await
        .unwrap();
    assert_eq!(seen(&stub).len(), 2);

    let err = resolve(&with(vars("orphan")), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(
            "Aws::Errors::NoSourceProfileError: Profile orphan has a role_arn, but no source_profile."
        ),
        "{err}"
    );
    let err = resolve(&with(vars("loop")), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("SourceProfileCircularReferenceError"), "{err}");
}

#[tokio::test]
async fn web_identity_assumes_the_role_unsigned_and_refreshes_near_expiry() {
    let (stub, base) = stub().await;
    let dir = scratch();
    let token = write(&dir, "token", "the-jwt\n");
    // Two minutes left: inside the SDK's five minute window, so each use
    // refreshes.
    route(
        &stub,
        "POST /",
        vec![
            (
                200,
                XML,
                &sts_answer("AssumeRoleWithWebIdentity", "ASIAWEB1", &in_secs(120)),
            ),
            (
                200,
                XML,
                &sts_answer("AssumeRoleWithWebIdentity", "ASIAWEB2", &in_secs(3600)),
            ),
        ],
    );
    let c = aws_config(
        &[
            ("AWS_ROLE_ARN", "arn:aws:iam::1:role/web"),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", &token),
            ("AWS_ROLE_SESSION_NAME", "pod"),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        &base,
    );
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "ASIAWEB1");
    let s = seen(&stub);
    assert_eq!(
        s[0].body,
        "Action=AssumeRoleWithWebIdentity&RoleArn=arn%3Aaws%3Aiam%3A%3A1%3Arole%2Fweb&RoleSessionName=pod&Version=2011-06-15&WebIdentityToken=the-jwt%0A"
    );
    assert!(!s[0].headers.contains_key("authorization"));
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "ASIAWEB2");
    resolve(&c, Some("us-east-1")).await.unwrap();
    assert_eq!(seen(&stub).len(), 2);

    // The token file gone: raised, as the SDK raises it.
    let c = aws_config(
        &[
            ("AWS_ROLE_ARN", "arn:aws:iam::1:role/web"),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", "/nonexistent/token"),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        &base,
    );
    let err = resolve(&c, Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("Aws::Errors::MissingWebIdentityTokenFile"),
        "{err}"
    );
}

#[tokio::test]
async fn an_sts_error_is_raised_after_the_sdks_retries() {
    let (stub, base) = stub().await;
    let dir = scratch();
    let token = write(&dir, "token", "jwt");
    route(
        &stub,
        "POST /",
        vec![
            (
                503,
                XML,
                "<ErrorResponse><Error><Code>ServiceUnavailable</Code><Message>busy</Message></Error></ErrorResponse>",
            ),
            (
                400,
                XML,
                "<ErrorResponse><Error><Code>InvalidIdentityToken</Code><Message>bad token</Message></Error></ErrorResponse>",
            ),
        ],
    );
    let c = aws_config(
        &[
            ("AWS_ROLE_ARN", "arn:aws:iam::1:role/web"),
            ("AWS_WEB_IDENTITY_TOKEN_FILE", &token),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        &base,
    );
    let err = resolve(&c, Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("Aws::STS::Errors::InvalidIdentityToken: bad token"),
        "{err}"
    );
    // The 503 retried, the 400 not.
    assert_eq!(seen(&stub).len(), 2);
}

#[tokio::test]
async fn ecs_container_credentials_with_an_authorization_token() {
    let (stub, base) = stub().await;
    let dir = scratch();
    let token_file = write(&dir, "ecs-token", "Bearer abc\n");
    // No Expiration: the SDK fetches them again on every use.
    route(
        &stub,
        "GET /v2/credentials/xyz",
        vec![(
            200,
            JSON,
            r#"{"AccessKeyId":"ASIAECS","SecretAccessKey":"ecs-secret","Token":"ecs-token"}"#,
        )],
    );
    let full = format!("{base}/v2/credentials/xyz");
    let c = aws_config(
        &[
            ("AWS_CONTAINER_CREDENTIALS_FULL_URI", &full),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", &token_file),
        ],
        &base,
    );
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got, keys("ASIAECS", "ecs-secret", Some("ecs-token")));
    let s = seen(&stub);
    assert_eq!(s[0].headers["authorization"], "Bearer abc");
    resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(seen(&stub).len(), 2);

    // The relative URI, on ECS's fixed address; AWS_CONTAINER_AUTHORIZATION_TOKEN.
    let c = aws_config(
        &[
            (
                "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
                "/v2/credentials/xyz",
            ),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN", "plain"),
        ],
        &base,
    );
    assert_eq!(
        resolve(&c, Some("us-west-2"))
            .await
            .unwrap()
            .unwrap()
            .access_key_id,
        "ASIAECS"
    );
    assert_eq!(
        seen(&stub).last().unwrap().headers["authorization"],
        "plain"
    );

    // A token with a CRLF is raised.
    let bad = write(&dir, "bad-token", "a\r\nb");
    let c = aws_config(
        &[
            ("AWS_CONTAINER_CREDENTIALS_FULL_URI", &full),
            ("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", &bad),
        ],
        &base,
    );
    let err = resolve(&c, Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("InvalidTokenError"), "{err}");

    // Plain HTTP only to loopback, ECS or EKS addresses.
    let c = aws_config(
        &[(
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "http://10.1.2.3/creds",
        )],
        &base,
    );
    let err = resolve(&c, Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("AWS_CONTAINER_CREDENTIALS_FULL_URI must use a local loopback"),
        "{err}"
    );
}

#[tokio::test]
async fn a_failing_ecs_endpoint_leaves_no_credentials_and_skips_the_metadata_service() {
    let (stub, base) = stub().await;
    route(&stub, "GET /creds", vec![(500, JSON, "oops")]);
    let full = format!("{base}/creds");
    let c = aws_config(
        &[
            ("AWS_CONTAINER_CREDENTIALS_FULL_URI", &full),
            // On, and on the stub: the SDK asks ECS or the instance, not both.
            ("AWS_EC2_METADATA_DISABLED", "false"),
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base),
        ],
        &base,
    );
    assert_eq!(resolve(&c, Some("us-east-1")).await.unwrap(), None);
    let s = seen(&stub);
    // The chain's ECS provider does not retry.
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].target, "/creds");
}

fn imds_routes(stub: &Shared, credentials: Vec<Canned<'_>>) {
    route(
        stub,
        "PUT /latest/api/token",
        vec![(
            200,
            &[("x-aws-ec2-metadata-token-ttl-seconds", "21600")],
            "imds-token",
        )],
    );
    route(
        stub,
        "GET /latest/meta-data/iam/security-credentials/",
        vec![(200, &[], "web-role\n")],
    );
    route(
        stub,
        "GET /latest/meta-data/iam/security-credentials/web-role",
        credentials,
    );
}

#[tokio::test]
async fn the_instance_metadata_service_with_a_session_token() {
    let (stub, base) = stub().await;
    let near = format!(
        r#"{{"Code":"Success","AccessKeyId":"ASIAIMDS1","SecretAccessKey":"s1","Token":"t1","Expiration":"{}"}}"#,
        in_secs(120)
    );
    let far = format!(
        r#"{{"Code":"Success","AccessKeyId":"ASIAIMDS2","SecretAccessKey":"s2","Token":"t2","Expiration":"{}"}}"#,
        in_secs(3600)
    );
    imds_routes(&stub, vec![(200, JSON, &near), (200, JSON, &far)]);
    let c = aws_config(
        &[
            ("AWS_EC2_METADATA_DISABLED", "false"),
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base),
        ],
        &base,
    );
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got, keys("ASIAIMDS1", "s1", Some("t1")));
    let s = seen(&stub);
    let lines: Vec<String> = s
        .iter()
        .map(|r| format!("{} {}", r.method, r.target))
        .collect();
    assert_eq!(
        lines,
        [
            "PUT /latest/api/token",
            "GET /latest/meta-data/iam/security-credentials/",
            "GET /latest/meta-data/iam/security-credentials/web-role",
        ]
    );
    assert_eq!(
        s[0].headers["x-aws-ec2-metadata-token-ttl-seconds"],
        "21600"
    );
    assert_eq!(s[0].headers["user-agent"], "aws-sdk-ruby3/3.269.0");
    assert_eq!(s[1].headers["x-aws-ec2-metadata-token"], "imds-token");
    assert_eq!(s[2].headers["x-aws-ec2-metadata-token"], "imds-token");

    // Two minutes from expiry: refreshed, the session token kept.
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "ASIAIMDS2");
    assert_eq!(seen(&stub).len(), 5);
    // Then kept.
    resolve(&c, Some("us-east-1")).await.unwrap();
    assert_eq!(seen(&stub).len(), 5);
}

#[tokio::test]
async fn the_metadata_services_last_credentials_outlive_an_outage() {
    let (stub, base) = stub().await;
    let near = format!(
        r#"{{"AccessKeyId":"ASIAIMDS1","SecretAccessKey":"s1","Token":"t1","Expiration":"{}"}}"#,
        in_secs(60)
    );
    imds_routes(&stub, vec![(200, JSON, &near), (500, JSON, "down")]);
    let c = aws_config(
        &[
            ("AWS_EC2_METADATA_DISABLED", "false"),
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base),
        ],
        &base,
    );
    resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(seen(&stub).len(), 3);
    // The refresh fails: the old credentials are kept, and the service is
    // left alone for five to six minutes.
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "ASIAIMDS1");
    assert_eq!(seen(&stub).len(), 5);
    resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(seen(&stub).len(), 5);
}

#[tokio::test]
async fn imdsv1_when_the_token_is_refused_unless_v1_is_disabled() {
    let (stub, base) = stub().await;
    imds_routes(
        &stub,
        vec![(
            200,
            JSON,
            r#"{"AccessKeyId":"ASIAV1","SecretAccessKey":"s","Token":"t","Expiration":"2099-01-01T00:00:00Z"}"#,
        )],
    );
    route(&stub, "PUT /latest/api/token", vec![(403, &[], "")]);
    let c = aws_config(
        &[
            ("AWS_EC2_METADATA_DISABLED", "false"),
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base),
        ],
        &base,
    );
    assert_eq!(
        resolve(&c, Some("us-east-1"))
            .await
            .unwrap()
            .unwrap()
            .access_key_id,
        "ASIAV1"
    );
    let s = seen(&stub);
    assert_eq!(s.len(), 3);
    assert!(!s[1].headers.contains_key("x-aws-ec2-metadata-token"));

    let c = aws_config(
        &[
            ("AWS_EC2_METADATA_DISABLED", "false"),
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base),
            ("AWS_EC2_METADATA_V1_DISABLED", "true"),
        ],
        &base,
    );
    assert_eq!(resolve(&c, Some("us-west-2")).await.unwrap(), None);
    assert_eq!(seen(&stub).len(), 4);
}

#[tokio::test]
async fn the_default_metadata_address_and_a_profile_falling_through_to_it() {
    let (stub, base) = stub().await;
    imds_routes(
        &stub,
        vec![(
            200,
            JSON,
            r#"{"AccessKeyId":"ASIADEFAULT","SecretAccessKey":"s","Token":"t","Expiration":"2099-01-01T00:00:00Z"}"#,
        )],
    );
    let dir = scratch();
    // A profile with no credentials of its own: the shared file has
    // nothing, so the chain goes on.
    let creds = write(&dir, "credentials", "[default]\nregion = us-east-1\n");
    let c = aws_config(
        &[
            ("AWS_SHARED_CREDENTIALS_FILE", &creds),
            ("AWS_EC2_METADATA_DISABLED", "false"),
        ],
        &base,
    );
    assert_eq!(
        resolve(&c, Some("us-east-1"))
            .await
            .unwrap()
            .unwrap()
            .access_key_id,
        "ASIADEFAULT"
    );
    assert_eq!(seen(&stub)[0].target, "/latest/api/token");
}

#[tokio::test]
async fn nothing_anywhere_is_no_credentials() {
    let (stub, base) = stub().await;
    let c = aws_config(
        &[
            ("AWS_EC2_METADATA_DISABLED", "false"),
            ("AWS_EC2_METADATA_SERVICE_ENDPOINT", &base),
        ],
        &base,
    );
    // The stub has no role: 404s.
    assert_eq!(resolve(&c, Some("us-east-1")).await.unwrap(), None);
    assert_eq!(seen(&stub).len(), 2);
}

#[tokio::test]
async fn a_credential_process_and_its_failures() {
    let (_stub, base) = stub().await;
    let dir = scratch();
    let out = write(
        &dir,
        "process.json",
        r#"{"Version":1,"AccessKeyId":"AKIDPROC","SecretAccessKey":"proc-secret","SessionToken":"proc-token"}"#,
    );
    let bad = write(&dir, "bad.json", r#"{"Version":2}"#);
    let conf = write(
        &dir,
        "config",
        &format!(
            "[default]\ncredential_process = cat {out}\n[profile bad]\ncredential_process = cat {bad}\n[profile fails]\ncredential_process = false\n"
        ),
    );
    let c = |profile: &str| {
        aws_config(
            &[
                ("AWS_CONFIG_FILE", &conf),
                ("AWS_PROFILE", profile),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ],
            &base,
        )
    };
    assert_eq!(
        resolve(&c("default"), Some("us-east-1")).await.unwrap(),
        Some(keys("AKIDPROC", "proc-secret", Some("proc-token")))
    );
    let err = resolve(&c("bad"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("InvalidProcessCredentialsPayload: Invalid version 2 for credentials payload"),
        "{err}"
    );
    let err = resolve(&c("fails"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("non zero exit status"), "{err}");
}

#[tokio::test]
async fn sso_and_login_profiles_are_refused() {
    let (_stub, base) = stub().await;
    let dir = scratch();
    let conf = write(
        &dir,
        "config",
        "[default]\nsso_account_id = 1\nsso_role_name = r\nsso_region = us-east-1\nsso_start_url = https://x\n\
         [profile login]\nlogin_session = arn:aws:iam::1:user/u\n",
    );
    for profile in ["default", "login"] {
        let c = aws_config(
            &[
                ("AWS_CONFIG_FILE", &conf),
                ("AWS_PROFILE", profile),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ],
            &base,
        );
        let err = resolve(&c, Some("us-east-1")).await.unwrap_err();
        assert!(err.is_unsupported(), "{profile}: {err}");
    }
}
