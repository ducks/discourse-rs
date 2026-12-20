//! The admin API keys pages (templates/admin-api-keys.gjs): the page
//! header with Add API key and the Settings and API keys tabs (none on a
//! key's page) over ApiKeysList and ApiKeyItem, ApiKeysShow, ApiKeysNew's
//! form (no header there, as the reference draws it on load), or the
//! user_api category's AdminAreaSettings. static/js/admin-api-keys.js does
//! what the components do.

use serde_json::Value;

use crate::admin::form_kit as fk;
use crate::admin::ui::{Action, Button, tr};
use crate::admin::view::{AdminCx, Crumb, PageHeader, t};
use crate::topic_list_view::{escape, icon};

/// Which page.
#[derive(Clone, Copy, PartialEq)]
pub enum Tab {
    Index,
    Settings,
    Show,
    New,
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

/// The page: the header (none on New), then the outlet's content in the
/// main area.
pub fn render(cx: &AdminCx, tab: Tab, content: &str) -> String {
    let main =
        format!("<div class=\"admin-container admin-config-page__main-area\">{content}</div>");
    if tab == Tab::New {
        return main;
    }
    let title = t(cx.i18n, "admin.config.api_keys.title");
    let mut crumbs = vec![
        Crumb {
            label: t(cx.i18n, "admin_title"),
            path: "/admin",
        },
        Crumb {
            label: title.clone(),
            path: "/admin/api/keys",
        },
    ];
    if tab == Tab::Settings {
        crumbs.push(Crumb {
            label: t(cx.i18n, "settings"),
            path: "/admin/api/keys/settings",
        });
    }
    let tabs = (tab != Tab::Show).then(|| {
        crate::admin::ui::tabs(
            cx,
            &[
                (
                    "admin-api-keys-tabs__settings",
                    "/admin/api/keys/settings",
                    "settings",
                    tab == Tab::Settings,
                ),
                (
                    "admin-api-keys-tabs__index",
                    "/admin/api/keys",
                    "admin.config.api_keys.title",
                    tab == Tab::Index,
                ),
            ],
        )
    });
    let actions = crate::admin::ui::actions(
        cx,
        "d-page-header",
        &[Action::Primary(Button {
            label: tr(cx, "admin.api_keys.add"),
            href: Some("/admin/api/keys/new"),
            ..Default::default()
        })],
    );
    let header = PageHeader {
        crumbs,
        title,
        actions,
        description: Some(escape(&t(
            cx.i18n,
            "admin.config.api_keys.header_description",
        ))),
        learn_more_url: None,
        tabs,
    }
    .render(cx);
    format!("{header}{main}")
}

/// ApiKeyItem's SCOPE_ICONS
fn scope_icon(mode: &str) -> &'static str {
    match mode {
        "global" => "globe",
        "read_only" => "eye",
        _ => "bullseye",
    }
}

/// `truncatedKey`
fn truncated(key: &Value) -> String {
    format!("{} ...", s(&key["truncated_key"]))
}

fn user_link(cx: &AdminCx, user: &Value, with_name: bool) -> String {
    format!(
        "<a href=\"{}/admin/users/{}/{}\">{}{}</a>",
        cx.base_path,
        user["id"].as_i64().unwrap_or(0),
        escape(s(&user["username"])),
        crate::admin::ui::avatar(user),
        if with_name {
            format!(" {}", escape(s(&user["username"])))
        } else {
            String::new()
        }
    )
}

/// `formatApiKeyExpiry`: the time in moment's format, drawn in the
/// viewer's zone, or Never.
fn expiry(cx: &AdminCx, expires_at: &Value, format: &str) -> String {
    match crate::admin::ui::time(expires_at) {
        Some(at) => {
            let (attr, text) =
                crate::viewer_dates::text(cx, &format!("%{{{}:{format}}}", at.timestamp_millis()));
            format!("<span{attr}>{text}</span>")
        }
        None => escape(&t(cx.i18n, "admin.api.never_expires")),
    }
}

/// ApiKey's `expired`: an expiry that has passed.
fn expired(key: &Value) -> bool {
    crate::admin::ui::time(&key["expires_at"]).is_some_and(|at| at <= crate::clock::now())
}

fn filter<'a>(filters: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
    filters
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.as_str())
}

/// ApiKeysList: the filters it is narrowed by (with Show all), then the
/// keys' table, or AdminConfigAreaEmptyList.
pub fn list(cx: &AdminCx, keys: &[Value], filters: &[(&'static str, String)]) -> String {
    let mut out = String::from("<div class=\"container admin-api_keys\">");
    let created_by = filter(filters, "created_by_id");
    let username = filter(filters, "username");
    let uses_default = filter(filters, "uses_default");
    if created_by.is_some() || username.is_some() || uses_default.is_some() {
        out.push_str("<div class=\"admin-api_keys__filter\">");
        if created_by.is_some() {
            out.push_str(&format!(
                "<div>{}</div>",
                escape(&t(cx.i18n, "admin.bot_roles.key_filter"))
            ));
        }
        if let Some(u) = username {
            out.push_str(&format!(
                "<div>{}</div>",
                escape(
                    &cx.i18n
                        .t_with("admin.api_keys.filtered_by_username", &[("username", u)])
                        .unwrap_or_default()
                )
            ));
        }
        if uses_default.is_some() {
            out.push_str(&format!(
                "<div>{}</div>",
                escape(&t(cx.i18n, "admin.api_keys.filtered_by_uses_default"))
            ));
        }
        out.push_str(&format!(
            "<a class=\"btn btn-transparent btn-small\" href=\"{}/admin/api/keys\">{}{}</a></div>",
            cx.base_path,
            icon("xmark", None),
            escape(&t(cx.i18n, "admin.api_keys.show_all"))
        ));
    }
    if keys.is_empty() {
        if created_by.is_some() {
            out.push_str(&empty_label(cx, "admin.bot_roles.no_created_keys"));
        } else if username.is_some() {
            out.push_str(&empty_label(cx, "admin.api_keys.no_keys_for_user"));
        } else if uses_default.is_some() {
            out.push_str(&empty_label(cx, "admin.api_keys.no_keys_using_default"));
        } else {
            out.push_str(&crate::admin::ui::empty_list(
                cx,
                "admin-api_keys__add-api_key",
                "admin.api_keys.add",
                "/admin/api/keys/new",
                "admin.api_keys.no_api_keys",
            ));
        }
        out.push_str("</div>");
        return out;
    }
    out.push_str("<table class=\"d-table admin-api_keys__items\"><thead class=\"d-table__header\"><tr class=\"d-table__row\">");
    for key in [
        "admin.api.key",
        "admin.api.user",
        "admin.api.scope",
        "admin.api_keys.ip_access.title",
        "admin.api.created",
        "admin.api.last_used",
        "admin.api.expires",
    ] {
        out.push_str(&format!(
            "<th class=\"d-table__header-cell\">{}</th>",
            escape(&t(cx.i18n, key))
        ));
    }
    out.push_str(
        "<th class=\"d-table__header-cell\"></th></tr></thead><tbody class=\"d-table__body\">",
    );
    for key in keys {
        out.push_str(&item(cx, key));
    }
    out.push_str("</tbody></table></div>");
    out
}

/// AdminConfigAreaEmptyList with only its label.
fn empty_label(cx: &AdminCx, key: &str) -> String {
    format!(
        "<div class=\"admin-config-area-empty-list\"><span class=\"admin-config-area-empty-list__title\">{}</span></div>",
        t(cx.i18n, key)
    )
}

fn mobile_label(cx: &AdminCx, key: &str) -> String {
    format!(
        "<div class=\"d-table__mobile-label\">{}</div>",
        escape(&t(cx.i18n, key))
    )
}

/// ApiKeyItem's IP_ACCESS_ICONS
fn ip_access_icon(access: &str) -> Option<&'static str> {
    match access {
        "blocked" => Some("ban"),
        "any" => Some("globe"),
        "restricted" => Some("shield-halved"),
        _ => None,
    }
}

fn status_label(class: &str, text: &str) -> String {
    format!(
        "<div class=\"status-label {class}\"><div class=\"status-label-indicator\"></div><div class=\"status-label-text\">{}</div></div>",
        escape(text)
    )
}

/// ApiKeyItem
fn item(cx: &AdminCx, key: &Value) -> String {
    let id = key["id"].as_i64().unwrap_or(0);
    let mode = s(&key["scope_mode"]);
    let revoked = !key["revoked_at"].is_null();
    let mut out = format!(
        "<tr class=\"d-table__row\" data-api-key-id=\"{id}\"><td class=\"d-table__cell --overview key\">"
    );
    // shortDescription: past 39 characters, the first 40 and an ellipsis.
    let full = s(&key["description"]);
    let description = if full.encode_utf16().count() < 40 {
        full.to_string()
    } else {
        format!(
            "{}...",
            String::from_utf16_lossy(&full.encode_utf16().take(40).collect::<Vec<_>>())
        )
    };
    if !description.is_empty() {
        out.push_str(&format!(
            "<a class=\"d-table__overview-name key-description\" href=\"{}/admin/api/keys/{id}\">{}</a>",
            cx.base_path,
            escape(&description)
        ));
    }
    out.push_str(&format!(
        "<div class=\"d-table__value-wrapper\">{}",
        escape(&truncated(key))
    ));
    if revoked {
        out.push_str(&status_label(
            "--inactive",
            &t(cx.i18n, "admin.api.revoked"),
        ));
    } else if expired(key) {
        out.push_str(&status_label(
            "--inactive",
            &t(cx.i18n, "admin.api.expired"),
        ));
    }
    out.push_str("</div></td>");
    out.push_str(&format!(
        "<td class=\"d-table__cell --detail key-user\">{}{}</td>",
        mobile_label(cx, "admin.api.user"),
        if key["user"].is_object() {
            user_link(cx, &key["user"], false)
        } else {
            escape(&t(cx.i18n, "admin.api.all_users"))
        }
    ));
    out.push_str(&format!(
        "<td class=\"d-table__cell --detail key-scope\">{}<div class=\"d-table__value-wrapper\">{}{}</div></td>",
        mobile_label(cx, "admin.api.scope"),
        icon(scope_icon(mode), None),
        escape(&t(cx.i18n, &format!("admin.api.scopes.{mode}")))
    ));
    let access = s(&key["ip_access"]);
    let access_html = match ip_access_icon(access) {
        None => String::new(),
        Some(_) if access == "blocked" => status_label(
            "--critical",
            &t(cx.i18n, "admin.api_keys.ip_access.blocked"),
        ),
        Some(name) => format!(
            "<div class=\"d-table__value-wrapper\">{}{}</div>",
            icon(name, None),
            escape(&t(cx.i18n, &format!("admin.api_keys.ip_access.{access}")))
        ),
    };
    out.push_str(&format!(
        "<td class=\"d-table__cell --detail key-ip-access\">{}{access_html}</td>",
        mobile_label(cx, "admin.api_keys.ip_access.title"),
    ));
    out.push_str(&format!(
        "<td class=\"d-table__cell --detail key-created\">{}<div class=\"d-table__value-wrapper\">{}{}</div></td>",
        mobile_label(cx, "admin.api.created"),
        if key["created_by"].is_object() {
            user_link(cx, &key["created_by"], false)
        } else {
            String::new()
        },
        crate::admin::ui::time(&key["created_at"])
            .map(|at| crate::admin::ui::format_date(cx, at, false))
            .unwrap_or_default()
    ));
    out.push_str(&format!(
        "<td class=\"d-table__cell --detail key-last-used\">{}{}</td>",
        mobile_label(cx, "admin.api.last_used"),
        match crate::admin::ui::time(&key["last_used_at"]) {
            Some(at) => crate::admin::ui::format_date(cx, at, false),
            None => escape(&t(cx.i18n, "admin.api.never_used")),
        }
    ));
    out.push_str(&format!(
        "<td class=\"d-table__cell --detail key-expires\">{}{}</td>",
        mobile_label(cx, "admin.api.expires"),
        expiry(cx, &key["expires_at"], "ll")
    ));
    let menu_item = if revoked {
        Button {
            class: "api-key-item__undo-revoke",
            icon: Some("arrow-rotate-left"),
            label: tr(cx, "admin.api_keys.undo_revoke"),
            title: tr(cx, "admin.api.undo_revoke"),
            ..Default::default()
        }
    } else {
        Button {
            class: "btn-danger api-key-item__revoke",
            icon: Some("xmark"),
            label: tr(cx, "admin.api_keys.revoke"),
            title: tr(cx, "admin.api.revoke"),
            ..Default::default()
        }
    };
    out.push_str(&format!(
        "<td class=\"d-table__cell --controls key-controls\"><div class=\"d-table__cell-actions\">{}{}</div></td></tr>",
        Button {
            class: "btn-default btn-small",
            label: tr(cx, "admin.api_keys.edit"),
            title: tr(cx, "admin.api.show_details"),
            href: Some(&format!("/admin/api/keys/{id}")),
            ..Default::default()
        }
        .render(),
        crate::admin::ui::menu(
            "btn-default",
            "api_key-menu",
            "ellipsis-vertical",
            &t(cx.i18n, "admin.config_areas.user_fields.more_options.title"),
            &format!(
                "<ul class=\"dropdown-menu\"><li class=\"dropdown-menu__item\">{}</li></ul>",
                menu_item.render()
            )
        )
    ));
    out
}

/// AdminFormRow
fn form_row(cx: &AdminCx, label: &str, inner: &str) -> String {
    format!(
        "<div class=\"row\"><div class=\"form-element label-area\"><label>{}</label></div><div class=\"form-element input-area\">{inner}</div></div>",
        escape(&t(cx.i18n, label))
    )
}

/// ApiKeysShow
pub fn show(cx: &AdminCx, key: &Value) -> String {
    let mut out = crate::admin::ui::back_button(cx, "/admin/api/keys", "admin.api_keys.back");
    out.push_str(&format!(
        "<div class=\"api-key api-key-show\" data-api-key-id=\"{}\" data-description=\"{}\" data-allowed-ips=\"{}\" data-default-allowed-ips=\"{}\" data-allowed-ips-invalid=\"{}\" data-default-allowed-ips-invalid=\"{}\">",
        key["id"].as_i64().unwrap_or(0),
        escape(s(&key["description"])),
        escape(&key["allowed_ips"].to_string()),
        escape(&key["default_allowed_ips"].to_string()),
        key["allowed_ips_invalid"].as_bool().unwrap_or(false),
        key["default_allowed_ips_invalid"].as_bool().unwrap_or(false),
    ));
    out.push_str(&form_row(cx, "admin.api.key", &escape(&truncated(key))));
    let description = match s(&key["description"]) {
        "" => t(cx.i18n, "admin.api.no_description"),
        d => d.to_string(),
    };
    out.push_str(&form_row(
        cx,
        "admin.api.description",
        &format!(
            "<span>{}</span><div class=\"controls\">{}</div>",
            escape(&description),
            Button {
                class: "btn-default api-key-show__edit-description",
                label: tr(cx, "admin.api_keys.edit"),
                ..Default::default()
            }
            .render()
        ),
    ));
    out.push_str(&form_row(
        cx,
        "admin.api.user",
        &if key["user"].is_object() {
            user_link(cx, &key["user"], true)
        } else {
            escape(&t(cx.i18n, "admin.api.all_users"))
        },
    ));
    let date = |k: &str| {
        crate::admin::ui::time(&key[k])
            .map(|at| crate::admin::ui::format_date(cx, at, true))
            .unwrap_or_default()
    };
    out.push_str(&form_row(cx, "admin.api.created", &date("created_at")));
    out.push_str(&form_row(cx, "admin.api.updated", &date("updated_at")));
    out.push_str(&form_row(
        cx,
        "admin.api.last_used",
        &if key["last_used_at"].is_null() {
            escape(&t(cx.i18n, "admin.api.never_used"))
        } else {
            date("last_used_at")
        },
    ));
    let mut expires = expiry(cx, &key["expires_at"], "lll");
    if expired(key) {
        expires.push_str(&format!(" ({})", escape(&t(cx.i18n, "admin.api.expired"))));
    }
    out.push_str(&form_row(cx, "admin.api.expires", &expires));
    out.push_str(&format!(
        "<div class=\"row api-key-show__allowed-ips-row\"><div class=\"form-element label-area\"><label>{}</label></div><div class=\"form-element input-area\"><div class=\"api-key-show__ip-access\">{}{}</div></div></div>",
        escape(&t(cx.i18n, "admin.api.ip.title")),
        ip_summary(cx, &IpSummary::of_key(key), false),
        Button {
            class: "btn-default api-key-show__edit-ips",
            label: tr(cx, "admin.api_keys.edit"),
            ..Default::default()
        }
        .render()
    ));
    let revoked = if key["revoked_at"].is_null() {
        format!(
            "<span>{}</span><div class=\"controls\">{}</div>",
            escape(&t(cx.i18n, "no_value")),
            Button {
                class: "btn-danger api-key-show__revoke",
                label: tr(cx, "admin.api.revoke"),
                ..Default::default()
            }
            .render()
        )
    } else {
        format!(
            "{}<div class=\"controls\">{}{}</div>",
            date("revoked_at"),
            Button {
                class: "btn-default api-key-show__undo-revoke",
                label: tr(cx, "admin.api.undo_revoke"),
                ..Default::default()
            }
            .render(),
            Button {
                class: "btn-danger api-key-show__delete",
                label: tr(cx, "admin.api.delete"),
                ..Default::default()
            }
            .render()
        )
    };
    out.push_str(&form_row(cx, "admin.api.revoked", &revoked));
    let scopes = key["api_key_scopes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !scopes.is_empty() {
        out.push_str(&format!(
            "<h2 class=\"scopes-title\">{}</h2><table class=\"scopes-table grid\"><thead><tr>",
            escape(&t(cx.i18n, "admin.api.scopes.title"))
        ));
        for k in [
            "admin.api.scopes.resource",
            "admin.api.scopes.action",
            "admin.api.scopes.allowed_urls",
            "admin.api.scopes.allowed_parameters",
        ] {
            out.push_str(&format!("<td>{}</td>", escape(&t(cx.i18n, k))));
        }
        out.push_str("</tr></thead><tbody>");
        for scope in &scopes {
            let resource = s(&scope["resource"]);
            let mut params = String::new();
            for p in scope["parameters"].as_array().into_iter().flatten() {
                let p = s(p);
                let allowed = &scope["allowed_parameters"][p];
                let value = match allowed {
                    Value::Array(a) if !a.is_empty() => a
                        .iter()
                        .map(|v| s(v).to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                    Value::String(v) if !v.is_empty() => v.clone(),
                    _ => t(cx.i18n, "admin.api.scopes.any_parameter"),
                };
                params.push_str(&format!(
                    "<div><b>{}:</b> {}</div>",
                    escape(p),
                    escape(&value)
                ));
            }
            out.push_str(&format!(
                "<tr><td>{}</td><td>{} {}</td><td>{}</td><td>{params}</td></tr>",
                escape(resource),
                escape(s(&scope["action"])),
                fk::tooltip_trigger(
                    &t(
                        cx.i18n,
                        &format!(
                            "admin.api.scopes.descriptions.{resource}.{}",
                            s(&scope["key"])
                        )
                    ),
                    "scope-tooltip"
                ),
                urls_button(&scope["urls"])
            ));
        }
        out.push_str("</tbody></table>");
    }
    out.push_str("</div>");
    out
}

/// The scope's Allowed URLs button, its URLs for the modal.
fn urls_button(urls: &Value) -> String {
    Button {
        class: "btn-info",
        icon: Some("link"),
        attrs: format!(" data-urls=\"{}\"", escape(&urls.to_string())),
        ..Default::default()
    }
    .render()
}

/// ApiKeysNew: the form (description, user level, scope; the user
/// chooser and the granular scopes' table shown by the script when their
/// mode is picked), the scopes in a template for it.
pub fn new(cx: &AdminCx, scopes: &Value, defaults: &[String], default_invalid: bool) -> String {
    let mut form = fk::Field {
        name: "description",
        control: "input",
        title: Some(t(cx.i18n, "admin.api.description")),
        format: Some("large"),
        inner: fk::input("description", "", "text", None, false),
        ..Default::default()
    }
    .render();
    form.push_str(
        &fk::Field {
            name: "user_mode",
            control: "select",
            title: Some(t(cx.i18n, "admin.api.user_mode")),
            format: Some("large"),
            inner: fk::select(
                "user_mode",
                &[
                    ("all".into(), t(cx.i18n, "admin.api.all_users")),
                    ("single".into(), t(cx.i18n, "admin.api.single_user")),
                ],
                "all",
                None,
                false,
            ),
            ..Default::default()
        }
        .render(),
    );
    form.push_str(&format!(
        "<template class=\"api-keys-new__user-field\">{}</template>",
        fk::Field {
            name: "user",
            control: "custom",
            title: Some(t(cx.i18n, "admin.api.user")),
            format: Some("large"),
            inner: user_chooser(cx),
            ..Default::default()
        }
        .render()
    ));
    form.push_str(
        &fk::Field {
            name: "scope_mode",
            control: "select",
            title: Some(t(cx.i18n, "admin.api.scope_mode")),
            format: Some("large"),
            inner: fk::select(
                "scope_mode",
                &["global", "read_only", "granular"]
                    .iter()
                    .map(|m| (m.to_string(), t(cx.i18n, &format!("admin.api.scopes.{m}"))))
                    .collect::<Vec<_>>(),
                "global",
                None,
                false,
            ),
            ..Default::default()
        }
        .render(),
    );
    form.push_str(&format!(
        "<template class=\"api-keys-new__scopes\">{}</template>",
        scopes_table(cx, scopes)
    ));
    form.push_str(&expiry_fields(cx));
    form.push_str(&ip_fields(cx, defaults, default_invalid));
    form.push_str(&fk::actions(&format!(
        "{}{}",
        fk::submit("save", &t(cx.i18n, "admin.api_keys.save")),
        fk::button(
            "btn-default",
            &t(cx.i18n, "admin.api_keys.cancel"),
            Some("/admin/api/keys")
        )
    )));
    format!(
        "{}<div class=\"admin-config-area\"><div class=\"admin-config-area__primary-content\"><div class=\"admin-config-area-card\"><div class=\"conditional-loading-section\">{}</div></div></div></div>",
        crate::admin::ui::back_button(cx, "/admin/api/keys", "admin.api_keys.back"),
        fk::form("", &form)
    )
}

/// EmailGroupUserChooser (maximum one), closed: its filter is drawn in
/// the body as it opens.
fn user_chooser(cx: &AdminCx) -> String {
    format!(
        "<div class=\"form-kit__control-custom\"><details class=\"select-kit multi-select user-chooser email-group-user-chooser\" data-placeholder=\"{}\"{}><summary class=\"select-kit-header multi-select-header\" data-name=\"\" tabindex=\"0\"><div class=\"select-kit-header-wrapper\"><span class=\"formatted-selection\">{}</span>{}</div></summary><div class=\"select-kit-body\"></div></details></div>",
        escape(&t(cx.i18n, "admin.api.user_placeholder")),
        crate::admin::ui::chooser_labels(cx),
        escape(&t(cx.i18n, "select_kit.default_header_text")),
        icon("plus", Some("angle-icon"))
    )
}

/// The granular scopes' table: each resource's scopes with their
/// checkbox, URLs button and parameters.
fn scopes_table(cx: &AdminCx, scopes: &Value) -> String {
    // FormKit's Object and Collection divs sit inside the tbody, which
    // markup can't hold: admin-api-keys.js wraps the rows by their
    // data-resource as it inserts the table.
    let mut out = format!(
        "<h2 class=\"scopes-title\">{}</h2><p>{}</p><table class=\"scopes-table grid\"><thead><tr><td></td><td>{}</td><td>{}</td></tr></thead><tbody>",
        escape(&t(cx.i18n, "admin.api.scopes.title")),
        escape(&t(cx.i18n, "admin.api.scopes.description")),
        escape(&t(cx.i18n, "admin.api.scopes.allowed_urls")),
        escape(&t(cx.i18n, "admin.api.scopes.optional_allowed_parameters"))
    );
    let mut resources: Vec<(&String, &Value)> = scopes
        .as_object()
        .map(|o| o.iter().filter(|(k, _)| k.as_str() != "global").collect())
        .unwrap_or_default();
    resources.sort_by(|a, b| a.0.cmp(b.0));
    for (resource, list) in resources {
        out.push_str(&format!(
            "<tr class=\"scope-resource-name\" data-resource=\"{r}\"><td><b>{r}</b></td><td></td><td></td><td></td></tr>",
            r = escape(resource)
        ));
        for (index, scope) in list.as_array().into_iter().flatten().enumerate() {
            let key = s(&scope["key"]);
            let name = format!("scopes.{resource}.{index}");
            let checkbox = fk::Field {
                name: &format!("{name}.enabled"),
                control: "checkbox",
                inner: fk::checkbox(
                    &format!("{name}.enabled"),
                    false,
                    Some(key),
                    Some(&t(
                        cx.i18n,
                        &format!("admin.api.scopes.descriptions.{resource}.{key}"),
                    )),
                    false,
                ),
                ..Default::default()
            }
            .render();
            let params: String = scope["params"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    let p = s(p);
                    let field = format!("{name}.params.{p}");
                    fk::Field {
                        name: &field,
                        control: "input",
                        inner: fk::input(&field, "", "text", Some(p), false),
                        ..Default::default()
                    }
                    .render()
                })
                .collect();
            out.push_str(&format!(
                "<tr data-resource=\"{r}\" data-scope-id=\"{r}:{}\"><td>{checkbox}</td><td>{}</td><td><div class=\"form-kit__object\">{params}</div></td></tr>",
                escape(key),
                urls_button(&scope["urls"]),
                r = escape(resource)
            ));
        }
    }
    out.push_str("</tbody></table>");
    out
}

/// The strings admin-api-keys.js shows.
pub fn strings(cx: &AdminCx) -> String {
    crate::admin::ui::strings(
        cx,
        "admin-api-keys-strings",
        &[
            "admin.api.scopes.allowed_urls",
            "admin.api.scopes.one_or_more",
            "admin.api.scopes.title",
            "admin.api.not_shown_again",
            "admin.api.description",
            "admin.api.scope_mode",
            "admin.api.scopes.global",
            "admin.api.scopes.read_only",
            "admin.api.scopes.granular",
            "admin.api.description_placeholder",
            "admin.api_keys.copy_key",
            "admin.api_keys.continue",
            "admin.api_keys.save",
            "admin.api_keys.cancel",
            "admin.api_keys.edit",
            "admin.api_keys.key_copied_to_clipboard",
            "form_kit.errors.required",
            "generic_error",
            "admin.api.allowed_ips",
            "admin.api.expires",
            "admin.api.never_expires",
            "admin.api.expiry.until",
            "admin.api.expiry.timezone",
            "admin.api.expiry.future",
            "admin.api.ip.title",
            "admin.api.ip.site",
            "admin.api.ip.only",
            "admin.api.ip.extend",
            "admin.api.ip.block",
            "admin.api.ip.required",
            "admin.api.ip.any",
            "admin.api.ip.entries.one",
            "admin.api.ip.entries.other",
            "admin.api.ip.invalid",
            "admin.api.ip.blocked",
            "admin.api.ip.repair",
            "admin.api.ip.default_label",
            "admin.api.ip.edit_default",
            "admin.api.ip.unrestricted_default",
            "admin.api.ip.unrestricted_entries",
            "admin.api.ip.combined_any",
            "admin.api.ip.default_empty_blocked",
            "admin.api.ip.default_invalid_blocked",
            "admin.api.ip.default_empty_own_only",
            "admin.api.ip.default_invalid_own_only",
            "admin.api.ip.confirm_site",
            "admin.api.ip.save_site",
            "admin.api.ip.confirm_blocked",
            "admin.api.ip.save_blocked",
            "admin.api.ip.confirm_any",
            "admin.api.ip.save_any",
            "admin.api.ip.confirm_create_blocked",
            "admin.api.ip.create_blocked",
            "admin.api.ip.saved",
            "admin.site_settings.ip_address_list.too_many",
            "admin.site_settings.ip_address_list.invalid_entry",
        ],
    )
}

/// ApiKeyIpSummary's arguments for a saved key: its entries (`default`
/// among them when it includes the site default) and the site default.
pub struct IpSummary {
    entries: Vec<String>,
    defaults: Vec<String>,
    invalid: bool,
    default_invalid: bool,
}

fn strings_of(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_str().map(str::to_string))
        .collect()
}

impl IpSummary {
    pub fn of_key(key: &Value) -> IpSummary {
        IpSummary {
            entries: strings_of(&key["allowed_ips"]),
            defaults: strings_of(&key["default_allowed_ips"]),
            invalid: key["allowed_ips_invalid"].as_bool().unwrap_or(false),
            default_invalid: key["default_allowed_ips_invalid"]
                .as_bool()
                .unwrap_or(false),
        }
    }
}

/// `allowsAnyIp`: an IPv4 and an IPv6 entry ending in /0.
fn allows_any(entries: &[String]) -> bool {
    let all: Vec<&String> = entries.iter().filter(|e| e.ends_with("/0")).collect();
    all.iter().any(|e| e.contains(':')) && all.iter().any(|e| !e.contains(':'))
}

/// IpRanges
fn ip_ranges(cx: &AdminCx, ips: &[String]) -> String {
    let ranges = escape(&ips.join(", "));
    if allows_any(ips) {
        format!(
            "{}<span class=\"fk-d-tooltip__trigger\" aria-expanded=\"false\" data-trigger=\"\" role=\"button\"><span class=\"fk-d-tooltip__trigger-container\"><span class=\"fk-d-tooltip__icon\">{}</span></span><template class=\"d-tooltip-content\">{ranges}</template></span>",
            escape(&t(cx.i18n, "admin.api.ip.any")),
            icon("circle-info", None)
        )
    } else if ips.len() > 3 {
        format!(
            "<details><summary>{}</summary>{ranges}</details>",
            escape(
                &cx.i18n
                    .t_count("admin.api.ip.entries", ips.len() as i64, &[])
                    .unwrap_or_default()
            )
        )
    } else {
        ranges
    }
}

fn ip_warning(icon_name: &str, text: &str) -> String {
    format!(
        "<span class=\"api-key-ip-summary__warning\">{}{}</span>",
        icon(icon_name, None),
        escape(text)
    )
}

/// ApiKeyIpSummary for a saved key (`@generated` on the generated key's
/// details, without the Edit default link).
pub fn ip_summary(cx: &AdminCx, summary: &IpSummary, generated: bool) -> String {
    ip_summary_with(cx, summary, generated, false)
}

/// ApiKeyIpSummary, as a saved key's or (`@draft`) the form's: a draft
/// hides its own entries, and the default's label in Site default mode.
fn ip_summary_with(cx: &AdminCx, summary: &IpSummary, generated: bool, draft: bool) -> String {
    let own: Vec<String> = summary
        .entries
        .iter()
        .filter(|e| *e != "default")
        .cloned()
        .collect();
    let inherits = summary.entries.iter().any(|e| e == "default");
    // ipFormData
    let mode = match (!own.is_empty() || summary.invalid, inherits) {
        (true, true) => "extend",
        (true, false) => "only",
        (false, true) => "site",
        (false, false) => "block",
    };
    let mut out = String::from("<div class=\"api-key-ip-summary\">");
    if summary.invalid {
        out.push_str(&ip_warning(
            "triangle-exclamation",
            &t(cx.i18n, "admin.api.ip.invalid"),
        ));
    } else if mode == "block" {
        out.push_str(&ip_warning("ban", &t(cx.i18n, "admin.api.ip.blocked")));
    } else {
        if !draft && !own.is_empty() {
            out.push_str(&format!(
                "<div class=\"api-key-ip-summary__own\">{}</div>",
                ip_ranges(cx, &own)
            ));
        }
        if inherits {
            out.push_str("<div class=\"api-key-ip-summary__default\">");
            if mode == "extend" && allows_any(&summary.defaults) {
                out.push_str(&ip_warning(
                    "triangle-exclamation",
                    &t(cx.i18n, "admin.api.ip.unrestricted_default"),
                ));
            } else if !summary.defaults.is_empty() {
                if !(draft && mode == "site") {
                    out.push_str(&escape(&t(cx.i18n, "admin.api.ip.default_label")));
                    out.push(' ');
                }
                out.push_str(&ip_ranges(cx, &summary.defaults));
            } else {
                let reason = if summary.default_invalid {
                    "invalid"
                } else {
                    "empty"
                };
                let effect = if mode == "extend" {
                    "own_only"
                } else {
                    "blocked"
                };
                out.push_str(&ip_warning(
                    "triangle-exclamation",
                    &t(cx.i18n, &format!("admin.api.ip.default_{reason}_{effect}")),
                ));
            }
            if !generated {
                out.push_str(&format!(
                    "<a class=\"api-key-ip-summary__link\" href=\"{}/admin/api/keys/settings?filter=api_key_default_allowed_ips\">{}</a>",
                    cx.base_path,
                    escape(&t(cx.i18n, "admin.api.ip.edit_default"))
                ));
            }
            out.push_str("</div>");
            // combinedAny
            if mode == "extend" && !allows_any(&summary.defaults) && !allows_any(&own) {
                let mut all = own.clone();
                all.extend(summary.defaults.iter().cloned());
                if allows_any(&all) {
                    out.push_str(&ip_warning(
                        "triangle-exclamation",
                        &t(cx.i18n, "admin.api.ip.combined_any"),
                    ));
                }
            }
        }
    }
    out.push_str("</div>");
    out
}

/// ApiKeysNew's EXPIRY_OPTIONS, `six_months` the default.
const EXPIRY_OPTIONS: [&str; 6] = [
    "one_month",
    "three_months",
    "six_months",
    "one_year",
    "custom",
    "never",
];

/// ApiKeysNew's Expires select (its help text the preset's date, which
/// admin-api-keys.js draws in the browser's zone), the custom date's
/// field and the never warning in templates for the script.
fn expiry_fields(cx: &AdminCx) -> String {
    let placeholder = "\u{0}expiry-help\u{0}";
    let field = fk::Field {
        name: "expiry",
        control: "select",
        title: Some(t(cx.i18n, "admin.api.expiry.title")),
        format: Some("large"),
        help_text: Some(placeholder.to_string()),
        inner: fk::select(
            "expiry",
            &EXPIRY_OPTIONS
                .iter()
                .map(|o| (o.to_string(), t(cx.i18n, &format!("admin.api.expiry.{o}"))))
                .collect::<Vec<_>>(),
            "six_months",
            None,
            false,
        ),
        ..Default::default()
    }
    .render();
    // moment().add(6, "months").format("lll")
    let until = crate::clock::now()
        .checked_add_months(chrono::Months::new(6))
        .unwrap_or_else(crate::clock::now);
    let (attr, text) = crate::viewer_dates::text(
        cx,
        &cx.i18n
            .t_with(
                "admin.api.expiry.until",
                &[("date", &format!("%{{{}:lll}}", until.timestamp_millis()))],
            )
            .unwrap_or_default(),
    );
    let field = field.replace(
        &format!(
            "<p class=\"form-kit-text form-kit__container-help-text\">{}</p>",
            escape(placeholder)
        ),
        &format!("<p class=\"form-kit-text form-kit__container-help-text\"{attr}>{text}</p>"),
    );
    let custom = fk::Field {
        name: "expires_at",
        control: "input",
        title: Some(t(cx.i18n, "admin.api.expiry.expires_at")),
        format: Some("large"),
        description: Some(t(cx.i18n, "admin.api.expiry.timezone")),
        inner: fk::input("expires_at", "", "datetime-local", None, false),
        ..Default::default()
    }
    .render();
    format!(
        "{field}<template class=\"api-keys-new__expires-at\">{custom}</template><template class=\"api-keys-new__never-warning\"><div class=\"form-kit__alert alert alert-warning\">{} <span class=\"form-kit__alert-message\">{}</span></div></template>",
        icon("triangle-exclamation", None),
        escape(&t(cx.i18n, "admin.api.expiry.never_warning"))
    )
}

/// ApiKeyIpFields on the new key's form: the IP access mode (the site
/// default to begin with) and its summary; the addresses' field in a
/// template for the modes with their own entries.
fn ip_fields(cx: &AdminCx, defaults: &[String], default_invalid: bool) -> String {
    let modes: Vec<(String, String)> = ["site", "only", "extend"]
        .iter()
        .map(|m| (m.to_string(), t(cx.i18n, &format!("admin.api.ip.{m}"))))
        .collect();
    let select = fk::select("ipMode", &modes, "site", None, false).replacen(
        "<select ",
        &format!(
            "<select aria-label=\"{}\" ",
            escape(&t(cx.i18n, "admin.api.ip.title"))
        ),
        1,
    );
    let mode = fk::Field {
        name: "ipMode",
        control: "select",
        title: Some(t(cx.i18n, "admin.api.ip.title")),
        format: Some("large"),
        inner: select,
        ..Default::default()
    }
    .render();
    let summary = ip_summary_with(
        cx,
        &IpSummary {
            entries: vec!["default".to_string()],
            defaults: defaults.to_vec(),
            invalid: false,
            default_invalid,
        },
        false,
        true,
    );
    let addresses = ip_addresses_field(cx, &[]);
    format!(
        "<div class=\"api-key-ip-fields\" data-default-allowed-ips=\"{}\" data-default-allowed-ips-invalid=\"{default_invalid}\">{mode}{summary}<template class=\"api-key-ip-fields__addresses\">{addresses}</template></div>",
        escape(&serde_json::to_string(defaults).unwrap_or_default())
    )
}

/// The Allowed IPs field: IpAddressList as a textarea, an entry a line.
pub fn ip_addresses_field(cx: &AdminCx, entries: &[String]) -> String {
    fk::Field {
        name: "ipAddresses",
        control: "custom",
        title: Some(t(cx.i18n, "admin.api.allowed_ips")),
        format: Some("full"),
        inner: format!(
            "<div class=\"form-kit__control-custom\"><div class=\"ip-address-list\">{}</div></div>",
            fk::textarea("ipAddresses", &entries.join("\n"), false)
        ),
        ..Default::default()
    }
    .render()
}
