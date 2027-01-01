//! GET /live: a page's live updates as server-sent events of HTML for
//! htmx, one stream per page. Every event is htmx out-of-band swaps into
//! the page, rendered for this viewer:
//!
//! - `post`, on a topic page (`topic=<id>`): each change on the topic's
//!   channel that is about a post, the post appended when created,
//!   replaced when changed, removed when deleted or not visible to them.
//! - `more-topics`, on a message's page for the member reading it: the
//!   browse more line under its suggested messages (BrowseMore), counted
//!   again from their PrivateMessageTopicTrackingState report after each
//!   message on their own and their groups'
//!   `/private-message-topic-tracking-state` channels that changes
//!   pmTopicTrackingState's states (a new message not their own, a reply,
//!   a read; their own reading comes back as a read).
//! - `list`, on list pages and for members everywhere: the latest list's
//!   "N new or updated topics" banner (`filter=latest`, `since` the page's
//!   render time), the viewer's own list query run again, and a member's
//!   new and unread counts from their TopicTrackingState report, in the
//!   nav pills (`nav`, the active pill) and on the sidebar's links
//!   (`sidebar`, its Active key); on connect and after the tracking
//!   messages they may hear.
//! - `header`, for members: the avatar's badge (crate::header_badge), on
//!   connect and from their notification state, reviewable counts and do
//!   not disturb, and the alert for a new notification. A staff member's
//!   reviewable counts also redraw the sidebar's review link.
//! - with enable_user_status, /user-status (UserStatusManager's and the
//!   current user's subscriptions): the member's own status redraws the
//!   avatar's bubble, and on a topic page the posts it shows by or
//!   mentioning a user whose status changed are drawn again with it.
//!   Chat's statuses are the page's own to redraw: a `user-status` event
//!   carries each changed user's id, username and status (null once
//!   cleared) as JSON for static/js/user-status.js, and the sidebar's
//!   chat sections are drawn again for a DM's link.
//! - `banner`, for everyone: `/site/banner`'s banner (null once removed),
//!   which static/js/site-banner.js draws.
//!
//! The stream starts after the Last-Event-ID header (the browser
//! reconnecting), else `position` (the page's `bus-position`), else now;
//! an event's id is the bus position it brings the page up to. Who may hear
//! what is decided by the viewer's audience tags, as for /bus/events.
//! Messages that arrive together are handled as one batch: the lists are
//! counted once for it, and nothing is sent when nothing changed.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::time::Duration;

use askama::Template;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDateTime;
use futures_util::stream;
use pg_bus::{Filter, Item, Message, Position, Subscription};
use serde::Deserialize;
use serde_json::Value;

use crate::guardian::Guardian;
use crate::html::PostFragment;
use crate::plugins::ai::ai_bot::conversation_titler::TITLES_CHANNEL;
use crate::plugins::ai::ai_bot::playground;
use crate::posting::revisions::find_post_with_deleted;
use crate::session::current::AuthGuardian;
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, AppState};

/// The stream ends after about this long and the browser reconnects with
/// its last event id, which checks the viewer's session again.
const MAX_LIFETIME: Duration = Duration::from_secs(600);

/// TopicTrackingState's channels; a member's own `/unread/<id>` too.
const TRACKING_CHANNELS: [&str; 5] = ["/latest", "/new", "/unread", "/delete", "/recover"];

/// ChatSubscriptionsManager's global channels: a channel the member was
/// added to, and status, edit and member count changes to theirs.
const CHAT_GLOBAL_CHANNELS: [&str; 4] = [
    "/chat/new-channel",
    "/chat/channel-status",
    "/chat/channel-edits",
    "/chat/channel-metadata",
];

/// What a followed chat channel is heard on: its new messages, the
/// member's mentions in it, and being kicked from it.
fn followed_chat_channels(channel_id: i64) -> [String; 3] {
    [
        format!("/chat/{channel_id}/new-messages"),
        format!("/chat/{channel_id}/new-mentions"),
        format!("/chat/{channel_id}/kick"),
    ]
}

#[derive(Deserialize, Default)]
pub struct Params {
    position: Option<String>,
    /// The topic the page shows.
    topic: Option<String>,
    /// The page is the topic's last, where new posts are appended.
    tail: Option<String>,
    /// The list the page shows (`latest`, `new`, `unread`).
    filter: Option<String>,
    /// When the page was rendered, in milliseconds: on the latest list,
    /// topics bumped after it are the new or updated ones.
    since: Option<i64>,
    /// The page's active nav pill: a member's counts in the pills.
    nav: Option<String>,
    /// A member's unified new list, its category, no_subcategories and
    /// tag (`<id>.<0|1>.<id>`, html::latest_page): the counts on its
    /// All / Topics / Replies toggle.
    new_list: Option<String>,
    /// The page's sidebar (`Active::key`): a member's counts on its links.
    sidebar: Option<String>,
    /// The topic page's posts, `<first>-<last>` post numbers.
    posts: Option<String>,
    /// A member who chats, the page's `Active::key`: chat's header icon and
    /// sidebar sections kept current.
    chat: Option<String>,
    /// An admin page: the admin panel in the sidebar's place, so chat's
    /// header icon is kept current but not its sidebar sections, which
    /// the page doesn't draw.
    admin_panel: Option<String>,
    /// A page with the AI bot's conversations panel: the titles the bot
    /// gives them.
    ai: Option<String>,
}

/// GET /live
pub async fn page(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let topic_id = match params.topic.as_deref().filter(|t| !t.is_empty()) {
        Some(raw) => {
            let Ok(id) = raw.parse::<i32>() else {
                return Ok(StatusCode::NOT_FOUND.into_response());
            };
            // A topic the viewer cannot see has no live updates for them.
            let visible =
                match crate::topic_guardian::TopicCtx::load(&mut conn, &settings, &guardian, id)
                    .await?
                {
                    Some(topic) => {
                        let secure = guardian.secure_category_ids(&mut conn, &settings).await?;
                        guardian.can_see_topic(&settings, &topic, true, &secure)?
                    }
                    None => false,
                };
            if !visible {
                return Ok(StatusCode::NOT_FOUND.into_response());
            }
            Some(id)
        }
        None => None,
    };
    let tags = crate::bus::tags(&mut conn, &settings, guardian.user_id()).await?;
    drop(conn);
    let from = match pg_bus::sse::last_event_id(&headers) {
        Some(position) => position,
        None => match params.position.as_deref().filter(|p| !p.is_empty()) {
            Some(raw) => match raw.parse() {
                Ok(position) => position,
                Err(_) => return Ok((StatusCode::BAD_REQUEST, "invalid position").into_response()),
            },
            None => state.bus.now().await?,
        },
    };
    let since = match params.filter.as_deref() {
        Some("latest") => params
            .since
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|t| t.naive_utc()),
        _ => None,
    };
    let user_id = guardian.user_id();
    // Lists are kept current for the banner, and for a member's counts.
    let lists = since.is_some() || user_id.is_some();

    let user_status = settings.get("enable_user_status")?.truthy();
    // The site banner (the banner initializer's subscription), everyone's.
    let mut channels = vec![crate::topics::banner::CHANNEL.to_string()];
    if user_status && (topic_id.is_some() || user_id.is_some()) {
        channels.push("/user-status".to_string());
    }
    if let Some(id) = topic_id {
        channels.push(crate::bus::topic_channel(id));
        // discourse-poll's changes to the topic's polls.
        channels.push(format!("/polls/{id}"));
        // discourse-ai's replies as its bot writes them.
        if crate::plugins::ai::enabled(&settings)? && user_id.is_some() {
            channels.push(playground::reply_channel(id));
        }
    }
    if lists {
        channels.extend(TRACKING_CHANNELS.iter().map(|c| c.to_string()));
    }
    if let Some(id) = user_id {
        channels.push(format!("/unread/{id}"));
        channels.push(crate::bus::notification_channel(id));
        channels.push(format!("/notification-alert/{id}"));
        channels.push(format!("/reviewable_counts/{id}"));
        channels.push(format!("/do-not-disturb/{id}"));
        if params.ai.is_some() && crate::plugins::ai::enabled(&settings)? {
            channels.push(TITLES_CHANNEL.to_string());
        }
    }
    // Chat's unread state: its followed channels' new messages and the
    // member's mentions in them, and their own read tracking.
    let chat = params
        .chat
        .filter(|_| user_id.is_some())
        .map(|key| crate::sidebar::Active::parse(&key));
    let mut chat_channels = Vec::new();
    if let (Some(_), Some(id)) = (&chat, user_id) {
        let mut conn = state.pool.acquire().await?;
        let followed: Vec<i64> = sqlx::query_scalar(
            "SELECT chat_channel_id FROM user_chat_channel_memberships WHERE user_id = $1 AND following",
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;
        for channel in followed {
            chat_channels.extend(followed_chat_channels(channel));
        }
        chat_channels.push(format!("/chat/user-tracking-state/{id}"));
        // ChatNotificationManager's messageBusChannel.
        channels.push(format!("/chat/notification-alert/{id}"));
        // ChatSubscriptionsManager's global subscriptions.
        chat_channels.extend(CHAT_GLOBAL_CHANNELS.iter().map(|c| c.to_string()));
        channels.extend(chat_channels.iter().cloned());
    }
    // A message's page: pmTopicTrackingState's channels, for its browse
    // more line.
    let browse_more = match (topic_id, user_id) {
        (Some(topic_id), Some(user_id)) => {
            let mut conn = state.pool.acquire().await?;
            BrowseMore::load(&mut conn, &guardian, topic_id, user_id).await?
        }
        _ => None,
    };
    if let Some(browse_more) = &browse_more {
        channels.extend(browse_more.channels.iter().cloned());
    }
    let subscription = state.bus.subscribe(from, Filter { channels, tags });
    let live = Live {
        user_status,
        status_bubble: String::new(),
        state,
        guardian,
        settings,
        subscription,
        reconnect: false,
        browse_more,
        topic_channel: topic_id.map(crate::bus::topic_channel),
        polls_channel: topic_id.map(|id| format!("/polls/{id}")),
        ai_channel: topic_id.map(playground::reply_channel),
        tail: params.tail.as_deref() == Some("1"),
        posts: params.posts.as_deref().and_then(|r| {
            let (first, last) = r.split_once('-')?;
            Some((first.parse().ok()?, last.parse().ok()?))
        }),
        user_id,
        lists,
        since,
        nav: params.nav.filter(|_| user_id.is_some()),
        new_list: params
            .new_list
            .filter(|_| user_id.is_some())
            .and_then(|scope| {
                let mut ids = scope.split('.').map(|part| part.parse::<i32>().ok());
                let (category_id, no_subcategories, tag_id) =
                    (ids.next()?, ids.next()?, ids.next()?);
                Some((category_id, no_subcategories == Some(1), tag_id))
            }),
        mobile: crate::mobile::mobile_view(),
        bypassed: crate::plugins::chat::list_bypass::current(),
        sidebar: params
            .sidebar
            .filter(|_| user_id.is_some())
            .map(|key| crate::sidebar::Active::parse(&key)),
        chat,
        chat_sections: params.admin_panel.is_none(),
        chat_channels,
        sent_chat: None,
        badge: crate::header_badge::Badge::default(),
        sent_badge: None,
        sent_lists: None,
        started: false,
        pending: VecDeque::new(),
        deadline: tokio::time::Instant::now() + MAX_LIFETIME,
    };
    let stream = stream::unfold(live, |mut live| async move {
        loop {
            if let Some(event) = live.pending.pop_front() {
                return Some((Ok::<_, Infallible>(event), live));
            }
            if live.reconnect {
                return None;
            }
            let result = if live.started {
                next_batch(&mut live).await?
            } else {
                live.started = true;
                initial(&mut live).await
            };
            if let Err(e) = result {
                tracing::warn!("live: {e}");
                return None;
            }
        }
    });
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(25)))
        .into_response();
    // nginx buffers proxied responses unless told not to.
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(response)
}

struct Live {
    /// enable_user_status: /user-status is heard.
    user_status: bool,
    /// The member's UserStatusBubble as last drawn.
    status_bubble: String,
    state: AppState,
    guardian: Guardian,
    settings: SiteSettings,
    subscription: Subscription,
    /// A chat channel was joined (/chat/new-channel) or left (a kick):
    /// the stream ends once its events are out, and the browser's
    /// reconnect subscribes to what the member follows now.
    reconnect: bool,
    /// A message's page: its browse more line kept counted.
    browse_more: Option<BrowseMore>,
    topic_channel: Option<String>,
    /// `/polls/<topic_id>`: a post's polls changed (PollsUpdater, votes,
    /// toggle_status), for static/js/poll.js to draw them again.
    polls_channel: Option<String>,
    /// The topic's AI bot's reply as it is written, for
    /// static/js/discourse-ai-bot.js.
    ai_channel: Option<String>,
    /// New posts are appended (the topic's last page).
    tail: bool,
    /// The page's posts, by post number.
    posts: Option<(i32, i32)>,
    user_id: Option<i32>,
    lists: bool,
    since: Option<NaiveDateTime>,
    /// The nav pill and sidebar a member's counts are kept on.
    nav: Option<String>,
    /// The new list's toggle: the category, no_subcategories and tag its
    /// counts are taken in.
    new_list: Option<(Option<i32>, bool, Option<i32>)>,
    /// The page was rendered in the mobile view, whose nav is one trigger
    /// with its items in a sheet (crate::mobile, decided at connect time).
    mobile: bool,
    sidebar: Option<crate::sidebar::Active>,
    /// The page chat's chrome is kept current on, and the bus channels that
    /// change it.
    chat: Option<crate::sidebar::Active>,
    /// Whether the page draws chat's sidebar sections (not on admin pages).
    chat_sections: bool,
    /// The chat lists' bypassed filters as the stream's request had them:
    /// the stream is polled after the request's task-local scope ends.
    bypassed: crate::plugins::chat::list_bypass::Bypassed,
    chat_channels: Vec<String>,
    /// Chat's chrome last sent.
    sent_chat: Option<String>,
    /// What the avatar's badge reads, kept as the member's messages
    /// change it, and the button's contents last sent.
    badge: crate::header_badge::Badge,
    sent_badge: Option<String>,
    /// The list HTML last computed, sent or (when empty) not.
    sent_lists: Option<String>,
    started: bool,
    /// Events rendered and not yet sent, in bus order.
    pending: VecDeque<Event>,
    deadline: tokio::time::Instant,
}

/// What the page needs as soon as it connects: the member's avatar badge,
/// and the lists as they are now.
async fn initial(live: &mut Live) -> Result<(), AppError> {
    if live.user_id.is_some() {
        let mut conn = live.state.pool.acquire().await?;
        live.badge =
            crate::header_badge::Badge::load(&mut conn, &live.settings, &live.guardian).await?;
        if let (true, Some(id)) = (live.user_status, live.user_id)
            && let Some(status) =
                crate::users::status::visible_to_self(&mut conn, &live.settings, id).await?
        {
            live.status_bubble = crate::users::views::status::bubble(
                live.settings.emojis(),
                live.state.config.globals.relative_url_root(),
                &status,
            );
        }
        drop(conn);
        push_badge(live, None)?;
    }
    if live.lists {
        recount_lists(live, None).await?;
    }
    Ok(())
}

/// Waits for the next message and takes whatever else is already due with
/// it; `None` when the stream's lifetime is up.
async fn next_batch(live: &mut Live) -> Option<Result<(), AppError>> {
    // The notifications service's _checkDoNotDisturb timer: the moon goes
    // as do not disturb ends, the badge it hid drawn in its place.
    let first = match do_not_disturb_end(live) {
        Some(end) if end < live.deadline => {
            match tokio::time::timeout_at(end, live.subscription.next()).await {
                Ok(first) => first,
                Err(_) => return Some(push_badge(live, None)),
            }
        }
        _ => tokio::time::timeout_at(live.deadline, live.subscription.next())
            .await
            .ok()?,
    };
    let mut batch = vec![first];
    while let Ok(item) = tokio::time::timeout(Duration::ZERO, live.subscription.next()).await {
        batch.push(item);
    }
    Some(handle_batch(live, batch).await)
}

/// When the member's do not disturb ends, while the badge last sent
/// still shows it.
fn do_not_disturb_end(live: &Live) -> Option<tokio::time::Instant> {
    let until = live.badge.do_not_disturb_until?;
    if !live.badge.in_do_not_disturb() {
        return None;
    }
    let left = (until - crate::clock::now_naive()).to_std().ok()?;
    // Past the end, as in_do_not_disturb counts the end itself in.
    tokio::time::Instant::now().checked_add(left + Duration::from_millis(1))
}

async fn handle_batch(
    live: &mut Live,
    batch: Vec<Result<Item, pg_bus::Error>>,
) -> Result<(), AppError> {
    let notification = live.user_id.map(crate::bus::notification_channel);
    let alert = live.user_id.map(|id| format!("/notification-alert/{id}"));
    let chat_alert = live
        .user_id
        .map(|id| format!("/chat/notification-alert/{id}"));
    let reviewable_counts = live.user_id.map(|id| format!("/reviewable_counts/{id}"));
    let do_not_disturb = live.user_id.map(|id| format!("/do-not-disturb/{id}"));
    let mut tracking: Option<Position> = None;
    let mut chat = false;
    let mut pm_tracking = false;
    let mut last: Option<Position> = None;
    // Only what each AI reply reads last is cooked.
    let mut ai_last: HashMap<i64, Position> = HashMap::new();
    for item in &batch {
        if let Ok(Item::Message(message)) = item
            && live.ai_channel.as_ref() == Some(&message.channel)
            && message.data["noop"] != true
            && let Some(post_id) = message.data["post_id"].as_i64()
        {
            ai_last.insert(post_id, message.position);
        }
    }
    for item in batch {
        let message = match item? {
            Item::Message(message) => message,
            // Trimmed before this viewer read it: the page is stale, and a
            // reload is the honest fix. Not sent yet.
            Item::Gap => continue,
        };
        last = Some(message.position);
        let id = message.position.to_string();
        if live.topic_channel.as_ref() == Some(&message.channel) {
            if let Some(html) = post_fragment(live, &message).await? {
                live.pending
                    .push_back(Event::default().event("post").id(id).data(html));
            }
        } else if live.polls_channel.as_ref() == Some(&message.channel) {
            let data = serde_json::json!({ "post_id": message.data["post_id"] });
            live.pending
                .push_back(Event::default().event("poll").id(id).data(data.to_string()));
        } else if live.ai_channel.as_ref() == Some(&message.channel) {
            let post_id = message.data["post_id"].as_i64();
            if post_id.and_then(|id| ai_last.get(&id)) == Some(&message.position) {
                let data = ai_reply(live, &message.data).await?;
                live.pending.push_back(
                    Event::default()
                        .event("ai-bot")
                        .id(id)
                        .data(data.to_string()),
                );
            }
        } else if message.channel == TITLES_CHANNEL {
            // static/js/ai-conversations.js's _applyTitleUpdate.
            live.pending.push_back(
                Event::default()
                    .event("ai-title")
                    .id(id)
                    .data(message.data.to_string()),
            );
        } else if message.channel == crate::topics::banner::CHANNEL {
            // BannerInit#onMessage: the banner made, or null.
            live.pending.push_back(
                Event::default()
                    .event("banner")
                    .id(id)
                    .data(message.data.to_string()),
            );
        } else if notification.as_ref() == Some(&message.channel) {
            // onNotification's counts.
            let count = |key: &str| message.data[key].as_i64().unwrap_or(0);
            live.badge.all_unread = count("all_unread_notifications_count");
            live.badge.new_pms = count("new_personal_messages_notifications_count");
            push_badge(live, Some(id))?;
            // Chat's mention count is its unread chat_mention notifications,
            // which NotifyMentioned makes after /new-mentions was heard (the
            // Ember client counts that event itself): counted again once
            // the member's notifications change.
            chat = chat || live.chat.is_some();
        } else if reviewable_counts.as_ref() == Some(&message.channel) {
            // onReviewableCounts: the unseen count for the badge, the
            // pending count for the sidebar's review link.
            live.badge.unseen_reviewables = message.data["unseen_reviewable_count"]
                .as_i64()
                .unwrap_or(0);
            push_badge(live, Some(id))?;
            if live.sidebar.is_some() {
                tracking = Some(message.position);
            }
        } else if do_not_disturb.as_ref() == Some(&message.channel) {
            // onDoNotDisturb: updateDoNotDisturbStatus(ends_at), an HTTP date.
            live.badge.do_not_disturb_until = message.data["ends_at"]
                .as_str()
                .and_then(|s| NaiveDateTime::parse_from_str(s, "%a, %d %b %Y %H:%M:%S GMT").ok());
            push_badge(live, Some(id))?;
        } else if live.user_status && message.channel == "/user-status" {
            user_status_changed(live, &message, id).await?;
            // ChatSidebarIndicators' userStatus, on a DM's link.
            chat = chat || live.chat.is_some();
        } else if alert.as_ref() == Some(&message.channel) {
            // canUserReceiveNotifications: none while in do not disturb.
            if live.badge.in_do_not_disturb() {
                continue;
            }
            let base = live.state.config.globals.relative_url_root();
            live.pending.push_back(
                Event::default()
                    .event("header")
                    .id(id.clone())
                    .data(notification_alert(base, &message.data)),
            );
            // onAlert: the payload as published, for
            // static/js/desktop-notifications.js's onNotification.
            live.pending.push_back(
                Event::default()
                    .event("notification-alert")
                    .id(id)
                    .data(message.data.to_string()),
            );
        } else if chat_alert.as_ref() == Some(&message.channel) {
            // ChatNotificationManager#onMessage, for static/js/chat-drawer.js:
            // neither chat-audio's handler nor canUserReceiveNotifications
            // does anything in do not disturb.
            if live.badge.in_do_not_disturb() {
                continue;
            }
            live.pending.push_back(
                Event::default()
                    .event("chat-notification-alert")
                    .id(id)
                    .data(message.data.to_string()),
            );
        } else if live
            .browse_more
            .as_ref()
            .is_some_and(|b| b.channels.contains(&message.channel))
        {
            // pmTopicTrackingState#_processMessage: a new message that is
            // not the member's own, a reply and a read change its states;
            // a group's archiving does not.
            pm_tracking = pm_tracking
                || match message.data["message_type"].as_str() {
                    Some("new_topic") => {
                        message.data["payload"]["created_by_user_id"].as_i64()
                            != live.user_id.map(i64::from)
                    }
                    Some("read" | "unread") => true,
                    _ => false,
                };
        } else if live.chat_channels.contains(&message.channel) {
            chat = true;
            if follows_changed(live, &message) {
                live.reconnect = true;
            }
        } else {
            tracking = Some(message.position);
        }
    }
    if tracking.is_some() && live.lists {
        // Carries the batch's last position, so the ids stay in bus order.
        recount_lists(live, last).await?;
    }
    if pm_tracking {
        push_browse_more(live, last).await?;
    }
    if chat {
        let bypassed = live.bypassed;
        crate::plugins::chat::list_bypass::scope(bypassed, chat_chrome(live, last)).await?;
    }
    Ok(())
}

/// onAIBotStreamedReply: what the bot wrote so far, cooked here where Ember
/// cooks it in the browser, or the finished reply.
async fn ai_reply(live: &Live, data: &Value) -> Result<Value, AppError> {
    let done = data["done"] == true;
    let cooked = match (data["cooked"].as_str(), data["raw"].as_str()) {
        (Some(cooked), _) => cooked.to_string(),
        (None, Some(raw)) => playground::cook(&live.state, raw).await?,
        (None, None) => String::new(),
    };
    Ok(serde_json::json!({ "post_id": data["post_id"], "cooked": cooked, "done": done }))
}

/// A message's page, for the member reading it: what its browse more line
/// (BrowseMore#privateMessageBrowseMoreMessage) is counted from.
struct BrowseMore {
    topic_id: i32,
    /// The message's suggested_group_name: the group whose inbox the line
    /// reads, else the member's own.
    group: Option<String>,
    /// pmTopicTrackingState#startTracking's channels: the member's own
    /// and each of their groups' with messages.
    channels: Vec<String>,
    /// The line last sent.
    sent: Option<String>,
}

impl BrowseMore {
    /// `None` for a topic that is not a message.
    async fn load(
        conn: &mut sqlx::PgConnection,
        guardian: &Guardian,
        topic_id: i32,
        user_id: i32,
    ) -> Result<Option<Self>, AppError> {
        let private_message: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND archetype = 'private_message')",
        )
        .bind(topic_id)
        .fetch_one(&mut *conn)
        .await?;
        if !private_message {
            return Ok(None);
        }
        let group =
            crate::pm_tracking_state::suggested_group_name(&mut *conn, topic_id, user_id).await?;
        let mut channels = vec![crate::pm_tracking_state::user_channel(user_id)];
        // currentUser.groupsWithMessages
        for (id, _, has_messages) in
            crate::pm_tracking_state::viewer_groups(&mut *conn, guardian).await?
        {
            if has_messages {
                channels.push(crate::pm_tracking_state::group_channel(id));
            }
        }
        Ok(Some(Self {
            topic_id,
            group,
            channels,
            sent: None,
        }))
    }
}

/// The message's browse more line counted again and, when it changed
/// since it was last sent, queued to replace the one the page drew. The
/// message counts as read through the posts the page was drawn with, as
/// the page counted it (pm_tracking_state::browse_more_counts).
async fn push_browse_more(live: &mut Live, id: Option<Position>) -> Result<(), AppError> {
    let (Some(browse_more), Some(user)) = (live.browse_more.as_ref(), live.guardian.user()) else {
        return Ok(());
    };
    let seen = live.posts.map(|(_, last)| last).unwrap_or(0);
    let counts = {
        let mut conn = live.state.pool.acquire().await?;
        crate::pm_tracking_state::browse_more_counts(
            &mut conn,
            &live.settings,
            &live.guardian,
            browse_more.group.as_deref(),
            (browse_more.topic_id, seen),
        )
        .await?
    };
    let line = crate::post_view::pm_browse_more_message(
        &live.state.i18n,
        live.state.config.globals.relative_url_root(),
        &user.username,
        browse_more.group.as_deref(),
        counts,
    )
    .map_err(crate::html::HtmlError::from)?;
    if browse_more.sent.as_ref() == Some(&line) {
        return Ok(());
    }
    let html = format!(
        r#"<h3 class="more-topics__browse-more" hx-swap-oob="outerHTML:.more-topics__browse-more">{line}</h3>"#
    );
    if let Some(browse_more) = live.browse_more.as_mut() {
        browse_more.sent = Some(line);
    }
    let mut event = Event::default().event("more-topics").data(html);
    if let Some(position) = id {
        event = event.id(position.to_string());
    }
    live.pending.push_back(event);
    Ok(())
}

/// Whether a channel the member now follows (onNewChannel) or was kicked
/// from (onKickFromChannel) changes what the stream must hear.
fn follows_changed(live: &Live, message: &pg_bus::Message) -> bool {
    if message.channel == "/chat/new-channel" {
        return message.data["channel"]["id"]
            .as_i64()
            .is_some_and(|id| !live.chat_channels.contains(&followed_chat_channels(id)[0]));
    }
    message.channel.ends_with("/kick")
}

/// The lists counted again; queued only when they changed.
async fn recount_lists(live: &mut Live, id: Option<Position>) -> Result<(), AppError> {
    let html = list_state(live).await?;
    if live.sent_lists.as_ref() == Some(&html) {
        return Ok(());
    }
    live.sent_lists = Some(html.clone());
    if html.is_empty() {
        return Ok(());
    }
    let mut event = Event::default().event("list").data(html);
    if let Some(position) = id {
        event = event.id(position.to_string());
    }
    live.pending.push_back(event);
    Ok(())
}

/// The avatar's badge as it is now, when it changed: the toggle button's
/// contents swapped, the avatar with it (Ember draws no element for the
/// badge when none applies, so there is nothing of its own to swap).
fn push_badge(live: &mut Live, id: Option<String>) -> Result<(), AppError> {
    let Some(user) = live.guardian.user() else {
        return Ok(());
    };
    let urls = Urls {
        config: &live.state.config,
        settings: &live.settings,
    };
    let avatar_url = crate::avatar::avatar_template(
        &urls,
        user.id,
        &user.username,
        user.uploaded_avatar_id,
        None,
    )?
    .replace("{size}", "48");
    let contents = crate::header_badge::toggle_contents(
        &avatar_url,
        &live.badge.count_attrs(),
        &live.status_bubble,
        &live.badge.html(&live.state.i18n),
    );
    if live.sent_badge.as_ref() == Some(&contents) {
        return Ok(());
    }
    live.sent_badge = Some(contents.clone());
    let html =
        format!(r#"<button id="toggle-current-user" hx-swap-oob="innerHTML">{contents}</button>"#);
    let mut event = Event::default().event("header").data(html);
    if let Some(id) = id {
        event = event.id(id);
    }
    live.pending.push_back(event);
    Ok(())
}

/// `/user-status`'s `{user_id => status or null}`: the member's own
/// redraws the avatar's bubble (onUserStatusChanged); the topic page's
/// posts by those users or mentioning them are drawn again
/// (UserStatusManager's tracked users: the posters, whose names show the
/// status, and the mentioned users the mentions decorator tracks).
async fn user_status_changed(
    live: &mut Live,
    message: &Message,
    id: String,
) -> Result<(), AppError> {
    let Some(changed) = message.data.as_object() else {
        return Ok(());
    };
    let users: Vec<i32> = changed.keys().filter_map(|k| k.parse().ok()).collect();
    if let Some(me) = live.user_id
        && let Some(status) = changed.get(&me.to_string())
    {
        live.status_bubble = if status.is_object() {
            crate::users::views::status::bubble(
                live.settings.emojis(),
                live.state.config.globals.relative_url_root(),
                status,
            )
        } else {
            String::new()
        };
        push_badge(live, Some(id.clone()))?;
    }
    // UserStatusManager's tracked users in chat (the messages' authors
    // and mentions, a DM's title, the members' and the message creator's
    // rows): the page's script redraws those it shows.
    let names: Vec<(i32, String)> = {
        let mut conn = live.state.pool.acquire().await?;
        sqlx::query_as("SELECT id, username FROM users WHERE id = ANY($1) ORDER BY id")
            .bind(&users)
            .fetch_all(&mut *conn)
            .await?
    };
    let statuses: Vec<Value> = names
        .iter()
        .map(|(user_id, username)| {
            serde_json::json!({
                "id": user_id,
                "username": username,
                "status": changed.get(&user_id.to_string()).filter(|s| s.is_object()),
            })
        })
        .collect();
    if !statuses.is_empty() {
        live.pending.push_back(
            Event::default()
                .event("user-status")
                .id(id.clone())
                .data(Value::Array(statuses).to_string()),
        );
    }
    let (Some(topic_id), Some((first, last))) = (
        live.topic_channel
            .as_deref()
            .and_then(|c| c.rsplit('/').next())
            .and_then(|t| t.parse::<i32>().ok()),
        live.posts,
    ) else {
        return Ok(());
    };
    let last = if live.tail { i32::MAX } else { last };
    // The posts by those users, and those mentioning them (the mentions
    // decorator tracks each mentioned user's status).
    type Candidate = (i32, Option<i32>, String);
    let (posts, usernames): (Vec<Candidate>, Vec<String>) = {
        let mut conn = live.state.pool.acquire().await?;
        let posts = sqlx::query_as(
            "SELECT id, user_id, cooked FROM posts WHERE topic_id = $1 \
             AND post_number BETWEEN $2 AND $3 AND deleted_at IS NULL \
             AND (user_id = ANY($4) OR cooked LIKE '%class=\"mention\"%') ORDER BY post_number",
        )
        .bind(topic_id)
        .bind(first)
        .bind(last)
        .bind(&users)
        .fetch_all(&mut *conn)
        .await?;
        let usernames = sqlx::query_scalar("SELECT username_lower FROM users WHERE id = ANY($1)")
            .bind(&users)
            .fetch_all(&mut *conn)
            .await?;
        (posts, usernames)
    };
    let mut ids = Vec::new();
    for (post_id, user_id, cooked) in posts {
        let by = user_id.is_some_and(|u| users.contains(&u));
        if by
            || crate::pretty_text::extract_mentions(&cooked)?
                .iter()
                .any(|m| usernames.contains(m))
        {
            ids.push(post_id);
        }
    }
    let mut html = String::new();
    for post_id in ids {
        if let Some(post) =
            render_post(&live.state, &live.settings, &live.guardian, post_id, false).await?
        {
            html.push_str(&post);
        }
    }
    if !html.is_empty() {
        live.pending
            .push_back(Event::default().event("post").id(id).data(html));
    }
    Ok(())
}

/// The alert PostAlerter publishes, shown in the header: who, what and
/// where, linking to the post. Everything in it is escaped: titles,
/// usernames and excerpts are user content.
fn notification_alert(base_path: &str, data: &Value) -> String {
    use html_escape::{encode_double_quoted_attribute as attr, encode_text as text};
    let s = |key: &str| data[key].as_str().unwrap_or_default();
    let verb = crate::html::notification_verb(data["notification_type"].as_i64().unwrap_or(0));
    format!(
        r#"<div id="notification-alert" class="notification-alert" role="status" aria-live="polite" hx-swap-oob="true"><a href="{}{}"><strong>{}</strong> {verb} <em>{}</em>: {}</a></div>"#,
        attr(base_path),
        attr(s("post_url")),
        text(s("username")),
        text(s("topic_title")),
        text(s("excerpt")),
    )
}

/// The HTML for one change on the topic's channel: the post as this
/// viewer sees it now, or its removal; `None` for messages that are not
/// about a post (the topic's stats, the viewer's notification level).
async fn post_fragment(live: &Live, message: &Message) -> Result<Option<String>, AppError> {
    let data = &message.data;
    let Some(kind) = data["type"].as_str() else {
        return Ok(None);
    };
    if kind == "stats" {
        return Ok(None);
    }
    // discourse-solved's accepted answers changed: the first post's
    // accordion and every post's Solved button with them, as Ember redraws
    // the topic's posts (setAcceptedSolutions).
    // Its shared issues counted again: the first post's "Me too".
    if kind == "accepted_solution" || kind == "unaccepted_solution" || kind == "shared_issue" {
        let Some((first, last)) = live.posts else {
            return Ok(None);
        };
        let (first, last) = if kind == "shared_issue" {
            if first > 1 {
                return Ok(None);
            }
            (1, 1)
        } else {
            (first, last)
        };
        let topic_id = live
            .topic_channel
            .as_deref()
            .and_then(|c| c.rsplit('/').next())
            .and_then(|id| id.parse::<i32>().ok())
            .unwrap_or(0);
        let ids: Vec<i32> = {
            let mut conn = live.state.pool.acquire().await?;
            sqlx::query_scalar(
                "SELECT id FROM posts WHERE topic_id = $1 AND post_number BETWEEN $2 AND $3 \
                 AND deleted_at IS NULL ORDER BY post_number",
            )
            .bind(topic_id)
            .bind(first)
            .bind(last)
            .fetch_all(&mut *conn)
            .await?
        };
        let mut html = String::new();
        // The title's solved status (SolvedStatus), as the accepted answers
        // now have it.
        if kind != "shared_issue" {
            // htmx logs a console error for an out-of-band delete that
            // matches nothing (a first accept), so a status is added before
            // the delete takes every one out; the title always draws its
            // .topic-statuses.
            html.push_str(
                r#"<span hx-swap-oob="beforeend:#topic-title h1 .topic-statuses"><span class="topic-status --solved"></span></span><div hx-swap-oob="delete:#topic-title .topic-status.--solved"></div>"#,
            );
            // The message only says they changed: read as this viewer may
            // see them.
            let answers = {
                let mut conn = live.state.pool.acquire().await?;
                super::solved::serialize(
                    &live.state,
                    &mut conn,
                    &live.settings,
                    &live.guardian,
                    topic_id,
                )
                .await?
            };
            if answers.as_array().is_some_and(|a| !a.is_empty()) {
                html.push_str(&format!(
                    r#"<span hx-swap-oob="beforeend:#topic-title h1 .topic-statuses"><span class="topic-status --solved" title="{}">{}</span></span>"#,
                    crate::topic_list_view::escape(
                        live.state.i18n.t("js.topic_statuses.solved.help").unwrap_or_default()
                    ),
                    crate::topic_list_view::icon("far-square-check", None)
                ));
            }
        }
        for id in ids {
            if let Some(post) =
                render_post(&live.state, &live.settings, &live.guardian, id, false).await?
            {
                html.push_str(&post);
            }
        }
        return Ok(Some(html).filter(|h| !h.is_empty()));
    }
    let (Some(post_id), Some(post_number)) = (data["id"].as_i64(), data["post_number"].as_i64())
    else {
        return Ok(None);
    };
    // The topic controller's "created" by someone else: a member's page
    // hears of it wherever it is in the topic, for
    // incrementBackgroundContextCount (static/js/document-title.js).
    let by_other = kind == "created" && created_by_other(live, data).await?;
    // A new post belongs at the end of the topic, not on an earlier page.
    if kind == "created" && !live.tail {
        return Ok(by_other.then(|| CREATED_BY_OTHER.to_string()));
    }
    // A change to a post the page doesn't draw (PostStream#findLoadedPost
    // finds none): nothing to redraw. A page at the topic's end draws
    // every post after its first, the new ones too.
    if kind != "created"
        && let Some((first, last)) = live.posts
        && (post_number < i64::from(first) || (!live.tail && post_number > i64::from(last)))
    {
        return Ok(None);
    }
    let html = render_post(
        &live.state,
        &live.settings,
        &live.guardian,
        post_id as i32,
        kind == "created",
    )
    .await?;
    // Deleted, or no longer visible to them: it goes from the page, its
    // wrapper with it.
    let mut html = html.unwrap_or_else(|| {
        format!(r#"<div hx-swap-oob="delete:#posts > [data-post-number='{post_number}']"></div>"#)
    });
    // reload_topic: Ember reloads the topic, redrawing its title,
    // category and tags.
    if kind == "revised" && data["reload_topic"] == Value::Bool(true) {
        html.push_str(&render_title(live).await?);
    }
    // preserve_cooked_token: the client whose change this is keeps the
    // post as it drew it (consumeOptimisticPostUpdate); static/js/
    // checklist.js reads the token and drops the swap.
    if let Some(token) = data["preserve_cooked_token"].as_str() {
        html.insert_str(
            0,
            &format!(
                "<template data-preserve-cooked-token=\"{}\"></template>",
                crate::topic_list_view::escape(token)
            ),
        );
    }
    if by_other {
        html.push_str(CREATED_BY_OTHER);
    }
    Ok(Some(html))
}

/// Ends a `post` event for a post someone else created.
const CREATED_BY_OTHER: &str = "<template data-created-by-other></template>";

/// Whether a "created" message counts for the member's tab title: not
/// their own post (`currentUser.id !== data.user_id`), nor an ignored
/// user's, which the topic controller drops first.
async fn created_by_other(live: &Live, data: &Value) -> Result<bool, AppError> {
    let Some(user) = live.guardian.user() else {
        return Ok(false);
    };
    if data["user_id"].as_i64() == Some(i64::from(user.id)) {
        return Ok(false);
    }
    let mut conn = live.state.pool.acquire().await?;
    let ignored = crate::html::ignored_usernames(&mut conn, &user.username).await?;
    Ok(!data["username"]
        .as_str()
        .is_some_and(|name| ignored.iter().any(|i| i == name)))
}

/// The topic's title block as this viewer sees it now, replacing
/// `#topic-title`; empty when the topic is gone for them.
async fn render_title(live: &Live) -> Result<String, AppError> {
    let Some(topic_id) = live
        .topic_channel
        .as_deref()
        .and_then(|c| c.rsplit('/').next())
        .and_then(|id| id.parse::<i32>().ok())
    else {
        return Ok(String::new());
    };
    let state = &live.state;
    let settings = &live.settings;
    let guardian = &live.guardian;
    let mut conn = state.pool.acquire().await?;
    let urls = Urls {
        config: &state.config,
        settings,
    };
    let mut view = crate::topic_view::TopicView {
        conn: &mut conn,
        settings,
        i18n: &state.i18n,
        guardian,
        urls: &urls,
        options: crate::topic_view::Options {
            page: 1,
            post_number: None,
            ..Default::default()
        },
        post_types: Vec::new(),
        logo_small_url: None,
    };
    let rendered = match view.render(topic_id).await {
        Ok(rendered) => rendered,
        Err(
            crate::topic_view::TopicViewError::NotFound
            | crate::topic_view::TopicViewError::InvalidAccess
            | crate::topic_view::TopicViewError::NotLoggedIn,
        ) => return Ok(String::new()),
        Err(e) => return Err(e.into()),
    };
    drop(view);
    let json = &rendered.json;
    let base = state.config.globals.relative_url_root();
    let topic_url = format!(
        "{base}/t/{}/{topic_id}",
        json["slug"].as_str().unwrap_or_default()
    );
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: base,
        now: chrono::Utc::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: guardian.user().map(|u| u.trust_level),
        settings: crate::topic_list_view::ListSettings::load(settings)?,
    };
    let voter = guardian.user().map(|u| (u.id, u.trust_level));
    let can_send_pms = guardian.can_send_private_messages(settings)?;
    let member = guardian.user().map(|u| (u.username.as_str(), can_send_pms));
    let title = crate::html::topic_title_html(
        &mut conn,
        &state.i18n,
        settings,
        &list,
        json,
        &topic_url,
        member,
        voter,
    )
    .await?;
    Ok(format!(
        r#"<div class="container" id="topic-title" hx-swap-oob="true">{title}</div>"#
    ))
}

/// One post as this viewer sees it now, as an out-of-band swap: appended
/// to the posts (`append`) or replacing the post in place. `None` when it
/// is deleted or not visible to them.
async fn render_post(
    state: &AppState,
    settings: &SiteSettings,
    guardian: &Guardian,
    post_id: i32,
    append: bool,
) -> Result<Option<String>, AppError> {
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let mut conn = state.pool.acquire().await?;
    let access = find_post_with_deleted(&mut conn, &ctx, guardian, post_id).await?;
    // can_see_post?: a deleted post stays, deleted, for staff.
    let visible = access.as_ref().is_some_and(|a| {
        guardian
            .can_see_post(settings, &a.post, a.can_see_topic)
            .unwrap_or(false)
    });
    if !visible {
        return Ok(None);
    }
    let urls = Urls {
        config: &state.config,
        settings,
    };
    let mut view = crate::topic_view::TopicView {
        conn: &mut conn,
        settings,
        i18n: &state.i18n,
        guardian,
        urls: &urls,
        options: crate::topic_view::Options {
            page: 0,
            post_number: None,
            ..Default::default()
        },
        post_types: Vec::new(),
        logo_small_url: None,
    };
    let mut post = view
        .serialize_single_post(post_id, false, false, true)
        .await?;
    // discourse-post-voting's comments and votes, as the topic view loads
    // them for the page the post is redrawn on.
    if let Value::Object(keys) = &mut post
        && keys.contains_key("post_voting_has_votes")
    {
        let loaded = crate::plugins::post_voting::Posts::load(
            &mut *view.conn,
            settings,
            guardian,
            state.config.globals.relative_url_root(),
            &[post_id],
        )
        .await?;
        let count = keys["post_voting_vote_count"].as_i64().map(|n| n as i32);
        loaded.post_keys(post_id, count, keys);
    }
    let base = state.config.globals.relative_url_root();
    let topic_id = post["topic_id"].as_i64().unwrap_or(0) as i32;
    // discourse-solved's accepted answers, which the first post shows.
    let accepted_answers = if post["post_number"] == 1 && crate::plugins::solved::enabled(settings)?
    {
        view.solved_accepted_answers(topic_id)
            .await?
            .as_array()
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let Some(topic_ctx) =
        crate::topic_guardian::TopicCtx::load(&mut conn, settings, guardian, topic_id).await?
    else {
        return Ok(None);
    };
    // details.can_create_post, as the topic view computes it.
    let can_create_post = guardian.is_authenticated() && {
        let anywhere = guardian
            .can_create_post_anywhere(&mut conn, settings)
            .await?;
        guardian.can_create_post_on_topic(settings, &topic_ctx, anywhere)?
    };
    // discourse-solved's shared issue state, which the first post shows.
    let shared_issue = if post["post_number"] == 1 && crate::plugins::solved::enabled(settings)? {
        let facts = crate::plugins::solved::TopicFacts {
            id: topic_id,
            user_id: topic_ctx.user_id,
            category_id: topic_ctx.category_id,
            archetype: topic_ctx.archetype.clone(),
            closed: topic_ctx.closed,
            archived: topic_ctx.archived,
            deleted: topic_ctx.deleted_at.is_some(),
        };
        let solved =
            crate::plugins::solved::TopicView::load(&mut conn, settings, guardian, facts).await?;
        let mut keys = serde_json::Map::new();
        solved
            .shared_issue_keys(&mut conn, settings, guardian, &mut keys)
            .await?;
        crate::plugins::solved::view::SharedIssue::from_view(&Value::Object(keys))
    } else {
        Default::default()
    };
    let plugin_menu = crate::plugin_api::post_menu_buttons(
        &mut crate::plugin_api::Ctx {
            conn: &mut conn,
            settings,
            i18n: &state.i18n,
            base_path: state.config.globals.relative_url_root(),
        },
        guardian,
        i64::from(topic_id),
        std::slice::from_ref(&post),
    )
    .await?;
    let topic = crate::post_view::TopicInfo {
        id: i64::from(topic_id),
        slug: post["topic_slug"].as_str().unwrap_or_default().to_string(),
        title: topic_title(&mut conn, topic_id).await?,
        created_by_id: topic_ctx.user_id.map(i64::from),
        created_by_username: match topic_ctx.user_id {
            Some(id) => {
                sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await?
            }
            None => None,
        },
        accepted_answers,
        shared_issue,
        archived: topic_ctx.archived,
        closed: topic_ctx.closed,
        can_create_post,
        deleted: topic_ctx.deleted_at.is_some(),
        deleted_at: serde_json::json!(topic_ctx.deleted_at.map(crate::topic_list::time_json)),
        // The topic's deleter, as its first post (deleted with it) has it.
        deleted_by: if topic_ctx.deleted_at.is_some() {
            post["deleted_by"].clone()
        } else {
            Value::Null
        },
        can_delete: guardian.can_delete_topic(settings, &topic_ctx)?,
        can_recover: {
            let secure = guardian.secure_category_ids(&mut conn, settings).await?;
            guardian
                .can_recover_topic(&mut conn, settings, &topic_ctx, &secure)
                .await?
        },
        defer_to: String::new(),
        pm_path: None,
        op_map: String::new(),
        last_read_post_number: None,
        highest_post_number: None,
        poll_viewer: crate::plugins::poll::view::PollViewer::for_posts(
            &mut conn,
            guardian.user_id(),
            std::slice::from_ref(&post),
        )
        .await?,
        // What the post admin menu reads, as the topic view's details
        // have it.
        menus: {
            let can_see = access.as_ref().is_some_and(|a| a.can_see_topic);
            let details = serde_json::json!({
                "can_edit_staff_notes": guardian
                    .can_perform_action_available_to_group_moderators(settings, can_see)?,
                "can_permanently_delete": settings.get("can_permanently_delete")?.truthy()
                    && guardian.is_admin()
                    && topic_ctx.trashed(),
                "can_publish_page": guardian.can_publish_page(settings, &topic_ctx, can_see)?,
            });
            crate::post_view::StaffMenus::load(
                guardian,
                settings,
                &serde_json::json!({ "details": details }),
            )?
        },
        plugin_menu,
        ai_agents: crate::plugins::ai::ai_bot::view::ViewerAgents::load(
            &mut conn,
            settings,
            guardian,
            topic_ctx.archetype == "private_message",
        )
        .await?,
        assign: crate::plugins::assign::view::topic_assign_for(
            &mut conn,
            settings,
            &urls,
            guardian,
            topic_id,
            topic_ctx.category_id,
        )
        .await?,
        post_voting: crate::plugins::post_voting::view::TopicState::for_redraw(&post),
        bookmark_viewer: crate::post_view::BookmarkViewer::load(&mut conn, guardian.user_id())
            .await?,
    };
    // The post shown above it, for its reply-to tab and time gap.
    let number = post["post_number"].as_i64().unwrap_or(0) as i32;
    let prev: Option<(i32, chrono::NaiveDateTime)> = sqlx::query_as(
        "SELECT post_number, created_at FROM posts WHERE topic_id = $1 AND post_number < $2 \
         AND deleted_at IS NULL ORDER BY post_number DESC LIMIT 1",
    )
    .bind(topic_id)
    .bind(number)
    .fetch_optional(&mut *conn)
    .await?;
    let prev = prev.map(|(post_number, created_at)| crate::post_view::Prev {
        post_number: i64::from(post_number),
        created_at: created_at.and_utc(),
    });
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: base,
        now: chrono::Utc::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: guardian.user().map(|u| u.trust_level),
        settings: crate::topic_list_view::ListSettings::load(settings)?,
    };
    let ignored_users = match guardian.user() {
        Some(u) => crate::html::ignored_usernames(&mut conn, &u.username).await?,
        None => Vec::new(),
    };
    let mut post_settings = crate::post_view::PostSettings::load(settings)?;
    post_settings.cakeday = crate::plugins::cakeday::view::CakedayUi::for_viewer(
        &mut conn,
        settings,
        guardian.user_id(),
    )
    .await?;
    let cx = crate::post_view::PostContext {
        list: &list,
        settings: &post_settings,
        topic: &topic,
        viewer: guardian.user().map(|u| u.username.as_str()),
        staff: guardian.is_staff(),
        can_view_raw_email: guardian.is_authenticated()
            && guardian.in_setting_groups(settings, "view_raw_email_allowed_groups")?,
        can_send_pms: guardian.is_authenticated()
            && guardian.can_send_private_messages(settings)?,
        ignored_users: &ignored_users,
    };
    let html = if append {
        crate::post_view::post(&cx, &post, prev)
    } else if number == 1 && post["post_type"].as_i64() != Some(3) {
        // The first post's main row only: its topic map, which needs the
        // whole topic view, stays as the page rendered it.
        crate::post_view::main_row(&cx, &post, prev).replacen(
            "<div class=\"post__row row\">",
            "<div class=\"post__row row\" hx-swap-oob=\"outerHTML:#post_1 > .post__row:has(> .post__body)\">",
            1,
        )
    } else {
        // Replaces the post where it is shown: its wrapper carries the
        // out-of-band swap.
        crate::post_view::post_body(&cx, &post, prev).replacen(
            &format!("data-post-number=\"{number}\""),
            &format!(
                "data-post-number=\"{number}\" hx-swap-oob=\"outerHTML:#posts > [data-post-number='{number}']\""
            ),
            1,
        )
    };
    let html = PostFragment { html, append }.render()?;
    Ok(Some(html))
}

/// The latest list's banner, and a member's counts from their tracking
/// state: the nav pills' labels (`nav`) and the sidebar's counted links
/// (`sidebar`), each only where the page has them.
async fn list_state(live: &Live) -> Result<String, AppError> {
    use crate::topic_query::{Filter as ListFilter, Options};
    let mut conn = live.state.pool.acquire().await?;
    let mut out = String::new();
    if let Some(since) = live.since {
        // The front page's latest list: no category definitions.
        let list = viewer_list(
            live,
            &mut conn,
            ListFilter::Latest,
            Options {
                no_definitions: true,
                ..Default::default()
            },
        )
        .await?;
        let n = list.topics.iter().filter(|t| t.bumped_at > since).count();
        let banner = match n {
            0 => String::new(),
            // data-count: the incomingCount static/js/document-title.js reads.
            1 => r#"<a href="" data-count="1">1 new or updated topic. Show</a>"#.to_string(),
            n => format!(r#"<a href="" data-count="{n}">{n} new or updated topics. Show</a>"#),
        };
        out.push_str(&format!(
            r#"<div id="list-updates" class="list-updates" hx-swap-oob="true">{banner}</div>"#
        ));
    }
    if live.nav.is_none() && live.sidebar.is_none() && live.new_list.is_none() {
        return Ok(out);
    }
    let tracking =
        crate::topic_tracking_report::load(&mut conn, &live.settings, &live.guardian).await?;
    if tracking.is_none() {
        return Ok(out);
    }
    let base_path = live.state.config.globals.relative_url_root();
    if let Some(nav) = &live.nav {
        // The labels as the page's view counts them.
        let items = crate::mobile::scope(live.mobile, async {
            crate::html::nav_items(
                &live.state.i18n,
                &live.settings,
                base_path,
                nav,
                tracking.as_ref(),
            )
        })
        .await?;
        if live.mobile {
            // The mobile nav's trigger shows the active item's label, and
            // its sheet opens from the template beside it.
            use crate::topic_list_view::escape;
            let label = escape(crate::html::selected_nav_label(&items));
            out.push_str(&format!(
                r#"<span hx-swap-oob="innerHTML:#navigation-bar .list-control-toggle-link__text">{label}</span>"#
            ));
            let mut list = String::new();
            for item in &items {
                list.push_str(&format!(
                    r#"<li class="{}{}{} nav-item_{}" title="{}"><a{} class="{}" href="{}">{}</a></li>"#,
                    if item.active { "active " } else { "" },
                    if item.has_icon { "has-icon " } else { "" },
                    escape(&item.name),
                    escape(&item.name),
                    escape(&item.title),
                    if item.active { r#" aria-current="page""# } else { "" },
                    if item.active { "active" } else { "" },
                    escape(&item.href),
                    escape(&item.label)
                ));
            }
            out.push_str(&format!(
                r#"<template class="list-control-toggle-link-menu" hx-swap-oob="outerHTML:#navigation-bar template.list-control-toggle-link-menu"><ul class="dropdown-menu">{list}<li class="dropdown-menu__item"></li></ul></template>"#
            ));
        }
        // The pills' labels: only new and unread count.
        for item in items.into_iter().filter(|_| !live.mobile) {
            if item.name == "new" || item.name == "unread" {
                out.push_str(&format!(
                    r#"<a hx-swap-oob="innerHTML:#navigation-bar > li.nav-item_{} > a">{}</a>"#,
                    item.name,
                    crate::topic_list_view::escape(&item.label)
                ));
            }
        }
    }
    if let (Some((category_id, no_subcategories, tag_id)), Some(tracking)) =
        (live.new_list, tracking.as_ref())
    {
        // NewListHeaderControls' topicsButtonLabel and repliesButtonLabel.
        let labels = crate::html::new_list_labels(
            &live.state.i18n,
            tracking,
            category_id,
            no_subcategories,
            tag_id,
        );
        for (name, label) in ["topics", "replies"].into_iter().zip(labels) {
            out.push_str(&format!(
                r#"<button hx-swap-oob="innerHTML:.topic-replies-toggle-wrapper > .topics-replies-toggle.--{name}">{label}</button>"#
            ));
        }
    }
    if let Some(active) = &live.sidebar {
        let (site, member) = crate::html::sidebar_inputs(
            &mut conn,
            &live.state,
            &live.settings,
            &live.guardian,
            tracking,
        )
        .await?;
        let links = crate::sidebar::tracked_links(
            &site,
            &crate::sidebar::Context {
                i18n: &live.state.i18n,
                settings: &live.settings,
                base_path,
                active,
                member: member.as_ref(),
                plugin_sections: "",
                color_selector: "",
                ai_bot_link: false,
            },
        )?;
        out.push_str(&links.concat());
    }
    Ok(out)
}

/// The viewer's own list: `TopicQuery#list_<filter>` with these options.
async fn viewer_list(
    live: &Live,
    conn: &mut sqlx::PgConnection,
    filter: crate::topic_query::Filter,
    options: crate::topic_query::Options,
) -> Result<crate::topic_query::TopicList, AppError> {
    Ok(crate::topic_query::TopicQuery {
        conn,
        settings: &live.settings,
        guardian: &live.guardian,
        options,
        category: Default::default(),
        tags: Default::default(),
        filter: Default::default(),
        user: Default::default(),
    }
    .list(filter)
    .await?)
}

/// GET /live/post/:id: one post as the viewer sees it now, as an
/// out-of-band swap replacing it on the page. For changes that are the
/// viewer's alone, such as a bookmark, which nothing publishes: the page
/// fetches the post again once the change is made. 404 for a post they
/// cannot see.
pub async fn post(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Response, AppError> {
    let Ok(post_id) = id.parse::<i32>() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    drop(conn);
    match render_post(&state, &settings, &guardian, post_id, false).await? {
        Some(html) => Ok((
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache, no-store"),
            ],
            html,
        )
            .into_response()),
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

/// GET /live/timeline/:topic_id: the topic's fullscreen timeline, for the
/// composer's ChangeReplyTo modal (static/js/change-reply-to.js), which
/// Ember draws from the topic model the composer holds.
pub async fn timeline(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path(topic_id): axum::extract::Path<String>,
) -> Result<Response, AppError> {
    let Ok(topic_id) = topic_id.parse::<i32>() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let mut view = crate::topic_view::TopicView {
        conn: &mut conn,
        settings: &settings,
        i18n: &state.i18n,
        guardian: &guardian,
        urls: &urls,
        options: crate::topic_view::Options::default(),
        post_types: Vec::new(),
        logo_small_url: None,
    };
    let rendered = match view.render(topic_id).await {
        Ok(rendered) => rendered,
        Err(
            crate::topic_view::TopicViewError::NotFound
            | crate::topic_view::TopicViewError::InvalidAccess
            | crate::topic_view::TopicViewError::NotLoggedIn,
        ) => return Ok(StatusCode::NOT_FOUND.into_response()),
        Err(e) => return Err(e.into()),
    };
    drop(view);
    let json = &rendered.json;
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: state.config.globals.relative_url_root(),
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: guardian.user().map(|u| u.trust_level),
        settings: crate::topic_list_view::ListSettings::load(&settings)?,
    };
    let post_settings = crate::post_view::PostSettings::load(&settings)?;
    let topic = crate::post_view::TopicInfo::from_view(json);
    let cx = crate::post_view::PostContext {
        list: &list,
        settings: &post_settings,
        topic: &topic,
        viewer: guardian.user().map(|u| u.username.as_str()),
        staff: guardian.is_staff(),
        can_view_raw_email: guardian.is_authenticated()
            && guardian.in_setting_groups(&settings, "view_raw_email_allowed_groups")?,
        can_send_pms: false,
        ignored_users: &[],
    };
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache, no-store"),
        ],
        crate::post_view::timeline_fullscreen(&cx, json),
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct GapParams {
    /// The gap's post ids, comma separated.
    #[serde(default)]
    ids: String,
}

/// GET /live/gap/:topic_id?ids=: a gap filled (post/gap's fillGap): its
/// first chunk of posts, as TopicView loads them by id
/// (filter_posts_by_ids, deleted ones for staff, ignored users' too),
/// drawn in the gap's place, followed by what is left of the gap.
pub async fn gap(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path(topic_id): axum::extract::Path<String>,
    Query(params): Query<GapParams>,
) -> Result<Response, AppError> {
    let Ok(topic_id) = topic_id.parse::<i32>() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let ids: Vec<i32> = params
        .ids
        .split(',')
        .filter_map(|id| id.trim().parse().ok())
        .collect();
    if ids.is_empty() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let chunk = crate::topic_view::CHUNK_SIZE as usize;
    let (head, tail) = ids.split_at(ids.len().min(chunk));
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let mut view = crate::topic_view::TopicView {
        conn: &mut conn,
        settings: &settings,
        i18n: &state.i18n,
        guardian: &guardian,
        urls: &urls,
        options: crate::topic_view::Options {
            post_ids: Some(head.to_vec()),
            ..Default::default()
        },
        post_types: Vec::new(),
        logo_small_url: None,
    };
    let rendered = match view.render(topic_id).await {
        Ok(rendered) => rendered,
        Err(
            crate::topic_view::TopicViewError::NotFound
            | crate::topic_view::TopicViewError::InvalidAccess
            | crate::topic_view::TopicViewError::NotLoggedIn,
        ) => return Ok(StatusCode::NOT_FOUND.into_response()),
        Err(e) => return Err(e.into()),
    };
    drop(view);
    let json = &rendered.json;
    let base = state.config.globals.relative_url_root();
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: base,
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: guardian.user().map(|u| u.trust_level),
        settings: crate::topic_list_view::ListSettings::load(&settings)?,
    };
    let ignored_users = match guardian.user() {
        Some(u) => crate::html::ignored_usernames(&mut conn, &u.username).await?,
        None => Vec::new(),
    };
    let mut post_settings = crate::post_view::PostSettings::load(&settings)?;
    post_settings.cakeday = crate::plugins::cakeday::view::CakedayUi::for_viewer(
        &mut conn,
        &settings,
        guardian.user_id(),
    )
    .await?;
    let mut topic = crate::post_view::TopicInfo::from_view(json);
    topic.menus = crate::post_view::StaffMenus::load(&guardian, &settings, json)?;
    topic.bookmark_viewer =
        crate::post_view::BookmarkViewer::load(&mut conn, guardian.user_id()).await?;
    topic.ai_agents = crate::plugins::ai::ai_bot::view::ViewerAgents::load(
        &mut conn,
        &settings,
        &guardian,
        json["archetype"] == "private_message",
    )
    .await?;
    topic.plugin_menu = crate::plugin_api::post_menu_buttons(
        &mut crate::plugin_api::Ctx {
            conn: &mut conn,
            settings: &settings,
            i18n: &state.i18n,
            base_path: base,
        },
        &guardian,
        topic_id.into(),
        json["post_stream"]["posts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    )
    .await?;
    if post_settings.poll.is_some() {
        let posts = json["post_stream"]["posts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        topic.poll_viewer =
            crate::plugins::poll::view::PollViewer::for_posts(&mut conn, guardian.user_id(), posts)
                .await?;
    }
    let cx = crate::post_view::PostContext {
        list: &list,
        settings: &post_settings,
        topic: &topic,
        viewer: guardian.user().map(|u| u.username.as_str()),
        staff: guardian.is_staff(),
        can_view_raw_email: guardian.is_authenticated()
            && guardian.in_setting_groups(&settings, "view_raw_email_allowed_groups")?,
        can_send_pms: guardian.is_authenticated()
            && guardian.can_send_private_messages(&settings)?,
        ignored_users: &ignored_users,
    };
    let posts = json["post_stream"]["posts"]
        .as_array()
        .map(|posts| crate::post_view::stream(&cx, posts, &Value::Null))
        .unwrap_or_default();
    let mut html = posts.concat();
    if !tail.is_empty() {
        let rest: Vec<Value> = tail.iter().map(|id| Value::from(*id)).collect();
        html.push_str(&crate::post_view::gap(&cx, &rest));
    }
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache, no-store"),
        ],
        html,
    )
        .into_response())
}

/// GET /live/posts/:topic_id: a chunk of the topic's posts as the post
/// stream loads more of them on scroll (PostStream#appendMore and
/// #prependMore), with the params Ember sends GET /t/:id/posts.json
/// (`post_ids[]`, `include_suggested`; topic_posts::PostsParams). Ember
/// draws the JSON in the browser; here the server draws the posts as the
/// topic page does (html::topic_page on the same view), and, when the
/// suggested topics were asked for, the more topics block in a
/// `template.post-stream-more-topics` for static/js/post-stream.js to show
/// with the footer once the last post is in.
pub async fn posts(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path(topic_id): axum::extract::Path<String>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Result<Response, AppError> {
    let Ok(topic_id) = topic_id.parse::<i32>() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let params = super::topic_posts::PostsParams::parse(uri.query().unwrap_or_default())
        .map_err(crate::Unsupported)?;
    if params.post_ids.as_ref().is_none_or(Vec::is_empty) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let mut view = crate::topic_view::TopicView {
        conn: &mut conn,
        settings: &settings,
        i18n: &state.i18n,
        guardian: &guardian,
        urls: &urls,
        options: crate::topic_view::Options {
            post_ids: params.post_ids,
            include_suggested: Some(params.include_suggested),
            ..Default::default()
        },
        post_types: Vec::new(),
        logo_small_url: None,
    };
    let rendered = match view.render(topic_id).await {
        Ok(rendered) => rendered,
        Err(
            crate::topic_view::TopicViewError::NotFound
            | crate::topic_view::TopicViewError::InvalidAccess
            | crate::topic_view::TopicViewError::NotLoggedIn,
        ) => return Ok(StatusCode::NOT_FOUND.into_response()),
        Err(e) => return Err(e.into()),
    };
    drop(view);
    let json = &rendered.json;
    let base = state.config.globals.relative_url_root().to_string();
    let vs = super::session::viewer_state(&state, &headers, &settings, &guardian)?;
    let mut site = crate::html::Site::from_settings(&settings, &base)?;
    site.viewer = vs.viewer;
    // The more topics' browse line counts the viewer's tracking state with
    // this topic read through the posts loaded (topic_page's update_seen).
    site.chrome.tracking =
        crate::topic_tracking_report::load(&mut conn, &settings, &guardian).await?;
    let highest_seen = json["post_stream"]["posts"]
        .as_array()
        .and_then(|p| p.iter().filter_map(|p| p["post_number"].as_i64()).max())
        .and_then(|n| i32::try_from(n).ok())
        .unwrap_or(0);
    let pm_counts = if params.include_suggested && json["archetype"] == "private_message" {
        Some(
            crate::pm_tracking_state::browse_more_counts(
                &mut conn,
                &settings,
                &guardian,
                json["suggested_group_name"].as_str(),
                (topic_id, highest_seen),
            )
            .await?,
        )
    } else {
        None
    };
    let page = crate::html::topic_page(
        &mut conn,
        &state.i18n,
        &settings,
        site,
        json,
        1,
        pm_counts,
        None,
        &[],
    )
    .await?;
    let mut html = page.posts.concat();
    if params.include_suggested {
        html.push_str(&format!(
            "<template class=\"post-stream-more-topics\">{}</template>",
            page.more_topics
        ));
    }
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache, no-store"),
        ],
        html,
    )
        .into_response())
}

/// `topic.title`, as the post's topic model has it.
async fn topic_title(conn: &mut sqlx::PgConnection, topic_id: i32) -> Result<String, sqlx::Error> {
    Ok(
        sqlx::query_scalar::<_, String>("SELECT title FROM topics WHERE id = $1")
            .bind(topic_id)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_default(),
    )
}

#[derive(Deserialize, Default)]
pub struct PollParams {
    /// The widget's state as static/js/poll.js keeps it (UiState as JSON).
    state: Option<String>,
}

/// GET /live/poll/:post_id/:poll_name: a post's poll widget drawn again
/// for the viewer in the state poll.js brought it to (Ember redraws the
/// component in the browser; here the server does).
pub async fn poll(
    State(state): State<AppState>,
    AuthGuardian(guardian): AuthGuardian,
    axum::extract::Path((post_id, poll_name)): axum::extract::Path<(String, String)>,
    Query(params): Query<PollParams>,
) -> Result<Response, AppError> {
    let Ok(post_id) = post_id.parse::<i32>() else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let ui_state: crate::plugins::poll::view::UiState =
        match params.state.as_deref().filter(|s| !s.is_empty()) {
            Some(raw) => match serde_json::from_str(raw) {
                Ok(s) => s,
                Err(_) => return Ok((StatusCode::BAD_REQUEST, "invalid state").into_response()),
            },
            None => Default::default(),
        };
    let mut conn = state.pool.acquire().await?;
    let settings =
        SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let Some(ui) = crate::plugins::poll::view::PollUi::load(&settings)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let host = crate::pretty_text::Host::from_state(&state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &settings,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let access = find_post_with_deleted(&mut conn, &ctx, &guardian, post_id).await?;
    let visible = access.as_ref().is_some_and(|a| {
        !a.post.trashed()
            && guardian
                .can_see_post(&settings, &a.post, a.can_see_topic)
                .unwrap_or(false)
    });
    if !visible {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let urls = Urls {
        config: &state.config,
        settings: &settings,
    };
    let post = {
        let mut view = crate::topic_view::TopicView {
            conn: &mut conn,
            settings: &settings,
            i18n: &state.i18n,
            guardian: &guardian,
            urls: &urls,
            options: Default::default(),
            post_types: Vec::new(),
            logo_small_url: None,
        };
        view.serialize_single_post(post_id, false, false, true)
            .await?
    };
    let Some(poll) = post["polls"]
        .as_array()
        .and_then(|polls| polls.iter().find(|p| p["name"] == poll_name.as_str()))
        .cloned()
    else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let cooked = post["cooked"].as_str().unwrap_or("");
    let Some(cooked_poll) = crate::plugins::poll::view::cooked_poll(cooked, &poll_name) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let topic_id = post["topic_id"].as_i64().unwrap_or(0) as i32;
    // A quoted post's poll has no topic to be archived.
    let archived = !ui_state.quoted
        && crate::topic_guardian::TopicCtx::load(&mut conn, &settings, &guardian, topic_id)
            .await?
            .is_some_and(|t| t.archived);
    // Nor a title, which the breakdown falls back on for an untitled poll.
    let title = if ui_state.quoted {
        None
    } else {
        Some(topic_title(&mut conn, topic_id).await?)
    };
    let viewer = match guardian.user_id() {
        Some(id) => crate::plugins::poll::view::PollViewer::load(&mut conn, id).await?,
        None => None,
    };
    let categories = crate::topic_list_view::categories(&mut conn).await?;
    drop(conn);
    let list = crate::topic_list_view::ListContext {
        i18n: &state.i18n,
        base_path: state.config.globals.relative_url_root(),
        now: crate::clock::now(),
        categories: &categories,
        expand_all_pinned: false,
        hide_category: false,
        member_trust_level: guardian.user().map(|u| u.trust_level),
        settings: crate::topic_list_view::ListSettings::load(&settings)?,
    };
    let html = crate::plugins::poll::view::Widget {
        cx: &list,
        ui: &ui,
        viewer: viewer.as_ref(),
        post_id: i64::from(post_id),
        post_user_id: post["user_id"].as_i64(),
        topic_archived: archived,
        poll: &poll,
        saved: post["polls_votes"][poll_name.as_str()]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        title_html: cooked_poll.title_html,
        dynamic_attr: cooked_poll.dynamic,
        topic_title: title.as_deref(),
        state: &ui_state,
    }
    .render();
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache, no-store"),
        ],
        html,
    )
        .into_response())
}

/// Chat's header icon and sidebar sections as the member's page draws them
/// now, each an out-of-band swap of its own (`.chat-header-icon`, a
/// section by its name): what ChatSubscriptionsManager's tracking keeps
/// current in Ember. Queued only when it changed.
async fn chat_chrome(live: &mut Live, id: Option<Position>) -> Result<(), AppError> {
    let Some(active) = live.chat.clone() else {
        return Ok(());
    };
    let mut conn = live.state.pool.acquire().await?;
    let base_path = live.state.config.globals.relative_url_root();
    let tracking =
        crate::topic_tracking_report::load(&mut conn, &live.settings, &live.guardian).await?;
    let (_, member) = crate::html::sidebar_inputs(
        &mut conn,
        &live.state,
        &live.settings,
        &live.guardian,
        tracking,
    )
    .await?;
    let cx = crate::sidebar::Context {
        i18n: &live.state.i18n,
        settings: &live.settings,
        base_path,
        active: &active,
        member: member.as_ref(),
        plugin_sections: "",
        color_selector: "",
        ai_bot_link: false,
    };
    let Some(chat) = crate::plugins::chat::view::load(
        &mut conn,
        &live.state,
        &live.settings,
        &live.guardian,
        base_path,
        &active,
        Some(&cx),
    )
    .await?
    else {
        return Ok(());
    };
    // An out-of-band swap whose target isn't on the page is an htmx
    // console error, so the sections go only to pages that draw them.
    let sections = if live.chat_sections {
        CHAT_SECTION
            .replace_all(&chat.sidebar_sections, |c: &regex::Captures| {
                format!(
                    "<div hx-swap-oob=\"outerHTML:.sidebar-section[data-section-name='{}']\" {}",
                    &c[2], &c[1]
                )
            })
            .into_owned()
    } else {
        String::new()
    };
    let html = format!(
        "{}{}{sections}",
        chat.header_icon.replacen(
            "<li class=\"header-dropdown-toggle chat-header-icon\">",
            "<li hx-swap-oob=\"outerHTML:.chat-header-icon\" class=\"header-dropdown-toggle chat-header-icon\">",
            1
        ),
        chat.tracking_state.replacen(
            "<span id=\"chat-tracking-state\"",
            "<span id=\"chat-tracking-state\" hx-swap-oob=\"true\"",
            1
        ),
    );
    if live.sent_chat.as_ref() == Some(&html) {
        return Ok(());
    }
    live.sent_chat = Some(html.clone());
    let mut event = Event::default().event("chat").data(html);
    if let Some(position) = id {
        event = event.id(position.to_string());
    }
    live.pending.push_back(event);
    Ok(())
}

/// A chat sidebar section's opening tag, its name captured.
static CHAT_SECTION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r#"<div (class="sidebar-section sidebar-section-wrapper[^"]*" data-section-name="(chat-[a-z-]+)")"#,
    )
    .unwrap()
});
