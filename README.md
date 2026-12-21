# discourse-rs

A Rust port of [Discourse](https://github.com/discourse/discourse), aiming
for feature parity: same database, same JSON API. The backend comes first;
the browser client is to be Rust too rather than Ember (ROADMAP.md,
milestone 4.5), and keeping Rails' API means Discourse's own clients
still work against it.

The pre-rewrite Actix/Diesel version is tagged `v20260610.0.1`.

The port serving Discourse's seed data (the parity fixtures, no Rails or
Ember running), desktop and mobile:

| | |
|---|---|
| ![The latest list](docs/screenshots/latest.png) | ![A topic](docs/screenshots/topic.png) |
| ![The categories page](docs/screenshots/categories.png) | ![The composer, logged in](docs/screenshots/composer.png) |

<img src="docs/screenshots/latest-mobile.png" alt="The latest list on a phone" width="300">

## Principles

- **Discourse owns the schema.** `vendor/discourse/` holds files copied
  verbatim from a pinned Discourse commit (`vendor/discourse/DISCOURSE_REF`):
  `db/structure.sql`, `config/site_settings.yml`, `server.en.yml` and the base colors.
  discourse-rs has no migrations and refuses to start against a database
  missing any of them.
- **Parity is measured, not claimed.** Every ported endpoint gets a case in
  `parity/cases`, diffed against real Discourse responses.
- **Port behavior from the Rails source**, citing the file it came from, and
  port the matching request specs as tests.

## Stack

axum, tokio, sqlx (Postgres 18 + pgvector), clap, serde.

## Source layout

Group feature code under its own `src/<feature>/` module as it is
reorganized. `src/composer/` keeps the member's data loading (`load.rs`),
markup (`view.rs`) and preview endpoints (`preview.rs`) together;
`src/routes/mod.rs` wires the endpoints and `src/html.rs` consumes the
rendered composer. Posting and draft persistence remain in their existing
modules. `src/posting/` and `src/plugins/chat/` are other established
feature directories.

`src/admin/` contains administration data loading, views and shared UI
helpers. Its `routes/` directory holds the admin HTTP handlers;
`src/routes/mod.rs` registers them through `admin::` alongside the other
endpoints. Admin module filenames omit the redundant `admin_` prefix.

Keep module moves separate from behavior changes and retain the existing
integration and browser tests. The remaining flat modules can move one
feature at a time. Admin subfeatures can be grouped further within their
directory as they grow; categories and review remain candidates for the
next feature moves.

## Setup

```bash
nix-shell          # toolchain, Postgres on port 5442, DATABASE_URL/TEST_DATABASE_URL
db_start
make db-load       # schema + seeds -> discourse_rs_development (FORCE=1 to replace)
make db-test       # schema + seeds -> discourse_rs_test (template for tests)
make emoji-assets  # pinned emoji image sets -> public/images/emoji
make ai-tokenizers # optional: discourse-ai's large tokenizer vocabularies -> ai-tokenizers/
cargo run          # http://127.0.0.1:8080  (BIND_ADDR to change)
make test          # cargo nextest run: test binaries side by side
```

`seed/fresh_install.sql` is a data snapshot of a freshly provisioned Discourse (a
dv agent at the vendored commit), taken with `make snapshot-dv AGENT=<name>`.
It is the database the parity golden files were recorded from, so tests and
recordings see the same data. Browsing the reference changes its database
(Ember saves drafts and read timings as you go), so put it back first with
`make reset-reference AGENT=<name>` before recording. Its test users
(`admin`, `user0`..`user3`, password `password`), keys and topics are
public: it is for tests only.

`seed/clean_install.sql` is what a production install has after `rake
db:migrate` (the migrations, then db:seed) and nothing else: the system
and discobot users, groups, the four seeded categories, badges, the
welcome, guidelines and admin guide topics, themes and color schemes.
`make snapshot-clean AGENT=<name>` takes it from a scratch database
inside a dv agent at the vendored commit, leaving out what db:seed derives
from the site or makes at random (the VAPID keys, push_api_secret_key, the
system users' passwords and email tokens, notification_email, the login
hint). `discourse-rs setup` loads it and makes those (Deploying, below).

Configuration mirrors Discourse: `RAILS_ENV` (default development, as in
Rails) changes URL generation the same way, and every `DISCOURSE_*` env var is
a GlobalSetting, shadowing the site setting of the same name
(`DISCOURSE_HOSTNAME`, `DISCOURSE_CDN_URL`, `DISCOURSE_TITLE`, ...).

Uploads and backups can live in any S3-compatible object store (AWS, R2,
B2, MinIO, Wasabi, Spaces, Garage), configured as in Discourse: the
`enable_s3_uploads`, `s3_upload_bucket`, `s3_endpoint`, `s3_region`,
`s3_access_key_id`, `s3_secret_access_key`, `s3_cdn_url`,
`backup_location` and `s3_backup_bucket` site settings, or the
`DISCOURSE_S3_*` globals. Requests address the bucket in the host, or in
the path for an IP endpoint; `DISCOURSE_S3_FORCE_PATH_STYLE=true` (the
port's own, Rails has none) asks for the path for any endpoint.

To run against a real Discourse database, point `DATABASE_URL` at it. Extra
migrations (newer Discourse, third-party plugins) are logged and tolerated.

Tests clone the `discourse_rs_test` template into a private database per test,
so they can write freely and run in parallel.

## Browser tests

`make browser-test` runs the Playwright specs in `tests/browser/`, the only
tests that execute `static/js`. scripts/browser-test builds the server,
clones `discourse_rs_test` as tests do (named `<template>_<pid>_0`, so
`scripts/drop-stale-test-dbs` sweeps a copy a killed run leaves),
applies `tests/browser/setup.sql`, boots the server on it on a free port
with the job worker, runs the specs and then stops that server and drops
that copy, also on a failure or an interrupt. Playwright's runner and
Chromium come from nixpkgs (`nix/playwright.nix`, in shell.nix and the
flake's `browser-test` shell): nothing is installed at test time and no
spec reaches the network. `BROWSER_ARGS` go to `playwright test`
(`make browser-test BROWSER_ARGS="-g drawer --headed"`), `KEEP=1` keeps
the scratch directory with the server log, and a failure's trace and
screenshot land in `tmp/browser-test-results/`. It is not part of `make
lint`; CI runs it as the `browser` job.

Specs drive the app as a member does and assert what changes: the DOM,
what arrives over the message bus in a second session (`session()` in
`tests/browser/helpers.js`), the rows written (`sql()`); any uncaught page
error fails the test. A script whose server side is hard to reach is
driven over a fixture page answered by `page.route`
(`chat-pane-fixture.spec.js`). A branch that changes `static/js` adds or
changes a spec for it.

## Vendoring

```bash
make vendor-discourse DISCOURSE=~/discourse/discourse [REF=<sha>]
```

Copies the files as committed at REF (default HEAD), so uncommitted local
changes never leak in: the schema, core's settings and locales, and the
bundled plugins' settings and their client and server locales. Re-snapshot the
seed from an agent at the same commit, record what Ruby computes for the
site settings (`scripts/record-setting-enums <agent>`: enum values,
choices, settings plugins register from Ruby) and reload the databases
afterwards.

Each bump records on a new reference agent named for its date
(`rs-parity-YYYYMMDD`). Once the bump merges, remove the previous one with
`dv remove rs-parity-<old date>`: only the newest matches the vendored
commit, and each old one keeps about 2 GB. Leave off `--image`, since the
agents share the `ai_agent` image.

Bump to upstream main weekly: the nix shell warns once the vendored
commit is over seven days old. A seven-week gap (bf55a44 to 9daeae2a745)
left 150 write cases not_yet across 21 causes, too many to review in one
round. `scripts/bump-discourse <agent>` does the mechanical part in one
command: after checking the reference agent runs the commit to vendor, it
vendors it, re-snapshots both seeds, runs every recorder, re-records the
write cases one area per run (a case that raises on Rails is dropped, its
area retried and the case listed) and the goldens, and prints what failed
and what changed. Each step logs to `tmp/bump-discourse/<commit>/`;
`--resume` skips what a run already finished and `--dry-run` prints the
steps. Creating the new reference agent stays by hand (`--help` lists the
steps), as does porting what broke or marking it not_yet with its commit.

## Parity

How far from parity the port is, by area, is in `parity/GAP.md`: refusals
(`Unsupported`), write and golden case markers, and the request-spec
inventory (`parity/SPEC_COVERAGE.md`) against Rails' request specs.
Regenerate it with `scripts/parity-gap` (no server or database; reads the
Rails specs from a Discourse clone at `$DISCOURSE_GIT`, default
`~/discourse/discourse`) and commit the diff.

Writes are measured separately. Each case is
`parity/writes/<area>/<name>.case.json`: the user, the requests, optional
settings, setup rows and jobs to run. `scripts/record-writes <agent>` runs
the cases on the reference inside a rolled-back transaction and records
responses, row changes and enqueued jobs into `<name>.json` beside each,
stamped with the case, the seed and the Discourse commit it was recorded
from; it records only the new or stale ones unless given a regex over
`area/name` or `--all`. `tests/writes.rs` makes every case a test,
`<area>::<name>`, replayed on its own copy of the seed: run one area with
`cargo nextest run --profile parity -E 'test(/^drafts::/)'`. Use nextest, not
`cargo test --test writes`: the replay pins a process-wide clock per case, so
cases sharing one process as threads race and fail on times and token
rotation. A case the port
does not match yet carries `"not_yet": "<why>"`; it passes while it differs
and fails once it matches, so the marker comes off.
A case with `run_jobs` also runs those of its enqueued jobs (on Rails inside
the same transaction, here through the job queue), so a job's writes and
the jobs it enqueues in turn are measured the same way.
A case can turn settings on (`settings`, set with `SiteSetting.set` inside
the transaction) and add fixture rows (`setup`, SQL run on both sides
before the snapshot), as the reply-by-email cases do for their reply key.
A request can carry `travel` (seconds): the clock moves on that far before
it (Rails' `travel`, which also stops it there; the replay shifts both of
its clocks), for what expires, such as a fresh login's trust or an emailed
code.
`ignore` lists JSON pointers into the recording (`*` for any key or index)
left out on both sides, for what Rails leaves to chance, such as a topic's
random suggested topics.
Order is compared wherever Rails decides it. Where it does not, the case
says so: `unordered_responses` lists pointers to arrays built by a query
without ORDER BY (compared sorted by `id`, else the whole item), or
`{"path", "ties"}` for one ordered by those keys only (ties in any order;
with `"cut": true` a LIMIT cuts through the last run of ties, which then
compares by its tie keys only);
an index into such an array in a later request's `{{...}}` names the item
Rails had there. `unordered` (`{table: [columns]}`) is for rows Rails
inserts in an order it leaves to the database: they compare without those
columns, and the values the columns took as a sorted list. The rows of
`changes` are compared as a multiset (by identity, then whole row) in every
case: what a write did is in the rows, not in the order a scan reads them
back. These keys and `ignore` are read from the case file, not the
recording, so adding one needs no new recording. Each needs the Rails
source showing the missing ORDER BY.
A page case can set `cookies` (put in the jar after the login, such as the
interface color selector's `forced_color_mode`) and compare only what its
`extract` regexes capture from the HTML, a line a match with the groups
joined by `|`, so the two sides' differing markup and URLs are left out
(the head's color scheme tags in `color_modes/`).
A case with `s3` runs on an S3-compatible server (MinIO, from shell.nix):
its settings point the site at `http://minio.localhost:9122`, its
`buckets` start empty, its `objects` (`"bucket/key": fixture`) are put
first, and the objects left in the buckets (keys, sizes, etags, served
headers; with `lifecycle`, the buckets' expiry rules) are compared too.
`scripts/record-writes` starts MinIO inside the reference agent for the
recording (`scripts/s3-test-server`); the replay starts one per case and
skips the case, saying so, when MinIO is not installed.

Incoming mail has two corpora of its own: the email_reply_trimmer gem's
tests (`parity/email_reply_trimmer`, `tests/reply_trimmer.rs`), and sample
emails with what Rails parses from them and what Email::Cleaner stores
(`parity/incoming_mail`, recorded by `scripts/record-incoming-mail <agent>`,
compared by `tests/incoming_mail.rs`). HtmlToMarkdown is measured on the HTML
in Discourse's own spec plus samples (`parity/html_to_markdown`, recorded by
`scripts/record-html-to-markdown <agent>`, `tests/html_to_markdown.rs`).

Outgoing mail goes over SMTP as configured by the `DISCOURSE_SMTP_*`
settings Discourse uses (address, port, user name, password, authentication
plain/login, STARTTLS or forced TLS, certificate verification, HELO domain).
Without an address Rails falls back to sendmail; that is refused, and the
job fails with the reason. Captured messages are compared with what Rails
rendered (`run_jobs` cases ending in `_email`).

Background jobs run from `discourse_rs.jobs` in Postgres: a worker runs
beside the web server unless `DISCOURSE_RS_JOBS=off`. A job kind that is
not ported fails at once and keeps the reason in `last_error`.

`parity/cases` lists requests, one per line:

```
GET /latest.json ignore=/topic_list/topics/*/bumped_at
```

`ignore` takes JSON pointers (`*` matches any element or key) for fields that
legitimately differ between runs. `unordered` takes pointers to arrays Rails
builds from a query without ORDER BY, compared sorted by `id` (else the whole
item) since their order is the database's heap or plan order, which no
template state lines up. JSON is compared structurally; status and media type
must match.

`not_yet=<commit>,<commit>` marks a case whose difference is a Discourse change
the port lacks, the commits that made it named (their reason in a comment
above the line, as the options take no spaces). As with a write case's
`not_yet`, the golden replay (`tests/parity.rs`) expects such a case to differ
and fails once it matches, so the mark comes off when the port catches up:

```
GET /site.json not_yet=0a264785d1d
```

```bash
make parity RAILS_URL=http://127.0.0.1:3000   # live: Rails vs discourse-rs
make parity-record RAILS_URL=...              # save Rails responses to parity/golden/
make parity-check                             # running discourse-rs vs golden
```

`cargo test` also replays every golden file against the in-process router
(`tests/parity.rs`) on the snapshot database with the recorded environment,
with the clock pinned to the golden's `recorded_at` (the port's
`clock::now()` and the database's `now()`), so edit windows and "recent"
lists answer as they did when Rails was recorded.

Recording workflow: create a fresh dv agent on host port 3042 (the
recordings' DISCOURSE_PORT), check out the commit to vendor detached (its
Discourse.git_branch is then "unknown", as recorded), migrate, dump its
discourse_development before Rails first starts and run
`scripts/build-reference <agent> <dump>`: it restores the dump with the
en_US.UTF-8 collation (dv's PostgreSQL 18 images default to C.UTF-8;
scripts/snapshot-dv checks), runs the scheduler's first run
(scripts/fixtures/first_pass.rb) and scripts/fixtures/topics.rb,
messages.rb, bookmarks.rb and reference_state.rb with no Sidekiq, the
jobs each pass enqueues one at a time after it
(scripts/fixtures/drain_jobs.rb), so the ids do not depend on Sidekiq's
timing, then `scripts/reference-env
<agent>` (no Sidekiq or scheduler, so its database only changes when a
recording changes it; see `parity/reference.env`). Then vendor its commit, snapshot its database, write its env to
`parity/environment`, then `make parity-record`.
Live comparison needs both sides on the same database and configuration:
run discourse-rs against a `make db-load` of the snapshot with
`env $(grep -v ^# parity/environment) cargo run`.
## Screenshots

`scripts/parity-screenshots <our-url> [<out-dir>]` screenshots each page in
`parity/screens/pages` (optionally logged in) on the reference and the port,
diffs them pixel by pixel and writes `index.html`, worst first, with
`summary.json`. The report goes to `parity/screens/out/` (gitignored, replaced
each run) unless an out-dir is given. The port runs on a db-load of the snapshot with the
reference's environment and `DISCOURSE_SRC` for the stock images; the script
header has the commands. It is a report: diffs fail the run only with
`--fail-above PCT`. `--summary parity/screens/summary.json` refreshes the committed
baseline: each page's score, statuses and sizes, a page a line, so a diff
shows which pages moved. Logging in on the reference saves drafts and timings, so
`make reset-reference` before the next recording. Before capturing, the
script applies `parity/screens/settings` to the reference: it turns off the
bundled plugins Discourse enables by default whose UI isn't ported yet (chat,
reactions, solved, presence, templates), so the scores measure what is; and
runs `parity/screens/setup.sql` on both databases (`--setup`) for fixture rows
the seed lacks, such as a voting category.
A page taller than `--max-height` (30000px) is captured to that height and
noted on its row, as a whole capture can pass PIL's decompression bomb limit.
`scripts/ui-compare [--as USER] <reference-url> <our-url> <out-dir> [selector...]`
screenshots one page on each side and prints the selectors' boxes and computed
styles where they differ; `--as` logs in on both sides first.

## Bench

`make bench TARGETS="rs=URL rails=URL"` and `make bench-startup` compare the
port with a Discourse serving the same backup; BENCH.md keeps the runs and the
caveats (production-mode reference, Rails' anonymous cache, search rate limits).


## Ported

What comes next, and in what order, is in [ROADMAP.md](ROADMAP.md).

| Route | Discourse source | Notes |
|---|---|---|
| `GET /srv/status` | `forums_controller.rb` | |
| `GET /site/basic-info` | `site_controller.rb#basic_info` | S3 upload CDN not supported (explicit 500) |
| `GET /site` | `site_controller.rb#site`, `Site.json_for`, `SiteSerializer`, `SiteCategorySerializer` | anonymous and logged-in (groups by visibility, permission and can_edit on categories, staff and admin keys); plugin-added keys not yet (see `parity/cases`) |
| `GET /site/banner`, the banner atop pages | `site_controller.rb#banner`, `ApplicationLayoutPreloader#banner_json`, `Topic#banner`, `Topic#make_banner!` and `#remove_banner!` (`/site/banner`), `DiscourseBanner`, `instance-initializers/banner.js`, `User#dismissBanner` | the first banner topic's first post, key and url (nothing for a read restricted category, or a visitor while login is required), preloaded on every page and drawn where Ember draws it (the discovery layout, the tags index, the topic while its first post is loaded) with the staff edit link; dismissed through the member's `dismissed_banner_key` or a visitor's localStorage; the `/site/banner` messages draw it or take it away live, visitors included; measured against Rails (parity/writes/site_banner). Refused: a translated banner (content localization) |
| `GET /latest` | `list_controller.rb#latest`, `TopicQuery#list_latest`, `TopicListSerializer`, `TopicListItemSerializer` | anonymous and logged-in (`topic_users` keys, muted topics/categories/tags, cleared pins, secure categories, unlisted topics for staff); `page`, `per_page`, `order`, `ascending`; plugin keys not yet |
| `GET /` | `config/routes.rb` (root routes), `lib/homepage_constraint.rb`, `lib/homepage_helper.rb`, `UserOption#homepage` | the current homepage's page, HTML or JSON: a member's homepage_id, SiteSetting.homepage, the anonymous homepage, each homepage list or categories#index; login required's 403 for JSON; measured against Rails. Refused: a theme's custom homepage, finish_installation while has_login_hint, formats other than json and html |
| `GET /t/:slug/:id(/:post_number)` | `topics_controller.rb#show`, `TopicView`, `TopicViewSerializer`, `PostSerializer` | anonymous and logged-in (read state, bookmarks, `can_*` on the topic and posts, `actions_summary` with `can_act`, notices), private messages for participants (related and suggested messages, allowed users and groups); deleted replies for staff and ignored users refused; slug and page redirects, 404 JSON; suggested topics deterministic (Rails randomizes); plugin keys not yet |
| `GET /c/:slug_path/:id(/l/latest)` | `list_controller.rb#category_default`, `#category_latest` | anonymous and logged-in, every list filter (`/l/unread`, `/l/new`, ...), restricted categories for members; subcategory scoping, `/none`, `/l/top`, `/l/hot`, category pins and sort, slug redirects |
| `GET /top`, `GET /hot` | `list_controller.rb#top`, `#hot`, `TopicQuery#list_top_for`, `#list_hot` | anonymous and logged-in; period selection (`best_period_for`), `/top/:period` redirects |
| `GET /unread`, `/new`, `/unseen`, `/read`, `/posted`, `/bookmarks` (+ `.json`, `/c/.../l/<filter>`) | `list_controller.rb`, `TopicQuery#list_unread`, `#list_new` (unified new), `#list_unseen`, `#list_read`, `#list_posted`, `#list_bookmarks` | logged in only (anonymous: JSON 403, HTML 404); `enable_unified_new` with its group gate; `subset=` not ported |
| `GET /notifications(.json)` | `notifications_controller.rb#index`, `Notification.prioritized_list`, `NotificationSerializer` | logged in only; `recent` (with the `seen_notification_id` bump unless `silent`), paged with `filter`/`limit`/`offset`, `filter_by_types`, admins' `username`; the accessible-topic and disabled-badge filters, the user's DiscourseConnect `external_id`; `populate_acting_user` settings and pending reviewables not ported |
| `GET /u/:username/bookmarks(.json)`, `GET /u/:username/user-menu-bookmarks(.json)` | `users_controller.rb#bookmarks`, `#user_menu_bookmarks`, `BookmarkQuery`, `PostBookmarkable`, `TopicBookmarkable`, `UserBookmarkListSerializer` | the owner and admins; post and topic bookmarks as the viewer may see them (secure categories, the owner's private messages, whispers, hidden first posts), pinned and reminder ordering, `q`, `page`, `limit`; the user menu's unread reminder notifications with the bookmarks they are not about; the `.ics` feed, plugin bookmarkables (chat messages) and `lazy_load_categories` not ported |
| `GET /topics/private-messages{,-sent,-archive,-unread,-new,-warnings}/:username(.json)`, `GET /topics/private-messages-group/:username/:group(/archive,/new,/unread).json` | `list_controller.rb#private_messages*`, `TopicQuery::PrivateMessageLists` | logged in only; the mailbox owner vs the viewer (admins read any inbox), `message_route`'s 403/404s, participants and allowed users on items; `publish_read_state` groups and tag lists not ported |
| `GET /categories` | `categories_controller.rb#index`, `CategoryList`, `CategoryDetailedSerializer` | anonymous and logged-in (secure categories, permission, can_edit, muted topics, cleared pins); featured topics; no pagination, parent, tag filter or `subcategory_list` yet |
| `GET /tag/:name`, `GET /tag/:slug/:id(/l/:filter)`, `GET /tags/c/:slug_path/:id(/none)/:tag` | `tags_controller.rb#show_*`, `TopicQuery#filter_by_tags`, `TagSerializer`, `DiscourseTagging.visible_tags` | anonymous and logged-in (the viewer's tag groups and categories); `tags[]` intersections, synonyms, tag-group and category visibility, canonical redirects; `tags_listed_by_group` not ported |
| `GET /tags` | `tags_controller.rb#index` | anonymous and logged-in (staff counts, admins see unused tags, `pm_count`); `tags_listed_by_group` off |
| any route, `login_required` on | `application_controller.rb#redirect_to_login_if_required` | JSON 403 `not_logged_in` (topics add extras), HTML 302 to `/login` with `destination_url` cookie, `/` and `/login` render a login page; `/srv/status`, `/site/basic-info` and static files stay open; `auth_immediately` sends readers to DiscourseConnect (the url kept in the server session) or to the only external login |
| `GET /search(.json)?q=&page=`, `GET /search/query(.json)?term=&type_filter=` | `search_controller.rb#show`, `#query`, `lib/search.rb`, `GroupedSearchResults`, `SearchLog` | anonymous and logged-in (secure categories, whispers, per-user topic keys on `/search.json`, the log keyed by user); plain words and quoted phrases, relevance ranking with category priority and closed/archived penalties, per-topic aggregation, blurbs, user/category/tag/group facets, search log with the 5 s per-IP fold; advanced syntax (`in:`, `status:`, `category:`, `#`, `@`, `order:`, ...), search contexts, `search_for_id`, rate limits and pg headlines not ported |
| `GET /u/:username(.json)` (+ `/summary`, `/activity`, `/badges`...), `GET /user_actions.json` | `users_controller.rb#show`, `#summary`, `posts_controller.rb#user_posts_feed` (`/activity.json`), `UserSerializer`, `HiddenProfileSerializer`, `UserSummary`, `UserAction.stream` | every viewer: mute/ignore/PM flags and visible groups for other members, the private block (emails, 2FA, notification buckets, auth tokens, preferences as `user_option`) for the user themself and staff, the badge post side-load for admins; badges side-loads, profile view tracking, hidden-profile rules; the user status (UserStatusMixin, the badges' users too, parity/writes/user_status); suspended/silenced users, bios, featured topics, `include_post_count_for`, `/card.json` not ported |
| `GET /robots.txt`, `GET /robots-builder.json` | `robots_txt_controller.rb` | allowed/blocked crawler agents, `allow_index_in_robots_txt`, `overridden_robots_txt`, the Sitemap line |
| `GET /sitemap.xml`, `/sitemap_:n.xml`, `/sitemap_recent.xml`, `/news.xml` | `sitemap_controller.rb`, `Sitemap` | the index regenerates the `sitemaps` rows the hourly job would; recent/news touch theirs |
| `POST /session`, `DELETE /session/:username`, `GET /session/csrf`, `GET /session/current`, `POST /login` | `session_controller.rb`, `Auth::DefaultCurrentUserProvider`, `UserAuthToken`, `CurrentUserSerializer` | local logins (PBKDF2), Rails-compatible encrypted `_t` and `_forum_session` cookies (same `secret_key_base` keeps sessions across a cutover), CSRF tokens, token rotation and expiry, logout, last-seen tracking; 2FA users get Rails' failure payload, a DiscourseConnect provider request answered after the login, logout with a provider's return url; rate limits, screened IPs, suspended-user messages not ported |
| `GET /guidelines`, `/faq`, `/rules`, `/conduct`, `/tos`, `/privacy` (also `.html`, `.json`) | `static_controller.rb#show`, `static/show.html.erb`, `ConfigurableUrls`, `Discourse.tos_url`, the faq, guidelines, conduct, rules, tos and privacy routes and `templates/faq.gjs`, `tos.gjs`, `WatchRead` | the login wall for the guidelines, `rename_faq_to_guidelines` (per user) sending `/faq`, `/rules` and `/conduct` to `/guidelines`, `faq_url`, `tos_url` and `privacy_policy_url` sending their page elsewhere, the topic `guidelines_topic_id`, `tos_topic_id` or `privacy_topic_id` names (not found without one), the XHR fragment byte for byte, the Ember page around it with its title, body class and sidebar link, `POST /u/read-faq` once a member scrolls to the end; tests/static_pages.rs, parity/writes/static. Refused: plugin static pages, translated posts, a page load of the `.html` / `.json` paths |
| `GET /session/sso`, `GET /session/sso_login`, `GET /session/sso_provider`, `POST /admin/users/sync_sso`, `DELETE /admin/users/:id/sso_record`, `GET /u/:username/sso-email`, `/sso-payload`, `GET /u/by-external/:external_id` | `session_controller.rb#sso`, `#sso_login`, `#sso_provider`, `DiscourseConnect`, `DiscourseConnectProvider`, `SecondFactor::Actions::DiscourseConnectProvider`, `admin/users_controller.rb#sync_sso`, `#sso_record`, `users_controller.rb#check_sso_email`, `#check_sso_payload`, `#show` | DiscourseConnect as the consumer (the signed nonce in the server session or the cache, the user found by record or email or created with their record, the email, username, name, bio, website, location, custom fields and groups the payload brings, avatar and background jobs, activation, approval, return paths) and as the provider (secrets by domain, claims, `prompt=none`, logout, a login first, the 2FA confirmation); external ids on the current user, notifications, web hook payloads and API requests (`Api-User-External-Id`), admins setting them through `PUT /u`; the error pages; measured against Rails. Refused: invites through DiscourseConnect (192), suspended users, unstaging a staged user |
| `GET`/`POST /auth/:provider`, `/auth/:provider/callback`, `/auth/:provider/initiate`, `/auth/failure`, `POST /auth/discourse_id/revoke`, `GET`/`POST /associate/:token`, `POST /u/:username/preferences/revoke-account` | `Middleware::OmniauthBypassMiddleware`, OmniAuth's OAuth2 strategy, `users/omniauth_callbacks_controller.rb`, `users/associate_accounts_controller.rb`, `Auth::ManagedAuthenticator`, `Auth::Result`, discourse-oauth2-basic, discourse-openid-connect, `Auth::GithubAuthenticator`, `Auth::GoogleOAuth2Authenticator`, `Auth::FacebookAuthenticator`, `Auth::DiscordAuthenticator`, `Auth::LinkedInOidcAuthenticator`, `Auth::DiscourseIdAuthenticator`, discourse-microsoft-auth, discourse-login-with-amazon, discourse-apple-auth, discourse-lti, discourse-patreon (its login), `Auth::TwitterAuthenticator`, omniauth-twitter, omniauth-oauth, the oauth gem, omniauth-github, omniauth-google-oauth2, omniauth-facebook | logins through OAuth2 and OpenID Connect providers: the request phase (POST with the CSRF token, GET where interaction isn't required, the confirmation page, the origin), the callback (state, PKCE, the code exchanged as Faraday sends it, oauth2-basic's user JSON paths, groups and user fields, OIDC's discovery, ID token claims, nonce and userinfo, GitHub's verified secondary emails, Google's hosted domain and groups through a service account, Facebook's app secret proof, Discord's trusted guilds, LinkedIn, Discourse ID, Microsoft and Amazon; Twitter's OAuth 1.0a request token, signed requests and verify_credentials), a provider's description and location on the profile, accounts found by uid or verified email, the authentication_data cookie, logging on, overrides, failures; connecting and revoking accounts, the account tab's list, the login page's buttons, OIDC's RP-initiated logout; measured against Rails and against a provider served by the tests. Sign in with Apple (the ES256 client secret, the form_post sent back as a GET, the ID token against Apple's cached keys), LTI 1.3 launches (initiate, the same-site resubmit page, the RS256 ID token, state and nonce, the invite link and the reconnect of a logged in user), Patreon (both API versions, the creator's tokens kept). Also: an expired token refreshed, the admin IP allowlist, a suspended user's message, an email the user can't take failing with its validation message, groups linked to the provider's groups joined and left with their logs, the associate page leading to the account tab's confirmation, Discourse ID's signed revoke ending the user's sessions. Refused: Patreon's reward groups for a new patron, an LTI token with several audiences (a NoMethodError upstream), a Google id_token or JSON body handed to the callback, Facebook's signed request cookie, invite-only sites |
| `POST /posts(.json)`, `PUT /posts/:id(.json)`, `GET /posts/:id/revisions/:n(.json)`, `GET /posts/:id/revisions/latest(.json)` | `posts_controller.rb#create`, `#update`, `#revisions`, `#latest_revision`, `NewPostManager`, `PostCreator`, `TopicCreator`, `PostRevisor`, `PostValidator`, `SearchIndexer`, `TopicLink.extract_from`, `PostRevisionSerializer`, `DiscourseDiff` | replies and regular topics by trust level 1+ and staff, edits of the raw and edit reason (within the editing grace period folded into the current revision, the original kept as Rails keeps it in Redis), a first post's title and category with the post's own fields or alone (ensure_can_edit_topic, the category check), bypass_bump, revision diffs; every table write measured against Rails (`tests/writes.rs`). Private messages: new ones to users (target_recipients) and replies in them, with their allowed users, watching, user actions and the private_message notification and email. Watched words: blocked ones refused (`NewPostManager#perform` and `PostValidator`), censored in titles, require approval and silence words queueing, flag words flagged by the system user in `ProcessPost`. Refused: new users (TL0), image_sizes on an edit, a post's locale changing, group messages and messages to email addresses, tags, quotes, uploads, oneboxes, unicode emoji in titles, hidden revisions. Links to topics are stored with their target and the reflection in the linked topic. Jobs (notifications, post processing) are not run |
| Admin API keys (`Api-Key` with `Api-Username` or `Api-User-Id`), `/admin/api/keys` (index, scopes, show, create, update, destroy, revoke, undo-revoke) | `Auth::DefaultCurrentUserProvider#lookup_api_user`, `ApiKey#request_allowed?`, `ApiKeyScope`, `RouteMatcher`, `admin/api_controller.rb`, `StaffActionLogger#log_api_key*` | the key's user or the one named, allowed IPs, revoked keys, `last_used_at`, no CSRF check, no draft advance or first-post checks on posts; granular scopes for every mapping core and the bundled plugins have, matched against Rails' route table with their allowed parameters (vendor/discourse/config/api_key_scopes.json, scripts/record-api-key-scopes); creating global, user, read-only and granular keys with their staff logs; measured against Rails. Refused: keys in query parameters, external ids, scopes on routes behind home page, permalink or markdown constraints; the API post memoizer is not ported |
| User API keys (`User-Api-Key`), `GET /user-api-key/new`, `POST /user-api-key`, `GET`/`POST /user-api-key/otp`, `GET`/`POST /session/otp/:token`, the device flow (`POST /user-api-key/device`, `/device/poll`, `/device/authorize`, `/device/deny`, `GET`/`POST /user-api-key/activate`), `POST /user-api-key/revoke`, `/undo-revoke`, `GET`/`POST /user-api-key-client` | `Auth::DefaultCurrentUserProvider#current_user`, `UserApiKey`, `UserApiKeyScope`, `user_api_keys_controller.rb`, `user_api_key_clients_controller.rb`, `UserSerializer#user_api_keys` | the active key's user, the per-minute and per-day limiters, scopes by route (read, write, notifications, session_info, user_status, message_bus, the self-revoke matcher), `last_used_at` and a new client for a new `User-Api-Client-Id`, no CSRF check; the private key listing; the authorization (scopes, registered clients, auth redirects with wildcards, expiry, the payload encrypted with PKCS#1 or OAEP, one-time passwords) as JSON and as the port's own pages; the three cleanup jobs; measured against Rails. Refused: a user key with an auth cookie or an admin key, keys in query parameters, the bookmarks calendar feed |
| `POST /post_actions(.json)`, `DELETE /post_actions/:id(.json)` (likes and flags) | `post_actions_controller.rb`, `PostActionCreator`, `PostActionDestroyer`, `PostAction#update_counters`, `ReviewableFlaggedPost`, `Reviewable#add_score`, `ReviewableScore`, `SpamRule::AutoSilence`, `UserActionManager`, `PostActionNotifier`, `GivenDailyLike` | like and unlike, reviving an undone like; the post's like count and score, the topic's like count, the liker's topic user, likes given and received, daily likes, LIKE and WAS_LIKED actions, the liked notification (frequency rules, removed on unlike); answered as `render_post_json`; measured against Rails. Flags (off topic, inappropriate, spam): the post action and the post's count, the ReviewableFlaggedPost with its created history and the flag's score (trust level, accuracy bonus), the topic's reviewable score, notify_reviewable; a post already in review takes the new score on its reviewable, reopening a reviewed one (its score recalculated, a transitioned history) unless cannot_flag_again? refuses; the auto close, auto hide and auto silence thresholds are checked. Refused: likes in messages, liked notifications that would consolidate or be rebuilt from other likers, unliking as staff; flags that send a message (notify user, notify moderators, illegal), queueing for review as staff, flagging topics, flags in messages, undoing flags, and the thresholds when reached for closing the topic, hiding on a trusted spam flag and silencing (hiding past the threshold and staff taking action, which agrees with the flags, are ported); the action rate limits and badge queue are not ported |
| `GET /review.json` | `reviewables_controller.rb#index`, `Reviewable.list_for`, `ReviewableFlaggedPostSerializer`, `ReviewableScoreSerializer`, `ReviewableBundledActionSerializer`, `ReviewableActionSerializer`, `FlaggedUserSerializer`, `ListableTopicSerializer` | admins (others 403, moderators refused); flagged posts by `status`, `type`, `topic_id`, `category_id`, `username`, `flagged_by`, `reviewed_by`, `claimed_by`, `score_type`, `priority`, `sort_order` and `offset` (10 a page, the `load_more_reviewables` link); side-loaded users (flagged authors with their counts, the flagger with custom fields, scorers and history authors), topics, scores with their score types, the agree and disagree bundles with their actions, notes (oldest first, their authors embedded), histories, the topic's claim (automatic claims alone while claiming is off, the claimer side-loaded); meta with the score types and counts; measured against Rails. Refused: other reviewable types, the `ids`, date and additional filters, score reasons and conversations, penalized authors, posts the user deleted, potential spam and illegal content, system users, content localization, `GET /review` (HTML) |
| `PUT /review/:reviewable_id/perform/:action_id` | `reviewables_controller.rb#perform`, `Reviewable#perform`, `ReviewableFlaggedPost`, `Post#hide!`, `ReviewablePerformResultSerializer` | staff acting on a pending flagged post: agree and keep, agree and hide (hidden with the reason, the author's post count, the post_hidden system message job, the topic's bumped_at), disagree (the post's flag counts zeroed), ignore; the version check (409), the flags agreed, disagreed or deferred, the claim check (must_claim, user_claimed), the topic's manual claim released at the transition, the transition with its history, the scores settled, the flaggers' flag stats, notify_reviewable; answered with the result and the staff reviewable counts; measured against Rails. Refused: other reviewable types, deleted or hidden posts (restoring, unhiding), deleting, editing, penalties and user deletion from the queue, group reviewables, category group moderation |
| `POST /reviewable_claimed_topics`, `DELETE /reviewable_claimed_topics/:id` | `reviewable_claimed_topics_controller.rb`, `ReviewableClaimedTopic`, `can_claim_reviewable_topic?` | staff claiming a topic's reviewables (claiming on, or an automatic claim) and releasing the claim: the row, the claimed and unclaimed histories on its pending reviewables (manual claims, claiming on), the /reviewable_claimed message and refresh_users_reviewable_counts; a second claim 409, a missing topic 403 (create) or 404 (release); measured against Rails. Refused: category group moderation, a request without its reviewable_claimed_topic hash (a 500) |
| `POST /review/:reviewable_id/notes`, `DELETE /review/:reviewable_id/notes/:note_id` | `reviewable_notes_controller.rb`, `ReviewableNote`, `ReviewableNoteSerializer` | staff adding a note (presence and the 2000 character limit as full messages, a missing reviewable_note 400) and deleting one (its author or an admin, else 403; missing 404); measured against Rails. Refused: category group moderators, group reviewables |
| `PUT /t/:topic_id/status`, `PUT /t/:slug/:topic_id/status` | `topics_controller.rb#status`, `Topic#update_status`, `TopicStatusUpdater`, `Topic#add_moderator_post`, `PostCreator` (small actions), `StaffActionLogger` | closed, archived, visible and pinned (and pinned_globally) on or off, for staff and group moderators: the column (only when it changes), the small action post with its action code (post number from the posts, the topic's counters and last poster untouched, bumped only on opening, its reply action, topic user and timing, the category's latest post, post_alert, feature_topic_users and process_post), featured topics and hot scores removed, the category's topic count and the author's topic count on (un)listing, the visibility reason, scheduled unpins cancelled, the topic_closed/opened/archived/unarchived staff log; measured against Rails. Refused: messages, topics with timers, pinning until a time |
| `PUT /topics/reset-new`, `PUT /topics/pm-reset-new`, `PUT /topics/bulk` | `topics_controller.rb#reset_new`, `#private_message_reset_new`, `#bulk`, `TopicsBulkAction`, `TopicQuery#new_results`, `#unread_results`, `#new_and_unread_results`, `#filter_private_message_new` | dismissing new topics and new posts: reset-new over the new, unread or both scopes as unified new decides (category with its subcategories among the allowed ones, a visible tag, tracked, topic ids, new_since otherwise), untrack instead of dismissing posts; pm-reset-new over the user's or all messages' new ones or given ids; bulk with topic ids or filter=unread (tracked, category, tag); dismiss_topics (the user's new-topic window, never read, newest first up to max_new_topics, visible ones; dismissed_topic_users), dismiss_posts (read to the last post, whisperers to the staff count), destroy_post_timing, change_notification_level, the dismiss_new and dismiss_new_posts messages; the other operations over the topics in table order: change_category (PostRevisor, silent unless asked, without a bump or the edit rate limit, the move permission counted as an error), close (with its message), archive, unlist and relist (as a bulk action), pin (globally) and unpin, delete (PostDestroyer), reset_bump_dates, archive_messages and move_messages_to_inbox, convert_to_public_topic and convert_to_private_message (TopicConverter, silent unless asked), the nested view while nested replies are off; the errors counted per message; the parameter errors; measured against Rails. The tag operations (change_tags, append_tags, remove_tags, manage_tags) revise each topic's tags as its tag editor may, silent unless asked, with tag_category_errors for tags a category refuses. Refused: a group's message inbox or archive, filter=unread over a message inbox, bulk deleting one's own topics or as a non-staff user, the nested view toggle while nested replies are on |
| `POST /t/:topic_id/merge-topic` | `topics_controller.rb#merge_topic`, `Topic#move_posts`, `PostMover#to_topic` | every live post of the topic moved into the destination as move-posts does (the first post copied, a full move closing the original and deleting it later or at once, freeze_original, chronological order), for those who may move posts; messages for staff only; measured against Rails. Refused: as move-posts (votes) |
| `POST /t/:topic_id/move-posts` | `topics_controller.rb#move_posts`, `Topic#move_posts`, `PostMover`, `PostCreator` (a first post's copy), `PostAction.copy`, `PostRevision.copy`, `TopicStatusUpdater`, `PostDestroyer` | posts moved by staff, TL4 and group moderators to a new topic (`Topic.create!` with its validations, splitting) or an existing one, sequentially or in chronological order (the destination's later posts renumbered): the posts renumbered with their reply counts and reply links, a first post copied as its author with its actions, revisions, custom fields, email logs and bookmarks, moved_posts, notifications, quotes, post replies, timings, topic users, incoming emails, user actions, bookmarks, reviewables and links following them, the split_topic small action where they were, both topics' statistics (highest numbers, featured users, like counts, liked flags), the destination's last post and bump, a full move closing the original and deleting it later (a timer) or at once (delete_merged_stub_topics_after_days 0), freeze_original's copies, the new topic watched and its excerpt, the search index, the deferred jobs (crawl_topic_link, update_topic_upload_security, sync_topic_user_bookmarked), the copy's PostCreator jobs, notify_moved_posts and delete_inaccessible_notifications, topic_created web hooks; measured against Rails. Moving to a message (`archetype=private_message`) leaves a whisper behind, allows the mover and the posts' authors in, adds the named `participants` and keeps their notification levels. A split's new topic takes tag_ids (or tags by name) as the mover may tag it. Refused: a copied first post with polls, reactions or flags, a merge of a topic with votes (topic voting's TopicMerger), the split's topic rate limits |
| `PUT /t/:id/convert-topic/:type` | `topics_controller.rb#convert_topic`, `TopicConverter`, `PostRevisor` (hidden revisions) | a regular topic to a message and back for admins and moderators who may message: the archetype and category in a hidden revision (the revision page hides the diffs from non-staff), the category's topic count, the posters' post and topic counts, allowed users for every poster and the converter (within max_allowed_message_recipients), tag counters, featured topics leaving profiles, topic_action_converter and delete_inaccessible_notifications, watching, the public_topic or private_topic small action after the commit; measured against Rails. Refused: topics with a published page, the edit rate limit on a conversion |
| `PUT /t/:topic_id`, `PUT /t/:slug/:topic_id`, `PUT /t/:topic_id/tags` | `topics_controller.rb#update`, `PostRevisor` (tracked topic fields), `Topic` validations and callbacks, `UniqueAmongValidator`, `UrlValidator`, `BasicTopicSerializer` | the title, archetype and featured link through PostRevisor on the first post: ensure_can_edit, the original_title and original_tags edit conflicts, the tag count limit, the new version and its revision with the topic's diff (archetype and featured link changes on the revision page), Topic's before_validation cleanup and validations (title length by its author, censored and watched words, quality, duplicates with their link, the featured link's URL and permission), slug and fancy title, the search reindex, the excerpt, notify_post_revision, process_post, post_alert, topic_edited web hooks, the reload publish, the wiki bump, keep_existing_draft, slow mode; the category through TopicCategoryChangeValidator (not found, can_move_topic_to_category, the category's minimum tags) and Topic#change_category_to_id (the topic saved with the category's slow mode and auto close, the old and new categories' topic counts and featured topics, category tag stats, public tag counts across read restriction, featured topics leaving profiles, reviewables, category watchers and trackers, notify_category_change and update_topic_upload_security, a definition topic staying put), the revision page's category changes as the viewer may see them, topic voting's vote release or reclaim; tags sent unchanged are answered with the visible tags; measured against Rails. The category change whisper (create_post_for_category_and_tag_changes, its raw linking both categories by slug_ref). Tags through PostRevisor's tags field (DiscourseTagging.tag_topic: synonyms, readonly, hidden and restricted tags, new tags, one per group, parents, required groups), the tags_changed whisper and notify_tag_change, a tagged topic moved under tag groups or category tags (TopicCategoryChangeValidator and validate_category_tags), the revision page's tags_changes; `PUT /t/:topic_id/tags` for tag editors (a wiki's too). The notify_tag_change, notify_category_change and notify_post_revision jobs run. Refused: shared drafts, experimental_topic_category_change_notification, a category definition's description changing (CategorySerializer on /categories), og images, review_every_post |
| `DELETE /posts/:id`, `PUT /posts/:post_id/recover`, `DELETE /t/:id` | `posts_controller.rb#destroy`, `#recover`, `topics_controller.rb#destroy`, `PostDestroyer`, `PostRevisor`, `StaffActionLogger` | staff (and group moderators) deleting a reply or a topic: trashed, the notice dropped, the topic's last post and counts (`reset_highest`), poster flag, user actions, reply links, notifications, the category's latest post (with its reindex job), the author's and repliers' counts and last posted date, the category and tag topic counts, NEW_TOPIC, bumped_at, the delete_post/delete_topic staff log; an author deleting their own reply (marked deleted: the raw replaced through PostRevisor, user_deleted); staff recovering a reply (links extracted again, counts, the REPLY action, featured users, the recover_post log, answered with the post); measured against Rails. Refused: permanent deletion, messages, posts with links, likes or pending flags, embedded or published topics, recovering topics and replies with quotes or reply targets |
| `PUT /posts/:id/post_type`, `/wiki`, `/unhide`, `/locked`, `/notice`, `/rebake` | `posts_controller.rb#post_type`, `#wiki`, `#unhide`, `#locked`, `#notice`, `#rebake`, `PostRevisor` (wiki, post_type), `Post#unhide!`, `PostLocker`, `HasCustomFields#save_custom_fields`, `Post#rebake!`, `StaffActionLogger`, `AdminPostMenu`, `ChangePostNoticeModal` | the post admin menu's actions: staff changing the post type (moderator action, whisper for whisperers, never a first post) and anyone who can_wiki? toggling wiki through the revisor (versions, revisions and their wiki_changes and post_type_changes, the wiki first post's bump and watchers); staff unhiding (a flag-hidden first post's topic listed again, the bump and the author's count back), locking and unlocking with their logs, setting and removing the staff notice (cooked without oneboxes, its log; custom notices and notice_created_by_user in the topic view); staff and trust level 4 rebaking with broken images and oneboxes invalidated; the menu and the notice modal on the topic page; measured against Rails. Refused: the change owner, grant badge and publish page modals and permanent deletion (194d1) |
| `GET /posts/:id/raw-email(.json)`, `GET /posts/:id/raw-email/preview`, the incoming email viewer | `posts_controller.rb#raw_email`, `#raw_email_preview`, `Email.extract_parts`, `Email::HtmlPreview`, `components/modal/raw-email.gjs`, `post/meta-data/email-indicator.gjs` | the stored raw email with its text and HTML parts for those in view_raw_email_allowed_groups who can see the post (deleted ones too); the HTML part as a standalone document behind a sandboxing Content-Security-Policy, its `cid:` images inlined as data URLs (repeats past 16MB shared through a CSS variable); the via-email button and RawEmailModal (static/js/raw-email.js: core tabs, read-only Raw and Text, the HTML frame, the .eml download, Open HTML, the narrow toolbar menu), also from the review queue; parity/writes/posts/raw_email*, tests/browser/incoming-email.spec.js. Refused: parts in a charset other than UTF-8 |
| `PUT /admin/users/:user_id/suspend`, `/unsuspend`, `/silence`, `/unsilence` | `admin/users_controller.rb`, `User::Suspend`, `User::Silence`, `UserSuspender`, `UserSilencer`, `SystemMessage`, `StaffActionLogger` | staff penalizing a non-staff user: the contract (reason and until required, 400 with its messages), suspended_at/suspended_till or silenced_till, the suspend_user/silence_user staff log with the reason and message, the user_suspension_expired job at the end, push subscriptions cleared, the account_suspended/account_silenced email jobs, the silenced_by_staff and unsilenced system messages (a private message from the site contact through PostCreator without validations, archived for the sender), the unsuspend_user/unsilence_user logs; non-staff get a 404 as the admin routes do; measured against Rails. Refused: several users at once, acting on a post, review queue penalties, penalizing an already penalized user, staff reasons with markup, a site contact group |
| `GET /admin/site_settings(.json)` | `admin/site_settings_controller.rb#index`, `SiteSetting.all_settings`, `SiteSettings::LabelFormatter`, `SiteSettings::TypeSupervisor#type_hash`, `BasicThemeSerializer` | admins (others 404); `categories`, `plugin`, `names`; settings hidden by `hidden`, a present GlobalSetting or an enabled upcoming change's `hide_settings`; humanized names, descriptions with `{{setting:...}}` links, keywords with deprecated aliases, placeholders (icons from SiteIconManager), areas, previews, secrets, mandatory values, dependencies, upcoming change default overrides, uploads with their size; enum classes and choices expressions recorded from Rails at the vendored commit (`vendor/discourse/config/setting_enums.json`), AI agents, LLMs, embeddings, reactions and the homepage choices computed; measured against Rails. Refused: objects settings holding uploads, enum classes not recorded or computed |
| `GET /admin/users/list(/:query)(.json)` | `admin/users_controller.rb#index`, `AdminUserIndexQuery`, `AdminUserListSerializer`, `StaffActionLogger#log_show_emails` | staff (others 404); the trust level, staff, admins, moderators, silenced, suspended, pending, staged and active lists, `account_type`, `activation`, `filter` (username or email, several terms, an IP or range), `email`, `ip`, `same_ip_user_id` and `ip_type`, `exclude`, `order` and `asc`, 100 a page; emails for staff themselves, staged users or `show_emails` (logged as check_email); `can_be_deleted`, `can_be_suspended`, the latest silence and suspend reasons; measured against Rails. Refused: penalty reasons with markup, sorting by email, `stats=false` |
| `GET /admin/users/:id(.json)` | `admin/users_controller.rb#show`, `AdminDetailedUserSerializer`, `AdminUserSerializer`, `TrustLevel3Requirements`, `UpcomingChanges.stats_for_user` | staff (others 404); the list's fields with the IPs, activation, approval and trust level permissions, granting and revoking admin and moderation, impersonation, likes, posts, topics, flags, messages, deletion, anonymizing and merging, the full penalty reasons with who gave them, penalty counts and the next penalty, badges, warnings, bounce score, API keys, similar users, the trust level 3 requirements, the visible groups and the upcoming changes as they apply to the user; measured against Rails. Refused: user fields, DiscourseConnect records, associated accounts, a recent user export, penalty reasons with markup |
| `PUT /admin/users/:id/trust_level`, `/trust_level_lock` | `admin/users_controller.rb#trust_level`, `#trust_level_lock`, `Promotion`, `TrustLevel.calculate`, `Group.user_trust_level_change!`, `StaffActionLogger` | staff changing a user's trust level (moderators only for non-staff, when `moderators_change_trust_levels`): the lock Rails sets when the user meets the next level or has lost TL3, the change_trust_level log, the bio recooked, the trust level groups joined (user_count up) and left (a bare delete, user_count unchanged), the AdminUserSerializer; locking and unlocking with its log and `Promotion.recalculate` (automatic promotions, their auto_trust_level_change logs and welcome or TL2 messages, with discobot's advanced tutorial invite); measured against Rails. Not ported: the badge grant queue (Redis). Refused: web hooks, trust level groups with titles, flair, granted levels or notification defaults |
| `POST /admin/users/:id/log_out`, `PUT /admin/users/:id/activate`, `/deactivate`, `/approve` | `admin/users_controller.rb`, `EmailToken.confirm`, `User#activate`, `User#deactivate`, `Jobs::CreateUserReviewable`, `ReviewableUser#perform_approve_user`, `StaffActionLogger` | admins logging a user out (auth tokens and push subscriptions deleted, the logout message); staff activating an inactive user (the email tokens Rails creates and confirms, the activate_user log), deactivating a regular user (deactivate_user log with its context, the refresh message) and approving an active unapproved user (the ReviewableUser the job creates with its needs_approval score, approved with its transition, the approve_user log and the signup_after_approval email); measured against Rails. Refused: deactivating with a pending user review or anonymous shadows, reviewables for users with uploaded avatars or on invite-only sites, verbose auth token logging |
| `POST /admin/users/:id/groups`, `DELETE /admin/users/:id/groups/:group_id`, `PUT /admin/users/:id/primary_group` | `admin/users_controller.rb#add_group`, `#remove_group`, `#primary_group`, `GroupManager`, `GroupActionLogger`, `User#match_primary_group_changes` | admins adding a user to a group or removing them (automatic groups refused with can_not_modify_automatic): the group's title, primary group and flair, granted trust level, user count, the trust level recalculation and inaccessible notification jobs on removal, the group logs; staff setting a user's primary group (one they belong to, or none) with the title and flair that follow it; measured against Rails. Refused: groups with categories or notification defaults, web hooks, titles a badge or another group would replace, titles granted by badges |
| `GET /admin/logs/staff_action_logs(.json)`, `GET /admin/logs(.json)` | `admin/staff_action_logs_controller.rb#index`, `UserHistory.staff_action_records`, `UserHistorySerializer`, `StaffActionLogGuardian` | staff (others 404): the staff actions newest first, 200 a page (`limit`, `page`), filtered by `action_id`, `action_name`, `custom_type`, `acting_user`, `target_user`, `subject`, `start_date`, `end_date`; moderators only the actions they may see (less categories, trust levels and emails by the moderator settings), with the content of logs about topics, posts or categories they cannot see (or that are deleted) redacted; IPs by `can_see_ip?`; the next page's URL and every staff action. UserHistory's actions recorded from Rails with the plugins' (scripts/record-enums); measured against Rails. Refused: dates other than ISO 8601, list or hash params |
| `GET /admin/logs/screened_emails`, `DELETE /admin/logs/screened_emails/:id`, `GET /admin/logs/screened_urls`, `GET`/`POST /admin/logs/screened_ip_addresses`, `PUT`/`DELETE /admin/logs/screened_ip_addresses/:id` | `admin/screened_emails_controller.rb`, `admin/screened_urls_controller.rb`, `admin/screened_ip_addresses_controller.rb`, `ScreenedIpAddress`, `IPAddr.handle_wildcards`, `IPAddr#to_cidr_s` | staff (others 404): screened emails for those who can see emails (403 otherwise; IPs by `can_see_ip?`), the 200 last matched, deleted by id; screened URLs grouped by domain; screened IPs for those who can see IPs, the 200 most matched, filtered by an address, range or wildcard (none for one Postgres can't read), created and updated with wildcards and masks as IPAddr keeps them, the default block action, the invalid, blank and already-screened errors, `ip_address` required and `action_name` checked, allow_admin rules only for admins; measured against Rails |
| `GET`/`POST /admin/customize/watched_words(.json)`, `GET /admin/customize/watched_words/action/:id(.json)`, `DELETE /admin/customize/watched_words/:id(.json)`, `DELETE /admin/customize/watched_words/action/:id(.json)`, `GET /admin/customize/watched_words/action/:id/download` | `admin/watched_words_controller.rb`, `WatchedWord`, `WatchedWordGroup`, `WordWatcher`, `WatchedWordListSerializer`, `StaffActionLogger` | staff (others 404): every word with its regexp and each action's compiled regexps (tag words only with tagging), groups of words created (an existing word moves into the new group; the words normalized, link replacements made absolute, the length, URL, HTML and per-action limits checked, all rolled back on an error), a word deleted (with its group when alone in it), an action cleared, an action's words as CSV, each change on the staff log; measured against Rails. Refused: the CSV upload, tag words, regular expression mode |
| `GET /admin/logs/search_logs(.json)`, `GET /admin/email-logs/{sent,bounced,skipped,received,rejected}(.json)` | `admin/search_logs_controller.rb#index`, `SearchLog.trending`, `admin/email_logs_controller.rb`, `EmailLogSerializer`, `SkippedEmailLogSerializer`, `IncomingEmailSerializer` | search logs for staff: terms by searches and click-throughs for a `period` and `search_type` (header, full page, non-staff), with the click-through rate as Ruby rounds it; email logs for admins (others 404): 50 a page newest first from `offset`, filtered by `user`, `address`, `type`, `smtp_transaction_response` and `reply_key` (whole or partial) for sent mail, `from`, `to`, `subject` and `error` for received; reply keys, bounce keys, skipped reasons from the locale, post links (`/404` for a deleted topic) and the users; measured against Rails. Not ported: a search term's details, incoming email details. Refused: `human_only` search logs |
| `PUT /admin/site_settings/:id` | `admin/site_settings_controller.rb#update`, `SiteSetting::Update`, `SiteSettings::TypeSupervisor`, `SiteSetting.set_and_log`, `StaffActionLogger` | admins changing a core setting of a plain type (string, integer, float, bool, enum with listed choices): the value stripped and cast, an unknown name and hidden settings refused with Rails' messages, nothing when unchanged, the integer and string bounds with their messages, the override saved (a value back at its default still stored), the change_site_setting log; the list types (list, url_list, host_list, value_list, simple_list, emoji_list, category_list, group_list, tag_list) with their choices, StringSettingValidator or HostListSettingValidator, the validator classes named for them, validate_share_quote_buttons, cors_origins and slow_down_crawler_user_agents, mandatory values, disallowed groups, the client setting published only when the stored value changed, and `refresh: true`'s request_refresh! (parity/writes/site_settings/list_*); non-admins get a 404 as AdminConstraint does; measured against Rails. Refused: plugin, themeable and upcoming change settings, other types (uploaded image, tag group and enum class lists, objects, file sizes, categories, topics...), validator classes the port lacks and custom validations, regex and JSON schema strings, default_* preferences that are not user options, client strings with markup, global shadowing, an archived site, and settings whose change handlers write (title, site_description, must_approve_users, emoji_set, slug_generation_method and others) |
| `POST /admin/dashboard/problems`, `GET /admin/problem-checks`, `PUT /admin/problem_checks/:id/{ignore,watch}`, `DELETE /admin/admin_notices/:id` | `admin/dashboard_controller.rb#problems`, `admin/problem_checks_controller.rb`, `admin/admin_notices_controller.rb`, `ProblemCheck`, `ProblemCheckTracker`, `AdminNotice`, `AdminNotices::Dismiss` | the 35 core checks, environment ones answering about the port (its RAILS_ENV, hostname, memory, job queue; no ImageMagick, Landlock, mailbox polling or GitHub backoff, as it runs none), their trackers (blips, next runs, ignoring and watching) and notices (created, updated, silenced; messages through LabelFormatter and the notice sanitizer); run_problem_checks, run_problem_check with its retries, notify_admins_of_problems, cleanup_problem_check_trackers; measured against Rails. Twitter's login health asks Twitter for a request token. Refused: a group's SMTP credentials (the network), watched words with regular expressions |
| `GET /admin/reports(.json)`, `GET /admin/reports/:type(.json)`, `GET /admin/reports/bulk(.json)` | `admin/reports_controller.rb`, `Reports::ListQuery`, `Report` and its concerns, `IncomingLinksReport`, discourse-solved's and discourse-reactions' reports | every core report (counts per day with their previous period, prev30Days and totals, the stacked request and traffic charts, the tables) with their date ranges (Time.parse), facets, limits, category, group and other filters, related items, labels and colors, report keys and the hour's cache; hidden, admin-only and legacy reports, unknown types and bad dates; measured against Rails. Refused: the reports of plugins the port doesn't run (AI, ad plugin, events, policy, user notes), associated accounts with an external login on, IP locations from MaxMind, storage stats of remote stores |
| `GET /admin/dashboard(.json)`, `/admin/dashboard/general`, `/admin/dashboard/site-traffic-explorer`, `PUT /admin/dashboard/configuration`, `PUT /admin/dashboard/sections/:id/settings/:key`, `GET /admin/dashboard/reports/available`, `PUT /admin/dashboard/reports/layout`, `POST /admin/dashboard/reports/bulk` | `admin/dashboard_controller.rb`, `AdminDashboardSectionConfiguration`, `AdminDashboardSectionLoader` and the section builders (highlights, reports, traffic, engagement, search, system), `AdminDashboard::Reports`, `AdminDashboardIndexData`, `AdminDashboardGeneralData`, `DiscourseUpdates.check_version`, `AdminDashboardSiteTrafficExplorer` | the sections payload (with the dashboard improvements) and the legacy one, the KPIs with their previous periods, the trust level pipeline, who's posting and activity by category with the section's settings, the traffic KPIs, series and top cards, the search KPIs, trends and content gaps, the system section's version (the vendored Discourse, never checked against meta: the call_discourse_hub job is enqueued as Rails does) and storage, problems and the configuration; section order and visibility with their staff log, section settings, the mounted reports' layout, listing and bulk fetch; warm_dashboard_reports; the site traffic explorer (its filters, summary, series, dimensions, partial data from the retention period and the event limit); discourse-solved's support section (its data, drawing and categories setting) with `GET /admin/plugins/solved/dashboard-support`; measured against Rails. Refused: discourse-data-explorer's report source, what's new and toggling features (the upcoming changes list) |
| `POST /srv/pv`, `POST /pageview`, `POST /srv/se`, and every request logged | `lib/middleware/request_tracker.rb` (logging and beacons), `CachedCounting`, `ApplicationRequest`, `WebCrawlerRequest`, `BrowserPageviewEvent`, `BrowserPageviewSessionEngagement`, `TopicsController.defer_topic_view`, `TopicViewItem`, `TopicViewStat` | where Rails loads the tracker (outside development, or TRACK_REQUESTS): the request counts by type flushed each minute, crawler requests by user agent, X-Discourse-TrackView, X-Discourse-BrowserPageView, X-Runtime and Discourse-Logged-Out, the same-origin beacons, pageview events (queued while Postgres is read only, then flush_browser_pageview_events), session engagement, topic views from browser page views; tests/request_tracking.rs, as the dev reference loads no tracker. Refused: CrawlerScorer, MaxMind countries and networks, enable_performance_http_headers timings |
| `POST /topics/timings`, `POST /t/:topic_id/timings`, `PUT /notifications/mark-read`, `PUT /notifications/read` | `topics_controller.rb#timings`, `PostTiming.process_timings`, `TopicUser.update_last_read`, `UserStat.update_time_read!`, `notifications_controller.rb#mark_read` | reading a topic the user can see: timings capped per post (by the batch and the account age) and dropped past the topic's end, existing timings added to, new ones counting a read of the post and a post read for the user, the time read since the last report (a user-last-seen value kept as Rails keeps it in Redis), the notifications on the posts read, the topic user's last read post and time viewed with auto tracking past the threshold, or a first topic user, the day's visit and days visited; marking notifications read by id, all, or by type (invalid types a 400), with seen_notification_id bumped; measured against Rails. Refused: messages read through a group |
| `POST /drafts`, `GET /drafts/:id`, `DELETE /drafts/:id` | `drafts_controller.rb`, `Draft.set`, `Draft.get`, `Draft.clear`, `DraftSequence`, `UserStat.update_draft_count` | a user saving a draft: the data checked (a JSON string within max_draft_length, else 400), max_drafts_per_user (403 with its description), saved under the draft sequence (an existing draft moves the sequence on, a stale sequence is a 409 unless force_save, a missing draft retries at the current sequence), the draft count, and for a draft of an edit the conflict check (the last editor when the post's raw or first post's title changed); reading the current draft and its sequence; clearing at the current sequence (any other sequence still succeeds, as Rails rescues it); measured against Rails. Refused: drafts backed up to a message, drafts with uploads, the conflict check on tags, reading at a given sequence, the drafts list, another user's drafts |
| `POST /bookmarks`, `PUT /bookmarks/:id`, `PUT /bookmarks/:bookmark_id/toggle_pin`, `DELETE /bookmarks/:id`, `PUT /t/:topic_id/remove_bookmarks` | `bookmarks_controller.rb`, `topics_controller.rb#remove_bookmarks`, `BookmarkManager`, `PostBookmarkable`, `TopicBookmarkable`, `Bookmark` | bookmarking a post or topic the user can see (else 403; other types a 400): Bookmark's validations in order (once per bookmarkable, no reminder in the past or beyond 10 years, max_bookmarks_per_user, a name within 100, an empty name kept empty), the auto delete preference (given, the user's, or clearing the reminder), the reminder set time, the topic user's bookmarked flag; updating the name and reminder (resetting its last sending when it changes, the pinned option saved as nil as Rails does), pinning, destroying with `topic_bookmarked`; every bookmark of the user's in a topic they can see at once (`destroy_for_topic`: the dependent reminder notifications, the topic user's flag; anonymous 403, a topic not visible 404); only the owner (403), a missing bookmark 404; measured against Rails. Refused: chat message bookmarks, reminder times not in ISO 8601; the rate limit is not ported |
| `GET`, `PUT`, `DELETE /user-status(.json)` | `user_status_controller.rb`, `UserStatus`, `User#set_status!`, `#clear_status!`, `#publish_user_status`, `UserStatusSerializer`, `UserStatusMixin`, `components/modal/user-status.gjs`, `user-status-picker.gjs`, `d-user-status-message.gjs` | the member's status behind requires_login and enable_user_status: UserStatus' validations (the 422), the upsert and the /user-status publish; the status where Rails serializes it (users#show and the card, current_user, group members, posts' user_status and mentioned_users); UserStatusModal from the user menu and the account preferences, the header bubble, the emoji by names, on mentions and on the user card, redrawn live; parity/writes/user_status, tests/browser/user-status.spec.js. Chat's statuses (130b: its serializers with Rails' viewers, the author's name, mentions, DM titles and sidebar links, the members list, the message creator and the composer's autocomplete; parity/writes/chat/user_status*). The core composer's mention autocomplete shows them too (130c1). Not yet redrawn live in chat (ROADMAP 130c). Refused: the custom date tile (130c), an ends_at that is not ISO 8601 |
| `PUT /u/:username(.json)` | `users_controller.rb#update`, `UserUpdater`, `UserOption`, `UserProfile`, `CategoryUser.batch_set`, `StaffActionLogger#log_name_change` | the user or staff (else 403, unknown users 404): `OPTION_ATTR` options (booleans as Rails reads them, `text_size` with its sequence, the hide profile flag, mailing list mode turning digests off, `TrackedTopicsUpdater` on a new auto track threshold), the profile (website with its scheme, the bio cooked with the hotlinked images job), the name (with `can_edit_name?`, the change logged and the display name job) and locale, category tracking with auto watch and track, muted users and allowed PM senders, the search index, the location with its watched words applied, the user status (set, or cleared when blank, its RecordInvalid rolling the update back); the response's user as `GET /u/:username.json` serializes it, now with the bio excerpt; measured against Rails. Refused: user and custom fields, external ids, backgrounds, the notification schedule, titles, primary and flair groups, date of birth, tag tracking, sidebar links, themes and array options, uploads in the bio, failing validations (the errors JSON) |
| `POST /uploads.json` | `uploads_controller.rb#create`, `UploadCreator`, `UploadValidator`, `FileStore::LocalStore`, `UploadSerializer`, `ImageSizer`, `Upload#calculate_dominant_color!`, `FileHelper.optimize_image!` | attachments and images: the authorized extensions (staff ones too) and size limits, the duplicate check by SHA1 and the user's upload link, the store (src/file_store.rs: `FileStore`, whose only variant is the local store, where S3 would be a second); GIFs stored as sent; PNG, JPEG and WebP through UploadCreator's steps (large or pasted PNGs to JPEG, JPEG re-encoding, orientation, oxipng, metadata stripped, downsizing, the size checks) and the dominant colour, all in-process in Rust (src/images.rs, no ImageMagick). Avatars are cropped to the largest avatar size and their thumbnails made by create_avatar_thumbnails. Measured against Rails: dimensions, decisions and colours match; files our JPEG encoder writes differ in bytes, so their sha1, size and url are compared through Rails' (tests/writes.rs). JPEG Huffman tables are not re-optimized (jpegoptim). Refused: SVG, HEIF and the other image types, keeping image metadata, cropping profile and card backgrounds, site setting uploads, uploads from a url, secure uploads, S3; the upload rate limit is not ported. Only `.json` is routed (`/uploads` is the static file tree) |
| `POST /uploads/lookup-urls` | `uploads_controller.rb#lookup_urls`, `PrettyText::Helpers.lookup_upload_urls` | each short url of an upload that exists with its url and short path, for the composer's preview; members only |
| `POST /admin/email/handle_mail(.json)`, Jobs::ProcessEmail | `admin/email_controller.rb#handle_mail`, `Email::Processor`, `Email::Receiver`, `Email::Cleaner`, `EmailReplyTrimmer`, `PostCreator` | a reply by a known, active user to a reply key, plain text or HTML (HtmlToMarkdown, with the per-client extracters for Gmail, Outlook, Word, Exchange, Apple Mail, Thunderbird, ProtonMail, Zimbra, Newton and Front): the incoming_emails row (the raw as the mail gem re-serializes it), the body with Discourse's markers cut and the quote trimmed, the post by email (its date, raw email and outbound Message-ID) and its jobs; measured against Rails. Rejections email the sender as Email::Processor does (once a day per address and kind) and keep the message on the incoming email. Refused: staged users, attachments, bounces, forwarded emails, likes and notification levels by email, replies to messages, email_in addresses, POP3 polling |
| `GET /session/hp(.json)`, `POST /u(.json)`, `PUT /u/activate-account/:token(.json)`, `POST /u/email-login(.json)`, `POST /session/forgot_password(.json)`, `POST /session/password-reset-code/verify(.json)`, `PUT /u/password-reset/:token(.json)` | `session_controller.rb#get_honeypot_value`, `#forgot_password`, `users_controller.rb#create`, `#perform_account_activation`, `#email_login`, `#password_reset_update`, `UserActivator`, `EmailToken`, `EmailLoginCode`, `UsernameValidator`, `UserPasswordValidator`, `SpamHandler`, `UserNotifications` (signup, email_login, forgot_password, set_password, the login and reset codes) | local signup with the honeypot and challenge, its rows (user, email, password, stats, options, profile, avatar row, trust level group, default category and sidebar preferences, search index) and the activation email; signing up with what an external login kept (no password, active when the provider vouches for the email, the account linked with its avatar, profile, groups and user fields, logged on with `authenticated_with_oauth`) and the `/signup` page that takes it from the callback; email login links; password reset by code or link; every table write and email measured against Rails. Refused: invite codes, user fields, staged users, approval, a username other than the provider's when the provider overrides usernames, random avatars, screened emails, unicode usernames, validation errors other than the username's, second factors on reset, welcome messages |
| `POST /t/:topic_id/notifications`, `DELETE /t/:topic_id/timings` | `topics_controller.rb#set_notifications`, `TopicUser.change`, `topics_controller.rb#destroy_timings`, `PostTiming.destroy_last_for`, `PostTiming.destroy_for` | a member's notification level in a topic (the reason it records, the live update to their other tabs), and mark unread (Defer): with `last=1` the topic's last post, else the whole topic, unread again with the latest notification on it; for the topic page's tracking menu and Defer button; measured against Rails. Messages' read state isn't published |
| `POST /category/:category_id/notifications` | `categories_controller.rb#set_notifications`, `CategoryUser.set_notification_level_for_category`, `CategoryUser.auto_watch`, `.auto_track` | a member's level in a category (watching, tracking, watching first post, normal, muted), the auto watch and track passes it triggers, and the indirectly muted categories in the answer; measured against Rails |
| `POST /solution/accept`, `POST /solution/unaccept`, `GET /solution/by_user`, `POST /solution/shared_issue` (discourse-solved) | `DiscourseSolved::AnswerController`, `DiscourseSolved::AcceptAnswer`, `UnacceptAnswer`, `AcceptedAnswersHelper`, `SolvedTopicsController#by_user`, `SolvedPostSerializer`, `SharedIssue::Toggle` | accepting and unaccepting an answer as the topic's author (when allowed), staff or the accept-all groups: the solved topic and its answers, the SOLVED user action, the notifications to the answerer, the topic's owner and its trackers, the accepted answers published on the topic's channel; a user's solutions; "Me too" on unsolved support topics, with tracking. Read side: the topic list, topic view, post, user and summary keys. On the pages: the accepted_solutions report's solved topics and table summaries, the solved status in titles and lists, the accepted answers under the first post (DPostAccordion), the Solved button, "Me too", the no-answer popup, the profile's Solved tab and summary stat; measured against Rails. Refused: the auto close timer, web hooks. Not ported: the shared issue rate limit, the confetti, the tooltip naming who marked the answer on its button |
| `POST /voting/vote`, `POST /voting/unvote`, `GET /voting/who`, `GET /votes`, `GET /topics/voted-by/:username.json` (discourse-topic-voting) | `DiscourseTopicVoting::VotesController`, `Votes::Cast`, `Votes::Remove`, `TopicQueryExtension`, `ListControllerExtension`, `Jobs::DiscourseTopicVoting::*`, `BadgeGranter.backfill` | voting and unvoting with the vote limits and their answer, the voters; the votes list (front page, `/c/.../l/votes`, `/tag/.../l/votes`), `order=votes`, `state=my_votes`, the voted-by list, a voting category's hot list; vote release and reclaim on closing, archiving and deleting with their notifications, and the voting badges' backfill; the list, topic, post, category and current user keys; the vote box, list counts, category pills and the profile's Votes tab on the pages; measured against Rails. Waiting on core: the votes RSS feed, search and /filter filters, hooks on topic recovery, category edits and merges. Refused: web hooks, workflow triggers |
| `PUT /discourse-reactions/posts/:post_id/custom-reactions/:reaction/toggle`, `GET /discourse-reactions/posts/:id/reactions-users`, `.../reactions-users-list`, `GET /discourse-reactions/posts/reactions`, `.../reactions-received` (discourse-reactions) | `DiscourseReactions::CustomReactionsController`, `PostReaction::Toggle`, `ReactionManager`, `ReactionNotification`, `PostReactionsQuery`, `UserReactionSerializer`, `GroupPostSerializer`, the reacted_by_two_users and consolidated_reactions plans | toggling the main, counting and excluded reactions with their shadow likes, switching, the undo window, the reaction notification with its consolidation and rebuild, the acted and reactions messages; who reacted by reaction and as one list, with ignored users left out; reactions given and received (with likes); the post, topic view and activity keys; the post menu's reaction button, counter, picker and users menu, and the profile's Reactions tab on the pages; measured against Rails. Waiting on core: the Reactions received notifications page, the allow-any-emoji picker (core's emoji picker). Refused: reactions in messages. Not ported: the reaction animations and touch gestures |
| `GET /cakeday/anniversaries(/:filter)`, `GET /cakeday/birthdays(/:filter)` (discourse-cakeday) | `DiscourseCakeday::AnniversariesController`, `BirthdaysController`, `CakedayController#cakedays_by`, `CakedayUserSerializer`, `Jobs::FixInvalidDateOfBirth`, `Jobs::MigrateDateOfBirthToUsersTable` | today, tomorrow, upcoming and a month's anniversaries and birthdays in the viewer's timezone (Rails' zone names mapped), leap days, pages of 48; the user, user card and post keys; the date of birth on PUT /u; the onceoffs; on the pages the cake beside posters, on the card and the profile, the lists and the date of birth preference. Not ported: Jobs::EnqueueOnceoffs (core), so the onceoffs run only when queued |
| `GET /site` `category_types` | `Categories::TypeRegistry`, `Categories::Types::Base#metadata`, discourse-events' `Events`, discourse-solved's `Support`, discourse-topic-voting's `Ideas` | the staff list of category types and each category's matching types (with `enable_simplified_category_creation`): metadata, the resolved configuration schema (site settings with their definitions, category settings and custom fields, site texts), whether a non-admin may enable the plugin; configuring a category as a type is not ported |

Supporting ports: SiteSetting (YAML defaults, `locale_default`, typed DB
rows, GlobalSetting shadowing, upcoming-change promotion), server-side I18n
(en), UrlHelper/GlobalPath URL generation, SiteIconManager,
ColorScheme (hex_for_name, ColorSchemeSerializer with ColorMath), the
anonymous Guardian, FlagSerializer, sidebar sections, user themes,
Site#categories (plain-paragraph descriptions only), TopicQuery (latest),
TopicPostersSummary, avatar templates (letter avatar colors, uploaded,
system), Emoji unicode lookup from the discourse-emojis gem, TopicView
(paged and near-post chunks, timeline lookup, participants, flags summary).

Behaviors the port hits but hasn't implemented return an explicit 500
(`Unsupported`) rather than a guess: unicode emoji in
titles, post link counts, hidden posts, topic timers, thumbnails,
user fields, enabled auth providers, user-selectable color schemes, group
flair uploads, S3 CDN.

Not yet: plugin registries, themeable settings, response
headers.

## Cooking

Rails cooks a post by running Discourse's JavaScript markdown bundle in
V8. discourse-rs does not vendor that bundle or embed a JavaScript engine:
`pretty_text::cook` (`PrettyText.cook`: `markdown`, then `cleanup`) is
Discourse's markdown features ported as Rust
rules on the markdown-it crate, measured against Rails.

- `pretty_text::render`: the rules (anchors, code, tables, typographer,
  mentions, hashtags, emoji, linkify and onebox marking, bbcode, quotes,
  uploads and images, and the bundled plugins' poll, details, spoiler,
  checklist and footnotes) and the sanitizer (pretty-text's allow list
  on a port of the xss library's tag scanner). They live in their own
  crate, `crates/markdown`, which build.rs also compiles to WebAssembly
  for the composer's preview (`rustup` needs the `wasm32-unknown-unknown`
  target, which rust-toolchain.toml asks for).
- `pretty_text::options` and `pretty_text::helpers`: the options Rails
  hands the renderer, and `PrettyText::Helpers`, the lookups made while
  cooking. A cook renders once to learn what it refers to (quoted users
  and topics, hashtags, uploads), resolves that from Postgres, then
  renders again with the answers.
- `make record-pretty-text AGENT=rs-parity` records, from Rails on the
  reference: those options, every helper call with its result, and
  `PrettyText.markdown`'s HTML for a corpus of 82 feature samples and
  the seeded posts, each also through `PrettyText.cook`.
  `tests/pretty_text.rs` requires the options, the
  helpers and the cooked HTML to match; all 108 entries do.
- `pretty_text::cleanup`: `PrettyText.cleanup`, on html5ever: link `rel`
  attributes, mention links for users and groups, hidden direction marks
  in code, video thumbnails, and Nokogiri's HTML5 re-serialization.
- `pretty_text::cooked_post_processor::cooked_column(post_id)`: the
  `cooked` column, `Post#cook` (the post's id, its last editor, nofollow
  by its author's trust) then what the post processor job writes: quotes
  marked missing or modified, local urls made absolute, `u=` taken off
  links to the site, nofollow enforced, and uploaded images sized,
  thumbnailed (`OptimizedImage`, made in Rust by src/images.rs, with the
  responsive sizes as `srcset`) and given lightboxes. Oneboxes, images
  from other sites without both dimensions (sized over HTTP), hotlinked
  media and uploaded videos are refused. The recorder runs Rails'
  processor on each post in a rolled-back transaction to know what it
  writes.
- A restored backup's posts can be recorded and cooked the same way
  (`scripts/record-pretty-text <agent> <dir>`, then the ignored
  `backup_corpus_matches_rails` test); the Faker backup's 482 posts all
  cook byte-equal and get the column Rails writes.

Refused with an explicit error rather than answered differently from
Rails: custom emoji, the emoji deny list, watched words in regular expression mode, secure uploads,
uploads behind a CDN or S3, a hashtag chat would resolve to a channel
the cooking user can see, a local date moment would only read through
the browser's `Date` (a time like `9:00`, or no year), and the block
tags of the plugins not ported. What plugins add to the options
(chat's, discobot's iframe) is not produced.

## Pages

Anonymous readers get server-rendered HTML (askama templates in
`templates/`, one stylesheet in `static/`) built from the same documents the
JSON endpoints return: `/` and `/latest` (the topic list, paged), `/c/...`
(a category's list with its subcategories), `/tag/...` (a tag's list), `/search?q=` (results), `/u/:username` (a profile), and every page carries a canonical link, description and OpenGraph/Twitter meta like the crawler layout (with the non-canonical `noindex` header),
`/tags` (the tag index), `/categories` (the index with featured topics), and `/t/:slug/:id` (the topic with its posts). Requests ending in `.json` get the
API document instead. The structure follows Discourse's crawler views.

Dates are drawn in the viewer's timezone, as Ember draws them: the pages
carry UTC epoch milliseconds (Ember's `data-time` on relative dates,
`data-tz-*` templates elsewhere, src/viewer_dates.rs) and
`static/js/dates.js`, loaded in the head, writes each one as the parser
or an htmx swap inserts it, before the page paints, so a cached page
serves every viewer. `scripts/check-viewer-dates` checks it in a browser
in other zones.

`PUBLIC_DIR` (default `public`) is served at `/images` and `/uploads`: point
it at a Discourse `public/` directory or a restored backup's.

Backups do not include standard emoji images. Run `make emoji-assets
PUBLIC_DIR=/path/to/public` to install all image sets from the checksum-pinned
`discourse-emojis` gem. This needs curl, tar, gzip, and sha256sum, not Ruby or a
Rails checkout. For an offline install, set `EMOJI_GEM=/path/to/discourse-emojis-1.0.46.gem`;
the same checksum is required. Emoji uploads remain under `/uploads`.

discourse-ai's Gemini, Llama 3, Mistral and Qwen tokenizers read Hugging Face
vocabularies of 9 to 33 MB each, which are not in the repository: `make
ai-tokenizers` (deploy/fetch-ai-tokenizers) extracts them from the
`discourse_ai-tokenizers` gem at the version the vendored Gemfile.lock pins,
downloaded from rubygems.org and checked against its sha256 and each file's,
into `AI_TOKENIZERS_DIR` (default `ai-tokenizers`; `AI_TOKENIZERS_GEM` installs
from a downloaded gem). The server lists them at startup and reads one the
first time a model counts tokens with it (gemma3's is about 300 MB resident);
a model set to one that is missing is refused, naming it. OpenAI's and
Claude's tokenizers are built in.

Letter avatars (`/letter_avatar_proxy/...`, the default
`external_system_avatars_url`) are fetched once from the avatar CDN
(`LETTER_AVATAR_CDN`, default `https://avatars.discourse-cdn.com`) and cached
under `TMP_DIR` (default `tmp`) in `avatar_proxy/`, as Rails does.

With `external_system_avatars_url` blank, `/letter_avatar/...` draws them
here (src/letter_avatar.rs), cached under `TMP_DIR` in `letter_avatars/`,
with the font Rails' ImageMagick uses: URW's NimbusSans-Regular as
OpenType (`LETTER_AVATAR_FONT`, default Debian's fonts-urw-base35 path;
shell.nix fetches it). The letter is placed as ImageMagick places it and
rasterized without FreeType's light hinting, so edges that hinting snaps
to the pixel grid (the overshoot of round letters) differ within a pixel:
at 48px the mean difference from Rails' is under one level in 255. The
version in the URL (`LetterAvatar.version`) hashes the renderer and font
instead of ImageMagick's version, so it differs from Rails'.

## Live updates

Live updates go over pg-bus at `GET /bus/events` (server-sent events) and
`GET /bus/poll` (long poll), with Discourse's channel names and payloads.
MessageBus's `/message-bus/:client_id/poll` is not served: clients
subscribe through /bus instead, see
[docs/live-updates.md](docs/live-updates.md).

## Headless

`DISCOURSE_HEADLESS=true` runs discourse-rs as a backend only, for a client
of your own (src/headless.rs):

- Every page Rails also answers as JSON (`/`, the topic lists, `/c/...`,
  `/tags`, `/t/...`, `/u/...`, drafts, notifications, review, about)
  answers with its JSON document, whatever the Accept header says.
- Any other HTML is replaced by Rails' JSON not-found (404), as are the
  pages' live stream (`/live`) and their htmx fragments. Server errors
  keep their status, with a JSON body.
- Unchanged: the JSON API, `/bus/events` and `/bus/poll` for live updates,
  presence, uploads, images and `/assets`.
- Kept as HTML, the steps a backend owns: the login protocols (`/auth/`
  OAuth callbacks, `/session/` SSO, one-time password and second factor,
  `/user-api-key` authorization), `/finish-installation` for the first
  admin, and `/embed/` comments on other sites.

Emails, notifications and the JSON's own urls still point at Discourse's
paths on the forum's hostname (`/t/slug/id`, `/u/username`,
`/u/password-reset/token`), so the client should answer those paths on
that hostname, with this server behind it for the API. Sharing the origin
is also what makes the API usable from the client's pages for now:
Discourse::Cors (`enable_cors`, `cors_origins`) is not ported yet.

## Serving a backup

```bash
scripts/restore-backup site-backup.tar.gz mysite            # -> backups/mysite/
PUBLIC_DIR=backups/mysite DISCOURSE_SRC=~/discourse/discourse \
  DATABASE_URL=postgresql://localhost:5442/mysite?host=$PGDATA cargo run
```

`restore-backup` loads the backup's `dump.sql.gz` into a fresh database and
unpacks its `uploads/` where `PUBLIC_DIR` serves them. `DISCOURSE_SRC` (a
Discourse checkout with its bundle installed) supplies the stock images and
the emoji set a backup doesn't carry.

discourse-rs refuses a database behind the vendored schema. For an older
backup, vendor Discourse at the commit that matches the backup's migration
version (`meta.json`):

```bash
scripts/vendor-discourse ~/discourse/discourse \
  $(scripts/discourse-commit-for-migration ~/discourse/discourse <version>)
```

The local demo servers (a 20,000-post corpus and the Meta baseline) are set
up as [docs/demo-servers.md](docs/demo-servers.md) describes.

## Deploying

One host, systemd, Postgres 18 with pgvector, Caddy in front. Every
release has a static x86_64 Linux binary attached, and its tarball carries
`deploy/` and a versioned `frontend/` package, so the host needs no toolchain:

```bash
tar xzf discourse-rs-v<version>-x86_64-linux.tar.gz
cd discourse-rs-v<version>-x86_64-linux
sudo deploy/install        # checkout: make build frontend && sudo make install
sudo deploy/install-emoji /var/lib/discourse-rs/public
sudo deploy/fetch-ai-tokenizers /var/lib/discourse-rs/ai-tokenizers  # optional
```

That installs `/usr/local/bin/discourse-rs`, `discourse-rs.service`, the
`discourse-rs` account (systemd-sysusers) and `/etc/discourse-rs/env` from
`deploy/env.example`. Running it again upgrades the binary and keeps the
env file. Core JS/CSS can be packaged separately without rebuilding Rust;
see [frontend packages and build caching](docs/frontend-assets.md) for asset-only
updates, browser testing and rollback. Then fill in `/etc/discourse-rs/env`: `DATABASE_URL`,
`DISCOURSE_HOSTNAME` and `DISCOURSE_SECRET_KEY_BASE` (`openssl rand -hex
64`; without one the server generates one and keeps it in the database,
as Rails keeps it in Redis) and the `DISCOURSE_SMTP_*` relay.

The service owns its database and the tables in it, as Rails' database
user does: at start it creates its own `discourse_rs` schema, and jobs
reindex tables.

A new site:

1. Create the role and an empty database it owns, with the reference's
   collation:

   ```bash
   sudo -u postgres createuser discourse-rs
   sudo -u postgres createdb -O discourse-rs -T template0 -E UTF8 \
     --locale=en_US.UTF-8 discourse
   ```
2. `discourse-rs setup` makes the site, as `rake db:migrate` does on a
   fresh install: the vendored schema and what Discourse's db:seed
   creates (the system user, groups, categories, badges, the welcome,
   guidelines and admin guide topics; no other users), with the parts of
   db:seed that belong to the site made for it (VAPID keys,
   push_api_secret_key, notification_email from the hostname, the system
   users' random passwords). One transaction; a database with tables is
   refused. The vector extension needs a superuser, so run it as one
   with `--owner` naming the service's role, which then owns everything;
   it reads the env file for the database (a URL without a user, as
   env.example has it, reaches it as the superuser over the socket) and
   the hostname (the base url goes into the seeded topics and the VAPID
   keys):

   ```bash
   sudo systemd-run --pipe --wait -p User=postgres \
     -p EnvironmentFile=/etc/discourse-rs/env \
     /usr/local/bin/discourse-rs setup --owner discourse-rs
   ```

   (Or create the extension as a superuser first, `CREATE EXTENSION
   vector`, and run setup as the database's owner without `--owner`.)
3. The first admin. Either `discourse-rs admin create` (as `rake
   admin:create`: a new account for the email, or the existing one with a
   new password, activated and granted admin; no mail needed), the
   password from a file or standard input, never the command line. A new
   account gets UserNameSuggester's username for the email unless you pass
   `--username`; the password needs `min_password_length` (10), or
   `min_admin_password_length` (15) for a developer email, as Rails checks
   it:

   ```bash
   sudo systemd-run --pipe --wait -p User=discourse-rs \
     -p EnvironmentFile=/etc/discourse-rs/env \
     /usr/local/bin/discourse-rs admin create --email you@example.com \
       --username you < password.txt
   ```

   or put `DISCOURSE_DEVELOPER_EMAILS=you@example.com` in the env file
   with a working SMTP relay and register on the front page, which is
   the finish installation page until there is an admin; the account
   becomes the admin when it logs in after confirming its email.
4. `systemctl enable --now discourse-rs`, and add `deploy/Caddyfile` to
   Caddy's config with the real hostname. Plain starts never load
   anything.

Moving a forum over:

1. Restore the backup (`scripts/restore-backup`, above) and put its
   `uploads/` under `/var/lib/discourse-rs/public`.
2. Give the service its database. A restore run as the `postgres`
   superuser leaves the tables owned by `postgres`; `scripts/db-chown`
   hands the database and everything in it to the service's role
   (`REASSIGN OWNED BY postgres` can't, since the bootstrap superuser
   owns the system's objects too):

   ```bash
   sudo -u postgres createuser discourse-rs
   sudo -u postgres scripts/db-chown discourse discourse-rs
   ```
3. `DISCOURSE_SECRET_KEY_BASE` must be the Rails site's for its sessions
   to survive a cutover; Rails keeps it in redis when it is not
   configured (`rails runner 'puts GlobalSetting.safe_secret_key_base'`).
4. `systemctl enable --now discourse-rs`, and add `deploy/Caddyfile` to
   Caddy's config with the real hostname.

Several forums can run from one process, picked by hostname: see
[docs/multisite.md](docs/multisite.md#running-several-forums) for
multisite.yml, what changes for an existing forum and the connection
budget.

The server binds to loopback and trusts `X-Forwarded-For`, so only the
proxy may reach it. `systemctl stop` (SIGTERM) lets in-flight requests
finish. A release binary embeds the schema vendored at its tag; a backup
older than that needs a build from a checkout vendored at the backup's
commit.

## Deploying on NixOS

The flake builds the server (`packages.<system>.default`), what a
Discourse checkout supplied as `DISCOURSE_SRC` (`discourse-assets`: the
stock images, fonts and emoji at the vendored commit) and a NixOS module,
`services.discourse-rs`: the unit above with its hardening, PostgreSQL 18
with pgvector on the host, the job worker in the process, and optionally
Caddy in front. `nix build .#checks.x86_64-linux.vm -L` boots it in a VM,
makes a fresh site and its admin, logs in, posts, serves the assets and
checks the team-only lockdown.

A team-only forum on one VPS, from the host's flake:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    discourse-rs.url = "github:ducks/discourse-rs";
  };

  outputs = { nixpkgs, discourse-rs, ... }: {
    nixosConfigurations.forum = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        ./configuration.nix
        discourse-rs.nixosModules.default
        {
          services.discourse-rs = {
            enable = true;
            hostname = "forum.example.com";
            # Secrets, outside the store: a string, not a ./path.
            environmentFile = "/etc/discourse-rs/env";
            # The first admin, made on the first boot.
            initialAdmin = {
              email = "you@example.com";
              passwordFile = "/etc/discourse-rs/admin-password";
            };
            # Members only, and accounts only by invite.
            loginRequired = true;
            inviteOnly = true;
            caddy.enable = true;
          };
          networking.firewall.allowedTCPPorts = [ 80 443 ];
        }
      ];
    };
  };
}
```

Options (all under `services.discourse-rs`):

| Option | Default | |
|---|---|---|
| `enable` | `false` | |
| `package`, `assets` | the flake's builds | the binary; `DISCOURSE_SRC` |
| `hostname` | | `DISCOURSE_HOSTNAME`, and Caddy's site |
| `forceHttps` | `true` | `DISCOURSE_FORCE_HTTPS` |
| `listenAddress`, `port` | `127.0.0.1`, `8080` | `BIND_ADDR`; keep it on loopback |
| `database.createLocally` | `true` | PostgreSQL 18 + pgvector here, the database owned by the `discourse-rs` role, peer auth over the socket |
| `database.name` | `discourse` | |
| `database.url` | `null` | an external `DATABASE_URL` without a password (else put it in the env file) |
| `database.loadSchema` | `true` | `discourse-rs setup` on an empty local database: a fresh site |
| `initialAdmin.email`, `initialAdmin.passwordFile`, `initialAdmin.username` | `null` | the first admin, made by `discourse-rs admin create` while there is none; the password file goes in as a systemd credential; the username is optional |
| `environmentFile` | `null` | secrets: `DISCOURSE_SECRET_KEY_BASE`, `DISCOURSE_SMTP_*`, an external `DATABASE_URL`; also `DISCOURSE_DEVELOPER_EMAILS` |
| `loginRequired` | `false` | `DISCOURSE_LOGIN_REQUIRED=true`: members only |
| `inviteOnly` | `false` | `DISCOURSE_INVITE_ONLY=true`: accounts only by invite |
| `jobs.enable` | `true` | the job worker; off sets `DISCOURSE_RS_JOBS=off` |
| `letterAvatarFont` | NimbusSans, as `shell.nix` | `LETTER_AVATAR_FONT` |
| `extraEnvironment` | `{}` | more `DISCOURSE_*` globals, `RUST_LOG`; not for secrets |
| `caddy.enable` | `false` | a `services.caddy` virtual host as `deploy/Caddyfile` |

`loginRequired` and `inviteOnly` set globals, which shadow the site
settings of the same name as Rails' GlobalSetting does: while on, the
admin's settings page can't turn them off. Off leaves them to the site
settings.

Uploads live in `/var/lib/discourse-rs/public` (`PUBLIC_DIR`), backups
and the avatar cache in `/var/lib/discourse-rs/tmp` (`TMP_DIR`). The
local database is created with the `en_US.UTF-8` locale (the
reference's collation, as `scripts/db-load` creates it), so that locale
must be in `i18n.supportedLocales`; it is by default, and the module
refuses a configuration without it.

Bringing up a fresh site:

1. Write the secrets before the first switch (root-owned, read by
   systemd before it drops privileges):

   ```bash
   sudo install -d -m 755 /etc/discourse-rs
   sudo install -m 600 /dev/null /etc/discourse-rs/env
   echo "DISCOURSE_SECRET_KEY_BASE=$(openssl rand -hex 64)" \
     | sudo tee -a /etc/discourse-rs/env > /dev/null
   # and the relay's DISCOURSE_SMTP_ADDRESS, _PORT, _USER_NAME, _PASSWORD
   sudo install -m 600 /dev/null /etc/discourse-rs/admin-password
   # prints the password it keeps
   openssl rand -base64 24 | sudo tee /etc/discourse-rs/admin-password
   ```

2. `nixos-rebuild switch`. `discourse-rs-db-init.service` creates the
   role and the database and, while it has no tables, runs `discourse-rs
   setup --owner discourse-rs` as the `postgres` superuser: the vendored
   schema and what Discourse's db:seed creates on a new install (the
   system user, groups, the Uncategorized, Site Feedback, Staff and
   General categories, badges, the welcome, guidelines and admin guide
   topics; no other users), with the site's own VAPID keys,
   push_api_secret_key and system passwords, in one transaction, owned
   by the `discourse-rs` role. Then, while there is no admin, it runs
   `discourse-rs admin create` for `initialAdmin.email` (at least 10
   characters of password, 15 for a developer email, read from the credential, never the
   environment): the account is created, activated and granted admin, as
   `rake admin:create` does. It runs before every start and does
   nothing once the database has tables and an admin. Its log:
   `journalctl -u discourse-rs-db-init`.

   Without `initialAdmin`, the front page is the finish installation
   page until there is an admin: set `DISCOURSE_DEVELOPER_EMAILS` (in the
   env file or `extraEnvironment`) and SMTP, and register with one of
   those addresses; the account becomes the admin when it first logs in
   after confirming its email. Or run `discourse-rs admin create` by
   hand, as the service's user, with the password on standard input.

3. Log in with the admin's email and invite the team.

Moving an existing forum over instead: set `database.loadSchema = false`
so the database stays empty, then, with the server stopped
(`systemctl stop discourse-rs`), restore the backup by hand from a
checkout as "Serving a backup" describes, as the `postgres` user, and
give the service the restored tables, as in "Deploying":

```bash
sudo -u postgres scripts/restore-backup --force <backup.tar.gz> discourse <dir>
sudo -u postgres scripts/db-chown discourse discourse-rs
```

Then move the backup's `uploads/` into `/var/lib/discourse-rs/public`,
owned by `discourse-rs`. [docs/hosting-checklist.md](docs/hosting-checklist.md)
lists what to settle when picking the host.

## License

discourse-rs is a port of [Discourse](https://github.com/discourse/discourse),
which is licensed under the GNU General Public License version 2.0 or later.
discourse-rs is licensed under the GNU General Public License version 3.0 or
later (GPL-3.0-or-later); see [LICENSE](LICENSE).
