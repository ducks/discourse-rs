//! `Categories::TypeRegistry`: core's Discussion type and the types the
//! bundled plugins register whether or not they are enabled (in load
//! order: discourse-events' Events, discourse-solved's Support,
//! discourse-topic-voting's Ideas, documentation's Documentation), with
//! each type's metadata (`Categories::Types::Base.metadata`) and its
//! resolved configuration schema.
//!
//! Configuring a category as a type is crate::category_type_config.

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::admin::site_settings::{self as admin_site_settings, Context};
use crate::categories::serializer::{CREATE_POST, EVERYONE, FULL};
use crate::guardian::Guardian;
use crate::{AppError, Unsupported};

/// Documentation's `general_category_settings` permissions default
/// (Discourse aaa6111164a): everyone replies, staff create topics.
fn documentation_permissions() -> Value {
    json!({
        EVERYONE.to_string(): CREATE_POST,
        crate::current_user::STAFF.to_string(): FULL,
    })
}

/// `Categories::TypeRegistry.default_permissions(type_ids)`: the first of
/// the types with a permissions default, Documentation the only one.
pub(crate) fn default_permissions<'a>(
    type_ids: impl IntoIterator<Item = &'a str>,
) -> Option<Value> {
    type_ids
        .into_iter()
        .any(|t| t == "documentation")
        .then(documentation_permissions)
}

/// A registered type.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Type {
    Discussion,
    Events,
    Support,
    Ideas,
    Documentation,
}

pub(crate) const TYPES: [Type; 5] = [
    Type::Discussion,
    Type::Events,
    Type::Support,
    Type::Ideas,
    Type::Documentation,
];

/// documentation's `Categories::Types::Documentation::CUSTOM_FIELD`, a
/// boolean custom field.
pub(crate) const DOCUMENTATION_FIELD: &str = "doc_categories_documentation";

/// One setting a type's schema configures.
pub(crate) struct SiteSettingConfig {
    pub(crate) key: &'static str,
    pub(crate) default: Value,
    type_name: Option<&'static str>,
    label: Option<String>,
    choices: Option<Value>,
    required: Option<bool>,
}

/// A category setting or custom field a type's schema declares.
pub(crate) struct FieldConfig {
    pub(crate) key: &'static str,
    pub(crate) default: Value,
    type_name: &'static str,
    subtype: Option<&'static str>,
    label: String,
    description: Option<String>,
    choices: Option<Value>,
    required: Option<bool>,
    show_on_create: Option<bool>,
    show_on_edit: Option<bool>,
}

struct SiteTextConfig {
    key: &'static str,
    label: String,
    description: Option<String>,
    depends_on: Option<&'static str>,
}

#[derive(Default)]
pub(crate) struct Schema {
    /// key, default and type
    general: Vec<(&'static str, Value, &'static str)>,
    pub(crate) site_settings: Vec<SiteSettingConfig>,
    pub(crate) category_settings: Vec<FieldConfig>,
    pub(crate) category_custom_fields: Vec<FieldConfig>,
    site_texts: Vec<SiteTextConfig>,
}

fn field(key: &'static str, default: Value, type_name: &'static str, label: String) -> FieldConfig {
    FieldConfig {
        key,
        default,
        type_name,
        subtype: None,
        label,
        description: None,
        choices: None,
        required: None,
        show_on_create: None,
        show_on_edit: None,
    }
}

fn setting(key: &'static str, default: Value) -> SiteSettingConfig {
    SiteSettingConfig {
        key,
        default,
        type_name: None,
        label: None,
        choices: None,
        required: None,
    }
}

pub struct Registry<'a> {
    pub cx: &'a Context<'a>,
}

impl Registry<'_> {
    fn t(&self, key: &str) -> String {
        self.cx.i18n.t(key).unwrap_or(key).to_string()
    }

    pub(crate) fn id(t: Type) -> &'static str {
        match t {
            Type::Discussion => "discussion",
            Type::Events => "events",
            Type::Support => "support",
            Type::Ideas => "ideas",
            Type::Documentation => "documentation",
        }
    }

    fn icon(t: Type) -> &'static str {
        match t {
            Type::Discussion => "memo",
            Type::Events => "spiral_calendar",
            Type::Support => "person_raising_hand",
            Type::Ideas => "bulb",
            Type::Documentation => "book",
        }
    }

    /// `svg_icon`: the type chooser's sprite icon, preferred over the emoji.
    fn svg_icon(t: Type) -> &'static str {
        match t {
            Type::Discussion => "paragraph",
            Type::Events => "calendar-days",
            Type::Support => "circle-question",
            Type::Ideas => "lightbulb",
            Type::Documentation => "book",
        }
    }

    /// The plugin a type enables (`enables_plugin?`): its humanized name
    /// and `plugin_enabled?`.
    pub(crate) fn plugin(&self, t: Type) -> Result<Option<(&'static str, bool)>, AppError> {
        let on =
            |name: &str| -> Result<bool, AppError> { Ok(self.cx.settings.get(name)?.truthy()) };
        Ok(match t {
            Type::Discussion => None,
            Type::Events => Some((
                "Events",
                on("discourse_events_enabled")? && on("discourse_post_event_enabled")?,
            )),
            Type::Support => Some(("Solved", on("solved_enabled")?)),
            Type::Ideas => Some(("Topic Voting", on("topic_voting_enabled")?)),
            Type::Documentation => Some(("Documentation", on("documentation_enabled")?)),
        })
    }

    /// `plugin_enabled?`: true for a type that enables no plugin.
    pub(crate) fn plugin_enabled(&self, t: Type) -> Result<bool, AppError> {
        Ok(self.plugin(t)?.is_none_or(|(_, enabled)| enabled))
    }

    /// `visible?`, which every type here also answers for `available?`:
    /// Documentation is behind its index editor upcoming change.
    pub(crate) fn visible(&self, t: Type) -> Result<bool, AppError> {
        Ok(match t {
            Type::Documentation => self.cx.settings.get("documentation_index_editor")?.truthy(),
            _ => true,
        })
    }

    pub(crate) async fn schema(
        &self,
        conn: &mut PgConnection,
        t: Type,
    ) -> Result<Option<Schema>, AppError> {
        let general = |name: String, emoji: &str| {
            vec![
                ("name", json!(name), "string"),
                ("style_type", json!("emoji"), "string"),
                ("emoji", json!(emoji), "string"),
            ]
        };
        let choice = |key: &str, value: Value| json!({ "name": self.t(key), "value": value });
        Ok(Some(match t {
            Type::Discussion => return Ok(None),
            Type::Events => {
                let p = "discourse_events.category_type";
                Schema {
                    general: general(self.t("category_types.events.name"), "spiral_calendar"),
                    category_settings: vec![
                        FieldConfig {
                            required: Some(true),
                            choices: Some(json!(
                                ["day", "week", "month", "year"]
                                    .iter()
                                    .map(|v| choice(
                                        &format!("{p}.default_calendar_view.{v}"),
                                        json!(v)
                                    ))
                                    .collect::<Vec<_>>()
                            )),
                            ..field(
                                "events_calendar_default_view",
                                json!("month"),
                                "enum",
                                self.t(&format!("{p}.default_calendar_view.label")),
                            )
                        },
                        field(
                            "events_calendar_display_weekends",
                            json!(true),
                            "bool",
                            self.t(&format!("{p}.display_weekends.label")),
                        ),
                    ],
                    site_settings: vec![
                        SiteSettingConfig {
                            type_name: Some("group_list"),
                            label: Some(
                                self.t(&format!(
                                    "{p}.discourse_post_event_allowed_on_groups.label"
                                )),
                            ),
                            ..setting("discourse_post_event_allowed_on_groups", json!(""))
                        },
                        SiteSettingConfig {
                            type_name: Some("enum"),
                            required: Some(true),
                            choices: Some(json!([
                                choice(&format!("{p}.use_local_event_date.local"), json!(true)),
                                choice(&format!("{p}.use_local_event_date.relative"), json!(false)),
                            ])),
                            label: Some(self.t(&format!("{p}.use_local_event_date.label"))),
                            ..setting("use_local_event_date", json!(false))
                        },
                        SiteSettingConfig {
                            type_name: Some("enum"),
                            required: Some(true),
                            choices: Some(json!([
                                choice(
                                    &format!(
                                        "{p}.sort_categories_by_event_start_date_enabled.event_date"
                                    ),
                                    json!(true)
                                ),
                                choice(
                                    &format!(
                                        "{p}.sort_categories_by_event_start_date_enabled.latest_post"
                                    ),
                                    json!(false)
                                ),
                            ])),
                            label: Some(self.t(&format!(
                                "{p}.sort_categories_by_event_start_date_enabled.label"
                            ))),
                            ..setting("sort_categories_by_event_start_date_enabled", json!(true))
                        },
                        SiteSettingConfig {
                            type_name: Some("bool"),
                            label: Some(self.t(&format!("{p}.sidebar_show_upcoming_events.label"))),
                            ..setting("sidebar_show_upcoming_events", json!(true))
                        },
                    ],
                    ..Schema::default()
                }
            }
            Type::Support => {
                let p = "discourse_solved.category_type";
                let mut custom = vec![
                    FieldConfig {
                        required: Some(true),
                        show_on_create: Some(false),
                        show_on_edit: Some(false),
                        ..field(
                            "enable_accepted_answers",
                            json!(true),
                            "bool",
                            self.t(&format!("{p}.allow_accepted_answers.label")),
                        )
                    },
                    FieldConfig {
                        subtype: Some("duration"),
                        description: Some(self.t(&format!(
                            "{p}.solved_topics_auto_close_duration.description"
                        ))),
                        ..field(
                            "solved_topics_auto_close_hours",
                            json!(48),
                            "integer",
                            self.t(&format!("{p}.solved_topics_auto_close_duration.label")),
                        )
                    },
                    field(
                        "notify_on_staff_accept_solved",
                        json!(true),
                        "bool",
                        self.t(&format!("{p}.notify_on_staff_accept_solved.label")),
                    ),
                ];
                // Hidden when Horizon (theme -2) is the default theme. Rails
                // syncs the core themes on every migration, so a site always
                // has it there; a restored backup from before Horizon has no
                // row here, and Horizon cannot be its default theme.
                let horizon: bool =
                    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM themes WHERE id = -2)")
                        .fetch_one(&mut *conn)
                        .await?;
                if !horizon || self.cx.settings.get("default_theme_id")?.to_i() != -2 {
                    custom.push(field(
                        "empty_box_on_unsolved",
                        json!(true),
                        "bool",
                        self.t(&format!("{p}.empty_box_on_unsolved.label")),
                    ));
                }
                let mut site_texts = Vec::new();
                if self
                    .cx
                    .settings
                    .get("enable_solved_shared_issues")?
                    .truthy()
                {
                    custom.push(FieldConfig {
                        description: Some(self.t(&format!("{p}.enable_shared_issues.description"))),
                        ..field(
                            "enable_shared_issues",
                            json!(true),
                            "bool",
                            self.t(&format!("{p}.enable_shared_issues.label")),
                        )
                    });
                    site_texts.push(SiteTextConfig {
                        key: "js.solved.shared_issue.label",
                        label: self.t(&format!("{p}.shared_issue_label.label")),
                        description: Some(self.t(&format!("{p}.shared_issue_label.description"))),
                        depends_on: Some("enable_shared_issues"),
                    });
                }
                Schema {
                    general: general(self.t("category_types.support.name"), "red_question_mark"),
                    site_settings: vec![
                        setting("show_filter_by_solved_status", json!(true)),
                        setting("prioritize_solved_topics_in_search", json!(false)),
                        setting("show_who_marked_solved", json!(false)),
                    ],
                    category_custom_fields: custom,
                    site_texts,
                    ..Schema::default()
                }
            }
            Type::Ideas => {
                let p = "topic_voting.category_type";
                let labelled = |key: &'static str, default: Value, label: &str| SiteSettingConfig {
                    label: Some(self.t(&format!("{p}.{label}.label"))),
                    ..setting(key, default)
                };
                Schema {
                    general: general(self.t("category_types.ideas.name"), "bulb"),
                    site_settings: vec![
                        labelled("topic_voting_show_who_voted", json!(true), "show_who_voted"),
                        labelled(
                            "topic_voting_show_votes_on_profile",
                            json!(true),
                            "show_votes_on_profile",
                        ),
                        labelled(
                            "topic_voting_enable_vote_limits",
                            json!(true),
                            "enable_vote_limits",
                        ),
                        labelled("topic_voting_tl0_vote_limit", json!(2), "tl0_vote_limit"),
                        labelled("topic_voting_tl1_vote_limit", json!(4), "tl1_vote_limit"),
                        labelled("topic_voting_tl2_vote_limit", json!(6), "tl2_vote_limit"),
                        labelled("topic_voting_tl3_vote_limit", json!(8), "tl3_vote_limit"),
                        labelled("topic_voting_tl4_vote_limit", json!(10), "tl4_vote_limit"),
                        labelled(
                            "topic_voting_alert_votes_left",
                            json!(1),
                            "alert_votes_left",
                        ),
                    ],
                    ..Schema::default()
                }
            }
            Type::Documentation => Schema {
                general: vec![("permissions", documentation_permissions(), "json")],
                category_settings: vec![
                    FieldConfig {
                        show_on_create: Some(false),
                        show_on_edit: Some(false),
                        ..field(
                            "doc_initial_index",
                            Value::Null,
                            "json",
                            self.t("documentation.initial_sections"),
                        )
                    },
                    FieldConfig {
                        show_on_create: Some(false),
                        show_on_edit: Some(false),
                        ..field(
                            "doc_include_topics",
                            json!(false),
                            "bool",
                            self.t("documentation.include_topics"),
                        )
                    },
                ],
                category_custom_fields: vec![FieldConfig {
                    show_on_create: Some(false),
                    show_on_edit: Some(false),
                    ..field(
                        DOCUMENTATION_FIELD,
                        json!(true),
                        "bool",
                        self.t("category_types.documentation.name"),
                    )
                }],
                ..Schema::default()
            },
        }))
    }

    /// `resolved_configuration_schema`
    async fn resolved_schema(&self, conn: &mut PgConnection, t: Type) -> Result<Value, AppError> {
        let Some(schema) = self.schema(conn, t).await? else {
            return Ok(json!({}));
        };
        let general: Vec<Value> = schema
            .general
            .into_iter()
            .map(|(key, default, type_name)| {
                json!({
                    "key": key, "default": default, "type": type_name, "required": null,
                    "show_on_create": true, "show_on_edit": true,
                })
            })
            .collect();
        let keys: Vec<&str> = schema.site_settings.iter().map(|s| s.key).collect();
        let overridden: Vec<String> =
            sqlx::query_scalar("SELECT name FROM site_settings WHERE name = ANY($1)")
                .bind(&keys)
                .fetch_all(&mut *conn)
                .await?;
        let mut site_settings = Vec::new();
        for s in schema.site_settings {
            let meta = admin_site_settings::setting_meta(self.cx, s.key)
                .ok_or(Unsupported("a category type setting that isn't defined"))?;
            let mut e = Map::new();
            e.insert("key".into(), json!(s.key));
            e.insert("default".into(), s.default);
            e.insert(
                "current".into(),
                serde_json::to_value(self.cx.settings.get(s.key)?).unwrap_or(Value::Null),
            );
            e.insert(
                "overridden".into(),
                json!(overridden.iter().any(|o| o == s.key)),
            );
            e.insert(
                "type".into(),
                json!(s.type_name.map(str::to_string).unwrap_or(meta.type_name)),
            );
            e.insert(
                "label".into(),
                json!(s.label.unwrap_or(meta.humanized_name)),
            );
            e.insert(
                "choices".into(),
                s.choices.or(meta.choices).unwrap_or(Value::Null),
            );
            e.insert("description".into(), json!(meta.description));
            e.insert("required".into(), json!(s.required));
            e.insert("show_on_create".into(), json!(true));
            e.insert("show_on_edit".into(), json!(true));
            if let Some(d) = meta.depends_on {
                e.insert("depends_on".into(), json!(d));
            }
            if let Some(min) = meta.min {
                e.insert("min".into(), min);
            }
            if let Some(max) = meta.max {
                e.insert("max".into(), max);
            }
            site_settings.push(Value::Object(e));
        }
        let fields = |list: Vec<FieldConfig>| -> Vec<Value> {
            list.into_iter()
                .map(|f| {
                    json!({
                        "key": f.key, "default": f.default, "type": f.type_name,
                        "subtype": f.subtype, "label": f.label, "description": f.description,
                        "choices": f.choices, "required": f.required,
                        "show_on_create": f.show_on_create.unwrap_or(true),
                        "show_on_edit": f.show_on_edit.unwrap_or(true),
                    })
                })
                .collect()
        };
        let mut site_texts = Vec::new();
        for text in schema.site_texts {
            let current = self.site_text(conn, text.key).await?;
            let mut e = json!({
                "key": text.key,
                "name": text.key.replace(|c: char| !c.is_alphanumeric() && c != '_', "_"),
                "label": text.label, "description": text.description, "current": current,
                "show_on_create": true, "show_on_edit": true,
            });
            if let Some(d) = text.depends_on {
                e["depends_on"] = json!(d);
            }
            site_texts.push(e);
        }
        Ok(json!({
            "general_category_settings": general,
            "site_settings": site_settings,
            "category_settings": fields(schema.category_settings),
            "category_custom_fields": fields(schema.category_custom_fields),
            "site_texts": site_texts,
        }))
    }

    /// `I18n.t(key)` in the default locale, translation overrides first.
    async fn site_text(&self, conn: &mut PgConnection, key: &str) -> Result<String, AppError> {
        let locale = self.cx.settings.get("default_locale")?.to_s();
        if locale != "en" {
            return Err(Unsupported("site texts in locales other than English").into());
        }
        let overridden: Option<String> = sqlx::query_scalar(
            "SELECT value FROM translation_overrides WHERE locale = 'en' AND translation_key = $1",
        )
        .bind(key)
        .fetch_optional(&mut *conn)
        .await?;
        Ok(overridden.unwrap_or_else(|| self.t(key)))
    }

    /// `metadata(guardian:)`: the summary with the resolved configuration
    /// schema.
    async fn metadata(
        &self,
        conn: &mut PgConnection,
        t: Type,
        guardian: Option<&Guardian>,
    ) -> Result<Value, AppError> {
        self.describe(conn, t, guardian, true).await
    }

    /// `summary(guardian:)` (Discourse b6a6fbfa3a9), or with `schema` the
    /// metadata.
    async fn describe(
        &self,
        conn: &mut PgConnection,
        t: Type,
        guardian: Option<&Guardian>,
        schema: bool,
    ) -> Result<Value, AppError> {
        let id = Self::id(t);
        let name = self
            .cx
            .i18n
            .t(&format!("category_types.{id}.name"))
            .map(str::to_string)
            .ok_or(Unsupported("a category type without a translated name"))?;
        let mut out = Map::new();
        out.insert("id".into(), json!(id));
        out.insert(
            "title".into(),
            json!(
                self.cx
                    .i18n
                    .t(&format!("category_types.{id}.title"))
                    .unwrap_or(&name)
            ),
        );
        out.insert("name".into(), json!(name));
        out.insert(
            "description".into(),
            json!(
                self.cx
                    .i18n
                    .t(&format!("category_types.{id}.description"))
                    .unwrap_or("")
            ),
        );
        out.insert("icon".into(), json!(Self::icon(t)));
        out.insert("svg_icon".into(), json!(Self::svg_icon(t)));
        let visible = self.visible(t)?;
        out.insert("available".into(), json!(visible));
        out.insert("visible".into(), json!(visible));
        if schema {
            out.insert(
                "configuration_schema".into(),
                self.resolved_schema(conn, t).await?,
            );
        }
        if let Some((plugin, enabled)) = self.plugin(t)? {
            out.insert("required_plugin".into(), json!(plugin));
            // available_for?: a disabled plugin is for admins to enable.
            let can_enable = !(!enabled && guardian.is_some_and(|g| !g.is_admin())) && visible;
            out.insert("can_enable_plugin".into(), json!(can_enable));
            if !can_enable {
                let admin: Option<String> = sqlx::query_scalar(
                    "SELECT username FROM users u WHERE admin AND active AND id > 0 \
                       AND NOT EXISTS (SELECT 1 FROM anonymous_users a WHERE a.user_id = u.id) \
                     ORDER BY last_seen_at DESC LIMIT 1",
                )
                .fetch_optional(&mut *conn)
                .await?;
                out.insert("contact_admin_username".into(), json!(admin));
            }
        }
        Ok(Value::Object(out))
    }

    /// `Categories::TypeRegistry.summaries(only_visible: true, guardian:)`:
    /// what site.json lists, without the configuration schemas.
    pub async fn summaries(
        &self,
        conn: &mut PgConnection,
        guardian: &Guardian,
    ) -> Result<Value, AppError> {
        let mut out = Vec::new();
        for t in TYPES {
            if self.visible(t)? {
                out.push(self.describe(conn, t, Some(guardian), false).await?);
            }
        }
        Ok(Value::Array(out))
    }

    /// `Categories::TypeRegistry.list(only_visible: true, guardian:)`
    pub async fn list(
        &self,
        conn: &mut PgConnection,
        guardian: &Guardian,
    ) -> Result<Value, AppError> {
        let mut out = Vec::new();
        for t in TYPES {
            if self.visible(t)? {
                out.push(self.metadata(conn, t, Some(guardian)).await?);
            }
        }
        Ok(Value::Array(out))
    }

    /// `Category#category_types` for one category.
    pub async fn for_category(
        &self,
        conn: &mut PgConnection,
        category_id: i32,
    ) -> Result<Value, AppError> {
        Ok(self
            .for_categories(conn, &[category_id])
            .await?
            .pop()
            .unwrap_or_else(|| json!({})))
    }

    /// `Category#category_types` for each of the categories: the metadata
    /// of each type it matches (`category_matches?`), by id. What the types
    /// match is read in one query each, each type's metadata built once.
    pub async fn for_categories(
        &self,
        conn: &mut PgConnection,
        category_ids: &[i32],
    ) -> Result<Vec<Value>, AppError> {
        if category_ids.is_empty() {
            return Ok(Vec::new());
        }
        let support: Vec<i32> = sqlx::query_scalar(
            "SELECT DISTINCT category_id FROM category_custom_fields \
             WHERE category_id = ANY($1) AND name = 'enable_accepted_answers' AND value = 'true'",
        )
        .bind(category_ids)
        .fetch_all(&mut *conn)
        .await?;
        let ideas: Vec<i32> = if crate::plugins::topic_voting::enabled(self.cx.settings)? {
            sqlx::query_scalar(
                "SELECT DISTINCT category_id FROM topic_voting_category_settings \
                 WHERE category_id = ANY($1)",
            )
            .bind(category_ids)
            .fetch_all(&mut *conn)
            .await?
        } else {
            Vec::new()
        };
        // `custom_fields[CUSTOM_FIELD] == true`: the boolean field's one
        // row (several make an array) cast true.
        let documentation: Vec<i32> =
            if self.visible(Type::Documentation)? && self.plugin_enabled(Type::Documentation)? {
                sqlx::query_scalar(
                    "SELECT category_id FROM category_custom_fields \
                     WHERE category_id = ANY($1) AND name = $2 \
                     GROUP BY category_id \
                     HAVING count(*) = 1 \
                        AND bool_and(value IN ('1', 't', 'true', 'T', 'True', 'TRUE'))",
                )
                .bind(category_ids)
                .bind(DOCUMENTATION_FIELD)
                .fetch_all(&mut *conn)
                .await?
            } else {
                Vec::new()
            };
        let events = self.cx.settings.get("events_calendar_categories")?.to_s();
        let mut metadata: Vec<(Type, Value)> = Vec::new();
        let mut out = Vec::with_capacity(category_ids.len());
        for category_id in category_ids {
            let mut types = Map::new();
            for t in TYPES {
                let matches = match t {
                    Type::Discussion => true,
                    // SiteSetting.events_calendar_categories_map
                    Type::Events => events
                        .split('|')
                        .any(|id| id.trim().parse::<i32>() == Ok(*category_id)),
                    Type::Support => support.contains(category_id),
                    Type::Ideas => ideas.contains(category_id),
                    Type::Documentation => documentation.contains(category_id),
                };
                if !matches {
                    continue;
                }
                let value = match metadata.iter().find(|(k, _)| *k == t) {
                    Some((_, v)) => v.clone(),
                    None => {
                        let v = self.metadata(conn, t, None).await?;
                        metadata.push((t, v.clone()));
                        v
                    }
                };
                types.insert(Self::id(t).into(), value);
            }
            out.push(Value::Object(types));
        }
        Ok(out)
    }
}
