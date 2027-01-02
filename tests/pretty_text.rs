//! Cooking: the options the port builds for the markdown renderer and the
//! lookups its rules make, against what Rails recorded on the reference
//! (parity/pretty_text, written by scripts/record-pretty-text).

use crate::common;

use common::{TestDb, recorded_config, state};
use discourse_rs::pretty_text::helpers::{Helpers, translate};

use discourse_rs::pretty_text::cooked_post_processor::cooked_column;
use discourse_rs::pretty_text::hashtag_audience::HashtagDestination;
use discourse_rs::pretty_text::{CookError, Host, MarkdownOptions, cook, options};
use discourse_rs::site_settings::SiteSettings;
use serde_json::Value;

fn recorded(file: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("parity/pretty_text")
        .join(file);
    serde_json::from_str(
        &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}")),
    )
    .unwrap()
}

/// Client settings Rails computes in class methods rather than declares in
/// YAML. The markdown engine reads none of them; they are left out of the
/// hash until something that does is ported.
const COMPUTED_CLIENT_SETTINGS: &[&str] = &[
    "available_locales",
    "available_content_localization_locales",
    "require_invite_code",
    "site_logo_dimensions",
    "site_logo_url",
    "site_logo_small_url",
    "site_mobile_logo_url",
    "site_favicon_url",
    "site_logo_dark_url",
    "site_logo_small_dark_url",
    "site_mobile_logo_dark_url",
];

/// SiteSetting.client_settings_hash, core and plugin settings alike.
#[tokio::test]
async fn client_settings_match_rails() {
    let db = TestDb::new().await;
    let app_state = state(db.pool.clone(), recorded_config()).await;
    let mut conn = db.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(
        &mut conn,
        &app_state.site_setting_defs,
        &app_state.config.globals,
    )
    .await
    .unwrap();
    let ours = settings
        .client_settings_hash(&mut conn, &app_state.site_setting_defs)
        .await
        .unwrap();
    let rails = recorded("opt_input.json");
    let rails = rails["siteSettings"].as_object().unwrap();

    let mut differences = Vec::new();
    for (name, value) in rails {
        match ours.get(name) {
            None if COMPUTED_CLIENT_SETTINGS.contains(&name.as_str()) => {}
            None => differences.push(format!("{name}: missing (rails {value})")),
            Some(v) if v != value => differences.push(format!("{name}: {v} (rails {value})")),
            Some(_) => {}
        }
    }
    for name in ours.keys() {
        if !rails.contains_key(name) {
            differences.push(format!("{name}: not in rails"));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} client settings differ:\n{}",
        differences.len(),
        rails.len(),
        differences.join("\n")
    );
}

fn host(db: &TestDb) -> Host {
    Host {
        pool: db.pool.clone(),
        config: std::sync::Arc::new(recorded_config()),
        site_setting_defs: std::sync::Arc::new(
            discourse_rs::site_settings::Definitions::vendored()
                .expect("vendored site_settings.yml"),
        ),
        i18n: std::sync::Arc::new(
            discourse_rs::i18n::I18n::vendored().expect("vendored server.en.yml"),
        ),
    }
}

/// `opt_input` of PrettyText.markdown. Rails' has what the reference's
/// plugins add; taking exactly those out must leave what the port builds.
#[tokio::test]
async fn options_match_rails_apart_from_plugin_contributions() {
    let db = TestDb::new().await;
    let host = host(&db);
    let mut conn = db.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &host.site_setting_defs, &host.config.globals)
        .await
        .unwrap();
    let ours = Value::Object(options(&host, &mut conn, &settings).await.unwrap());

    let mut rails = recorded("opt_input.json");
    // Compared on its own by client_settings_match_rails.
    let settings = rails["siteSettings"].as_object_mut().unwrap();
    for name in COMPUTED_CLIENT_SETTINGS {
        assert!(settings.remove(*name).is_some(), "{name}");
    }
    // Chat's markdown options.
    assert!(
        rails["additionalOptions"]
            .as_object_mut()
            .unwrap()
            .remove("chat")
            .is_some()
    );

    for (key, value) in rails.as_object().unwrap() {
        assert_eq!(&ours[key], value, "{key}");
    }
    assert_eq!(
        ours.as_object().unwrap().len(),
        rails.as_object().unwrap().len()
    );
}

/// PrettyText::Helpers: every call Rails' cooking of the corpus made into
/// Ruby, answered here from the seed database with the same result.
#[tokio::test]
async fn helpers_answer_as_rails_did() {
    let db = TestDb::new().await;
    let host = host(&db);
    let mut conn = db.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &host.site_setting_defs, &host.config.globals)
        .await
        .unwrap();
    let calls = recorded("helpers.json");
    let calls = calls.as_array().unwrap();
    assert!(calls.len() > 30, "{} calls", calls.len());

    let mut differences = Vec::new();
    for call in calls {
        let method = call["method"].as_str().unwrap();
        let args = call["args"].as_array().unwrap();
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let mut helpers = Helpers {
            host: &host,
            conn: &mut conn,
            settings: &settings,
        };
        let ours = match method {
            "t" => Ok(Value::from(translate(&host, arg(0), arg(1)))),
            "format_username" => Ok(arg(0).clone()),
            "avatar_template" => helpers.avatar_template(arg(0).as_str()).await,
            "lookup_primary_user_group" => helpers.primary_user_group(arg(0).as_str()).await,
            "lookup_upload_urls" => helpers.upload_urls(arg(0)).await,
            "get_topic_info" => helpers.topic_info(arg(0)).await,
            "hashtag_lookup" => helpers.hashtag_lookup(arg(0), arg(1), arg(2)).await,
            "get_current_user" => helpers.current_user(arg(0)).await,
            other => panic!("unknown helper {other}"),
        };
        match ours {
            Ok(value) if value == call["result"] => {}
            Ok(value) => differences.push(format!(
                "{method}{}: {value} (rails {})",
                call["args"], call["result"]
            )),
            Err(e) => differences.push(format!("{method}{}: {e}", call["args"])),
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} helper calls differ:\n{}",
        differences.len(),
        calls.len(),
        differences.join("\n")
    );
}

/// What would need something not ported is refused, not answered
/// differently from Rails.
#[tokio::test]
async fn unported_inputs_are_refused() {
    let db = TestDb::new().await;
    let host = host(&db);
    let mut conn = db.pool.acquire().await.unwrap();

    // A chat channel the cooking user can post in, named like the
    // hashtag: chat's data source, last in a topic, resolves it.
    sqlx::query(
        "INSERT INTO chat_channels (id, chatable_id, chatable_type, name, slug, type, created_at, updated_at) \
         VALUES (50, 4, 'Category', 'Lounge', 'lounge', 'CategoryChannel', now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    common::set_setting(&db.pool, "chat_enabled", 5, "t").await;
    let settings = SiteSettings::load(&mut conn, &host.site_setting_defs, &host.config.globals)
        .await
        .unwrap();
    let found = Helpers {
        host: &host,
        conn: &mut conn,
        settings: &settings,
    }
    .hashtag_lookup(
        &Value::from("lounge"),
        &Value::from(3),
        &serde_json::json!(["category", "tag", "channel"]),
    )
    .await
    .unwrap();
    assert_eq!(found["type"], "channel", "{found}");
    assert_eq!(found["relative_url"], "/chat/c/lounge/50");

    // A censored watched word (action 2) is in the options' censoredRegexp.
    sqlx::query(
        "INSERT INTO watched_words (word, action, created_at, updated_at) VALUES ('darn', 2, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let opts = options(&host, &mut conn, &settings).await.unwrap();
    let censored = opts["censoredRegexp"].as_array().unwrap();
    assert_eq!(censored.len(), 1, "{censored:?}");
    // In regular expression mode the word is a regexp in a group...
    common::set_setting(&db.pool, "watched_words_regular_expressions", 5, "t").await;
    let settings = SiteSettings::load(&mut conn, &host.site_setting_defs, &host.config.globals)
        .await
        .unwrap();
    let opts = options(&host, &mut conn, &settings).await.unwrap();
    assert_eq!(opts["censoredRegexp"][0]["(darn)"]["case_sensitive"], false);
    // ...and one the engines don't read alike is refused.
    sqlx::query(
        "INSERT INTO watched_words (word, action, created_at, updated_at) VALUES ('(?i)heck', 2, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let error = options(&host, &mut conn, &settings).await.unwrap_err();
    assert!(matches!(error, CookError::App(_)), "{error}");
}

/// The policy plugin is off on the reference, so the recorded corpus only
/// has `[policy]` as text; with `policy_enabled` on it cooks as Rails did
/// (PrettyText.cook on the reference, the setting set in a rolled-back
/// transaction).
#[tokio::test]
async fn policy_cooks_as_rails_when_enabled() {
    let db = TestDb::new().await;
    let host = host(&db);
    common::set_setting(&db.pool, "policy_enabled", 5, "t").await;
    let cases = [
        (
            "[policy group=staff]\nAccept this.\n[/policy]",
            "<div class=\"policy\" data-group=\"staff\" data-version=\"1\"><p>Accept this.</p>\n</div>",
        ),
        (
            "[policy groups=\"a,b\" reminder=daily accept=\"I Accept\" version=\"\"]\n**Terms**\n[/policy]",
            "<div class=\"policy\" data-accept=\"I Accept\" data-groups=\"a,b\" data-reminder=\"daily\" data-version=\"&quot;&quot;\"><p><strong>Terms</strong></p>\n</div>",
        ),
        (
            "text\n[policy group=x]\ninterrupts\n[/policy]",
            "<p>text</p>\n<div class=\"policy\" data-group=\"x\" data-version=\"1\"><p>interrupts</p>\n</div>",
        ),
        (
            "[policy group=x version=3 add-users-to-group=tos renew=365 renew-start=\"2024-01-01\" private=true]\nx\n[/policy]",
            "<div class=\"policy\" data-add-users-to-group=\"tos\" data-group=\"x\" data-private=\"true\" data-renew=\"365\" data-renew-start=\"2024-01-01\" data-version=\"3\"><p>x</p>\n</div>",
        ),
    ];
    for (raw, rails) in cases {
        let ours = cook(&host, raw, &MarkdownOptions::default()).await.unwrap();
        assert_eq!(ours, rails, "{raw}");
    }
    // Rails: "<p>[policy]<br>\nno group</p>\n<p>[/policy]</p>", from a
    // lineMax applyBBCode leaves short; refused.
    let error = cook(
        &host,
        "[policy]\nno group\n[/policy]",
        &MarkdownOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, CookError::Unsupported(_)), "{error}");
}

/// discourse-graphviz's spec/integration/graphviz_cooking_spec.rb: the
/// placeholder with the engine and the escaped source, `dot` for an
/// engine it does not know, text while the plugin is off.
#[tokio::test]
async fn graphviz_cooks_as_rails_when_enabled() {
    let db = TestDb::new().await;
    let host = host(&db);
    let opts = MarkdownOptions::default();
    // Off (the default), the tag is not registered and stays text.
    let off = cook(&host, "[graphviz]\ndigraph { a }\n[/graphviz]", &opts)
        .await
        .unwrap();
    assert!(!off.contains("class=\"graphviz"), "{off}");
    assert_eq!(off, "<p>[graphviz]<br>\ndigraph { a }<br>\n[/graphviz]</p>");

    common::set_setting(&db.pool, "discourse_graphviz_enabled", 5, "t").await;
    let cases = [
        (
            "[graphviz engine=neato]\ndigraph G { a -> b }\n[/graphviz]\n",
            "<div class=\"graphviz is-loading\" data-engine=\"neato\">\ndigraph G { a -&gt; b }\n</div>",
        ),
        (
            "[graphviz engine=bogus]\ndigraph { a }\n[/graphviz]",
            "<div class=\"graphviz is-loading\" data-engine=\"dot\">\ndigraph { a }\n</div>",
        ),
        // escapeHtml's &quot; leaves the sanitizer as a plain quote in text.
        (
            "[graphviz]\ndigraph {\n  a [label=\"<b>\"];\n}\n[/graphviz]",
            "<div class=\"graphviz is-loading\" data-engine=\"dot\">\ndigraph {\n  a [label=\"&lt;b&gt;\"];\n}\n</div>",
        ),
        (
            "before\n\n[graphviz engine=circo]\ngraph { a -- b }\n[/graphviz]\n\nafter",
            "<p>before</p>\n<div class=\"graphviz is-loading\" data-engine=\"circo\">\ngraph { a -- b }\n</div>\n<p>after</p>",
        ),
    ];
    for (raw, rails) in cases {
        let ours = cook(&host, raw, &opts).await.unwrap();
        assert_eq!(ours, rails, "{raw}");
    }
}

/// bbcode-inline's [img], an image token: pretty_text_spec.rb's cooked
/// image and its escaped src (the same DOM), and pretty-text-test.js' two
/// images and an image in a [url], with the rel PrettyText.cleanup adds.
#[tokio::test]
async fn bbcode_img_cooks_as_rails() {
    let db = TestDb::new().await;
    let host = host(&db);
    let opts = MarkdownOptions::default();
    let cases = [
        (
            "[img]http://www.image/test.png[/img]",
            "<p><img src=\"http://www.image/test.png\" alt=\"\" role=\"presentation\"></p>",
        ),
        (
            "[img]http://aaa.com/?a=1&b=<script>alert(1);</script>[/img]",
            "<p><img src=\"http://aaa.com/?a=1&amp;b=<script>alert(1);</script>\" alt=\"\" role=\"presentation\"></p>",
        ),
        (
            "[img]http://eviltrout.com/eviltrout.png[/img][img]http://samsaffron.com/samsaffron.png[/img]",
            "<p><img src=\"http://eviltrout.com/eviltrout.png\" alt=\"\" role=\"presentation\"><img src=\"http://samsaffron.com/samsaffron.png\" alt=\"\" role=\"presentation\"></p>",
        ),
        (
            "[url=http://www.example.com][img]http://example.com/logo.png[/img][/url]",
            "<p><a href=\"http://www.example.com\" data-bbcode=\"true\" rel=\"noopener nofollow ugc\"><img src=\"http://example.com/logo.png\" alt=\"\" role=\"presentation\"></a></p>",
        ),
    ];
    for (raw, rails) in cases {
        let ours = cook(&host, raw, &opts).await.unwrap();
        assert_eq!(ours, rails, "{raw}");
    }
}

/// Each raw cooks to the html Rails gives it.
async fn cooks_as(host: &Host, cases: &[(&str, &str)]) {
    for (raw, rails) in cases {
        let ours = cook(host, raw, &MarkdownOptions::default()).await.unwrap();
        assert_eq!(&ours, rails, "{raw}");
    }
}

/// discourse-math's spec/pretty_text_spec.rb, case by case (match_html
/// there; the port's sanitizer writes the attributes double quoted).
#[tokio::test]
async fn math_cooks_as_rails_when_enabled() {
    let db = TestDb::new().await;
    let host = host(&db);
    common::set_setting(&db.pool, "discourse_math_enabled", 5, "t").await;
    cooks_as(
        &host,
        &[
            // inline math with $...$
            (
                "I like $x^2$ etc",
                r#"<p>I like <span class="math">x^2</span> etc</p>"#,
            ),
            (
                r"I like $\{a,b\}\$<a>$ etc",
                r#"<p>I like <span class="math">\{a,b\}\$&lt;a&gt;</span> etc</p>"#,
            ),
            ("word$a$", "<p>word$a$</p>"),
            ("y$+500$", "<p>y$+500$</p>"),
            ("$a$word", "<p>$a$word</p>"),
            ("$+500$x", "<p>$+500$x</p>"),
            ("$a$ word", r#"<p><span class="math">a</span> word</p>"#),
            ("word $a$", r#"<p>word <span class="math">a</span></p>"#),
            ("$+500$", r#"<p><span class="math">+500</span></p>"#),
            (",$a$,", r#"<p>,<span class="math">a</span>,</p>"#),
            ("($a$)", r#"<p>(<span class="math">a</span>)</p>"#),
            (
                "测试，$a^2$，测试",
                r#"<p>测试，<span class="math">a^2</span>，测试</p>"#,
            ),
            (
                "テスト、$a^2$、テスト",
                r#"<p>テスト、<span class="math">a^2</span>、テスト</p>"#,
            ),
            (r",$+500\$", "<p>,$+500$</p>"),
            ("200$ + 500$", "<p>200$ + 500$</p>"),
            ("costs $50 to $100", "<p>costs $50 to $100</p>"),
            ("test $a\nb$ test", "<p>test $a<br>\nb$ test</p>"),
            // block math with $$...$$
            ("$$x^2 + y^2$$", "<div class=\"math\">\nx^2 + y^2\n</div>"),
            (
                "$$\nx^2 + y^2\n$$",
                "<div class=\"math\">\nx^2 + y^2\n</div>",
            ),
            (
                "$$\n<script>alert('xss')</script>\n$$",
                "<div class=\"math\">\n&lt;script&gt;alert('xss')&lt;/script&gt;\n</div>",
            ),
            (
                "Before\n$$\na^2\n$$\nAfter",
                "<p>Before</p>\n<div class=\"math\">\na^2\n</div>\n<p>After</p>",
            ),
            ("$$a\na\n$$\"", "<p>$$a<br>\na<br>\n$$\"</p>"),
            ("test $$a^2$$ test", "<p>test $$a^2$$ test</p>"),
            // LaTeX delimiters, on by default
            (
                r"test \(a^2\) test",
                r#"<p>test <span class="math">a^2</span> test</p>"#,
            ),
            ("test \\(a\nb\\) test", "<p>test (a<br>\nb) test</p>"),
            ("\\[x^2 + y^2\\]", "<div class=\"math\">\nx^2 + y^2\n</div>"),
            ("\\[\nx^2\n\\]", "<div class=\"math\">\nx^2\n</div>"),
            (r"test \[a^2\] test", "<p>test [a^2] test</p>"),
            // asciimath is off: % is text
            ("test %x^2% test", "<p>test %x^2% test</p>"),
        ],
    )
    .await;

    common::set_setting(&db.pool, "discourse_math_enable_latex_delimiters", 5, "f").await;
    cooks_as(
        &host,
        &[
            (r"test \(a^2\) test", "<p>test (a^2) test</p>"),
            ("\\[\nx^2\n\\]", "<p>[<br>\nx^2<br>\n]</p>"),
        ],
    )
    .await;

    common::set_setting(&db.pool, "discourse_math_enable_asciimath", 5, "t").await;
    cooks_as(
        &host,
        &[
            (
                "test %x^2% test",
                r#"<p>test <span class="asciimath">x^2</span> test</p>"#,
            ),
            ("word%a%", "<p>word%a%</p>"),
            ("%a%word", "<p>%a%word</p>"),
            (",%a%,", r#"<p>,<span class="asciimath">a</span>,</p>"#),
        ],
    )
    .await;
    // Asciimath is MathJax's only (opts.features.asciimath).
    common::set_setting(&db.pool, "discourse_math_provider", 7, "katex").await;
    cooks_as(&host, &[("test %x^2% test", "<p>test %x^2% test</p>")]).await;

    // Off, the delimiters are text.
    common::set_setting(&db.pool, "discourse_math_enabled", 5, "f").await;
    cooks_as(
        &host,
        &[
            ("I like $x^2$ etc", "<p>I like $x^2$ etc</p>"),
            ("$$\nx\n$$", "<p>$$<br>\nx<br>\n$$</p>"),
        ],
    )
    .await;
}

/// Where two strings part ways, with some of what surrounds it.
fn first_difference(rails: &str, ours: &str) -> String {
    let rails: Vec<char> = rails.chars().collect();
    let ours: Vec<char> = ours.chars().collect();
    let at = rails
        .iter()
        .zip(ours.iter())
        .position(|(a, b)| a != b)
        .unwrap_or(rails.len().min(ours.len()));
    let window = |chars: &[char]| -> String {
        let from = at.saturating_sub(70);
        let to = (at + 150).min(chars.len());
        chars[from.min(to)..to].iter().collect()
    };
    format!(
        "  at {at}\n  rails: {:?}\n  ours:  {:?}",
        window(&rails),
        window(&ours)
    )
}

/// Corpus entries the renderer does not cook like Rails yet. The list
/// only shrinks: an entry that starts matching has to be taken out, one
/// that stops matching fails the test.
const NOT_COOKED_YET: &[&str] = &[];

/// Cooks every entry of a recorded corpus and returns the ids that do
/// not come out as Rails cooked them, with where each one differs.
async fn cook_corpus(host: &Host, corpus: &[Value]) -> (Vec<String>, Vec<String>) {
    let mut missed = Vec::new();
    let mut details = Vec::new();
    for entry in corpus {
        let id = entry["id"].as_str().unwrap().to_string();
        let rails = entry["cooked"].as_str().unwrap();
        let opts = MarkdownOptions {
            topic_id: entry["topic_id"].as_i64(),
            user_id: entry["user_id"].as_i64(),
            // The recorder passes topic_id: always, nil for none: the
            // public audience then (HashtagAudience.for_cook_options).
            hashtag_destination: Some(match entry["topic_id"].as_i64() {
                Some(id) => HashtagDestination::Topic(id),
                None => HashtagDestination::Public,
            }),
            ..Default::default()
        };
        let ours = cook(host, entry["raw"].as_str().unwrap(), &opts)
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
        if ours != rails {
            details.push(format!("{id}\n{}", first_difference(rails, &ours)));
            missed.push(id);
        }
    }
    eprintln!(
        "{} of {} corpus entries cook byte-equal",
        corpus.len() - missed.len(),
        corpus.len()
    );
    (missed, details)
}

/// PrettyText.cook over the recorded corpus (feature samples and every
/// seeded post), each byte-equal to what Rails cooked, apart from the
/// entries listed above.
#[tokio::test]
async fn cooking_matches_rails() {
    let db = TestDb::new().await;
    let host = host(&db);
    let corpus = recorded("corpus.json");
    let corpus = corpus.as_array().unwrap();
    assert!(corpus.len() > 70, "{} entries", corpus.len());

    let (missed, details) = cook_corpus(&host, corpus).await;
    if std::env::var("COOK_DIFF").is_ok() {
        eprintln!("{}", details.join("\n"));
    }
    let unexpected: Vec<&String> = details
        .iter()
        .filter(|d| {
            !NOT_COOKED_YET
                .iter()
                .any(|id| d.starts_with(&format!("{id}\n")))
        })
        .collect();
    assert_eq!(
        missed,
        NOT_COOKED_YET,
        "the entries that do not match Rails changed:\n{}",
        unexpected
            .iter()
            .map(|d| d.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

/// What a post's references and BBCode tags may add up to, at the edges
/// (parity/pretty_text/limits.json, recorded with
/// `scripts/record-pretty-text <agent> <dir> <raws>`).
#[tokio::test]
async fn cooking_within_limits_matches_rails() {
    let db = TestDb::new().await;
    let host = host(&db);
    // Long runs are kept as `{x*15900}`.
    let run = regex::Regex::new(r"\{(x|&amp;|&)\*(\d+)\}").unwrap();
    let file = recorded("limits.json").to_string();
    let file = run.replace_all(&file, |c: &regex::Captures| {
        c[1].repeat(c[2].parse().unwrap())
    });
    let corpus: Value = serde_json::from_str(&file).unwrap();
    let (missed, details) = cook_corpus(&host, corpus.as_array().unwrap()).await;
    assert!(missed.is_empty(), "{}", details.join("\n"));
}

/// pretty_text_spec.rb's inputs that took quadratic time, longer here.
#[tokio::test]
async fn cooking_many_tags_takes_linear_time() {
    let db = TestDb::new().await;
    let host = host(&db);
    let opts = MarkdownOptions::default();
    let mut slow = Vec::new();
    for (name, raw) in [
        ("block tags never closed", "[quote]\n".repeat(4000)),
        (
            "blocks inside blocks",
            format!("{}x\n{}", "[quote]\n".repeat(90), "[/quote]\n".repeat(90)),
        ),
        (
            "a quote after each unclosed tag",
            "[quote]\n> [quote]\n\n".repeat(1600),
        ),
        ("inline tags never closed", "[code]a ".repeat(4000)),
        (
            "one long line",
            format!("[excerpt]{}{}]", "[x=".repeat(6000), " a".repeat(6000)),
        ),
        (
            "one long line of a known tag",
            format!("{}{}]", "[b=".repeat(5000), " a".repeat(5000)),
        ),
        ("brackets alone", format!("{}]", "[".repeat(30_000))),
        (
            "repeated references",
            format!(
                "[a]: /u \"{}\"\n\n{}",
                "x".repeat(8000),
                "[a] ".repeat(6000)
            ),
        ),
    ] {
        let start = std::time::Instant::now();
        cook(&host, &raw, &opts).await.unwrap();
        let took = start.elapsed();
        eprintln!("{name}: {took:?}");
        slow.extend((took.as_secs() >= 5).then(|| format!("{name}: {took:?}")));
    }
    assert!(slow.is_empty(), "{slow:?}");
}

/// The same over another site's posts, recorded with
/// `scripts/record-pretty-text <agent> <dir>` from a restored backup and
/// cooked against that backup's database:
///
///     PRETTY_TEXT_CORPUS=backups/rs_backup/pretty_text \
///     PRETTY_TEXT_DATABASE_URL=postgresql://localhost:5442/rs_backup?host=$PGDATA \
///     PRETTY_TEXT_PORT=3043 cargo test --test pretty_text backup -- --ignored
///
/// `PRETTY_TEXT_PORT` is the agent's DISCOURSE_PORT, which links carry.
/// Nothing here writes to the database.
#[tokio::test]
#[ignore]
async fn backup_corpus_matches_rails() {
    let dir = std::env::var("PRETTY_TEXT_CORPUS").expect("PRETTY_TEXT_CORPUS");
    let database_url = std::env::var("PRETTY_TEXT_DATABASE_URL").expect("PRETTY_TEXT_DATABASE_URL");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("parity/environment");
    let mut vars = discourse_rs::parity::load_environment(&path).unwrap();
    vars.retain(|(k, _)| k != "DISCOURSE_PORT");
    if let Ok(port) = std::env::var("PRETTY_TEXT_PORT") {
        vars.push(("DISCOURSE_PORT".into(), port));
    }
    vars.push(("DATABASE_URL".into(), database_url.clone()));
    let config = discourse_rs::config::Config::from_vars(vars).unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .unwrap();
    // Only what cooking reads: no bus, whose start would create its schema.
    let host = Host {
        pool,
        config: std::sync::Arc::new(config),
        site_setting_defs: std::sync::Arc::new(
            discourse_rs::site_settings::Definitions::vendored()
                .expect("vendored site_settings.yml"),
        ),
        i18n: std::sync::Arc::new(
            discourse_rs::i18n::I18n::vendored().expect("vendored server.en.yml"),
        ),
    };
    let corpus: Value = serde_json::from_str(
        &std::fs::read_to_string(std::path::Path::new(&dir).join("corpus.json")).unwrap(),
    )
    .unwrap();
    let (missed, mut details) = cook_corpus(&host, corpus.as_array().unwrap()).await;
    let (_, columns) = cooked_columns(&host, corpus.as_array().unwrap()).await;
    details.extend(columns.iter().map(|d| format!("cooked column of {d}")));
    assert!(
        missed.is_empty() && columns.is_empty(),
        "{} differ:\n{}",
        missed.len() + columns.len(),
        details.join("\n")
    );
}

/// The `cooked` column of every recorded post: what Rails' post processor
/// made of `Post#cook`, or `Post#cook` itself for a post it does not
/// process. Returns the posts that differ, with where.
async fn cooked_columns(host: &Host, corpus: &[Value]) -> (usize, Vec<String>) {
    let mut checked = 0;
    let mut details = Vec::new();
    for entry in corpus.iter().filter(|e| e["post"].is_object()) {
        let post = &entry["post"];
        let rails = post["processed"]
            .as_str()
            .or(post["post_cook"].as_str())
            .unwrap();
        let id: i64 = entry["id"].as_str().unwrap()["post-".len()..]
            .parse()
            .unwrap();
        let ours = cooked_column(host, id)
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
        checked += 1;
        if ours != rails {
            details.push(format!(
                "{}\n{}",
                entry["id"],
                first_difference(rails, &ours)
            ));
        }
    }
    eprintln!(
        "{} of {checked} posts get the cooked column Rails writes",
        checked - details.len()
    );
    (checked, details)
}

/// The cooked column of every seeded post.
#[tokio::test]
async fn cooked_column_matches_rails() {
    let db = TestDb::new().await;
    let host = host(&db);
    let corpus = recorded("corpus.json");
    let (checked, details) = cooked_columns(&host, corpus.as_array().unwrap()).await;
    assert!(checked > 20, "{checked} posts");
    assert!(details.is_empty(), "{}", details.join("\n"));
}

/// discourse-affiliate's "can apply codes to post in post processor"
/// (spec/lib/affiliate_processor_spec.rb): a post's link to amazon.com
/// carries the code once the post processor is through, and only while
/// the plugin is on.
#[tokio::test]
async fn affiliate_codes_reach_the_cooked_column() {
    let db = TestDb::new().await;
    let host = host(&db);
    let id: i32 =
        sqlx::query_scalar("SELECT id FROM posts WHERE post_number = 1 ORDER BY id LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE posts SET raw = $2, cook_method = 1 WHERE id = $1")
        .bind(id)
        .bind("this is an www.amazon.com/link?testing yay")
        .execute(&db.pool)
        .await
        .unwrap();
    common::set_setting(&db.pool, "affiliate_amazon_com", 1, "sams-shop").await;
    let off = cooked_column(&host, i64::from(id)).await.unwrap();
    assert!(!off.contains("sams-shop"), "{off}");

    common::set_setting(&db.pool, "affiliate_enabled", 5, "t").await;
    let on = cooked_column(&host, i64::from(id)).await.unwrap();
    assert_eq!(on.matches("sams-shop").count(), 1, "{on}");
    assert!(
        on.contains("href=\"http://www.amazon.com/link?tag=sams-shop\""),
        "{on}"
    );
}

/// chat's spec/integration/post_chat_transcript_spec.rb: a `[chat]`
/// transcript in a post while chat is enabled, text while it is off.
#[tokio::test]
async fn chat_transcripts_cook_as_rails() {
    let db = TestDb::new().await;
    let host = host(&db);
    common::set_setting(&db.pool, "chat_enabled", 5, "f").await;
    let off = cook(
        &host,
        "[chat quote=\"martin;2321;2022-01-25T05:40:39Z\"]\nhi\n[/chat]",
        &MarkdownOptions::default(),
    )
    .await
    .unwrap();
    assert!(!off.contains("chat-transcript"), "{off}");

    common::set_setting(&db.pool, "chat_enabled", 5, "t").await;
    let version = discourse_markdown::emoji::image_version();
    let reactions = format!(
        "<div class=\"chat-transcript\" data-message-id=\"2321\" data-username=\"martin\" data-datetime=\"2022-01-25T05:40:39Z\" data-reactions=\"+1:martin;heart:martin,eviltrout\" data-channel-name=\"Cool Cats Club\" data-channel-id=\"1234\">\n<div class=\"chat-transcript-user\">\n<div class=\"chat-transcript-user-avatar\"></div>\n<div class=\"chat-transcript-username\">\nmartin</div>\n<div class=\"chat-transcript-datetime\">\n<a href=\"/chat/c/-/1234/2321\" title=\"2022-01-25T05:40:39Z\"></a></div>\n<a class=\"chat-transcript-channel\" href=\"/chat/c/-/1234\">\n#Cool Cats Club</a></div>\n<div class=\"chat-transcript-messages\">\n<p>This is a chat message.</p><div class=\"chat-transcript-reactions\">\n<div class=\"chat-transcript-reaction\">\n<img width=\"20\" height=\"20\" src=\"/images/emoji/twitter/+1.png?v={version}\" title=\"+1\" loading=\"lazy\" alt=\"+1\" class=\"emoji\"> 1</div>\n<div class=\"chat-transcript-reaction\">\n<img width=\"20\" height=\"20\" src=\"/images/emoji/twitter/heart.png?v={version}\" title=\"heart\" loading=\"lazy\" alt=\"heart\" class=\"emoji\"> 2</div>\n</div>\n</div>\n</div>"
    );
    let cases = [
        (
            "[chat quote=\"martin;2321;2022-01-25T05:40:39Z\"]\nThis is a chat message.\n[/chat]",
            "<div class=\"chat-transcript\" data-message-id=\"2321\" data-username=\"martin\" data-datetime=\"2022-01-25T05:40:39Z\">\n<div class=\"chat-transcript-user\">\n<div class=\"chat-transcript-user-avatar\"></div>\n<div class=\"chat-transcript-username\">\nmartin</div>\n<div class=\"chat-transcript-datetime\">\n<span title=\"2022-01-25T05:40:39Z\"></span></div>\n</div>\n<div class=\"chat-transcript-messages\">\n<p>This is a chat message.</p></div>\n</div>".to_string(),
        ),
        (
            "[chat quote=\"martin;2321;2022-01-25T05:40:39Z\" channel=\"Cool Cats Club\" channelId=\"1234\" multiQuote=\"true\"]\nThis is a chat message.\n[/chat]",
            "<div class=\"chat-transcript\" data-message-id=\"2321\" data-username=\"martin\" data-datetime=\"2022-01-25T05:40:39Z\" data-channel-name=\"Cool Cats Club\" data-channel-id=\"1234\" data-multiquote=\"true\">\n<div class=\"chat-transcript-meta\">\nOriginally sent in <a href=\"/chat/c/-/1234\">Cool Cats Club</a></div>\n<div class=\"chat-transcript-user\">\n<div class=\"chat-transcript-user-avatar\"></div>\n<div class=\"chat-transcript-username\">\nmartin</div>\n<div class=\"chat-transcript-datetime\">\n<a href=\"/chat/c/-/1234/2321\" title=\"2022-01-25T05:40:39Z\"></a></div>\n</div>\n<div class=\"chat-transcript-messages\">\n<p>This is a chat message.</p></div>\n</div>".to_string(),
        ),
        (
            "[chat quote=\"martin;2321;2022-01-25T05:40:39Z\" channel=\"Cool Cats Club\" channelId=\"1234\" chained=\"true\"]\nThis is a chat message.\n[/chat]",
            "<div class=\"chat-transcript chat-transcript-chained\" data-message-id=\"2321\" data-username=\"martin\" data-datetime=\"2022-01-25T05:40:39Z\" data-chained=\"true\" data-channel-name=\"Cool Cats Club\" data-channel-id=\"1234\">\n<div class=\"chat-transcript-user\">\n<div class=\"chat-transcript-user-avatar\"></div>\n<div class=\"chat-transcript-username\">\nmartin</div>\n<div class=\"chat-transcript-datetime\">\n<a href=\"/chat/c/-/1234/2321\" title=\"2022-01-25T05:40:39Z\"></a></div>\n<a class=\"chat-transcript-channel\" href=\"/chat/c/-/1234\">\n#Cool Cats Club</a></div>\n<div class=\"chat-transcript-messages\">\n<p>This is a chat message.</p></div>\n</div>".to_string(),
        ),
        (
            "[chat quote=\"martin;2321;2022-01-25T05:40:39Z\" channel=\"Cool Cats Club\" channelId=\"1234\" multiQuote=\"true\" noLink=\"true\"]\nThis is a chat message.\n[/chat]",
            "<div class=\"chat-transcript\" data-message-id=\"2321\" data-username=\"martin\" data-datetime=\"2022-01-25T05:40:39Z\" data-channel-name=\"Cool Cats Club\" data-channel-id=\"1234\" data-multiquote=\"true\">\n<div class=\"chat-transcript-meta\">\nOriginally sent in <a href=\"/chat/c/-/1234\">Cool Cats Club</a></div>\n<div class=\"chat-transcript-user\">\n<div class=\"chat-transcript-user-avatar\"></div>\n<div class=\"chat-transcript-username\">\nmartin</div>\n<div class=\"chat-transcript-datetime\">\n<span title=\"2022-01-25T05:40:39Z\"></span></div>\n</div>\n<div class=\"chat-transcript-messages\">\n<p>This is a chat message.</p></div>\n</div>".to_string(),
        ),
        (
            "[chat quote=\"martin;2321;2022-01-25T05:40:39Z\" channel=\"Cool Cats Club\" channelId=\"1234\" reactions=\"+1:martin;heart:martin,eviltrout\"]\nThis is a chat message.\n[/chat]",
            reactions,
        ),
        // Without its time the rule declines and the tag stays text (the
        // typographer curling its quotes).
        (
            "[chat quote=\"martin;2321\"]\nhi\n[/chat]",
            "<p>[chat quote=“martin;2321”]<br>\nhi<br>\n[/chat]</p>".to_string(),
        ),
    ];
    for (raw, rails) in &cases {
        let ours = cook(&host, raw, &MarkdownOptions::default()).await.unwrap();
        assert_eq!(&ours, rails, "{raw}");
    }
}
