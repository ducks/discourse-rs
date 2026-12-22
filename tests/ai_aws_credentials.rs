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
use discourse_rs::plugins::ai::aws::{AwsEnvironment, Credentials, assume_role};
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
/// `~/.aws` files), STS's regional endpoint, SSO, SSO OIDC and Sign-In in
/// us-east-1, ECS and the metadata service on the stub; STS's global
/// endpoint under /global, its eu-west-1 and af-south-1 ones under /euw1
/// and /afs1, Sign-In in us-west-2 under /west.
fn aws_config(vars: &[(&str, &str)], base: &str) -> Config {
    let mut c = config(RailsEnv::Development, &[]);
    c.aws_environment = AwsEnvironment::from_vars(vars.iter().copied());
    let on = |path: &str| format!("{base}{path}");
    c.auth_provider_hosts = vec![
        ("https://sts.us-east-1.amazonaws.com".into(), on("")),
        ("https://sts.amazonaws.com".into(), on("/global")),
        ("https://sts.eu-west-1.amazonaws.com".into(), on("/euw1")),
        ("https://sts.af-south-1.amazonaws.com".into(), on("/afs1")),
        ("https://portal.sso.us-east-1.amazonaws.com".into(), on("")),
        ("https://oidc.us-east-1.amazonaws.com".into(), on("")),
        ("https://us-east-1.signin.aws.amazon.com".into(), on("")),
        (
            "https://us-west-2.signin.aws.amazon.com".into(),
            on("/west"),
        ),
        ("http://169.254.170.2".into(), on("")),
        ("http://169.254.169.254".into(), on("")),
    ];
    c
}

/// Waits (up to five seconds) for the stub to have seen `n` requests.
async fn until_seen(stub: &Shared, n: usize) {
    for _ in 0..100 {
        if seen(stub).len() >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the stub saw {} requests, not {n}", seen(stub).len());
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

fn hex_digest<D: sha2::Digest>(s: &str) -> String {
    D::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `~/.aws/sso/cache/<sha1 of key>.json` under `home`.
fn sso_cache(home: &std::path::Path, key: &str, json: &str) -> PathBuf {
    let dir = home.join(".aws").join("sso").join("cache");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{}.json", hex_digest::<sha1::Sha1>(key)));
    std::fs::write(&path, json).unwrap();
    path
}

fn role_credentials(id: &str, secs: i64) -> String {
    let ms = (chrono::Utc::now().timestamp() + secs) * 1000;
    format!(
        r#"{{"roleCredentials":{{"accessKeyId":"{id}","secretAccessKey":"{id}-secret","sessionToken":"{id}-token","expiration":{ms}}}}}"#
    )
}

const SSO_DEV: &str = "GET /federation/credentials?role_name=Dev&account_id=123456789012";

/// A Config for `profile` of the config file `conf`, HOME at `home`.
fn profile_config(home: &std::path::Path, conf: &str, profile: &str, base: &str) -> Config {
    aws_config(
        &[
            ("HOME", &home.display().to_string()),
            ("AWS_CONFIG_FILE", conf),
            ("AWS_PROFILE", profile),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        base,
    )
}

#[tokio::test]
async fn a_legacy_sso_profile_uses_the_cached_token() {
    let (stub, base) = stub().await;
    let home = scratch();
    let sso = |start: &str, role: &str| {
        format!(
            "sso_start_url = {start}\nsso_region = us-east-1\nsso_account_id = 123456789012\nsso_role_name = {role}\n"
        )
    };
    let conf = write(
        &home,
        "config",
        &format!(
            "[default]\n{}[profile denied]\n{}[profile expired]\n{}[profile missing]\n{}\
             [profile partial]\nsso_account_id = 123456789012\nsso_role_name = Dev\n",
            sso("https://example.awsapps.com/start", "Dev"),
            sso("https://example.awsapps.com/start", "Denied"),
            sso("https://expired.awsapps.com/start", "Dev"),
            sso("https://missing.awsapps.com/start", "Dev"),
        ),
    );
    sso_cache(
        &home,
        "https://example.awsapps.com/start",
        &format!(
            r#"{{"startUrl":"https://example.awsapps.com/start","region":"us-east-1","accessToken":"legacy-token","expiresAt":"{}"}}"#,
            in_secs(3600)
        ),
    );
    sso_cache(
        &home,
        "https://expired.awsapps.com/start",
        &format!(r#"{{"accessToken":"old","expiresAt":"{}"}}"#, in_secs(-60)),
    );
    route(
        &stub,
        SSO_DEV,
        vec![(200, JSON, &role_credentials("ASIASSO", 3600))],
    );
    route(
        &stub,
        "GET /federation/credentials?role_name=Denied&account_id=123456789012",
        vec![(
            401,
            &[
                ("Content-Type", "application/json"),
                ("x-amzn-ErrorType", "UnauthorizedException"),
            ],
            r#"{"message":"Session token not found or invalid"}"#,
        )],
    );
    let c = |profile: &str| profile_config(&home, &conf, profile, &base);

    let got = resolve(&c("default"), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got,
        keys("ASIASSO", "ASIASSO-secret", Some("ASIASSO-token"))
    );
    let s = seen(&stub);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].headers["x-amz-sso_bearer_token"], "legacy-token");
    assert!(!s[0].headers.contains_key("authorization"));
    // Kept until near its expiry.
    resolve(&c("default"), Some("us-east-1")).await.unwrap();
    assert_eq!(seen(&stub).len(), 1);

    let err = |profile: &'static str| {
        let c = c(profile);
        async move {
            resolve(&c, Some("us-east-1"))
                .await
                .unwrap_err()
                .to_string()
        }
    };
    for profile in ["expired", "missing"] {
        let e = err(profile).await;
        assert!(
            e.contains("Aws::Errors::InvalidSSOCredentials: The SSO session associated with this profile has expired or is otherwise invalid. To refresh this SSO session run aws sso login with the corresponding profile."),
            "{profile}: {e}"
        );
    }
    let e = err("denied").await;
    assert!(
        e.contains("Aws::SSO::Errors::UnauthorizedException: Session token not found or invalid"),
        "{e}"
    );
    let e = err("partial").await;
    assert!(
        e.contains("ArgumentError: Missing required keys: [:sso_start_url, :sso_region]"),
        "{e}"
    );
}

#[tokio::test]
async fn an_sso_session_refreshes_its_token_through_sso_oidc() {
    let (stub, base) = stub().await;
    let home = scratch();
    let mut text = String::new();
    for name in ["fresh", "stale", "dead", "lapsed", "uncached"] {
        text.push_str(&format!(
            "[profile {name}]\nsso_session = {name}\nsso_account_id = 123456789012\nsso_role_name = Dev\n\
             [sso-session {name}]\nsso_region = us-east-1\nsso_start_url = https://example.awsapps.com/start\n"
        ));
    }
    text.push_str(
        "[profile nosession]\nsso_session = nope\nsso_account_id = 1\nsso_role_name = Dev\n\
         [profile noregion]\nsso_session = noregion\nsso_account_id = 1\nsso_role_name = Dev\n\
         [sso-session noregion]\nsso_start_url = https://example.awsapps.com/start\n\
         [profile conflict]\nsso_session = fresh\nsso_region = eu-west-1\nsso_account_id = 1\nsso_role_name = Dev\n",
    );
    let conf = write(&home, "config", &text);
    let token = |access: &str, secs: i64| {
        format!(
            r#"{{"startUrl":"https://example.awsapps.com/start","region":"us-east-1","accessToken":"{access}","expiresAt":"{}","clientId":"cid","clientSecret":"csecret","registrationExpiresAt":"{}","refreshToken":"rt"}}"#,
            in_secs(secs),
            in_secs(86_400)
        )
    };
    sso_cache(&home, "fresh", &token("fresh-token", 3600));
    let stale = sso_cache(&home, "stale", &token("stale-token", 60));
    sso_cache(&home, "dead", &token("dead-token", -60));
    sso_cache(&home, "lapsed", &token("lapsed-token", 120));
    route(
        &stub,
        SSO_DEV,
        vec![(200, JSON, &role_credentials("ASIASSO", 3600))],
    );
    route(
        &stub,
        "POST /token",
        vec![
            (
                200,
                JSON,
                r#"{"accessToken":"new-token","expiresIn":3600,"refreshToken":"rt2","tokenType":"Bearer"}"#,
            ),
            (
                400,
                &[("Content-Type", "application/json")],
                r#"{"error":"invalid_grant","error_description":"refresh token expired"}"#,
            ),
        ],
    );
    let c = |profile: &str| profile_config(&home, &conf, profile, &base);
    let bearer = |s: &Seen| {
        s.headers["x-amz-sso_bearer_token"]
            .to_str()
            .unwrap()
            .to_string()
    };

    // A token outside the five minute window: used as it is.
    resolve(&c("fresh"), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    let s = seen(&stub);
    assert_eq!(s.len(), 1);
    assert_eq!(bearer(&s[0]), "fresh-token");

    // Inside it: refreshed through SSO OIDC and written back.
    let got = resolve(&c("stale"), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.access_key_id, "ASIASSO");
    let s = seen(&stub);
    assert_eq!(s.len(), 3);
    assert_eq!(s[1].target, "/token");
    assert_eq!(
        s[1].body,
        r#"{"clientId":"cid","clientSecret":"csecret","grantType":"refresh_token","refreshToken":"rt"}"#
    );
    assert!(!s[1].headers.contains_key("authorization"));
    assert_eq!(bearer(&s[2]), "new-token");
    let cached = std::fs::read_to_string(&stale).unwrap();
    assert!(cached.starts_with(r#"{"startUrl":"#), "{cached}");
    let cached: serde_json::Value = serde_json::from_str(&cached).unwrap();
    assert_eq!(cached["accessToken"], "new-token");
    assert_eq!(cached["refreshToken"], "rt2");
    let expires_at = chrono::DateTime::parse_from_rfc3339(cached["expiresAt"].as_str().unwrap())
        .unwrap()
        .timestamp();
    assert!((expires_at - (chrono::Utc::now().timestamp() + 3600)).abs() < 30);
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&stale).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Expired, and the refresh refused: raised.
    let e = resolve(&c("dead"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("Aws::Errors::InvalidSSOToken: Token is invalid and failed to refresh."),
        "{e}"
    );
    // Not yet expired: the refusal rescued, the token used.
    resolve(&c("lapsed"), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    let s = seen(&stub);
    assert_eq!(bearer(s.last().unwrap()), "lapsed-token");

    let e = resolve(&c("uncached"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains(
            "Aws::Errors::InvalidSSOToken: The SSO session associated with this profile has expired"
        ),
        "{e}"
    );
    let e = resolve(&c("nosession"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("ArgumentError: sso-session nope must be defined in the config file. Referenced by profile nosession"),
        "{e}"
    );
    let e = resolve(&c("noregion"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("ArgumentError: sso-session noregion missing required parameter: sso_region"),
        "{e}"
    );
    let e = resolve(&c("conflict"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("ArgumentError: sso-session fresh's sso_region (us-east-1) does not match the profile conflict's sso_region (eu-west-1'"),
        "{e}"
    );
}

/// A P-256 key as `aws login` caches it (SEC1 PEM).
fn dpop_key() -> (String, p256::SecretKey) {
    let key = p256::SecretKey::from_slice(&[7u8; 32]).unwrap();
    let pem = key.to_sec1_pem(p256::pkcs8::LineEnding::LF).unwrap();
    (pem.to_string(), key)
}

fn login_cache(dir: &std::path::Path, session: &str, json: &serde_json::Value) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{}.json", hex_digest::<sha2::Sha256>(session)));
    std::fs::write(&path, json.to_string()).unwrap();
    path
}

#[tokio::test]
async fn an_aws_login_session_and_its_refresh() {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let (stub, base) = stub().await;
    let home = scratch();
    let cache = home.join("login-cache");
    let session = |n: &str| format!("arn:aws:iam::123456789012:user/{n}");
    let mut text = String::new();
    for n in ["fresh", "stale", "dead", "broken", "none"] {
        text.push_str(&format!("[profile {n}]\nlogin_session = {}\n", session(n)));
    }
    let conf = write(&home, "config", &text);
    let (pem, key) = dpop_key();
    let token = |secs: i64| {
        serde_json::json!({
            "accessToken": {
                "accessKeyId": "ASIALOGIN",
                "secretAccessKey": "login-secret",
                "sessionToken": "login-token",
                "accountId": "123456789012",
                "expiresAt": in_secs(secs),
            },
            "tokenType": "aws_sigv4",
            "clientId": "arn:aws:signin:::devtools/same-device",
            "refreshToken": "rt",
            "idToken": "id",
            "dpopKey": pem,
        })
    };
    login_cache(&cache, &session("fresh"), &token(3600));
    let mut stale_token = token(60);
    stale_token["signInRegion"] = "us-west-2".into();
    let stale = login_cache(&cache, &session("stale"), &stale_token);
    login_cache(&cache, &session("dead"), &token(-60));
    let mut broken = token(3600);
    broken.as_object_mut().unwrap().remove("dpopKey");
    login_cache(&cache, &session("broken"), &broken);
    route(
        &stub,
        "POST /west/v1/token",
        vec![(
            200,
            JSON,
            r#"{"accessToken":{"accessKeyId":"ASIANEW","secretAccessKey":"new-secret","sessionToken":"new-token"},"tokenType":"aws_sigv4","expiresIn":900,"refreshToken":"rt2"}"#,
        )],
    );
    route(
        &stub,
        "POST /v1/token",
        vec![(
            403,
            &[
                ("Content-Type", "application/json"),
                ("x-amzn-ErrorType", "AccessDeniedException"),
            ],
            r#"{"error":"TOKEN_EXPIRED","message":"expired"}"#,
        )],
    );
    let c = |profile: &str| {
        aws_config(
            &[
                ("HOME", &home.display().to_string()),
                ("AWS_LOGIN_CACHE_DIRECTORY", &cache.display().to_string()),
                ("AWS_CONFIG_FILE", &conf),
                ("AWS_PROFILE", profile),
                ("AWS_EC2_METADATA_DISABLED", "true"),
            ],
            &base,
        )
    };

    // The cached credentials, outside the five minute window: no request.
    let got = resolve(&c("fresh"), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, keys("ASIALOGIN", "login-secret", Some("login-token")));
    assert!(seen(&stub).is_empty());

    // Inside it: redeemed in the token's sign-in region with a DPoP proof.
    let got = resolve(&c("stale"), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, keys("ASIANEW", "new-secret", Some("new-token")));
    let s = seen(&stub);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].target, "/west/v1/token");
    assert_eq!(
        s[0].body,
        r#"{"clientId":"arn:aws:signin:::devtools/same-device","grantType":"refresh_token","refreshToken":"rt"}"#
    );
    let proof = s[0].headers["dpop"].to_str().unwrap().to_string();
    let parts: Vec<&str> = proof.split('.').collect();
    assert_eq!(parts.len(), 3);
    let header: serde_json::Value = serde_json::from_slice(&b64.decode(parts[0]).unwrap()).unwrap();
    let payload: serde_json::Value =
        serde_json::from_slice(&b64.decode(parts[1]).unwrap()).unwrap();
    assert_eq!(header["alg"], "ES256");
    assert_eq!(header["typ"], "dpop+jwt");
    let public = key.public_key().to_sec1_bytes();
    assert_eq!(header["jwk"]["x"], b64.encode(&public[1..33]));
    assert_eq!(header["jwk"]["y"], b64.encode(&public[33..65]));
    assert_eq!(payload["htm"], "POST");
    assert_eq!(
        payload["htu"],
        "https://us-west-2.signin.aws.amazon.com/v1/token"
    );
    assert_eq!(payload["jti"].as_str().unwrap().len(), 36);
    {
        use p256::ecdsa::signature::Verifier;
        let signature = p256::ecdsa::Signature::from_slice(&b64.decode(parts[2]).unwrap()).unwrap();
        p256::ecdsa::VerifyingKey::from(key.public_key())
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .unwrap();
    }
    let cached: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&stale).unwrap()).unwrap();
    assert_eq!(cached["accessToken"]["accessKeyId"], "ASIANEW");
    assert_eq!(cached["accessToken"]["accountId"], "123456789012");
    assert_eq!(cached["refreshToken"], "rt2");

    // Expired and refused: raised.
    let e = resolve(&c("dead"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("Aws::Errors::InvalidLoginToken: Login token is invalid and failed to refresh. Please reauthenticate."),
        "{e}"
    );
    assert_eq!(seen(&stub).last().unwrap().target, "/v1/token");
    let e = resolve(&c("broken"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains(r#"ArgumentError: Cached login token is missing required field(s): ["dpopKey"]. Please reauthenticate."#),
        "{e}"
    );
    let e = resolve(&c("none"), Some("us-east-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("Aws::Errors::InvalidLoginToken: Failed to load a Login token for login session arn:aws:iam::123456789012:user/none. Please reauthenticate."),
        "{e}"
    );
}

#[tokio::test]
async fn an_assumed_role_refreshes_in_the_background_ten_minutes_before_expiry() {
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
        "[default]\nrole_arn = arn:aws:iam::1:role/bg\nsource_profile = base\n",
    );
    // Seven minutes left: outside the five minute window, inside the ten.
    route(
        &stub,
        "POST /",
        vec![
            (
                200,
                XML,
                &sts_answer("AssumeRole", "ASIABG1", &in_secs(420)),
            ),
            (
                200,
                XML,
                &sts_answer("AssumeRole", "ASIABG2", &in_secs(3600)),
            ),
        ],
    );
    let c = aws_config(
        &[
            ("AWS_SHARED_CREDENTIALS_FILE", &creds),
            ("AWS_CONFIG_FILE", &conf),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        &base,
    );
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "ASIABG1");
    // The refresh runs on its own; the caller is not held up by it.
    until_seen(&stub, 2).await;
    let mut got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    for _ in 0..100 {
        if got.access_key_id == "ASIABG2" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    }
    assert_eq!(got.access_key_id, "ASIABG2");
    resolve(&c, Some("us-east-1")).await.unwrap();
    assert_eq!(seen(&stub).len(), 2);
}

#[tokio::test]
async fn a_bedrock_role_refreshes_in_the_background_ten_minutes_before_expiry() {
    let (stub, base) = stub().await;
    route(
        &stub,
        "POST /",
        vec![
            (
                200,
                XML,
                &sts_answer("AssumeRole", "ASIAROLE1", &in_secs(420)),
            ),
            (
                200,
                XML,
                &sts_answer("AssumeRole", "ASIAROLE2", &in_secs(3600)),
            ),
        ],
    );
    let c = aws_config(
        &[
            ("AWS_ACCESS_KEY_ID", "AKIDBGROLE"),
            ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ],
        &base,
    );
    let assume = || assume_role(&c, "arn:aws:iam::1:role/bedrock-bg", "s", "us-east-1");
    assert_eq!(assume().await.unwrap().access_key_id, "ASIAROLE1");
    // Seven minutes left: handed out, a refresh started.
    assert_eq!(assume().await.unwrap().access_key_id, "ASIAROLE1");
    until_seen(&stub, 2).await;
    let mut got = assume().await.unwrap();
    for _ in 0..100 {
        if got.access_key_id == "ASIAROLE2" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        got = assume().await.unwrap();
    }
    assert_eq!(got.access_key_id, "ASIAROLE2");
    assume().await.unwrap();
    assert_eq!(seen(&stub).len(), 2);
}

#[tokio::test]
async fn sts_regional_endpoints_legacy_sends_legacy_regions_to_the_global_endpoint() {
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
        "[default]\nrole_arn = arn:aws:iam::1:role/r\nsource_profile = base\n\
         [profile base]\nsts_regional_endpoints = legacy\n",
    );
    for prefix in ["/global", "/euw1", "/afs1"] {
        route(
            &stub,
            &format!("POST {prefix}/"),
            vec![(
                200,
                XML,
                &sts_answer("AssumeRole", "ASIAEP", &in_secs(3600)),
            )],
        );
    }
    let with = |extra: &[(&str, &str)]| {
        let mut v = vec![
            ("AWS_SHARED_CREDENTIALS_FILE", creds.as_str()),
            ("AWS_CONFIG_FILE", conf.as_str()),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ];
        v.extend_from_slice(extra);
        aws_config(&v, &base)
    };
    let scope = |s: &Seen| {
        let auth = s.headers["authorization"].to_str().unwrap();
        auth.split('/').nth(2).unwrap().to_string()
    };

    // The environment's legacy: eu-west-1 had STS before regional
    // endpoints, so the global one, signed for us-east-1.
    let c = with(&[("AWS_STS_REGIONAL_ENDPOINTS", "legacy")]);
    resolve(&c, Some("eu-west-1")).await.unwrap().unwrap();
    let s = seen(&stub);
    assert_eq!(s[0].target, "/global/");
    assert_eq!(scope(&s[0]), "us-east-1");
    // af-south-1 did not: its own, even in legacy mode.
    resolve(&c, Some("af-south-1")).await.unwrap().unwrap();
    let s = seen(&stub);
    assert_eq!(s[1].target, "/afs1/");
    assert_eq!(scope(&s[1]), "af-south-1");

    // An empty variable is unset: the STS client's profile (the source
    // profile) says legacy.
    let c = with(&[("AWS_STS_REGIONAL_ENDPOINTS", "")]);
    resolve(&c, Some("eu-west-1")).await.unwrap().unwrap();
    assert_eq!(seen(&stub)[2].target, "/global/");

    // regional (the default): the region's.
    let c = with(&[("AWS_STS_REGIONAL_ENDPOINTS", "regional")]);
    resolve(&c, Some("eu-west-1")).await.unwrap().unwrap();
    let s = seen(&stub);
    assert_eq!(s[3].target, "/euw1/");
    assert_eq!(scope(&s[3]), "eu-west-1");
}

/// The requests the stub saw under `target`.
fn seen_at(stub: &Shared, target: &str) -> Vec<Seen> {
    seen(stub)
        .into_iter()
        .filter(|s| s.target == target)
        .collect()
}

fn credential_of(s: &Seen) -> String {
    let auth = s.headers["authorization"].to_str().unwrap();
    let start = auth.find("Credential=").unwrap() + "Credential=".len();
    auth[start..].split('/').next().unwrap().to_string()
}

#[tokio::test]
async fn an_assumed_roles_source_refreshes_in_the_background_when_the_role_refreshes() {
    let (stub, base) = stub().await;
    let dir = scratch();
    let token = write(&dir, "token", "the-jwt");
    // The role's STS client is the source profile's, legacy, so its calls
    // go to the global endpoint and the source's (web identity, the
    // default profile's client) to the regional one.
    let conf = write(
        &dir,
        "config",
        &format!(
            "[default]\nrole_arn = arn:aws:iam::1:role/outer\nsource_profile = src\n\
             [profile src]\nrole_arn = arn:aws:iam::1:role/src\nweb_identity_token_file = {token}\n\
             sts_regional_endpoints = legacy\n"
        ),
    );
    // The source: eight minutes left, inside its ten minute window but
    // outside the five; then an hour.
    route(
        &stub,
        "POST /",
        vec![
            (
                200,
                XML,
                &sts_answer("AssumeRoleWithWebIdentity", "ASIASRC1", &in_secs(480)),
            ),
            (
                200,
                XML,
                &sts_answer("AssumeRoleWithWebIdentity", "ASIASRC2", &in_secs(3600)),
            ),
        ],
    );
    // The role: two minutes left, so each use refreshes it.
    route(
        &stub,
        "POST /global/",
        vec![(
            200,
            XML,
            &sts_answer("AssumeRole", "ASIAOUTER", &in_secs(120)),
        )],
    );
    let c = aws_config(
        &[
            ("AWS_CONFIG_FILE", &conf),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        &base,
    );
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "ASIAOUTER");
    // The role was assumed with the source's credentials as they were,
    // while the source refreshed on its own task.
    let outer = seen_at(&stub, "/global/");
    assert_eq!(outer.len(), 1);
    assert_eq!(credential_of(&outer[0]), "ASIASRC1");
    for _ in 0..100 {
        if seen_at(&stub, "/").len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(seen_at(&stub, "/").len(), 2);
    // The role's next refresh signs with the source's new credentials.
    let mut last = String::new();
    for _ in 0..100 {
        resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
        last = credential_of(seen_at(&stub, "/global/").last().unwrap());
        if last == "ASIASRC2" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(last, "ASIASRC2");
    // An hour left: the source is not asked again.
    resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(seen_at(&stub, "/").len(), 2);
}

#[tokio::test]
async fn an_assumed_roles_source_outside_its_window_is_not_refreshed() {
    let (stub, base) = stub().await;
    let dir = scratch();
    let token = write(&dir, "token", "the-jwt");
    let conf = write(
        &dir,
        "config",
        &format!(
            "[default]\nrole_arn = arn:aws:iam::1:role/outer\nsource_profile = src\n\
             [profile src]\nrole_arn = arn:aws:iam::1:role/src\nweb_identity_token_file = {token}\n\
             sts_regional_endpoints = legacy\n"
        ),
    );
    route(
        &stub,
        "POST /",
        vec![(
            200,
            XML,
            &sts_answer("AssumeRoleWithWebIdentity", "ASIASRC", &in_secs(3600)),
        )],
    );
    route(
        &stub,
        "POST /global/",
        vec![(
            200,
            XML,
            &sts_answer("AssumeRole", "ASIAOUTER", &in_secs(120)),
        )],
    );
    let c = aws_config(
        &[
            ("AWS_CONFIG_FILE", &conf),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ],
        &base,
    );
    resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(seen_at(&stub, "/global/").len(), 2);
    assert_eq!(seen_at(&stub, "/").len(), 1);
}

#[test]
fn fips_and_dual_stack_settings_as_the_sdk_reads_them() {
    use discourse_rs::plugins::ai::aws::{AwsService, client_config};
    let dir = scratch();
    let creds = write(&dir, "credentials", "[both]\nuse_fips_endpoint = false\n");
    let conf = write(
        &dir,
        "config",
        "[default]\nuse_fips_endpoint = true\nuse_dualstack_endpoint = true\n\
         [profile caps]\nuse_fips_endpoint = TRUE\n\
         [profile both]\nuse_fips_endpoint = true\n\
         [profile other]\nuse_dualstack_endpoint = true\n",
    );
    let cfg = |extra: &[(&str, &str)]| {
        let mut v = vec![
            ("AWS_SHARED_CREDENTIALS_FILE", creds.as_str()),
            ("AWS_CONFIG_FILE", conf.as_str()),
        ];
        v.extend_from_slice(extra);
        aws_config(&v, "http://unused")
    };
    let flags = |extra: &[(&str, &str)], profile: Option<&str>| {
        let c = client_config(&cfg(extra), AwsService::Sts, "us-east-1", profile).unwrap();
        (c.use_fips, c.use_dual_stack)
    };
    // The profile's (the shared config's own: AWS_PROFILE, else default).
    assert_eq!(flags(&[], None), (true, true));
    // The environment first; only exactly `true` is true; set but empty
    // hides the profile's.
    assert_eq!(
        flags(&[("AWS_USE_FIPS_ENDPOINT", "false")], None),
        (false, true)
    );
    assert_eq!(
        flags(&[("AWS_USE_DUALSTACK_ENDPOINT", "")], None),
        (true, false)
    );
    assert_eq!(flags(&[("AWS_PROFILE", "caps")], None), (false, false));
    assert_eq!(
        flags(
            &[("AWS_PROFILE", "caps"), ("AWS_USE_FIPS_ENDPOINT", "true")],
            None
        ),
        (true, false)
    );
    // The credentials file before the config file.
    assert_eq!(flags(&[("AWS_PROFILE", "both")], None), (false, false));
    // A client's own profile.
    assert_eq!(flags(&[], Some("other")), (false, true));

    // Legacy FIPS pseudo regions: the region without it, FIPS on.
    let c = client_config(
        &cfg(&[("AWS_PROFILE", "caps")]),
        AwsService::Sts,
        "fips-us-gov-west-1",
        None,
    )
    .unwrap();
    assert_eq!((c.region.as_str(), c.use_fips), ("us-gov-west-1", true));
    let c = client_config(
        &cfg(&[("AWS_PROFILE", "caps")]),
        AwsService::Sso,
        "us-east-1-fips",
        None,
    )
    .unwrap();
    assert_eq!((c.region.as_str(), c.use_fips), ("us-east-1", true));

    // A region that is not a host label, and none.
    let e = client_config(&cfg(&[]), AwsService::SsoOidc, "us-east-1a b", None)
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("Aws::Errors::InvalidRegionError: Invalid `:region` option was provided."),
        "{e}"
    );
    let e = client_config(&cfg(&[]), AwsService::SsoOidc, "", None)
        .unwrap_err()
        .to_string();
    assert!(e.contains("Aws::Errors::MissingRegionError"), "{e}");
}

#[test]
fn configured_endpoints_as_the_sdk_reads_them() {
    use discourse_rs::plugins::ai::aws::{AwsService, client_config};
    let dir = scratch();
    let conf = write(
        &dir,
        "config",
        "[default]\nservices = local\nendpoint_url = http://profile.test\n\
         [services local]\nsso_oidc =\n  endpoint_url = http://oidc.test\n\
         [profile plain]\nregion = us-east-1\n",
    );
    let cfg = |extra: &[(&str, &str)]| {
        let mut v = vec![("AWS_CONFIG_FILE", conf.as_str())];
        v.extend_from_slice(extra);
        aws_config(&v, "http://unused")
    };
    let endpoint = |extra: &[(&str, &str)], service: AwsService| {
        client_config(&cfg(extra), service, "us-east-1", None)
            .unwrap()
            .endpoint
    };
    // The services section for the service, else the profile's.
    assert_eq!(
        endpoint(&[], AwsService::SsoOidc).as_deref(),
        Some("http://oidc.test")
    );
    assert_eq!(
        endpoint(&[], AwsService::Sts).as_deref(),
        Some("http://profile.test")
    );
    assert_eq!(endpoint(&[("AWS_PROFILE", "plain")], AwsService::Sts), None);
    // The environment's: the service's own, then the global one.
    let env = [
        ("AWS_ENDPOINT_URL_STS", "http://sts.test"),
        ("AWS_ENDPOINT_URL_SSO_OIDC", "http://env-oidc.test"),
        ("AWS_ENDPOINT_URL", "http://all.test"),
    ];
    assert_eq!(
        endpoint(&env, AwsService::Sts).as_deref(),
        Some("http://sts.test")
    );
    assert_eq!(
        endpoint(&env, AwsService::SsoOidc).as_deref(),
        Some("http://env-oidc.test")
    );
    assert_eq!(
        endpoint(&env, AwsService::Signin).as_deref(),
        Some("http://all.test")
    );
    // Ignored, in any case.
    let mut ignored = env.to_vec();
    ignored.push(("AWS_IGNORE_CONFIGURED_ENDPOINT_URLS", "TRUE"));
    assert_eq!(endpoint(&ignored, AwsService::Sts), None);
    assert_eq!(endpoint(&ignored[3..], AwsService::SsoOidc), None);
    // With one, the region is taken as it is.
    let c = client_config(&cfg(&env), AwsService::Sts, "fips-us-east-1", None).unwrap();
    assert_eq!((c.region.as_str(), c.use_fips), ("fips-us-east-1", false));
}

#[tokio::test]
async fn sts_calls_go_to_fips_and_configured_endpoints() {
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
        "[default]\nrole_arn = arn:aws:iam::1:role/r\nsource_profile = base\n",
    );
    for target in ["POST /fips/", "POST /gov/", "POST /custom"] {
        route(
            &stub,
            target,
            vec![(
                200,
                XML,
                &sts_answer("AssumeRole", "ASIAEP", &in_secs(3600)),
            )],
        );
    }
    let with = |extra: &[(&str, &str)]| {
        let mut v = vec![
            ("AWS_SHARED_CREDENTIALS_FILE", creds.as_str()),
            ("AWS_CONFIG_FILE", conf.as_str()),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ];
        v.extend_from_slice(extra);
        let mut c = aws_config(&v, &base);
        c.auth_provider_hosts.push((
            "https://sts-fips.us-east-1.amazonaws.com".into(),
            format!("{base}/fips"),
        ));
        c.auth_provider_hosts.push((
            "https://sts.us-gov-west-1.amazonaws.com".into(),
            format!("{base}/gov"),
        ));
        c
    };
    let scope = |s: &Seen| {
        let auth = s.headers["authorization"].to_str().unwrap();
        auth.split('/').nth(2).unwrap().to_string()
    };

    let c = with(&[("AWS_USE_FIPS_ENDPOINT", "true")]);
    resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    let s = seen(&stub);
    assert_eq!(s[0].target, "/fips/");
    assert_eq!(scope(&s[0]), "us-east-1");
    // aws-us-gov's FIPS host is the plain one; a legacy pseudo region
    // turns FIPS on.
    let c = with(&[]);
    resolve(&c, Some("fips-us-gov-west-1"))
        .await
        .unwrap()
        .unwrap();
    let s = seen(&stub);
    assert_eq!(s[1].target, "/gov/");
    assert_eq!(scope(&s[1]), "us-gov-west-1");

    // A configured endpoint, signed for the client's region.
    let custom = format!("{base}/custom");
    let c = with(&[("AWS_ENDPOINT_URL_STS", &custom)]);
    resolve(&c, Some("eu-west-1")).await.unwrap().unwrap();
    let s = seen(&stub);
    assert_eq!(s[2].target, "/custom");
    assert_eq!(scope(&s[2]), "eu-west-1");
    // Not with FIPS: the endpoint ruleset's ArgumentError, nothing sent.
    let c = with(&[
        ("AWS_ENDPOINT_URL_STS", &custom),
        ("AWS_USE_FIPS_ENDPOINT", "true"),
    ]);
    let e = resolve(&c, Some("eu-west-1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains(
            "ArgumentError: Invalid Configuration: FIPS and custom endpoint are not supported"
        ),
        "{e}"
    );
    assert_eq!(seen(&stub).len(), 3);
}

#[tokio::test]
async fn sso_in_the_eusc_partition_over_dual_stack() {
    let (stub, base) = stub().await;
    let home = scratch();
    let conf = write(
        &home,
        "config",
        "[default]\nsso_start_url = https://eu.awsapps.com/start\nsso_region = eusc-de-east-1\n\
         sso_account_id = 123456789012\nsso_role_name = Dev\nuse_dualstack_endpoint = true\n",
    );
    sso_cache(
        &home,
        "https://eu.awsapps.com/start",
        &format!(
            r#"{{"accessToken":"eu-token","expiresAt":"{}"}}"#,
            in_secs(3600)
        ),
    );
    route(
        &stub,
        &format!("GET /eusc{}", &SSO_DEV[4..]),
        vec![(200, JSON, &role_credentials("ASIAEUSC", 3600))],
    );
    let mut c = profile_config(&home, &conf, "default", &base);
    c.auth_provider_hosts.push((
        "https://portal.sso.eusc-de-east-1.api.amazonwebservices.eu".into(),
        format!("{base}/eusc"),
    ));
    let got = resolve(&c, Some("us-east-1")).await.unwrap().unwrap();
    assert_eq!(got.access_key_id, "ASIAEUSC");
    assert_eq!(seen(&stub)[0].headers["x-amz-sso_bearer_token"], "eu-token");
}

#[tokio::test]
async fn aws_login_redeems_at_iso_and_fips_sign_in_hosts() {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let (stub, base) = stub().await;
    let home = scratch();
    let cache = home.join("login-cache");
    let session = |n: &str| format!("arn:aws:iam::123456789012:user/{n}");
    let conf = write(
        &home,
        "config",
        &format!(
            "[profile iso]\nlogin_session = {}\n[profile fips]\nlogin_session = {}\n",
            session("iso"),
            session("fips")
        ),
    );
    let (pem, _) = dpop_key();
    let token = |region: &str| {
        serde_json::json!({
            "accessToken": {
                "accessKeyId": "ASIALOGIN",
                "secretAccessKey": "login-secret",
                "sessionToken": "login-token",
                "accountId": "123456789012",
                "expiresAt": in_secs(60),
            },
            "clientId": "arn:aws:signin:::devtools/same-device",
            "refreshToken": "rt",
            "dpopKey": pem,
            "signInRegion": region,
        })
    };
    login_cache(&cache, &session("iso"), &token("us-iso-east-1"));
    login_cache(&cache, &session("fips"), &token("us-west-2"));
    let answer = r#"{"accessToken":{"accessKeyId":"ASIANEW","secretAccessKey":"new-secret","sessionToken":"new-token"},"expiresIn":900,"refreshToken":"rt2"}"#;
    route(&stub, "POST /iso/v1/token", vec![(200, JSON, answer)]);
    route(&stub, "POST /fips/v1/token", vec![(200, JSON, answer)]);
    let c = |profile: &str, extra: &[(&str, &str)]| {
        let home = home.display().to_string();
        let cache = cache.display().to_string();
        let mut v = vec![
            ("HOME", home.as_str()),
            ("AWS_LOGIN_CACHE_DIRECTORY", cache.as_str()),
            ("AWS_CONFIG_FILE", conf.as_str()),
            ("AWS_PROFILE", profile),
            ("AWS_EC2_METADATA_DISABLED", "true"),
        ];
        v.extend_from_slice(extra);
        let mut c = aws_config(&v, &base);
        c.auth_provider_hosts.push((
            "https://us-iso-east-1.signin.c2shome.ic.gov".into(),
            format!("{base}/iso"),
        ));
        c.auth_provider_hosts.push((
            "https://signin-fips.us-west-2.amazonaws.com".into(),
            format!("{base}/fips"),
        ));
        c
    };
    let htu = |s: &Seen| {
        let proof = s.headers["dpop"].to_str().unwrap().to_string();
        let payload = b64.decode(proof.split('.').nth(1).unwrap()).unwrap();
        serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["htu"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let got = resolve(&c("iso", &[]), Some("us-east-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.access_key_id, "ASIANEW");
    let s = seen(&stub);
    assert_eq!(s[0].target, "/iso/v1/token");
    assert_eq!(
        htu(&s[0]),
        "https://us-iso-east-1.signin.c2shome.ic.gov/v1/token"
    );

    let got = resolve(
        &c("fips", &[("AWS_USE_FIPS_ENDPOINT", "true")]),
        Some("us-east-1"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(got.access_key_id, "ASIANEW");
    let s = seen(&stub);
    assert_eq!(s[1].target, "/fips/v1/token");
    assert_eq!(
        htu(&s[1]),
        "https://signin-fips.us-west-2.amazonaws.com/v1/token"
    );
}
