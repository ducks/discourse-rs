# frozen_string_literal: true

# Record what discourse-ai's agents reply to a conversation (Agents::Bot#reply)
# for tests/ai_replies_recorded.rs to compare with: what is sent to the model,
# what is shown as the reply comes, and what is saved. The model's answers come
# from a stub and the tools do what the case says; nothing leaves the process
# and nothing is saved. scripts/record-ai-replies runs it on the reference agent.
#
# A text is a string or { times: [text, n] }; a long one is recorded by its hash.

require "digest"

out_path = ARGV[0]
TOOLS = DiscourseAi::Agents::Tools

CHAT = "/v1/chat/completions"
MODELS = {
  "open_ai" => ["open_ai", "gpt-4.1", CHAT, 64_000],
  "small" => ["open_ai", "gpt-4.1", CHAT, 12_000],
  "asks" => ["open_ai", "gpt-4.1", CHAT, 64_000],
  "anthropic" => ["anthropic", "claude-sonnet-4-5", "/v1/messages", 64_000],
  "gemini" => ["google", "gemini-2.5-flash", "/v1beta/models/gemini-2.5-flash", 64_000],
  "interactions" => ["gemini_interactions", "gemini-3-flash", "/v1beta/interactions", 64_000],
}.freeze

UPLOADS_SQL = <<~SQL
  INSERT INTO uploads (id, user_id, original_filename, filesize, url, sha1, extension, secure, created_at, updated_at)
  VALUES (990001, -1, 'a.png', 1, '/u/1', '0000000000000000000000000000000000000001', 'png', FALSE, now(), now()),
         (990002, -1, 'b.pdf', 1, '/u/2', '0000000000000000000000000000000000000002', 'pdf', FALSE, now(), now()),
         (990003, -1, 'c.jpg', 1, '/u/3', '0000000000000000000000000000000000000003', 'jpg', TRUE, now(), now())
SQL

# What the model streams: a list of events, or { status: }.

def chat(*parts)
  calls = -1
  deltas =
    parts.map do |part|
      next { content: part } if !part.is_a?(Array)
      calls += 1
      name, arguments, id = part
      {
        tool_calls: [
          {
            index: calls,
            id: id || "call_#{calls + 1}",
            type: "function",
            function: {
              name: name,
              arguments: arguments.to_json,
            },
          },
        ],
      }
    end
  events = deltas.map { |delta| { id: "r", choices: [{ index: 0, delta: delta }] } }
  finish = calls >= 0 ? "tool_calls" : "stop"
  [*events, { id: "r", choices: [{ index: 0, delta: {}, finish_reason: finish }] }]
end

def claude(*parts)
  events = [
    { type: "message_start", message: { id: "m", usage: { input_tokens: 9, output_tokens: 1 } } },
  ]
  parts.each_with_index do |part, index|
    start, deltas =
      case part
      when String
        [{ type: "text", text: "" }, [{ type: "text_delta", text: part }]]
      when Array
        name, arguments, id = part
        [
          { type: "tool_use", id: id || "toolu_#{index}", name: name, input: {} },
          [{ type: "input_json_delta", partial_json: arguments.to_json }],
        ]
      else
        if part[:redacted]
          [{ type: "redacted_thinking", data: part[:redacted] }, []]
        else
          [
            { type: "thinking", thinking: "" },
            [
              *part[:thinking].map { |t| { type: "thinking_delta", thinking: t } },
              { type: "signature_delta", signature: part[:signature] },
            ],
          ]
        end
      end
    events << { type: "content_block_start", index: index, content_block: start }
    deltas.each { |d| events << { type: "content_block_delta", index: index, delta: d } }
    events << { type: "content_block_stop", index: index }
  end
  events << {
    type: "message_delta",
    delta: {
      stop_reason: "end_turn",
    },
    usage: {
      output_tokens: 20,
    },
  }
  events << { type: "message_stop" }
end

def google(*parts)
  parts =
    parts.map do |part|
      case part
      when Array
        { functionCall: { name: part[0], args: part[1] }, thoughtSignature: part[2] }.compact
      when Hash
        part
      else
        { text: part }
      end
    end
  parts.map { |part| { candidates: [{ content: { parts: [part], role: "model" }, index: 0 }] } }
end

def asked(text = "What is new?")
  [{ type: "user", content: text, id: "ann" }]
end

def tools(*names)
  names.map { |name| name.is_a?(Array) ? name : [name, nil, false] }
end

LONG = { times: ["Codewords and other facts. ", 3000] }.freeze
LOTS =
  %w[
    Search Read ListCategories ListTags Time ListUsers GetUser GetUserSummary ListUserPosts
    ListTopics ListLatestPosts GetPostReplies DbSchema SearchSettings SettingContext RandomPicker
    JavascriptEvaluator
  ].freeze
FORMAT = [
  { "key" => "title", "type" => "string" },
  { "key" => "tags", "type" => "array", "array_type" => "string", "max_items" => 3 },
].freeze
FOUND = { "search" => [{ result: { rows: ["one"] } }] }.freeze

# Each: model, agent (columns), messages, context, args (llm_args), found (what
# each tool answers in turn, the last one again), answers.
CASES = {
  "text" => {
    answers: [chat("Hello", " there")],
  },
  "nothing" => {
    answers: [chat("")],
  },
  "a tool" => {
    agent: { tools: tools("Search") },
    found: FOUND,
    answers: [chat("Let me look.", ["search", { search_query: "new" }]), chat("Found one.")],
  },
  "tools with text between" => {
    agent: { tools: tools("Search", "Time") },
    found: { **FOUND, "time" => [{ result: { time: "noon" } }] },
    answers: [
      chat("One.", ["search", { search_query: "a" }], "Two.", ["time", { timezone: "UTC" }], "Three."),
      chat("Done."),
    ],
  },
  "a tool that tells how it goes" => {
    agent: { tools: tools("Search") },
    found: { "search" => [{ progress: [{ text: "half" }, { text: "most" }], result: { ok: true } }] },
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "a tool that hides its work" => {
    agent: { tools: tools("Search") },
    context: { skip_show_thinking: true },
    found: { "search" => [{ progress: [{ text: "half" }], result: { ok: true } }] },
    answers: [chat("So.", ["search", { search_query: "a" }]), chat("Done.")],
  },
  "a tool with something for the reply" => {
    agent: { tools: tools("Search") },
    found: { "search" => [{ raw: "![drawn](upload://x)", result: { ok: true } }] },
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "something for the reply without thinking" => {
    agent: { tools: tools("Search") },
    context: { skip_show_thinking: true },
    found: { "search" => [{ raw: "![drawn](upload://x)", result: { ok: true } }] },
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "a tool that ends the reply" => {
    agent: { tools: tools("Search", "Time") },
    found: {
      "search" => [
        {
          progress: [{ text: "a" }, { raw: "half drawn" }, { text: "b" }, { raw: "drawn" }],
          raw: "drawn",
          last: true,
          result: { ok: true },
        },
      ],
      "time" => [{ result: { time: "noon" } }],
    },
    answers: [
      chat("So.", ["search", { search_query: "a" }], "Not shown.", ["time", { timezone: "UTC" }], "Nor this."),
    ],
  },
  "a forced tool" => {
    agent: { tools: [["Search", nil, true], ["Time", nil, false]], forced_tool_count: 1 },
    found: FOUND,
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "two forced tools" => {
    agent: { tools: [["Search", nil, true], ["Time", nil, true]], forced_tool_count: -1 },
    found: { **FOUND, "time" => [{ result: { time: "noon" } }] },
    answers: [
      chat(["search", { search_query: "a" }]),
      chat(["time", { timezone: "UTC" }]),
      chat("Done."),
    ],
  },
  "a tool no longer forced" => {
    agent: { tools: [["Search", nil, true]], forced_tool_count: 1 },
    messages: [*asked("One"), { type: "model", content: "Yes" }, *asked("Two")],
    answers: [chat("Done.")],
  },
  "a tool's own limit" => {
    agent: { tools: [["Search", { "max_invocations" => 1 }, false], ["Time", nil, false]] },
    found: FOUND,
    answers: [
      chat(["search", { search_query: "a" }], ["search", { search_query: "b" }]),
      chat("Done."),
    ],
  },
  "every tool's limit" => {
    agent: { tools: [["Search", { "max_invocations" => 1 }, false]] },
    found: FOUND,
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "a tool asked for in the last answer" => {
    agent: { tools: [["Search", { "max_invocations" => 1 }, false]] },
    found: FOUND,
    answers: [
      chat(["search", { search_query: "a" }]),
      chat("Well.", ["search", { search_query: "b" }]),
    ],
  },
  "too many tools at once" => {
    agent: { tools: tools("Time") },
    found: { "time" => [{ result: 1 }] },
    answers: [
      chat(*52.times.map { |n| ["time", { timezone: "UTC" }, "c#{n}"] }),
      chat("Done."),
    ],
  },
  "a turn's budget" => {
    agent: { tools: tools("Search"), max_turn_tokens: 9000 },
    found: { "search" => [{ result: { text: LONG } }] },
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "a budget of the caller's" => {
    agent: { tools: tools("Search"), max_turn_tokens: 400_000 },
    context: { turn_token_budget: 2000 },
    found: { "search" => [{ result: { text: LONG } }] },
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "no completions left" => {
    agent: { tools: tools("Search") },
    completions: 298,
    found: FOUND,
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "none at all" => {
    completions: 300,
    answers: [chat("Done.")],
  },
  "large results" => {
    agent: { tools: tools("Search", "Time") },
    found: {
      "search" => [{ result: { text: LONG } }],
      "time" => [{ result: { time: "noon" } }, { result: { text: LONG } }],
    },
    answers: [
      chat(
        ["search", { search_query: "a" }],
        ["time", { timezone: "UTC" }],
        ["time", { timezone: "CET" }],
      ),
      chat("Done."),
    ],
  },
  "an unknown tool" => {
    agent: { tools: tools("Search") },
    answers: [chat("Hm.", ["nonsense", { a: 1 }]), chat("Not asked.")],
  },
  "only an unknown tool" => {
    agent: { tools: tools("Search") },
    answers: [chat(["nonsense", { a: 1 }]), chat("Not asked.")],
  },
  "a tool found by its name" => {
    agent: { tools: tools(*LOTS) },
    context: { allow_tool_discovery: true },
    found: { "read" => [{ result: { picked: 1 } }] },
    answers: [
      chat("I will read.", ["Read", { topic_id: 7 }]),
      chat(["read", { topic_id: 7 }]),
      chat("Done."),
    ],
  },
  "a tool nobody has" => {
    agent: { tools: tools(*LOTS) },
    context: { allow_tool_discovery: true },
    answers: [chat(["nonsense", {}]), chat("Then no.")],
  },
  "a tool nobody has twice" => {
    agent: { tools: tools(*LOTS) },
    context: { allow_tool_discovery: true },
    answers: [chat(["nonsense", {}]), chat("Again.", ["nonsense", {}]), chat("Then no.")],
  },
  "nothing after discovery" => {
    agent: { tools: tools(*LOTS) },
    context: { allow_tool_discovery: true },
    answers: [chat(["nonsense", {}]), chat(""), chat("")],
  },
  "arguments read" => {
    agent: { tools: tools("Read", "Search") },
    found: {
      "read" => [{ result: 1 }],
      "search" => [{ result: 2 }],
    },
    answers: [
      chat(
        ["read", { topic_id: "\"7\"", post_numbers: "[1, 2]", extra: 1 }],
        ["read", { topic_id: 7.9, post_numbers: "1 or 2" }],
        ["read", { topic_id: "seven", post_numbers: 5 }],
        ["search", { search_query: "\"quoted\"", order: "latest", max_posts: "3" }],
        ["search", { search_query: 12, order: "sideways", user: nil, status: "'open'" }],
      ),
      chat("Done."),
    ],
  },
  "a format" => {
    agent: { response_format: FORMAT },
    answers: [chat("{\"title\": \"Ne", "ws\", \"tags\": [\"a\", ", "\"b\"]}")],
  },
  "a format left out" => {
    agent: { response_format: FORMAT },
    context: { bypass_response_format: true },
    answers: [chat("News")],
  },
  "the agent's own settings" => {
    agent: { temperature: 0.3, top_p: 0.4 },
    args: { temperature: 0.9, max_tokens: 700 },
    answers: [chat("Done.")],
  },
  "a length asked for" => {
    args: { max_response_tokens: 500 },
    answers: [chat("Done.")],
  },
  "a conversation that outgrew its model" => {
    model: "small",
    agent: { tools: tools("Search"), compression_threshold: 60 },
    messages: [
      *8.times.flat_map do |n|
        [
          { type: "user", content: { times: ["Question #{n} of many words. ", 100] }, id: "ann" },
          { type: "model", content: { times: ["Answer #{n} of many words. ", 100] } },
        ]
      end,
      *asked,
    ],
    found: FOUND,
    answers: [
      chat("They asked many questions."),
      chat("They asked many questions still."),
      chat(["search", { search_query: "a" }]),
      chat("Done."),
    ],
  },
  "thinking" => {
    model: "anthropic",
    agent: { tools: tools("Search") },
    found: FOUND,
    answers: [
      claude(
        { thinking: ["Let me ", "see."], signature: "sig1" },
        { redacted: "hidden" },
        "Looking.",
        ["search", { search_query: "a" }],
      ),
      claude({ thinking: ["Now", " I know."], signature: "sig2" }, "Done."),
    ],
  },
  "thinking kept to itself" => {
    model: "anthropic",
    context: { skip_show_thinking: true },
    answers: [claude({ thinking: ["Let me ", "see."], signature: "sig1" }, "Done.")],
  },
  "thinking hard" => {
    model: "anthropic",
    agent: { thinking_effort: "high" },
    answers: [claude("Done.")],
  },
  "Gemini's thoughts" => {
    model: "gemini",
    agent: { tools: tools("Search") },
    context: { skip_show_thinking: false },
    found: FOUND,
    answers: [
      google({ text: "Hm.", thought: true }, ["search", { search_query: "a" }, "sig"]),
      google("Done."),
    ],
  },
  "a reply cancelled by its tool" => {
    agent: { tools: tools("Search", "Time") },
    found: { "search" => [{ cancel: true, result: { ok: true } }] },
    answers: [
      chat("So.", ["search", { search_query: "a" }], "More.", ["time", { timezone: "UTC" }]),
      chat("Not asked."),
    ],
  },
  "a tool that fails" => {
    agent: { tools: tools("Search", "Time") },
    found: { "time" => [{ result: { time: "noon" } }], "search" => [{ raise: "It broke" }] },
    answers: [
      chat("So.", ["time", { timezone: "UTC" }], ["search", { search_query: "a" }], "More."),
      chat("Not asked."),
    ],
  },
  "a model that fails" => {
    agent: { tools: tools("Search") },
    found: FOUND,
    answers: [chat("So.", ["search", { search_query: "a" }]), { status: 400 }],
  },
  "images a tool names" => {
    model: "asks",
    agent: { tools: tools("Search"), vision_enabled: true },
    found: {
      "search" => [
        { result: { rows: ["upload://1.png and upload://2.pdf", { a: "upload://3.jpg upload://9.png" }] } },
      ],
    },
    answers: [chat(["search", { search_query: "a" }]), chat("Done.")],
  },
  "an image looked at first" => {
    model: "asks",
    system_agent: -12,
    agent: { vision_enabled: true },
    messages: asked("Sum up ![a](upload://1.png)"),
    found: {
      "view_image" => [{ result: { status: "success" } }],
      "set_topic_summary" => [{ result: { ok: true }, last: true }],
    },
    answers: [
      chat(["view_image", { images: ["990001"], question: "What?" }]),
      chat(["set_topic_summary", { summary: "An image." }]),
    ],
  },
  "an image not looked at" => {
    model: "asks",
    agent: { vision_enabled: true },
    system_agent: -12,
    messages: asked("Sum up ![a](upload://1.png)"),
    found: { "set_topic_summary" => [{ result: { ok: true }, last: true }] },
    answers: [chat("An image."), chat(["set_topic_summary", { summary: "An image." }])],
  },
}.freeze

def expand(value)
  case value
  when Hash
    return value[:times][0] * value[:times][1] if value[:times]
    value.transform_values { |v| expand(v) }
  when Array
    value.map { |v| expand(v) }
  else
    value.dup
  end
end

def digest(value)
  case value
  when String
    return value if value.length <= 400
    { sha256: Digest::SHA256.hexdigest(value), length: value.length, end: value[-80..] }
  when Hash
    value.transform_values { |v| digest(v) }
  when Array
    value.map { |v| digest(v) }
  else
    value
  end
end

class StubResponse
  def initialize(code, body)
    @code = code
    @body = body
  end

  attr_reader :code, :body

  def [](_)
    nil
  end

  def each_header
  end

  def read_body
    return @body if !block_given?
    yield @body
  end
end

class StubHttp
  def request(request)
    $requests << JSON.parse(request.body)
    answer = $answers.length > 1 ? $answers.shift : $answers.first
    if answer.is_a?(Hash)
      yield StubResponse.new(answer[:status].to_s, "no")
      return
    end
    body = answer.map { |event| "data: #{event.to_json}\n\n" }.join
    yield StubResponse.new("200", body)
  end

  def finish
  end
end

FinalDestination::HTTP.define_singleton_method(:start) { |*_a, **_o, &blk| blk.call(StubHttp.new) }

# What stands in for a tool.
module StandIn
  def summary
    "Summary of #{name}"
  end

  def details
    "Details of #{name}"
  end

  def chain_next_response?
    !@last
  end

  def work_evidence(result)
    result.to_json
  end

  def invoke
    $calls << [name, parameters.deep_dup]
    list = $found.fetch(name)
    found = list.length > 1 ? list.shift : list.first
    (found[:progress] || []).each do |step|
      if step[:raw]
        self.custom_raw = step[:raw]
        yield step[:raw], true
      else
        yield step[:text]
      end
    end
    raise found[:raise] if found[:raise]
    context.cancel_manager.cancel! if found[:cancel]
    self.custom_raw = found[:raw]
    @last = found[:last]
    found[:result]
  end
end

[
  TOOLS::Search,
  TOOLS::Time,
  TOOLS::Read,
  TOOLS::ViewImage,
  TOOLS::SetTopicSummary,
].each { |tool| tool.prepend(StandIn) }

replies = []
RateLimiter.disable
ActiveRecord::Base.transaction do
  SiteSetting.discourse_ai_enabled = true
  SiteSetting.title = "Reply site"
  ActiveRecord::Base.connection.execute(UPLOADS_SQL)
  user = User.new(username: "reply_member", email: "reply_member@example.com", active: true, trust_level: 1)
  user.save!(validate: false)
  bot_user = User.new(username: "reply_bot", email: "reply_bot@example.com", active: true)
  bot_user.save!(validate: false)
  models =
    MODELS.to_h do |key, (provider, name, path, window)|
      model =
        LlmModel.new(
          display_name: name,
          name: name,
          provider: provider,
          url: "http://127.0.0.1:9#{path}",
          api_key: "the-key",
          tokenizer:
            "DiscourseAi::Tokenizer::#{provider == "anthropic" ? "Anthropic" : "OpenAi"}Tokenizer",
          max_prompt_tokens: window,
          max_output_tokens: 2000,
          provider_params: {},
          vision_enabled: key == "open_ai",
        )
      model.save!(validate: false)
      [key, model]
    end
  models["asks"].update_columns(vision_llm_model_id: models["open_ai"].id)

  CASES.each do |name, spec|
    $requests = []
    $calls = []
    $answers = spec[:answers].dup
    $found = expand(spec[:found] || {}).transform_values(&:dup)
    agent =
      if spec[:system_agent]
        AiAgent.find(spec[:system_agent]).tap { |row| row.update_columns(spec[:agent]) }
      else
        AiAgent
          .new(
            name: "Reply agent",
            description: "d",
            system_prompt: "You are helpful",
            allowed_group_ids: [0],
            tools: [],
            **(spec[:agent] || {}),
          )
          .tap { |row| row.save!(validate: false) }
      end
    context =
      DiscourseAi::Agents::BotContext.new(
        site_url: "https://replies.example.com",
        time: Time.utc(2026, 3, 4, 15, 6, 7),
        user: user,
        participants: "ann",
        messages: expand(spec[:messages] || asked).map { |m| m.merge(type: m[:type].to_sym) },
        feature_name: "bot",
        **(spec[:context] || {}),
      )
    if spec[:completions]
      execution = DiscourseAi::Completions::ExecutionContext.new
      context.execution_context = execution
      context.subagent_execution_state =
        DiscourseAi::Agents::SubagentExecutionState.new(
          execution_context: execution,
          root_token_budget: 500_000,
          completion_count: spec[:completions],
        )
    end
    updates = []
    structured = {}
    bot =
      DiscourseAi::Agents::Bot.as(
        bot_user,
        agent: agent.class_instance.new,
        model: models[spec[:model] || "open_ai"],
      )
    outcome =
      begin
        raw =
          bot.reply(context, llm_args: spec[:args] || {}) do |partial, placeholder, type|
            if type == :structured_output
              title = partial.read_buffered_property(:title)
              structured[:title] = "#{structured[:title]}#{title}"
              structured[:tags] = partial.read_buffered_property(:tags) || structured[:tags]
            else
              updates << [(type || :text).to_s, partial.to_s, placeholder&.dup]
            end
          end
        { raw_context: raw }
      rescue StandardError => e
        { error: e.class.to_s, message: e.message, raw_context: context.partial_raw_context }
      end
    replies << {
      case: name,
      requests:
        $requests.map do |request|
          digest(
            request.merge(
              "tools" =>
                request["tools"]&.flat_map do |t|
                  next t["functionDeclarations"].map { |d| d["name"] } if t["functionDeclarations"]
                  [t["name"] || t.dig("function", "name")]
                end,
            ),
          )
        end,
      calls: $calls,
      updates: digest(updates),
      structured: structured,
      completion_limit_reached: !!context.completion_limit_reached,
      images: context.authorized_image_upload_ids.to_a.sort,
      **digest(JSON.parse(outcome.to_json)).symbolize_keys,
    }
    agent.destroy! if !spec[:system_agent]
  end
  raise ActiveRecord::Rollback
end
AiAgent.agent_cache.flush!

File.write(
  out_path,
  JSON.pretty_generate({ models: MODELS, uploads_sql: UPLOADS_SQL, cases: CASES, replies: replies }) + "\n",
)
puts "#{replies.length} replies"
replies.each do |r|
  puts "#{r[:case]}: #{r[:requests].length} requests, #{r[:calls].length} calls, #{r[:updates].length} updates #{r[:error]} #{r[:message]}"
end
