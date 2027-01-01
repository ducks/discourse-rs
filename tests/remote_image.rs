//! Remote images sized through FinalDestination#get (RemoteImage), and
//! the limits on what it reads and for how long, against a local server.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::routing::get;
use discourse_rs::config::RailsEnv;
use discourse_rs::fast_image::remote_size;
use discourse_rs::final_destination::{Fetcher, Options, Read};
use discourse_rs::site_settings::SiteSettings;
use discourse_rs::url::Urls;

use crate::common::{TestDb, config, set_setting, state};

const INTEGER: i32 = 3;
const LIST: i32 = 8;

const GIF: &[u8] = b"GIF89a\x40\x01\xf0\x00\x00\x00\x00";

/// A server whose /endless.jpg never stops and never gives a size, whose
/// /drip gives a byte every 50 ms; the bytes /endless.jpg handed over.
async fn server() -> (String, Arc<AtomicUsize>) {
    let sent = Arc::new(AtomicUsize::new(0));
    let counter = sent.clone();
    let app = Router::new()
        .route("/images/at.gif", get(|| async { GIF }))
        .route(
            "/images/from.gif",
            get(|| async { (StatusCode::FOUND, [("location", "at.gif")]) }),
        )
        .route(
            "/endless.jpg",
            get(move || async move {
                Body::from_stream(futures_util::stream::unfold(0, move |n| {
                    let counter = counter.clone();
                    async move {
                        let mut chunk = vec![0u8; 4096];
                        if n == 0 {
                            chunk[..2].copy_from_slice(&[0xff, 0xd8]);
                        }
                        counter.fetch_add(chunk.len(), Ordering::Relaxed);
                        Some((Ok::<_, std::io::Error>(Bytes::from(chunk)), n + 1))
                    }
                }))
            }),
        )
        .route(
            "/drip",
            get(|| async {
                Body::from_stream(futures_util::stream::unfold((), |()| async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some((Ok::<_, std::io::Error>(Bytes::from_static(b"a")), ()))
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, sent)
}

#[tokio::test]
async fn a_remote_image_is_read_within_its_limits() {
    let db = TestDb::new().await;
    let (base, sent) = server().await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    set_setting(&state.pool, "max_image_size_kb", INTEGER, "64").await;
    let mut conn = state.pool.acquire().await.unwrap();

    // Another port and an IP address are fine, a private one isn't.
    for (allowed, size) in [("", None), ("127.0.0.1", Some((320, 240)))] {
        set_setting(&state.pool, "allowed_internal_hosts", LIST, allowed).await;
        let settings =
            SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
                .await
                .unwrap();
        let fetcher = Fetcher {
            settings: &settings,
            urls: Urls {
                config: &state.config,
                settings: &settings,
            },
        };
        let url = format!("{base}/images/from.gif");
        assert_eq!(
            remote_size(&mut conn, &fetcher, &url).await.unwrap(),
            size,
            "allowed_internal_hosts {allowed:?}"
        );
    }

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
    // Given up at max_image_size_kb, whatever the sockets hold besides.
    let started = Instant::now();
    let url = format!("{base}/endless.jpg");
    assert_eq!(remote_size(&mut conn, &fetcher, &url).await.unwrap(), None);
    assert!(started.elapsed() < Duration::from_secs(8));
    let sent = sent.load(Ordering::Relaxed);
    assert!((64 * 1024..32 * 1024 * 1024).contains(&sent), "{sent}");

    // No read takes long, all of them together do.
    let opts = Options {
        timeout: Duration::from_secs(5),
        total_timeout: Duration::from_millis(600),
        validate_uri: false,
        max_redirects: 0,
        https_redirect_ignore_limit: false,
        stop_at_blocked_pages: false,
        headers: Vec::new(),
    };
    let started = Instant::now();
    let read = fetcher
        .get(
            &mut conn,
            &format!("{base}/drip"),
            &opts,
            |_| 1024,
            |_| false,
        )
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));
    let Read::Page {
        body,
        cut_short: true,
        ..
    } = read
    else {
        panic!("the page's beginning is kept");
    };
    assert!((1..=12).contains(&body.len()), "{}", body.len());
}
