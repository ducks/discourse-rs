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
].freeze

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
      settings = { tagging_enabled: true, enable_names: true, pm_tags_allowed_for_groups: "" }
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
