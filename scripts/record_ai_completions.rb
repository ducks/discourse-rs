# frozen_string_literal: true

# Record what discourse-ai's completions layer sends each provider and makes
# of its answers, for tests/ai_completions_recorded.rs to compare with. Every
# prompt goes through every model with the provider's HTTP stubbed; nothing
# leaves the process and nothing is saved. scripts/record-ai-completions runs
# it on the reference agent.

out_path = ARGV[0]

CHAT = "/v1/chat/completions"
MODELS = {
  "open_ai" => ["open_ai", "gpt-4.1", CHAT, {}],
  "open_ai_xml" => ["open_ai", "gpt-4.1", CHAT, { disable_native_tools: true }],
  "open_ai_reasoning" => ["open_ai", "gpt-5.2", CHAT, {}],
  "azure" => ["azure", "gpt-4.1", CHAT, {}],
  "responses" => ["open_ai", "gpt-5.2", "/v1/responses", {}],
  "responses_xml" => ["open_ai", "gpt-5.2", "/v1/responses", { disable_native_tools: true }],
  "open_router" => ["open_router", "x/y", CHAT, {}],
  "mistral" => ["mistral", "mistral-large", CHAT, {}],
  "vllm" => ["vllm", "qwen3", CHAT, {}],
  "samba_nova" => ["samba_nova", "Meta-Llama-3.3-70B", CHAT, {}],
  "hugging_face" => ["hugging_face", "llama", "/generate", {}],
  "cohere" => ["cohere", "command-r-plus", "/v1/chat", {}],
  "ollama" => ["ollama", "llama3", "/api/chat", { enable_native_tool: true }],
  "ollama_xml" => ["ollama", "llama3", "/api/chat", {}],
  "anthropic" => ["anthropic", "claude-sonnet-4-5", "/v1/messages", {}],
  "anthropic_xml" => [
    "anthropic",
    "claude-sonnet-4-5",
    "/v1/messages",
    { disable_native_tools: true },
  ],
  "anthropic_adaptive" => [
    "anthropic",
    "claude-opus-4-6",
    "/v1/messages",
    { adaptive_thinking: true, prompt_caching: "tool_results" },
  ],
  "anthropic_prefill" => [
    "anthropic",
    "claude-sonnet-4-5",
    "/v1/messages",
    { disable_native_structured_output: true, prompt_caching: "always" },
  ],
  "bedrock_claude" => [
    "aws_bedrock",
    "anthropic.claude-sonnet-4-5-20250929-v1:0",
    "",
    { region: "us-east-1", access_key_id: "AKID" },
  ],
  "bedrock_nova" => [
    "aws_bedrock",
    "amazon.nova-pro-v1:0",
    "",
    { region: "us-east-1", access_key_id: "AKID" },
  ],
  "converse_claude" => [
    "aws_bedrock_converse",
    "anthropic.claude-sonnet-4-5-20250929-v1:0",
    "",
    { region: "us-east-1", access_key_id: "AKID", prompt_caching: "tool_results" },
  ],
  "converse_nova" => [
    "aws_bedrock_converse",
    "amazon.nova-pro-v1:0",
    "",
    { region: "us-east-1", access_key_id: "AKID" },
  ],
  "gemini" => ["google", "gemini-2.5-flash", "/v1beta/models/gemini-2.5-flash", {}],
  "gemini_3" => ["google", "gemini-3-flash", "/v1beta/models/gemini-3-flash", {}],
  "gemini_xml" => [
    "google",
    "gemini-2.5-flash",
    "/v1beta/models/gemini-2.5-flash",
    { disable_native_tools: true },
  ],
  "interactions" => ["gemini_interactions", "gemini-3-flash", "/v1beta/interactions", {}],
}.freeze

TOOLS = [
  {
    name: "echo",
    description: "Echo it back",
    parameters: [
      { name: "text", type: "string", description: "What to echo", required: true },
      { name: "times", type: "integer", description: "How often" },
      { name: "tags", type: "array", item_type: "string", description: "Tags" },
      { name: "tone_of_voice", type: "string", description: "Tone", enum: %w[loud soft] },
    ],
  },
  {
    name: "look_up",
    description: "Look it up",
    json_schema: {
      type: "object",
      properties: {
        search_term: {
          type: "string",
        },
        maxResults: {
          type: "integer",
        },
      },
      required: ["search_term"],
    },
  },
].freeze

def call(id, name, args, **extra)
  { type: "tool_call", content: { name: name, arguments: args }.to_json, name: name, id: id, **extra }
end

def result(id, name, content, **extra)
  { type: "tool", content: content, name: name, id: id, **extra }
end

ASK = { type: "user", content: "Echo hello, please" }.freeze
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
        ok: {
          type: "boolean",
        },
      },
      required: ["message"],
      additionalProperties: false,
    },
    strict: true,
  },
}.freeze

PROMPTS = {
  "tools" => { messages: [ASK], tools: TOOLS },
  "tool_history" => {
    tools: TOOLS,
    messages: [
      ASK,
      { type: "model", content: "Sure, one moment." },
      call("c1", "echo", { text: "<b>hello</b> & more", times: 2 }),
      result("c1", "echo", { echoed: "hello hello" }.to_json),
      { type: "model", content: "hello hello" },
      { type: "user", id: "sam", content: "And <b>again</b>?" },
    ],
  },
  "tool_batches" => {
    tools: TOOLS,
    messages: [
      ASK,
      call(
        "c1",
        "echo",
        { text: "a" },
        provider_data: {
          batch_id: "b1",
          thought_signature: "sig1",
          vllm: {
            tool_batch_id: "v1",
          },
          open_ai_responses: {
            id: "fc_1",
            call_id: "c1",
          },
        },
      ),
      call(
        "c2",
        "look_up",
        { search_term: "b" },
        provider_data: {
          batch_id: "b1",
          vllm: {
            tool_batch_id: "v1",
          },
          open_ai_responses: {
            id: "fc_2",
            call_id: "c2",
          },
        },
      ),
      result("c1", "echo", "plain text", provider_data: { batch_id: "b1", vllm: { tool_batch_id: "v1" } }),
      result("c2", "look_up", "[1, 2]", provider_data: { batch_id: "b1", vllm: { tool_batch_id: "v1" } }),
      { type: "user", content: "Thanks" },
    ],
  },
  "tool_last" => {
    tools: TOOLS,
    messages: [ASK, call("c1", "echo", { text: "hello" }), result("c1", "echo", "hello")],
  },
  "interactions_steps" => {
    tools: TOOLS,
    messages: [
      ASK,
      call(
        "c1",
        "echo",
        { text: "a" },
        provider_data: {
          gemini_interactions: {
            steps: [
              { type: "thought", signature: "s1" },
              { type: "function_call", id: "c1", name: "echo", arguments: { text: "a" } },
            ],
          },
        },
      ),
      result("c1", "echo", "a"),
    ],
  },
  "tools_gone" => {
    messages: [ASK, call("c1", "echo", { text: "hello" }), result("c1", "echo", "hello")],
  },
  "incomplete_tools" => {
    tools: TOOLS,
    messages: [ASK, call("c1", "echo", { text: "hello" }), { type: "user", content: "Hm?" }],
  },
  "forced_tool" => { messages: [ASK], tools: TOOLS, tool_choice: "echo" },
  "no_more_tools" => {
    tools: TOOLS,
    tool_choice: "none",
    messages: [ASK, call("c1", "echo", { text: "hello" }), result("c1", "echo", "hello")],
  },
  "native_tools" => { messages: [ASK], tools: TOOLS, native_tools: %w[web_search web_fetch] },
  "only_native_tools" => { messages: [ASK], native_tools: %w[web_search] },
  "names_and_turns" => {
    messages: [
      { type: "model", content: "I start" },
      { type: "user", id: "sam", content: "One" },
      { type: "user", id: "J\u00f6rg \u6f22", content: "Two" },
      { type: "model", content: "Three" },
      { type: "model", content: "Four" },
      { type: "user", content: "Five" },
    ],
  },
  "thinking_history" => {
    messages: [
      ASK,
      {
        type: "model",
        content: "hello",
        thinking: "They want hello",
        thinking_provider_info: {
          anthropic: {
            signature: "sigA",
            redacted: false,
          },
          bedrock_converse: {
            signature: "sigB",
            redacted: false,
          },
          open_ai_responses: {
            reasoning_id: "rs_1",
            encrypted_content: "enc",
            next_message_id: "msg_1",
          },
          gemini: {
            thought_signature_parts: [{ text: "hello", thoughtSignature: "sigG" }],
          },
          gemini_interactions: {
            steps: [{ type: "thought", signature: "s1" }],
          },
        },
      },
      { type: "user", content: "Again" },
    ],
  },
  "server_tool_history" => {
    native_tools: %w[web_search],
    messages: [
      ASK,
      {
        type: "model",
        content: "Found it",
        thinking_provider_info: {
          anthropic: {
            content_blocks: [
              { type: "server_tool_use", id: "s1", name: "web_search", input: { query: "q" } },
              { type: "web_search_tool_result", tool_use_id: "s1", content: [] },
              { type: "text", text: "Found it" },
            ],
          },
          open_ai_responses: {
            output_items: [
              { type: "web_search_call", id: "ws_1", action: { type: "search", query: "q" } },
              {
                type: "message",
                id: "msg_1",
                role: "assistant",
                content: [{ type: "output_text", text: "Found it" }],
              },
            ],
          },
        },
      },
      { type: "user", content: "Again" },
    ],
  },
  "format" => { messages: [ASK], options: { response_format: FORMAT } },
  "format_tools" => { messages: [ASK], tools: TOOLS, options: { response_format: FORMAT } },
  "thinking" => {
    messages: [ASK],
    tools: TOOLS,
    options: {
      thinking_effort: "medium",
      output_thinking: true,
      max_tokens: 9000,
      extra_model_params: {
        include_thought_summaries: true,
      },
    },
  },
  "forced_thinking" => {
    messages: [ASK],
    tools: TOOLS,
    tool_choice: "echo",
    options: {
      thinking_effort: "low",
    },
  },
}.freeze

def sse(*events)
  events.map { |e| "data: #{e.to_json}\n\n" }.join
end

def chat_delta(delta, finish = nil)
  { id: "resp_1", choices: [{ index: 0, delta: delta, finish_reason: finish }] }
end

def chat(message, finish = "stop")
  {
    id: "resp_1",
    choices: [{ index: 0, message: { role: "assistant", **message }, finish_reason: finish }],
    usage: {
      prompt_tokens: 20,
      completion_tokens: 9,
    },
  }.to_json
end

XML_CALL =
  "Let me see.\n<function_calls>\n<invoke>\n<tool_name>echo</tool_name>\n<parameters>\n" \
    "<text>hi there</text>\n<times>3</times>\n<tags>[\"a\",\"b\"]</tags>\n</parameters>\n</invoke>\n</function_calls>"
JSON_TEXT = { message: "hello \"you\"", ok: true }.to_json
TAGGED = "<thinking>secret</thinking>Hello <search_quality_score>5</search_quality_score>there"
PNG =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="

def claude_events(blocks, stop: "end_turn")
  [
    { type: "message_start", message: { usage: { input_tokens: 12, cache_read_input_tokens: 3 } } },
    *blocks.each_with_index.flat_map do |(start, deltas), i|
      [
        { type: "content_block_start", index: i, content_block: start },
        *deltas.map { |d| { type: "content_block_delta", index: i, delta: d } },
        { type: "content_block_stop", index: i },
      ]
    end,
    { type: "message_delta", delta: { stop_reason: stop }, usage: { output_tokens: 7 } },
    { type: "message_stop" },
  ]
end

def claude(content, stop: "end_turn")
  { content: content, stop_reason: stop, usage: { input_tokens: 12, output_tokens: 7 } }.to_json
end

def text_deltas(text)
  text.scan(/.{1,7}/m)
end

def claude_text(text)
  sse(*claude_events([[{ type: "text", text: "" }, text_deltas(text).map { |t| { type: "text_delta", text: t } }]]))
end

def chat_text(text)
  sse(*text_deltas(text).map { |t| chat_delta({ content: t }) }, chat_delta({}, "stop"))
end

def gemini(*parts, finish: "STOP", **candidate)
  {
    candidates: [{ content: { parts: parts }, finishReason: finish, **candidate }],
    usageMetadata: {
      promptTokenCount: 5,
      candidatesTokenCount: 6,
      thoughtsTokenCount: 2,
    },
  }
end

ALL = { output_thinking: true, partial_tool_calls: true }.freeze
SEARCH = {
  webSearchQueries: ["ruby", "rust"],
  groundingChunks: [{ web: { uri: "https://x.test" } }],
  searchEntryPoint: {
    renderedContent: "x",
  },
}.freeze
RESPONSE_ITEMS = [
  { type: "reasoning", id: "rs_1", encrypted_content: "enc", summary: [{ type: "summary_text", text: "one" }, { type: "summary_text", text: "two" }] },
  { type: "web_search_call", id: "ws_1", action: { type: "search", queries: %w[a b] } },
  { type: "message", id: "msg_1", content: [{ type: "output_text", text: "Hello" }] },
  { type: "function_call", id: "fc_1", call_id: "c1", name: "echo", arguments: "{\"text\":\"hi\"}" },
].freeze
STEPS = [
  { type: "thought", signature: "s1", summary: [{ type: "text", text: "one" }, { type: "text", text: "two" }] },
  { type: "google_search_call", id: "g1", arguments: { queries: ["ruby"] } },
  { type: "code_execution_call", id: "x1", arguments: { language: "Python", code: "print('```')\n" } },
  {
    type: "model_output",
    content: [
      {
        type: "text",
        text: "Hello",
        annotations: [{ type: "place_citation", name: "A [b]", url: "https://maps.test/a" }],
      },
    ],
  },
  { type: "function_call", id: "c1", name: "echo", arguments: { text: "hi" } },
].freeze

# model, prompt, options over the prompt's, streamed, the provider's answer
ANSWERS = {
  "chat_tools" => [
    %w[open_ai vllm],
    "tools",
    ALL,
    chat(
      {
        content: "Sure",
        reasoning: "hmm",
        tool_calls: [
          { id: "c1", function: { name: "echo", arguments: "{\"text\":\"hi\",\"times\":2}" } },
          { id: "c2", function: { name: "echo", arguments: "not json" } },
        ],
      },
      "tool_calls",
    ),
    sse(
      chat_delta({ reasoning: "hm" }),
      chat_delta({ reasoning: "m" }),
      chat_delta({ content: "Sure" }),
      chat_delta({ tool_calls: [{ index: 0, id: "c1", function: { name: "echo", arguments: "{\"text\":\"h" } }] }),
      chat_delta({ tool_calls: [{ index: 0, function: { arguments: "i\"}" } }] }),
      chat_delta({ tool_calls: [{ index: 1, id: "c2", function: { name: "echo", arguments: "{\"text\":\"yo\"}" } }] }),
      chat_delta({}, "tool_calls"),
    ),
  ],
  "xml_tools" => [
    %w[open_ai_xml samba_nova],
    "tools",
    { partial_tool_calls: true },
    chat({ content: XML_CALL }),
    chat_text(XML_CALL),
  ],
  "chat_format" => [%w[open_ai mistral samba_nova], "format", {}, chat({ content: JSON_TEXT }), chat_text(JSON_TEXT)],
  "chat_format_broken" => [%w[open_ai], "format", {}, chat({ content: "Not {json" }), chat_text("Not {json")],
  "responses_all" => [
    %w[responses],
    "native_tools",
    ALL,
    { status: "completed", output: RESPONSE_ITEMS, usage: { input_tokens: 9, output_tokens: 4 } }.to_json,
    sse(
      { type: "response.output_item.added", item: { type: "reasoning", id: "rs_1" } },
      { type: "response.reasoning_summary_text.delta", item_id: "rs_1", delta: "one" },
      { type: "response.reasoning_summary_part.done", item_id: "rs_1" },
      { type: "response.reasoning_summary_part.added", item_id: "rs_1" },
      { type: "response.reasoning_summary_text.delta", item_id: "rs_1", delta: "two" },
      { type: "response.output_item.done", item: RESPONSE_ITEMS[0] },
      { type: "response.output_item.done", item: RESPONSE_ITEMS[1] },
      { type: "response.output_text.delta", delta: "Hel" },
      { type: "response.output_text.delta", delta: "lo" },
      { type: "response.output_item.done", item: RESPONSE_ITEMS[2] },
      { type: "response.output_item.added", item: { type: "function_call", id: "fc_1", call_id: "c1", name: "echo" } },
      { type: "response.function_call_arguments.delta", delta: "{\"text\":\"h" },
      { type: "response.function_call_arguments.delta", delta: "i\"}" },
      { type: "response.output_item.done", item: RESPONSE_ITEMS[3] },
      { type: "response.completed", response: { status: "completed", output: RESPONSE_ITEMS, usage: { input_tokens: 9, output_tokens: 4 } } },
    ),
  ],
  "claude_all" => [
    %w[anthropic],
    "native_tools",
    ALL,
    claude(
      [
        { type: "thinking", thinking: "hmm", signature: "sig" },
        { type: "redacted_thinking", data: "zzz" },
        { type: "server_tool_use", id: "s1", name: "web_search", input: { query: "q" } },
        { type: "web_search_tool_result", tool_use_id: "s1", content: [] },
        { type: "text", text: "Hello" },
        { type: "tool_use", id: "c1", name: "echo", input: { text: "hi" } },
      ],
      stop: "tool_use",
    ),
    sse(
      *claude_events(
        [
          [
            { type: "thinking", thinking: "" },
            [{ type: "thinking_delta", thinking: "hmm" }, { type: "signature_delta", signature: "sig" }],
          ],
          [{ type: "redacted_thinking", data: "zzz" }, []],
          [
            { type: "server_tool_use", id: "s1", name: "web_search", input: {} },
            [{ type: "input_json_delta", partial_json: "{\"query\":\"q\"}" }],
          ],
          [{ type: "web_search_tool_result", tool_use_id: "s1", content: [] }, []],
          [{ type: "text", text: "" }, [{ type: "text_delta", text: "Hello" }]],
          [
            { type: "tool_use", id: "c1", name: "echo", input: {} },
            [
              { type: "input_json_delta", partial_json: "{\"text\":\"h" },
              { type: "input_json_delta", partial_json: "i\"}" },
            ],
          ],
        ],
        stop: "tool_use",
      ),
    ),
  ],
  "claude_tags" => [%w[anthropic anthropic_xml], "tools", {}, claude([{ type: "text", text: TAGGED }]), claude_text(TAGGED)],
  "claude_only_hidden" => [
    %w[anthropic anthropic_xml],
    "tools",
    {},
    claude([{ type: "text", text: "<thinking>secret</thinking>" }]),
    claude_text("<thinking>secret</thinking>"),
  ],
  "claude_unclosed" => [%w[anthropic anthropic_xml], "tools", {}, claude([{ type: "text", text: "Hi <thin" }]), claude_text("Hi <thin")],
  "claude_xml_call" => [%w[anthropic_xml], "tools", { partial_tool_calls: true }, claude([{ type: "text", text: XML_CALL }]), claude_text(XML_CALL)],
  "claude_format" => [%w[anthropic], "format_tools", {}, claude([{ type: "text", text: JSON_TEXT }]), claude_text(JSON_TEXT)],
  "claude_prefilled" => [
    %w[anthropic_prefill],
    "format_tools",
    {},
    claude([{ type: "text", text: JSON_TEXT[1..] }]),
    claude_text(JSON_TEXT[1..]),
  ],
  "bedrock_claude" => [
    %w[bedrock_claude],
    "tools",
    ALL,
    claude([{ type: "text", text: "Hello" }, { type: "tool_use", id: "c1", name: "echo", input: { text: "hi" } }]),
    nil,
  ],
  "gemini_all" => [
    %w[gemini gemini_3],
    "native_tools",
    { **ALL, extra_model_params: { include_thought_summaries: true } },
    gemini(
      { text: "hmm", thought: true },
      { text: "Hello", thoughtSignature: "sigT" },
      { functionCall: { name: "echo", args: { text: "a" } }, thoughtSignature: "sigC" },
      { functionCall: { name: "echo", args: { text: "b" } } },
      groundingMetadata: SEARCH,
      urlContextMetadata: {
        urlMetadata: [{ retrievedUrl: "https://x.test" }],
      },
    ).to_json,
    sse(
      gemini({ text: "hm", thought: true }, finish: nil),
      gemini({ text: "m", thought: true }, finish: nil),
      gemini({ text: "Hello", thoughtSignature: "sigT" }, finish: nil),
      gemini({ functionCall: { name: "echo", args: { text: "a" } }, thoughtSignature: "sigC" }, finish: nil),
      gemini({ functionCall: { name: "echo", args: { text: "b" } } }, finish: nil),
      gemini({ text: "" }, groundingMetadata: SEARCH),
    ),
  ],
  "gemini_format" => [%w[gemini], "format", {}, gemini({ text: JSON_TEXT }).to_json, sse(gemini({ text: JSON_TEXT }))],
  "gemini_media" => [
    %w[gemini],
    "names_and_turns",
    {},
    gemini({ text: "Here" }, { inlineData: { mimeType: "image/png", data: PNG } }).to_json,
    sse(gemini({ text: "Here" }, { inlineData: { mimeType: "image/png", data: PNG } })),
  ],
  "interactions_all" => [
    %w[interactions],
    "native_tools",
    { **ALL, extra_model_params: { include_thought_summaries: true } },
    { status: "completed", steps: STEPS, usage: { total_input_tokens: 9, total_output_tokens: 4 } }.to_json,
    sse(
      { event_type: "step.start", step: { type: "thought" } },
      { event_type: "step.delta", delta: { type: "thought_summary", content: { type: "text", text: "one" } } },
      { event_type: "step.delta", delta: { type: "thought_signature", signature: "s1" } },
      { event_type: "step.stop" },
      { event_type: "step.start", step: STEPS[1] },
      { event_type: "step.stop" },
      { event_type: "step.start", step: { type: "function_call", id: "c1", name: "echo" } },
      { event_type: "step.delta", delta: { type: "arguments_delta", arguments: "{\"text\":\"h" } },
      { event_type: "step.delta", delta: { type: "arguments_delta", arguments: "i\"}" } },
      { event_type: "step.stop" },
      { event_type: "step.start", step: { type: "model_output" } },
      { event_type: "step.delta", delta: { type: "text", text: "Hello" } },
      { event_type: "step.stop", step: STEPS[3] },
      { event_type: "interaction.completed", interaction: { status: "completed", usage: { total_input_tokens: 9, total_output_tokens: 4 } } },
    ),
  ],
  "ollama_calls" => [
    %w[ollama],
    "tools",
    {},
    {
      message: {
        role: "assistant",
        content: "Sure",
        tool_calls: [
          { function: { name: "echo", arguments: { text: "a" } } },
          { function: { name: "echo", arguments: { text: "b" } } },
        ],
      },
      done: true,
      prompt_eval_count: 5,
      eval_count: 6,
    }.to_json,
    nil,
  ],
  "cohere_calls" => [
    %w[cohere],
    "tools",
    {},
    { text: "Sure", meta: { billed_units: { input_tokens: 5, output_tokens: 6 } } }.to_json,
    [
      { event_type: "text-generation", text: "Sure" },
      {
        event_type: "tool-calls-generation",
        tool_calls: [
          { name: "echo", parameters: { text: "a" } },
          { name: "echo", parameters: { text: "b" } },
        ],
      },
      { event_type: "stream-end", response: { meta: { billed_units: { input_tokens: 5, output_tokens: 6 } } } },
    ].map { |e| "#{e.to_json}\n" }.join,
  ],
}.freeze

# What a payload case is answered with: only the request matters.
def plain_answer(provider, name, url)
  case provider
  when "anthropic"
    claude([{ type: "text", text: "ok" }])
  when "aws_bedrock"
    if name.include?("nova")
      { output: { message: { content: [{ text: "ok" }] } }, usage: { inputTokens: 1, outputTokens: 1 } }.to_json
    else
      claude([{ type: "text", text: "ok" }])
    end
  when "google"
    gemini({ text: "ok" }).to_json
  when "gemini_interactions"
    { status: "completed", steps: [{ type: "model_output", content: [{ type: "text", text: "ok" }] }] }.to_json
  when "cohere"
    { text: "ok" }.to_json
  when "ollama"
    { message: { content: "ok" }, prompt_eval_count: 1, eval_count: 1 }.to_json
  when "hugging_face"
    { choices: [{ message: { content: "ok" } }], usage: {} }.to_json
  when "aws_bedrock_converse"
    { output: { message: { role: "assistant", content: [{ text: "ok" }] } }, stopReason: "end_turn", usage: { inputTokens: 1, outputTokens: 1, totalTokens: 2 } }.to_json
  else
    if url.end_with?("/v1/responses")
      { status: "completed", output: [{ type: "message", content: [{ type: "output_text", text: "ok" }] }] }.to_json
    else
      chat({ content: "ok" })
    end
  end
end

class StubResponse
  def initialize(body)
    @body = body
  end

  def code
    "200"
  end

  def body
    @body
  end

  def read_body
    return @body if !block_given?
    # One event a chunk, as a provider sends them.
    @body.split(@body.include?("\n\n") ? /(?<=\n\n)/ : /(?<=\n)/).each { |event| yield event }
  end

  def [](_)
    nil
  end
end

class StubHttp
  def initialize(body)
    @body = body
  end

  def request(_)
    yield StubResponse.new(@body)
  end

  def finish
  end
end

$answer = nil
FinalDestination::HTTP.define_singleton_method(:start) do |*_args, **_opts, &blk|
  blk.call(StubHttp.new($answer))
end
require "aws-sdk-bedrockruntime"
Aws.config[:bedrockruntime] = {
  stub_responses: {
    converse: {
      output: {
        message: {
          role: "assistant",
          content: [{ text: "ok" }],
        },
      },
      stop_reason: "end_turn",
      usage: {
        input_tokens: 1,
        output_tokens: 1,
        total_tokens: 2,
      },
      metrics: {
        latency_ms: 1,
      },
    },
  },
}

def partial_h(partial)
  case partial
  when nil
    nil
  when String
    { text: partial.dup }
  when DiscourseAi::Completions::ToolCall
    {
      tool: partial.name,
      id: partial.id,
      parameters: partial.parameters.deep_dup,
      partial: !!partial.partial,
      provider_data: partial.provider_data.deep_dup,
    }
  when DiscourseAi::Completions::Thinking
    {
      thinking: partial.message&.dup,
      partial: !!partial.partial,
      provider_info: partial.provider_info.deep_dup,
    }
  when DiscourseAi::Completions::StructuredOutput
    { structured: partial.to_s.dup, finished: partial.finished?, broken: partial.broken? }
  else
    { other: partial.class.name }
  end
end

def run(model_key, prompt_key, extra, stream, answer)
  provider, name, path, params = MODELS[model_key]
  spec = PROMPTS[prompt_key].deep_dup
  model =
    LlmModel.new(
      display_name: name,
      name: name,
      provider: provider,
      url: path.empty? ? nil : "http://127.0.0.1:9#{path}",
      api_key: "the-key",
      tokenizer:
        (
          if provider == "anthropic"
            "DiscourseAi::Tokenizer::AnthropicTokenizer"
          else
            "DiscourseAi::Tokenizer::OpenAiTokenizer"
          end
        ),
      max_prompt_tokens: 200_000,
      provider_params: params.stringify_keys,
      vision_enabled: false,
    )
  options = { **(spec[:options] || {}), **extra }
  tool_choice = spec[:tool_choice]
  tool_choice = :none if tool_choice == "none"
  streamed = []
  error = nil
  returned = nil
  $answer = answer
  begin
    prompt =
      DiscourseAi::Completions::Prompt.new(
        "You are a helpful bot",
        messages: spec[:messages].map { |m| m.merge(type: m[:type].to_sym) },
        tools: spec[:tools] || [],
        tool_choice: tool_choice,
        native_tools: spec[:native_tools] || [],
      )
    blk = stream ? ->(partial) { streamed << partial_h(partial) } : nil
    returned =
      DiscourseAi::Completions::Llm.proxy(model).generate(
        prompt,
        user: Discourse.system_user,
        feature_name: "recorded",
        **options,
        &blk
      )
  rescue StandardError => e
    error = "#{e.class}: #{e.message}"
  end
  log = AiApiAuditLog.where(feature_name: "recorded").order(:id).last
  recorded = {
    model: model_key,
    prompt: prompt_key,
    options: extra,
    stream: stream,
    answer: answer,
    request: log&.raw_request_payload,
    streamed: (streamed if stream),
    returned: Array.wrap(returned).map { |p| partial_h(p) },
    error: error,
    log:
      log&.then do |l|
        l.slice(:request_tokens, :response_tokens, :cache_read_tokens, :completion_state, :stop_reason)
      end,
  }.compact
  AiApiAuditLog.where(feature_name: "recorded").delete_all
  recorded
end

cases = []
ActiveRecord::Base.transaction do
  SiteSetting.discourse_ai_enabled = true
  MODELS.each do |model_key, (provider, name, path, _)|
    PROMPTS.each_key do |prompt_key|
      cases << run(model_key, prompt_key, {}, false, plain_answer(provider, name, path))
    end
  end
  ANSWERS.each do |key, (models, prompt_key, options, whole, streamed)|
    models.each do |model_key|
      cases << run(model_key, prompt_key, options, false, whole).merge(answer_case: key)
      cases << run(model_key, prompt_key, options, true, streamed).merge(answer_case: key) if streamed
    end
  end
  raise ActiveRecord::Rollback
end
File.write(
  out_path,
  JSON.pretty_generate({ models: MODELS, prompts: PROMPTS, cases: cases }) + "\n",
)
errors = cases.filter_map { |c| "#{c[:model]}/#{c[:prompt]}: #{c[:error]}" if c[:error] }
puts "#{cases.length} cases, #{errors.length} errors"
puts errors.uniq
