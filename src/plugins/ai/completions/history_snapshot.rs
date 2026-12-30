//! `DiscourseAi::Completions::HistorySnapshot` (history_snapshot.rb), for
//! posts: what a conversation was and who could read it when a reply was
//! made of it. What the reply's tools found is kept with the reply, and
//! given again only to who may still see all it came from. Chat's half
//! comes with the bot in chat (ROADMAP 202b7).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

use super::checkpoint;
use super::context_preparation::ContextError;
use super::prompt::rails_json;
use super::prompt_messages_builder::PUBLIC_CONTEXT_MESSAGES;
use crate::AppError;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::bot_context::ForumReads;
use crate::site_settings::SiteSettings;

const VERSION: i64 = 2;
const FORUM_IDS: [&str; 3] = ["tag_ids", "pm_topic_ids", "category_ids"];
const EVERYONE: i64 = 0;
const LOGGED_IN_USERS: i64 = 5;
const REGULAR: i32 = 1;
const WHISPER: i32 = 4;

/// An entry of a reply's raw context: `[content, id, type, name, thinking,
/// provider_data, metadata, scope]`.
pub type Entry = Vec<Value>;

/// The entries of a stored prompt.
pub fn entries(prompt: &Value) -> Vec<Entry> {
    prompt
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e.as_array().cloned())
        .collect()
}

/// `entry[index]`, nil past its end.
pub fn at(entry: &Entry, index: usize) -> &Value {
    entry.get(index).unwrap_or(&Value::Null)
}

/// The post a conversation is read up to.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Source {
    pub id: i64,
    pub topic_id: i32,
    pub post_number: i32,
    pub post_type: i32,
    pub category_id: Option<i32>,
    pub private_message: bool,
}

impl Source {
    pub async fn load(conn: &mut PgConnection, post_id: i64) -> Result<Source, sqlx::Error> {
        sqlx::query_as(
            "SELECT p.id::bigint AS id, p.topic_id, p.post_number, p.post_type, t.category_id, \
             t.archetype = 'private_message' AS private_message \
             FROM posts p JOIN topics t ON t.id = p.topic_id WHERE p.id = $1",
        )
        .bind(post_id)
        .fetch_one(conn)
        .await
    }

    /// The types read with it: whispers only for a whisper.
    pub fn post_types(&self) -> Vec<i32> {
        if self.post_type == WHISPER {
            vec![REGULAR, WHISPER]
        } else {
            vec![REGULAR]
        }
    }
}

/// `filter_hidden_posts(records, category:)` of a topic's posts, as a
/// condition.
pub async fn unhidden(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    category_id: Option<i32>,
) -> Result<String, AppError> {
    let everyone_may = !guardian.is_anonymous()
        || settings
            .get("granular_anonymous_and_logged_in_groups_permissions")?
            .truthy();
    if everyone_may && guardian.in_setting_groups(settings, "hidden_post_visible_groups")? {
        return Ok("TRUE".into());
    }
    let Some(user_id) = guardian.user_id() else {
        return Ok("posts.hidden = FALSE".into());
    };
    if let Some(category_id) = category_id
        && guardian.category_group_moderation_allowed(settings)?
        && let Some(moderated) = guardian.category_group_moderator_sql()
    {
        let moderates: bool = sqlx::query_scalar(&format!("SELECT $1 IN ({moderated})"))
            .bind(category_id)
            .fetch_one(conn)
            .await?;
        if moderates {
            return Ok("TRUE".into());
        }
    }
    Ok(format!(
        "(posts.hidden = FALSE OR posts.user_id = {user_id})"
    ))
}

type ForumIds = BTreeMap<&'static str, Vec<i64>>;

pub struct HistorySnapshot<'a> {
    settings: &'a SiteSettings,
    source: Source,
    guardian: Guardian,
    bot_usernames: Vec<String>,
    metadata: Option<Map<String, Value>>,
    evidence_scope: Map<String, Value>,
    /// What the evidence given again had read.
    history_reads: ForumIds,
    visibility: HashMap<&'static str, HashMap<i64, bool>>,
    authorization: Option<Value>,
    single_reader: Option<bool>,
    validations: HashMap<String, bool>,
}

impl<'a> HistorySnapshot<'a> {
    /// `HistorySnapshot.post(post, guardian:, bot_usernames:, capture_metadata:)`
    pub async fn post(
        conn: &mut PgConnection,
        settings: &'a SiteSettings,
        source: Source,
        guardian: Guardian,
        bot_usernames: &[String],
        capture_metadata: bool,
    ) -> Result<HistorySnapshot<'a>, AppError> {
        let mut snapshot = HistorySnapshot {
            settings,
            source,
            guardian,
            bot_usernames: bot_usernames.to_vec(),
            metadata: None,
            evidence_scope: Map::new(),
            history_reads: ForumIds::new(),
            visibility: HashMap::new(),
            authorization: None,
            single_reader: None,
            validations: HashMap::new(),
        };
        if capture_metadata {
            let id = snapshot.source.id;
            snapshot.metadata = Some(snapshot.metadata_for(conn, id).await?);
        }
        let scope = [
            ("user_id".to_string(), json!(snapshot.guardian.user_id())),
            (
                "authorization".to_string(),
                snapshot.authorization(conn).await?,
            ),
        ];
        snapshot.evidence_scope = scope.into_iter().collect();
        Ok(snapshot)
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn guardian(&self) -> &Guardian {
        &self.guardian
    }

    /// `metadata`: what a checkpoint of this conversation is stored with.
    pub async fn metadata(
        &mut self,
        conn: &mut PgConnection,
    ) -> Result<Map<String, Value>, AppError> {
        if self.metadata.is_none() {
            self.metadata = Some(self.metadata_for(conn, self.source.id).await?);
        }
        let mut metadata = self.metadata.clone().unwrap_or_default();
        for (key, ids) in &self.history_reads {
            metadata.insert((*key).into(), json!(ids));
        }
        Ok(metadata)
    }

    /// `verify!`: nothing it was made of has changed.
    pub async fn verify(&mut self, conn: &mut PgConnection) -> Result<(), AppError> {
        self.authorization = None;
        self.single_reader = None;
        let current = self.metadata_for(conn, self.source.id).await?;
        let previous = self.metadata.clone();
        let matches = match &previous {
            Some(previous) => self.matches(conn, previous, &current).await?,
            None => false,
        };
        if !matches {
            return Err(ContextError::new("history_changed").into());
        }
        Ok(())
    }

    /// `validate_checkpoint!(metadata)`
    pub async fn validate_checkpoint(
        &mut self,
        conn: &mut PgConnection,
        metadata: &Value,
    ) -> Result<bool, AppError> {
        let Some(previous) = metadata.as_object() else {
            return Ok(false);
        };
        let source_id = previous.get("source_id").and_then(Value::as_i64);
        let (Some(source_id), true, true) = (
            source_id,
            previous.get("version") == Some(&json!(VERSION)),
            previous.get("kind") == Some(&json!("post")),
        ) else {
            return Ok(false);
        };
        let key = metadata.to_string();
        if let Some(valid) = self.validations.get(&key) {
            return Ok(*valid);
        }
        let current = match self.metadata_for(conn, source_id).await {
            Ok(current) => current,
            Err(e) if e.downcast_ref::<ContextError>().is_some() => return Ok(false),
            Err(e) => return Err(e),
        };
        let valid = self.matches(conn, previous, &current).await?;
        if valid {
            self.remember_reads(previous);
        }
        self.validations.insert(key, valid);
        Ok(valid)
    }

    /// `evidence_scope`
    pub fn evidence_scope(&self) -> &Map<String, Value> {
        &self.evidence_scope
    }

    /// `compressed_evidence_scope`: with what a summary's sources had read.
    pub fn compressed_evidence_scope(&self) -> Map<String, Value> {
        self.with_history_reads(self.evidence_scope.clone())
    }

    /// `compressed_evidence_scope(scope)`
    pub fn with_history_reads(&self, mut scope: Map<String, Value>) -> Map<String, Value> {
        for (key, ids) in &self.history_reads {
            add_ids(&mut scope, key, ids);
        }
        scope
    }

    /// What a reply's tools read since they were last asked.
    pub fn record(&mut self, reads: &ForumReads) {
        if reads.reader.is_some() {
            self.record_forum_reader(reads.reader);
        }
        let ids = |ids: &BTreeSet<i64>| ids.iter().copied().collect::<Vec<_>>();
        self.record_forum_reads(
            &ids(&reads.tags),
            &ids(&reads.pm_topics),
            &ids(&reads.categories),
        );
    }

    /// `record_forum_reader(user_id)`: automation can read as system while
    /// the history is the post author's.
    pub fn record_forum_reader(&mut self, user_id: Option<i64>) {
        if self.evidence_scope.get("user_id") != Some(&json!(user_id)) {
            self.evidence_scope
                .insert("forum_reader_id".into(), json!(user_id));
        }
    }

    /// `record_forum_reads`: what a tool's result shows.
    pub fn record_forum_reads(&mut self, tags: &[i64], pm_topics: &[i64], categories: &[i64]) {
        for (key, ids) in FORUM_IDS.into_iter().zip([tags, pm_topics, categories]) {
            add_ids(&mut self.evidence_scope, key, ids);
        }
    }

    /// `preload_forum_visibility(prompts)`
    pub async fn preload_visibility(
        &mut self,
        conn: &mut PgConnection,
        prompts: impl Iterator<Item = &Vec<Entry>>,
    ) -> Result<(), AppError> {
        let mut ids = ForumIds::new();
        for entry in prompts.flatten() {
            for scope in [at(entry, 6), at(entry, 7)] {
                for key in FORUM_IDS {
                    let read = scope[key].as_array().into_iter().flatten();
                    ids.entry(key)
                        .or_default()
                        .extend(read.filter_map(Value::as_i64));
                }
            }
        }
        for (key, ids) in ids {
            self.load_visibility(conn, key, &ids).await?;
        }
        Ok(())
    }

    /// `authorized_evidence?(entries)`: all of it may be given again.
    pub async fn authorized_evidence(
        &mut self,
        conn: &mut PgConnection,
        entries: &[Entry],
    ) -> Result<bool, AppError> {
        Ok(!entries.is_empty()
            && self.filter_evidence(conn, entries, None).await?.len() == entries.len())
    }

    /// `filter_evidence(entries, requester_id:)`: what may be given again.
    /// Entries from before scopes were kept only to a conversation's one
    /// reader.
    pub async fn filter_evidence(
        &mut self,
        conn: &mut PgConnection,
        entries: &[Entry],
        requester_id: Option<i64>,
    ) -> Result<Vec<Entry>, AppError> {
        let own = requester_id.is_none() || requester_id == self.guardian.user_id().map(i64::from);
        let mut kept = Vec::new();
        for entry in entries {
            let scope = at(entry, 7);
            let allowed = if matches!(scope, Value::Null | Value::Bool(false)) {
                own && self.single_reader(conn).await?
            } else if self.permitted_scope(conn, scope).await? {
                if let Some(scope) = scope.as_object() {
                    self.remember_reads(scope);
                }
                true
            } else {
                false
            };
            if allowed {
                kept.push(entry.clone());
            }
        }
        Ok(kept)
    }

    /// `user_turn_count`
    pub async fn user_turn_count(&self, conn: &mut PgConnection) -> Result<i64, AppError> {
        let relation = self.relation(conn, self.source.id, true).await?;
        Ok(sqlx::query_scalar(&format!(
            "SELECT count(*) FROM posts JOIN users u ON u.id = posts.user_id \
             WHERE {relation} AND NOT (u.username = ANY($1))"
        ))
        .bind(&self.bot_usernames)
        .fetch_one(conn)
        .await?)
    }

    /// `stamp!(raw_context)`: a new reply's entries, marked with what they
    /// came from.
    pub async fn stamp(
        &mut self,
        conn: &mut PgConnection,
        raw_context: &mut [Entry],
    ) -> Result<(), AppError> {
        let index = raw_context.iter().position(checkpoint_start);
        self.verify(conn).await?;
        // A checkpoint can keep results word for word beside its summary.
        let scope = match index {
            Some(_) => self.compressed_evidence_scope(),
            None => self.evidence_scope.clone(),
        };
        for entry in raw_context.iter_mut() {
            put(entry, 7, Value::Object(scope.clone()));
        }
        let Some(index) = index else {
            return Ok(());
        };
        let mut metadata = match at(&raw_context[index], 6).as_object() {
            Some(metadata) => metadata.clone(),
            None => self.metadata(conn).await?,
        };
        for key in FORUM_IDS.into_iter().chain(["forum_reader_id"]) {
            if let Some(value) = scope.get(key) {
                metadata.insert(key.into(), value.clone());
            }
        }
        put(&mut raw_context[index], 6, Value::Object(metadata));
        Ok(())
    }

    /// A reply that ended in an error: without its checkpoints, marked as
    /// `stamp` marks it.
    pub fn mark_partial(&self, mut entries: Vec<Entry>) -> Vec<Entry> {
        let mut scope = self.evidence_scope.clone();
        while let Some(index) = checkpoint_entry(&entries) {
            scope = self.compressed_evidence_scope();
            entries.drain(index..index + 2);
        }
        for entry in &mut entries {
            put(entry, 7, Value::Object(scope.clone()));
        }
        entries
    }

    /// `covered_position(metadata)`: the post a checkpoint reaches to.
    pub async fn covered_position(
        &self,
        conn: &mut PgConnection,
        metadata: &Value,
    ) -> Result<i32, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT post_number FROM posts WHERE topic_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(self.source.topic_id)
        .bind(metadata["source_id"].as_i64())
        .fetch_one(conn)
        .await?)
    }

    /// `matches_metadata?(previous, current)`
    async fn matches(
        &mut self,
        conn: &mut PgConnection,
        previous: &Map<String, Value>,
        current: &Map<String, Value>,
    ) -> Result<bool, AppError> {
        let same = |key: &str| previous.get(key) == current.get(key);
        if !["version", "kind", "source_id", "user_id"]
            .into_iter()
            .all(same)
            || !self.reads_permitted(conn, previous).await?
        {
            return Ok(false);
        }
        if previous.get("rows_digest").is_none_or(Value::is_null) {
            return Ok(same("digest"));
        }
        let scope: Map<String, Value> = ["user_id", "authorization"]
            .into_iter()
            .map(|key| {
                let value = previous.get(key).cloned().unwrap_or_default();
                (key.to_string(), value)
            })
            .collect();
        Ok(same("rows_digest")
            && self.permitted_scope(conn, &Value::Object(scope)).await?
            && permitted_membership(
                previous.get("membership").unwrap_or(&Value::Null),
                current.get("membership").unwrap_or(&Value::Null),
            ))
    }

    /// `remember_reads(scope)`
    fn remember_reads(&mut self, scope: &Map<String, Value>) {
        for key in FORUM_IDS {
            let Some(ids) = scope.get(key).and_then(Value::as_array) else {
                continue;
            };
            let known = self.history_reads.entry(key).or_default();
            for id in ids.iter().filter_map(Value::as_i64) {
                if !known.contains(&id) {
                    known.push(id);
                }
            }
        }
    }

    async fn load_visibility(
        &mut self,
        conn: &mut PgConnection,
        key: &'static str,
        ids: &[i64],
    ) -> Result<(), AppError> {
        let known = self.visibility.entry(key).or_default();
        let missing: Vec<i64> = ids
            .iter()
            .copied()
            .filter(|id| !known.contains_key(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let relation = match key {
            "tag_ids" => format!(
                "tags WHERE {}",
                crate::tags::visible_tags_where(&self.guardian, self.settings)?
            ),
            "pm_topic_ids" => {
                let visible = self
                    .guardian
                    .visible_topic_clause(&mut *conn, self.settings, false)
                    .await?;
                format!(
                    "topics WHERE topics.deleted_at IS NULL \
                     AND topics.archetype = 'private_message' AND ({})",
                    visible.as_deref().unwrap_or("TRUE")
                )
            }
            _ => format!(
                "categories WHERE id IN ({})",
                self.guardian.allowed_category_ids_sql(self.settings)?
            ),
        };
        let visible: Vec<i64> = sqlx::query_scalar(&format!(
            "SELECT id::bigint FROM {relation} AND id = ANY($1)"
        ))
        .bind(&missing)
        .fetch_all(conn)
        .await?;
        let visible: HashSet<i64> = visible.into_iter().collect();
        known.extend(missing.into_iter().map(|id| (id, visible.contains(&id))));
        Ok(())
    }

    /// `forum_reads_permitted?(scope)`
    async fn reads_permitted(
        &mut self,
        conn: &mut PgConnection,
        scope: &Map<String, Value>,
    ) -> Result<bool, AppError> {
        let given = |key: &str| scope.get(key).filter(|v| !v.is_null());
        let user_id = json!(self.guardian.user_id());
        if given("forum_reader_id").is_some_and(|id| *id != user_id)
            || given("pm_topic_ids").is_some() && !self.guardian.can_tag_pms(self.settings)?
            || given("tag_ids").is_some() && !self.settings.get("tagging_enabled")?.truthy()
        {
            return Ok(false);
        }
        for key in FORUM_IDS {
            let Some(value) = given(key) else {
                continue;
            };
            let ids: Option<Vec<i64>> = value
                .as_array()
                .and_then(|ids| ids.iter().map(Value::as_i64).collect());
            let Some(ids) = ids else {
                return Ok(false);
            };
            self.load_visibility(conn, key, &ids).await?;
            if !ids.iter().all(|id| self.visibility[key][id]) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `permitted_evidence_scope?(provenance)`: the same reader, who has
    /// lost none of what they could see then.
    async fn permitted_scope(
        &mut self,
        conn: &mut PgConnection,
        provenance: &Value,
    ) -> Result<bool, AppError> {
        let Some(scope) = provenance.as_object() else {
            return Ok(false);
        };
        let user_id = scope.get("user_id").cloned().unwrap_or_default();
        if user_id != json!(self.guardian.user_id()) || !self.reads_permitted(conn, scope).await? {
            return Ok(false);
        }
        let previous = scope.get("authorization").cloned().unwrap_or_default();
        let current = self.authorization(conn).await?;
        if previous == current {
            return Ok(true);
        }
        let Some([groups, trust, staff, permissions]) = previous.as_array().map(Vec::as_slice)
        else {
            return Ok(false);
        };
        let (Some(groups), Some(permissions)) = (groups.as_array(), permissions.as_array()) else {
            return Ok(false);
        };
        let categories = |rows: &[Value]| -> Option<HashSet<i64>> {
            rows.iter().map(|row| row[0].as_i64()).collect()
        };
        let Some(before) = categories(permissions) else {
            return Ok(false);
        };
        let list = |index: usize| current[index].as_array().cloned().unwrap_or_default();
        let (now_groups, now_permissions) = (list(0), list(3));
        if groups.iter().any(|g| !now_groups.contains(g))
            || trust.as_i64().unwrap_or(0) > current[1].as_i64().unwrap_or(0)
            || *staff == json!(true) && current[2] != json!(true)
        {
            return Ok(false);
        }
        let now = categories(&now_permissions).unwrap_or_default();
        let lost: Vec<i64> = before.difference(&now).copied().collect();
        if lost.is_empty() {
            return Ok(true);
        }
        // A category opened to everyone has no grants left.
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM categories WHERE id = ANY($1) AND NOT read_restricted",
        )
        .bind(&lost)
        .fetch_one(conn)
        .await?;
        Ok(open == lost.len() as i64)
    }

    /// `metadata_for(source_id)`
    async fn metadata_for(
        &mut self,
        conn: &mut PgConnection,
        source_id: i64,
    ) -> Result<Map<String, Value>, AppError> {
        let visible = self
            .guardian
            .can_see_topic_ids(&mut *conn, self.settings, &[self.source.topic_id])
            .await?;
        if visible.is_empty() {
            return Err(ContextError::new("history_changed").into());
        }
        let relation = self.relation(conn, source_id, false).await?;
        type Row = (i64, Option<i64>, i32, Option<String>, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT posts.id::bigint, posts.user_id::bigint, posts.post_type, md5(posts.raw), \
             md5(post_custom_prompts.custom_prompt::text) FROM posts \
             LEFT JOIN post_custom_prompts ON post_custom_prompts.post_id = posts.id \
             WHERE {relation} ORDER BY posts.id"
        ))
        .fetch_all(&mut *conn)
        .await?;
        let rows = json!(rows);
        let authorization = self.authorization(conn).await?;
        let membership = self.membership(conn).await?;
        let digest = |v: &Value| -> String {
            Sha256::digest(rails_json(v).as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        };
        let metadata = json!({
            "version": VERSION,
            "kind": "post",
            "source_id": source_id,
            "user_id": self.guardian.user_id(),
            "rows_digest": digest(&rows),
            "digest": digest(&json!([rows, authorization, membership])),
            "authorization": authorization,
            "membership": membership,
        });
        match metadata {
            Value::Object(metadata) => Ok(metadata),
            _ => unreachable!("an object literal"),
        }
    }

    /// `single_reader?`: a personal message with nobody else in it.
    async fn single_reader(&mut self, conn: &mut PgConnection) -> Result<bool, AppError> {
        if let Some(single) = self.single_reader {
            return Ok(single);
        }
        let single = self.source.private_message
            && match self.membership(conn).await?.as_array().map(Vec::as_slice) {
                Some([users, groups]) => {
                    *groups == json!([]) && *users == json!([self.guardian.user_id()])
                }
                _ => false,
            };
        self.single_reader = Some(single);
        Ok(single)
    }

    /// `authorization_scope`: groups, trust level, staff, and the category
    /// grants those give.
    async fn authorization(&mut self, conn: &mut PgConnection) -> Result<Value, AppError> {
        if let Some(scope) = &self.authorization {
            return Ok(scope.clone());
        }
        let user = self.guardian.user();
        let groups: Vec<i64> = sqlx::query_scalar(
            "SELECT group_id::bigint FROM group_users WHERE user_id = $1 ORDER BY group_id",
        )
        .bind(self.guardian.user_id())
        .fetch_all(&mut *conn)
        .await?;
        let mut grants = groups.clone();
        grants.push(EVERYONE);
        if user.is_some() {
            grants.push(LOGGED_IN_USERS);
        }
        let permissions: Vec<(i64, i64, i32)> = sqlx::query_as(
            "SELECT category_id::bigint, group_id::bigint, permission_type FROM category_groups \
             WHERE group_id = ANY($1) ORDER BY category_id, group_id",
        )
        .bind(&grants)
        .fetch_all(conn)
        .await?;
        let scope = json!([
            groups,
            user.map(|u| u.trust_level),
            user.map(|u| u.admin || u.moderator),
            permissions,
        ]);
        self.authorization = Some(scope.clone());
        Ok(scope)
    }

    /// `membership_scope`: who is in a personal message.
    async fn membership(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        if !self.source.private_message {
            return Ok(Value::Null);
        }
        let users: Vec<i64> = sqlx::query_scalar(
            "SELECT u.id::bigint FROM topic_allowed_users a JOIN users u ON u.id = a.user_id \
             WHERE a.topic_id = $1 AND NOT (u.username = ANY($2)) ORDER BY u.id",
        )
        .bind(self.source.topic_id)
        .bind(&self.bot_usernames)
        .fetch_all(&mut *conn)
        .await?;
        let groups: Vec<i64> = sqlx::query_scalar(
            "SELECT g.id::bigint FROM topic_allowed_groups a JOIN groups g ON g.id = a.group_id \
             WHERE a.topic_id = $1 ORDER BY g.id",
        )
        .bind(self.source.topic_id)
        .fetch_all(conn)
        .await?;
        Ok(json!([users, groups]))
    }

    /// `source_relation(source_id, full:)`: the posts up to that one, as a
    /// condition; of a public topic only the latest, unless `full`.
    async fn relation(
        &self,
        conn: &mut PgConnection,
        source_id: i64,
        full: bool,
    ) -> Result<String, AppError> {
        let number: Option<i32> = sqlx::query_scalar(
            "SELECT post_number FROM posts WHERE id = $1 AND topic_id = $2 AND deleted_at IS NULL",
        )
        .bind(source_id)
        .bind(self.source.topic_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(number) = number.filter(|n| *n <= self.source.post_number) else {
            return Err(ContextError::new("invalid_checkpoint").into());
        };
        let types: Vec<String> = self
            .source
            .post_types()
            .iter()
            .map(i32::to_string)
            .collect();
        let relation = format!(
            "posts.topic_id = {} AND posts.deleted_at IS NULL AND posts.post_number <= {number} \
             AND posts.post_type IN ({}) AND {}",
            self.source.topic_id,
            types.join(", "),
            unhidden(conn, self.settings, &self.guardian, self.source.category_id).await?
        );
        if full || self.source.private_message {
            return Ok(relation);
        }
        Ok(format!(
            "posts.id IN (SELECT posts.id FROM posts WHERE {relation} \
             ORDER BY posts.post_number DESC LIMIT {PUBLIC_CONTEXT_MESSAGES})"
        ))
    }
}

/// `permitted_membership?(previous, current)`: nobody has left.
fn permitted_membership(previous: &Value, current: &Value) -> bool {
    match (previous, current) {
        (Value::Null, Value::Null) => true,
        (Value::Array(before), Value::Array(after)) if before.len() == 2 && after.len() == 2 => {
            before.iter().zip(after).all(|pair| match pair {
                (Value::Array(before), Value::Array(after)) => {
                    before.iter().all(|id| after.contains(id))
                }
                _ => false,
            })
        }
        _ => false,
    }
}

/// `add_ids(scope, key, ids)`
fn add_ids(scope: &mut Map<String, Value>, key: &str, ids: &[i64]) {
    if ids.is_empty() {
        return;
    }
    let mut all = scope
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for id in ids {
        if !all.contains(&json!(id)) {
            all.push(json!(id));
        }
    }
    scope.insert(key.into(), Value::Array(all));
}

/// `entry[index] = value`
pub fn put(entry: &mut Entry, index: usize, value: Value) {
    if entry.len() <= index {
        entry.resize(index + 1, Value::Null);
    }
    entry[index] = value;
}

/// A user entry nobody wrote, holding a summary.
pub fn checkpoint_start(entry: &Entry) -> bool {
    at(entry, 2) == "user"
        && at(entry, 1).as_str().is_none_or(crate::ruby::is_blank)
        && at(entry, 0)
            .as_str()
            .is_some_and(|text| text.starts_with(checkpoint::PREFIX))
}

/// `PromptMessagesBuilder.checkpoint_entry(raw_context)`: the last one's.
pub fn checkpoint_entry(entries: &[Entry]) -> Option<usize> {
    entries
        .windows(2)
        .rposition(|pair| checkpoint_start(&pair[0]) && at(&pair[1], 0) == checkpoint::ACK)
}
