# frozen_string_literal: true    lambda do |label, ids = nil|
# Records the prompts Rails' agents make (Agent#craft_prompt) for
# tests/ai_prompts_recorded.rs, in a transaction that is rolled back. Run by
# scripts/record-ai-prompts through `bin/rails runner`.
require "json"

out = ARGV[0]
abort "usage: record_ai_prompts.rb <file>" if out.blank?

TIME = Time.utc(2026, 3, 4, 15, 6, 7)
CUSTOM_ID = 900_001
IMAGE_TOOL_ID = 900_002

def record_prompt(agent, context, llm: nil)
  prompt = agent.craft_prompt(context, llm: llm)
  {
    messages: prompt.messages.map { |m| { type: m[:type], content: m[:content] } },
    tools: prompt.tools.map(&:name),
    native_tools: prompt.native_tools,
    max_pixels: prompt.max_pixels,
    topic_id: prompt.topic_id,
    post_id: prompt.post_id,
  }
end

cases = []
# For this process only.
RateLimiter.disable
ActiveRecord::Base.transaction do
  SiteSetting.discourse_ai_enabled = true
  SiteSetting.title = "Prompt site"
  SiteSetting.site_description = "Where prompts are made"
  SiteSetting.tagging_enabled = true
  SiteSetting.content_localization_supported_locales = "en|he|pt_BR|nl"
  SiteSetting.ai_artifact_security = "strict"

  users = {
    "admin" => { admin: true, moderator: false },
    "moderator" => { admin: false, moderator: true },
    "member" => { admin: false, moderator: false },
  }.map do |name, roles|
    user =
      User.new(username: "prompt_#{name}", email: "prompt_#{name}@example.com", active: true, **roles)
    user.save!(validate: false)
    [name, user]
  end.to_h

  context =
    lambda do |user: "member", **extra|
      DiscourseAi::Agents::BotContext.new(
        site_url: "https://prompts.example.com",
        time: TIME,
        user: users[user],
        participants: "prompt_member, ann",
        messages: [{ type: :user, content: "What is {date}?" }],
        **extra,
      )
    end

  # Every agent of the plugin's own but the admin assistant.
  record_system =
    lambda do |label, ids = nil|
      DiscourseAi::Agents::Agent.system_agents.sort_by(&:last).reverse_each do |klass, id|
        next if id == -39 || !klass.to_s.start_with?("DiscourseAi::")
        next if ids && !ids.include?(id)
        agent = AiAgent.find(id).class_instance.new
        cases << {
          name: "#{label} #{klass}",
          image_tool: label == "image tools",
          system_agent: id,
          user: "member",
          prompt: record_prompt(agent, context.call),
        }
      end
    end
  record_system.call("system")

  AiTool.new(
    id: CUSTOM_ID,
    name: "Weather",
    tool_name: "weather",
    description: "The weather",
    summary: "w",
    script: "function invoke() {}",
    parameters: [{ name: "city", type: "string", description: "Where", required: true }],
    created_by_id: -1,
  ).save!(validate: false)

  custom =
    lambda do |name, attributes, user: "member", private_message: nil, **extra|
      row = {
        name: "Prompt agent",
        description: "d",
        system_prompt: "You are {username} on {site_title} ({site_description}), {unknown}. {time}",
        allowed_group_ids: [0],
        tools: [],
      }.merge(attributes)
      record = AiAgent.new(row)
      record.save!(validate: false)
      ctx = context.call(user: user, **extra)
      if private_message
        topic =
          Topic.new(
            title: "A conversation with the bot",
            archetype: "private_message",
            user_id: users[user].id,
            last_post_user_id: users[user].id,
          )
        topic.save!(validate: false)
        bot = User.new(username: "prompt_bot", email: "prompt_bot@example.com", active: true)
        bot.save!(validate: false)
        record.update_columns(user_id: bot.id) if private_message == "agent"
        [users[user], bot].each { |u| topic.topic_allowed_users.create!(user_id: u.id) }
        ctx =
          DiscourseAi::Agents::BotContext.new(
            topic: topic,
            time: TIME,
            site_url: "https://prompts.example.com",
            user: users[user],
            messages: ctx.messages,
            **extra,
          )
      end
      prompt = record_prompt(record.class_instance.new, ctx)
      prompt[:topic_id] = nil if private_message
      cases << {
        name: name,
        row: row,
        user: user,
        private_message: private_message,
        context: extra.except(:messages),
        prompt: prompt,
      }
    ensure
      User.where(username: "prompt_bot").destroy_all
      record&.destroy!
    end

  custom.call("plain", {})
  custom.call("nobody asks", {}, user: "nobody")
  custom.call("instructions", {}, custom_instructions: "Be {date} brief.")
  custom.call(
    "examples and vision",
    { examples: [["On {date}", "Yes"], %w[Again No]], vision_enabled: true, vision_max_pixels: 2500 },
  )
  custom.call(
    "tools with messages",
    {
      tools: [
        ["Search", { "max_results" => 3 }, false],
        ["custom-#{CUSTOM_ID}", nil, false],
        ["Read", nil, false],
        ["ReadPost", nil, false],
        ["Google", nil, true],
        ["custom-900099", nil, false],
        ["Nonsense", nil, false],
        "native-web_search",
        "native-nothing",
      ],
    },
  )
  own_tools = %w[
    GetCurrentUser ListBookmarks ListNotifications GetDraft ReadSiteSetting FindCategory
    DeleteCategory GetCategory LoadAdminTools ListMcpActivity GetReviewQueueCount GetTagGroup
    ListReports ListThemes GetWebhook ListUpcomingChanges
  ].map { |name| [name, nil, false] }
  %w[admin moderator member].each do |user|
    custom.call("restricted tools for #{user}", { tools: own_tools }, user: user)
    %w[agent person].each do |other|
      custom.call(
        "restricted tools for #{user} with #{other}",
        { tools: own_tools },
        user: user,
        private_message: other,
      )
    end
  end
  many = %w[
    Search Read ListCategories ListTags Time ListUsers GetUser GetUserSummary ListUserPosts
    ListTopics ListLatestPosts GetPostReplies DbSchema SearchSettings SettingContext RandomPicker
    JavascriptEvaluator
  ].map { |name| [name, nil, name == "Time"] }
  custom.call("discovery", { tools: many }, allow_tool_discovery: true)
  custom.call("discovery not allowed", { tools: many })
  custom.call("discovery with few", { tools: many.first(14) }, allow_tool_discovery: true)

  AiTool.new(
    id: IMAGE_TOOL_ID,
    name: "Draw",
    tool_name: "draw",
    description: "Draws",
    summary: "d",
    script: "function invoke() { chain.setCustomRaw(upload.create()); }",
    parameters: [{ name: "prompt", type: "string", description: "What", required: true }],
    created_by_id: -1,
    is_image_generation_tool: true,
  ).save!(validate: false)
  AiAgent.agent_cache.flush!
  record_system.call("image tools", [-1, -3, -13, -21])

  raise ActiveRecord::Rollback
end
AiAgent.agent_cache.flush!

File.write(out, JSON.pretty_generate(cases) + "\n")
puts "#{cases.size} prompts"
