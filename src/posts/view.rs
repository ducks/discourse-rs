//! A topic's posts as the Ember client renders them on a desktop
//! (components/post.gjs and post/*), from the post serializer JSON: the
//! avatar, the poster's names, the post infos, the cooked content, the
//! post menu and the actions summary; small actions and time gaps between
//! posts. Dates are shown in UTC, as the topic list's are.
//!
//! The post menu draws its configured buttons, collapsed behind show more
//! as Ember collapses them; the admin button's menu (AdminPostMenu) and
//! the topic admin menu (TopicAdminMenu) are drawn into templates that
//! static/js/topic-admin-menu.js opens.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::site_settings::{SettingError, SiteSettings};
use crate::topic_list_view::{ListContext, escape, icon, t, t_count, t_with};

/// `post_type`s (Post.types)
const MODERATOR_ACTION: i64 = 2;
const SMALL_ACTION: i64 = 3;
const WHISPER: i64 = 4;
/// PostActionType.types[:like]
const LIKE: i64 = 2;

/// The site settings the posts read.
pub struct PostSettings {
    pub prioritize_username_in_ux: bool,
    pub display_name_on_posts: bool,
    pub hide_user_profiles_from_public: bool,
    pub avatar_size_24: i64,
    pub avatar_size_48: i64,
    pub enable_badges: bool,
    pub allow_username_in_share_links: bool,
    pub suppress_reply_directly_above: bool,
    pub show_time_gap_days: i64,
    pub old_post_notice_days: i64,
    pub read_time_word_count: i64,
    pub show_topic_map_in_topics_without_replies: bool,
    pub show_bottom_topic_map: bool,
    /// `tagging_enabled` and `topic_featured_link_enabled`: the fullscreen
    /// timeline's title block.
    pub tagging_enabled: bool,
    pub topic_featured_link_enabled: bool,
    /// `post_menu`: the menu's buttons, in order.
    pub post_menu: Vec<String>,
    /// `post_menu_hidden_items`: the buttons behind show more.
    pub post_menu_hidden_items: Vec<String>,
    /// discourse-reactions' settings, when it is on.
    pub reactions: Option<crate::plugins::reactions::view::ReactionsUi>,
    /// discourse-solved's settings, when it is on.
    pub solved: Option<crate::plugins::solved::view::SolvedUi>,
    /// discourse-presence is on: the footer shows who is replying.
    pub presence: bool,
    /// discourse-poll's settings, when it is on.
    pub poll: Option<crate::plugins::poll::view::PollUi>,
    /// discourse-ai's, when it is on: its bot's posts.
    pub ai_bot: Option<crate::plugins::ai::ai_bot::view::AiBotUi>,
    /// discourse-assign's settings, when it is on.
    pub assign: Option<crate::plugins::assign::view::AssignUi>,
    /// discourse-user-notes' settings, when it is on (what it draws is
    /// for staff viewers, `PostContext::staff`).
    pub user_notes: Option<crate::plugins::user_notes::view::UserNotesUi>,
    /// discourse-cakeday's, when it is on, with today in UTC unless the
    /// page sets the viewer's.
    pub cakeday: Option<crate::plugins::cakeday::view::CakedayUi>,
    /// discourse-policy is on: its decorator draws the policies.
    pub policy: bool,
    /// discourse-post-voting's settings, when it is on.
    pub post_voting: Option<crate::plugins::post_voting::view::PostVotingUi>,
    /// `site.hashtag_icons.tag` (tagging_enabled), for the hashtag
    /// decorator.
    pub hashtag_tag_icon: Option<String>,
}

impl PostSettings {
    pub fn load(settings: &SiteSettings) -> Result<PostSettings, SettingError> {
        let flag = |name: &str| -> Result<bool, SettingError> { Ok(settings.get(name)?.truthy()) };
        let list = |name: &str| -> Result<Vec<String>, SettingError> {
            Ok(settings
                .get(name)?
                .to_s()
                .split('|')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect())
        };
        let mut sizes: Vec<i64> = settings
            .get("avatar_sizes")?
            .to_s()
            .split('|')
            .filter_map(|s| s.trim().parse().ok())
            .collect();
        sizes.sort_unstable();
        // getRawAvatarSize at a device pixel ratio of 1.
        let raw = |size: i64| {
            sizes
                .iter()
                .copied()
                .find(|s| *s >= size)
                .or(sizes.last().copied())
                .unwrap_or(size)
        };
        Ok(PostSettings {
            prioritize_username_in_ux: flag("prioritize_username_in_ux")?,
            display_name_on_posts: flag("display_name_on_posts")?,
            hide_user_profiles_from_public: flag("hide_user_profiles_from_public")?,
            avatar_size_24: raw(24),
            avatar_size_48: raw(48),
            enable_badges: flag("enable_badges")?,
            allow_username_in_share_links: flag("allow_username_in_share_links")?,
            suppress_reply_directly_above: flag("suppress_reply_directly_above")?,
            show_time_gap_days: settings.get("show_time_gap_days")?.to_i(),
            old_post_notice_days: settings.get("old_post_notice_days")?.to_i(),
            read_time_word_count: settings.get("read_time_word_count")?.to_i(),
            show_topic_map_in_topics_without_replies: flag(
                "show_topic_map_in_topics_without_replies",
            )?,
            show_bottom_topic_map: flag("show_bottom_topic_map")?,
            tagging_enabled: settings.get("tagging_enabled")?.truthy(),
            topic_featured_link_enabled: settings.get("topic_featured_link_enabled")?.truthy(),
            post_menu: list("post_menu")?,
            post_menu_hidden_items: list("post_menu_hidden_items")?,
            reactions: crate::plugins::reactions::view::ReactionsUi::load(settings)?,
            solved: crate::plugins::solved::view::SolvedUi::load(settings)?,
            presence: flag("presence_enabled")?,
            poll: crate::plugins::poll::view::PollUi::load(settings)?,
            ai_bot: crate::plugins::ai::ai_bot::view::AiBotUi::load(settings)?,
            assign: crate::plugins::assign::view::AssignUi::load(settings)?,
            user_notes: crate::plugins::user_notes::view::UserNotesUi::load(settings, true)?,
            cakeday: crate::plugins::cakeday::view::CakedayUi::load(
                settings,
                crate::clock::now().date_naive(),
            )?,
            policy: crate::plugins::policy::enabled(settings)?,
            post_voting: crate::plugins::post_voting::view::PostVotingUi::load(settings)?,
            hashtag_tag_icon: flag("tagging_enabled")?.then(|| "tag".to_string()),
        })
    }
}

/// What the posts need of their topic.
pub struct TopicInfo {
    pub id: i64,
    pub slug: String,
    /// `topic.title`, the raw title.
    pub title: String,
    /// `details.created_by.id`
    pub created_by_id: Option<i64>,
    /// `details.created_by.username`
    pub created_by_username: Option<String>,
    /// discourse-solved's `accepted_answers`, for the first post.
    pub accepted_answers: Vec<Value>,
    /// discourse-solved's shared issue state, for the first post.
    pub shared_issue: crate::plugins::solved::view::SharedIssue,
    pub archived: bool,
    pub closed: bool,
    /// `details.can_create_post`: the reply button.
    pub can_create_post: bool,
    /// The topic is deleted (`topic.deleted`).
    pub deleted: bool,
    /// `topic.deleted_at` and `topic.deleted_by`, which its first post
    /// shows as its own (Post#deletedAt, Post#deletedBy).
    pub deleted_at: Value,
    pub deleted_by: Value,
    /// `details.can_delete` and `details.can_recover`, for the first
    /// post's delete button.
    pub can_delete: bool,
    pub can_recover: bool,
    /// Where Mark unread goes after (deferTopic): the home page, or for a
    /// message the viewer's inbox (User#pmPath).
    pub defer_to: String,
    /// User#pmPath: the viewer's inbox for a message (their own when the
    /// message is to them, else that of its first group they are in);
    /// None for a topic, an anonymous reader, or no inbox that fits.
    pub pm_path: Option<String>,
    /// The first post's topic map, rendered (empty when it has none).
    pub op_map: String,
    /// `last_read_post_number` and `highest_post_number` as the reader
    /// came in, for the visited line.
    pub last_read_post_number: Option<i64>,
    pub highest_post_number: Option<i64>,
    /// What the poll widget reads of the viewer, for a member on a page
    /// with polls.
    pub poll_viewer: Option<crate::plugins::poll::view::PollViewer>,
    /// What the staff menus read beyond `PostContext::staff`.
    pub menus: StaffMenus,
    /// The plugins' post menu buttons (`api.addPostMenuButton`), by post
    /// id: plugin_api::post_menu_buttons.
    pub plugin_menu: HashMap<i64, String>,
    /// discourse-ai's agents the viewer may talk to.
    pub ai_agents: crate::plugins::ai::ai_bot::view::ViewerAgents,
    /// discourse-assign's keys of the topic view (view::topic_assign).
    pub assign: Value,
    /// discourse-post-voting's state of a post voting topic.
    pub post_voting: Option<crate::plugins::post_voting::view::TopicState>,
    /// What the bookmark menus read of the viewer.
    pub bookmark_viewer: BookmarkViewer,
}

/// What BookmarkMenu and TopicBookmarksMenu read of the current user.
#[derive(Clone, Default)]
pub struct BookmarkViewer {
    /// `user_option.timezone`, the reminder titles' zone; without one the
    /// browser's (moment.tz.guess).
    pub zone: Option<chrono_tz::Tz>,
    /// `user_option.bookmark_auto_delete_preference`, which a new bookmark
    /// carries (Bookmark.createFor).
    pub auto_delete_preference: Option<i32>,
}

impl BookmarkViewer {
    pub async fn load(
        conn: &mut sqlx::PgConnection,
        user_id: Option<i32>,
    ) -> Result<BookmarkViewer, sqlx::Error> {
        let Some(user_id) = user_id else {
            return Ok(BookmarkViewer::default());
        };
        let row: Option<(Option<String>, i32)> = sqlx::query_as(
            "SELECT timezone, bookmark_auto_delete_preference FROM user_options WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(conn)
        .await?;
        Ok(match row {
            Some((zone, preference)) => BookmarkViewer {
                zone: zone.and_then(|z| z.parse().ok()),
                auto_delete_preference: Some(preference),
            },
            None => BookmarkViewer::default(),
        })
    }

    /// BookmarkFormData#saveData for a new bookmark, as jQuery sends it
    /// (null and undefined as empty values), its auto delete preference
    /// the user's, else clearing the reminder: hx-vals' JSON.
    pub(crate) fn new_bookmark_vals(
        &self,
        bookmarkable_id: &Value,
        bookmarkable_type: &str,
    ) -> String {
        serde_json::json!({
            "reminder_at": "",
            "name": "",
            "id": "",
            "auto_delete_preference": self.auto_delete_preference.unwrap_or(3).to_string(),
            "bookmarkable_id": bookmarkable_id,
            "bookmarkable_type": bookmarkable_type,
        })
        .to_string()
    }
}

/// What the topic admin menu (TopicAdminMenu) and the post admin menu
/// (AdminPostMenu) read of the viewer and of the topic's details.
#[derive(Clone, Default)]
pub struct StaffMenus {
    /// `currentUser.canManageTopic`: staff or a leader (trust level 4).
    pub can_manage_topic: bool,
    /// `currentUser.canSetTopicTimer`: `can_set_topic_timer`, else
    /// canManageTopic.
    pub can_set_topic_timer: bool,
    /// `currentUser.canChangePostOwner`
    pub can_change_post_owner: bool,
    /// The topic admin menu's Select Posts: canManageTopic or
    /// `details.can_split_merge_topic`.
    pub multi_select: bool,
    /// `details.can_edit_staff_notes` (Post#canEditStaffNotes)
    pub can_edit_staff_notes: bool,
    /// `details.can_permanently_delete`, for a deleted first post.
    pub can_permanently_delete: bool,
    /// `details.can_publish_page`, for the first post.
    pub can_publish_page: bool,
    /// `min_topic_views_for_delete_confirm`, when the topic has more views:
    /// deleting it asks first (DeleteTopicConfirm).
    pub delete_confirm_views: Option<i64>,
    /// The viewer stays on a topic they delete (Topic#destroy): staff, a
    /// moderator of its category or who may delete every post and topic.
    pub stay_after_delete: bool,
    /// The topic admin menu's nested replies toggle, for staff while
    /// `nested_replies_enabled` is on without `nested_replies_default`:
    /// whether the topic is in its nested view.
    pub nested_replies_toggle: Option<bool>,
    /// InvitePanel's showApprovalMessage: staff, with `must_approve_users`.
    pub invite_approval_notice: bool,
    /// What the MoveToTopic modal reads of the viewer: `currentUser.admin`
    /// (canSplitToPM), `site.can_create_tag` and `site.can_tag_pms`.
    pub admin: bool,
    pub can_create_tag: bool,
    pub can_tag_pms: bool,
}

impl StaffMenus {
    /// The viewer's part from their guardian (CurrentUserSerializer's
    /// can_set_topic_timer and can_change_post_owner, User#canManageTopic),
    /// the topic's from its view JSON (`views` and `details`).
    pub fn load(
        guardian: &crate::guardian::Guardian,
        settings: &SiteSettings,
        view: &Value,
    ) -> Result<StaffMenus, crate::guardian::GuardianError> {
        let d = &view["details"];
        let Some(user) = guardian.user() else {
            return Ok(StaffMenus::default());
        };
        let staff = guardian.is_staff();
        let can_manage_topic = staff || user.trust_level == 4;
        let can_set_topic_timer = !guardian.is_silenced()
            && (user.id == -1
                || staff
                || guardian.in_setting_groups(settings, "topic_timers_allowed_groups")?);
        let can_change_post_owner = guardian.is_admin()
            || (settings.get("moderators_change_post_ownership")?.truthy()
                && guardian.is_moderator())
            || guardian.in_setting_groups(settings, "change_post_ownership_allowed_groups")?;
        let min_views = settings.get("min_topic_views_for_delete_confirm")?.to_i();
        Ok(StaffMenus {
            can_manage_topic,
            can_set_topic_timer,
            can_change_post_owner,
            multi_select: can_manage_topic || d["can_split_merge_topic"] == true,
            can_edit_staff_notes: d["can_edit_staff_notes"] == true,
            can_permanently_delete: d["can_permanently_delete"] == true,
            can_publish_page: d["can_publish_page"] == true,
            delete_confirm_views: (view["views"].as_i64().unwrap_or(0) > min_views)
                .then_some(min_views),
            stay_after_delete: staff
                || d["can_moderate_category"] == true
                || guardian.can_delete_all_posts_and_topics(settings)?,
            nested_replies_toggle: (staff
                && settings.get("nested_replies_enabled")?.truthy()
                && !settings.get("nested_replies_default")?.truthy())
            .then(|| view["is_nested_view"] == true),
            invite_approval_notice: staff && settings.get("must_approve_users")?.truthy(),
            admin: guardian.is_admin(),
            can_create_tag: guardian.can_create_tag(settings)?,
            can_tag_pms: guardian.can_tag_pms(settings)?,
        })
    }
}

impl TopicInfo {
    /// From the topic view JSON.
    pub fn from_view(view: &Value) -> TopicInfo {
        TopicInfo {
            id: view["id"].as_i64().unwrap_or(0),
            slug: view["slug"].as_str().unwrap_or("").to_string(),
            title: view["title"].as_str().unwrap_or("").to_string(),
            created_by_id: view["details"]["created_by"]["id"].as_i64(),
            created_by_username: view["details"]["created_by"]["username"]
                .as_str()
                .map(str::to_string),
            accepted_answers: view["accepted_answers"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            shared_issue: crate::plugins::solved::view::SharedIssue::from_view(view),
            archived: view["archived"] == true,
            closed: view["closed"] == true,
            can_create_post: view["details"]["can_create_post"] == true,
            deleted: view["deleted_at"].is_string(),
            deleted_at: view["deleted_at"].clone(),
            deleted_by: view["deleted_by"].clone(),
            can_delete: view["details"]["can_delete"] == true,
            can_recover: view["details"]["can_recover"] == true,
            defer_to: "/".to_string(),
            pm_path: None,
            op_map: String::new(),
            last_read_post_number: view["last_read_post_number"].as_i64(),
            highest_post_number: view["highest_post_number"].as_i64(),
            poll_viewer: None,
            menus: StaffMenus {
                can_edit_staff_notes: view["details"]["can_edit_staff_notes"] == true,
                can_permanently_delete: view["details"]["can_permanently_delete"] == true,
                can_publish_page: view["details"]["can_publish_page"] == true,
                ..StaffMenus::default()
            },
            plugin_menu: HashMap::new(),
            ai_agents: Default::default(),
            assign: crate::plugins::assign::view::topic_assign(view),
            post_voting: crate::plugins::post_voting::view::TopicState::from_view(view),
            bookmark_viewer: BookmarkViewer::default(),
        }
    }
}

/// The post rendered just above, for the reply-to tab and time gaps.
#[derive(Clone, Copy)]
pub struct Prev {
    pub post_number: i64,
    pub created_at: DateTime<Utc>,
}

pub struct PostContext<'a> {
    pub list: &'a ListContext<'a>,
    pub settings: &'a PostSettings,
    pub topic: &'a TopicInfo,
    /// The viewer's username, for a member.
    pub viewer: Option<&'a str>,
    /// The viewer is staff.
    pub staff: bool,
    /// `currentUser.can_view_raw_email`
    pub can_view_raw_email: bool,
    /// The viewer can send private messages (canSendPms).
    pub can_send_pms: bool,
    /// `currentUser.ignored_users`: the usernames the viewer ignores.
    pub ignored_users: &'a [String],
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn date(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// `iconHTML` with lib/icon-library's replacements: the class keeps the
/// name unless it has a dot.
pub(crate) fn d_icon(name: &str, extra: Option<&str>) -> String {
    // "thumbtack unpinned": the icon, with the rest as classes.
    if let Some((base, classes)) = name.split_once(' ') {
        return d_icon(base, extra).replacen(
            &format!("d-icon-{base} "),
            &format!("d-icon-{base} {classes} "),
            1,
        );
    }
    let replaced = match name {
        "d-liked" => "heart",
        "d-chat" => "comment",
        "d-unliked" => "far-heart",
        "d-post-share" | "d-topic-share" => "arrow-up-from-bracket",
        "topic.closed" => "lock",
        "d-muted" => "discourse-bell-slash",
        "d-regular" => "far-bell",
        "d-tracking" => "bell",
        "d-watching" => "discourse-bell-exclamation",
        "d-watching-first" => "discourse-bell-one",
        "topic.opened" => "unlock",
        other => other,
    };
    if name == replaced {
        return icon(name, extra);
    }
    let class_name = if name.contains('.') { replaced } else { name };
    icon(replaced, extra).replacen(
        &format!("d-icon-{replaced} "),
        &format!("d-icon-{class_name} "),
        1,
    )
}

/// `relativeAgeMedium` with ago in a template for static/js/dates.js:
/// "just now", "3 hours ago", or a short date past five days ("on Sep 30"
/// with `wrap_on`).
fn medium_marker(at: DateTime<Utc>, wrap_on: bool) -> String {
    crate::viewer_dates::relative_marker(
        at,
        if wrap_on {
            "medium-with-ago-and-on"
        } else {
            "medium-with-ago"
        },
    )
}

/// The tiny auto-updating date span.
pub(crate) fn tiny_date(cx: &PostContext, at: DateTime<Utc>) -> String {
    crate::viewer_dates::tiny_span(cx.list, at)
}

/// The name a post shows first: the full name only with
/// display_name_on_posts and names prioritized.
fn display_name<'p>(cx: &PostContext, username: &'p str, name: Option<&'p str>) -> &'p str {
    match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) if cx.settings.display_name_on_posts && !cx.settings.prioritize_username_in_ux => n,
        _ => username,
    }
}

fn user_path(cx: &PostContext, username: &str) -> String {
    format!("{}/u/{}", cx.list.base_path, username.to_lowercase())
}

/// DUserLink's anchor attributes: no link to a profile hidden from
/// anonymous visitors.
pub(crate) fn user_link_attrs(cx: &PostContext, username: &str, aria_hidden: bool) -> String {
    let hidden = cx.settings.hide_user_profiles_from_public && cx.viewer.is_none();
    let mut out = String::new();
    if hidden {
        out.push_str(" class=\"non-clickable\"");
    }
    if aria_hidden {
        out.push_str(" aria-hidden=\"true\"");
    } else {
        out.push_str(&format!(
            " aria-label=\"{}\"",
            escape(&t_with(
                cx.list,
                "user.profile_possessive",
                &[("username", username)]
            ))
        ));
    }
    out.push_str(&format!(" data-user-card=\"{}\"", escape(username)));
    if !hidden {
        out.push_str(&format!(" href=\"{}\"", escape(&user_path(cx, username))));
    }
    out.push_str(if aria_hidden {
        " tabindex=\"-1\""
    } else {
        " tabindex=\"0\""
    });
    out
}

pub(crate) fn avatar_img(template: &str, size: i64, extra: &str) -> String {
    format!(
        "<img alt=\"\" width=\"{size}\" height=\"{size}\" src=\"{}\" class=\"avatar\"{extra}>",
        escape(&template.replace("{size}", &size.to_string()))
    )
}

/// `post.shareUrl`, with the viewer's username for badges when allowed.
fn share_url(cx: &PostContext, number: i64) -> String {
    let mut url = format!("{}/t/{}/{}", cx.list.base_path, cx.topic.slug, cx.topic.id);
    if number > 1 {
        url.push_str(&format!("/{number}"));
    }
    if let Some(viewer) = cx.viewer
        && cx.settings.enable_badges
        && cx.settings.allow_username_in_share_links
    {
        url.push_str(&format!("?u={}", viewer.to_lowercase()));
    }
    url
}

/// PrivateMessageGlyph in a message's title (not a warning's): for who
/// can send messages linked to their inbox for it (pmPath, `inbox`), for
/// anyone else the envelope alone.
pub fn private_message_glyph(
    list: &ListContext,
    view: &Value,
    can_send_pms: bool,
    inbox: Option<&str>,
) -> String {
    if view["archetype"] != "private_message" || view["is_warning"] == true {
        return String::new();
    }
    // The template's whitespace after the icon and after the glyph, which
    // part the glyph from the title by a space.
    let glyph = format!(
        "<span class=\"private-message-glyph-wrapper\">{} </span>",
        icon("envelope", Some("private-message-glyph"))
    );
    if !can_send_pms {
        return format!("{glyph} ");
    }
    format!(
        "<a aria-label=\"{}\"{} title=\"{}\">{glyph}</a> ",
        escape(&t(list, "user.messages.inbox")),
        inbox
            .map(|href| format!(" href=\"{}\"", escape(href)))
            .unwrap_or_default(),
        escape(&t(list, "topic_statuses.personal_message.title")),
    )
}

/// topic-title: the message glyph (private_message_glyph), the statuses,
/// the title with its emoji and, for who may edit the topic
/// (details.can_edit), the edit pencil static/js/topic-title-editor.js
/// opens TopicTitleEditor from, the category badge and the tags.
pub fn topic_title(list: &ListContext, view: &Value, url: &str, glyph: &str) -> String {
    let pencil = if view["details"]["can_edit"] == true {
        format!(
            "<span class=\"edit-topic__wrapper\">{}</span>",
            icon("pencil", Some("edit-topic"))
        )
    } else {
        String::new()
    };
    let category = view["category_id"]
        .as_i64()
        .and_then(|id| list.categories.get(&id));
    let badge = category
        .map(|c| crate::topic_list_view::category_badge(list, c))
        .unwrap_or_default();
    let title = s(&view["title"]);
    let fancy = view["fancy_title"].as_str().unwrap_or(title);
    format!(
        "<div class=\"title-wrapper\"><h1 data-topic-id=\"{}\">{glyph}<span class=\"topic-statuses\">{}</span><a class=\"fancy-title\" href=\"{}\">{}{pencil}</a></h1><div class=\"topic-category\">{badge}<div class=\"topic-header-extra\"><div class=\"list-tags\">{}</div>{}</div></div></div>",
        view["id"],
        crate::topic_list_view::topic_statuses(list, view),
        escape(url),
        crate::topic_list_view::emoji_unescape(fancy, &list.settings.emojis, list.base_path),
        crate::topic_list_view::tags_html(list, view, title, &[]),
        crate::topic_list_view::featured_link(list, view)
    )
}

/// The topic as the composer's "which topic do you want to reply to?"
/// dialog shows it (TopicReplyChoiceDialog's TopicLabelButton: the
/// statuses, the title, the category's unlinked badge and the tags), in
/// a template composer.js takes the button's content from. `offer` is
/// the dialog's condition on the page's topic: open, or a staff viewer.
pub fn reply_where_topic(list: &ListContext, view: &Value, offer: bool) -> String {
    let mut statuses = String::new();
    for (on, class, name) in [
        (
            view["archetype"] == "private_message",
            "--private-message",
            "envelope",
        ),
        (view["bookmarked"] == true, "--bookmarked", "bookmark"),
        (
            view["closed"] == true,
            "--closed",
            crate::topic_list_view::CLOSED_ICON,
        ),
        (view["pinned"] == true, "--pinned", "thumbtack"),
    ] {
        if on {
            statuses.push_str(&format!(
                "<span class=\"topic-status {class}\">{}</span>",
                icon(name, None)
            ));
        }
    }
    let badge = view["category_id"]
        .as_i64()
        .and_then(|id| list.categories.get(&id))
        .map(|c| crate::topic_list_view::category_badge_html(list, c, false, false))
        .unwrap_or_default();
    format!(
        "<template class=\"reply-where-topic\" data-topic-id=\"{}\" data-offer=\"{offer}\"><div class=\"topic-title\"><div class=\"topic-title__top-line\"><span class=\"topic-statuses\">{statuses}</span><span class=\"fancy-title\">{}</span></div><div class=\"topic-title__bottom-line\">{badge}{}</div></div></template>",
        view["id"],
        escape(s(&view["title"])),
        crate::topic_list_view::render_tags(list, view)
    )
}

/// The posts of a page in order, with the time gaps between them and the
/// gaps (`post_stream.gaps`) of the posts the stream leaves out.
pub fn stream(cx: &PostContext, posts: &[Value], gaps: &Value) -> Vec<String> {
    let mut out = Vec::with_capacity(posts.len());
    let mut prev: Option<Prev> = None;
    let max_post_number = posts
        .last()
        .and_then(|p| p["post_number"].as_i64())
        .unwrap_or(0);
    for (index, p) in posts.iter().enumerate() {
        let id = p["id"].to_string();
        let mut html = String::new();
        if let Some(ids) = gaps["before"][&id].as_array() {
            html.push_str(&gap(cx, ids));
        }
        html.push_str(&post(cx, p, prev));
        if let Some(ids) = gaps["after"][&id].as_array() {
            html.push_str(&gap(cx, ids));
        }
        // shouldShowVisitedLine: after the post the reader had read up to
        // when they came in, but not the last one shown nor the topic's
        // last.
        let number = p["post_number"].as_i64();
        if index + 1 != posts.len()
            && cx
                .topic
                .highest_post_number
                .is_some_and(|h| max_post_number <= h)
            && number.is_some()
            && number == cx.topic.last_read_post_number
        {
            html.push_str(&format!(
                "<div class=\"small-action topic-post-visited\"><div class=\"topic-post-visited-line post-{}\"><span aria-level=\"2\" class=\"topic-post-visited-message\" role=\"heading\">{}</span></div></div>",
                number.unwrap_or(0),
                escape(&t(cx.list, "topics.new_messages_marker"))
            ));
        }
        out.push(html);
        if let Some(at) = date(&p["created_at"]) {
            prev = Some(Prev {
                post_number: p["post_number"].as_i64().unwrap_or(0),
                created_at: at,
            });
        }
    }
    out
}

/// post/gap: posts the stream leaves out (deleted, or by ignored users),
/// loaded in their place on a click (`/live/gap`, a chunk at a time).
pub fn gap(cx: &PostContext, ids: &[Value]) -> String {
    let ids: Vec<String> = ids.iter().map(Value::to_string).collect();
    format!(
        "<div class=\"gap\" hx-get=\"{}/live/gap/{}?ids={}\" hx-trigger=\"click\" hx-swap=\"outerHTML\">{}</div>",
        cx.list.base_path,
        cx.topic.id,
        ids.join(","),
        escape(&t_count(cx.list, "post.gap", ids.len() as i64, &[]))
    )
}

/// One post, with the time gap before it.
pub fn post(cx: &PostContext, p: &Value, prev: Option<Prev>) -> String {
    time_gap(cx, p, prev) + &post_body(cx, p, prev)
}

/// One post without its time gap: a small action or a regular post.
pub fn post_body(cx: &PostContext, p: &Value, prev: Option<Prev>) -> String {
    // discourse-assign's post-is-small-action transformer: its codes on
    // whispers too.
    let assign_action = cx.settings.assign.is_some()
        && crate::plugins::assign::view::is_small_action(s(&p["action_code"]));
    if p["post_type"].as_i64() == Some(SMALL_ACTION)
        || p["action_code"] == "split_topic"
        || assign_action
    {
        small_action(cx, p)
    } else {
        regular(cx, p, prev)
    }
}

/// post-stream's time gap: more than show_time_gap_days since the post
/// above.
fn time_gap(cx: &PostContext, p: &Value, prev: Option<Prev>) -> String {
    let (Some(prev), Some(at)) = (prev, date(&p["created_at"])) else {
        return String::new();
    };
    let days = (at - prev.created_at).num_milliseconds() as f64 / 86_400_000.0;
    let days = days.floor() as i64;
    if days <= cx.settings.show_time_gap_days {
        return String::new();
    }
    let text = if days < 30 {
        t_count(cx.list, "dates.later.x_days", days, &[])
    } else if days < 365 {
        t_count(
            cx.list,
            "dates.later.x_months",
            (days as f64 / 30.0).round() as i64,
            &[],
        )
    } else {
        t_count(
            cx.list,
            "dates.later.x_years",
            (days as f64 / 365.0).round() as i64,
            &[],
        )
    };
    format!(
        "<div class=\"time-gap small-action\"><div class=\"topic-avatar\"></div><div class=\"small-action-desc timegap\">{}</div></div>",
        escape(&text)
    )
}

fn regular(cx: &PostContext, p: &Value, prev: Option<Prev>) -> String {
    let number = p["post_number"].as_i64().unwrap_or(0);
    let username = s(&p["username"]);
    let user_id = p["user_id"].as_i64();
    let post_type = p["post_type"].as_i64().unwrap_or(1);
    let flag = |key: &str| p[key] == true;

    let mut classes = vec!["topic-post clearfix", "post--sticky-avatar sticky-avatar"];
    if user_id.is_some() && cx.topic.created_by_id == user_id {
        classes.push("post--topic-owner topic-owner");
    }
    if flag("yours") {
        classes.push("post--current-user current-user-post");
    }
    if flag("group_moderator") {
        classes.push("post--category-moderator category-moderator");
    }
    if flag("hidden") {
        classes.push("post--hidden post-hidden");
    }
    if !p["deleted_at"].is_null() || !deleted_at(cx, p).is_null() {
        classes.push("post--deleted deleted");
    }
    let group = p["primary_group_name"]
        .as_str()
        .filter(|g| !g.is_empty())
        .map(|g| format!("post--group-{g} group-{g}"));
    if let Some(g) = &group {
        classes.push(g);
    }
    if flag("wiki") {
        classes.push("post--wiki wiki");
    }
    if post_type == WHISPER {
        classes.push("post--whisper whisper");
    }
    classes.push(if post_type == MODERATOR_ACTION {
        "post--moderator moderator"
    } else {
        "post--regular regular"
    });
    if flag("user_suspended") {
        classes.push("post--user-suspended user-suspended");
    }
    // The plugins' post classes: discourse-topic-voting's on a votable
    // topic's first post.
    if number == 1 && flag("can_vote") {
        classes.push("voting-post");
    }

    let created = date(&p["created_at"]);
    let heading = t_with(
        cx.list,
        "post.accessible_heading",
        &[
            ("username", username),
            (
                "date",
                &created
                    .map(|at| medium_marker(at, true))
                    .unwrap_or_default(),
            ),
        ],
    );
    let (heading_tz, heading) = crate::viewer_dates::text(cx.list, &heading);
    let mut article_classes = String::from("boxed onscreen-post");
    if flag("via_email") {
        article_classes.push_str(" post--via-email via-email");
    }
    if flag("is_auto_generated") {
        article_classes.push_str(" post--auto-generated is-auto-generated");
    }

    let map = if number == 1 {
        cx.topic.op_map.as_str()
    } else {
        ""
    };
    // What the multi-select mode's rules read of a post
    // (static/js/select-posts.js): its author, can_delete and hasReplies.
    let mut select = String::new();
    if cx.topic.menus.multi_select {
        if !username.is_empty() {
            select.push_str(&format!(" data-username=\"{}\"", escape(username)));
        }
        if flag("can_delete") {
            select.push_str(" data-can-delete");
        }
        if p["reply_count"].as_i64().unwrap_or(0) > 0 {
            select.push_str(" data-has-replies");
        }
    }
    format!(
        "<div class=\"{}\" data-post-number=\"{number}\"><h2 aria-hidden=\"false\" class=\"sr-only\" id=\"post-heading-{number}\"{heading_tz}>{heading}</h2>{}<article aria-labelledby=\"post-heading-{number}\" class=\"{article_classes}\" data-post-id=\"{}\" data-user-id=\"{}\"{select} id=\"post_{number}\">{}{}{map}</article></div>",
        classes.join(" "),
        // Before the post-article wrapper: discourse-post-voting's header.
        crate::plugins::post_voting::view::answer_header(cx, p),
        p["id"],
        user_id.map(|id| id.to_string()).unwrap_or_default(),
        notice(cx, p),
        main_row(cx, p, prev),
    )
}

/// The cooked content as Ember's post decorations leave it: the polls
/// drawn (attachPolls), hashtags' icons.
fn decorated_cooked(cx: &PostContext, p: &Value) -> String {
    let cooked = s(&p["cooked"]);
    let with_polls = match cx.settings.poll.as_ref() {
        Some(ui) => crate::plugins::poll::view::decorate(
            cx.list,
            ui,
            cx.topic.poll_viewer.as_ref(),
            cx.topic.archived,
            Some(&cx.topic.title),
            p,
            cooked,
        ),
        None => cooked.to_string(),
    };
    let with_polls = if cx.settings.policy {
        crate::plugins::policy::view::decorate(
            cx.list,
            &crate::plugins::policy::view::Viewer {
                can_manage: cx.staff || p["yours"] == true,
                show_not_accepted: false,
                // getRawAvatarSize(20), which avatar_sizes rounds up.
                tiny_avatar_size: cx.settings.avatar_size_24,
            },
            p,
            &with_polls,
        )
    } else {
        with_polls
    };
    let with_hashtags = crate::hashtag_decorator::decorate(
        &with_polls,
        &crate::hashtag_decorator::Icons {
            tag: cx.settings.hashtag_tag_icon.clone(),
            emojis: cx.list.settings.emojis.clone(),
            base_path: cx.list.base_path.to_string(),
        },
    );
    mention_statuses(cx, p, with_hashtags)
}

/// post-cooked-html-decorators/mentions: each mentioned user's status
/// (`mentioned_users`, serialized with enable_user_status) as
/// DUserStatusMessage in a wrapper at the end of their mentions.
fn mention_statuses(cx: &PostContext, p: &Value, cooked: String) -> String {
    let Some(users) = p["mentioned_users"].as_array() else {
        return cooked;
    };
    let mut out = cooked;
    for user in users {
        let Some(status) = user.get("status").filter(|s| s.is_object()) else {
            continue;
        };
        let wrapper = format!(
            "<span class=\"user-status-message-wrapper\">{}</span>",
            crate::users::views::status::message(
                &cx.list.settings.emojis,
                cx.list.base_path,
                status,
                false
            )
        );
        out = crate::users::views::status::in_mentions(
            &out,
            cx.list.base_path,
            s(&user["username"]),
            &wrapper,
        );
    }
    out
}

/// A regular post's main row: the avatar and the body.
pub fn main_row(cx: &PostContext, p: &Value, prev: Option<Prev>) -> String {
    let reply_tab = reply_to_tab(cx, p, prev);
    let contents_class = if reply_tab.is_empty() {
        "post__regular regular post__contents contents"
    } else {
        "post__regular regular post__contents contents post__contents--avoid-tab avoid-tab"
    };
    format!(
        "<div class=\"post__row row\">{}<div class=\"post__body topic-body clearfix\">{}<div class=\"{contents_class}\"><div class=\"cooked\"{}>{}<div class=\"cooked-selection-barrier\" aria-hidden=\"true\"><br></div></div>{}<section aria-label=\"{}\" class=\"post__menu-area post-menu-area clearfix\" role=\"group\">{}</section></div><section class=\"post__actions post-actions\">{}</section></div></div>",
        avatar(cx, p),
        meta_data(cx, p, &reply_tab),
        crate::plugins::checklist::post_model_attr(p),
        // post/cooked-html#isIgnored: a first post by someone the viewer
        // ignores shows only that.
        if p["post_number"] == 1 && cx.ignored_users.iter().any(|u| u == s(&p["username"])) {
            escape(&t(cx.list, "post.ignored"))
        } else {
            decorated_cooked(cx, p)
        },
        // The post-content-cooked-html outlet: discourse-assign's
        // assignees, then discourse-solved's accepted answers under the
        // first post.
        cx.settings
            .assign
            .as_ref()
            .map(|ui| crate::plugins::assign::view::post_assignments(cx, ui, p))
            .unwrap_or_default()
            + &match cx.settings.solved.as_ref() {
                Some(ui) if p["post_number"] == 1 => {
                    crate::plugins::solved::view::accepted_answers(
                        cx,
                        ui,
                        &cx.topic.accepted_answers,
                    ) + &crate::plugins::solved::view::shared_issue_button(cx, ui, p)
                }
                _ => String::new(),
            },
        escape(&t(cx.list, "post.controls.menu_label")),
        menu(cx, p),
        actions_summary(cx, p),
    )
}

/// post/notice: a new or returning user's first post here, or a staff
/// note.
fn notice(cx: &PostContext, p: &Value) -> String {
    let kind = s(&p["notice"]["type"]);
    if kind.is_empty() || !deleted_at(cx, p).is_null() {
        return String::new();
    }
    if kind != "custom" {
        let fresh = date(&p["created_at"])
            .is_some_and(|at| (cx.list.now - at).num_days() <= cx.settings.old_post_notice_days);
        if !fresh {
            return String::new();
        }
    }
    let username = s(&p["username"]);
    let user = display_name(cx, username, p["name"].as_str());
    let emoji = |name: &str| {
        crate::topic_list_view::emoji_unescape(
            &format!(":{name}:"),
            &cx.list.settings.emojis,
            cx.list.base_path,
        )
    };
    let body = match kind {
        "new_user" => format!(
            "{}<p>{}</p>",
            emoji("tada"),
            escape(&t_with(cx.list, "post.notice.new_user", &[("user", user)]))
        ),
        "returning_user" => {
            let when = date(&p["notice"]["last_posted_at"])
                // PostNoticeReturningUser: relativeAgeMediumSpan, no date
                .map(|at| crate::viewer_dates::relative_marker(at, "medium-span-ago"))
                .unwrap_or_default();
            format!(
                "{}{}",
                emoji("wave"),
                crate::viewer_dates::element(
                    cx.list,
                    "p",
                    "",
                    &t_with(
                        cx.list,
                        "post.notice.returning_user",
                        &[("user", user), ("time", &when)]
                    )
                )
            )
        }
        "custom" => {
            // PostNoticeCustom: the writer, for staff, linked in its span.
            let mut message = s(&p["notice"]["cooked"]).to_string();
            if let Some(user) = p["notice_created_by_user"].as_object() {
                let username = user["username"].as_str().unwrap_or_default();
                // prioritizeNameInUx
                let shown = match user["name"].as_str().filter(|n| !n.trim().is_empty()) {
                    Some(name) if !cx.settings.prioritize_username_in_ux => name,
                    _ => username,
                };
                let link = format!(
                    "<span class='custom_created_by'><a title=\"{}\"{}>{}</a></span>",
                    escape(shown),
                    user_link_attrs(cx, username, false),
                    escape(shown)
                );
                message.push(' ');
                message.push_str(&t_with(
                    cx.list,
                    "post.notice.custom_created_by",
                    &[("userLinkHTML", &link)],
                ));
            }
            format!(
                "{}<div class=\"post-notice-message\">{message}</div>",
                icon("user-shield", None)
            )
        }
        _ => return String::new(),
    };
    format!(
        "<div class=\"post__row row\"><div class=\"post-notice {}\">{body}</div></div>",
        kind.replace('_', "-")
    )
}

fn avatar(cx: &PostContext, p: &Value) -> String {
    let username = s(&p["username"]);
    let inner = if p["user_id"].is_null() || username.is_empty() {
        format!(
            "<div class=\"deleted-user-avatar\">{}</div>",
            icon("trash-can", None)
        )
    } else {
        let hidden = cx.settings.hide_user_profiles_from_public && cx.viewer.is_none();
        let (class, href) = if hidden {
            ("non-clickable main-avatar", String::new())
        } else {
            (
                "main-avatar",
                format!(" href=\"{}\"", escape(&user_path(cx, username))),
            )
        };
        format!(
            "<a class=\"{class}\" aria-hidden=\"true\" data-user-card=\"{}\"{href} tabindex=\"-1\">{}</a>",
            escape(username),
            avatar_img(
                s(&p["avatar_template"]),
                cx.settings.avatar_size_48,
                " loading=\"lazy\""
            )
        )
    };
    // After the post-avatar wrapper, in plugin load order:
    // discourse-post-voting's votes, then discourse-user-notes' icon.
    let votes = crate::plugins::post_voting::view::vote_controls(cx, p);
    let notes = match cx.settings.user_notes.as_ref() {
        Some(ui) if cx.staff && ui.avatar_placement => {
            crate::plugins::user_notes::view::post_icon(ui, cx.list.base_path, p)
        }
        _ => String::new(),
    };
    format!(
        "<div class=\"topic-avatar\"><div class=\"post-avatar\">{inner}</div>{votes}{notes}</div>"
    )
}

fn meta_data(cx: &PostContext, p: &Value, reply_tab: &str) -> String {
    let mut infos = String::new();
    let l = cx.list;
    if p["post_type"].as_i64() == Some(WHISPER) {
        infos.push_str(&format!(
            "<div class=\"post-info whisper\" title=\"{}\">{}</div>",
            escape(&t(l, "post.whisper")),
            icon("far-eye-slash", None)
        ));
    }
    if p["via_email"] == true {
        let auto = p["is_auto_generated"] == true;
        let title = escape(&t(
            l,
            if auto {
                "post.via_auto_generated_email"
            } else {
                "post.via_email"
            },
        ));
        let envelope = icon(if auto { "envelope" } else { "far-envelope" }, None);
        // PostMetaDataEmailIndicator: a button opening the incoming email
        // viewer for those who may read raw emails, else the bare icon.
        if cx.can_view_raw_email {
            infos.push_str(&format!(
                "<button aria-label=\"{}\" class=\"btn no-text btn-icon post-info via-email raw-email btn-flat\" title=\"{title}\" type=\"button\" aria-haspopup=\"dialog\">{envelope}<span aria-hidden=\"true\">&#8203;</span></button>",
                escape(&t(l, "raw_email.view")),
            ));
        } else {
            infos.push_str(&format!(
                "<span class=\"post-info via-email\" title=\"{title}\">{envelope}</span>"
            ));
        }
    }
    if p["locked"] == true {
        infos.push_str(&format!(
            "<div class=\"post-info post-locked\" title=\"{}\">{}</div>",
            escape(&t(l, "post.locked")),
            icon("lock", None)
        ));
    }
    let version = p["version"].as_i64().unwrap_or(1);
    let wiki = p["wiki"] == true;
    if version > 1 || wiki {
        infos.push_str(&edits_indicator(cx, p, version, wiki));
    }
    infos.push_str(reply_tab);
    let number = p["post_number"].as_i64().unwrap_or(0);
    let shown_at = if wiki && !p["last_wiki_edit"].is_null() {
        date(&p["last_wiki_edit"])
    } else {
        date(&p["created_at"])
    };
    infos.push_str(&crate::plugins::ai::ai_bot::view::cancel_info(cx, p));
    if let Some(at) = shown_at {
        infos.push_str(&format!(
            "<div class=\"post-info post-date\"><a{} class=\"post-date{}\" href=\"{}\" title=\"{}\"><span aria-hidden=\"true\">{}</span></a></div>",
            crate::viewer_dates::attr(l, "aria-label", &medium_marker(at, false)),
            if wiki && !p["last_wiki_edit"].is_null() {
                " last-wiki-edit"
            } else {
                ""
            },
            escape(&share_url(cx, number)),
            escape(&t(l, "post.sr_date")),
            tiny_date(cx, at)
        ));
    }
    infos.push_str(&format!(
        "<div class=\"read-state{}\" title=\"{}\">{}</div>",
        if p["read"] == true { " read" } else { "" },
        escape(&t(l, "post.unread")),
        icon("circle", None)
    ));
    format!(
        "<div class=\"topic-meta-data\">{}<div class=\"post-infos\">{infos}</div></div>",
        poster_name(cx, p)
    )
}

fn edits_indicator(cx: &PostContext, p: &Value, version: i64, wiki: bool) -> String {
    let l = cx.list;
    let updated = date(&p["updated_at"]);
    let when = updated
        .map(|at| crate::viewer_dates::long_marker(l, at))
        .unwrap_or_default();
    let title = if !wiki {
        t_with(l, "post.last_edited_on", &[("dateTime", &when)])
    } else if version > 1 {
        t_with(l, "post.wiki_last_edited_on", &[("dateTime", &when)])
    } else {
        t(l, "post.wiki.about")
    };
    // historyHeat: in units of 50 minutes, as core computes them.
    let heat = updated.and_then(|at| {
        let minutes = (l.now - at).num_minutes() as f64;
        let units = minutes / 50.0;
        if units < 12.0 {
            Some("heatmap-high")
        } else if units < 24.0 {
            Some("heatmap-med")
        } else if units < 48.0 {
            Some("heatmap-low")
        } else {
            None
        }
    });
    let mut class = if version > 1 {
        String::from("btn btn-icon-text btn-flat")
    } else {
        String::from("btn no-text btn-icon btn-flat")
    };
    if let Some(h) = heat {
        class.push(' ');
        class.push_str(h);
    }
    if wiki {
        class.push_str(" wiki");
    }
    let label = if version > 1 {
        format!("<span class=\"d-button-label\">{}</span>", version - 1)
    } else {
        "<span aria-hidden=\"true\">&#8203;</span>".to_string()
    };
    format!(
        "<div class=\"post-info edits\"><button class=\"{class}\" aria-label=\"{}\"{} type=\"button\">{}{label}</button></div>",
        escape(&t(l, "post.edit_history")),
        crate::viewer_dates::attr(l, "title", &title),
        icon(if wiki { "far-pen-to-square" } else { "pencil" }, None)
    )
}

/// post/meta-data/reply-to-tab: who this replies to, unless that post is
/// right above it.
fn reply_to_tab(cx: &PostContext, p: &Value, prev: Option<Prev>) -> String {
    let to = &p["reply_to_user"];
    let Some(username) = to["username"].as_str().filter(|u| !u.is_empty()) else {
        return String::new();
    };
    let directly_below =
        prev.is_some_and(|prev| p["reply_to_post_number"].as_i64() == Some(prev.post_number));
    if directly_below && cx.settings.suppress_reply_directly_above {
        return String::new();
    }
    let name = display_name(cx, username, to["name"].as_str());
    format!(
        "<a class=\"reply-to-tab\" href=\"\" role=\"button\" title=\"{}\">{}{}<span>{}</span></a>",
        escape(&t(cx.list, "post.in_reply_to")),
        icon("share", None),
        avatar_img(
            s(&to["avatar_template"]),
            cx.settings.avatar_size_24,
            &format!(" title=\"{}\"", escape(name))
        ),
        escape(name)
    )
}

fn poster_name(cx: &PostContext, p: &Value) -> String {
    let username = s(&p["username"]);
    if p["user_id"].is_null() || username.is_empty() {
        return String::new();
    }
    let post_name = p["name"].as_str();
    let name = display_name(cx, username, post_name);
    let name_first = post_name == Some(name);
    let mut classes = vec![if name_first { "full-name" } else { "username" }];
    let flag = |key: &str| p[key] == true;
    if flag("admin") || flag("moderator") {
        classes.push("staff");
    }
    if flag("admin") {
        classes.push("admin");
    }
    if flag("moderator") {
        classes.push("moderator");
    }
    if flag("group_moderator") {
        classes.push("category-moderator");
    }
    if flag("new_user") {
        classes.push("new-user");
    }
    let group = p["primary_group_name"].as_str().filter(|g| !g.is_empty());
    let group_class = group.map(|g| format!("group--{g}"));
    if let Some(g) = &group_class {
        classes.push(g);
    }
    let glyph = if flag("moderator") || flag("group_moderator") {
        format!(
            "<span class=\"svg-icon-title\" title=\"{}\">{}</span>",
            escape(&t(cx.list, "user.moderator_tooltip")),
            icon("shield-halved", None)
        )
    } else {
        String::new()
    };
    let mut out = format!(
        "<div class=\"names trigger-user-card\"><span class=\"first {}\"><a{}>{}{glyph}</a></span>",
        classes.join(" "),
        user_link_attrs(cx, username, false).replacen(
            &format!(
                " aria-label=\"{}\"",
                escape(&t_with(
                    cx.list,
                    "user.profile_possessive",
                    &[("username", username)]
                ))
            ),
            &format!(
                " aria-label=\"{}\"",
                escape(&t_with(
                    cx.list,
                    "user.profile_possessive",
                    &[("username", name)]
                ))
            ),
            1
        ),
        escape(name)
    );
    // The other name, unless they read alike.
    if let Some(full) = post_name.filter(|n| !n.trim().is_empty())
        && cx.settings.display_name_on_posts
    {
        let normalize = |s: &str| {
            s.to_lowercase()
                .chars()
                .filter(|c| !c.is_whitespace() && !matches!(c, '.' | '_' | '-'))
                .collect::<String>()
        };
        if normalize(full) != normalize(username) {
            let (class, other) = if name_first {
                ("username", username)
            } else {
                ("full-name", full)
            };
            out.push_str(&format!(
                "<span class=\"second {class}\"><a{}>{}</a></span>",
                user_link_attrs(cx, username, true),
                escape(other)
            ));
        }
    }
    if let Some(title) = p["user_title"].as_str().filter(|t| !t.is_empty()) {
        let title_class: String = title
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("-");
        let is_group_title = flag("title_is_group") && group.is_some();
        let mut class = format!("user-title user-title--{title_class}");
        if is_group_title && let Some(g) = group {
            class.push_str(&format!(" user-title--{}", g.to_lowercase()));
        }
        let content = match group {
            Some(g) if is_group_title => format!(
                "<a class=\"user-group trigger-group-card\" data-group-card=\"{g}\" href=\"{}/g/{g}\">{}</a>",
                cx.list.base_path,
                escape(title)
            ),
            _ => escape(title),
        };
        out.push_str(&format!("<span class=\"{class}\">{content}</span>"));
    }
    // shouldShowUserStatus: the poster's status (user_status, which the
    // serializer sends only with enable_user_status).
    if let Some(status) = p.get("user_status").filter(|s| s.is_object()) {
        out.push_str(&format!(
            "<span class=\"user-status-message-wrap\">{}</span>",
            crate::users::views::status::message(
                &cx.list.settings.emojis,
                cx.list.base_path,
                status,
                false
            )
        ));
    }
    // The plugins' poster icons (addPosterIcon): before the names in the
    // mobile view, after them on a desktop.
    if let Some(ui) = &cx.settings.cakeday {
        let icons = crate::plugins::cakeday::view::poster_icons(ui, cx.list, p, cx.viewer);
        if crate::mobile::mobile_view() {
            let opening = "<div class=\"names trigger-user-card\">";
            out.insert_str(opening.len(), &icons);
        } else {
            out.push_str(&icons);
        }
    }
    // discourse-ai's, in the poster name outlet's place.
    let opening = "<div class=\"names trigger-user-card\">".len();
    if let Some(flair) = crate::plugins::ai::ai_bot::view::flair(cx, p, &out[opening..]) {
        out.truncate(opening);
        out.push_str(&flair);
    }
    // discourse-user-notes' icon by the name: before it on the mobile
    // view, after it on the desktop's. Its connector wraps the poster
    // name outlet, so it lands outside the poster icons on either side.
    if cx.staff
        && let Some(ui) = cx
            .settings
            .user_notes
            .as_ref()
            .filter(|ui| !ui.avatar_placement)
    {
        let notes = crate::plugins::user_notes::view::post_icon(ui, cx.list.base_path, p);
        if crate::mobile::mobile_view() {
            let open = "<div class=\"names trigger-user-card\">";
            out.insert_str(open.len(), &notes);
        } else {
            out.push_str(&notes);
        }
    }
    out.push_str("</div>");
    out
}

/// post/menu.gjs: the `post_menu` buttons in order, show more before the
/// last. While collapsed, the `post_menu_hidden_items` the post would
/// draw hide behind show more when there are two or more (counting the
/// configured ones first, as availableCollapsedButtons does). The read
/// indicator, share, admin and translation buttons are not drawn; admin
/// still counts toward collapsing for those who would see it.
fn menu(cx: &PostContext, p: &Value) -> String {
    let member = cx.viewer.is_some();
    let can_edit = member && p["can_edit"] == true;
    let wiki = p["wiki"] == true && can_edit;
    let mut configured: Vec<&str> = cx
        .settings
        .post_menu
        .iter()
        .map(|key| match (wiki, key.as_str()) {
            (true, "edit") => "reply",
            (true, "reply") => "edit",
            (_, key) => key,
        })
        .collect();
    if !configured.is_empty() && !configured.contains(&"showMore") {
        configured.insert(configured.len() - 1, "showMore");
    }
    // discourse-solved's button: first, or when it collapses, among the
    // collapsed ones (after the second-to-last hidden item, before the
    // last).
    let solved = cx
        .settings
        .solved
        .as_ref()
        .and_then(|ui| crate::plugins::solved::view::button(cx, ui, p));
    if let Some(button) = solved.as_ref() {
        let at = if button.collapsed {
            cx.settings
                .post_menu_hidden_items
                .last()
                .and_then(|last| configured.iter().position(|k| k == last))
                .unwrap_or(configured.len().saturating_sub(1))
        } else {
            0
        };
        configured.insert(at, "solved");
    }
    // discourse-assign's button, placed the same way (first when the post
    // is assigned to the viewer); its transformer runs before solved's.
    let assign = cx
        .settings
        .assign
        .as_ref()
        .and_then(|_| crate::plugins::assign::view::menu_button(cx, p));
    if let Some((_, collapsed)) = assign.as_ref() {
        let at = if *collapsed {
            cx.settings
                .post_menu_hidden_items
                .last()
                .and_then(|last| configured.iter().position(|k| k == last))
                .unwrap_or(configured.len().saturating_sub(1))
        } else {
            0
        };
        configured.insert(at, "assign");
    }
    if let Some(ui) = cx.settings.post_voting.as_ref() {
        crate::plugins::post_voting::view::menu_keys(ui, p, &mut configured);
    }
    let bookmarked = !p["bookmark_id"].is_null() || p["bookmarked"] == true;
    let hidden_items: Vec<&str> = cx
        .settings
        .post_menu_hidden_items
        .iter()
        .map(String::as_str)
        .filter(|k| !(bookmarked && *k == "bookmark"))
        .collect();

    // Each configured button: whether it collapses (EditButton.hidden is
    // false for one's own editable post and wikis), and its HTML when it
    // renders.
    let reactions =
        cx.settings
            .reactions
            .as_ref()
            .map(|ui| crate::plugins::reactions::view::PostReactions {
                list: cx.list,
                ui,
                post: p,
                member,
                topic_archived: cx.topic.archived,
                topic_closed: cx.topic.closed,
                avatar_size: cx.settings.avatar_size_24,
            });
    let mut buttons: Vec<(&str, bool, Option<String>)> = Vec::new();
    for key in &configured {
        let hideable = if *key == "solved" {
            solved.as_ref().is_some_and(|b| b.collapsed)
        } else if *key == "assign" {
            assign.as_ref().is_some_and(|(_, collapsed)| *collapsed)
        } else {
            hidden_items.contains(key)
                && !(*key == "edit" && (wiki || (can_edit && p["yours"] == true)))
                // A post in review keeps its flag button (and count) out.
                && !(*key == "flag" && reviewable_id(p).is_some())
        };
        let html = match *key {
            "like" => match reactions.as_ref() {
                // discourse-reactions' button in the like button's place.
                Some(r) => {
                    let (count, show_like) = like_state(cx, p);
                    Some(r.button(show_like, count)).filter(|h| !h.is_empty())
                }
                None => Some(like_button(cx, p)).filter(|h| !h.is_empty()),
            },
            "copyLink" => Some(button(
                "btn no-text btn-icon post-action-menu__copy-link btn-flat",
                &t(cx.list, "post.controls.copy_title"),
                &t(cx.list, "post.controls.copy_title"),
                "link",
                &format!(" data-share-url=\"{}\"", escape(&share_url(cx, number(p)))),
            )),
            // PostMenuShareButton: ShareTopic for the post (topic.js).
            "share" => Some(button(
                "btn no-text btn-icon post-action-menu__share share btn-flat",
                &t(cx.list, "post.controls.share"),
                &t(cx.list, "post.controls.share"),
                "d-post-share",
                "",
            )),
            // PostMenuFlagButton.shouldRender: the post's reviewable, or a
            // flag the viewer may make on a post that isn't hidden.
            "flag" => (reviewable_id(p).is_some()
                || (member && can_flag(cx, p) && p["hidden"] != true))
                .then(|| flag_button(cx, p)),
            "edit" => can_edit.then(|| {
                button(
                    "btn no-text btn-icon post-action-menu__edit edit btn-flat",
                    &t(cx.list, "post.controls.edit"),
                    &t(cx.list, "post.controls.edit"),
                    "pencil",
                    &format!(
                        " data-post-id=\"{}\" data-post-number=\"{}\"",
                        p["id"],
                        number(p)
                    ),
                )
            }),
            "bookmark" => member.then(|| bookmark_button(cx, p)),
            "delete" => delete_button(cx, p),
            "admin" => admin_button(cx, p),
            "reply" => (cx.topic.can_create_post && member).then(|| reply_button(cx, p)),
            "solved" => solved.as_ref().map(|b| b.html.clone()),
            "assign" => assign.as_ref().map(|(html, _)| html.clone()),
            "post-voting-answer" => crate::plugins::post_voting::view::answer_button(cx, p),
            _ => None,
        };
        buttons.push((key, hideable, html));
    }
    let available = buttons
        .iter()
        .filter(|(key, hideable, _)| *key != "showMore" && *hideable)
        .count();
    let collapsing = |hideable: bool, html: &Option<String>| hideable && html.is_some();
    let renderable = buttons
        .iter()
        .filter(|(_, hideable, html)| collapsing(*hideable, html))
        .count();
    let collapsed = available > 1 && renderable > 1;

    let mut actions = String::new();
    actions.push_str(&crate::plugins::ai::ai_bot::view::menu_buttons(cx, p));
    // The plugins' buttons, first.
    if let Some(html) = p["id"]
        .as_i64()
        .and_then(|id| cx.topic.plugin_menu.get(&id))
    {
        actions.push_str(html);
    }
    for (key, hideable, html) in &buttons {
        if *key == "showMore" {
            if collapsed {
                actions.push_str(&button(
                    "btn no-text btn-icon post-action-menu__show-more show-more-actions btn-flat",
                    &t(cx.list, "show_more"),
                    &t(cx.list, "show_more"),
                    "ellipsis",
                    "",
                ));
            }
            continue;
        }
        let Some(html) = html else { continue };
        if collapsed && *hideable {
            // The item hidden whole: a button, or a double button's div.
            if html.starts_with("<div ") {
                actions.push_str(&html.replacen("<div ", "<div hidden ", 1));
            } else {
                actions.push_str(&html.replacen("<button ", "<button hidden ", 1));
            }
        } else {
            actions.push_str(html);
        }
    }
    // discourse-reactions' summary: extra controls, before the buttons.
    let extra = reactions.as_ref().map(|r| r.summary()).unwrap_or_default();
    // The post admin menu's content, which static/js/topic-admin-menu.js
    // opens from the wrench (AdminPostMenu).
    let admin_menu = if buttons
        .iter()
        .any(|(key, _, html)| *key == "admin" && html.is_some())
    {
        admin_post_menu(cx, p)
    } else {
        String::new()
    };
    // The post-menu__after outlet: discourse-post-voting's comments.
    let after = cx
        .settings
        .post_voting
        .as_ref()
        .map(|ui| crate::plugins::post_voting::view::comments(cx, ui, p))
        .unwrap_or_default();
    format!(
        "<nav class=\"post-controls {}\" role=\"none\">{extra}<div class=\"actions\">{actions}</div>{admin_menu}</nav><div class=\"small-user-list  who-read\"><span aria-atomic=\"true\" aria-live=\"polite\" class=\"small-user-list-content\" role=\"list\"></span></div>{after}",
        if collapsed { "collapsed" } else { "expanded" }
    )
}

/// Post#canFlag: the topic stands and some flag type (any action but a
/// like, Site#flagTypes) can act.
fn can_flag(cx: &PostContext, p: &Value) -> bool {
    !cx.topic.deleted
        && p["actions_summary"].as_array().is_some_and(|a| {
            a.iter()
                .any(|x| x["id"].as_i64() != Some(LIKE) && x["can_act"] == true)
        })
}

/// `post.reviewable_id`, which staff's post JSON carries (0 for none).
fn reviewable_id(p: &Value) -> Option<i64> {
    p["reviewable_id"].as_i64().filter(|id| *id != 0)
}

/// post/menu/buttons/flag: the count of the post's flags for staff (its
/// reviewable, which a click opens), then the flag button, whose modal
/// static/js/flag-modal.js opens.
fn flag_button(cx: &PostContext, p: &Value) -> String {
    let count = match reviewable_id(p) {
        Some(id) => format!(
            "<button class=\"btn no-text button-count{} btn-flat\" data-reviewable-id=\"{id}\" type=\"button\"><span>{}</span></button>",
            if p["reviewable_score_pending_count"].as_i64().unwrap_or(0) > 0 {
                " has-pending"
            } else {
                ""
            },
            p["reviewable_score_count"].as_i64().unwrap_or(0)
        ),
        None => String::new(),
    };
    format!(
        "<div class=\"double-button\">{count}{}</div>",
        button(
            "btn no-text btn-icon post-action-menu__flag create-flag btn-flat",
            &t(cx.list, "post.controls.flag"),
            &t(cx.list, "post.controls.flag"),
            "flag",
            "",
        )
    )
}

/// post/menu/buttons/admin: the wrench, for who can manage topics, wiki
/// the post, edit staff notes or change post owners.
fn admin_button(cx: &PostContext, p: &Value) -> Option<String> {
    cx.viewer?;
    let m = &cx.topic.menus;
    (m.can_manage_topic
        || p["can_wiki"] == true
        || m.can_edit_staff_notes
        || m.can_change_post_owner)
        .then(|| {
            let title = t(cx.list, "post.controls.admin");
            button(
                "btn no-text btn-icon post-action-menu__admin show-post-admin-menu btn-flat",
                &title,
                &title,
                "wrench",
                "",
            )
        })
}

/// A DDropdownMenu item holding a DButton: `li_class` on the item,
/// `class` after DButton's own, a link when `href` is given.
fn dropdown_item(
    li_class: &str,
    class: &str,
    icon_name: &str,
    label: &str,
    title: Option<&str>,
    href: Option<&str>,
) -> String {
    let li = if li_class.is_empty() {
        "dropdown-menu__item".to_string()
    } else {
        format!("dropdown-menu__item {li_class}")
    };
    let class = if class.is_empty() {
        "btn btn-icon-text".to_string()
    } else {
        format!("btn btn-icon-text {class}")
    };
    let title = title
        .filter(|t| !t.is_empty())
        .map(|t| format!(" title=\"{}\"", escape(t)))
        .unwrap_or_default();
    let inner = format!(
        "{}<span class=\"d-button-label\">{}</span>",
        d_icon(icon_name, None),
        escape(label)
    );
    match href {
        Some(href) => format!(
            "<li class=\"{li}\"><a class=\"{class}\"{title} href=\"{}\">{inner}</a></li>",
            // As the DOM serializes an href: its ampersands only.
            href.replace('&', "&amp;").replace('"', "&quot;")
        ),
        None => {
            format!(
                "<li class=\"{li}\"><button class=\"{class}\"{title} type=\"button\">{inner}</button></li>"
            )
        }
    }
}

const DROPDOWN_DIVIDER: &str = "<li><hr class=\"dropdown-menu__divider\"></li>";

/// AdminPostMenu's DDropdownMenu, in a template static/js/topic-admin-menu.js
/// opens (the menu service's show, modalForMobile). Its links work and it
/// performs its buttons' actions on the post data-post describes; those
/// not ported are refused there, named.
fn admin_post_menu(cx: &PostContext, p: &Value) -> String {
    let l = cx.list;
    let m = &cx.topic.menus;
    let tr = |key: &str| t(l, key);
    let staff = cx.staff;
    let post_type = p["post_type"].as_i64();
    let mut items = String::new();
    if staff {
        // reviewUrl: the post's id as the topic, as Ember builds it.
        items.push_str(&dropdown_item(
            "",
            "btn btn-transparent moderation-history",
            "list",
            &tr("review.moderation_history"),
            None,
            Some(&format!(
                "{}/review?topic_id={}&status=all",
                l.base_path, p["id"]
            )),
        ));
    }
    if staff && post_type != Some(WHISPER) {
        let moderator_action = post_type == Some(MODERATOR_ACTION);
        items.push_str(&dropdown_item(
            "",
            if moderator_action {
                "btn btn-transparent toggle-post-type btn-success"
            } else {
                "btn btn-transparent toggle-post-type"
            },
            "shield-halved",
            &tr(if moderator_action {
                "post.controls.revert_to_regular"
            } else {
                "post.controls.convert_to_moderator"
            }),
            (!moderator_action)
                .then(|| tr("post.controls.convert_to_moderator_description"))
                .as_deref(),
            None,
        ));
    }
    if m.can_edit_staff_notes {
        let notice = !p["notice"].is_null();
        items.push_str(&dropdown_item(
            "",
            if notice {
                "btn btn-transparent change-notice btn-success"
            } else {
                "btn btn-transparent add-notice"
            },
            "user-shield",
            &tr(if notice {
                "post.controls.change_post_notice"
            } else {
                "post.controls.add_post_notice"
            }),
            Some(&tr("post.controls.add_post_notice_description")),
            None,
        ));
    }
    if staff && p["hidden"] == true {
        items.push_str(&dropdown_item(
            "",
            "btn btn-transparent unhide-post",
            "far-eye",
            &tr("post.controls.unhide"),
            None,
            None,
        ));
    }
    if m.can_change_post_owner {
        items.push_str(&dropdown_item(
            "",
            "btn btn-transparent change-owner",
            "user",
            &tr("post.controls.change_owner"),
            None,
            None,
        ));
    }
    if !p["user_id"].is_null() && staff {
        if cx.settings.enable_badges {
            items.push_str(&dropdown_item(
                "",
                "btn btn-transparent grant-badge",
                "certificate",
                &tr("post.controls.grant_badge"),
                None,
                None,
            ));
        }
        if p["locked"] == true {
            items.push_str(&dropdown_item(
                "",
                "btn btn-transparent unlock-post btn-success",
                "unlock",
                &tr("post.controls.unlock_post"),
                Some(&tr("post.controls.unlock_post_description")),
                None,
            ));
        } else {
            items.push_str(&dropdown_item(
                "",
                "btn btn-transparent lock-post",
                "lock",
                &tr("post.controls.lock_post"),
                Some(&tr("post.controls.lock_post_description")),
                None,
            ));
        }
    }
    // Post#canPermanentlyDelete
    let first = number(p) == 1;
    let deleted = !p["deleted_at"].is_null() || (first && cx.topic.deleted);
    let can_permanently_delete = deleted
        && if first {
            m.can_permanently_delete
        } else {
            p["can_permanently_delete"] == true
        };
    if can_permanently_delete {
        items.push_str(&dropdown_item(
            "",
            "btn btn-transparent permanently-delete",
            "trash-can",
            &tr("post.controls.permanently_delete"),
            None,
            None,
        ));
    }
    if m.can_manage_topic || p["can_wiki"] == true {
        if p["wiki"] == true {
            items.push_str(&dropdown_item(
                "",
                "btn btn-transparent wiki wikied btn-success",
                "far-pen-to-square",
                &tr("post.controls.unwiki"),
                None,
                None,
            ));
        } else {
            items.push_str(&dropdown_item(
                "",
                "btn btn-transparent wiki",
                "far-pen-to-square",
                &tr("post.controls.wiki"),
                Some(&tr("post.controls.wiki_description")),
                None,
            ));
        }
    }
    if first && m.can_publish_page {
        items.push_str(&dropdown_item(
            "",
            "btn btn-transparent publish-page",
            "file",
            &tr("post.controls.publish_page"),
            Some(&tr("post.controls.publish_page_description")),
            None,
        ));
    }
    if m.can_manage_topic {
        items.push_str(&dropdown_item(
            "",
            "btn btn-transparent rebuild-html",
            "rotate",
            &tr("post.controls.rebake"),
            Some(&tr("post.controls.rebake_description")),
            None,
        ));
    }
    // The plugins' buttons (addPostAdminMenuButton): discourse-user-notes'.
    if let Some(ui) = cx.settings.user_notes.as_ref().filter(|_| staff)
        && let Some((label, title)) =
            crate::plugins::user_notes::view::admin_menu_button(ui, l.i18n)
    {
        let item = dropdown_item(
            "",
            "btn btn-transparent add-user-note",
            "pen-to-square",
            &label,
            Some(&title),
            None,
        );
        // What user-notes.js opens the modal for.
        items.push_str(&item.replacen(
            "<button ",
            &format!(
                "<button data-user-notes=\"{}\" data-post-id=\"{}\" ",
                p["user_id"], p["id"]
            ),
            1,
        ));
    }
    // What topic-admin-menu.js acts on: the post's id, author (the
    // ChangeOwner modal's old user), type, wiki and staff notice (the
    // ChangePostNoticeModal's text).
    let post = serde_json::json!({
        "id": p["id"],
        "username": p["username"],
        "post_type": p["post_type"],
        "wiki": p["wiki"] == true,
        "notice": (!p["notice"].is_null()).then(|| serde_json::json!({ "raw": p["notice"]["raw"] })),
    });
    format!(
        "<template class=\"admin-post-menu-content\" data-post=\"{}\"><ul class=\"dropdown-menu\">{items}</ul></template>",
        escape(&post.to_string())
    )
}

/// What static/js/add-pm-participants.js needs for the message's
/// AddPmParticipants modal (InvitePanel), which the topic map's add
/// participant button opens: empty unless the viewer may invite to the
/// message (details.can_invite_to) or it is with discourse-ai's bot, whose
/// Invite button shows to everyone in it.
pub fn add_pm_participants_config(cx: &PostContext, view: &Value) -> String {
    let Some(username) = cx.viewer else {
        return String::new();
    };
    if view["archetype"] != "private_message"
        || (view["details"]["can_invite_to"] != true && view["is_bot_pm"] != true)
    {
        return String::new();
    }
    let l = cx.list;
    let tr = |key: &str| t(l, key);
    let can_invite_via_email = view["details"]["can_invite_via_email"] == true;
    let config = serde_json::json!({
        "topicId": cx.topic.id,
        "currentUsername": username,
        "canInviteViaEmail": can_invite_via_email,
        "approvalNotice": cx.topic.menus.invite_approval_notice,
        "strings": {
            // routes/topic.js#showInvite: the route has no isPM, so the
            // forum invite's title.
            "title": tr("user.invited.create"),
            "aiTitle": tr("discourse_ai.ai_bot.invite_ai_conversation.title"),
            "instructions": tr(if can_invite_via_email {
                "topic.invite_private.email_or_username"
            } else {
                "topic.invite_reply.discourse_connect_enabled"
            }),
            "placeholder": tr(if can_invite_via_email {
                "topic.invite_private.email_or_username_placeholder"
            } else {
                "topic.invite_reply.username_placeholder"
            }),
            "defaultHeader": tr("select_kit.default_header_text"),
            "resultsOne": tr("select_kit.results_count.one"),
            "resultsOther": tr("select_kit.results_count.other"),
            "send": tr("topic.invite_reply.action"),
            "inviting": tr("topic.inviting"),
            "error": tr("topic.invite_private.error"),
            "success": tr("topic.invite_private.success"),
            "successGroup": tr("topic.invite_private.success_group"),
            "customMessage": tr("invite.custom_message"),
            "customMessagePlaceholder": tr("invite.custom_message_placeholder"),
            "customMessageTemplate": tr("invite.custom_message_template_topic"),
            "approval": tr("invite.approval_not_required"),
        },
    });
    format!(
        "<script type=\"application/json\" id=\"add-pm-participants-config\">{}</script>",
        config.to_string().replace('<', "\\u003c")
    )
}

/// The `#select-posts-config` block static/js/select-posts.js reads: what
/// the topic controller's multi-select rules (canMergeTopic,
/// canChangeOwner, canDeleteSelected) need of the topic and the viewer,
/// and the strings of SelectedPosts, the posts' select controls and the
/// ChangeOwner and MoveToTopic modals. Empty unless the viewer may select
/// posts or change a post's owner.
pub fn select_posts_config(cx: &PostContext, view: &Value) -> String {
    let m = &cx.topic.menus;
    if cx.viewer.is_none() || !(m.multi_select || m.can_change_post_owner) {
        return String::new();
    }
    const KEYS: &[&str] = &[
        "topic.multi_select.select_post.label",
        "topic.multi_select.select_post.title",
        "topic.multi_select.selected_post.label",
        "topic.multi_select.selected_post.title",
        "topic.multi_select.select_replies.label",
        "topic.multi_select.select_replies.title",
        "topic.multi_select.select_below.label",
        "topic.multi_select.select_below.title",
        "topic.multi_select.delete",
        "topic.multi_select.cancel",
        "topic.multi_select.select_all",
        "topic.multi_select.deselect_all",
        "topic.multi_select.description.one",
        "topic.multi_select.description.other",
        "topic.move_to.action",
        "topic.move_to.title",
        "topic.move_to.error",
        "topic.split_topic.title",
        "topic.split_topic.topic_name",
        "topic.split_topic.radio_label",
        "topic.split_topic.instructions.one",
        "topic.split_topic.instructions.other",
        "topic.merge_topic.title",
        "topic.merge_topic.radio_label",
        "topic.merge_topic.instructions.one",
        "topic.merge_topic.instructions.other",
        "topic.merge_topic.chronological_order",
        "topic.move_to_new_message.title",
        "topic.move_to_new_message.message_title",
        "topic.move_to_new_message.radio_label",
        "topic.move_to_new_message.participants",
        "topic.move_to_new_message.instructions.one",
        "topic.move_to_new_message.instructions.other",
        "topic.move_to_existing_message.title",
        "topic.move_to_existing_message.radio_label",
        "topic.move_to_existing_message.instructions.one",
        "topic.move_to_existing_message.instructions.other",
        "choose_topic.none_found",
        "choose_topic.title.search",
        "choose_topic.title.placeholder",
        "choose_message.none_found",
        "choose_message.title.search",
        "choose_message.title.placeholder",
        "composer.title_placeholder",
        "categories.category",
        "tagging.tags",
        "loading",
        "generic_error_with_reason",
        "multiple_errors",
        "topic.merge_posts.action",
        "topic.change_owner.title",
        "topic.change_owner.action",
        "topic.change_owner.error",
        "topic.change_owner.placeholder",
        "topic.change_owner.instructions.one",
        "topic.change_owner.instructions.other",
        "topic.change_owner.instructions_without_old_user.one",
        "topic.change_owner.instructions_without_old_user.other",
        "post.delete.confirm.one",
        "post.delete.confirm.other",
        "post.merge.confirm.one",
        "post.merge.confirm.other",
        "saving",
        "select_kit.default_header_text",
        "select_kit.no_content",
        "select_kit.results_count.one",
        "select_kit.results_count.other",
        "select_kit.delete_item",
    ];
    let strings: serde_json::Map<String, Value> = KEYS
        .iter()
        .map(|key| (key.to_string(), Value::String(t(cx.list, key))))
        .collect();
    let config = serde_json::json!({
        "topic_id": cx.topic.id,
        "staff": cx.staff,
        "can_move_posts": view["details"]["can_move_posts"] == true,
        "can_change_post_owner": m.can_change_post_owner,
        // MoveToTopic: topic.isPrivateMessage, currentUser.admin,
        // site.can_create_tag and site.can_tag_pms.
        "private_message": view["archetype"] == "private_message",
        "admin": m.admin,
        "can_create_tag": m.can_create_tag,
        "can_tag_pms": m.can_tag_pms,
        "strings": strings,
    });
    format!(
        "<script type=\"application/json\" id=\"select-posts-config\">{}</script>",
        config.to_string().replace('<', "\\u003c")
    )
}

/// TopicAdminMenu#showAdminButton
fn shows_topic_admin_menu(cx: &PostContext, view: &Value) -> bool {
    let d = &view["details"];
    cx.viewer.is_some()
        && (cx.topic.menus.can_manage_topic
            || cx.topic.menus.can_set_topic_timer
            || d["can_archive_topic"] == true
            || d["can_close_topic"] == true
            || d["can_split_merge_topic"] == true)
}

/// TopicAdminMenu's trigger, the wrench, with `classes` (its
/// @buttonClasses) after DMenu's own; empty when the viewer has no menu.
/// static/js/topic-admin-menu.js opens the page's menu from it.
fn topic_admin_trigger(cx: &PostContext, view: &Value, classes: &str) -> String {
    if !shows_topic_admin_menu(cx, view) {
        return String::new();
    }
    format!(
        "<button aria-expanded=\"false\" class=\"btn no-text fk-d-menu__trigger topic-admin-menu-trigger btn-default btn-icon toggle-admin-menu {classes}\" data-identifier=\"topic-admin-menu\" data-trigger=\"\" type=\"button\">{}</button>",
        icon("wrench", None)
    )
}

/// TopicAdminMenu's content (DDropdownMenu), once per page in a template
/// whose data static/js/topic-admin-menu.js reads: closing, archiving,
/// listing, deleting and converting to a message work; the rest is
/// refused there, named, until ported. Empty when the viewer has no menu.
pub fn topic_admin_menu(cx: &PostContext, view: &Value) -> String {
    if !shows_topic_admin_menu(cx, view) {
        return String::new();
    }
    let l = cx.list;
    let m = &cx.topic.menus;
    let d = &view["details"];
    let tr = |key: &str| t(l, key);
    let private_message = view["archetype"] == "private_message";
    let closed = view["closed"] == true;
    let archived = view["archived"] == true;
    let visible = view["visible"] != false;
    let featured = !view["pinned_at"].is_null() || view["archetype"] == "banner";
    let can_delete = d["can_delete"] == true;
    let can_recover = d["can_recover"] == true;
    let mut items = String::new();
    if m.multi_select {
        items.push_str(&dropdown_item(
            "topic-admin-multi-select",
            "",
            "list-check",
            &tr("topic.actions.multi_select"),
            None,
            None,
        ));
    }
    let shows_delete_or_recover =
        (m.can_manage_topic || d["can_moderate_category"] == true) && (can_delete || can_recover);
    if shows_delete_or_recover {
        if can_delete {
            items.push_str(&dropdown_item(
                "topic-admin-delete",
                "popup-menu-btn-danger --danger",
                "trash-can",
                &tr("topic.actions.delete"),
                None,
                None,
            ));
        } else {
            items.push_str(&dropdown_item(
                "topic-admin-recover",
                "",
                "arrow-rotate-left",
                &tr("topic.actions.recover"),
                None,
                None,
            ));
        }
    }
    if d["can_close_topic"] == true {
        items.push_str(&dropdown_item(
            if closed {
                "topic-admin-open"
            } else {
                "topic-admin-close"
            },
            "",
            if closed {
                "topic.opened"
            } else {
                "topic.closed"
            },
            &tr(if closed {
                "topic.actions.open"
            } else {
                "topic.actions.close"
            }),
            None,
            None,
        ));
    }
    let shows_pin = d["can_pin_unpin_topic"] == true
        && !private_message
        && (visible || featured || d["can_banner_topic"] == true);
    if shows_pin {
        items.push_str(&dropdown_item(
            "topic-admin-pin",
            "",
            "thumbtack",
            &tr(if featured {
                "topic.actions.unpin"
            } else {
                "topic.actions.pin"
            }),
            None,
            None,
        ));
    }
    let shows_archive = d["can_archive_topic"] == true && !private_message;
    if shows_archive {
        items.push_str(&dropdown_item(
            "topic-admin-archive",
            "",
            "folder",
            &tr(if archived {
                "topic.actions.unarchive"
            } else {
                "topic.actions.archive"
            }),
            None,
            None,
        ));
    }
    if d["can_toggle_topic_visibility"] == true {
        items.push_str(&dropdown_item(
            "topic-admin-visible",
            "",
            if visible { "far-eye-slash" } else { "far-eye" },
            &tr(if visible {
                "topic.actions.invisible"
            } else {
                "topic.actions.visible"
            }),
            None,
            None,
        ));
    }
    if d["can_convert_topic"] == true {
        items.push_str(&dropdown_item(
            "topic-admin-convert",
            "",
            if private_message {
                "comment"
            } else {
                "envelope"
            },
            &tr(if private_message {
                "topic.actions.make_public"
            } else {
                "topic.actions.make_private"
            }),
            None,
            None,
        ));
    }
    // showTopicManagementSection and its divider.
    let shows_timer = m.can_set_topic_timer;
    if m.can_manage_topic || shows_timer {
        let shows_multi_select = m.can_manage_topic || d["can_split_merge_topic"] == true;
        if shows_multi_select
            || shows_delete_or_recover
            || d["can_close_topic"] == true
            || shows_pin
            || shows_archive
            || d["can_toggle_topic_visibility"] == true
            || d["can_convert_topic"] == true
        {
            items.push_str(DROPDOWN_DIVIDER);
        }
        if shows_timer {
            items.push_str(&dropdown_item(
                "admin-topic-timer-update",
                "",
                "far-clock",
                &tr("topic.actions.timed_update"),
                None,
                None,
            ));
        }
        if m.can_manage_topic {
            if cx.staff {
                items.push_str(&dropdown_item(
                    "topic-admin-change-timestamp",
                    "",
                    "calendar-days",
                    &tr("topic.change_timestamp.title"),
                    None,
                    None,
                ));
            }
            items.push_str(&dropdown_item(
                "topic-admin-reset-bump-date",
                "",
                "anchor",
                &tr("topic.actions.reset_bump_date"),
                None,
                None,
            ));
            items.push_str(&dropdown_item(
                "topic-admin-slow-mode",
                "",
                "hourglass-start",
                &tr("topic.actions.slow_mode"),
                None,
                None,
            ));
        }
    }
    // No bundled plugin adds buttons of its own (adminTopicMenuButtons).
    if cx.staff || m.nested_replies_toggle.is_some() {
        items.push_str(DROPDOWN_DIVIDER);
        if cx.staff {
            items.push_str(&dropdown_item(
                "topic-admin-moderation-history",
                "",
                "list",
                &tr("review.moderation_history"),
                None,
                Some(&format!(
                    "{}/review?topic_id={}&status=all",
                    l.base_path, cx.topic.id
                )),
            ));
        }
        if let Some(nested) = m.nested_replies_toggle {
            items.push_str(&dropdown_item(
                "topic-admin-nested-replies",
                "",
                "nested-thread",
                &tr(if nested {
                    "nested_replies.topic_admin_menu.disable_nested_replies"
                } else {
                    "nested_replies.topic_admin_menu.enable_nested_replies"
                }),
                None,
                None,
            ));
        }
    }
    // What the script needs: the topic's state and DeleteTopicConfirm's
    // strings, when deleting asks first.
    let mut data = serde_json::json!({
        "id": cx.topic.id,
        "closed": closed,
        "archived": archived,
        "visible": visible,
        "stayAfterDelete": m.stay_after_delete,
        // The modals' (static/js/topic-admin-modals.js).
        "pinned_at": view["pinned_at"],
        "pinned_globally": view["pinned_globally"] == true,
        "pinned_until": view["pinned_until"],
        "archetype": view["archetype"],
        "category_id": view["category_id"],
        "categoryLink": view["category_id"]
            .as_i64()
            .and_then(|id| l.categories.get(&id))
            .map(|c| crate::topic_list_view::category_badge_html(l, c, true, false))
            .unwrap_or_default(),
        "slow_mode_seconds": view["slow_mode_seconds"],
        "slow_mode_enabled_until": view["slow_mode_enabled_until"],
        "can_pin_unpin_topic": d["can_pin_unpin_topic"] == true,
        "can_banner_topic": d["can_banner_topic"] == true,
        "canManageTopic": m.can_manage_topic,
        // EditTopicTimer's.
        "can_delete": can_delete,
        "private_message": private_message,
        "category_read_restricted": view["category_id"]
            .as_i64()
            .and_then(|id| l.categories.get(&id))
            .is_some_and(|c| c.read_restricted),
        "last_posted_at": view["last_posted_at"],
        "topic_timer": view["topic_timer"],
        "strings": topic_admin_strings(l),
    });
    if let Some(views) = m.delete_confirm_views {
        data["deleteConfirm"] = serde_json::json!({
            "title": tr("topic.actions.delete"),
            "body": t_count(l, "post.controls.delete_topic_confirm_modal", views, &[]),
            "yes": tr("post.controls.delete_topic_confirm_modal_yes"),
            "no": tr("post.controls.delete_topic_confirm_modal_no"),
            "deleting": tr("deleting"),
            "error": tr("post.controls.delete_topic_error"),
        });
    }
    format!(
        "<template class=\"topic-admin-menu-template\" data-topic=\"{}\"><ul class=\"dropdown-menu\">{items}</ul></template>",
        escape(&data.to_string())
    )
}

/// The strings the topic admin menu's modals draw (FeatureTopic,
/// ChangeTimestamp, EditSlowMode, ConvertToPublicTopic, EditTopicTimer),
/// by their `js.` key; a count key as its `one` and `other` forms.
fn topic_admin_strings(l: &ListContext) -> Value {
    const KEYS: &[&str] = &[
        "topic.feature_topic.title",
        "topic.feature_topic.pin",
        "topic.feature_topic.unpin",
        "topic.feature_topic.unpin_until",
        "topic.feature_topic.pin_note",
        "topic.feature_topic.pin_until",
        "topic.feature_topic.pin_validation",
        "topic.feature_topic.not_pinned",
        "topic.feature_topic.pin_globally",
        "topic.feature_topic.unpin_globally",
        "topic.feature_topic.unpin_globally_until",
        "topic.feature_topic.global_pin_note",
        "topic.feature_topic.not_pinned_globally",
        "topic.feature_topic.make_banner",
        "topic.feature_topic.remove_banner",
        "topic.feature_topic.banner_note",
        "topic.feature_topic.no_banner_exists",
        "topic.feature_topic.banner_exists",
        "topic.feature.pin",
        "topic.feature.unpin",
        "topic.feature.pin_globally",
        "topic.feature.make_banner",
        "topic.feature.remove_banner",
        "topic.change_timestamp.title",
        "topic.change_timestamp.action",
        "topic.change_timestamp.invalid_timestamp",
        "topic.change_timestamp.error",
        "topic.change_timestamp.instructions",
        "saving",
        "generic_error",
        "topic.slow_mode_update.title",
        "topic.slow_mode_update.subtitle",
        "topic.slow_mode_update.post_once_every",
        "topic.slow_mode_update.hours",
        "topic.slow_mode_update.minutes",
        "topic.slow_mode_update.ends",
        "topic.slow_mode_update.update",
        "topic.slow_mode_update.enable",
        "topic.slow_mode_update.turn_off",
        "topic.slow_mode_update.durations.10_minutes",
        "topic.slow_mode_update.durations.15_minutes",
        "topic.slow_mode_update.durations.30_minutes",
        "topic.slow_mode_update.durations.1_hour",
        "topic.slow_mode_update.durations.2_hours",
        "topic.slow_mode_update.durations.4_hours",
        "topic.slow_mode_update.durations.8_hours",
        "topic.slow_mode_update.durations.12_hours",
        "topic.slow_mode_update.durations.24_hours",
        "topic.slow_mode_update.durations.custom",
        "topic.make_public.title",
        "topic.make_public.choose_category",
        "category.choose",
        "composer.modal_ok",
        "cancel",
        "generic_error_with_reason",
        "multiple_errors",
        "none_placeholder",
        "select_placeholder",
        "topic.topic_status_update.title",
        "topic.topic_status_update.save",
        "topic.topic_status_update.remove",
        "topic.topic_status_update.publish_to",
        "topic.topic_status_update.when",
        "topic.topic_status_update.time_frame_required",
        "topic.topic_status_update.category_required",
        "topic.topic_status_update.min_duration",
        "topic.topic_status_update.max_duration",
        "topic.topic_status_update.duration",
        "topic.publish_to_category.title",
        "topic.temp_open.title",
        "topic.auto_reopen.title",
        "topic.temp_close.title",
        "topic.auto_close.title",
        "topic.auto_close_after_last_post.title",
        "topic.auto_delete.title",
        "topic.auto_delete_after_last_post.title",
        "topic.auto_bump.title",
        "topic.auto_delete_replies.title",
        "topic.status_update_notice.auto_open",
        "topic.status_update_notice.auto_close",
        "topic.status_update_notice.auto_publish_to_category",
        "topic.status_update_notice.auto_close_after_last_post",
        "topic.status_update_notice.auto_delete_after_last_post",
        "topic.status_update_notice.auto_delete",
        "topic.status_update_notice.auto_bump",
        "topic.status_update_notice.auto_delete_replies",
    ];
    const COUNT_KEYS: &[&str] = &[
        "topic.feature_topic.already_pinned",
        "topic.feature_topic.confirm_pin_globally",
        "topic.feature_topic.already_pinned_globally",
        "form_kit.errors_summary_title",
        "topic.auto_close_immediate",
        "topic.auto_delete_immediate",
    ];
    let mut strings = serde_json::Map::new();
    for key in KEYS {
        strings.insert(key.to_string(), Value::String(t(l, key)));
    }
    for key in COUNT_KEYS {
        for form in ["one", "other"] {
            let full = format!("{key}.{form}");
            strings.insert(full.clone(), Value::String(t(l, &full)));
        }
    }
    Value::Object(strings)
}

/// TopicBookmarksMenu's grouped DMenu content (DDropdownMenu), once per
/// page in a template static/js/topic-bookmarks-menu.js opens from the
/// footer's trigger: a row per post bookmark by post number (each opening
/// TopicBookmarkPostSubmenu: jump, edit, delete), the topic's bookmark to
/// edit or delete or else Bookmark topic, and Delete all bookmarks when
/// there are several. Its data-topic carries what the script needs: the
/// bookmarks, the topic's URL, the new bookmark's saveData and the
/// strings. Empty unless the menu is drawn (a member with a post's
/// bookmark in the topic).
pub fn topic_bookmarks_menu(cx: &PostContext, view: &Value) -> String {
    if cx.viewer.is_none() {
        return String::new();
    }
    let l = cx.list;
    let all: Vec<&Value> = view["bookmarks"]
        .as_array()
        .map(|b| b.iter().collect())
        .unwrap_or_default();
    let mut posts: Vec<&Value> = all
        .iter()
        .copied()
        .filter(|b| b["bookmarkable_type"] == "Post")
        .collect();
    if posts.is_empty() {
        return String::new();
    }
    // postBookmarks: by post number (a stable sort, as Array#sort is).
    posts.sort_by_key(|b| b["post_number"].as_i64().unwrap_or(0));
    let topic_bookmark = all.iter().find(|b| b["bookmarkable_type"] == "Topic");
    let named = |b: &Value| b["name"].as_str().filter(|n| !n.is_empty()).map(escape);
    let texts = |label: &str, description: Option<String>| {
        let description = description
            .map(|d| format!("<span class=\"bookmark-menu__row-description\">{d}</span>"))
            .unwrap_or_default();
        format!(
            "<span class=\"bookmark-menu__row-texts\"><span class=\"bookmark-menu__row-label\">{}</span>{description}</span>",
            escape(label)
        )
    };
    let labelled = |class: &str, icon_name: &str, label: &str| {
        format!(
            "<button class=\"{class} btn btn-icon-text\" type=\"button\">{}<span class=\"d-button-label\">{}</span></button>",
            icon(icon_name, None),
            escape(label)
        )
    };
    let mut items = String::new();
    for b in &posts {
        let number = b["post_number"].as_i64().unwrap_or(0);
        let label = t_with(
            l,
            "bookmarks.post_bookmark",
            &[("post_number", &number.to_string())],
        );
        let name = named(b);
        items.push_str(&format!(
            "<li class=\"dropdown-menu__item bookmark-menu__row --post-bookmark{}\" data-menu-option-id=\"post-{number}\"><button aria-label=\"{}\" class=\"bookmark-menu__row-btn btn no-text btn-icon\" type=\"button\">{}{}<span class=\"d-button__suffix-icon\">{}</span></button></li>",
            if name.is_some() { " --has-name" } else { "" },
            escape(&label),
            icon("bookmark", None),
            texts(&label, name),
            icon("angle-right", None),
        ));
    }
    items.push_str(DROPDOWN_DIVIDER);
    match topic_bookmark {
        Some(b) => {
            let name = named(b);
            items.push_str(&format!(
                "<li class=\"dropdown-menu__item bookmark-menu__row --edit{}\" data-menu-option-id=\"edit-topic-bookmark\"><button class=\"bookmark-menu__row-btn btn no-text btn-icon\" type=\"button\">{}{}</button></li>",
                if name.is_some() { " --has-name" } else { "" },
                icon("pencil", None),
                texts(&t(l, "bookmarks.edit_topic_bookmark"), name),
            ));
            items.push_str(&format!(
                "<li class=\"dropdown-menu__item bookmark-menu__row --remove\" data-menu-option-id=\"delete-topic-bookmark\">{}</li>",
                labelled(
                    "bookmark-menu__row-btn --danger",
                    "trash-can",
                    &t(l, "bookmarks.delete_topic_bookmark")
                ),
            ));
        }
        None => items.push_str(&format!(
            "<li class=\"dropdown-menu__item bookmark-menu__row --bookmark-topic\" data-menu-option-id=\"bookmark-topic\">{}</li>",
            labelled(
                "bookmark-menu__row-btn",
                "bookmark",
                &t(l, "bookmarks.bookmark_topic")
            ),
        )),
    }
    // isMultipleBookmarks
    if all.len() > 1 {
        items.push_str(DROPDOWN_DIVIDER);
        items.push_str(&format!(
            "<li class=\"dropdown-menu__item bookmark-menu__row --remove\" data-menu-option-id=\"clear-all\">{}</li>",
            labelled(
                "bookmark-menu__row-btn --danger",
                "trash-can",
                &t(l, "bookmarked.delete_bookmarks")
            ),
        ));
    }
    // TopicBookmarkPostSubmenu's rows, the post's number filled in by the
    // script.
    let submenu = format!(
        "<ul class=\"dropdown-menu topic-bookmark-post-submenu\"><li class=\"dropdown-menu__item bookmark-menu__row --jump\" data-menu-option-id=\"jump\"><button class=\"bookmark-menu__row-btn btn no-text btn-icon\" type=\"button\">{}<span class=\"bookmark-menu__row-label\"></span></button></li><li class=\"dropdown-menu__item bookmark-menu__row --edit\" data-menu-option-id=\"edit\">{}</li><li class=\"dropdown-menu__item bookmark-menu__row --remove\" data-menu-option-id=\"delete\">{}</li></ul>",
        icon("arrow-right", None),
        labelled("bookmark-menu__row-btn", "pencil", &t(l, "edit")),
        labelled(
            "bookmark-menu__row-btn --danger",
            "trash-can",
            &t(l, "delete")
        ),
    );
    let bookmark = |b: &Value| {
        serde_json::json!({
            "id": b["id"],
            "bookmarkable_id": b["bookmarkable_id"],
            "bookmarkable_type": b["bookmarkable_type"],
            "post_number": b["post_number"],
            // BookmarkModal's (static/js/bookmark-modal.js).
            "name": b["name"],
            "reminder_at": b["reminder_at"],
            "auto_delete_preference": b["auto_delete_preference"],
        })
    };
    let data = serde_json::json!({
        "id": cx.topic.id,
        "url": format!("{}/t/{}/{}", l.base_path, cx.topic.slug, cx.topic.id),
        "posts": posts.iter().map(|b| bookmark(b)).collect::<Vec<_>>(),
        "topicBookmark": topic_bookmark.map(|b| bookmark(b)),
        "newBookmark": serde_json::from_str::<Value>(
            &cx.topic
                .bookmark_viewer
                .new_bookmark_vals(&serde_json::json!(cx.topic.id), "Topic"),
        )
        .unwrap_or(Value::Null),
        "strings": {
            "jumpToPost": t(l, "bookmarks.jump_to_post"),
            "bookmarked": t(l, "bookmarks.bookmarked_success"),
            "deleted": t(l, "bookmarks.deleted_bookmark_success"),
            "confirmClear": t(l, "bookmarks.confirm_clear"),
        },
    });
    format!(
        "<template class=\"topic-bookmarks-menu-template\" data-topic=\"{}\"><ul class=\"dropdown-menu\">{items}</ul>{submenu}</template>",
        escape(&data.to_string())
    )
}

/// post/menu/buttons/delete: PostMenuDeleteButton.modeFor. Deleting a
/// reply sends DELETE /posts/:id and recovering one PUT
/// /posts/:id/recover; the topic modes, the recovering modes and the
/// modal for one's own first post are not wired.
fn delete_button(cx: &PostContext, p: &Value) -> Option<String> {
    cx.viewer?;
    let first = number(p) == 1;
    let own_deleted = !p["deleted_at"].is_null();
    // Post#deleted: its own, or for the first post its topic's.
    let deleted = own_deleted || (first && cx.topic.deleted);
    let user_deleted = p["user_deleted"] == true;
    let can_recover_topic = first && (deleted || user_deleted) && cx.topic.can_recover;
    let can_delete_topic = first && !deleted && cx.topic.can_delete;
    let can_delete = p["can_delete"] == true && !own_deleted && (cx.staff || !user_deleted);
    // Post#recoverable
    let recoverable = own_deleted || user_deleted;
    let can_recover = !can_recover_topic && p["can_recover"] == true && recoverable;
    let show_flag_delete = !can_delete && p["yours"] == true && can_flag(cx, p) && !cx.staff;
    let base = cx.list.base_path;
    let id = &p["id"];
    let (recover, title, attrs) = if can_recover_topic {
        (true, "topic.actions.recover", String::new())
    } else if can_delete_topic {
        (false, "post.controls.delete_topic", String::new())
    } else if can_recover {
        (
            true,
            "post.controls.undelete",
            format!(
                " hx-put=\"{base}/posts/{id}/recover\" hx-swap=\"none\" hx-on::after-request=\"refreshPost(event, '{base}/live/post/{id}')\""
            ),
        )
    } else if can_delete {
        (
            false,
            "post.controls.delete",
            format!(
                " hx-delete=\"{base}/posts/{id}\" hx-swap=\"none\" hx-on::after-request=\"refreshPost(event, '{base}/live/post/{id}')\"{}",
                // deletePost's reply check (staff, reply_count): topic.js
                // asks before the request goes.
                if cx.staff && p["reply_count"].as_i64().unwrap_or(0) > 0 {
                    " data-has-replies"
                } else {
                    ""
                }
            ),
        )
    } else if show_flag_delete {
        (
            false,
            "post.controls.delete_topic_disallowed",
            String::new(),
        )
    } else {
        return None;
    };
    let title = t(cx.list, title);
    Some(button(
        if recover {
            "btn no-text btn-icon post-action-menu__recover recover btn-flat"
        } else {
            "btn no-text btn-icon post-action-menu__delete delete btn-flat"
        },
        &title,
        &title,
        if recover {
            "arrow-rotate-left"
        } else {
            "trash-can"
        },
        &attrs,
    ))
}

/// post/menu/buttons/reply: labelled on desktop (showLabel), an icon in
/// the mobile view.
fn reply_button(cx: &PostContext, p: &Value) -> String {
    let username = s(&p["username"]);
    let (classes, label) = if crate::mobile::mobile_view() {
        (
            "btn no-text btn-icon post-action-menu__reply reply btn-flat",
            "<span aria-hidden=\"true\">&#8203;</span>".to_string(),
        )
    } else {
        (
            "btn btn-icon-text post-action-menu__reply reply create fade-out btn-flat",
            format!(
                "<span class=\"d-button-label\">{}</span>",
                escape(&t(cx.list, "topic.reply.title"))
            ),
        )
    };
    format!(
        "<button aria-label=\"{}\" class=\"{classes}\" data-post-number=\"{}\" data-username=\"{}\" title=\"{}\" type=\"button\">{}{label}</button>",
        escape(&t_with(
            cx.list,
            "post.sr_reply_to",
            &[
                ("post_number", &number(p).to_string()),
                ("username", username)
            ]
        )),
        number(p),
        escape(username),
        escape(&t(cx.list, "post.controls.reply")),
        icon("reply", None),
    )
}

/// Post#deletedAt: the first post's is its topic's.
fn deleted_at<'a>(cx: &'a PostContext, p: &'a Value) -> &'a Value {
    if number(p) == 1 {
        &cx.topic.deleted_at
    } else {
        &p["deleted_at"]
    }
}

fn number(p: &Value) -> i64 {
    p["post_number"].as_i64().unwrap_or(0)
}

/// A DButton with an icon and no label.
pub(crate) fn button(
    class: &str,
    label: &str,
    title: &str,
    icon_name: &str,
    attrs: &str,
) -> String {
    format!(
        "<button aria-label=\"{}\" class=\"{class}\"{attrs} title=\"{}\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
        escape(label),
        escape(title),
        d_icon(icon_name, None)
    )
}

/// The post's like count, and whether its like button shows
/// (`post.showLike`).
fn like_state(cx: &PostContext, p: &Value) -> (i64, bool) {
    let like = p["actions_summary"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["id"].as_i64() == Some(LIKE)));
    let count = like.and_then(|l| l["count"].as_i64()).unwrap_or(0);
    let flag = |key: &str| like.is_some_and(|l| l[key] == true);
    let yours = p["yours"] == true;
    let show_like = cx.viewer.is_none()
        || (cx.topic.archived && !yours)
        || flag("acted")
        || flag("can_act")
        || flag("can_undo");
    (count, show_like)
}

/// post/menu/buttons/like: the like count and the toggle. A member's
/// like posts to /post_actions and comes back over the live stream.
fn like_button(cx: &PostContext, p: &Value) -> String {
    let like = p["actions_summary"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["id"].as_i64() == Some(LIKE)));
    let acted = like.is_some_and(|l| l["acted"] == true);
    let can_act = like.is_some_and(|l| l["can_act"] == true);
    let can_undo = like.is_some_and(|l| l["can_undo"] == true);
    let yours = p["yours"] == true;
    let (count, show_like) = like_state(cx, p);
    if !show_like && count == 0 {
        return String::new();
    }
    let l = cx.list;
    let count_button = if count > 0 {
        format!(
            "<button aria-expanded=\"false\" aria-haspopup=\"dialog\" aria-label=\"{}\" class=\"btn btn-flat no-text post-action-menu__like-count like-count button-count highlight-action{} {} btn-flat\" id=\"post-liked-users-list-{}\" type=\"button\">{}{count}</button>",
            escape(&t_count(l, "post.sr_post_like_count_button", count, &[])),
            if acted { " has-liked" } else { "" },
            if yours { "my-likes" } else { "regular-likes" },
            p["id"],
            if yours {
                d_icon("d-liked", None)
            } else {
                String::new()
            }
        )
    } else {
        String::new()
    };
    if !show_like {
        return format!("<div class=\"double-button\">{count_button}</div>");
    }
    let title = if acted {
        if can_undo {
            t(l, "post.controls.undo_like")
        } else {
            t(l, "post.controls.has_liked")
        }
    } else {
        t(l, "post.controls.like")
    };
    let disabled = if cx.viewer.is_none() {
        cx.topic.archived
    } else {
        !(can_act || can_undo)
    };
    let base = cx.list.base_path;
    let id = &p["id"];
    let htmx = if cx.viewer.is_none() || disabled {
        String::new()
    } else if acted {
        format!(
            " hx-delete=\"{base}/post_actions/{id}\" hx-vals='{{\"post_action_type_id\": {LIKE}}}' hx-swap=\"none\""
        )
    } else {
        format!(
            " hx-post=\"{base}/post_actions\" hx-vals='{{\"id\": {id}, \"post_action_type_id\": {LIKE}}}' hx-swap=\"none\""
        )
    };
    format!(
        "<div class=\"double-button{} post-action-menu__double-button\">{count_button}<button aria-label=\"{}\" class=\"btn no-text btn-icon post-action-menu__like toggle-like btn-icon {} btn-flat\" data-post-id=\"{id}\"{htmx} title=\"{}\" type=\"button\"{}>{}<span aria-hidden=\"true\">&#8203;</span></button></div>",
        if acted { " has-liked" } else { "" },
        escape(&title),
        if acted { "has-like" } else { "like" },
        escape(&title),
        if disabled { " disabled" } else { "" },
        d_icon(if acted { "d-liked" } else { "d-unliked" }, None)
    )
}

/// post/menu/buttons/bookmark: here a toggle (Ember's menu of reminders
/// is not ported). Nothing publishes a bookmark, so the page fetches the
/// post again after.
fn bookmark_button(cx: &PostContext, p: &Value) -> String {
    let base = cx.list.base_path;
    let id = &p["id"];
    let bookmark_id = p["bookmark_id"].as_i64();
    let reminder = !p["bookmark_reminder_at"].is_null();
    let (icon_name, title, extra, htmx) = match bookmark_id {
        Some(b) => (
            if reminder {
                "discourse-bookmark-clock"
            } else {
                "bookmark"
            },
            bookmark_title(
                cx,
                date(&p["bookmark_reminder_at"]),
                p["bookmark_name"].as_str().unwrap_or_default(),
            ),
            if reminder {
                " bookmarked with-reminder"
            } else {
                " bookmarked"
            },
            // The bookmark as BookmarkMenu and BookmarkModal edit it
            // (static/js/topic-bookmarks-menu.js).
            format!(
                " hx-delete=\"{base}/bookmarks/{b}\" data-bookmark=\"{}\"",
                escape(
                    &serde_json::json!({
                        "id": b,
                        "name": p["bookmark_name"],
                        "reminder_at": p["bookmark_reminder_at"],
                        "auto_delete_preference": p["bookmark_auto_delete_preference"],
                        "bookmarkable_id": id,
                        "bookmarkable_type": "Post",
                    })
                    .to_string()
                )
            ),
        ),
        None => (
            "far-bookmark",
            t(cx.list, "bookmarks.not_bookmarked"),
            "",
            format!(
                " hx-post=\"{base}/bookmarks\" hx-vals=\"{}\"",
                escape(&cx.topic.bookmark_viewer.new_bookmark_vals(id, "Post"))
            ),
        ),
    };
    format!(
        "<button aria-expanded=\"false\" class=\"btn no-text btn-icon fk-d-menu__trigger bookmark-menu-trigger post-action-menu__bookmark btn-flat bookmark widget-button bookmark-menu__trigger btn-icon no-text{extra}\" data-identifier=\"bookmark-menu\" data-trigger=\"\"{htmx} hx-swap=\"none\" hx-on::after-request=\"refreshPost(event, '{base}/live/post/{id}')\"{} type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
        crate::viewer_dates::attr_in(
            cx.list,
            "title",
            title.trim(),
            cx.topic.bookmark_viewer.zone
        ),
        icon(icon_name, None)
    )
}

/// BookmarkMenu's and TopicBookmarksMenu's buttonTitle for one bookmark:
/// created_with_reminder_generic with BookmarkFormData#formattedReminder
/// in the viewer's zone (a template for static/js/dates.js), else
/// created_generic, each with the bookmark's name.
fn bookmark_title(cx: &PostContext, reminder_at: Option<DateTime<Utc>>, name: &str) -> String {
    match reminder_at {
        Some(at) => t_with(
            cx.list,
            "bookmarks.created_with_reminder_generic",
            &[
                (
                    "date",
                    &crate::viewer_dates::relative_marker(at, "reminder-time"),
                ),
                ("name", name),
            ],
        ),
        None => t_with(cx.list, "bookmarks.created_generic", &[("name", name)]),
    }
}

/// post/actions-summary: the viewer's own flags, and who deleted it.
fn actions_summary(cx: &PostContext, p: &Value) -> String {
    let mut out = String::new();
    for action in p["actions_summary"].as_array().into_iter().flatten() {
        if action["acted"] != true || action["id"].as_i64() == Some(LIKE) {
            continue;
        }
        let key = match action["id"].as_i64() {
            Some(3) => "post.actions.by_you.off_topic",
            Some(4) => "post.actions.by_you.inappropriate",
            Some(7) => "post.actions.by_you.notify_moderators",
            Some(8) => "post.actions.by_you.spam",
            Some(6) => "post.actions.by_you.notify_user",
            Some(10) => "post.actions.by_you.illegal",
            _ => continue,
        };
        out.push_str(&format!(
            "<div class=\"post-action\">{}</div><div class=\"clearfix\"></div>",
            escape(&t(cx.list, key))
        ));
    }
    let deleted_by = if number(p) == 1 {
        &cx.topic.deleted_by
    } else {
        &p["deleted_by"]
    };
    if let (Some(at), Some(by)) = (date(deleted_at(cx, p)), deleted_by["username"].as_str()) {
        out.push_str(&format!(
            "<div class=\"post-action deleted-post\">{}<a{}>{}</a>{}</div>",
            icon("trash-can", None),
            user_link_attrs(cx, by, true),
            avatar_img(
                s(&deleted_by["avatar_template"]),
                cx.settings.avatar_size_24,
                &format!(" title=\"{}\"", escape(by))
            ),
            tiny_date(cx, at)
        ));
    }
    out
}

/// The icon a small action shows (post/small-action's ICONS).
fn small_action_icon(code: &str) -> &'static str {
    match code {
        "closed.enabled" | "autoclosed.enabled" => "topic.closed",
        "closed.disabled" | "autoclosed.disabled" => "topic.opened",
        "archived.enabled" => "folder",
        "archived.disabled" => "folder-open",
        "pinned.enabled" | "pinned_globally.enabled" | "banner.enabled" => "thumbtack",
        "pinned.disabled" | "pinned_globally.disabled" | "banner.disabled" => "thumbtack unpinned",
        "visible.enabled" => "far-eye",
        "visible.disabled" => "far-eye-slash",
        "split_topic" => "right-from-bracket",
        "invited_user" | "invited_group" => "circle-plus",
        "user_left" | "removed_user" | "removed_group" => "circle-minus",
        "public_topic" | "open_topic" => "comment",
        "private_topic" => "envelope",
        "autobumped" => "hand-point-right",
        _ => "exclamation",
    }
}

/// post/small-action's buttons: recover (Post#canRecover), else edit
/// (`can_edit`), then delete (Post#canDelete). topic.js wires them to the
/// topic controller's recoverPost, editPost and deletePost by the
/// article's post id. Staff deleting a post with replies get the
/// reply-ids dialog: the delete says so (`data-has-replies`) and topic.js
/// asks.
fn small_action_buttons(cx: &PostContext, p: &Value) -> String {
    if cx.viewer.is_none() {
        return String::new();
    }
    let first = number(p) == 1;
    let own_deleted = !p["deleted_at"].is_null();
    let deleted = own_deleted || (first && cx.topic.deleted);
    let user_deleted = p["user_deleted"] == true;
    let can_recover_topic = first && (deleted || user_deleted) && cx.topic.can_recover;
    let can_recover =
        !can_recover_topic && (own_deleted || user_deleted) && p["can_recover"] == true;
    let can_delete = p["can_delete"] == true && !own_deleted && (cx.staff || !user_deleted);
    let button = |class: &str, icon: &str, title: &str, attrs: &str| {
        format!(
            "<button class=\"btn no-text btn-icon btn-flat btn-small {class}\"{attrs} title=\"{}\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
            escape(&t(cx.list, title)),
            d_icon(icon, None)
        )
    };
    let mut out = String::new();
    if can_recover {
        out.push_str(&button(
            "small-action-recover",
            "arrow-rotate-left",
            "post.controls.undelete",
            "",
        ));
    } else if p["can_edit"] == true {
        out.push_str(&button(
            "small-action-edit",
            "pencil",
            "post.controls.edit",
            "",
        ));
    }
    if can_delete {
        let replies = cx.staff && p["reply_count"].as_i64().unwrap_or(0) > 0;
        out.push_str(&button(
            "btn-danger small-action-delete",
            "trash-can",
            "post.controls.delete",
            if replies { " data-has-replies" } else { "" },
        ));
    }
    out
}

/// post/small-action: an icon, the actor and what they did.
fn small_action(cx: &PostContext, p: &Value) -> String {
    let number = number(p);
    let code = s(&p["action_code"]);
    let who = s(&p["action_code_who"]);
    let username = s(&p["username"]);
    let created = date(&p["created_at"]);
    let key = format!("action_codes.{code}");
    let plain_when = created
        .map(|at| crate::viewer_dates::relative_age(cx.list, at, "medium-with-ago-and-on"))
        .unwrap_or_default();
    let at_who = if who.is_empty() {
        String::new()
    } else {
        format!("@{who}")
    };
    let heading = t_with(
        cx.list,
        &key,
        &[
            ("who", &at_who),
            (
                "when",
                &created
                    .map(|at| medium_marker(at, true))
                    .unwrap_or_default(),
            ),
            ("path", ""),
        ],
    );
    let (heading_tz, heading) = crate::viewer_dates::text(cx.list, &heading);
    let when_html = match created {
        Some(at) => format!(
            "<span class=\"relative-date\" data-time=\"{}\" data-format=\"medium-with-ago-and-on\"><span class=\"date\"{}>{}</span></span>",
            at.timestamp_millis(),
            crate::viewer_dates::long_title(cx.list, at),
            escape(&plain_when)
        ),
        None => String::new(),
    };
    let assign = cx.settings.assign.as_ref();
    let group_code = code == "invited_group"
        || code == "removed_group"
        || (assign.is_some() && crate::plugins::assign::view::is_group_code(code));
    let who_html = if who.is_empty() {
        String::new()
    } else if group_code {
        format!(
            "<a class=\"mention-group\" href=\"{}/g/{who}\">@{}</a>",
            cx.list.base_path,
            escape(who)
        )
    } else {
        format!(
            "<a class=\"mention\" href=\"{}/u/{who}\">@{}</a>",
            cx.list.base_path,
            escape(who)
        )
    };
    // The description with its placeholders as HTML: translate with
    // markers, escape, then put the markup in.
    // A link to `path` in the description (discourse-assign's post codes)
    // is markup of the translation's: put back after the escape.
    let path = match p["action_code_path"].as_str().filter(|p| !p.is_empty()) {
        Some(path) => format!("{}{path}", cx.list.base_path),
        None => format!("{}/t/{}", cx.list.base_path, cx.topic.id),
    };
    let mut desc = escape(&t_with(
        cx.list,
        &key,
        &[("who", "\u{1}"), ("when", "\u{2}"), ("path", "\u{3}")],
    ));
    let path_link = "&lt;a href&#x3D;&#x27;\u{3}&#x27;&gt;";
    if desc.contains(path_link) {
        desc = desc
            .replace(path_link, &format!("<a href='{}'>", escape(&path)))
            .replace("&lt;/a&gt;", "</a>");
    }
    let desc = desc
        .replace('\u{3}', "")
        .replace('\u{1}', &who_html)
        .replace('\u{2}', &when_html);
    let title = display_name(cx, username, p["name"].as_str());
    let title = p["user_title"]
        .as_str()
        .filter(|t| !t.is_empty())
        .unwrap_or(title);
    let custom = s(&p["cooked"]);
    let custom = if custom.is_empty() {
        String::new()
    } else {
        format!(
            "<div class=\"small-action-custom-message\"><div class=\"cooked\">{custom}<div class=\"cooked-selection-barrier\" aria-hidden=\"true\"><br></div></div></div>"
        )
    };
    let buttons = small_action_buttons(cx, p);
    // addPostSmallActionClassesCallback: discourse-assign's.
    let assign_class = assign
        .map(|ui| crate::plugins::assign::view::small_action_class(ui, code))
        .unwrap_or("");
    format!(
        "<div data-post-number=\"{number}\"><h2 aria-hidden=\"false\" class=\"sr-only\" id=\"post-heading-{number}\"{heading_tz}>{heading}</h2><article aria-labelledby=\"post-heading-{number}\" class=\"small-action onscreen-post{}{assign_class}\" data-post-id=\"{}\" data-user-id=\"{}\" id=\"post_{number}\"><div class=\"topic-avatar\">{}</div><div class=\"small-action-desc\"><div class=\"small-action-contents\"><a{}>{}</a><p aria-hidden=\"true\">{desc}</p></div><div class=\"small-action-buttons\">{buttons}</div>{custom}</div></article></div>",
        if p["deleted_at"].is_null() {
            ""
        } else {
            " deleted"
        },
        p["id"],
        p["user_id"]
            .as_i64()
            .map(|i| i.to_string())
            .unwrap_or_default(),
        d_icon(
            assign
                .and_then(|_| crate::plugins::assign::view::small_action_icon(code))
                .unwrap_or_else(|| small_action_icon(code)),
            None
        ),
        user_link_attrs(cx, username, false),
        avatar_img(
            s(&p["avatar_template"]),
            cx.settings.avatar_size_24,
            &format!(" title=\"{}\"", escape(title))
        ),
    )
}

/// `number()` (lib/formatter): 1.2k, 345k, 1.2M; past `max` it shows
/// `max+`.
fn d_number(n: i64, max: Option<i64>) -> String {
    if let Some(max) = max
        && n > max
    {
        return format!("{max}+");
    }
    let n = n as f64;
    if n > 999_999.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n > 99_999.0 {
        format!("{}k", (n / 1000.0).floor())
    } else if n > 999.0 {
        format!("{:.1}k", n / 1000.0)
    } else {
        format!("{}", n.round())
    }
}

/// A topic-map stat: the number and its label.
fn stat_body(cx: &PostContext, n: i64, max: Option<i64>, key: &str) -> String {
    format!(
        "<span class=\"number\">{}</span> <span class=\"topic-map__stat-label\">{}</span>",
        d_number(n, max),
        escape(&t_count(cx.list, key, n, &[]))
    )
}

/// components/topic-map: the topic's views, likes, links and users, and
/// its most frequent posters. `modifier` is `--op` (in the first post) or
/// `--bottom`. The stats that open menus (likes, links, users) show as
/// plain stats, as Ember shows likes where search is off; the views
/// count keeps its trigger's markup.
pub fn topic_map(cx: &PostContext, view: &Value, modifier: &str) -> String {
    let n = |key: &str| view[key].as_i64().unwrap_or(0);
    let posts_count = n("posts_count");
    let links = view["details"]["links"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0) as i64;
    let has_likes = n("like_count") > 5 && posts_count > 3;
    let has_users = n("participant_count") > 5;
    let has_links = links > 0;
    let has_summary = view["has_summary"] == true;
    let mut stats_class = String::from("topic-map__stats");
    if !has_summary && !has_likes && !has_users && !has_links {
        stats_class.push_str(" --single-stat");
    }
    if has_likes && has_users && has_links {
        stats_class.push_str(" --many-stats");
    }
    let views = n("views").max(1);
    let mut stats = format!(
        "<button aria-expanded=\"false\" class=\"btn no-text fk-d-menu__trigger topic-map__views-trigger\" data-identifier=\"topic-map__views\" data-trigger=\"\" type=\"button\">{}</button>",
        stat_body(cx, views, None, "views_lowercase")
    );
    if has_likes {
        stats.push_str(&format!(
            "<div class=\"topic-map__stat topic-map__likes\">{}</div>",
            stat_body(cx, n("like_count"), None, "likes_lowercase")
        ));
    }
    if has_links {
        stats.push_str(&format!(
            "<div class=\"topic-map__stat topic-map__links\">{}</div>",
            stat_body(cx, links, Some(50), "links_lowercase")
        ));
    }
    if has_users {
        stats.push_str(&format!(
            "<div class=\"topic-map__stat topic-map__users\">{}</div>",
            stat_body(cx, n("participant_count"), None, "users_lowercase")
        ));
    }
    let participants = view["details"]["participants"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    // shouldShowParticipants: not in the mobile view.
    if posts_count >= 3 && participants.len() >= 2 && !crate::mobile::mobile_view() {
        stats.push_str("<div class=\"topic-map__users-list --users-summary\">");
        for p in participants.iter().take(5) {
            let username = s(&p["username"]);
            let group = p["primary_group_name"]
                .as_str()
                .filter(|g| !g.is_empty())
                .map(|g| format!("group-{g}"))
                .unwrap_or_default();
            let title = p["name"]
                .as_str()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(username);
            let count = p["post_count"].as_i64().unwrap_or(0);
            stats.push_str(&format!(
                "<div class=\"{group}\"><a class=\"{}poster trigger-user-card\" title=\"{}\"{}>{}{}</a></div>",
                if cx.settings.hide_user_profiles_from_public && cx.viewer.is_none() {
                    "non-clickable "
                } else {
                    ""
                },
                escape(username),
                user_link_attrs(cx, username, false).replacen(" class=\"non-clickable\"", "", 1),
                avatar_img(
                    s(&p["avatar_template"]),
                    cx.settings.avatar_size_48,
                    &format!(" title=\"{}\"", escape(title))
                ),
                if count > 1 {
                    format!("<span class=\"post-count\">{count}</span>")
                } else {
                    String::new()
                }
            ));
        }
        stats.push_str("</div>");
    }
    // The topic-map-participants-after outlet.
    if view["is_bot_pm"] == true {
        stats.push_str(&crate::plugins::ai::ai_bot::view::conversation_invite(
            cx, view,
        ));
    }
    // The estimated read time, past three minutes.
    let read_minutes = ((n("word_count") as f64 / cx.settings.read_time_word_count.max(1) as f64)
        .max(posts_count as f64 * 4.0 / 60.0))
    .ceil() as i64;
    let buttons = if read_minutes > 3 {
        format!(
            "<div class=\"estimated-read-time\"><span> {} </span><span> {read_minutes} {} </span></div>",
            escape(&t(cx.list, "topic_map.read")),
            escape(&t(cx.list, "topic_map.minutes"))
        )
    } else {
        String::new()
    };
    stats.push_str(&format!(
        "<div class=\"topic-map__buttons\">{buttons}</div>"
    ));
    let class = if modifier == "--op" {
        "post__topic-map topic-map --op"
    } else {
        "topic-map --bottom"
    };
    // showPMMap: a message's participants under its summary.
    let pm_map = if view["archetype"] == "private_message" {
        // What topic.js's remove buttons need: the topic, and for removing
        // oneself the question first and one's messages after.
        let messages = cx
            .viewer
            .map(|v| format!("{}/u/{}/messages", cx.list.base_path, v.to_lowercase()))
            .unwrap_or_default();
        format!(
            "<section class=\"topic-map__private-message-map\" data-topic-url=\"{}/t/{}\" data-messages-url=\"{}\" data-remove-self-confirm=\"{}\">{}</section>",
            cx.list.base_path,
            cx.topic.id,
            escape(&messages),
            escape(&t(cx.list, "post.controls.remove_yourself_from_pm")),
            private_message_map(cx, view)
        )
    } else {
        String::new()
    };
    format!(
        "<div class=\"{class}\"><section class=\"topic-map__contents\"><div class=\"{stats_class}\">{stats}</div></section>{pm_map}</div>"
    )
}

/// PrivateMessageMap (components/topic-map/private-message-map.gjs): the
/// message's groups, then its users, each with a remove button for who
/// may remove them (can_remove_allowed_users, or the viewer themself:
/// can_remove_self_id), then the add participant button for who may
/// invite (can_invite_to). static/js/topic.js runs the buttons from their
/// data attributes.
fn private_message_map(cx: &PostContext, view: &Value) -> String {
    let base = cx.list.base_path;
    let details = &view["details"];
    let empty = Vec::new();
    let groups = details["allowed_groups"].as_array().unwrap_or(&empty);
    let users = details["allowed_users"].as_array().unwrap_or(&empty);
    let can_remove_allowed_users = details["can_remove_allowed_users"] == true;
    let can_remove_self_id = details["can_remove_self_id"].as_i64();
    let remove = |data: String| {
        format!(
            "<button class=\"btn no-text btn-icon btn-transparent remove-invited btn-small\"{data} type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
            icon("xmark", None)
        )
    };
    // participantsClasses
    let class = if crate::mobile::mobile_view() && groups.len() > 4 {
        "participants hide-names"
    } else {
        "participants"
    };
    let mut out = format!("<div class=\"{class}\">");
    for group in groups {
        let name = s(&group["name"]);
        out.push_str(&format!(
            "<div class=\"user group btn-default\" data-id=\"{}\"><a class=\"group-link\" href=\"{base}/g/{}\">{}<span class=\"group-name\">{}</span></a>{}</div>",
            group["id"],
            escape(name),
            icon("users", None),
            escape(name),
            if can_remove_allowed_users {
                remove(format!(" data-remove-group=\"{}\"", escape(name)))
            } else {
                String::new()
            }
        ));
    }
    for user in users {
        let username = s(&user["username"]);
        let title = user["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .unwrap_or(username);
        let current_user =
            can_remove_self_id.is_some() && user["id"].as_i64() == can_remove_self_id;
        out.push_str(&format!(
            "<div class=\"user btn-default\" data-id=\"{}\"><a class=\"user-link trigger-user-card\" title=\"{}\"{}>{}<span class=\"username\">{}</span></a>{}</div>",
            user["id"],
            escape(username),
            user_link_attrs(cx, username, false),
            avatar_img(
                s(&user["avatar_template"]),
                cx.settings.avatar_size_24,
                &format!(" title=\"{}\"", escape(title))
            ),
            escape(username),
            if can_remove_allowed_users || current_user {
                remove(format!(
                    " data-remove-user=\"{}\"{}",
                    escape(username),
                    if current_user { " data-remove-self" } else { "" }
                ))
            } else {
                String::new()
            }
        ));
    }
    if details["can_invite_to"] == true {
        // It opens AddPmParticipants (static/js/add-pm-participants.js).
        out.push_str(&format!(
            "<button class=\"btn no-text btn-icon btn-default btn-small add-participant-btn\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
            icon("plus", None)
        ));
    }
    out.push_str("</div>");
    out
}

/// Whether the first post shows the topic map (post.gjs
/// shouldShowTopicMap).
pub fn shows_op_map(view: &Value, settings: &PostSettings) -> bool {
    match view["archetype"].as_str() {
        Some("private_message") => true,
        Some("regular") => {
            view["posts_count"].as_i64().unwrap_or(0) > 1
                || settings.show_topic_map_in_topics_without_replies
        }
        _ => false,
    }
}

/// Whether the bottom topic map shows (showBottomTopicMap), with every
/// post of the topic on the page.
pub fn shows_bottom_map(view: &Value, settings: &PostSettings) -> bool {
    let posts = view["post_stream"]["posts"].as_array();
    let regular = posts
        .map(|p| {
            p.iter()
                .filter(|p| p["post_type"].as_i64() != Some(SMALL_ACTION))
                .count()
        })
        .unwrap_or(0);
    let loaded = posts.map(Vec::len).unwrap_or(0);
    let stream = view["post_stream"]["stream"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);
    // The client means to require 200 words, but tests `isTesting` without
    // calling it, so the minimum never applies.
    settings.show_bottom_topic_map && regular > 3 && loaded >= stream
}

/// The docked timeline (components/topic-timeline) as it first renders,
/// at the first post; static/js/topic.js moves it as the page scrolls.
/// The stream's post ids and the timeline lookup ride along for that.
/// discourse-solved's topic-navigation outlet (NoAnswer): for the topic's
/// author, a week on without an answer while others' replies could be
/// one, the popup asking them to mark it (TopicNavigationPopup), shown
/// by static/js/discourse-solved.js unless dismissed within the week.
fn no_answer(cx: &PostContext, view: &Value) -> String {
    if cx.settings.solved.is_none() {
        return String::new();
    }
    let week_old =
        date(&view["created_at"]).is_some_and(|at| cx.list.now - at > chrono::Duration::days(7));
    let own = cx.viewer.is_some() && cx.viewer == cx.topic.created_by_username.as_deref();
    let acceptable = view["post_stream"]["posts"]
        .as_array()
        .is_some_and(|posts| {
            posts
                .iter()
                .any(|p| p["username"].as_str() != cx.viewer && p["can_accept_answer"] == true)
        });
    let popup = if own && week_old && acceptable && cx.topic.accepted_answers.is_empty() {
        format!(
            "<div class=\"topic-navigation-popup\" data-popup-id=\"solved-notice\" data-dismiss-duration=\"604800000\" hidden><button class=\"btn no-text btn-icon close btn-flat\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button><h2>{}</h2><p>{}</p></div>",
            d_icon("xmark", None),
            escape(&t(cx.list, "solved.no_answer.title")),
            escape(&t(cx.list, "solved.no_answer.description"))
        )
    } else {
        String::new()
    };
    format!("<div class=\"topic-navigation-outlet no-answer\">{popup}</div>")
}

/// TopicNavigation's width query on desktop: below 925px the template's
/// progress bar takes the timeline's place. page.js redraws the page in
/// place when the window crosses the width.
const NARROW_TIMELINE_SCRIPT: &str = "<script>(function () {\
var template = document.currentScript.previousElementSibling;\
var nav = template.previousElementSibling;\
if (!window.matchMedia(\"(min-width: 925px)\").matches) { nav.replaceWith(template.content.cloneNode(true)); }\
template.remove();\
})();</script>";

pub fn timeline(cx: &PostContext, view: &Value) -> String {
    let base = cx.list.base_path;
    let url = format!("{base}/t/{}/{}", cx.topic.slug, cx.topic.id);
    let stream: Vec<i64> = view["post_stream"]["stream"]
        .as_array()
        .map(|s| s.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    // TopicNavigation#renderTimeline: never in the mobile view, which has
    // the progress bar.
    if crate::mobile::mobile_view() {
        return topic_progress(cx, &stream, view, &url);
    }
    // Nor in a desktop window under MIN_WIDTH_TIMELINE (925px), which the
    // server can't see: the progress bar comes along in a template, put in
    // the timeline's place before the page's scripts set them up; a window
    // crossing the width has the page redrawn in place (page.js), where
    // Ember re-renders.
    format!(
        "<div class=\"with-timeline topic-navigation\">{}{}</div><template class=\"topic-navigation-narrow\">{}</template>{NARROW_TIMELINE_SCRIPT}",
        no_answer(cx, view),
        timeline_container(cx, view, &url, &stream, false),
        topic_progress(cx, &stream, view, &url)
    )
}

/// TopicTimeline's container: docked beside the posts on desktop, or
/// (`fullscreen`) the mobile view's, which the progress bar expands into,
/// with the topic's title, tags, category and the post's excerpt above it
/// and the jump to post button below.
/// The fullscreen timeline (TopicTimeline @fullscreen) on its own, as
/// ChangeReplyTo draws it in its modal.
pub fn timeline_fullscreen(cx: &PostContext, view: &Value) -> String {
    let url = format!("{}/t/{}/{}", cx.list.base_path, cx.topic.slug, cx.topic.id);
    let stream: Vec<i64> = view["post_stream"]["stream"]
        .as_array()
        .map(|s| s.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    timeline_container(cx, view, &url, &stream, true)
}

fn timeline_container(
    cx: &PostContext,
    view: &Value,
    url: &str,
    stream: &[i64],
    fullscreen: bool,
) -> String {
    let url = url.to_string();
    let stream = stream.to_vec();
    let total = stream.len().max(1);
    // timelineDate, in the viewer's zone (crate::viewer_dates).
    let start = date(&view["created_at"])
        .map(|at| {
            crate::viewer_dates::element(
                cx.list,
                "span",
                "",
                &crate::viewer_dates::relative_marker(at, "timeline"),
            )
        })
        .unwrap_or_else(|| "<span></span>".to_string());
    let last = date(&view["last_posted_at"]).or_else(|| date(&view["created_at"]));
    // dAgeWithTooltip with addAgo and timelineDate past the relative ages;
    // the minute's redraw (updateRelativeAge) drops them, as in Ember.
    let now_date = last
        .map(|at| {
            let (tz, age) = crate::viewer_dates::text(
                cx.list,
                &crate::viewer_dates::relative_marker(at, "timeline-ago"),
            );
            format!(
                "<span class=\"relative-date\" title=\"{}\" data-time=\"{}\" data-format=\"tiny\"{tz}>{age}</span>",
                escape(&t(cx.list, "topic_entrance.jump_bottom_button_title")),
                at.timestamp_millis(),
            )
        })
        .unwrap_or_default();
    // timeline-ago for the first post: the lookup's entry for index 1.
    let days_ago = view["timeline_lookup"]
        .as_array()
        .and_then(|l| l.first())
        .and_then(|e| e[1].as_i64());
    let ago = days_ago
        .map(|d| {
            crate::viewer_dates::element(
                cx.list,
                "div",
                " class=\"timeline-ago\"",
                &format!("%{{{d}:@timeline-days-ago}}"),
            )
        })
        .unwrap_or_default();
    let mut footer = String::new();
    if fullscreen {
        // The jump to post prompt's button (its modal isn't ported).
        let jump = escape(&t(cx.list, "topic.progress.jump_prompt"));
        footer.push_str(&format!(
            "<button class=\"btn timeline-open-jump-to-post-prompt-btn jump-to-post\" title=\"{}\" type=\"button\"><span class=\"d-button-label\">{jump}</span></button>",
            escape(&t(cx.list, "topic.progress.jump_prompt_long"))
        ));
    } else {
        if cx.viewer.is_some() && cx.topic.can_create_post {
            footer.push_str(&format!(
                "<button class=\"btn no-text btn-icon btn-default create reply-to-post\" title=\"{}\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
                escape(&t(cx.list, "topic.reply.help")),
                icon("reply", None)
            ));
        }
        if cx.viewer.is_some() {
            footer.push_str(&notifications_button(cx, view, false));
        }
    }
    let controls = if cx.viewer.is_some() && !fullscreen {
        format!(
            "<div class=\"timeline-controls\">{}</div>",
            topic_admin_trigger(cx, view, "")
        )
    } else if fullscreen {
        fullscreen_title(cx, view, &url)
    } else {
        String::new()
    };
    let stream_json = serde_json::to_string(&stream).unwrap_or_default();
    // The lookup, [index, days ago] entries, for the script to label in
    // the viewer's zone.
    let lookup_json = match view["timeline_lookup"].as_array() {
        Some(lookup) => serde_json::to_string(lookup).unwrap_or_default(),
        None => "[]".to_string(),
    };
    let replies = escape(&t_with(
        cx.list,
        "topic.timeline.replies_short",
        &[("current", "1"), ("total", &total.to_string())],
    ));
    // The scroller: the fullscreen timeline draws its content before the
    // handle, and swipes rather than drags.
    let scroller = if fullscreen {
        format!(
            "<div class=\"timeline-scroller\" style=\"height: 50px\" data-pointer-drag=\"none\"><div class=\"timeline-scroller-content\"><div class=\"timeline-replies\">{replies}</div>{ago}</div><div class=\"timeline-handle\"></div></div>"
        )
    } else {
        format!(
            "<div class=\"timeline-scroller\" style=\"height: 50px\" data-pointer-drag=\"none\"><div class=\"timeline-handle\"></div><div class=\"timeline-scroller-content\"><div class=\"timeline-replies\">{replies}</div>{ago}</div></div>"
        )
    };
    format!(
        "<div class=\"timeline-container{}\" data-topic-url=\"{}\" data-chunk-size=\"{}\" data-stream=\"{}\" data-lookup=\"{}\" data-replies-format=\"{}\"><div class=\"topic-timeline\">{controls}<div class=\"timeline-scrollarea-wrapper\"><div class=\"timeline-date-wrapper\"><a class=\"start-date\" href=\"{}/1\" title=\"{}\">{}</a></div><div class=\"timeline-scrollarea\" style=\"height: 300px\"><div class=\"timeline-padding\" style=\"height: 0px\"></div>{scroller}<div class=\"timeline-padding\" style=\"height: 250px\"></div></div><div class=\"timeline-date-wrapper\"><a class=\"now-date\" href=\"{}/{}\"><span>{now_date}</span></a></div></div><div class=\"timeline-footer-controls\">{footer}</div></div></div>",
        if fullscreen {
            " timeline-fullscreen"
        } else {
            ""
        },
        escape(&url),
        view["chunk_size"].as_i64().unwrap_or(20),
        escape(&stream_json),
        escape(&lookup_json),
        escape(&t(cx.list, "topic.timeline.replies_short")),
        escape(&url),
        escape(&t(cx.list, "topic_entrance.jump_top_button_title")),
        start,
        escape(&url),
        view["highest_post_number"].as_i64().unwrap_or(1),
    )
}

/// The fullscreen timeline's title block: the topic's title, its tags (in
/// topic-header-extra, there while featured links are on), its category
/// and the excerpt of the post at the scroller, which topic.js fills from
/// /t/:id/excerpts.
fn fullscreen_title(cx: &PostContext, view: &Value, url: &str) -> String {
    let l = cx.list;
    let mut out = format!(
        "<div class=\"title\"><h2><a class=\"fancy-title\" href=\"{}/1\">{}</a></h2>",
        escape(url),
        crate::topic_list_view::emoji_unescape(
            view["fancy_title"].as_str().unwrap_or_default(),
            &l.settings.emojis,
            l.base_path
        )
    );
    let has_tags =
        cx.settings.tagging_enabled && view["tags"].as_array().is_some_and(|t| !t.is_empty());
    if cx.settings.topic_featured_link_enabled || has_tags {
        out.push_str("<div class=\"topic-header-extra\">");
        if has_tags {
            out.push_str(&format!(
                "<div class=\"list-tags\">{}</div>",
                crate::topic_list_view::tags_html(l, view, "", &[])
            ));
        }
        out.push_str(&crate::topic_list_view::featured_link(l, view));
        out.push_str("</div>");
    }
    if view["archetype"] != "private_message"
        && let Some(category) = view["category_id"]
            .as_i64()
            .and_then(|id| l.categories.get(&id))
    {
        out.push_str("<div class=\"topic-category\">");
        if let Some(parent) = category.parent_id.and_then(|id| l.categories.get(&id)) {
            out.push_str(&crate::topic_list_view::category_badge(l, parent));
        }
        out.push_str(&crate::topic_list_view::category_badge(l, category));
        out.push_str("</div>");
    }
    out.push_str("</div>");
    out
}

/// TopicProgress: the reader's post and the topic's count (always both
/// since Discourse 0b38dbfd731 dropped short_progress_text_threshold), its bar
/// filled as far as they have scrolled (topic.js keeps both current, and
/// shows the back button while the reader is above their last read post:
/// showBackButton). A tap expands it into the fullscreen timeline, from
/// the template beside it.
fn topic_progress(cx: &PostContext, stream: &[i64], view: &Value, url: &str) -> String {
    let title = escape(&t(cx.list, "topic.progress.title"));
    let back = match (
        view["last_read_post_id"].as_i64(),
        view["last_read_post_number"].as_i64(),
    ) {
        (Some(id), Some(number)) => format!(
            " data-last-read-id=\"{id}\" data-last-read-number=\"{number}\" data-back-label=\"{}\"",
            escape(&t(cx.list, "topic.timeline.back"))
        ),
        _ => String::new(),
    };
    // TopicProgress yields the admin menu before its bar.
    let admin = topic_admin_trigger(cx, view, "");
    format!(
        "<div class=\"with-topic-progress topic-navigation\">{}<div id=\"topic-progress-wrapper\">{admin}<nav aria-label=\"{title}\" id=\"topic-progress\" style=\"--progress-bg-width: 0%\" title=\"{title}\" data-stream=\"{}\"{back}><div class=\"nums\"><span>1</span><span>/</span><span>{}</span></div><div class=\"bg\"></div></nav></div><template class=\"topic-timeline-fullscreen\">{}</template></div>",
        no_answer(cx, view),
        escape(&serde_json::to_string(stream).unwrap_or_default()),
        stream.len(),
        timeline_container(cx, view, url, stream, true)
    )
}

/// SlowModeInfo (components/slow-mode-info.gjs) under the posts, before
/// TopicTimerInfo: the wait between posts of an open topic in slow mode,
/// and for who may manage topics (canManageTopic) the button that turns
/// it off (static/js/topic-admin-menu.js). Empty as Ember leaves it. The
/// heading only: since 7548e51bbc7 Ember adds a detail line, a member's
/// cooldown, the groups that may reply and an edit button, not ported.
pub fn slow_mode_info(cx: &PostContext, view: &Value) -> String {
    let l = cx.list;
    let seconds = view["slow_mode_seconds"].as_i64().unwrap_or(0);
    if seconds <= 0 || view["closed"] == true {
        return String::new();
    }
    let notice = t_with(
        l,
        "topic.slow_mode_notice.heading",
        &[("duration", &slow_mode_interval(l, seconds))],
    );
    let remove = if cx.topic.menus.can_manage_topic {
        format!(
            "<button class=\"btn no-text btn-icon slow-mode-remove\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
            d_icon("trash-can", None)
        )
    } else {
        String::new()
    };
    format!(
        "<div class=\"topic-status-info\"><h3 class=\"slow-mode-heading\"><span>{} {}</span>{remove}</h3></div>",
        d_icon("hourglass-start", None),
        escape(&notice)
    )
}

/// helpers/slow-mode's intervalTextFromSeconds: whole hours, whole minutes
/// or both in words, anything else as moment's humanize.
fn slow_mode_interval(l: &ListContext, seconds: i64) -> String {
    let (hours, minutes, rest) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    match (hours, minutes, rest) {
        (h, 0, 0) if h > 0 => t_count(l, "topic.slow_mode_notice.units.hour", h, &[]),
        (0, m, 0) if m > 0 => t_count(l, "topic.slow_mode_notice.units.minute", m, &[]),
        (h, m, 0) if h > 0 && m > 0 => t_with(
            l,
            "topic.slow_mode_notice.units.hours_and_minutes",
            &[
                (
                    "hours",
                    &t_count(l, "topic.slow_mode_notice.units.hours_label", h, &[]),
                ),
                (
                    "minutes",
                    &t_count(l, "topic.slow_mode_notice.units.minutes_label", m, &[]),
                ),
            ],
        ),
        _ => crate::viewer_dates::humanize_seconds(seconds),
    }
}

/// The viewer's own queued posts under the posts (templates/topic.gjs's
/// `pending-posts`, from TopicPendingPostSerializer): each awaiting
/// approval with its age, the viewer's avatar and name
/// (ReviewableCreatedBy, ReviewableCreatedByName), the raw cooked
/// (DCookText; `cooked` is the raws cooked, in order) and deletePending's
/// button (static/js/topic.js). Empty as Ember leaves it without any.
pub fn pending_posts(
    cx: &PostContext,
    view: &Value,
    cooked: &[String],
    avatar_url: &str,
) -> String {
    let l = cx.list;
    let (Some(username), Some(pending)) = (cx.viewer, view["pending_posts"].as_array()) else {
        return String::new();
    };
    if pending.is_empty() {
        return String::new();
    }
    let attrs = user_link_attrs(cx, username, false);
    let avatar = avatar_img(avatar_url, 48, &format!(" title=\"{}\"", escape(username)));
    let mut out = String::from("<div class=\"pending-posts\">");
    for (i, p) in pending.iter().enumerate() {
        let age = date(&p["created_at"])
            .map(|at| crate::viewer_dates::tiny_span(l, at))
            .unwrap_or_default();
        out.push_str(&format!(
            "<div class=\"reviewable-item\" data-reviewable-id=\"{}\"><div class=\"reviewable-meta-data\"><span class=\"reviewable-type\">{}</span><span class=\"created-at\">{age}</span></div><div class=\"post-contents-wrapper\"><div class=\"created-by\"><a{attrs}>{avatar}</a></div><div class=\"post-contents\"><div class=\"names\"><span class=\"username\"><a{attrs}>{}</a></span></div><div class=\"post-body\"><div>{}</div></div></div></div><div class=\"reviewable-actions\"><button class=\"btn btn-icon-text btn-danger\" type=\"button\">{}<span class=\"d-button-label\">{}</span></button></div></div>",
            p["id"].as_i64().unwrap_or(0),
            escape(&t(l, "review.awaiting_approval")),
            escape(username),
            cooked.get(i).map(String::as_str).unwrap_or(""),
            d_icon("trash-can", None),
            escape(&t(l, "review.delete")),
        ));
    }
    out.push_str("</div>");
    out
}

/// `has-pending-posts` under the viewer's own queued posts: how many of
/// the topic's posts wait for approval (queued_posts_count, for staff)
/// and the link to them in the review queue (the route's query, less
/// `status`, which pending is the default of).
pub fn queued_posts_notice(cx: &PostContext, view: &Value) -> String {
    let l = cx.list;
    let count = view["queued_posts_count"].as_i64().unwrap_or(0);
    if count <= 0 {
        return String::new();
    }
    // trustHTML: the count is in the translation's own <b>.
    format!(
        "<div class=\"has-pending-posts\"><div>{}</div><a href=\"{}/review?type=ReviewableQueuedPost&amp;topic_id={}\">{}</a></div>",
        t_count(l, "review.topic_has_pending", count, &[]),
        l.base_path,
        cx.topic.id,
        escape(&t(l, "review.view_pending")),
    )
}

/// TopicTimerInfo (components/topic-timer-info.gjs) under the posts: the
/// public timer's notice, its title the time in full, and for who may set
/// timers the edit and remove buttons (static/js/topic-admin-menu.js).
/// Empty as Ember leaves it: no timer, one whose time has passed (unless
/// it counts from the last post or deletes replies) or one for the state
/// the topic is already in. static/js/dates.js draws the time left and
/// the title in the browser, static/js/topic.js clears the notice
/// once its time passes.
pub fn topic_timer_info(cx: &PostContext, view: &Value) -> String {
    const EMPTY: &str = "<div class=\"topic-timer-info\"></div>";
    let l = cx.list;
    let timer = &view["topic_timer"];
    let status_type = s(&timer["status_type"]);
    let based_on_last_post = timer["based_on_last_post"] == true;
    let Some(at) = date(&timer["execute_at"]) else {
        return EMPTY.to_string();
    };
    let lasting = based_on_last_post || status_type == "delete_replies";
    if !lasting && at <= l.now {
        return EMPTY.to_string();
    }
    let topic_status = if view["closed"] == true {
        "close"
    } else {
        "open"
    };
    if topic_status == status_type {
        return EMPTY.to_string();
    }
    // _noticeKey
    let notice_type = match (status_type, based_on_last_post) {
        ("close" | "silent_close", true) => "close_after_last_post",
        ("silent_close", false) => "close",
        ("delete", true) => "delete_after_last_post",
        (other, _) => other,
    };
    // duration.humanize(true): moment's "in %s" around the time left.
    let (tz, time_left) = crate::viewer_dates::text(
        l,
        &format!("in {}", crate::viewer_dates::marker(at, "@humanize")),
    );
    let duration =
        crate::viewer_dates::humanize_minutes(timer["duration_minutes"].as_i64().unwrap_or(0));
    let category = timer["category_id"]
        .as_i64()
        .and_then(|id| l.categories.get(&id));
    let category_name = category.map(|c| escape(&c.slug)).unwrap_or_default();
    let category_url = category
        .map(|c| escape(&crate::topic_list_view::category_url(l, c)))
        .unwrap_or_default();
    let placeholder = "\u{0}";
    let notice = t_with(
        l,
        &format!("topic.status_update_notice.auto_{notice_type}"),
        &[
            ("timeLeft", placeholder),
            ("duration", &duration),
            ("categoryName", &category_name),
            ("categoryUrl", &category_url),
        ],
    )
    .replace(placeholder, &format!("<span{tz}>{time_left}</span>"));
    let mut buttons = String::new();
    if cx.topic.menus.can_set_topic_timer {
        for (class, title, icon_name) in [
            ("topic-timer-edit", "post.controls.edit_timer", "pencil"),
            (
                "topic-timer-remove",
                "post.controls.remove_timer",
                "trash-can",
            ),
        ] {
            buttons.push_str(&format!(
                "<button class=\"btn no-text btn-icon {class}\" title=\"{}\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
                escape(&t(l, title)),
                d_icon(icon_name, None)
            ));
        }
    }
    // What topic.js clears the notice at.
    let expires = if lasting {
        String::new()
    } else {
        format!(" data-execute-at=\"{}\"", at.timestamp_millis())
    };
    format!(
        "<div class=\"topic-timer-info\"{expires}><h3 class=\"topic-timer-heading\"><span{}>{} {notice}</span><div class=\"topic-timer-modify\">{buttons}</div></h3></div>",
        crate::viewer_dates::attr(l, "title", &crate::viewer_dates::marker(at, "LLLL")),
        d_icon("far-clock", None)
    )
}

/// The topic's footer buttons: an anonymous reader's Reply (to log in);
/// a member's share, bookmark, a message's Archive (or Move to Inbox),
/// Flag, Mark unread, Reply and the notifications button; a message draws
/// share and bookmark without labels on desktop (TopicFooterButtons). The
/// admin menu's wrench comes first; the pinned button is not ported yet.
pub fn footer_buttons(cx: &PostContext, view: &Value) -> String {
    let l = cx.list;
    let reply_label = escape(&t(l, "topic.reply.title"));
    let Some(_) = cx.viewer else {
        return format!(
            "<div id=\"topic-footer-buttons\" role=\"region\"><div class=\"topic-footer-main-buttons\"><button class=\"btn btn-icon-text btn-primary\" data-login-url=\"{}/login\" type=\"button\">{}<span class=\"d-button-label\">{reply_label}</span></button></div></div>",
            l.base_path,
            icon("reply", None)
        );
    };
    // topic.shareUrl
    let url = share_url(cx, 1);
    let private_message = view["archetype"] == "private_message";
    let mobile = crate::mobile::mobile_view();
    // TopicAdminMenu first.
    let mut actions = topic_admin_trigger(cx, view, "topic-footer-button");
    // Share's label: none for a message on desktop, the icon alone.
    actions += &if private_message && !mobile {
        format!(
            "<button class=\"btn no-text btn-icon btn-default topic-footer-button share-and-invite\" data-share-url=\"{}\" id=\"topic-footer-button-share-and-invite\" title=\"{}\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
            escape(&url),
            escape(&t(l, "topic.share.help")),
            d_icon("d-topic-share", None),
        )
    } else {
        format!(
            "<button class=\"btn btn-icon-text btn-default topic-footer-button share-and-invite\" aria-label=\"{share}\" data-share-url=\"{}\" id=\"topic-footer-button-share-and-invite\" title=\"{}\" type=\"button\">{}<span class=\"d-button-label\">{share}</span></button>",
            escape(&url),
            escape(&t(l, "topic.share.help")),
            d_icon("d-topic-share", None),
            share = escape(&t(l, "footer_nav.share"))
        )
    };
    // TopicBookmarksMenu: every bookmark of the viewer's in the topic (the
    // topic's own and its posts'). With a post among them it is a DMenu
    // grouping them (useGroupedDropdown), its content the page's
    // template.topic-bookmarks-menu-template (topic_bookmarks_menu) that
    // static/js/topic-bookmarks-menu.js opens. Otherwise BookmarkMenu, here
    // a toggle.
    let all: Vec<&Value> = view["bookmarks"]
        .as_array()
        .map(|b| b.iter().collect())
        .unwrap_or_default();
    let topic_bookmark = all.iter().find(|b| b["bookmarkable_type"] == "Topic");
    let grouped = all.iter().any(|b| b["bookmarkable_type"] == "Post");
    let base = l.base_path;
    // buttonTitle: one bookmark's (with its reminder and name), several
    // counted.
    let title = match all.as_slice() {
        [] => t(l, "bookmarks.not_bookmarked"),
        [one] => bookmark_title(
            cx,
            date(&one["reminder_at"]),
            one["name"].as_str().unwrap_or_default(),
        ),
        _ => t_count(l, "bookmarked.edit_bookmark", all.len() as i64, &[]),
    };
    let (icon_name, label, extra, identifier, htmx) = if grouped {
        let reminder = topic_bookmark.is_some_and(|b| !b["reminder_at"].is_null());
        let mut extra = String::from(" bookmarked");
        if all.iter().any(|b| !b["reminder_at"].is_null()) {
            extra.push_str(" with-reminder");
        }
        if topic_bookmark.is_none() {
            extra.push_str(" --post-bookmarked-only");
        }
        (
            if reminder {
                "discourse-bookmark-clock"
            } else {
                "bookmark"
            },
            t_count(l, "bookmarked.edit_bookmark", all.len() as i64, &[]),
            extra,
            "topic-bookmarks-menu",
            String::new(),
        )
    } else {
        match topic_bookmark {
            Some(b) => (
                if b["reminder_at"].is_null() {
                    "bookmark"
                } else {
                    "discourse-bookmark-clock"
                },
                t_count(l, "bookmarked.edit_bookmark", 1, &[]),
                if b["reminder_at"].is_null() {
                    " bookmarked".to_string()
                } else {
                    " bookmarked with-reminder".to_string()
                },
                "bookmark-menu",
                format!(
                    " hx-delete=\"{base}/bookmarks/{}\" hx-swap=\"none\" hx-on::after-request=\"if (event.detail.successful) location.reload()\" data-bookmark=\"{}\"",
                    b["id"],
                    escape(
                        &serde_json::json!({
                            "id": b["id"],
                            "name": b["name"],
                            "reminder_at": b["reminder_at"],
                            "auto_delete_preference": b["auto_delete_preference"],
                            "bookmarkable_id": b["bookmarkable_id"],
                            "bookmarkable_type": b["bookmarkable_type"],
                        })
                        .to_string()
                    )
                ),
            ),
            None => (
                "far-bookmark",
                t(l, "bookmarked.title"),
                String::new(),
                "bookmark-menu",
                format!(
                    " hx-post=\"{base}/bookmarks\" hx-vals=\"{}\" hx-swap=\"none\" hx-on::after-request=\"if (event.detail.successful) location.reload()\"",
                    escape(
                        &cx.topic
                            .bookmark_viewer
                            .new_bookmark_vals(&serde_json::json!(cx.topic.id), "Topic")
                    )
                ),
            ),
        }
    };
    let trigger = if grouped {
        "topic-bookmarks-menu-trigger"
    } else {
        "bookmark-menu-trigger"
    };
    // showBookmarkLabel: none for a message.
    let (classes, label) = if private_message {
        ("btn no-text btn-icon", String::new())
    } else {
        (
            "btn btn-icon-text",
            format!("<span class=\"d-button-label\">{}</span>", escape(&label)),
        )
    };
    let label_classes = if private_message {
        "btn-icon no-text"
    } else {
        "btn-icon-text"
    };
    actions.push_str(&format!(
        "<button class=\"{classes} fk-d-menu__trigger {trigger} bookmark widget-button bookmark-menu__trigger {label_classes} btn-default topic-footer-button{extra}\"{} aria-expanded=\"false\" data-identifier=\"{identifier}\" data-trigger=\"\"{htmx} type=\"button\">{}{label}</button>",
        crate::viewer_dates::attr_in(l, "title", &title, cx.topic.bookmark_viewer.zone),
        icon(icon_name, None),
    ));
    // Flag and Mark unread: inline on desktop, in the mobile view the
    // dropdown buttons (`dropdown: () => site.mobileView`).
    let mut dropdown = Vec::new();
    // Archive (canArchive): a message, for who can send them; Move to
    // Inbox once archived. Inline on desktop, a dropdown button in the
    // mobile view.
    if private_message && cx.can_send_pms {
        let (icon_name, label, title, path) = if view["message_archived"] == true {
            (
                "envelope",
                "topic.move_to_inbox.title",
                "topic.move_to_inbox.help",
                "move-to-inbox",
            )
        } else {
            (
                "folder",
                "topic.archive_message.title",
                "topic.archive_message.help",
                "archive-message",
            )
        };
        let inbox = cx
            .viewer
            .map(|v| format!("{}/u/{}/messages", l.base_path, v.to_lowercase()))
            .unwrap_or_default();
        dropdown.push(
            footer_button(
                cx,
                "archive",
                "standard archive-topic",
                icon_name,
                label,
                title,
            )
            .replacen(
                " type=\"button\">",
                &format!(
                    " data-archive-url=\"{}/t/{}/{path}\" data-inbox-url=\"{}\" type=\"button\">",
                    l.base_path,
                    cx.topic.id,
                    escape(&inbox)
                ),
                1,
            ),
        );
    }
    if view["details"]["can_flag_topic"] == true && !private_message {
        dropdown.push(footer_button(
            cx,
            "flag",
            "flag-topic",
            "flag",
            "topic.flag_topic.title",
            "topic.flag_topic.help",
        ));
    }
    dropdown.push(
        footer_button(
            cx,
            "defer",
            "defer-topic",
            "circle",
            "topic.defer.title",
            "topic.defer.help",
        )
        .replacen(
            " type=\"button\">",
            &format!(
                " data-defer-url=\"{}/t/{}/timings.json?last=1\" data-defer-to=\"{}\" type=\"button\">",
                l.base_path,
                cx.topic.id,
                escape(&cx.topic.defer_to)
            ),
            1,
        ),
    );
    // discourse-assign's (priority 250, after defer): the Assign button,
    // a dropdown one in the mobile view, or the reassign menu.
    let assign = cx
        .settings
        .assign
        .as_ref()
        .map(|ui| crate::plugins::assign::view::footer(cx, ui, false))
        .filter(|html| !html.is_empty());
    if let Some(html) = &assign
        && mobile
    {
        dropdown.push(html.clone());
    }
    // showNotificationsButton: PMs only for those who can send them.
    let show_notifications = !private_message || cx.can_send_pms;
    if !mobile {
        for button in &dropdown {
            actions.push_str(button);
        }
        if let Some(html) = &assign {
            actions.push_str(html);
        }
    } else {
        if dropdown.len() == 1 {
            // loneDropdownButton
            actions.push_str(&dropdown[0]);
        } else {
            // A DMenu (modalForMobile) whose DDropdownMenu lists them,
            // without btn-default (topic.js opens it).
            let items: String = dropdown
                .iter()
                .map(|b| {
                    format!(
                        "<li class=\"dropdown-menu__item\">{}</li>",
                        b.replacen(
                            "btn btn-icon-text btn-default topic-footer-button",
                            "btn btn-icon-text topic-footer-button",
                            1
                        )
                    )
                })
                .collect();
            actions.push_str(&format!(
                "<button aria-expanded=\"false\" class=\"btn no-text fk-d-menu__trigger topic-footer-mobile-dropdown-trigger topic-footer-button btn-default\" data-identifier=\"topic-footer-mobile-dropdown\" data-trigger=\"\" type=\"button\">{}</button><template class=\"topic-footer-mobile-dropdown-menu\"><ul class=\"dropdown-menu\">{items}</ul></template>",
                icon("ellipsis-vertical", None)
            ));
        }
        // TopicNotificationsButton without its reason (appendReason false).
        if show_notifications {
            actions.push_str(&mobile_notifications_button(cx, view));
        }
    }
    let reply = if cx.topic.can_create_post {
        format!(
            "<button class=\"btn btn-icon-text btn-primary create topic-footer-button\" title=\"{}\" type=\"button\">{}<span class=\"d-button-label\">{reply_label}</span></button>",
            escape(&t(l, "topic.reply.help")),
            icon("reply", None)
        )
    } else {
        String::new()
    };
    let notifications = if show_notifications && !mobile {
        notifications_button(cx, view, true).replacen(
            "class=\"topic-notifications-button\"",
            "class=\"topic-notifications-button notifications-button-footer\"",
            1,
        )
    } else {
        String::new()
    };
    // The topic-above-footer-buttons outlet (members only), with
    // discourse-presence's connector when it is on.
    let above = if cx.settings.presence {
        "<span><div class=\"topic-above-footer-buttons-outlet presence\" style=\"--avatar-min-height: 24px\"></div></span>"
    } else {
        "<span></span>"
    };
    format!(
        "{above}<div aria-label=\"{}\" id=\"topic-footer-buttons\" role=\"region\"><div class=\"topic-footer-main-buttons\"><div class=\"topic-footer-main-buttons__actions\">{actions}</div>{reply}</div>{notifications}</div>{}",
        escape(&t(l, "topic.footer_buttons.region_label")),
        notifications_menu(cx, view)
    )
}

/// TopicNotificationsButton#reasonText: the level's reason with the
/// reason id when it has a translation, else the level's own.
fn reason_text(cx: &PostContext, level: i64, reason: Option<i64>) -> String {
    let l = cx.list;
    let mut key = format!("topic.notifications.reasons.{level}");
    if let Some(reason) = reason {
        let with_reason = format!("{key}_{reason}");
        if l.i18n.t(&format!("js.{with_reason}")).is_some() {
            key = with_reason;
        }
    }
    t_with(
        l,
        &key,
        &[
            ("username", &cx.viewer.unwrap_or_default().to_lowercase()),
            ("basePath", l.base_path),
        ],
    )
}

/// NotificationsTracking's menu content, once for the page: the topic
/// levels with their descriptions, the current one selected. Each posts
/// to /t/:id/notifications; static/js/topic.js floats it under the
/// trigger that opened it (Ember's DMenu portal) and, on success, sets the
/// level as TopicDetails#updateNotifications does (the reason cleared),
/// from the option's title, tooltip and reason.
fn notifications_menu(cx: &PostContext, view: &Value) -> String {
    let l = cx.list;
    let current = view["details"]["notification_level"].as_i64().unwrap_or(1);
    let suffix = if view["archetype"] == "private_message" {
        "_pm"
    } else {
        ""
    };
    let url = format!("{}/t/{}/notifications", l.base_path, cx.topic.id);
    let title = |key: &str| t(l, &format!("topic.notifications.{key}{suffix}.title"));
    let items: String = [(3, "watching"), (2, "tracking"), (1, "regular"), (0, "muted")]
        .iter()
        .map(|(level, key)| {
            format!(
                "<li class=\"dropdown-menu__item\"><button class=\"btn no-text notifications-tracking-btn{}\" data-level-id=\"{level}\" data-level-name=\"{key}\" data-title=\"{}\" data-tooltip=\"{}\" data-reason=\"{}\" hx-post=\"{url}\" hx-vals='{{\"notification_level\": {level}}}' hx-swap=\"none\" type=\"button\"><div class=\"notifications-tracking-btn__icons\">{}</div><div class=\"notifications-tracking-btn__texts\"><span class=\"notifications-tracking-btn__label\">{}</span><span class=\"notifications-tracking-btn__description\">{}</span></div></button></li>",
                if *level == current { " -selected" } else { "" },
                escape(&title(key)),
                escape(&t_with(l, "notifications_tracking.tooltip", &[("level", &title(key))])),
                escape(&reason_text(cx, *level, None)),
                d_icon(&format!("d-{key}"), None),
                escape(&title(key)),
                escape(&t(l, &format!("topic.notifications.{key}{suffix}.description"))),
            )
        })
        .collect();
    format!(
        "<div class=\"fk-d-menu notifications-tracking-content -animated\" data-content=\"\" data-identifier=\"notifications-tracking\" role=\"dialog\" data-strategy=\"absolute\" data-placement=\"bottom-start\" hidden><div class=\"fk-d-menu__inner-content\"><ul class=\"dropdown-menu\">{items}</ul></div></div>"
    )
}

/// A registered topic footer button (instance-initializers/
/// topic-footer-buttons). Flag's modal is not ported; defer is wired in
/// static/js/topic.js.
fn footer_button(
    cx: &PostContext,
    id: &str,
    class: &str,
    icon_name: &str,
    label: &str,
    title: &str,
) -> String {
    let label = escape(&t(cx.list, label));
    format!(
        "<button aria-label=\"{label}\" class=\"btn btn-icon-text btn-default topic-footer-button {class}\" id=\"topic-footer-button-{id}\" title=\"{}\" type=\"button\">{}<span class=\"d-button-label\">{label}</span></button>",
        escape(&t(cx.list, title)),
        icon(icon_name, None)
    )
}

/// TopicNotificationsButton: the notifications tracking trigger, and when
/// `expanded` its caret, full title and reason; the menu it opens is
/// notifications_menu. The reason's stale and mailing list mode variants
/// are not ported.
fn notifications_button(cx: &PostContext, view: &Value, expanded: bool) -> String {
    notifications_button_with(cx, view, expanded, expanded)
}

/// TopicNotificationsButton as the mobile view's footer has it: the full
/// title without the caret (showCaret is desktop only) or the reason.
fn mobile_notifications_button(cx: &PostContext, view: &Value) -> String {
    notifications_button_with(cx, view, true, false)
}

fn notifications_button_with(
    cx: &PostContext,
    view: &Value,
    full_title: bool,
    expanded: bool,
) -> String {
    let l = cx.list;
    let details = &view["details"];
    let level = details["notification_level"].as_i64().unwrap_or(1);
    let key = match level {
        0 => "muted",
        2 => "tracking",
        3 => "watching",
        _ => "regular",
    };
    let suffix = if view["archetype"] == "private_message" {
        "_pm"
    } else {
        ""
    };
    let title = t(l, &format!("topic.notifications.{key}{suffix}.title"));
    let tooltip = t_with(l, "notifications_tracking.tooltip", &[("level", &title)]);
    let mut trigger = format!(
        "<button class=\"btn btn-default {} fk-d-menu__trigger notifications-tracking-trigger btn-default btn-icon notifications-tracking-trigger-btn topic-notifications-tracking\" title=\"{}\" aria-expanded=\"false\" data-identifier=\"notifications-tracking\" data-trigger=\"\" data-level-id=\"{level}\" data-level-name=\"{key}\" type=\"button\">{}",
        if full_title {
            "btn-icon-text"
        } else {
            "no-text"
        },
        escape(&tooltip),
        d_icon(&format!("d-{key}"), None)
    );
    if full_title {
        // The template's whitespace leaves a space after the title.
        trigger.push_str(&format!(
            "<span class=\"d-button-label\">{} </span>",
            escape(&title)
        ));
    }
    if expanded {
        trigger.push_str(&icon(
            "angle-down",
            Some("notifications-tracking-btn__caret"),
        ));
    }
    trigger.push_str("</button>");
    if !expanded {
        return format!("<div class=\"topic-notifications-button\">{trigger}</div>");
    }
    let reason = reason_text(cx, level, details["notifications_reason_id"].as_i64());
    format!(
        "<div class=\"topic-notifications-button\"><p class=\"reason\">{trigger}<span class=\"text\">{reason}</span></p></div>"
    )
}

/// more-topics: the tabs' lists (a message's related messages, the
/// suggested topics) and BrowseMore's line, with the member's new and
/// unread counts (`topic.read_more_MF`), or for a message
/// pmTopicTrackingState's (`pm_counts`).
pub fn more_topics(
    cx: &PostContext,
    view: &Value,
    tracking: Option<&crate::topic_tracking_report::Tracking>,
    pm_counts: Option<PmCounts>,
) -> Result<String, crate::message_format::ParseError> {
    let l = cx.list;
    let private_message = view["archetype"] == "private_message";
    let topics = |key: &str| view[key].as_array().cloned().unwrap_or_default();
    let suggested = topics("suggested_topics");
    // The more topics tabs (instance-initializers/more-topics-tabs): a
    // message's related messages first, then the suggested topics, each
    // when it has some.
    let mut tabs: Vec<(&str, String)> = Vec::new();
    let related = if private_message {
        topics("related_messages")
    } else {
        Vec::new()
    };
    if !related.is_empty() {
        tabs.push(("related-messages", t(l, "related_messages.pill")));
    }
    if !suggested.is_empty() {
        tabs.push(("suggested-topics", t(l, "suggested_topics.pill")));
    }
    if tabs.is_empty() {
        return Ok("<div class=\"more-topics__container\"></div>".to_string());
    }
    // A list's table: TopicCell's tabs in place of the topic column's
    // heading when there are several, `active` its own.
    let table = |id: &str, rows: String| {
        let th = |class: &str, label: &str| {
            format!(
                "<th class=\"topic-list-data {class}\" data-sort-order=\"{}\" scope=\"col\"><span>{label}</span></th>",
                class.split(' ').next().unwrap_or("")
            )
        };
        let first = if tabs.len() > 1 {
            let pills: String = tabs
                .iter()
                .map(|(tab, name)| {
                    let active = *tab == id;
                    format!(
                        "<li><button class=\"btn btn-text topic-list-header-tab{}\" tabindex=\"{}\" data-tab-id=\"{tab}\" title=\"{name}\" type=\"button\"><span class=\"d-button-label\">{name}</span></button></li>",
                        if active { " active" } else { "" },
                        if active { "-1" } else { "0" },
                        name = escape(name)
                    )
                })
                .collect();
            format!(
                "<th class=\"topic-list-data default\" scope=\"col\"><ul class=\"nav nav-pills\">{pills}</ul></th>"
            )
        } else {
            th("default", &escape(&t(l, "topic.title")))
        };
        // A message's lists show the posters.
        let posters = if private_message {
            let label = escape(&t(l, "posters"));
            format!(
                "<th class=\"topic-list-data posters\" data-sort-order=\"posters\" scope=\"col\" aria-label=\"{label}\"><span class=\"sr-only\">{label}</span></th>"
            )
        } else {
            String::new()
        };
        format!(
            "<table class=\"topic-list\"><caption class=\"sr-only\">{}</caption><thead class=\"topic-list-header --has-tabs\"><tr>{first}{posters}{}{}{}</tr></thead><tbody class=\"topic-list-body\">{rows}</tbody></table>",
            escape(&t(l, "sr_topic_list_caption")),
            th("posts num", &escape(&t(l, "replies"))),
            th("views num", &escape(&t(l, "views"))),
            th("activity num", &escape(&t(l, "activity"))),
        )
    };
    let row = |topic: &Value| {
        if private_message {
            crate::topic_list_view::suggested_message_row(l, topic)
        } else {
            crate::topic_list_view::suggested_row(l, topic)
        }
    };
    let lists: Vec<String> = tabs
        .iter()
        .map(|(id, _)| {
            if *id == "related-messages" {
                // RelatedMessages, and its link to search them all for a
                // conversation with one other member (targetUser).
                let rows: String = related.iter().map(row).collect();
                let details = &view["details"];
                let users = details["allowed_users"].as_array();
                let target = users
                    .filter(|users| {
                        related.len() >= 5
                            && details["allowed_groups"]
                                .as_array()
                                .is_none_or(|g| g.is_empty())
                            && users.len() == 2
                            && users.iter().any(|u| u["username"].as_str() == cx.viewer)
                    })
                    .and_then(|users| {
                        users
                            .iter()
                            .find(|u| u["username"].as_str() != cx.viewer)
                    })
                    .and_then(|u| u["username"].as_str());
                let see_all = target
                    .map(|username| {
                        let path = format!(
                            "{}/search?expanded=true&q=%40{username}%20in%3Apersonal-direct",
                            l.base_path
                        );
                        format!(
                            "<h3 class=\"see-all-pms-message\">{}</h3>",
                            t_with(
                                l,
                                "related_messages.see_all",
                                &[("path", &escape(&path)), ("username", username)]
                            )
                        )
                    })
                    .unwrap_or_default();
                format!(
                    "<div aria-labelledby=\"related-messages-title\" class=\"more-topics__list\" id=\"related-messages\" role=\"complementary\"><h3 class=\"more-topics__list-title\" id=\"related-messages-title\">{}</h3><div class=\"topics\">{}</div>{see_all}</div>",
                    escape(&t(l, "related_messages.title")),
                    table(id, rows)
                )
            } else {
                // SuggestedTopics#suggestedTitle: Suggested Messages when
                // the message has an inbox for the viewer (pmPath).
                let title = if private_message && cx.topic.pm_path.is_some() {
                    t(l, "suggested_topics.pm_title")
                } else {
                    t(l, "suggested_topics.title")
                };
                let rows: String = suggested.iter().map(row).collect();
                format!(
                    "<div aria-labelledby=\"suggested-topics-title\" class=\"more-topics__list\" id=\"suggested-topics\" role=\"complementary\"><h3 class=\"more-topics__list-title\" id=\"suggested-topics-title\">{}</h3><div class=\"topics\">{}</div></div>",
                    escape(&title),
                    table(id, rows)
                )
            }
        })
        .collect();
    // The first tab's list shows (selectedTab); topic.js swaps in another
    // from its template, as the viewer picks it or picked it before
    // (more-topics-preference-pm).
    let mut shown = String::new();
    for (i, list) in lists.iter().enumerate() {
        if i == 0 {
            shown.push_str(list);
        } else {
            shown.push_str(&format!(
                "<template class=\"more-topics__tab\" data-tab-id=\"{}\">{list}</template>",
                tabs[i].0
            ));
        }
    }
    let lists_class = if tabs.len() == 1 {
        "more-topics__lists single-list"
    } else {
        "more-topics__lists"
    };
    let browse_more = if suggested.is_empty() {
        String::new()
    } else {
        format!(
            "<h3 class=\"more-topics__browse-more\">{}</h3>",
            browse_more(cx, view, tracking, pm_counts)?
        )
    };
    Ok(format!(
        "<div class=\"more-topics__container\"><div class=\"{lists_class}\">{shown}</div>{browse_more}</div>"
    ))
}

/// BrowseMore: what is left to read, or where to browse more.
fn browse_more(
    cx: &PostContext,
    view: &Value,
    tracking: Option<&crate::topic_tracking_report::Tracking>,
    pm_counts: Option<PmCounts>,
) -> Result<String, crate::message_format::ParseError> {
    let l = cx.list;
    if view["archetype"] == "private_message" {
        return private_message_browse_more(cx, view, pm_counts.unwrap_or_default());
    }
    let base = l.base_path;
    let category = view["category_id"]
        .as_i64()
        .filter(|id| *id != l.settings.uncategorized_category_id)
        .and_then(|id| l.categories.get(&id));
    use crate::topic_tracking_report::Kind;
    let (unread, new) = tracking
        .map(|t| {
            (
                t.count(Kind::Unread, None, None),
                t.count(Kind::New, None, None),
            )
        })
        .unwrap_or((0, 0));
    let unified_new = tracking.is_some_and(|t| t.unified_new);
    let category_link = category.map(|c| crate::topic_list_view::category_badge(l, c));
    Ok(if unread + new > 0 {
        use crate::message_format::{Arg, format};
        let message = l.i18n.t("js.topic.read_more_MF").unwrap_or_default();
        let (unread_url, new_url) = if unified_new {
            (
                format!("{base}/new?subset=replies"),
                format!("{base}/new?subset=topics"),
            )
        } else {
            (format!("{base}/unread"), format!("{base}/new"))
        };
        format(
            message,
            &[
                ("HAS_UNREAD_AND_NEW", Arg::Bool(unread > 0 && new > 0)),
                ("UNREAD", Arg::Num(unread)),
                ("NEW", Arg::Num(new)),
                ("HAS_CATEGORY", Arg::Bool(category.is_some())),
                (
                    "categoryLink",
                    Arg::Str(category_link.as_deref().unwrap_or("")),
                ),
                ("basePath", Arg::Str(base)),
                ("unreadUrl", Arg::Str(&unread_url)),
                ("newUrl", Arg::Str(&new_url)),
            ],
        )?
    } else {
        match category {
            Some(c) => t_with(
                l,
                "topic.read_more_in_category",
                &[
                    (
                        "categoryLink",
                        &crate::topic_list_view::category_badge(l, c),
                    ),
                    ("latestLink", &format!("{base}/latest")),
                ],
            ),
            None => t_with(
                l,
                "topic.read_more",
                &[
                    ("categoryLink", &format!("{base}/categories")),
                    ("latestLink", &format!("{base}/latest")),
                ],
            ),
        }
    })
}

/// pmTopicTrackingState's new and unread counts for the inbox a message's
/// browse more line reads (its suggested_group_name's, else the viewer's
/// own).
#[derive(Clone, Copy, Default)]
pub struct PmCounts {
    pub unread: i64,
    pub new: i64,
}

/// BrowseMore#privateMessageBrowseMoreMessage: the new and unread
/// messages left in the inbox, or a link to browse it.
fn private_message_browse_more(
    cx: &PostContext,
    view: &Value,
    counts: PmCounts,
) -> Result<String, crate::message_format::ParseError> {
    pm_browse_more_message(
        cx.list.i18n,
        cx.list.base_path,
        cx.viewer.unwrap_or_default(),
        view["suggested_group_name"].as_str(),
        counts,
    )
}

/// The message's browse more line for `username`, reading `group`'s inbox
/// (the message's suggested_group_name) or their own: what the page draws
/// in `.more-topics__browse-more`, and GET /live draws again as the
/// viewer's pmTopicTrackingState changes.
pub fn pm_browse_more_message(
    i18n: &crate::i18n::I18n,
    base: &str,
    username: &str,
    group: Option<&str>,
    counts: PmCounts,
) -> Result<String, crate::message_format::ParseError> {
    use crate::message_format::{Arg, format};
    let group = group.filter(|g| !g.is_empty());
    let t_with = |key: &str, args: &[(&str, &str)]| {
        i18n.t_with(&format!("js.{key}"), args)
            .unwrap_or_else(|| key.to_string())
    };
    // BrowseMore#groupLink
    let group_link = |name: &str| {
        format!(
            "<a class=\"group-link\" href=\"{base}/u/{username}/messages/group/{name}\">{} {name}</a>",
            icon("users", None)
        )
    };
    if counts.unread + counts.new > 0 {
        let has_both = counts.unread > 0 && counts.new > 0;
        let link = group.map(group_link).unwrap_or_default();
        let key = if group.is_some() {
            "js.user.messages.read_more_group_pm_MF"
        } else {
            "js.user.messages.read_more_personal_pm_MF"
        };
        let message = i18n.t(key).unwrap_or_default();
        format(
            message,
            &[
                ("HAS_UNREAD_AND_NEW", Arg::Bool(has_both)),
                ("UNREAD", Arg::Num(counts.unread)),
                ("NEW", Arg::Num(counts.new)),
                ("username", Arg::Str(username)),
                ("groupName", Arg::Str(group.unwrap_or_default())),
                ("groupLink", Arg::Str(&link)),
                ("basePath", Arg::Str(base)),
            ],
        )
    } else if let Some(group) = group {
        Ok(t_with(
            "user.messages.read_more_in_group",
            &[("groupLink", &group_link(group))],
        ))
    } else {
        Ok(t_with(
            "user.messages.read_more",
            &[("basePath", base), ("username", username)],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaced_icons_keep_their_names_as_classes() {
        let liked = d_icon("d-unliked", None);
        assert!(liked.contains("d-icon-d-unliked "), "{liked}");
        assert!(liked.contains("href=\"#far-heart\""), "{liked}");
        let closed = d_icon("topic.closed", None);
        assert!(closed.contains("d-icon-lock "), "{closed}");
        assert!(closed.contains("href=\"#lock\""), "{closed}");
        let unpinned = d_icon("thumbtack unpinned", None);
        assert!(
            unpinned.contains("d-icon-thumbtack unpinned "),
            "{unpinned}"
        );
        assert!(unpinned.contains("href=\"#thumbtack\""), "{unpinned}");
    }

    fn render(posts: &[Value], now: &str, check: impl Fn(&[String])) {
        render_as(posts, now, None, false, check);
    }

    /// The stream as `viewer` (staff or not) sees it.
    fn render_as(
        posts: &[Value],
        now: &str,
        viewer: Option<&str>,
        staff: bool,
        check: impl Fn(&[String]),
    ) {
        let i18n = crate::i18n::I18n::vendored().unwrap();
        let categories = std::collections::HashMap::new();
        let list = ListContext {
            i18n: &i18n,
            base_path: "",
            now: DateTime::parse_from_rfc3339(now)
                .unwrap()
                .with_timezone(&Utc),
            categories: &categories,
            expand_all_pinned: false,
            hide_category: false,
            member_trust_level: None,
            settings: crate::topic_list_view::ListSettings {
                show_pinned_excerpt_desktop: true,
                show_pinned_excerpt_mobile: true,
                suppress_uncategorized_badge: true,
                uncategorized_category_id: 1,
                tag_style: "simple".into(),
                suppress_overlapping_tags_in_list: false,
                topic_views_heat: [1000, 2000, 5000],
                topic_post_like_heat: [0.5, 1.0, 2.0],
                cold_age_days: [14.0, 30.0, 60.0],
                relative_date_duration: 30,
                avatar_size_24: 24,
                avatar_size_48: 48,
                prioritize_name: false,
                emojis: std::sync::Arc::new(crate::emojis::Emojis {
                    enabled: true,
                    shortcuts: true,
                    set: "twitter".into(),
                    ..Default::default()
                }),
                support_mixed_text_direction: false,
                nofollow_exempt_domains: Vec::new(),
                assign: None,
            },
        };
        let settings = PostSettings {
            prioritize_username_in_ux: true,
            display_name_on_posts: false,
            hide_user_profiles_from_public: false,
            avatar_size_24: 24,
            avatar_size_48: 48,
            enable_badges: true,
            allow_username_in_share_links: true,
            suppress_reply_directly_above: true,
            show_time_gap_days: 7,
            old_post_notice_days: 14,
            read_time_word_count: 500,
            show_topic_map_in_topics_without_replies: true,
            show_bottom_topic_map: true,
            tagging_enabled: true,
            topic_featured_link_enabled: true,
            post_menu: "read|like|copyLink|flag|edit|bookmark|delete|admin|reply"
                .split('|')
                .map(str::to_string)
                .collect(),
            post_menu_hidden_items: "flag|bookmark|edit|delete|admin"
                .split('|')
                .map(str::to_string)
                .collect(),
            reactions: None,
            solved: None,
            presence: false,
            poll: None,
            ai_bot: None,
            assign: None,
            user_notes: None,
            cakeday: None,
            policy: false,
            post_voting: None,
            hashtag_tag_icon: None,
        };
        let topic = TopicInfo {
            id: 9,
            slug: "t".into(),
            title: String::new(),
            created_by_id: Some(1),
            created_by_username: None,
            accepted_answers: Vec::new(),
            shared_issue: Default::default(),
            archived: false,
            closed: false,
            can_create_post: false,
            deleted: false,
            deleted_at: Value::Null,
            deleted_by: Value::Null,
            can_delete: false,
            can_recover: false,
            defer_to: "/".to_string(),
            pm_path: None,
            op_map: String::new(),
            last_read_post_number: None,
            highest_post_number: None,
            poll_viewer: None,
            menus: StaffMenus::default(),
            plugin_menu: HashMap::new(),
            ai_agents: Default::default(),
            assign: Value::Null,
            post_voting: None,
            bookmark_viewer: BookmarkViewer::default(),
        };
        let cx = PostContext {
            list: &list,
            settings: &settings,
            topic: &topic,
            viewer,
            staff,
            can_view_raw_email: false,
            can_send_pms: false,
            ignored_users: &[],
        };
        check(&stream(&cx, posts, &Value::Null));
    }

    fn small_action_json(extra: Value) -> Value {
        let mut p = serde_json::json!({
            "id": 47, "post_number": 2, "post_type": 3, "action_code": "archived.enabled",
            "user_id": 1, "username": "admin", "avatar_template": "/a/{size}.png",
            "created_at": "2026-10-06T10:00:00Z", "cooked": "", "deleted_at": null,
            "can_edit": false, "can_delete": false, "can_recover": false,
        });
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    }

    fn small_action_buttons_html(p: Value, viewer: Option<&str>, staff: bool) -> String {
        let out = std::cell::RefCell::new(String::new());
        render_as(
            &[post_json(1, "2026-10-06T09:00:00Z", None), p],
            "2026-10-06T12:00:00Z",
            viewer,
            staff,
            |html| {
                let s = &html[1];
                let start = s.find("<div class=\"small-action-buttons\">").unwrap();
                let end = start + s[start..].find("</div>").unwrap();
                *out.borrow_mut() = s[start..end + 6].to_string();
            },
        );
        out.into_inner()
    }

    #[test]
    fn small_actions_draw_edit_and_delete_for_who_may() {
        let edit = r##"<button class="btn no-text btn-icon btn-flat btn-small small-action-edit" title="edit this post" type="button"><svg class="fa d-icon d-icon-pencil svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#pencil"></use></svg><span aria-hidden="true">&#8203;</span></button>"##;
        let delete = r##"<button class="btn no-text btn-icon btn-flat btn-small btn-danger small-action-delete" title="delete this post" type="button"><svg class="fa d-icon d-icon-trash-can svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#trash-can"></use></svg><span aria-hidden="true">&#8203;</span></button>"##;
        let may = serde_json::json!({"can_edit": true, "can_delete": true});
        assert_eq!(
            small_action_buttons_html(small_action_json(may.clone()), Some("admin"), true),
            format!(r#"<div class="small-action-buttons">{edit}{delete}</div>"#)
        );
        // Anonymous, or a member the serializer gives neither.
        assert_eq!(
            small_action_buttons_html(small_action_json(may), None, false),
            r#"<div class="small-action-buttons"></div>"#
        );
        assert_eq!(
            small_action_buttons_html(
                small_action_json(serde_json::json!({})),
                Some("user1"),
                false
            ),
            r#"<div class="small-action-buttons"></div>"#
        );
        // Staff deleting one with replies: marked for topic.js to refuse.
        let replied = serde_json::json!({"can_delete": true, "reply_count": 1});
        assert!(
            small_action_buttons_html(small_action_json(replied), Some("admin"), true)
                .contains(r#"small-action-delete" data-has-replies title="#)
        );
    }

    #[test]
    fn deleted_small_actions_draw_recover_instead() {
        let recover = r##"<button class="btn no-text btn-icon btn-flat btn-small small-action-recover" title="undelete this post" type="button"><svg class="fa d-icon d-icon-arrow-rotate-left svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#arrow-rotate-left"></use></svg><span aria-hidden="true">&#8203;</span></button>"##;
        // Post#canRecover over can_edit; Post#canDelete off once deleted.
        let deleted = serde_json::json!({
            "deleted_at": "2026-10-06T11:00:00Z", "can_edit": true,
            "can_delete": true, "can_recover": true,
        });
        assert_eq!(
            small_action_buttons_html(small_action_json(deleted), Some("admin"), true),
            format!(r#"<div class="small-action-buttons">{recover}</div>"#)
        );
        // can_recover without the post being recoverable: edit as usual.
        let live = serde_json::json!({"can_edit": true, "can_recover": true});
        assert!(
            small_action_buttons_html(small_action_json(live), Some("admin"), true)
                .contains("small-action-edit")
        );
    }

    fn post_json(number: i64, created_at: &str, reply_to: Option<i64>) -> Value {
        let mut p = serde_json::json!({
            "id": number + 100, "post_number": number, "post_type": 1,
            "user_id": 1, "username": "alice", "avatar_template": "/a/{size}.png",
            "created_at": created_at, "cooked": "<p>hi</p>", "read": true,
            "actions_summary": [],
        });
        if let Some(n) = reply_to {
            p["reply_to_post_number"] = n.into();
            p["reply_to_user"] =
                serde_json::json!({"username": "bob", "avatar_template": "/b/{size}.png"});
        }
        p
    }

    #[test]
    fn posts_far_apart_get_a_time_gap() {
        let posts = [
            post_json(1, "2026-09-01T10:00:00Z", None),
            post_json(2, "2026-09-11T11:00:00Z", None),
            post_json(3, "2026-09-12T11:00:00Z", None),
        ];
        render(&posts, "2026-10-06T12:00:00Z", |html| {
            assert!(!html[0].contains("time-gap"));
            assert!(
                html[1].starts_with(
                    r#"<div class="time-gap small-action"><div class="topic-avatar"></div><div class="small-action-desc timegap">10 days later</div></div>"#
                ),
                "{}",
                html[1]
            );
            assert!(!html[2].contains("time-gap"));
        });
    }

    #[test]
    fn the_reply_to_tab_hides_under_its_parent() {
        let posts = [
            post_json(1, "2026-10-06T08:00:00Z", None),
            post_json(2, "2026-10-06T09:00:00Z", Some(1)),
            post_json(3, "2026-10-06T10:00:00Z", Some(1)),
        ];
        render(&posts, "2026-10-06T12:00:00Z", |html| {
            assert!(!html[1].contains("reply-to-tab"), "{}", html[1]);
            assert!(html[2].contains(
                r#"<a class="reply-to-tab" href="" role="button" title="Load parent post">"#
            ));
            assert!(html[2].contains("avoid-tab"));
            // The date, tiny and medium.
            assert!(
                html[2].contains(r#"aria-label="2 hours ago""#),
                "{}",
                html[2]
            );
            assert!(html[2].contains(r#"data-format="tiny">2h</span>"#));
            assert!(html[2].contains("post by alice 2 hours ago"));
        });
    }

    #[test]
    fn old_posts_are_dated_on_their_day() {
        render(
            &[post_json(1, "2026-09-30T09:28:00Z", None)],
            "2026-10-06T12:00:00Z",
            |html| {
                // In UTC here; the templates let the browser draw them in
                // the viewer's zone (crate::viewer_dates).
                assert!(
                    html[0].contains(
                        r#" data-tz-text="post by alice %{1790760480000:@medium-with-ago-and-on}">post by alice on Sep 30</h2>"#
                    ),
                    "{}",
                    html[0]
                );
                assert!(html[0].contains(
                    r#"aria-label="Sep 30" data-tz-aria-label="%{1790760480000:@medium-with-ago}" class="post-date" href="/t/t/9""#
                ));
                assert!(html[0].contains(
                    r#"<span class="relative-date" title="Sep 30, 2026 9:28 am" data-tz-title="%{1790760480000:MMM D, YYYY h:mm a}" data-time="1790760480000" data-format="tiny">6d</span>"#
                ));
            },
        );
    }

    #[test]
    fn numbers_shorten_as_the_client_does() {
        assert_eq!(d_number(0, None), "0");
        assert_eq!(d_number(999, None), "999");
        assert_eq!(d_number(1000, None), "1.0k");
        assert_eq!(d_number(1234, None), "1.2k");
        assert_eq!(d_number(123_456, None), "123k");
        assert_eq!(d_number(1_234_567, None), "1.2M");
        assert_eq!(d_number(51, Some(50)), "50+");
    }

    #[test]
    fn the_topic_map_shows_what_the_topic_has() {
        let i18n = crate::i18n::I18n::vendored().unwrap();
        let categories = std::collections::HashMap::new();
        let list = ListContext {
            i18n: &i18n,
            base_path: "",
            now: Utc::now(),
            categories: &categories,
            expand_all_pinned: false,
            hide_category: false,
            member_trust_level: None,
            settings: crate::topic_list_view::ListSettings {
                show_pinned_excerpt_desktop: true,
                show_pinned_excerpt_mobile: true,
                suppress_uncategorized_badge: true,
                uncategorized_category_id: 1,
                tag_style: "simple".into(),
                suppress_overlapping_tags_in_list: false,
                topic_views_heat: [1000, 2000, 5000],
                topic_post_like_heat: [0.5, 1.0, 2.0],
                cold_age_days: [14.0, 30.0, 60.0],
                relative_date_duration: 30,
                avatar_size_24: 24,
                avatar_size_48: 48,
                prioritize_name: false,
                emojis: std::sync::Arc::new(crate::emojis::Emojis {
                    enabled: true,
                    shortcuts: true,
                    set: "twitter".into(),
                    ..Default::default()
                }),
                support_mixed_text_direction: false,
                nofollow_exempt_domains: Vec::new(),
                assign: None,
            },
        };
        let settings = PostSettings {
            prioritize_username_in_ux: true,
            display_name_on_posts: false,
            hide_user_profiles_from_public: false,
            avatar_size_24: 24,
            avatar_size_48: 48,
            enable_badges: true,
            allow_username_in_share_links: true,
            suppress_reply_directly_above: true,
            show_time_gap_days: 7,
            old_post_notice_days: 14,
            read_time_word_count: 500,
            show_topic_map_in_topics_without_replies: true,
            show_bottom_topic_map: true,
            tagging_enabled: true,
            topic_featured_link_enabled: true,
            post_menu: "read|like|copyLink|flag|edit|bookmark|delete|admin|reply"
                .split('|')
                .map(str::to_string)
                .collect(),
            post_menu_hidden_items: "flag|bookmark|edit|delete|admin"
                .split('|')
                .map(str::to_string)
                .collect(),
            reactions: None,
            solved: None,
            presence: false,
            poll: None,
            ai_bot: None,
            assign: None,
            user_notes: None,
            cakeday: None,
            policy: false,
            post_voting: None,
            hashtag_tag_icon: None,
        };
        let topic = TopicInfo {
            id: 9,
            slug: "t".into(),
            title: String::new(),
            created_by_id: Some(1),
            created_by_username: None,
            accepted_answers: Vec::new(),
            shared_issue: Default::default(),
            archived: false,
            closed: false,
            can_create_post: false,
            deleted: false,
            deleted_at: Value::Null,
            deleted_by: Value::Null,
            can_delete: false,
            can_recover: false,
            defer_to: "/".to_string(),
            pm_path: None,
            op_map: String::new(),
            last_read_post_number: None,
            highest_post_number: None,
            poll_viewer: None,
            menus: StaffMenus::default(),
            plugin_menu: HashMap::new(),
            ai_agents: Default::default(),
            assign: Value::Null,
            post_voting: None,
            bookmark_viewer: BookmarkViewer::default(),
        };
        let cx = PostContext {
            list: &list,
            settings: &settings,
            topic: &topic,
            viewer: None,
            staff: false,
            can_view_raw_email: false,
            can_send_pms: false,
            ignored_users: &[],
        };
        let participants: Vec<Value> = (0..7)
            .map(|i| {
                serde_json::json!({"username": format!("u{i}"), "avatar_template": "/a/{size}.png",
                                   "post_count": 7 - i})
            })
            .collect();
        // A quiet topic: one stat, at least one view.
        let quiet = serde_json::json!({"views": 0, "posts_count": 2, "like_count": 0,
            "participant_count": 1, "details": {"participants": []}});
        let html = topic_map(&cx, &quiet, "--op");
        assert!(html.starts_with(r#"<div class="post__topic-map topic-map --op"><section class="topic-map__contents"><div class="topic-map__stats --single-stat"><button"#), "{html}");
        assert!(html.contains(
            r#"<span class="number">1</span> <span class="topic-map__stat-label">view</span>"#
        ));
        // A busy one: likes, users and links, the five top posters, and
        // the read time.
        let busy = serde_json::json!({"views": 1234, "posts_count": 40, "like_count": 9,
            "participant_count": 7, "word_count": 3000,
            "details": {"participants": participants, "links": [{"url": "x"}]}});
        let html = topic_map(&cx, &busy, "--bottom");
        assert!(html.starts_with(r#"<div class="topic-map --bottom">"#));
        assert!(
            html.contains(r#"<div class="topic-map__stats --many-stats">"#),
            "{html}"
        );
        assert!(html.contains(
            "<span class=\"number\">1.2k</span> <span class=\"topic-map__stat-label\">views</span>"
        ));
        assert!(html.contains(
            r#"<div class="topic-map__stat topic-map__likes"><span class="number">9</span>"#
        ));
        assert!(html.contains(r#"<div class="topic-map__stat topic-map__links"><span class="number">1</span> <span class="topic-map__stat-label">link</span>"#));
        assert_eq!(
            html.matches("class=\"poster trigger-user-card\"").count(),
            5
        );
        assert!(html.contains(r#"<span class="post-count">7</span>"#));
        assert!(
            html.contains(
                "<div class=\"estimated-read-time\"><span> read </span><span> 6 min </span></div>"
            ),
            "{html}"
        );
    }

    /// Every client string the posts use is in the vendored locale.
    #[test]
    fn the_strings_exist() {
        let i18n = crate::i18n::I18n::vendored().unwrap();
        let plain = [
            "now",
            "dates.tiny.date_month",
            "dates.medium.date_year",
            "dates.wrap_on",
            "dates.long_with_year",
            "post.accessible_heading",
            "post.controls.menu_label",
            "post.notice.new_user",
            "post.notice.returning_user",
            "user.profile_possessive",
            "user.moderator_tooltip",
            "post.whisper",
            "post.via_email",
            "post.via_auto_generated_email",
            "post.locked",
            "post.sr_date",
            "post.unread",
            "post.last_edited_on",
            "post.wiki_last_edited_on",
            "post.wiki.about",
            "post.edit_history",
            "post.in_reply_to",
            "post.controls.copy_title",
            "post.controls.like",
            "post.controls.undo_like",
            "post.controls.has_liked",
            "post.controls.reply",
            "post.controls.edit",
            "show_more",
            "post.sr_reply_to",
            "topic.reply.title",
            "bookmarks.created_generic",
            "bookmarks.not_bookmarked",
            "post.actions.by_you.off_topic",
            "post.actions.by_you.inappropriate",
            "post.actions.by_you.notify_moderators",
            "post.actions.by_you.spam",
            "post.actions.by_you.notify_user",
            "post.actions.by_you.illegal",
            "action_codes.closed.enabled",
            "action_codes.split_topic",
        ];
        for key in plain {
            assert!(i18n.t(&format!("js.{key}")).is_some(), "js.{key}");
        }
        for key in [
            "dates.medium_with_ago.x_minutes",
            "dates.later.x_days",
            "post.sr_post_like_count_button",
        ] {
            assert!(
                i18n.t_count(&format!("js.{key}"), 2, &[]).is_some(),
                "js.{key}"
            );
        }
    }
}
