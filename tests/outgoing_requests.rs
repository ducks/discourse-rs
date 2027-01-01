//! The limits on what a request the site makes may bring back
//! (FinalDestination::HTTP), against a local server.

use std::time::Duration;

use axum::Router;
use axum::routing::post;
use discourse_rs::config::RailsEnv;
use discourse_rs::final_destination::{Fetcher, MAX_BODY_BYTES, Post, Posted};
use discourse_rs::site_settings::SiteSettings;
use discourse_rs::url::Urls;

use crate::common::{TestDb, config, set_setting, state};

const LIST: i32 = 8;

#[tokio::test]
async fn a_response_is_read_up_to_its_limit() {
    let app = Router::new()
        .route("/fits", post(|| async { vec![b'a'; MAX_BODY_BYTES] }))
        .route("/over", post(|| async { vec![b'a'; MAX_BODY_BYTES + 1] }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let db = TestDb::new().await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    set_setting(&state.pool, "allowed_internal_hosts", LIST, "127.0.0.1").await;
    let mut conn = state.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
        .await
        .unwrap();
    let fetcher = Fetcher {
        settings: &settings,
        urls: Urls {
            config: &state.config,
            settings: &settings,
        },
    };
    let send = async |path: &str| {
        fetcher
            .post(&Post {
                url: &format!("{base}{path}"),
                headers: &[],
                body: b"{}",
                verify_certificate: true,
                timeout: Duration::from_secs(20),
                user_agent: "Discourse",
            })
            .await
            .unwrap()
    };
    match send("/fits").await {
        Posted::Response { status, body, .. } => {
            assert_eq!((status, body.len()), (200, MAX_BODY_BYTES));
        }
        _ => panic!("a body at the limit is read"),
    }
    match send("/over").await {
        Posted::Failed(error) => assert_eq!(error, "FinalDestination::ResponseTooLarge"),
        _ => panic!("a body over the limit isn't"),
    }
}
