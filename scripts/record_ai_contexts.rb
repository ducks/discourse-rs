# frozen_string_literal: true

# Record how discourse-ai measures prompts (Llm#prompt_capacity) and makes
# those that outgrew their model fit (ContextPreparation#prepare!), for
# tests/ai_contexts_recorded.rs to compare with. The summaries come from a
# stub; nothing leaves the process and nothing is saved.
# scripts/record-ai-contexts runs it on the reference agent.
#
# A text is a string or { times: [text, n], before:, after: }; a long one is
# recorded by its hash.

require "digest"

out_path = ARGV[0]

CHAT = "/v1/chat/completions"
MODELS = {
  "open_ai" => ["open_ai", "gpt-4.1", CHAT, {}, 16_000],
  "open_ai_xml" => ["open_ai", "gpt-4.1", CHAT, { disable_native_tools: true }, 16_000],
  "reasoning" => ["open_ai", "gpt-5.2", CHAT, {}, 16_000],
  "responses" => ["open_ai", "gpt-5.2", "/v1/responses", {}, 16_000],
  "open_router" => ["open_router", "x/y", CHAT, {}, 16_000],
  "mistral" => ["mistral", "mistral-large", CHAT, {}, 16_000],
  "vllm" => ["vllm", "qwen3", CHAT, {}, 16_000],
  "vllm_large" => ["vllm", "qwen3", CHAT, {}, 100_000],
  "cohere" => ["cohere", "command-r-plus", "/v1/chat", {}, 16_000],
  "ollama" => ["ollama", "llama3", "/api/chat", { enable_native_tool: true }, 16_000],
  "anthropic" => ["anthropic", "claude-sonnet-4-5", "/v1/messages", {}, 32_000],
  "anthropic_adaptive" => [
    "anthropic",
    "claude-opus-4-6",
    "/v1/messages",
    { adaptive_thinking: true, prompt_caching: "always" },
    32_000,
  ],
  "bedrock_nova" => [
    "aws_bedrock",
    "amazon.nova-pro-v1:0",
    "",
    { region: "us-east-1", access_key_id: "AKID" },
    16_000,
  ],
  "converse" => [
    "aws_bedrock_converse",
    "anthropic.claude-sonnet-4-5-20250929-v1:0",
    "",
    { region: "us-east-1", access_key_id: "AKID" },
    16_000,
  ],
  "gemini" => ["google", "gemini-2.5-flash", "/v1beta/models/gemini-2.5-flash", {}, 16_000],
  "interactions" => ["gemini_interactions", "gemini-3-flash", "/v1beta/interactions", {}, 16_000],
  "unknown_window" => ["open_ai", "gpt-4.1", CHAT, {}, 0],
}.freeze

def stored(kind, mime_type, path)
  {
    kind: kind,
    mime_type: mime_type,
    filename: File.basename(path),
    base64: Base64.strict_encode64(File.binread(path)),
  }
end

UPLOADS = {
  "photo" => stored("image", "image/jpeg", "plugins/discourse-ai/spec/fixtures/images/100x100.jpg"),
  "logo" => stored("image", "image/png", "spec/fixtures/images/logo.png"),
  "broken" => {
    kind: "image",
    mime_type: "image/png",
    filename: "broken.png",
    base64: "aW1hZ2UtZGF0YQ==",
  },
  "pdf" =>
    stored("document", "application/pdf", "plugins/discourse-ai/spec/fixtures/rag/2-page.pdf"),
  "bad_pdf" => {
    kind: "document",
    mime_type: "application/pdf",
    filename: "bad.pdf",
    base64: "bm90IGEgcGRm",
  },
  "docx" => {
    kind: "document",
    mime_type: "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    filename: "a.docx",
    base64: "UEsDBA==",
  },
  "text" => {
    kind: "document",
    mime_type: "text/plain",
    filename: "a.txt",
    base64: "aGVsbG8=",
    text: "hello from the document",
  },
}.freeze

def user(content, **extra)
  { type: "user", content: content, **extra }
end

def model(content, **extra)
  { type: "model", content: content, **extra }
end

def call(id, name = "read", content = '{"arguments":{}}', **extra)
  { type: "tool_call", id: id, name: name, content: content, **extra }.compact
end

def result(id, content, name = "read", **extra)
  { type: "tool", id: id, name: name, content: content, **extra }.compact
end

def times(text, n, before: "", after: "")
  { times: [text, n], before: before, after: after }
end

def history(n, latest: "What codeword?", first: "Remember QUARTZ-OTTER-731", before: [], recent: [])
  [
    *before,
    user(first),
    call("read"),
    result("read", times("Record: amber item checked. ", n)),
    model("DATA READ"),
    *recent,
    user(latest),
  ]
end

ACK = DiscourseAi::Completions::PromptMessagesBuilder::COMPRESSED_CONTEXT_ACK
def checkpoint(summary)
  long = summary.is_a?(Hash) ? summary : times(summary, 1)
  [user(long.merge(before: "<compressed_context>", after: "</compressed_context>")), model(ACK)]
end

PREP = DiscourseAi::Completions::ContextPreparation
HINT = DiscourseAi::Agents::Bot::TOKEN_BUDGET_FINAL_ANSWER_HINT
RETRY = DiscourseAi::Agents::Bot::TOOL_DISCOVERY_RETRY_HINT
TOOLS = [
  {
    name: "read",
    description: "Read a record",
    parameters: [
      { name: "id", type: "integer", description: "Which", required: true },
      { name: "how", type: "string", description: "How", enum: %w[fast slow] },
    ],
  },
].freeze
FORMAT = {
  type: "json_schema",
  json_schema: {
    name: "reply",
    schema: {
      type: "object",
      properties: {
        message: {
          type: "string",
        },
      },
    },
  },
}.freeze
SIGNED = { anthropic: { signature: "signature" } }.freeze

PROMPTS = {
  "plain" => { messages: [user("Hello <b>there</b> & \u00e9\u6f22", id: "sam"), model("Hi"), user("Again?")] },
  "tools" => { messages: history(20), tools: TOOLS, native_tools: %w[web_search] },
  "forced" => { messages: history(20), tools: TOOLS, tool_choice: "read" },
  "thinking" => {
    messages: [user("Think"), model("Done", thinking: "Deep", thinking_provider_info: SIGNED), user("More")],
  },
  "photo" => { messages: [user(["Look", { upload: "photo" }])] },
  "logo" => { messages: [user(["Look", { upload: "logo" }, { upload: "logo" }])] },
  "broken" => { messages: [user(["Look", { upload: "broken" }])] },
  "pdf" => { messages: [user(["Read", { upload: "pdf" }])] },
  "bad_pdf" => { messages: [user(["Read", { upload: "bad_pdf" }])] },
  "docx" => { messages: [user(["Read", { upload: "docx" }])] },
  "text" => { messages: [user(["Read", { upload: "text" }])] },
  "data_text" => { messages: [user(times("data:image/png;base64,AAAA ", 900))] },
}.freeze

OPTIONS = {
  "none" => {},
  "max" => { max_tokens: 1000 },
  "thinking" => { max_tokens: 1000, thinking_effort: "medium" },
  "total" => { max_tokens: 3000, max_tokens_is_total: true, thinking_effort: "low" },
  "format" => { response_format: FORMAT },
}.freeze

LONG_NOTICE = "#{PREP::HISTORY_DROPPED_NOTICE}#{PREP::PREVIOUS_SUMMARY_LABEL}Earlier summary"
DONE = [call("now"), result("now", "Side effect completed")].freeze
RECENT = [
  user("Also remember AMBER-FOX-42"),
  call("recent"),
  result("recent", "AMBER-FOX-42 stored"),
  model("I stored it.", thinking: "Read done.", thinking_provider_info: SIGNED),
  user(HINT),
  model("AMBER-FOX-42 is there.", thinking: "Confirm.", thinking_provider_info: SIGNED),
].freeze
AUDIT = [
  user("Audit the topic list"),
  call("call_1", "search"),
  result("call_1", times("Row checked: no anomaly. ", 11_160), "search"),
].freeze

# `after` goes behind the prompt's own messages untouched, as the reply
# loop's do.
CASES = {
  "small" => { messages: history(10) },
  "summary" => { messages: history(1600), threshold: 50, answers: ["QUARTZ-OTTER-731."] },
  "summary_vllm" => { model: "vllm", messages: history(1600), threshold: 50, answers: ["It is saved."] },
  "summary_reasoning" => { model: "reasoning", messages: history(1600), tools: TOOLS, threshold: 50, answers: ["Saved."] },
  "empty_soft" => { messages: history(1600), threshold: 50, answers: [" \n"] },
  "empty_hard" => { messages: history(4000), answers: [""] },
  "not_smaller" => { messages: history(1600), threshold: 50, answers: [["wordy answer ", 9000]] },
  "over_capacity" => { messages: history(9000), answers: [["wordy answer ", 9000]] },
  "many_chunks" => { messages: history(30_000), answers: ["Part one.", "Part two.", "The rest."] },
  "recent_turns" => { messages: history(4000, recent: RECENT), answers: [""] },
  "behind_examples" => {
    messages: history(4000, before: [user("Example question"), model("Example answer"), *checkpoint("Earlier summary")]),
    answers: [""],
  },
  "no_nested_notice" => { messages: history(4000, before: checkpoint(LONG_NOTICE)), answers: [""] },
  "recent_over_summary" => {
    messages:
      history(
        4000,
        before: checkpoint(times("summary detail ", 4000)),
        recent: [user(times("recent evidence ", 4000), id: "alice"), model("Noted.")],
      ),
    answers: [""],
  },
  "current_batch" => { messages: history(4000), after: DONE, answers: [""] },
  "pending_call" => {
    messages: history(10),
    after: [call("read", "read", times("large argument ", 10_000, before: '{"arguments":{"query":"', after: '"}}'))],
  },
  "current_evidence" => { messages: history(10), after: [call("read"), result("read", times("Current result ", 10_000))], answers: ["Summary"] },
  "truncated_result" => { messages: history(10), after: [call("large"), result("large", times("large result ", 20_000))], answers: [""] },
  "truncated_words" => { messages: history(10), after: [call("large"), result("large", times("\u6f22\u5b57 \u{1f600} caf\u00e9 ", 9000))], answers: [""] },
  "beside_notice" => { model: "vllm_large", messages: [*checkpoint(times("Earlier summary detail. ", 150)), *AUDIT], options: { max_tokens: 32_768 }, threshold: 75, answers: ["No anomalies."] },
  "beside_notice_failed" => { model: "vllm_large", messages: [*checkpoint(times("Earlier summary detail. ", 150)), *AUDIT], options: { max_tokens: 32_768 }, threshold: 75, answers: [""] },
  "image_dropped" => { messages: history(4000, first: ["Remember this", { upload: "photo" }]), answers: [""] },
  "image_summarized" => { messages: history(4000, first: ["Remember this", { upload: "photo" }]), answers: ["Saved."] },
  "documents_summarized" => { messages: history(4000, first: ["These", { upload: "text" }, { upload: "logo" }]), answers: ["Saved."] },
  "requests_merged" => {
    messages: history(10),
    after: [
      user("Additional instructions"),
      user(RETRY),
      model("I'll read it."),
      call("large"),
      result("large", times("large result ", 7000)),
    ],
    request: 5,
    answers: ["Summary of the read."],
  },
  "stale_request" => { messages: history(1600), after: [user(HINT)], request: 6, threshold: 50, answers: ["Saved."] },
  "request_out_of_bounds" => { messages: history(1600), after: [user(HINT)], request: 99, threshold: 50, answers: ["Saved."] },
  "marker" => {
    messages: [*history(1600, latest: "Continuation of the assistant response follows."), model("First"), model("Second")],
    threshold: 50,
    answers: ["Saved."],
  },
  "long_request" => { messages: history(10, latest: times("request ", 20_000)), after: [call("now"), result("now", times("result ", 1000))] },
  "long_arguments" => {
    messages: history(10),
    after: [
      call("write", "write", times("file line ", 20_000, before: '{"name":"write","arguments":{"body":"', after: '"}}')),
      result("write", "Written", "write"),
    ],
    answers: [""],
  },
  "unsigned_thinking" => {
    model: "vllm",
    messages: history(10),
    after: [
      call("first", thinking: times("Unsigned reasoning ", 9000)),
      result("first", "first result"),
      call("second", thinking: "Signed reasoning", thinking_provider_info: SIGNED),
      result("second", "second result"),
    ],
    answers: [""],
  },
  "nameless" => { messages: history(10), after: [call(nil, "read", "{}"), result(nil, times("Huge pending result ", 10_000))] },
  "escapes" => {
    messages: [user("Remember <it> & all\u2028"), call("read"), result("read", times("\\\"Record <QUARTZ>\"\\\n", 1800)), model("READ"), user("What?")],
    threshold: 20,
    answers: ["Remember QUARTZ"],
  },
  "long_draft" => { messages: history(10), after: [model(times("Draft explanation ", 8000)), *DONE], answers: [""] },
  "checkpoint_only" => { messages: [*checkpoint("Earlier"), user(times("question ", 9500))], threshold: 50 },
  "completions_spent" => { messages: history(1600), threshold: 50, completions: 299, answers: ["Saved."] },
  "completions_spent_hard" => { messages: history(4000), completions: 299, answers: ["Saved."] },
  "no_request" => { messages: [model(times("I talk ", 9000))] },
  "no_room" => { messages: history(10), options: { max_tokens: 16_000 } },
  "no_window" => { model: "unknown_window", messages: history(10) },
}.freeze

class StubResponse
  def initialize(body)
    @body = body
  end

  def code
    "200"
  end

  def [](_)
    nil
  end

  def each_header
  end

  def body
    @body
  end

  def read_body
    return @body if !block_given?
    yield @body
  end
end

class StubHttp
  def request(_)
    answer = $answers.length > 1 ? $answers.shift : $answers.first
    answer = answer[0] * answer[1] if answer.is_a?(Array)
    chunks = [{ delta: { content: answer } }, { delta: {}, finish_reason: "stop" }]
    body = chunks.map { |c| "data: #{{ id: "r", choices: [{ index: 0, **c }] }.to_json}\n\n" }.join
    yield StubResponse.new("#{body}data: [DONE]\n\n")
  end

  def finish
  end
end

$answers = []
FinalDestination::HTTP.define_singleton_method(:start) { |*_a, **_o, &blk| blk.call(StubHttp.new) }

def expand(content)
  case content
  when Array
    content.map { |part| expand(part) }
  when Hash
    if content[:times]
      "#{content[:before]}#{content[:times][0] * content[:times][1]}#{content[:after]}"
    else
      upload = UPLOADS[content[:upload]].dup
      { encoded_upload: { **upload, kind: upload[:kind].to_sym } }
    end
  else
    content.dup
  end
end

def message(m)
  m = m.merge(thinking: expand(m[:thinking])) if m[:thinking]
  m.merge(type: m[:type].to_sym, content: expand(m[:content]))
end

def prompt(spec)
  DiscourseAi::Completions::Prompt
    .new(
      "You are a helpful bot",
      messages: spec[:messages].map { |m| message(m) },
      tools: spec[:tools] || [],
      tool_choice: spec[:tool_choice],
      native_tools: spec[:native_tools] || [],
    )
    .tap { |p| p.messages.concat((spec[:after] || []).map { |m| message(m) }) }
end

def digest(text)
  return text if text.length <= 300
  { sha256: Digest::SHA256.hexdigest(text), length: text.length, end: text[-80..] }
end

def content_h(content)
  return digest(content) if content.is_a?(String)
  content.map { |p| p.is_a?(String) ? digest(p) : { upload: p[:encoded_upload][:filename] } }
end

def message_h(m)
  {
    type: m[:type],
    id: m[:id],
    name: m[:name],
    thinking: m[:thinking]&.then { |t| digest(t) },
    provider_info: m[:thinking_provider_info],
    turn_separator: m[:turn_separator],
    content: content_h(m[:content]),
  }.compact
end

def llm(key)
  provider, name, path, params, window = MODELS[key]
  DiscourseAi::Completions::Llm.proxy(
    LlmModel.new(
      display_name: name,
      name: name,
      provider: provider,
      url: path.empty? ? nil : "http://127.0.0.1:9#{path}",
      api_key: "the-key",
      tokenizer:
        "DiscourseAi::Tokenizer::#{provider == "anthropic" ? "Anthropic" : "OpenAi"}Tokenizer",
      max_prompt_tokens: window,
      max_output_tokens: 2000,
      provider_params: params.stringify_keys,
      vision_enabled: true,
      allowed_attachment_types: %w[pdf docx txt],
    ),
  )
end

def measured
  { capacity: yield }
rescue PREP::Error => e
  { reason: e.reason }
end

capacities = []
prepared = []
ActiveRecord::Base.transaction do
  SiteSetting.discourse_ai_enabled = true
  MODELS.each_key do |key|
    PROMPTS.each do |name, spec|
      capacities << { model: key, prompt: name, options: "none", **measured { llm(key).prompt_capacity(prompt(spec)) } }
    end
    OPTIONS.each do |name, options|
      next if name == "none"
      capacities << { model: key, prompt: "tools", options: name, **measured { llm(key).prompt_capacity(prompt(PROMPTS["tools"]), **options) } }
    end
  end
  CASES.each do |name, spec|
    $answers = (spec[:answers] || ["unused"]).dup
    given = prompt(spec)
    preparation = PREP.new(llm(spec[:model] || "open_ai"), threshold: spec[:threshold] || 80)
    state = nil
    if spec[:completions]
      state =
        DiscourseAi::Agents::SubagentExecutionState.new(
          execution_context: DiscourseAi::Completions::ExecutionContext.new,
          root_token_budget: 500_000,
          completion_count: spec[:completions],
        )
    end
    outcome =
      begin
        preparation.prepare!(
          given,
          user: Discourse.system_user,
          protected_user_index: spec[:request],
          subagent_execution_state: state,
          **(spec[:options] || {}),
        )
      rescue PREP::Error => e
        "error: #{e.reason}"
      end
    logs = AiApiAuditLog.where(feature_name: "context_compression").order(:id)
    prepared << {
      case: name,
      outcome: outcome,
      request: preparation.protected_user_index,
      messages: given.messages.map { |m| message_h(m) },
      summaries: logs.pluck(:raw_request_payload).map { |r| digest(r) },
    }
    logs.delete_all
  end
  raise ActiveRecord::Rollback
end

File.write(
  out_path,
  JSON.pretty_generate(
    {
      models: MODELS,
      uploads: UPLOADS,
      options: OPTIONS,
      prompts: PROMPTS,
      cases: CASES,
      capacities: capacities,
      prepared: prepared,
    },
  ) + "\n",
)
puts "#{capacities.length} capacities, #{prepared.length} preparations"
prepared.each { |p| puts "#{p[:case]}: #{p[:outcome]} #{p[:messages].map { |m| m[:type] }.join(" ")} (#{p[:summaries].length})" }
