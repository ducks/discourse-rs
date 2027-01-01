//! Port of app/controllers/tags_controller.rb for anonymous users: the
//! per-tag topic lists (`/tag/...`, `/tags/c/...`) and the tags index.

use askama::Template;
use axum::Json;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::list::{ListKind, ListParams, ListScope, TagListRequest, list_document_for};
use crate::category::Category;
use crate::guardian::Guardian;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::tags::{Tag, visible_tags_where};
use crate::url::Urls;
use crate::{AppError, AppState, Unsupported};

/// How the tag was named in the path, which `page_params` echoes back in
/// the next-page URL.
enum TagRef {
    /// `/tag/:tag_slug/:tag_id`
    SlugId(String, i32),
    /// `/tag/:tag_id` (JSON only)
    Id(i32),
    /// `/tag/:tag_name` (legacy)
    Name(String),
}

struct TagPath {
    tag: TagRef,
    /// `/tags/c/*category_slug_path_with_id/...`
    category_path: Option<String>,
    /// `/none/` between the category and the tag
    no_subcategories: bool,
    /// `/l/:filter`
    filter: Option<String>,
    json: bool,
    /// `/tags/intersection/:tag_name/*additional_tag_names`: the tags after
    /// the first, empty on every other route.
    additional: Vec<String>,
}

/// Splits `/tag/...` and `/tags/c/...` paths the way the routes do.
fn parse_path(path: &str, with_category: bool) -> Result<TagPath, Unsupported> {
    let (path, json) = match path.strip_suffix(".json") {
        Some(p) => (p, true),
        None => (path, false),
    };
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut filter = None;
    if segments.len() >= 2 && segments[segments.len() - 2] == "l" {
        filter = Some(segments[segments.len() - 1].to_string());
        segments.truncate(segments.len() - 2);
    }
    if segments.is_empty() {
        return Err(Unsupported("tag path without a tag"));
    }
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let last = segments[segments.len() - 1];
    let tag = if numeric(last) && segments.len() >= 2 && (with_category || segments.len() == 2) {
        let id: i32 = last
            .parse()
            .map_err(|_| Unsupported("tag id out of range"))?;
        let slug = segments[segments.len() - 2].to_string();
        segments.truncate(segments.len() - 2);
        TagRef::SlugId(slug, id)
    } else if numeric(last) && !with_category {
        segments.pop();
        if !json {
            return Err(Unsupported("/tag/:tag_id without .json"));
        }
        TagRef::Id(
            last.parse()
                .map_err(|_| Unsupported("tag id out of range"))?,
        )
    } else {
        segments.pop();
        TagRef::Name(last.to_string())
    };
    let mut no_subcategories = false;
    let mut category_path = None;
    if with_category {
        match segments.last().copied() {
            Some("none") => {
                no_subcategories = true;
                segments.pop();
            }
            Some("all") => {
                segments.pop();
            }
            _ => {}
        }
        if segments.is_empty() {
            return Err(Unsupported("/tags/c/ without a category"));
        }
        category_path = Some(segments.join("/"));
    } else if !segments.is_empty() {
        return Err(Unsupported("unknown /tag/ route"));
    }
    Ok(TagPath {
        tag,
        category_path,
        no_subcategories,
        filter,
        json,
        additional: Vec::new(),
    })
}

/// Journey::Router::Utils.escape_segment: escape_path's set, "/" escaped.
const SEGMENT: &percent_encoding::AsciiSet = &super::chat_pages::PATH.add(b'/');

/// `Hash#to_query` of the request's query params, for the URL url_for
/// writes from `params`: each key's pairs, sorted.
fn to_query(pairs: &[(String, String)]) -> Result<String, Unsupported> {
    let mut params: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
    for (key, value) in pairs {
        let escaped = |k: &str| {
            format!(
                "{}={}",
                crate::ruby::cgi_escape(k),
                crate::ruby::cgi_escape(value)
            )
        };
        match key.find('[') {
            // A plain key overwrites what came before.
            None => {
                params.insert(key, vec![escaped(key)]);
            }
            Some(i) if &key[i..] == "[]" && !params.contains_key(&key[..i]) => {
                params.entry(key).or_default().push(escaped(key));
            }
            Some(_) => {
                return Err(Unsupported(
                    "nested query params on a tag intersection redirect",
                ));
            }
        }
    }
    let mut out: Vec<String> = params.into_values().map(|v| v.join("&")).collect();
    out.sort();
    Ok(out.join("&"))
}

/// `tags[]` from the query string, which TagsController#tag_params
/// prefers over the tag in the path (prefixed with it only on the
/// name-based routes, by TopicQueryParams).
///
/// `Array(params[:tags]).map(&:to_s)`: a hash (`tags[0]=nada`) becomes its
/// pairs as Ruby prints them, `["0", "nada"]`, a tag nothing carries.
fn query_tags(raw_query: Option<&str>) -> Result<Vec<String>, Unsupported> {
    let Some(q) = raw_query else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (k, v) in form_urlencoded::parse(q.as_bytes()) {
        if k == "tags[]" || k == "tags" {
            out.push(v.into_owned());
        } else if let Some(key) = k.strip_prefix("tags[").and_then(|k| k.strip_suffix(']')) {
            if [key, &v]
                .iter()
                .any(|s| s.contains(['"', '\\']) || !s.is_ascii())
            {
                return Err(Unsupported(
                    "tag hash params that Ruby's inspect would escape",
                ));
            }
            out.push(format!("[\"{key}\", \"{v}\"]"));
        }
    }
    Ok(out)
}

/// GET /tag/{*path}
#[allow(clippy::too_many_arguments)]
pub async fn show(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(path): Path<String>,
    Query(params): Query<ListParams>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    uri: axum::http::Uri,
    requested: Option<axum::Extension<super::RequestedUri>>,
) -> Result<Response, AppError> {
    // info, notifications and settings (super::tag_admin)
    if let Some(response) = super::tag_admin::get_sub(&state, &guardian, &path).await? {
        return Ok(response);
    }
    // /tag/:slug/:id/edit(/:tab): Ember's tag settings page.
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let edit_at = segments.iter().position(|s| *s == "edit");
    let edit_page = match edit_at {
        // /tag/:id/edit(/:tab)
        Some(1) => numeric(segments[0]) && segments.len() <= 3,
        // /tag/:slug/:id/edit(/:tab)
        Some(2) => numeric(segments[1]) && segments.len() <= 4,
        _ => false,
    };
    if edit_page {
        return Err(Unsupported("the tag settings page (/tag/:slug/:id/edit)").into());
    }
    let parsed = parse_path(&path, false)?;
    let fullpath = super::fullpath_of(requested.as_ref().map(|r| &r.0), &uri);
    show_list(
        state, guardian, parsed, params, raw_query, headers, uri, fullpath,
    )
    .await
}

/// GET /tags/c/{*path}
#[allow(clippy::too_many_arguments)]
pub async fn show_in_category(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(path): Path<String>,
    Query(params): Query<ListParams>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    uri: axum::http::Uri,
    requested: Option<axum::Extension<super::RequestedUri>>,
) -> Result<Response, AppError> {
    let parsed = parse_path(&path, true)?;
    let fullpath = super::fullpath_of(requested.as_ref().map(|r| &r.0), &uri);
    show_list(
        state, guardian, parsed, params, raw_query, headers, uri, fullpath,
    )
    .await
}

/// GET /tags/intersection/{*path}: `:tag_name/*additional_tag_names`, the
/// latest list of the topics carrying every tag. With one tag only the
/// `/tags/*tag_name` redirect answers, to `/tag/intersection/<tag>`.
#[allow(clippy::too_many_arguments)]
pub async fn show_intersection(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Path(path): Path<String>,
    Query(params): Query<ListParams>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    uri: axum::http::Uri,
    requested: Option<axum::Extension<super::RequestedUri>>,
) -> Result<Response, AppError> {
    let (names, json) = match path.strip_suffix(".json") {
        Some(p) => (p, true),
        None => (path.as_str(), false),
    };
    if names.ends_with(".rss") {
        return Err(Unsupported("a tag intersection's feed").into());
    }
    let mut names = names.split('/').filter(|s| !s.is_empty());
    let Some(tag_name) = names.next() else {
        return Ok(super::topics::not_found_response(&state));
    };
    let additional: Vec<String> = names.map(str::to_string).collect();
    if additional.is_empty() {
        let base_path = state.config.globals.relative_url_root();
        return Ok(redirect(
            &headers,
            format!("{base_path}/tag/intersection/{tag_name}"),
        ));
    }
    let parsed = TagPath {
        tag: TagRef::Name(tag_name.to_string()),
        category_path: None,
        no_subcategories: false,
        filter: None,
        json,
        additional,
    };
    let fullpath = super::fullpath_of(requested.as_ref().map(|r| &r.0), &uri);
    show_list(
        state, guardian, parsed, params, raw_query, headers, uri, fullpath,
    )
    .await
}

fn redirect(headers: &HeaderMap, location: String) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost");
    (
        StatusCode::MOVED_PERMANENTLY,
        [(header::LOCATION, format!("http://{host}{location}"))],
    )
        .into_response()
}

/// `show_#{filter}`.
#[allow(clippy::too_many_arguments)]
async fn show_list(
    state: AppState,
    guardian: Guardian,
    path: TagPath,
    params: ListParams,
    raw_query: Option<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    fullpath: String,
) -> Result<Response, AppError> {
    // Before the page's data is read (crate::bus::page_position).
    let bus_position = if path.json {
        String::new()
    } else {
        crate::bus::page_position(&state.bus).await?
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let not_found = || super::topics::not_found_response(&state);
    // ensure_tags_enabled
    if !settings.get("tagging_enabled")?.truthy() {
        return Ok(not_found());
    }
    let kind = match path.filter.as_deref() {
        None | Some("latest") => ListKind::Latest,
        Some("top") => ListKind::Top,
        Some("hot") => ListKind::Hot,
        // discourse-topic-voting's (TagsController#show_votes).
        Some("votes") => ListKind::Votes,
        // The members' lists (Discourse.filters less the anonymous ones).
        Some("new") => ListKind::New,
        Some("unread") => ListKind::Unread,
        Some("unseen") => ListKind::Unseen,
        Some("read") => ListKind::Read,
        Some("posted") => ListKind::Posted,
        Some("bookmarks") => ListKind::Bookmarks,
        Some(_) => return Err(Unsupported("a tag list filter outside Discourse.filters").into()),
    };
    // requires_login, but for the anonymous filters' lists.
    if let Some(response) = super::list::ensure_logged_in(&state, &guardian, kind) {
        return Ok(response);
    }
    let base_path = state.config.globals.relative_url_root().to_string();

    // set_category: missing or unreadable -> 404; no slug check. Off the
    // category routes the `category` param names one, a top-level slug or
    // id (Category.query_category), blank or not.
    let mut category = None;
    let mut param_category = None;
    let category_param = match &path.category_path {
        Some(_) => None,
        None => super::list::rack_params(&params.pairs)?.remove("category"),
    };
    if let Some(param) = category_param {
        let super::list::Param::Str(slug_or_id) = param else {
            return Err(Unsupported("a tag list's category param that is not a string").into());
        };
        let slug = if settings.get("slug_generation_method")?.to_s() == "encoded" {
            crate::ruby::cgi_escape(&slug_or_id)
        } else {
            slug_or_id.clone()
        };
        let id: Option<i32> = sqlx::query_scalar(
            "SELECT id FROM categories WHERE parent_category_id IS NULL \
             AND (slug = $1 OR id = $2) ORDER BY slug = $1 DESC, id LIMIT 1",
        )
        .bind(&slug)
        .bind(crate::ruby::to_i(&slug_or_id))
        .fetch_optional(&mut *conn)
        .await?;
        let found = match id {
            Some(id) => Category::find(&mut conn, id).await?,
            None => None,
        };
        let Some(c) = found else {
            return Ok(not_found());
        };
        if c.read_restricted
            && !guardian
                .secure_category_ids(&mut conn, &settings)
                .await?
                .contains(&c.id)
        {
            return Ok(not_found());
        }
        param_category = Some(c);
    }
    if let Some(slug_path) = &path.category_path {
        let max_nesting = settings.get("max_category_nesting")?.to_i();
        let found = Category::find_by_slug_path_with_id(&mut conn, slug_path, max_nesting).await?;
        let Some(c) = found else {
            // A category permalink for `c/<path>`: 301 under /tags, the
            // target (base path and all) then the tag name.
            if let Some(p) =
                crate::permalinks::find_by_url(&mut conn, &settings, &format!("c/{slug_path}"))
                    .await?
                && p.category_id.is_some()
                && crate::permalinks::can_see_target(&mut conn, &settings, &guardian, &p).await?
            {
                let target = crate::permalinks::target_url(&mut conn, &base_path, &p)
                    .await?
                    .unwrap_or_default();
                let tag_name = match &path.tag {
                    TagRef::Name(name) => name.as_str(),
                    _ => "",
                };
                return Ok(redirect(
                    &headers,
                    format!("{base_path}/tags{target}/{tag_name}"),
                ));
            }
            return Ok(not_found());
        };
        if c.read_restricted
            && !guardian
                .secure_category_ids(&mut conn, &settings)
                .await?
                .contains(&c.id)
        {
            return Ok(not_found());
        }
        category = Some(c);
    }

    // fetch_tag(raise_not_found: false)
    let (tag, found_by_name) = match &path.tag {
        TagRef::SlugId(_, id) | TagRef::Id(id) => {
            let by_id = match Tag::find(&mut conn, *id).await? {
                Some(t)
                    if t.visible_in_accessible_categories(&mut conn, &guardian, &settings)
                        .await? =>
                {
                    Some(t)
                }
                _ => None,
            };
            match by_id {
                Some(t) => (Some(t), false),
                None => (Tag::find_by_name(&mut conn, &id.to_string()).await?, true),
            }
        }
        TagRef::Name(name) => (Tag::find_by_name(&mut conn, name).await?, false),
    };
    if let Some(t) = &tag
        && !t.visible_to(&mut conn, &guardian, &settings).await?
    {
        return Ok(not_found());
    }
    let has_id = matches!(path.tag, TagRef::SlugId(..) | TagRef::Id(_));
    if has_id && tag.is_none() {
        return Ok(not_found());
    }

    if let Some(t) = &tag {
        let target = match t.target_tag_id {
            Some(target_id) if target_id != t.id => Tag::find(&mut conn, target_id).await?,
            _ => None,
        };
        // should_redirect_tag?: never for JSON; canonical URLs only when
        // the slug is off; legacy ones always.
        // A numeric-named tag reached through /tag/:tag_id keeps its URL,
        // and an intersection's first tag its name.
        let should_redirect = !path.json
            && path.additional.is_empty()
            && match &path.tag {
                TagRef::SlugId(slug, _) => *slug != t.slug_for_url(),
                TagRef::Id(_) => !found_by_name,
                TagRef::Name(_) => true,
            };
        if target.is_some() || should_redirect {
            let t = target.as_ref().unwrap_or(t);
            let filter = path.filter.as_deref().filter(|f| *f != "latest");
            // `if @filter_on_category`, however set_category found it.
            let mut url = match category.as_ref().or(param_category.as_ref()) {
                Some(c) => {
                    let category_path = c.full_slug(&mut conn).await?;
                    let mode = if path.no_subcategories { "none/" } else { "" };
                    format!(
                        "{base_path}/tags/c/{category_path}/{mode}{}/{}",
                        t.slug_for_url(),
                        t.id
                    )
                }
                None => t.url(&base_path),
            };
            if let Some(f) = filter {
                url.push_str(&format!("/l/{f}"));
            }
            if path.json {
                url.push_str(".json");
            }
            if let Some(q) = raw_query.as_deref().filter(|q| !q.is_empty()) {
                url.push_str(&format!("?{q}"));
            }
            return Ok(redirect(&headers, url));
        }
    }

    let tag_name = match (&tag, &path.tag) {
        (Some(t), _) => t.name.clone(),
        (None, TagRef::Name(name)) => name.clone(),
        (None, _) => unreachable!("id routes 404 without a tag"),
    };
    // An intersection that repeats a tag, or names the first again, goes
    // to the one without (`url_for(params)`, so the tag as it was given,
    // the query params sorted, and the tag's own list when none is left).
    if !path.additional.is_empty() {
        let mut trimmed: Vec<&String> = Vec::new();
        for name in &path.additional {
            if *name != tag_name && !trimmed.contains(&name) {
                trimmed.push(name);
            }
        }
        if trimmed.len() != path.additional.len() {
            let segment = |s: &str| percent_encoding::utf8_percent_encode(s, SEGMENT).to_string();
            let given = match &path.tag {
                TagRef::Name(name) => segment(name),
                _ => unreachable!("an intersection names its first tag"),
            };
            let mut url = if trimmed.is_empty() {
                format!("{base_path}/tag/{given}")
            } else {
                let rest: Vec<String> = trimmed.iter().map(|t| segment(t)).collect();
                format!("{base_path}/tags/intersection/{given}/{}", rest.join("/"))
            };
            if path.json {
                url.push_str(".json");
            }
            let query = to_query(&params.pairs)?;
            if !query.is_empty() {
                url.push_str(&format!("?{query}"));
            }
            let host = headers
                .get(header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("localhost");
            return Ok((
                StatusCode::FOUND,
                [(header::LOCATION, format!("http://{host}{url}"))],
            )
                .into_response());
        }
    }
    // tag_params: query tags[] win over the path tag, except that the
    // name-based routes prepend it (TopicQueryParams); an intersection's
    // other tags follow.
    let mut tags = query_tags(raw_query.as_deref())?;
    if tags.is_empty() {
        tags.push(tag_name.clone());
    } else if matches!(path.tag, TagRef::Name(_)) {
        tags.insert(0, tag_name.clone());
        tags.dedup();
    }
    tags.extend(path.additional.iter().cloned());
    let no_tags = tag_name == "none";
    let request = TagListRequest {
        tags: if no_tags { Vec::new() } else { tags },
        no_tags,
        name_route: matches!(path.tag, TagRef::Name(_)),
        category_param: param_category.as_ref().map(|c| c.slug_for_url()),
    };
    let action = path
        .filter
        .as_deref()
        .map(|f| format!("/l/{f}"))
        .unwrap_or_default();
    let list_path = match &category {
        Some(c) => {
            let category_path = c.full_slug(&mut conn).await?;
            match &path.tag {
                TagRef::SlugId(slug, id) => {
                    format!("{base_path}/tags/c/{category_path}/{slug}/{id}{action}")
                }
                TagRef::Id(_) => unreachable!("parsed as slug/id under a category"),
                TagRef::Name(name) => format!("{base_path}/tags/c/{category_path}/{name}{action}"),
            }
        }
        None => match &path.tag {
            TagRef::SlugId(slug, id) => format!("{base_path}/tag/{slug}/{id}{action}"),
            TagRef::Id(id) => format!("{base_path}/tag/{id}{action}"),
            TagRef::Name(name) => format!("{base_path}/tag/{name}{action}"),
        },
    };
    drop(conn);

    let (doc, settings) = match list_document_for(
        &state,
        &guardian,
        &params,
        ListScope {
            category: category.as_ref().or(param_category.as_ref()),
            no_subcategories: path.no_subcategories,
            kind,
            list_path: &list_path,
            tag_request: Some(&request),
            categories_page: false,
        },
    )
    .await?
    {
        Ok(doc) => doc,
        Err(message) => {
            return Ok(super::list::invalid_list_params(
                &state, &message, path.json,
            ));
        }
    };
    let mut conn = state.pool.acquire().await?;
    let empty = doc["topic_list"]["topics"]
        .as_array()
        .is_some_and(|t| t.is_empty());
    if empty && tag_name != "none" {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tags WHERE lower(name) = $1)")
                .bind(tag_name.to_lowercase())
                .fetch_one(&mut *conn)
                .await?;
        if !exists {
            // "tag not found", check_permalinks: the full path looked up.
            drop(conn);
            if let Some(redirect) =
                crate::permalinks::check(&state, &guardian, &headers, &fullpath).await?
            {
                return Ok(redirect);
            }
            return Ok(not_found());
        }
    }
    if path.json {
        return Ok(Json(doc).into_response());
    }
    let vs = super::session::viewer_state(&state, &headers, &settings, &guardian)?;
    let mut site = crate::html::Site::from_settings(&settings, &base_path)?;
    site.viewer = vs.viewer.clone();
    let intersection = !path.additional.is_empty();
    let active = match &category {
        None if !intersection => crate::sidebar::Active::Tag(tag_name.to_string()),
        _ => crate::sidebar::Active::None,
    };
    site.load_chrome(&mut conn, &state, &settings, &guardian, active)
        .await?;
    site.bus_position = bus_position;
    // TagShowRoute#setupController: the tag's searchContext (its id); a
    // tag in a category or with others is an intersection the port's search
    // can't scope.
    if category.is_none() && !intersection {
        let id: Option<i32> = sqlx::query_scalar("SELECT id FROM tags WHERE lower(name) = $1")
            .bind(tag_name.to_lowercase())
            .fetch_optional(&mut *conn)
            .await?;
        if let Some(id) = id {
            site.chrome.set_search_context("tag", &id.to_string());
        }
    }
    let mut page = crate::html::latest_page(
        &mut conn,
        site,
        &doc,
        &state.i18n,
        &settings,
        crate::html::ListRows {
            expand_all_pinned: true,
            hide_category: false,
            highlight_last_visited: super::list::highlights_last_visited(kind, &params),
        },
        // DiscoveryTopics' counts within the list's category and tag.
        &crate::html::ListFooterScope {
            filter: kind.name(),
            subset: params.last("subset"),
            category_id: category.as_ref().map(|c| c.id),
            no_subcategories: path.no_subcategories,
            tag_id: tag.as_ref().map(|t| t.id),
            tag_name: tag.as_ref().map(|t| t.name.as_str()),
        },
    )
    .await?;
    if let Some(c) = &category {
        page.heading = Some(
            crate::html::category_heading(&mut conn, &base_path, c, params.page.is_none()).await?,
        );
    }
    let token = page.chrome.tag_title_token(
        kind.name(),
        (tag_name != "none").then_some(tag_name.as_str()),
        category.as_ref().map(|c| c.name.as_str()),
    );
    page.title = crate::html::document_title(Some(&token), &page.site_title, "");
    // Navigation's "tags-page" and AddCategoryTagClasses' category and tag
    // classes, in the order the client ends up with them.
    let tag_class = format!(
        "tag-{}",
        tag.as_ref().map_or(tag_name.as_str(), |t| t.name.as_str())
    );
    match &category {
        Some(c) => {
            let class = format!("category-{}", c.slug_path(&mut conn).await?.join("-"));
            page.chrome
                .discovery_body_classes(&["tags-page", "category", &class, &tag_class]);
        }
        None if intersection => {
            page.chrome
                .discovery_body_classes(&[&tag_class, "tags-page", "tags-intersection"])
        }
        None => page
            .chrome
            .discovery_body_classes(&[&tag_class, "tags-page"]),
    }
    // DiscoveryListController#createTopic: the new topic starts with the
    // list's tags, `none` and `all` aside (composer.js filters them as
    // composer.openNewTopic does).
    let mut create_tags = vec![tag.as_ref().map_or(tag_name.clone(), |t| t.name.clone())];
    if intersection {
        // DNavigation on an intersection: the breadcrumbs with
        // TagsIntersectionChooser and no pills. The other tags are named as
        // the list names them (TagShowRoute#model), else as given.
        let listed = doc["topic_list"]["tags"].as_array();
        let mut tags = vec![crate::html::IntersectionTag {
            id: tag.as_ref().map(|t| t.id),
            name: tag.as_ref().map_or(tag_name.clone(), |t| t.name.clone()),
            slug: tag.as_ref().map(|t| t.slug_for_url()),
        }];
        tags.extend(path.additional.iter().map(|given| {
            let name = listed
                .into_iter()
                .flatten()
                .find(|t| {
                    t["name"]
                        .as_str()
                        .is_some_and(|n| n.to_lowercase() == given.to_lowercase())
                        || t["slug"].as_str() == Some(given)
                })
                .and_then(|t| t["name"].as_str())
                .unwrap_or(given);
            crate::html::IntersectionTag {
                id: None,
                name: name.to_string(),
                slug: None,
            }
        }));
        let options =
            crate::composer::view::TagChooser::load(&settings, &guardian)?.options(&state.i18n);
        page.breadcrumbs = crate::html::tags_intersection_breadcrumbs(&state.i18n, &options, &tags);
        create_tags.extend(tags.into_iter().skip(1).map(|t| t.name));
    } else {
        page.tag = Some(crate::html::TagHeading {
            name: tag_name.clone(),
            url: match &tag {
                Some(t) => t.url(&base_path),
                None => format!("{base_path}/tag/{tag_name}"),
            },
        });
    }
    create_tags.retain(|t| t != "none" && t != "all");
    page.create_tags = create_tags.join(",");
    // The tag's own page: its info and edit buttons, the TagInfo panel and
    // a member's notification level in it.
    if category.is_none()
        && !intersection
        && let Some(t) = &tag
    {
        let controls =
            super::tag_admin::tag_page_controls(&mut conn, &state, &settings, &guardian, t).await?;
        page.admin_controls = controls.buttons;
        page.tag_info = controls.info;
        page.category_controls = controls.notifications;
        // The tag's navigation: its breadcrumbs and filter pills.
        page.breadcrumbs = crate::html::tag_breadcrumbs(
            &state.i18n,
            crate::html::TagCrumb::Tag {
                name: &t.name,
                id: t.id,
            },
        );
        page.nav = crate::html::tag_nav_items(
            &state.i18n,
            &settings,
            &base_path,
            &t.url(&base_path),
            Some(t.id),
            kind.name(),
            page.chrome.tracking.as_ref(),
        )?;
    }
    // The untagged list: TagDrop's "no tags" and NavItem.pathFor's
    // `/tag/none/l/<filter>` pills, counted as the site's (no tag id).
    if category.is_none() && !intersection && tag.is_none() && no_tags {
        page.breadcrumbs =
            crate::html::tag_breadcrumbs(&state.i18n, crate::html::TagCrumb::Untagged);
        page.nav = crate::html::tag_nav_items(
            &state.i18n,
            &settings,
            &base_path,
            &format!("{base_path}/tag/none"),
            None,
            kind.name(),
            page.chrome.tracking.as_ref(),
        )?;
    }
    // A tag in a category: the category's navigation with the tag in its
    // drop and NavItem.pathFor's `/tags/c/<category>[/none]/<tag>` pills
    // (`none`, the untagged list, has no id).
    if let Some(c) = &category {
        let crumb = match &tag {
            Some(t) => crate::html::TagCrumb::Tag {
                name: &t.name,
                id: t.id,
            },
            None if no_tags => crate::html::TagCrumb::Untagged,
            None => crate::html::TagCrumb::All,
        };
        let categories = crate::topic_list_view::categories(&mut conn).await?;
        let list_cx = crate::topic_list_view::ListContext {
            i18n: &state.i18n,
            base_path: &base_path,
            now: chrono::Utc::now(),
            categories: &categories,
            expand_all_pinned: true,
            hide_category: false,
            member_trust_level: None,
            settings: crate::topic_list_view::ListSettings::load(&settings)?,
        };
        page.category_nav = true;
        page.breadcrumbs = crate::html::category_breadcrumbs(
            &list_cx,
            &settings,
            i64::from(c.id),
            path.no_subcategories,
            crumb,
        )?;
        let can_vote = crate::plugins::topic_voting::enabled(&settings)?
            && crate::plugins::topic_voting::category_votes(&mut conn, c.id).await?;
        let tag_path = match &tag {
            Some(t) => format!("{}/{}", t.slug_for_url(), t.id),
            None => tag_name.clone(),
        };
        page.nav = crate::html::category_nav_items(
            &state.i18n,
            &settings,
            &format!(
                "{base_path}/tags/c/{}{}/{tag_path}",
                c.full_slug(&mut conn).await?,
                if path.no_subcategories { "/none" } else { "" }
            ),
            c.id,
            path.no_subcategories,
            crumb,
            kind.name(),
            page.chrome.tracking.as_ref(),
            can_vote,
        )?;
    }
    // canonical_url: the canonical tag route for this action; the title
    // and description meta from rss_by_tag and the tag's description.
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let canonical = format!("{}{list_path}", urls.base_url_no_prefix()?);
    let title = state
        .i18n
        .t_with("rss_by_tag", &[("tag", &request.tags.join(" & "))])
        .unwrap_or_else(|| format!("Topics tagged {}", request.tags.join(" & ")));
    let mut description = None;
    if let Some(t) = &tag
        && t.visible_in_accessible_categories(&mut conn, &guardian, &settings)
            .await?
    {
        description = t.description.clone().filter(|d| !d.is_empty());
    }
    let description = description.unwrap_or_else(|| title.clone());
    let image = crate::html::site_opengraph_image(&mut conn, &urls).await?;
    let mut crawler = crate::html::Crawler::for_request(&urls, &uri, Some(canonical))?.with_meta(
        urls.settings.emojis(),
        &title,
        &description,
        image,
    );
    crawler.description = description;
    page.crawler = crawler;
    let body = page.render().map_err(crate::html::HtmlError::from)?;
    Ok(crate::html::crawler_response(
        body,
        &page.crawler,
        &settings,
        &vs,
    )?)
}

/// GET /tags(.json) -> tags#index with tags_listed_by_group off.
pub async fn index(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Response, AppError> {
    index_response(state, guardian, false, headers, Some(uri)).await
}

pub async fn index_json(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    index_response(state, guardian, true, headers, None).await
}

#[derive(sqlx::FromRow)]
struct CountRow {
    id: i32,
    name: String,
    slug: Option<String>,
    description: Option<String>,
    public_topic_count: i32,
    staff_topic_count: i32,
    pm_topic_count: i32,
}

impl CountRow {
    /// `tag_counts_json` entry; browsable tags have no target_tag.
    fn json(&self, staff_counts: bool, pm_count: bool) -> Value {
        let count = if staff_counts {
            self.staff_topic_count
        } else {
            self.public_topic_count
        };
        let mut out = json!({
            "id": self.id,
            "text": self.name,
            "name": self.name,
            "slug": self.slug.as_deref().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| format!("{}-tag", self.id)),
            "description": self.description,
            "count": count,
            "pm_only": count == 0 && self.pm_topic_count > 0,
            "target_tag": null,
        });
        if pm_count {
            out["pm_count"] = json!(self.pm_topic_count);
        }
        out
    }
}

const COUNT_COLUMNS: &str = "tags.id, tags.name, tags.slug, tags.description, \
    tags.public_topic_count, tags.staff_topic_count, tags.pm_topic_count";

async fn index_response(
    state: AppState,
    guardian: Guardian,
    json: bool,
    headers: HeaderMap,
    uri: Option<axum::http::Uri>,
) -> Result<Response, AppError> {
    // Before the page's data is read (crate::bus::page_position).
    let bus_position = if json {
        String::new()
    } else {
        crate::bus::page_position(&state.bus).await?
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    if !settings.get("tagging_enabled")?.truthy() {
        return Ok(super::topics::not_found_response(&state));
    }
    if settings.get("tags_listed_by_group")?.truthy() {
        return Err(Unsupported("tags_listed_by_group").into());
    }
    let count_column = guardian.tag_count_column(&settings)?;
    let staff_counts = count_column == "staff_topic_count";
    // show_pm_tags && display_personal_messages_tag_counts
    let pm_count = guardian.can_tag_pms(&settings)?
        && settings
            .get("display_personal_messages_tag_counts")?
            .truthy();
    // show_all_tags?: admins also get unused and PM-only tags.
    let used = if guardian.is_admin() {
        String::new()
    } else {
        format!(" AND tags.{count_column} > 0")
    };
    let visible = visible_tags_where(&guardian, &settings)?;
    // Tag.browsable(guardian).used_tags_in_regular_topics(guardian).order(:id)
    let tags: Vec<CountRow> = sqlx::query_as(&format!(
        "SELECT {COUNT_COLUMNS} FROM tags WHERE tags.target_tag_id IS NULL AND {visible} \
         {used} ORDER BY tags.id"
    ))
    .fetch_all(&mut *conn)
    .await?;
    let allowed = guardian.allowed_category_ids(&mut conn, &settings).await?;
    // Categories with category_tags among the allowed ones, by id; each
    // with its visible base tags minus the PM-only ones.
    let category_ids: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM categories WHERE id IN (SELECT category_id FROM category_tags WHERE category_id = ANY($1)) ORDER BY id",
    )
    .bind(&allowed)
    .fetch_all(&mut *conn)
    .await?;
    // without_pm_only_tags, skipped for admins.
    let pm_only = if guardian.is_admin() {
        String::new()
    } else {
        format!(" AND NOT (tags.pm_topic_count > 0 AND tags.{count_column} = 0)")
    };
    let mut category_names = Vec::new();
    let mut categories = Vec::new();
    for category_id in category_ids {
        let rows: Vec<CountRow> = sqlx::query_as(&format!(
            "SELECT {COUNT_COLUMNS} FROM tags JOIN category_tags ct ON ct.tag_id = tags.id \
             WHERE ct.category_id = $1 AND tags.target_tag_id IS NULL AND {visible} \
             {pm_only} ORDER BY ct.id"
        ))
        .bind(category_id)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            continue;
        }
        let name: String = sqlx::query_scalar("SELECT name FROM categories WHERE id = $1")
            .bind(category_id)
            .fetch_one(&mut *conn)
            .await?;
        category_names.push((i64::from(category_id), name));
        categories.push(json!({
            "id": category_id,
            "tags": rows.iter().map(|r| r.json(staff_counts, pm_count)).collect::<Vec<_>>(),
        }));
    }
    let doc = json!({
        "tags": tags.iter().map(|r| r.json(staff_counts, pm_count)).collect::<Vec<_>>(),
        "extras": { "categories": categories },
    });
    if json {
        return Ok(Json(doc).into_response());
    }
    let vs = super::session::viewer_state(&state, &headers, &settings, &guardian)?;
    let mut site =
        crate::html::Site::from_settings(&settings, state.config.globals.relative_url_root())?;
    site.viewer = vs.viewer.clone();
    site.load_chrome(
        &mut conn,
        &state,
        &settings,
        &guardian,
        crate::sidebar::Active::Tags,
    )
    .await?;
    site.bus_position = bus_position;
    let mut page = crate::html::tags_page(&state.i18n, site, &doc, &category_names);
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let title = state.i18n.t("tags.title").unwrap_or("Tags").to_string();
    let image = crate::html::site_opengraph_image(&mut conn, &urls).await?;
    let mut crawler = crate::html::Crawler::for_request(&urls, &uri.unwrap_or_default(), None)?
        .with_meta(urls.settings.emojis(), &title, &title, image);
    crawler.description = title;
    page.crawler = crawler;
    let body = page.render().map_err(crate::html::HtmlError::from)?;
    Ok(crate::html::crawler_response(
        body,
        &page.crawler,
        &settings,
        &vs,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tag_routes() {
        let p = parse_path("howto.json", false).unwrap();
        assert!(matches!(p.tag, TagRef::Name(ref n) if n == "howto"));
        assert!(p.json && p.filter.is_none());

        let p = parse_path("howto/3/l/top", false).unwrap();
        assert!(matches!(p.tag, TagRef::SlugId(ref s, 3) if s == "howto"));
        assert_eq!(p.filter.as_deref(), Some("top"));

        let p = parse_path("3.json", false).unwrap();
        assert!(matches!(p.tag, TagRef::Id(3)));
        assert!(parse_path("3", false).is_err());

        let p = parse_path("general/4/none/howto/3.json", true).unwrap();
        assert_eq!(p.category_path.as_deref(), Some("general/4"));
        assert!(p.no_subcategories);
        assert!(matches!(p.tag, TagRef::SlugId(ref s, 3) if s == "howto"));

        let p = parse_path("general/sub-general/34/howto", true).unwrap();
        assert_eq!(p.category_path.as_deref(), Some("general/sub-general/34"));
        assert!(matches!(p.tag, TagRef::Name(ref n) if n == "howto"));
    }
}
