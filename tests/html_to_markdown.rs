//! HtmlToMarkdown on the HTML of Discourse's own spec and a few samples
//! (parity/html_to_markdown/expected.json, recorded by
//! scripts/record-html-to-markdown), with no options and with the ones
//! Email::Receiver passes.

use discourse_rs::email::html_to_markdown::{Options, to_markdown};
use serde_json::Value;

#[test]
fn converts_like_rails() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("parity/html_to_markdown/expected.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(cases.len() >= 200);
    // allowed_href_schemes is empty on the reference.
    let schemes = "";
    let receiver = Options {
        keep_img_tags: true,
        keep_cid_imgs: true,
    };
    let mut failures = Vec::new();
    for case in &cases {
        let html = case["html"].as_str().unwrap();
        for (opts, key) in [
            (Options::default(), "markdown"),
            (receiver.clone(), "receiver"),
        ] {
            let ours = to_markdown(html, &opts, schemes);
            let rails = case[key].as_str().unwrap();
            if ours != rails {
                failures.push(format!(
                    "[{key}] {html:?}\n  ours  {ours:?}\n  rails {rails:?}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        cases.len() * 2,
        failures.join("\n")
    );
}

fn extracted(html: &str) -> (String, String) {
    let opts = Options {
        keep_img_tags: true,
        keep_cid_imgs: true,
    };
    let (kept, elided) = discourse_rs::email::html_to_markdown::extract(html, &opts, "")
        .unwrap()
        .expect("a known client");
    (kept.unwrap_or_default(), elided)
}

/// receiver_spec.rb: what a client's markers take with them, and in what
/// order.
#[test]
fn trims_what_follows_a_signature_like_rails() {
    let (body, elided) = extracted(
        "<div>\n  <p>Reply</p>\n  <div id=\"Signature\">Signature</div>\n  Keep this text\n  \
         <p>Quoted reply</p>\n</div>\n<div><p>Independent content</p></div>\n",
    );
    assert_eq!(body, "Reply\n\nKeep this text\n\nIndependent content");
    assert_eq!(elided, "Signature\n\nQuoted reply");

    let (body, elided) = extracted(
        "<p>Reply</p>\n<hr>\n<p>More reply</p>\n<div id=\"Signature\">Signature</div>\n<div>\n  \
         <p>Quoted reply</p>\n  <div id=\"Signature\">Nested signature</div>\n  <p>Nested quote</p>\n\
         </div>\n<p>Outside quote</p>\n",
    );
    assert_eq!(body, "Reply\n\nMore reply");
    assert_eq!(
        elided,
        "---\n\nSignature\n\nQuoted reply\n\nOutside quote\n\nNested signature\n\nNested quote"
    );

    let (body, elided) = extracted(
        "<p>Reply</p>\n<div id=\"AppleMailSignature\">Signature</div>\n<p>Quoted reply</p>\n",
    );
    assert_eq!(body, "Reply\n\nSignature");
    assert_eq!(elided, "Quoted reply");
}

/// An email of nothing but signature markers.
#[test]
fn trims_repeated_signatures_in_linear_time() {
    for (marker, client) in [
        ("<div id=\"Signature\">x</div>", "outlook"),
        ("<p class=\"moz-cite\">x</p>", "mozilla"),
        ("<div id=\"AppleMailSignature\">x</div>", "apple"),
        ("<div class=\"protonmail_x\">x</div>", "protonmail"),
    ] {
        let html = format!("<p>A useful email body.</p>{}", marker.repeat(20_000));
        let start = std::time::Instant::now();
        extracted(&html);
        let took = start.elapsed();
        assert!(took.as_secs() < 15, "{client}: {took:?}");
    }
}
