# frozen_string_literal: true

# Record how discourse-ai reads a topic back as a prompt's messages
# (PromptMessagesBuilder.messages_from_post) and what earlier replies'
# evidence it gives again (HistorySnapshot), for
# tests/ai_histories_recorded.rs to compare with. Both sides run the same
# SQL, so even the digests are compared. Everything is rolled back.
# scripts/record-ai-histories runs it on the reference agent.

out_path = ARGV[0]

ALICE = 900_001
BOB = 900_002
BOT = 900_003
CAROL = 900_004
PM = 900_001
PUBLIC = 900_002
SECRET = 900_003
TAGGED_PM = 900_004
GROUP = 900_001
MODERATORS_GROUP = 900_002
CATEGORY = 900_001
SECRET_CATEGORY = 900_002
TAG = 900_001
ACK = DiscourseAi::Completions::PromptMessagesBuilder::COMPRESSED_CONTEXT_ACK

def at(minutes)
  "now() - interval '#{minutes} minutes'"
end

def user(id, name, extra = {})
  columns = { trust_level: 1, active: true, approved: true, name: "#{name.capitalize} N" }.merge(extra)
  age = columns.delete(:age) || 60 * 24 * 500
  posts = columns.delete(:posts) || 0
  names = columns.keys.join(", ")
  values = columns.values.map { |v| ActiveRecord::Base.connection.quote(v) }.join(", ")
  [
    "INSERT INTO users (id, username, username_lower, created_at, updated_at, #{names}) VALUES (#{id}, '#{name}', '#{name}', #{at(age)}, now(), #{values})",
    "INSERT INTO user_stats (user_id, new_since, post_count) VALUES (#{id}, now(), #{posts})",
  ]
end

def topic(id, title, category: nil, users: [], author: ALICE)
  pm = category.nil?
  [
    "INSERT INTO topics (id, title, slug, fancy_title, user_id, last_post_user_id, archetype, subtype, category_id, posts_count, bumped_at, created_at, updated_at) VALUES (#{id}, '#{title}', 'a-topic', '#{title}', #{author}, #{author}, '#{pm ? "private_message" : "regular"}', #{pm ? "'user_to_user'" : "NULL"}, #{category || "NULL"}, 4, now(), now(), now())",
    *users.map do |u|
      "INSERT INTO topic_allowed_users (user_id, topic_id, created_at, updated_at) VALUES (#{u}, #{id}, now(), now())"
    end,
  ]
end

def post(id, topic, number, author, raw, extra = {})
  columns = { post_type: 1, hidden: false }.merge(extra)
  age = columns.delete(:age) || 100 - number
  "INSERT INTO posts (id, topic_id, post_number, sort_order, user_id, raw, cooked, created_at, updated_at, last_version_at, #{columns.keys.join(", ")}) VALUES (#{id}, #{topic}, #{number}, #{number}, #{author}, #{ActiveRecord::Base.connection.quote(raw)}, '', #{at(age)}, now(), now(), #{columns.values.map { |v| ActiveRecord::Base.connection.quote(v) }.join(", ")})"
end

def group(id, name, *users)
  [
    "INSERT INTO groups (id, name, created_at, updated_at) VALUES (#{id}, '#{name}', now(), now())",
    *users.map { |u| member(id, u) },
  ]
end

def member(group, user)
  "INSERT INTO group_users (group_id, user_id, created_at, updated_at) VALUES (#{group}, #{user}, now(), now())"
end

def grant(category, group, type = 1)
  "INSERT INTO category_groups (category_id, group_id, permission_type, created_at, updated_at) VALUES (#{category}, #{group}, #{type}, now(), now())"
end

def category(id, name, restricted)
  "INSERT INTO categories (id, name, name_lower, slug, user_id, read_restricted, created_at, updated_at) VALUES (#{id}, '#{name}', '#{name.downcase}', '#{name.downcase}', -1, #{restricted}, now(), now())"
end

def upload(id, name, sha1, extra = {})
  columns = { secure: false }.merge(extra)
  "INSERT INTO uploads (id, user_id, original_filename, filesize, url, extension, sha1, created_at, updated_at, #{columns.keys.join(", ")}) VALUES (#{id}, #{ALICE}, '#{name}', 10, '/uploads/default/#{name}', '#{File.extname(name).delete(".")}', '#{sha1}', now(), now(), #{columns.values.join(", ")})"
end

def attach(upload, post)
  "INSERT INTO upload_references (upload_id, target_type, target_id, created_at, updated_at) VALUES (#{upload}, 'Post', #{post}, now(), now())"
end

SETUP = [
  "DELETE FROM category_groups",
  *user(ALICE, "alice", posts: 12),
  *user(BOB, "bob", age: 60 * 24 * 40, admin: false, trust_level: 0),
  *user(BOT, "helper_bot", trust_level: 4),
  *user(CAROL, "carol", moderator: true, trust_level: 4, age: 60),
  *group(GROUP, "readers", ALICE),
  category(CATEGORY, "Talk", false),
  category(SECRET_CATEGORY, "Hidden", true),
  grant(SECRET_CATEGORY, GROUP),
  *topic(PM, "A private chat", users: [ALICE, BOT]),
  *topic(PUBLIC, "A public talk", category: CATEGORY),
  *topic(SECRET, "A hidden talk", category: SECRET_CATEGORY),
  *topic(TAGGED_PM, "Another private chat", users: [BOB, ALICE], author: BOB),
  "INSERT INTO tags (id, name, slug, created_at, updated_at) VALUES (#{TAG}, 'ops', 'ops', now(), now())",
  post(900_001, PM, 1, ALICE, "The first request"),
  post(900_002, PM, 2, BOT, "The first answer"),
  post(900_003, PM, 3, ALICE, "The second request"),
  post(900_011, PUBLIC, 1, ALICE, "Opening <b>words</b>", age: 60 * 24 * 40),
  post(900_012, PUBLIC, 2, BOB, "A reply", age: 60 * 30),
  post(900_013, PUBLIC, 3, BOT, "The bot speaks", age: 200),
  post(900_014, PUBLIC, 4, CAROL, "@helper_bot help", age: 5),
  post(900_021, SECRET, 1, ALICE, "Hidden words"),
].freeze

TOOLS = [
  ['{"arguments":{"q":"<x>"}}', "c1", "tool_call", "read", { "message" => "Let me look", "provider_info" => { "anthropic" => { "signature" => "sig" } } }, { "batch_id" => "b" }],
  ['{"found":"the evidence"}', "c1", "tool", "read"],
  ["The first answer", "helper_bot"],
].freeze
CHECKPOINT = [
  ["<compressed_context>What was said before</compressed_context>", nil, "user"],
  [ACK, nil, "model"],
].freeze

def stamp(entries, source: 900_001, reader: ALICE, on: 900_002, reads: nil)
  { stamp: entries, source: source, reader: reader, on: on, reads: reads }
end

def store(entries, on: 900_002)
  { store: entries, on: on }
end

JOIN_BOB = "INSERT INTO topic_allowed_users (user_id, topic_id, created_at, updated_at) VALUES (#{BOB}, #{PM}, now(), now())"
MORE = [
  post(900_004, PM, 4, BOT, "The second answer"),
  post(900_005, PM, 5, ALICE, "The third request"),
].freeze
DELAYED = [
  post(900_104, PM, 4, ALICE, "Said meanwhile"),
  post(900_105, PM, 5, BOT, "The late answer"),
  post(900_106, PM, 6, ALICE, "The next request"),
].freeze
TAG_READS = { tag_ids: [TAG] }.freeze
TAG_GROUP = [
  "INSERT INTO tag_groups (id, name, created_at, updated_at) VALUES (900001, 'ops tags', now(), now())",
  "INSERT INTO tag_group_memberships (tag_id, tag_group_id, created_at, updated_at) VALUES (#{TAG}, 900001, now(), now())",
  "INSERT INTO tag_group_permissions (tag_group_id, group_id, permission_type, created_at, updated_at) VALUES (900001, #{GROUP}, 1, now(), now())",
].freeze
TAG_PM = "INSERT INTO topic_tags (topic_id, tag_id, created_at, updated_at) VALUES (#{TAGGED_PM}, #{TAG}, now(), now())"
WITH_UPLOADS = [
  upload(900_001, "a.png", "a" * 40),
  upload(900_002, "b.pdf", "b" * 40),
  upload(900_003, "c.png", "c" * 40, secure: true, access_control_post_id: 900_021),
  upload(900_004, "d.svg", "d" * 40),
  upload(900_005, "e.png", "e" * 40, secure: true),
  *[900_001, 900_002, 900_003, 900_004, 900_005].map { |id| attach(id, 900_001) },
].freeze
IMAGE_ANSWER = "![x](#{Upload.new(sha1: "a" * 40, extension: "png").short_url})"

# Each runs its steps, then reads the topic up to `latest`.
SCENARIOS = {
  "plain" => {},
  "no_snapshot" => { snapshot: false },
  "topic_style" => { style: "topic" },
  "public" => { latest: 900_014, reader: CAROL, settings: { tagging_enabled: true }, steps: ["INSERT INTO topic_tags (topic_id, tag_id, created_at, updated_at) VALUES (#{PUBLIC}, #{TAG}, now(), now())"] },
  "public_no_snapshot" => { latest: 900_014, reader: CAROL, snapshot: false, settings: { enable_names: false } },
  "public_as_bot" => { latest: 900_014, reader: BOB, style: "bot" },
  "public_long" => { latest: 900_260, reader: ALICE, steps: (1..45).map { |n| post(900_215 + n, PUBLIC, n + 4, n.even? ? ALICE : BOB, "Line #{n}") } },
  "whisper" => { latest: 900_003, steps: ["UPDATE posts SET post_type = 4 WHERE id IN (900001, 900003)"] },
  "small_actions" => { steps: ["UPDATE posts SET post_type = 3 WHERE id = 900002"] },
  "only_answers" => { steps: ["UPDATE posts SET deleted_at = now() WHERE id = 900001"] },
  "only_answers_no_snapshot" => { snapshot: false, steps: ["UPDATE posts SET deleted_at = now() WHERE id = 900001"] },
  "tools" => { steps: [stamp(TOOLS)] },
  "tools_no_snapshot" => { snapshot: false, steps: [stamp(TOOLS)] },
  "tools_in_topic_style" => { style: "topic", steps: [stamp(TOOLS)] },
  "tools_unstamped" => { steps: [store(TOOLS)] },
  "tools_unstamped_shared" => { steps: [store(TOOLS), JOIN_BOB] },
  "tools_of_another" => { latest: 900_005, reader: BOB, steps: [stamp(TOOLS), JOIN_BOB, *MORE] },
  "tools_after_promotion" => { steps: [stamp(TOOLS), "UPDATE users SET trust_level = 3 WHERE id = #{ALICE}", *group(900_005, "more", ALICE)] },
  "tools_after_demotion" => { steps: [stamp(TOOLS), "UPDATE users SET trust_level = 0 WHERE id = #{ALICE}"] },
  "tools_after_leaving" => { steps: [stamp(TOOLS), "DELETE FROM group_users WHERE group_id = #{GROUP}"] },
  "tools_grant_opened" => { steps: [stamp(TOOLS), "DELETE FROM category_groups WHERE category_id = #{SECRET_CATEGORY}", "UPDATE categories SET read_restricted = FALSE WHERE id = #{SECRET_CATEGORY}"] },
  "tools_grant_gone" => { steps: [stamp(TOOLS), "DELETE FROM category_groups WHERE category_id = #{SECRET_CATEGORY}"] },
  "unfinished_tools" => { steps: [stamp([TOOLS[0]])] },
  "unfinished_tools_no_snapshot" => { snapshot: false, steps: [stamp([TOOLS[0]])] },
  "result_alone" => { snapshot: false, steps: [stamp([TOOLS[1], TOOLS[2]])] },
  "old_function" => { steps: [stamp([["x", "f", "function"], ["Kept", "helper_bot"]])] },
  "cancelled_reply" => { steps: [stamp([[nil, "helper_bot"]])] },
  "two_answers" => { steps: [stamp([["One", nil, "model", nil, "thought one"], ["Two", nil, "model", nil, "thought two"]])] },
  "two_signed_answers" => { steps: [stamp([["One", nil, "model", nil, { "thinking" => "t", "thinking_signature" => "s", "redacted_thinking_signature" => "r" }], ["Two", nil, "model"]])] },
  "answers_replaced" => { snapshot: false, steps: [stamp([["One", nil, "model"], ["Two", nil, "model"]])] },
  "two_users" => { latest: 900_005, steps: [JOIN_BOB, post(900_004, PM, 4, BOB, "Bob asks"), post(900_005, PM, 5, ALICE, "Alice asks")] },
  "checkpoint" => { steps: [stamp([*CHECKPOINT, *TOOLS])] },
  "checkpoint_kept" => { latest: 900_005, steps: [stamp([*CHECKPOINT, ["The request at hand", "alice", "user"], *TOOLS], source: 900_003, on: 900_004), *MORE].rotate },
  "checkpoint_late" => { latest: 900_106, steps: [*DELAYED, stamp([*CHECKPOINT, ["The late answer", "helper_bot"]], on: 900_105)] },
  "checkpoint_edited" => { steps: [stamp([*CHECKPOINT, *TOOLS]), "UPDATE posts SET raw = 'Edited' WHERE id = 900001"] },
  "checkpoint_other_reader" => { latest: 900_005, reader: BOB, steps: [stamp([*CHECKPOINT, *TOOLS]), JOIN_BOB, *MORE] },
  "checkpoint_joined" => { latest: 900_005, steps: [stamp([*CHECKPOINT, *TOOLS]), JOIN_BOB, *MORE] },
  "checkpoint_alone" => { steps: [stamp(CHECKPOINT)] },
  "checkpoint_public" => { latest: 900_014, reader: CAROL, style: "bot", steps: [stamp([*CHECKPOINT, *TOOLS], source: 900_012, reader: CAROL, on: 900_013)] },
  "two_checkpoints" => { latest: 900_005, steps: [stamp([*CHECKPOINT, *TOOLS]), *MORE, stamp([["<compressed_context>Newer</compressed_context>", nil, "user"], CHECKPOINT[1], ["Newest", "helper_bot"]], source: 900_003, on: 900_004)] },
  "tags" => { settings: { tagging_enabled: true }, steps: [*TAG_GROUP, stamp(TOOLS, reads: TAG_READS)] },
  "tags_lost" => { settings: { tagging_enabled: true }, steps: [*TAG_GROUP, stamp([*CHECKPOINT, *TOOLS], reads: TAG_READS), "UPDATE tag_group_permissions SET group_id = 3 WHERE tag_group_id = 900001"] },
  "tags_off" => { settings: { tagging_enabled: false }, steps: [stamp(TOOLS, reads: TAG_READS)] },
  "pm_tags" => { settings: { tagging_enabled: true, pm_tags_allowed_for_groups: GROUP.to_s }, steps: [TAG_PM, stamp(TOOLS, reads: { tag_ids: [TAG], pm_topic_ids: [TAGGED_PM] })] },
  "pm_tags_not_allowed" => { settings: { tagging_enabled: true, pm_tags_allowed_for_groups: "" }, steps: [TAG_PM, stamp(TOOLS, reads: { tag_ids: [TAG], pm_topic_ids: [TAGGED_PM] })] },
  "pm_tags_left" => { settings: { tagging_enabled: true, pm_tags_allowed_for_groups: GROUP.to_s }, steps: [TAG_PM, stamp(TOOLS, reads: { tag_ids: [TAG], pm_topic_ids: [TAGGED_PM] }), "DELETE FROM topic_allowed_users WHERE topic_id = #{TAGGED_PM} AND user_id = #{ALICE}"] },
  "categories" => { steps: [stamp(TOOLS, reads: { category_ids: [CATEGORY, SECRET_CATEGORY] })] },
  "categories_lost" => { steps: [stamp(TOOLS, reads: { category_ids: [CATEGORY, SECRET_CATEGORY] }), "UPDATE categories SET read_restricted = TRUE WHERE id = #{CATEGORY}"] },
  "hidden_own" => { steps: ["UPDATE posts SET hidden = TRUE WHERE id = 900001"] },
  "hidden_other" => { latest: 900_005, reader: BOB, steps: [JOIN_BOB, *MORE, "UPDATE posts SET hidden = TRUE WHERE id = 900001"] },
  "hidden_moderated" => { latest: 900_014, reader: BOB, style: "bot", settings: { enable_category_group_moderation: true }, steps: [*group(MODERATORS_GROUP, "talk_mods", BOB), "INSERT INTO category_moderation_groups (category_id, group_id, created_at, updated_at) VALUES (#{CATEGORY}, #{MODERATORS_GROUP}, now(), now())", "UPDATE posts SET hidden = TRUE WHERE id = 900011"] },
  "not_visible" => { latest: 900_021, reader: BOB },
  "uploads" => { steps: WITH_UPLOADS },
  "uploads_images_only" => { documents: false, steps: WITH_UPLOADS },
  "uploads_none" => { images: false, documents: false, steps: WITH_UPLOADS },
  "uploads_hidden" => { latest: 900_005, reader: BOB, steps: [*WITH_UPLOADS, JOIN_BOB, *MORE] },
  "uploads_in_answers" => { steps: [*WITH_UPLOADS, attach(900_001, 900_002), stamp([["See #{IMAGE_ANSWER}", nil, "model"], [["Look", { "upload_id" => 900_005 }, { "upload_id" => 900_001 }], nil, "model"]])] },
  "many_uploads" => { snapshot: false, latest: 900_004, steps: [*WITH_UPLOADS, *(10..15).map { |n| upload(900_000 + n, "u#{n}.png", n.to_s * 20) }, post(900_004, PM, 4, ALICE, "More pictures"), *(10..15).map { |n| attach(900_000 + n, 900_004) }] },
}.freeze

def reader(id)
  User.find(id).guardian
end

BOTS = %w[helper_bot].freeze
SNAPSHOT = DiscourseAi::Completions::HistorySnapshot
ERROR = DiscourseAi::Completions::ContextPreparation::Error

def snapshot(post_id, reader_id)
  SNAPSHOT.post(Post.find(post_id), guardian: reader(reader_id), bot_usernames: BOTS)
end

def keep(entries, post_id)
  text = entries.to_json
  DB.exec(
    "INSERT INTO post_custom_prompts (post_id, custom_prompt, created_at, updated_at) VALUES (?, ?::json, now(), now())",
    post_id,
    text,
  )
  text
end

def message_h(m)
  m
    .slice(:type, :id, :name, :thinking, :thinking_provider_info, :provider_data, :turn_separator, :content)
    .compact
end

recorded = []
# The runner caches queries, and the SQL below goes past the cache.
ActiveRecord::Base.connection.disable_query_cache!
ActiveRecord::Base.transaction do
  SETUP.each { |sql| DB.exec(sql) }
  SCENARIOS.each do |name, spec|
    ActiveRecord::Base.transaction(requires_new: true) do
      previous = {}
      (spec[:settings] || {}).each do |key, value|
        previous[key] = SiteSetting.get(key)
        SiteSetting.set(key, value)
      end
      stamped = []
      (spec[:steps] || []).each do |step|
        case step
        when String
          DB.exec(step)
        else
          entries = (step[:stamp] || step[:store]).deep_dup
          if step[:stamp]
            taken = snapshot(step[:source], step[:reader])
            taken.record_forum_reads(**step[:reads]) if step[:reads]
            taken.stamp!(entries)
          end
          stamped << keep(entries, step[:on])
        end
      end
      latest = spec[:latest] || 900_003
      reader_id = spec[:reader] || ALICE
      out = { scenario: name, stamped: stamped }
      begin
        taken = snapshot(latest, reader_id) if spec[:snapshot] != false
        messages =
          DiscourseAi::Completions::PromptMessagesBuilder.messages_from_post(
            Post.find(latest),
            guardian: reader(reader_id),
            style: spec[:style]&.to_sym,
            max_posts: 1000,
            bot_usernames: BOTS,
            include_image_uploads: spec[:images] != false,
            include_document_uploads: spec[:documents] != false,
            allowed_attachment_types: ["pdf"],
            history_snapshot: taken,
          )
        out[:messages] = messages.map { |m| message_h(m) }
        if taken
          out[:metadata] = taken.metadata
          out[:turns] = taken.user_turn_count
          out[:compressed_scope] = taken.compressed_evidence_scope
        end
      rescue ERROR => e
        out[:error] = e.reason
      end
      recorded << JSON.parse(out.to_json.gsub(Discourse.base_url, "BASE_URL"))
      previous.each { |key, value| SiteSetting.set(key, value) }
      raise ActiveRecord::Rollback
    end
  end
  raise ActiveRecord::Rollback
end

File.write(
  out_path,
  JSON.pretty_generate({ setup: SETUP, scenarios: SCENARIOS, recorded: recorded }) + "\n",
)
puts "#{recorded.length} scenarios"
recorded.each { |r| puts "#{r["scenario"]}: #{r["error"] || r["messages"].map { |m| m["type"] }.join(" ")}" }
