//! `DiscourseAi::Completions::PromptMessagesBuilder`
//! (prompt_messages_builder.rb), for posts: a topic up to a post as a
//! prompt's messages, with what earlier replies' tools found. Chat's half
//! comes with the bot in chat (ROADMAP 202b7).

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Map, Value};
use sqlx::PgConnection;

use super::context_preparation::ContextError;
use super::history_snapshot::{
    Entry, HistorySnapshot, Source, at, checkpoint_entry, entries, unhidden,
};
use super::prompt::{
    ASSISTANT_CONTINUATION, Content, HISTORY_PREAMBLE, Message, MessageType, Part,
    historical_tool_evidence,
};
use super::tool_call_batch::ToolCallBatch;
use super::upload_encoder::{image, supported_image};
use super::uploads::attachment_type_for;
use super::{Cx, checkpoint};
use crate::AppError;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::runtime::sees_post;
use crate::plugins::ai::llm_model::LlmModel;

/// The messages of a page of history.
pub const MAX_CONTEXT_MESSAGES: i64 = 1000;
/// Those of a public topic.
pub const PUBLIC_CONTEXT_MESSAGES: i64 = 40;
const MAX_RECOVERY_BYTES: usize = 32 * 1024 * 1024;
const MAX_TOPIC_UPLOADS: usize = 5;
const SECONDS_PER_YEAR: f64 = 31_556_952.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// A message a turn.
    Bot,
    /// All of it in one message.
    Topic,
}

/// `messages_from_post`'s options.
#[derive(Debug, Clone, Copy)]
pub struct PostOptions<'a> {
    /// None goes by the topic: a personal message is a conversation.
    pub style: Option<Style>,
    pub max_posts: i64,
    pub bot_usernames: &'a [String],
    pub images: bool,
    pub documents: bool,
    pub attachment_types: &'a [String],
}

#[derive(sqlx::FromRow)]
struct Row {
    raw: String,
    username: String,
    #[sqlx(json(nullable))]
    custom_prompt: Option<Value>,
    upload_ids: Option<Vec<i64>>,
    created_at: NaiveDateTime,
    user_id: i64,
    post_number: i32,
    #[sqlx(skip)]
    entries: Vec<Entry>,
}

#[derive(sqlx::FromRow)]
struct PromptUpload {
    id: i64,
    sha1: Option<String>,
    extension: Option<String>,
    original_filename: String,
    secure: bool,
    access_control_post_id: Option<i64>,
}

impl PromptUpload {
    /// `short_url`
    fn short_url(&self) -> Option<String> {
        let name = crate::pretty_text::helpers::base62_sha1(self.sha1.as_deref()?)?;
        Some(match self.extension.as_deref() {
            Some(extension) if !extension.is_empty() => format!("upload://{name}.{extension}"),
            _ => format!("upload://{name}"),
        })
    }
}

/// The uploads a reader may have sent to the model, in the order given
/// (`filtered_upload_ids_for_prompt`).
async fn allowed_uploads(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    guardian: &Guardian,
    options: &PostOptions<'_>,
    ids: &[i64],
) -> Result<Vec<PromptUpload>, AppError> {
    if ids.is_empty() || !options.images && !options.documents {
        return Ok(Vec::new());
    }
    let found: Vec<PromptUpload> = sqlx::query_as(
        "SELECT u.id::bigint AS id, u.sha1, u.extension, u.original_filename, u.secure, \
         u.access_control_post_id::bigint AS access_control_post_id \
         FROM unnest($1::bigint[]) WITH ORDINALITY AS given(id, at) \
         JOIN uploads u ON u.id = given.id ORDER BY given.at",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    let types = LlmModel::normalize_attachment_types(options.attachment_types);
    let mut allowed = Vec::new();
    for upload in found {
        let extension = upload.extension.as_deref();
        let sendable = if image(extension, &upload.original_filename) {
            options.images && supported_image(extension)
        } else {
            let mime = crate::file_store::mime_type(&upload.original_filename)
                .unwrap_or("application/octet-stream");
            options.documents && types.contains(&attachment_type_for(extension.unwrap_or(""), mime))
        };
        let visible = sendable
            && match upload.access_control_post_id {
                None => !upload.secure,
                Some(post_id) => sees_post(cx, conn, guardian, post_id).await?,
            };
        if visible {
            allowed.push(upload);
        }
    }
    Ok(allowed)
}

/// `messages_from_post(post, guardian:, ...)`: with a snapshot, history is
/// kept whole, or taken from a checkpoint that still holds.
pub async fn messages_from_post<'a>(
    cx: &Cx<'a>,
    conn: &mut PgConnection,
    source: &Source,
    guardian: &Guardian,
    options: &PostOptions<'_>,
    mut snapshot: Option<&mut HistorySnapshot<'a>>,
) -> Result<Vec<Message>, AppError> {
    let public = !source.private_message;
    let preserve = snapshot.is_some();
    let limit = if public && preserve {
        options.max_posts.min(PUBLIC_CONTEXT_MESSAGES)
    } else {
        options.max_posts
    };
    let visible = unhidden(conn, cx.settings, guardian, source.category_id).await?;
    let mut boundary = None;
    let mut rows = Vec::new();
    match snapshot.as_deref_mut().filter(|_| !public) {
        None => rows = page(conn, source, &visible, source.post_number + 1, limit).await?,
        Some(snapshot) => {
            let mut before = source.post_number + 1;
            let mut bytes = 0;
            loop {
                let mut found = page(conn, source, &visible, before, MAX_CONTEXT_MESSAGES).await?;
                if found.is_empty() {
                    break;
                }
                snapshot
                    .preload_visibility(conn, found.iter().map(|r| &r.entries))
                    .await?;
                if boundary.is_none() {
                    for row in &found {
                        if snapshot.authorized_evidence(conn, &row.entries).await?
                            && let Some(covered) =
                                usable_checkpoint(conn, snapshot, row, None).await?
                        {
                            boundary = Some(covered);
                            break;
                        }
                    }
                }
                if let Some(boundary) = boundary {
                    found.retain(|row| row.post_number > boundary);
                }
                bytes += found.iter().map(Row::bytes).sum::<usize>();
                if bytes > MAX_RECOVERY_BYTES {
                    return Err(ContextError::new("history_recovery_limit").into());
                }
                let (length, last) = (found.len(), found.last().map(|r| r.post_number));
                rows.append(&mut found);
                if boundary.is_some_and(|b| last.is_none_or(|last| last <= b + 1))
                    || (length as i64) < MAX_CONTEXT_MESSAGES
                {
                    break;
                }
                before = last.unwrap_or(before);
            }
        }
    }

    let mut own;
    let evidence = match snapshot {
        Some(snapshot) => snapshot,
        None => {
            own = HistorySnapshot::post(
                conn,
                cx.settings,
                source.clone(),
                guardian.clone(),
                options.bot_usernames,
                false,
            )
            .await?;
            &mut own
        }
    };
    if public || !preserve {
        evidence
            .preload_visibility(conn, rows.iter().map(|r| &r.entries))
            .await?;
    }
    let mut requester = None;
    for row in rows.iter_mut().rev() {
        if options.bot_usernames.contains(&row.username) {
            row.entries = evidence
                .filter_evidence(conn, &row.entries, requester)
                .await?;
        } else {
            requester = Some(row.user_id);
        }
    }

    let reader = Reader {
        cx,
        guardian,
        options,
    };
    let mut builder = Builder {
        preserve_history: preserve,
        messages: Vec::new(),
    };
    if preserve {
        let mut carrier = None;
        if !public {
            for (index, row) in rows.iter().enumerate() {
                if let Some(covered) = usable_checkpoint(conn, evidence, row, boundary).await? {
                    carrier = Some((index, covered));
                    break;
                }
            }
        }
        if boundary.is_some() && carrier.is_none() {
            return Err(ContextError::new("history_changed").into());
        }
        if let Some((index, covered)) = carrier {
            let (prefix, remainder) = checkpoint_parts(std::mem::take(&mut rows[index].entries));
            rows[index].entries = remainder;
            rows.retain(|row| row.post_number > covered);
            for entry in &prefix {
                builder.messages.extend(reader.message(conn, entry).await?);
            }
        }
        for row in &mut rows {
            while let Some(index) = checkpoint_entry(&row.entries) {
                row.entries.drain(index..index + 2);
            }
        }
    }

    for row in rows.iter().rev() {
        let ids = row.upload_ids.as_deref().unwrap_or_default();
        let mut uploads = allowed_uploads(cx, conn, guardian, options, ids).await?;
        let created_at = Some(row.created_at.and_utc());
        if row.entries.is_empty() {
            let user = !options.bot_usernames.contains(&row.username);
            let kind = if user {
                MessageType::User
            } else {
                MessageType::Model
            };
            let mut message = Message::new(kind, row.raw.as_str());
            message.id = user.then(|| row.username.clone());
            attach(&mut message, &uploads);
            builder.messages.push(Built {
                message,
                created_at,
                missing: false,
            });
            continue;
        }
        for entry in &row.entries {
            let Some(mut built) = reader.message(conn, entry).await? else {
                continue;
            };
            built.created_at = created_at;
            if built.message.kind == MessageType::Model && !uploads.is_empty() {
                let text = built.message.content.text();
                let named: Vec<PromptUpload> = uploads
                    .extract_if(.., |u| u.short_url().is_some_and(|url| text.contains(&url)))
                    .collect();
                attach(&mut built.message, &named);
            }
            builder.messages.push(built);
        }
    }

    if public
        && preserve
        && let Some(first) = builder.messages.first_mut()
    {
        let mut parts = vec![Part::Text(format!(
            "Public context is scoped to the latest {limit} visible source messages. Earlier public history is not included.\n"
        ))];
        parts.extend(first.message.content.parts());
        first.message.content = Content::Parts(parts);
        // Rails finds a message's time by the message as it was.
        first.created_at = None;
    }
    let default = if public { Style::Topic } else { Style::Bot };
    match options.style.unwrap_or(default) {
        Style::Bot => builder.conversation(),
        Style::Topic => Ok(vec![builder.topic(cx, conn, source).await?]),
    }
}

/// The posts before a number, the latest first.
async fn page(
    conn: &mut PgConnection,
    source: &Source,
    visible: &str,
    before: i32,
    limit: i64,
) -> Result<Vec<Row>, AppError> {
    let mut rows: Vec<Row> = sqlx::query_as(&format!(
        "SELECT posts.raw, users.username, prompts.custom_prompt, \
         (SELECT array_agg(ref.upload_id::bigint) FROM upload_references ref \
            JOIN uploads u ON u.id = ref.upload_id \
            WHERE ref.target_type = 'Post' AND ref.target_id = posts.id) AS upload_ids, \
         posts.created_at, posts.user_id::bigint AS user_id, posts.post_number \
         FROM posts JOIN users ON users.id = posts.user_id \
         LEFT JOIN post_custom_prompts prompts ON prompts.post_id = posts.id \
         WHERE posts.topic_id = $1 AND posts.deleted_at IS NULL AND posts.post_number < $2 \
         AND posts.post_type = ANY($3) AND {visible} \
         ORDER BY posts.post_number DESC LIMIT $4"
    ))
    .bind(source.topic_id)
    .bind(before)
    .bind(source.post_types())
    .bind(limit)
    .fetch_all(conn)
    .await?;
    for row in &mut rows {
        row.entries = row
            .custom_prompt
            .take()
            .as_ref()
            .map(entries)
            .unwrap_or_default();
    }
    Ok(rows)
}

impl Row {
    /// About its size as JSON.
    fn bytes(&self) -> usize {
        let entries: usize = self
            .entries
            .iter()
            .flatten()
            .map(|v| v.to_string().len())
            .sum();
        self.raw.len() + self.username.len() + entries + 64
    }
}

/// `usable_checkpoint(entries, snapshot, carrier_position, minimum_coverage:)`:
/// the post the row's checkpoint reaches to, if it still holds.
async fn usable_checkpoint(
    conn: &mut PgConnection,
    snapshot: &mut HistorySnapshot<'_>,
    row: &Row,
    minimum: Option<i32>,
) -> Result<Option<i32>, AppError> {
    let Some(index) = checkpoint_entry(&row.entries) else {
        return Ok(None);
    };
    let metadata = at(&row.entries[index], 6);
    if !snapshot.validate_checkpoint(conn, metadata).await? {
        return Ok(None);
    }
    let covered = snapshot.covered_position(conn, metadata).await?;
    Ok((covered < row.post_number && minimum.is_none_or(|m| covered >= m)).then_some(covered))
}

/// `checkpoint_parts(entries, snapshot)`: the checkpoint with what was kept
/// beside it, and what followed.
fn checkpoint_parts(mut all: Vec<Entry>) -> (Vec<Entry>, Vec<Entry>) {
    let index = checkpoint_entry(&all).unwrap_or(0);
    let mut remainder = all.split_off((index + 2).min(all.len()));
    let mut prefix = all.split_off(index);
    prefix.append(&mut all);
    let requests = remainder.iter().take_while(|e| at(e, 2) == "user").count();
    prefix.extend(remainder.drain(..requests));
    (prefix, remainder)
}

fn attach(message: &mut Message, uploads: &[PromptUpload]) {
    if uploads.is_empty() {
        return;
    }
    let mut parts = message.content.parts();
    parts.extend(uploads.iter().map(|u| Part::Upload(u.id)));
    message.content = Content::Parts(parts);
}

struct Reader<'a> {
    cx: &'a Cx<'a>,
    guardian: &'a Guardian,
    options: &'a PostOptions<'a>,
}

impl Reader<'_> {
    /// A stored entry as a message (`custom_prompt_translation` and `push`).
    async fn message(
        &self,
        conn: &mut PgConnection,
        entry: &Entry,
    ) -> Result<Option<Built>, AppError> {
        let kind = match at(entry, 2).as_str().unwrap_or("") {
            // Functions from before tools have no call id; the system's
            // words are never history.
            "function" | "system" => return Ok(None),
            kind if crate::ruby::is_blank(kind) => MessageType::Model,
            "model" => MessageType::Model,
            "user" => MessageType::User,
            "tool" => MessageType::Tool,
            "tool_call" => MessageType::ToolCall,
            other => {
                return Err(std::io::Error::other(format!("unknown message type {other}")).into());
            }
        };
        let text = |v: &Value| match v {
            Value::Null | Value::Bool(false) => None,
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        };
        let content = match at(entry, 0) {
            Value::Array(parts) => {
                let id = |part: &Value| {
                    let id = &part["upload_id"];
                    id.as_i64().or_else(|| id.as_str()?.parse().ok())
                };
                let ids: Vec<i64> = parts.iter().filter_map(id).collect();
                let allowed =
                    allowed_uploads(self.cx, conn, self.guardian, self.options, &ids).await?;
                Content::Parts(
                    parts
                        .iter()
                        .filter_map(|part| match (part, id(part)) {
                            (Value::String(text), _) => Some(Part::Text(text.clone())),
                            (_, Some(id)) => allowed
                                .iter()
                                .any(|u| u.id == id)
                                .then_some(Part::Upload(id)),
                            _ => None,
                        })
                        .collect(),
                )
            }
            other => Content::Text(text(other).unwrap_or_default()),
        };
        let mut message = Message::new(kind, content);
        if kind != MessageType::Model {
            message.id = text(at(entry, 1));
        }
        message.name = text(at(entry, 3));
        message.provider_data = at(entry, 5)
            .as_object()
            .filter(|data| !data.is_empty())
            .cloned();
        read_thinking(&mut message, at(entry, 4));
        Ok(Some(Built {
            message,
            created_at: None,
            missing: at(entry, 0).is_null(),
        }))
    }
}

/// A stored entry's thinking: a text, or a hash in one of two shapes.
fn read_thinking(message: &mut Message, thinking: &Value) {
    let Some(stored) = thinking.as_object() else {
        message.thinking = thinking.as_str().map(str::to_string);
        return;
    };
    let given = |key: &str| {
        stored
            .get(key)
            .filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
    };
    let text = |key: &str| given(key).and_then(Value::as_str).map(str::to_string);
    if given("message").is_some() || given("provider_info").is_some() {
        message.thinking = text("message");
        message.thinking_provider_info = given("provider_info")
            .and_then(Value::as_object)
            .filter(|info| !info.is_empty())
            .cloned();
        return;
    }
    message.thinking = text("thinking");
    let mut signatures = Map::new();
    for (from, to) in [
        ("thinking_signature", "signature"),
        ("redacted_thinking_signature", "redacted_signature"),
    ] {
        if let Some(signature) = given(from) {
            signatures.insert(to.into(), signature.clone());
        }
    }
    if !signatures.is_empty() {
        let mut info = Map::new();
        info.insert("anthropic".into(), Value::Object(signatures));
        message.thinking_provider_info = Some(info);
    }
}

struct Built {
    message: Message,
    created_at: Option<DateTime<Utc>>,
    /// Its content is null: a reply that was stopped.
    missing: bool,
}

struct Builder {
    preserve_history: bool,
    messages: Vec<Built>,
}

impl Builder {
    /// `messages_after_last_compression`
    fn after_checkpoint(self) -> (bool, Vec<Built>) {
        let mut built = self.messages;
        let messages: Vec<Message> = built.iter().map(|b| b.message.clone()).collect();
        if let Some(index) = checkpoint::index(&messages) {
            built.drain(..index);
        }
        (self.preserve_history, built)
    }

    /// `valid_messages_array`: starting and ending with the user, turn by
    /// turn. Kept history loses nothing to that.
    fn conversation(self) -> Result<Vec<Message>, AppError> {
        let (preserve, built) = self.after_checkpoint();
        let mut messages: Vec<Message> = built
            .into_iter()
            .map(|b| {
                let mut message = b.message;
                if b.missing && message.kind == MessageType::Model {
                    message.content = "Reply cancelled by user.".into();
                }
                message
            })
            .collect();
        if preserve {
            for index in ToolCallBatch::incomplete_indices(&messages, false) {
                messages[index] = historical_tool_evidence(&messages[index]);
            }
        }
        let batch_error = || ContextError::new("incomplete_tool_batch");
        let present =
            |info: &Option<Map<String, Value>>| info.as_ref().is_some_and(|info| !info.is_empty());
        let mut result: Vec<Message> = Vec::new();
        for message in messages {
            if result.is_empty() && message.kind != MessageType::User {
                if !preserve {
                    continue;
                }
                result.push(Message::separator(HISTORY_PREAMBLE));
            }
            let last_kind = |result: &[Message]| result.last().map(|m| m.kind);
            if last_kind(&result) == Some(MessageType::ToolCall)
                && !ToolCallBatch::tool_message(&message)
            {
                if preserve {
                    return Err(batch_error().into());
                }
                result.pop();
            }
            if message.kind == MessageType::Tool
                && !result.last().is_some_and(ToolCallBatch::tool_message)
            {
                if preserve {
                    return Err(batch_error().into());
                }
                continue;
            }
            let repeated =
                last_kind(&result) == Some(message.kind) && !ToolCallBatch::tool_message(&message);
            let Some(last) = result.last_mut().filter(|_| repeated) else {
                result.push(message);
                continue;
            };
            if message.kind == MessageType::User {
                let named = |id: Option<String>, content: &Content| {
                    let mut parts = content.parts();
                    if let Some(id) = id {
                        parts.insert(0, Part::Text(format!("{id}: ")));
                    }
                    parts
                };
                let mut parts = named(last.id.take(), &last.content);
                parts.push(Part::Text("\n".into()));
                parts.extend(named(message.id, &message.content));
                last.content = compressed(parts, preserve);
            } else if !preserve {
                last.content = message.content;
            } else if present(&last.thinking_provider_info)
                || present(&message.thinking_provider_info)
                || present(&last.provider_data)
                || present(&message.provider_data)
            {
                result.push(Message::separator(ASSISTANT_CONTINUATION));
                result.push(message);
            } else {
                let mut parts = last.content.parts();
                parts.push(Part::Text("\n".into()));
                parts.extend(message.content.parts());
                last.content = compressed(parts, preserve);
                let thinking: Vec<String> = last
                    .thinking
                    .take()
                    .into_iter()
                    .chain(message.thinking)
                    .collect();
                last.thinking = (!thinking.is_empty()).then(|| thinking.join("\n"));
            }
        }
        Ok(result)
    }

    /// `topic_array`
    async fn topic(
        self,
        cx: &Cx<'_>,
        conn: &mut PgConnection,
        source: &Source,
    ) -> Result<Message, AppError> {
        let (preserve, mut built) = self.after_checkpoint();
        let mut parts = vec![
            Part::Text("You are operating in a Discourse forum.\n\n".into()),
            Part::Text(topic_info(cx, conn, source).await?),
        ];
        let users: Vec<&Message> = built
            .iter()
            .map(|b| &b.message)
            .filter(|m| m.kind == MessageType::User)
            .collect();
        if !users.is_empty() {
            let names: Vec<String> = users.iter().filter_map(|m| m.id.clone()).collect();
            parts.push(Part::Text(user_infos(cx, conn, &names).await?));
        }
        let latest = built.pop();
        let speaker = |m: &Message| m.id.clone().unwrap_or_else(|| "User".into());
        if !built.is_empty() {
            parts.push(Part::Text("Here is the conversation so far:\n".into()));
            let now = crate::clock::now();
            for b in &built {
                parts.push(Part::Text(format!("{}: ", speaker(&b.message))));
                if let Some(at) = b.created_at {
                    parts.push(Part::Text(format!("({}) ", ago(now, at))));
                }
                parts.extend(b.message.content.parts());
                parts.push(Part::Text("\n\n".into()));
            }
        }
        if let Some(latest) = latest {
            parts.push(Part::Text(format!(
                "Latest post is by {} who just posted:\n",
                speaker(&latest.message)
            )));
            parts.extend(latest.message.content.parts());
        }
        Ok(Message::new(MessageType::User, compressed(parts, preserve)))
    }
}

/// `compress_messages_buffer`: texts beside each other as one, and only the
/// latest uploads unless history is kept.
fn compressed(parts: Vec<Part>, preserve: bool) -> Content {
    let mut out: Vec<Part> = Vec::new();
    let mut text = String::new();
    let flush = |text: &mut String, out: &mut Vec<Part>| {
        if !crate::ruby::is_blank(text) {
            out.push(Part::Text(std::mem::take(text)));
        }
        text.clear();
    };
    let mut uploads = 0;
    for part in parts {
        match part {
            Part::Text(s) => text.push_str(&s),
            upload => {
                flush(&mut text, &mut out);
                out.push(upload);
                uploads += 1;
            }
        }
    }
    flush(&mut text, &mut out);
    if !preserve {
        let mut excess = uploads.max(MAX_TOPIC_UPLOADS) - MAX_TOPIC_UPLOADS;
        out.retain(|part| {
            let drop = excess > 0 && !matches!(part, Part::Text(_));
            excess -= usize::from(drop);
            !drop
        });
    }
    match out.as_slice() {
        [Part::Text(only)] => Content::Text(only.clone()),
        _ => Content::Parts(out),
    }
}

/// `format_topic_info(topic)`
async fn topic_info(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    source: &Source,
) -> Result<String, AppError> {
    let (title, slug, posts_count, category): (String, Option<String>, i32, Option<String>) =
        sqlx::query_as(
            "SELECT t.title, t.slug, t.posts_count, c.name FROM topics t \
             LEFT JOIN categories c ON c.id = t.category_id WHERE t.id = $1",
        )
        .bind(source.topic_id)
        .fetch_one(&mut *conn)
        .await?;
    let url = format!(
        "{}/t/{}/{}",
        crate::url::Urls {
            config: cx.config,
            settings: cx.settings,
        }
        .base_url()?,
        slug.as_deref().filter(|s| !s.is_empty()).unwrap_or("topic"),
        source.topic_id
    );
    let mut info = String::from(if source.private_message {
        "Private message info.\n"
    } else {
        "Topic information:\n"
    });
    info.push_str(&format!("- URL: {url}\n- Title: {title}\n"));
    if cx.settings.get("tagging_enabled")?.truthy() {
        let mut tags: Vec<String> = sqlx::query_scalar(
            "SELECT tags.name FROM tags JOIN topic_tags ON topic_tags.tag_id = tags.id \
             WHERE topic_tags.topic_id = $1 ORDER BY topic_tags.id",
        )
        .bind(source.topic_id)
        .fetch_all(&mut *conn)
        .await?;
        if !tags.is_empty() {
            let hidden =
                crate::tags::tagging::hidden_tag_names(conn, cx.settings, &Guardian::anonymous())
                    .await?;
            tags.retain(|t| !hidden.contains(t));
        }
        if !tags.is_empty() {
            info.push_str(&format!("- Tags: {}\n", tags.join(", ")));
        }
    }
    if let Some(category) = category.filter(|_| !source.private_message) {
        info.push_str(&format!("- Category: {category}\n"));
    }
    info.push_str(&format!("- Number of replies: {}\n\n", posts_count - 1));
    Ok(info)
}

#[derive(sqlx::FromRow)]
struct UserInfo {
    username: String,
    name: Option<String>,
    admin: bool,
    moderator: bool,
    trust_level: i32,
    created_at: NaiveDateTime,
    post_count: i32,
}

/// `format_user_infos(usernames)`
async fn user_infos(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    usernames: &[String],
) -> Result<String, AppError> {
    let users: Vec<UserInfo> = sqlx::query_as(
        "SELECT u.username, u.name, u.admin, u.moderator, u.trust_level, u.created_at, \
         COALESCE(s.post_count, 0) AS post_count \
         FROM users u LEFT JOIN user_stats s ON s.user_id = u.id \
         WHERE u.username = ANY($1) ORDER BY u.id",
    )
    .bind(usernames)
    .fetch_all(conn)
    .await?;
    let names = cx.settings.get("enable_names")?.truthy();
    let now = crate::clock::now();
    let lines: Vec<String> = users
        .iter()
        .map(|user| {
            let mut info = Vec::new();
            if user.moderator {
                info.push("moderator".to_string());
            } else if user.admin {
                info.push("admin".to_string());
            }
            if user.trust_level > 0 {
                info.push(format!("Trust level {}", user.trust_level));
            }
            info.push(account_age(seconds(now, user.created_at.and_utc())));
            if user.post_count > 0 {
                info.push(format!("{} posts", user.post_count));
            }
            let author = if names {
                let name = user.name.as_deref().unwrap_or_default();
                format!("{} ({name})", user.username)
            } else {
                user.username.clone()
            };
            format!("{author}: {}", info.join(", "))
        })
        .collect();
    Ok(if lines.is_empty() {
        "User information:\n".into()
    } else {
        format!("User information:\n- {}\n\n", lines.join("\n- "))
    })
}

fn seconds(now: DateTime<Utc>, then: DateTime<Utc>) -> f64 {
    (now - then).num_milliseconds() as f64 / 1000.0
}

/// `account_age(user)`
fn account_age(seconds: f64) -> String {
    let years = (seconds / SECONDS_PER_YEAR).round() as i64;
    let months = ((seconds / (SECONDS_PER_YEAR / 12.0)).round() as i64).rem_euclid(12);
    let mut age = Vec::new();
    for (n, unit) in [(years, "year"), (months, "month")] {
        if n > 0 {
            age.push(counted(n, unit));
        }
    }
    if age.is_empty() {
        "new account".into()
    } else {
        format!("account age: {}", age.join(" "))
    }
}

fn counted(n: i64, unit: &str) -> String {
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// `format_timestamp(timestamp)`
fn ago(now: DateTime<Utc>, then: DateTime<Utc>) -> String {
    const DAY: f64 = 86_400.0;
    let passed = seconds(now, then);
    if passed < 60.0 {
        return "just now".into();
    }
    let (size, unit) = match passed {
        s if s < 3600.0 => (60.0, "minute"),
        s if s < DAY => (3600.0, "hour"),
        s if s < 7.0 * DAY => (DAY, "day"),
        s if s < 30.0 * DAY => (7.0 * DAY, "week"),
        s if s < 365.0 * DAY => (30.0 * DAY, "month"),
        _ => (365.0 * DAY, "year"),
    };
    format!("{} ago", counted((passed / size).round() as i64, unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_rounded() {
        assert_eq!(account_age(3600.0), "new account");
        assert_eq!(account_age(SECONDS_PER_YEAR), "account age: 1 year");
        assert_eq!(
            account_age(SECONDS_PER_YEAR * 2.25),
            "account age: 2 years 3 months"
        );
        let now = crate::clock::now();
        let then = |s: i64| ago(now, now - chrono::Duration::seconds(s));
        assert_eq!(then(59), "just now");
        assert_eq!(then(61), "1 minute ago");
        assert_eq!(then(86_000), "24 hours ago");
        assert_eq!(then(86_400 * 11), "2 weeks ago");
        assert_eq!(then(86_400 * 700), "2 years ago");
    }

    #[test]
    fn only_the_latest_uploads_stay_unless_history_is_kept() {
        let parts = || {
            let mut parts: Vec<Part> = (0..7).map(Part::Upload).collect();
            parts.insert(1, Part::Text("a".into()));
            parts.insert(2, Part::Text("b".into()));
            parts
        };
        let Content::Parts(kept) = compressed(parts(), false) else {
            panic!("uploads are parts");
        };
        assert_eq!(kept[0], Part::Text("ab".into()));
        assert_eq!(kept[1..], (2..7).map(Part::Upload).collect::<Vec<_>>());
        assert_eq!(compressed(parts(), true).parts().len(), 8);
        let blank = vec![Part::Text(" ".into()), Part::Upload(1)];
        assert_eq!(
            compressed(blank, true),
            Content::Parts(vec![Part::Upload(1)])
        );
    }
}
