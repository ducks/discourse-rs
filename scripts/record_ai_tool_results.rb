# frozen_string_literal: true

# Record what discourse-ai's built-in tools find in the forum of
# tests/fixtures/ai_tools_forum.sql, for tests/ai_tools_forum_reading.rs to
# compare with. Everything is rolled back; scripts/record-ai-tool-results
# runs it on the reference agent.

sql_path, out_path = ARGV
TOOLS = DiscourseAi::Agents::Tools

JOIN =
  "INSERT INTO group_users (group_id, user_id, created_at, updated_at) " \
    "SELECT 9700, id, now(), now() FROM users WHERE username = 'user1'"
STATS = [
  JOIN,
  "DELETE FROM category_tag_stats WHERE tag_id IN (9701, 9702, 9703, 9704)",
  "INSERT INTO category_tag_stats (category_id, tag_id, topic_count) VALUES (9702, 9701, 2), (9702, 9702, 1)",
  "INSERT INTO shared_drafts (topic_id, category_id, created_at, updated_at) VALUES (9702, 9702, now(), now())",
].freeze
PRIVATE = { "read_private" => true }.freeze
SEARCH_PRIVATE = { "search_private" => "true" }.freeze
PM_TAGS = { pm_tags_allowed_for_groups: "10" }.freeze

def read_post(topic, number, more = {})
  { topic_id: topic, post_number: number, **more }
end

# The zones are those without daylight saving, for a recording to last.
# [name, tool, parameters, { user:, options:, sql:, settings: }]
CASES = [
  ["search", "Search", { search_query: "pistachio" }],
  ["search by filters", "Search", { search_query: "pistachio", user: "user1", category: "amazing-cat", status: "open", order: "latest", max_posts: 5, max_results: 3 }],
  ["search only by a filter", "Search", { tags: "sad" }],
  ["search for nothing", "Search", { search_query: "ABDDCDCEDGDG", order: "fake", max_posts: 0 }],
  ["search for too little", "Search", { search_query: "a" }],
  ["search without the user", "Search", { search_query: "pistachio", user: "nobody" }, { options: { "ignore_user_filter" => true, "absolute_urls" => true } }],
  ["search on a base", "Search", { search_query: "pistachio" }, { options: { "base_query" => "#funny", "max_results" => "10" } }],
  ["search as a member", "Search", { search_query: "indoors" }, { user: "user1", options: SEARCH_PRIVATE, sql: [JOIN] }],
  ["search messages", "Search", { search_query: "gossip in:messages" }, { user: "user1", options: SEARCH_PRIVATE, settings: PM_TAGS }],
  ["search messages as nobody", "Search", { search_query: "gossip in:messages" }],
  ["search as an admin", "Search", { search_query: "shells" }, { user: "admin", options: SEARCH_PRIVATE }],
  ["read", "Read", { topic_id: 9701 }],
  ["read by names", "Read", { topic_id: 9701 }, { settings: { enable_names: false } }],
  ["read as the author", "Read", { topic_id: 9701 }, { user: "user1", options: PRIVATE }],
  ["read as an admin", "Read", { topic_id: 9701 }, { user: "admin", options: PRIVATE }],
  ["read one post", "Read", { topic_id: 9701, post_numbers: [2] }, { user: "user1", options: PRIVATE }],
  ["read what is not there", "Read", { topic_id: 9704 }, { user: "admin", options: PRIVATE }],
  ["read what is hidden", "Read", { topic_id: 9702 }, { user: "user1", options: PRIVATE }],
  ["read a message", "Read", { topic_id: 9703 }, { user: "user1", options: PRIVATE }],
  ["read a tagged message", "Read", { topic_id: 9703 }, { user: "user1", options: PRIVATE, settings: PM_TAGS }],
  ["read a long topic", "Read", { topic_id: 9705 }],
  ["read a post", "ReadPost", read_post(9701, 1)],
  ["read a post for words", "ReadPost", read_post(9701, 1, excerpt_query: "SHELLS everywhere")],
  ["read no post", "ReadPost", read_post(9701, 2)],
  ["read a hidden post", "ReadPost", read_post(9701, 2), { user: "user1", options: PRIVATE }],
  ["read a deleted topic's post", "ReadPost", read_post(9704, 1), { user: "admin", options: PRIVATE }],
  ["excerpt a phrase", "ReadPost", read_post(9705, 1, excerpt_query: "puppy stayed perfectly still", max_content_tokens: 500)],
  ["excerpt terms", "ReadPost", read_post(9705, 2, excerpt_query: "aunt puppy video camera", max_content_tokens: 500)],
  ["excerpt without spaces", "ReadPost", read_post(9705, 3, excerpt_query: "日本語", max_content_tokens: 500)],
  ["excerpt nothing", "ReadPost", read_post(9705, 1, excerpt_query: "absent zebras", max_content_tokens: 500)],
  ["head and tail", "ReadPost", read_post(9705, 1, max_content_tokens: 123)],
  ["categories", "ListCategories", {}],
  ["categories as an admin", "ListCategories", {}, { user: "admin", options: PRIVATE }],
  ["categories as a member", "ListCategories", {}, { user: "user1", options: PRIVATE, sql: [JOIN] }],
  ["tags", "ListTags", {}],
  ["tags as a member", "ListTags", {}, { user: "user1", options: PRIVATE, sql: STATS }],
  ["tags as an admin", "ListTags", {}, { user: "admin", options: PRIVATE, sql: STATS }],
  ["time in Tokyo", "Time", { timezone: "Asia/Tokyo" }],
  ["time by Rails' name", "Time", { timezone: "Hawaii" }],
  ["time in UTC", "Time", { timezone: "UTC" }],
  ["time in Abidjan", "Time", { timezone: "Africa/Abidjan" }],
  ["time nowhere", "Time", { timezone: "Nowhere/Else" }],
  ["pick one", "RandomPicker", { options: ["apple"] }],
  ["pick of each", "RandomPicker", { options: ["apple", "3-3", "tue, tue"] }],
]

# Groups 9701 (its members seen by members), 9702 (seen by its owners) and
# 9703 (open to all, with a flair and a bio), with posts by their members.
GROUPS = [
  "UPDATE topics SET created_at = '2026-03-04 15:06:07', last_posted_at = '2026-03-06 15:06:07', bumped_at = '2026-03-06 15:06:07'::timestamp + id * interval '1 minute' WHERE id BETWEEN 9701 AND 9705",
  "INSERT INTO groups (id, name, full_name, title, visibility_level, members_visibility_level, public_admission, public_exit, allow_membership_requests, bio_raw, bio_cooked, flair_icon, user_count, created_at, updated_at) VALUES " \
    "(9701, 'Gardeners', 'The gardeners', NULL, 0, 2, false, false, true, NULL, NULL, NULL, 2, now(), now()), " \
    "(9702, 'keepers', NULL, 'Keeper', 4, 4, false, false, false, NULL, NULL, NULL, 1, now(), now()), " \
    "(9703, 'walkers', 'Dog walkers', NULL, 0, 0, true, true, false, 'We **walk** :dog:', '<p>We <strong>walk</strong> dogs, ' || repeat('far and wide ', 30) || '</p>', 'paw', 3, now(), now())",
  "INSERT INTO group_users (group_id, user_id, owner, created_at, updated_at) SELECT g.id, u.id, g.owner, '2026-03-01 10:00:00'::timestamp + u.id * interval '1 hour', now() " \
    "FROM users u, (VALUES (9701, 'user1', false), (9701, 'admin', true), (9702, 'admin', true), (9703, 'user1', true), (9703, 'admin', false), (9703, 'system', false)) g (id, username, owner) WHERE u.username = g.username",
  "UPDATE users SET last_seen_at = '2026-03-07 01:02:03', last_posted_at = '2026-03-06 01:02:03' WHERE username IN ('user1', 'admin')",
].freeze
REPLIES = [
  *GROUPS,
  "INSERT INTO posts (id, topic_id, user_id, post_number, reply_to_post_number, raw, cooked, post_type, reply_count, created_at, updated_at, last_version_at, sort_order) " \
    "SELECT p.id, 9701, u.id, p.number, p.to_number, p.raw, '<p>' || p.raw || '</p>', p.type, 0, '2026-03-08 15:06:07', '2026-03-08 15:06:07', now(), p.number " \
    "FROM (VALUES (97014, 4, 1, 'first answer', 1, 'user1'), (97015, 5, 4, 'answer to the answer', 1, 'admin'), (97016, 6, 1, 'staff answer', 4, 'admin')) p (id, number, to_number, raw, type, username) JOIN users u ON u.username = p.username",
  "INSERT INTO post_replies (post_id, reply_post_id, created_at, updated_at) VALUES (97011, 97014, now(), now()), (97014, 97015, now(), now()), (97011, 97016, now(), now())",
].freeze
VIEWS =
  "INSERT INTO topic_view_stats (topic_id, viewed_at, anonymous_views, logged_in_views) VALUES " \
    "(9701, '2026-03-04', 5, 2), (9701, '2026-03-05', 0, 1), (9701, '2026-03-09', 7, 0), (9702, '2026-03-04', 1, 1)"
AS_USER = { user: "user1", options: PRIVATE }.freeze
AS_ADMIN = { user: "admin", options: PRIVATE }.freeze

CASES.push(
  ["latest topics", "ListTopics", {}, { sql: GROUPS }],
  ["latest topics, two", "ListTopics", { limit: 2 }, { sql: GROUPS }],
  ["latest topics as a member", "ListTopics", {}, { **AS_USER, sql: [JOIN, *GROUPS] }],
  ["latest topics as an admin", "ListTopics", {}, { **AS_ADMIN, sql: GROUPS }],
  ["too many topics", "ListTopics", { limit: 51 }],
  ["no topics", "ListTopics", { limit: 0 }],
  ["topics by a word", "ListTopics", { limit: "ten" }],
  ["topics with more", "ListTopics", { page: 2 }],
  ["latest posts", "ListLatestPosts", {}, { sql: REPLIES }],
  ["latest replies", "ListLatestPosts", { replies_only: true }, { sql: REPLIES }],
  ["latest posts before", "ListLatestPosts", { before_post_id: 97014 }, { sql: REPLIES }],
  ["latest posts as an admin", "ListLatestPosts", {}, { **AS_ADMIN, sql: REPLIES }],
  ["latest posts without names", "ListLatestPosts", { before_post_id: 97012 }, { sql: REPLIES, settings: { enable_names: false } }],
  ["reply ids", "GetPostReplies", { post_id: 97011 }, { sql: REPLIES }],
  ["reply ids as an admin", "GetPostReplies", { post_id: 97011 }, { **AS_ADMIN, sql: REPLIES }],
  ["direct replies", "GetPostReplies", { post_id: 97011, mode: "direct_replies" }, { sql: REPLIES }],
  ["direct replies after", "GetPostReplies", { post_id: 97011, mode: "direct_replies", after_post_number: 4 }, { **AS_ADMIN, sql: REPLIES }],
  ["reply history", "GetPostReplies", { post_id: 97015, mode: "reply_history" }, { sql: REPLIES }],
  ["replies in no mode", "GetPostReplies", { post_id: 97011, mode: "sideways" }, { sql: REPLIES }],
  ["replies to a hidden post", "GetPostReplies", { post_id: 97012 }, { sql: REPLIES }],
  ["replies to a private post", "GetPostReplies", { post_id: 97021 }],
  ["replies to nothing", "GetPostReplies", { post_id: 1_234_567 }],
  ["view stats", "GetTopicViewStats", { topic_id: 9701, from: "2026-03-01", to: "2026-03-08" }, { sql: [VIEWS] }],
  ["view stats since", "GetTopicViewStats", { topic_id: 9701, from: "2026-03-05" }, { sql: [VIEWS] }],
  ["view stats on no day", "GetTopicViewStats", { topic_id: 9701, from: "2026-02-31" }],
  ["view stats backwards", "GetTopicViewStats", { topic_id: 9701, from: "2026-03-08", to: "2026-03-01" }, { sql: [VIEWS] }],
  ["view stats of a private topic", "GetTopicViewStats", { topic_id: 9702 }],
  ["view stats of a deleted topic", "GetTopicViewStats", { topic_id: 9704 }, AS_ADMIN],
  ["tag groups", "SearchTagGroups", {}],
  ["tag groups as an admin", "SearchTagGroups", {}, AS_ADMIN],
  ["tag groups by name", "SearchTagGroups", { q: " STAFF ", names: ["staff only"], limit: 1 }, AS_ADMIN],
  ["tag groups by a pattern", "SearchTagGroups", { q: "s%y" }, AS_ADMIN],
  ["tag groups by no names", "SearchTagGroups", { names: [] }],
  ["tag groups without tags", "SearchTagGroups", {}, { settings: { tagging_enabled: false } }],
  ["groups", "ListGroups", {}, { sql: GROUPS }],
  ["groups as a member", "ListGroups", {}, { **AS_USER, sql: GROUPS }],
  ["groups as an admin", "ListGroups", { limit: 4, page: 1, order: "name", ascending: false }, { **AS_ADMIN, sql: GROUPS }],
  ["groups by size", "ListGroups", { order: "user_count", ascending: false }, { **AS_ADMIN, sql: GROUPS }],
  ["groups by a hidden size", "ListGroups", { order: "user_count", ascending: false }, { sql: GROUPS }],
  ["groups filtered", "ListGroups", { filter: "WALK", type: "public" }, { sql: GROUPS }],
  ["groups of a user", "ListGroups", { username: "USER1" }, { sql: GROUPS }],
  ["groups of nobody", "ListGroups", { username: "nobody" }],
  ["my groups", "ListGroups", { type: "owner" }, { **AS_USER, sql: GROUPS }],
  ["my groups as nobody", "ListGroups", { type: "my" }],
  ["groups of no type", "ListGroups", { type: "secret", order: "size" }],
  ["groups without a directory", "ListGroups", {}, { settings: { enable_group_directory: false } }],
  ["a group", "GetGroup", { name: " WALKERS " }, { sql: GROUPS }],
  ["a group by id", "GetGroup", { id: 9703 }, { **AS_USER, sql: GROUPS }],
  ["a group as an admin", "GetGroup", { id: 9701 }, { **AS_ADMIN, sql: GROUPS }],
  ["an automatic group", "GetGroup", { name: "moderators" }],
  ["a hidden group", "GetGroup", { name: "keepers" }, { **AS_USER, sql: GROUPS }],
  ["a group by both", "GetGroup", { id: 9703, name: "walkers" }, { sql: GROUPS }],
  ["no group", "GetGroup", {}],
  ["a group by a word", "GetGroup", { id: "walkers", name: 7 }],
  ["group members", "ListGroupMembers", { name: "walkers" }, { sql: GROUPS }],
  ["group members as a member", "ListGroupMembers", { name: "gardeners", order: "added_at", ascending: false }, { **AS_USER, sql: GROUPS }],
  ["group members filtered", "ListGroupMembers", { name: "walkers", filter: "user1,nobody" }, { **AS_ADMIN, sql: GROUPS }],
  ["group members by last seen", "ListGroupMembers", { name: "walkers", order: "last_seen_at", limit: 1, offset: 1 }, { sql: GROUPS }],
  ["group members unseen", "ListGroupMembers", { name: "gardeners" }, { sql: GROUPS }],
  ["group members of nothing", "ListGroupMembers", {}],
  ["group members with hidden profiles", "ListGroupMembers", { name: "walkers" }, { sql: [*GROUPS, "UPDATE user_options SET hide_profile = true"] }],
  ["group members inactive", "ListGroupMembers", { name: "walkers" }, { sql: [*GROUPS, "UPDATE users SET active = false WHERE username = 'user1'"] }],
  ["group posts", "ListGroupPosts", { name: "walkers" }, { sql: REPLIES }],
  ["group posts, a page", "ListGroupPosts", { name: "walkers", limit: 2, before_post_id: 97015 }, { sql: REPLIES }],
  ["group posts in a category", "ListGroupPosts", { name: "walkers", category_id: 9702 }, { **AS_USER, sql: [JOIN, *REPLIES] }],
  ["group posts before a time", "ListGroupPosts", { name: "walkers", before: "2026-03-05T00:00:00Z", limit: 3 }, { sql: REPLIES }],
  ["group posts before both", "ListGroupPosts", { name: "walkers", before_post_id: 5, before: "2026-03-05T00:00:00Z" }, { sql: REPLIES }],
  ["group posts before no time", "ListGroupPosts", { name: "walkers", before: "soon" }, { sql: REPLIES }],
  ["group posts unseen", "ListGroupPosts", { name: "gardeners" }, { sql: REPLIES }],
  ["everything wrong", "ListGroupMembers", { limit: 0, extra: 1, order: 5, filter: "", "a/b~c" => 2 }],
  ["more than five wrong", "ListGroups", { page: -1, limit: 101, order: "x", ascending: "yes", filter: "", type: 3 }],
  ["names wrong", "SearchTagGroups", { names: ["", 5, "x" * 101], q: "q" * 251 }],
  ["a whole float", "ListTopics", { limit: 2.0 }, { sql: GROUPS }],
  ["a null", "ListTopics", { limit: nil }],
  ["group posts before a local time", "ListGroupPosts", { name: "walkers", before: "2026-03-08t17:06:08.5+02:00", limit: 1 }, { sql: REPLIES }],
  ["group posts before a day", "ListGroupPosts", { name: "walkers", before: "2026-03-05" }],
  ["reply history from the end", "GetPostReplies", { post_id: 97015, mode: "reply_history" }, { **AS_ADMIN, sql: REPLIES, settings: { max_reply_history: 5 } }],
)

# What user1 and user2 did: in the open, in the inner room, in a message, in
# an unlisted topic, by whisper, and in posts since hidden or deleted.
ACTIONS = [
  "DELETE FROM user_actions",
  "INSERT INTO topics (id, title, fancy_title, slug, user_id, last_post_user_id, category_id, archetype, visible, bumped_at, created_at, updated_at, posts_count, highest_post_number, highest_staff_post_number) " \
    "SELECT 9706, 'Kept off the lists', 'Kept off the lists', 'kept-off-the-lists', id, id, 9701, 'regular', false, now(), now(), now(), 1, 1, 1 FROM users WHERE username = 'user1'",
  "INSERT INTO posts (id, topic_id, user_id, post_number, raw, cooked, post_type, deleted_at, created_at, updated_at, last_version_at, sort_order) " \
    "SELECT p.id, p.topic, u.id, p.number, p.raw, '<p>' || p.raw || '</p>', 1, p.gone, now(), now(), now(), p.number " \
    "FROM (VALUES (97061, 9706, 1, 'unlisted words', NULL::timestamp), (97054, 9705, 4, 'thrown away', '2026-03-20 00:00:00'), (97055, 9705, 5, 'thanks @user1 :dog:', NULL)) p (id, topic, number, raw, gone) " \
    "JOIN users u ON u.username = CASE p.id WHEN 97055 THEN 'user2' ELSE 'user1' END",
  "UPDATE posts SET created_at = '2026-03-04 15:06:07'::timestamp + (id - 97000) * interval '1 minute' WHERE topic_id BETWEEN 9701 AND 9706",
  "INSERT INTO user_actions (id, action_type, user_id, target_topic_id, target_post_id, acting_user_id, created_at, updated_at) " \
    "SELECT 9700 + a.hour, a.type, u.id, a.topic, a.post, acting.id, '2026-03-10 00:00:00'::timestamp + a.hour * interval '1 hour', now() " \
    "FROM (VALUES (4, 'user1', 9701, -1, 'user1', 1), (5, 'user1', 9705, 97052, 'user1', 2), (5, 'user1', 9701, 97012, 'user1', 3), (5, 'user1', 9701, 97013, 'user1', 4), " \
    "(4, 'user1', 9702, -1, 'user1', 5), (12, 'user1', 9703, -1, 'user1', 6), (4, 'user1', 9704, -1, 'user1', 7), (2, 'user1', 9701, 97011, 'admin', 8), " \
    "(2, 'user1', 9705, 97051, 'user2', 9), (1, 'user1', 9705, 97055, 'user1', 10), (4, 'user1', 9706, -1, 'user1', 11), (5, 'user1', 9705, 97054, 'user1', 12), " \
    "(7, 'user1', 9705, 97055, 'user2', 13), (11, 'user1', 9705, 97053, 'admin', 14), (5, 'user2', 9705, 97055, 'user2', 15), (1, 'user2', 9705, 97051, 'user2', 16), (2, 'user1', 9705, 97052, 'admin', 17)) " \
    "a (type, username, topic, post, acting, hour) JOIN users u ON u.username = a.username JOIN users acting ON acting.username = a.acting",
].freeze
IGNORING =
  "INSERT INTO ignored_users (user_id, ignored_user_id, expiring_at, created_at, updated_at) " \
    "SELECT u.id, i.id, '2100-01-01', now(), now() FROM users u, users i WHERE u.username = 'user1' AND i.username = 'user2'"
MODERATING = [
  "UPDATE users SET moderator = true WHERE username = 'user2'",
  "INSERT INTO group_users (group_id, user_id, created_at, updated_at) SELECT g.id, u.id, now(), now() FROM groups g, users u WHERE g.id IN (2, 3) AND u.username = 'user2'",
].freeze
HIDING = "UPDATE user_options SET hide_profile = true WHERE user_id = (SELECT id FROM users WHERE username = 'user1')"
PROFILE = [
  "UPDATE users SET created_at = '2026-01-02 03:04:05.678', name = 'One, the First' WHERE username = 'user1'",
  "UPDATE user_profiles SET bio_raw = 'I **walk** dogs. ' || repeat('Far and wide. ', 50) WHERE user_id = (SELECT id FROM users WHERE username = 'user1')",
].freeze
DIRECTORY = [
  "DELETE FROM directory_items",
  "INSERT INTO directory_items (period_type, user_id, likes_received, likes_given, topics_entered, topic_count, post_count, days_visited, posts_read, created_at, updated_at) " \
    "SELECT p.type, u.id, d.received, d.given, 3, 4, d.posts, 6, 7, now(), now() FROM (VALUES (1), (4)) p (type), " \
    "(VALUES ('admin', 5, 1, 30), ('user1', 9, 2, 20), ('user2', 1, 3, 10)) d (username, received, given, posts) JOIN users u ON u.username = d.username ORDER BY p.type, u.id",
].freeze
HEIGHTS = [
  "INSERT INTO user_fields (id, name, description, field_type_enum, show_on_profile, created_at, updated_at) VALUES (9700, 'height', 'How tall', 6, true, now(), now())",
  "INSERT INTO user_custom_fields (user_id, name, value, created_at, updated_at) SELECT u.id, 'user_field_9700', h.value, now(), now() " \
    "FROM (VALUES ('admin', '10'), ('user1', 'tall'), ('user2', '9')) h (username, value) JOIN users u ON u.username = h.username",
].freeze
AS_OTHER = { user: "user2", options: PRIVATE }.freeze

CASES.push(
  ["a user", "GetUser", { username: "USER1" }, { sql: PROFILE }],
  ["a user without names", "GetUser", { username: "user1" }, { sql: PROFILE, settings: { enable_names: false } }],
  ["an admin's profile", "GetUser", { username: "admin" }, { sql: ["UPDATE users SET created_at = '2026-01-01 00:00:00'"] }],
  ["nobody", "GetUser", { username: "nobody" }],
  ["a hidden profile", "GetUser", { username: "user1" }, { sql: [*PROFILE, HIDING] }],
  ["my hidden profile", "GetUser", { username: "user1" }, { **AS_USER, sql: [*PROFILE, HIDING] }],
  ["a hidden profile as an admin", "GetUser", { username: "user1" }, { **AS_ADMIN, sql: [*PROFILE, HIDING] }],
  ["an inactive user", "GetUser", { username: "user1" }, { sql: [*PROFILE, "UPDATE users SET active = false WHERE username = 'user1'"] }],
  ["profiles closed to the public", "GetUser", { username: "user1" }, { sql: PROFILE, settings: { hide_user_profiles_from_public: true } }],
  ["a user by a number", "GetUser", { username: 5 }],
  ["a summary", "GetUserSummary", { username: "user1" }, { sql: ACTIONS }],
  ["my summary", "GetUserSummary", { username: "user1" }, { **AS_USER, sql: [JOIN, *ACTIONS] }],
  ["a summary as an admin", "GetUserSummary", { username: "user1" }, { **AS_ADMIN, sql: ACTIONS }],
  ["a summary without the tab", "GetUserSummary", { username: "user1" }, { sql: ACTIONS, settings: { hide_user_activity_tab: true } }],
  ["a summary as an admin without the tab", "GetUserSummary", { username: "user1" }, { **AS_ADMIN, sql: ACTIONS, settings: { hide_user_activity_tab: true } }],
  ["a summary without badges", "GetUserSummary", { username: "user2" }, { sql: ACTIONS, settings: { enable_badges: false, enable_names: false } }],
  ["a hidden summary", "GetUserSummary", { username: "user1" }, { sql: [HIDING] }],
  ["a user's posts", "ListUserPosts", { username: "user1" }, { sql: ACTIONS }],
  ["a user's posts, a page", "ListUserPosts", { username: "user1", limit: 1, page: 1 }, { sql: ACTIONS }],
  ["my posts", "ListUserPosts", { username: "user1" }, { **AS_USER, sql: [JOIN, *ACTIONS] }],
  ["a user's posts as another", "ListUserPosts", { username: "user1" }, { **AS_OTHER, sql: ACTIONS }],
  ["a user's posts as a moderator", "ListUserPosts", { username: "user1" }, { **AS_OTHER, sql: [*MODERATING, *ACTIONS] }],
  ["a user's posts as an admin", "ListUserPosts", { username: "user1" }, { **AS_ADMIN, sql: ACTIONS }],
  ["an ignored user's posts", "ListUserPosts", { username: "user2" }, { **AS_USER, sql: [IGNORING, *ACTIONS] }],
  ["posts without the tab", "ListUserPosts", { username: "user1" }, { sql: ACTIONS, settings: { hide_user_activity_tab: true } }],
  ["a user's posts wrong", "ListUserPosts", { username: "", limit: 51, page: -1 }],
  ["activity", "ListUserActions", { username: "user1" }, { sql: ACTIONS }],
  ["my activity", "ListUserActions", { username: "user1" }, { **AS_USER, sql: [JOIN, *ACTIONS] }],
  ["my activity, ignoring", "ListUserActions", { username: "user1" }, { **AS_USER, sql: [IGNORING, *ACTIONS] }],
  ["activity as another", "ListUserActions", { username: "user1" }, { **AS_OTHER, sql: ACTIONS }],
  ["activity as a moderator", "ListUserActions", { username: "user1" }, { **AS_OTHER, sql: [*MODERATING, *ACTIONS] }],
  ["activity as an admin", "ListUserActions", { username: "user1" }, { **AS_ADMIN, sql: ACTIONS }],
  ["activity, a page", "ListUserActions", { username: "user1", limit: 3, offset: 2 }, { **AS_ADMIN, sql: ACTIONS }],
  ["activity by another", "ListUserActions", { username: "user1", acting_username: "ADMIN" }, { **AS_USER, sql: ACTIONS }],
  ["activity of two types", "ListUserActions", { username: "user1", action_types: %w[topics likes] }, { sql: ACTIONS }],
  ["private activity", "ListUserActions", { username: "user1", action_types: %w[was_liked] }, { sql: ACTIONS }],
  ["my messages", "ListUserActions", { username: "user1", action_types: %w[private_messages_sent] }, { **AS_USER, sql: ACTIONS }],
  ["messages as an admin", "ListUserActions", { username: "user1", action_types: %w[private_messages_sent topics] }, { **AS_ADMIN, sql: ACTIONS }],
  ["activity without mentions", "ListUserActions", { username: "user1" }, { **AS_USER, sql: ACTIONS, settings: { enable_mentions: false } }],
  ["activity without the tab", "ListUserActions", { username: "user1" }, { **AS_OTHER, sql: ACTIONS, settings: { hide_user_activity_tab: true } }],
  ["activity wrong", "ListUserActions", { username: "user1", action_types: %w[likes likes secrets], limit: 101 }],
  ["activity of no types", "ListUserActions", { action_types: [] }],
  ["the directory", "ListDirectoryItems", { period: "weekly" }, { sql: DIRECTORY }],
  ["the directory of all time", "ListDirectoryItems", { period: "all", limit: 2 }, { **AS_USER, sql: DIRECTORY }],
  ["the directory's end", "ListDirectoryItems", { period: "all", limit: 2, page: 1, order: "post_count", ascending: true }, { sql: DIRECTORY }],
  ["the directory of a group", "ListDirectoryItems", { period: "weekly", group: "walkers" }, { sql: [*GROUPS, *DIRECTORY] }],
  ["the directory of an unseen group", "ListDirectoryItems", { period: "weekly", group: "Gardeners" }, { sql: [*GROUPS, *DIRECTORY] }],
  ["the directory of no group", "ListDirectoryItems", { period: "weekly", group: "nothing" }, { sql: DIRECTORY }],
  ["the directory without some", "ListDirectoryItems", { period: "weekly", exclude_groups: %w[walkers Gardeners], exclude_usernames: ["USER2", "a,b"] }, { sql: [*GROUPS, *DIRECTORY] }],
  ["the directory by name", "ListDirectoryItems", { period: "weekly", name: "user", order: "username" }, { sql: DIRECTORY }],
  ["the directory by username", "ListDirectoryItems", { period: "weekly", username: "User2" }, { sql: DIRECTORY, settings: { enable_names: false } }],
  ["the directory without a column", "ListDirectoryItems", { period: "weekly", order: "likes_given" }, { sql: [*DIRECTORY, "UPDATE directory_columns SET enabled = false WHERE name = 'likes_given'"] }],
  ["the directory by a number", "ListDirectoryItems", { period: "weekly", order: "height", ascending: true }, { sql: [*DIRECTORY, *HEIGHTS] }],
  ["no directory", "ListDirectoryItems", { period: "weekly" }, { settings: { enable_user_directory: false } }],
  ["the directory wrong", "ListDirectoryItems", { period: "hourly", order: "Likes!", page: 11, limit: 0 }],
  ["users", "ListUsers", { limit: 3 }],
  ["users by a word", "ListUsers", { query: " USER1 " }],
  ["users by a pattern", "ListUsers", { query: "user_" }],
  ["users by a name", "ListUsers", { query: "the first" }, { sql: PROFILE }],
  ["users by a name without names", "ListUsers", { query: "the first" }, { sql: PROFILE, settings: { enable_names: false } }],
  ["users of groups", "ListUsers", { groups: ["walkers", "9703,moderators"] }, { sql: GROUPS }],
  ["users of an unseen group", "ListUsers", { groups: %w[walkers Gardeners nothing 9702] }, { sql: GROUPS }],
  ["users of an unseen group as an admin", "ListUsers", { groups: %w[Gardeners keepers] }, { **AS_ADMIN, sql: GROUPS }],
  ["users who may post", "ListUsers", { category_name: "amazing-cat", limit: 2 }],
  ["users who may post indoors", "ListUsers", { category_name: "inner room" }, { **AS_ADMIN, sql: [JOIN] }],
  ["users of a hidden category", "ListUsers", { category_name: "inner room" }],
  ["users of no category", "ListUsers", { category_name: "nowhere" }],
  ["users suspended", "ListUsers", { suspended: true }, { sql: ["UPDATE users SET suspended_till = '2100-01-01', suspended_at = now() WHERE username = 'user2'"] }],
  ["users inactive", "ListUsers", { active: "false" }, { sql: ["UPDATE users SET active = false WHERE username = 'user2'"] }],
  ["users staged", "ListUsers", { staged: true, suspended: false }, { sql: ["UPDATE users SET staged = true WHERE username = 'user2'"] }],
  ["users unreal", "ListUsers", { real: false }, { sql: ["INSERT INTO anonymous_users (user_id, master_user_id, active, created_at, updated_at) SELECT u.id, m.id, true, now(), now() FROM users u, users m WHERE u.username = 'user2' AND m.username = 'user1'"] }],
  ["no users", "ListUsers", { limit: 0 }],
  ["users by a wordy limit", "ListUsers", { limit: "2 or so" }],
)

class Reads
  attr_reader :reads

  def initialize
    @reads = {}
  end

  def record_forum_reader(id)
    @reads[:reader] = id
  end

  def record_forum_reads(**ids)
    ids.each { |key, list| @reads[key] = ((@reads[key] || []) | list.to_a).sort }
  end
end

model =
  LlmModel.new(
    display_name: "Stand-in",
    name: "stand-in",
    provider: "open_ai",
    tokenizer: "DiscourseAi::Tokenizer::OpenAiTokenizer",
    max_prompt_tokens: 32_000,
    url: "https://example.com",
  )
llm = DiscourseAi::Completions::Llm.proxy(model)
recorded = []

ActiveRecord::Base.transaction do
  DB.exec(File.read(sql_path))
  SiteSetting.tagging_enabled = true
  Post.with_deleted.where(topic_id: 9701..9705).find_each { |p| SearchIndexer.index(p, force: true) }

  CASES.each do |name, tool, parameters, spec|
    spec ||= {}
    ActiveRecord::Base.transaction(requires_new: true) do
      (spec[:sql] || []).each { |sql| DB.exec(sql) }
      settings = {
        tagging_enabled: true,
        enable_group_directory: true,
        enable_names: true,
        pm_tags_allowed_for_groups: "",
        enable_user_directory: true,
        enable_badges: true,
        enable_mentions: true,
        hide_user_activity_tab: false,
        hide_user_profiles_from_public: false,
      }
      settings.merge(spec[:settings] || {}).each { |key, value| SiteSetting.set(key, value) }
      reads = Reads.new
      context =
        DiscourseAi::Agents::BotContext.new(
          user: spec[:user] && User.find_by(username: spec[:user]),
        )
      context.define_singleton_method(:history_snapshot) { reads }
      running =
        TOOLS.const_get(tool).new(
          parameters.dup,
          bot_user: Discourse.system_user,
          llm: llm,
          context: context,
          agent_options: spec[:options] || {},
        )
      out = { result: running.invoke { |*| } }
      out[:summary] = running.summary
      out[:details] = running.details
      out[:reads] = reads.reads
      recorded << JSON.parse(out.to_json.gsub(Discourse.base_url, "BASE_URL"))
      raise ActiveRecord::Rollback
    end
  end
  raise ActiveRecord::Rollback
end
SiteSetting.refresh!

cases =
  CASES.map do |name, tool, parameters, spec|
    { name: name, tool: tool, parameters: parameters, **(spec || {}) }
  end
File.write(out_path, JSON.pretty_generate({ cases: cases, recorded: recorded }) + "\n")
puts "#{recorded.length} results"
