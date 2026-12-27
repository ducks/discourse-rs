# frozen_string_literal: true
# Records, on a reference Discourse at the vendored commit, discourse-ai's
# built-in agent tools (the classes under DiscourseAi::Agents::Tools): each
# one's signature, name, help and catalog name keys, accepted options and
# whether ToolDiscovery may defer it, plus the tools other plugins register
# (DiscourseAi.register_feature agents' tools, DiscourseAi.register_tools).
# The signatures are Ruby code; the port reads them from this file and
# decides availability itself (Agent.all_available_tools' conditions).
# Researcher's signature reads assign_enabled: both variants are recorded.
# Also the system agents (name and description keys, bot user support).
# Run by scripts/record-ai-tools through `bin/rails runner`.
require "json"

out = ARGV[0]
abort "usage: ai_tools_export.rb <file>" if out.blank?

tools_module = DiscourseAi::Agents::Tools
base = tools_module::Tool

def tool_record(klass)
  id = klass.to_s.split("::").last
  record = { id: id, class: klass.to_s }
  begin
    record[:name] = klass.name
    record[:signature] = klass.signature.as_json
  rescue StandardError, NotImplementedError => e
    record[:error] = e.class.to_s
    return record
  end
  # Tool.help's key, or the key a tool's own `help` reads (its text when
  # the source names none, or builds the key from the tool, as Data
  # Explorer's since Discourse bc05ab50d65).
  help = klass.method(:help)
  if help.owner == DiscourseAi::Agents::Tools::Tool.singleton_class
    record[:help_key] =
      "discourse_ai.ai_bot.tool_help.#{klass.translation_key || klass.signature[:name]}"
  else
    file, line = help.source_location
    source = File.readlines(file)[(line - 1), 6].join
    key = source[/I18n\.t\(\s*"([^"]+)"\s*\)/, 1]
    key = nil if key&.include?('#{')
    key ? record[:help_key] = key : record[:help_text] = klass.help
  end
  record[:catalog_key] = "discourse_ai.tools.catalog_names.#{id.underscore}"
  record[:catalog_default] = klass.name.humanize.titleize
  record[:options] = klass.accepted_options.map do |option|
    { name: option.name, type: option.type.to_s, values: option.values, default: option.default }
  end
  # AiToolSerializer#deferable: `upfront?` decides since Discourse
  # 0fa6c12e23a (ToolDiscovery.deferable? is gone).
  record[:deferable] = !klass.upfront?
  # What Agent#craft_prompt and the reply loop ask of a tool class.
  message = klass.custom_system_message
  record[:system_message] = message if message.present?
  private_only = DiscourseAi::Agents::Tools::PrivateConversationOnly::ClassMethods
  flags = {
    private_conversation_only: klass.singleton_class.ancestors.include?(private_only),
    allow_partial_tool_calls: klass.allow_partial_tool_calls?,
    requires_approval: klass.requires_approval?,
    mandatory_approval: klass.mandatory_approval?,
    long_running: klass.long_running?,
    injects_prompt: klass.method(:inject_prompt).owner != DiscourseAi::Agents::Tools::Tool.singleton_class,
    restricted:
      klass.singleton_class.instance_method(:available_for_context?).owner !=
        DiscourseAi::Agents::Tools::Tool.singleton_class,
  }
  record.merge!(flags.select { |_, on| on })
  record
end

builtin =
  tools_module
    .constants
    .sort
    .filter_map do |const|
      klass = tools_module.const_get(const)
      next if !klass.is_a?(Class) || !(klass <= base)
      tool_record(klass)
    end

researcher_assign =
  if SiteSetting.respond_to?(:assign_enabled)
    previous = SiteSetting.assign_enabled
    begin
      SiteSetting.assign_enabled = true
      tools_module::Researcher.signature.as_json
    ensure
      SiteSetting.assign_enabled = previous
    end
  end

# Tools registered by other plugins: through a feature's agent (the raw,
# unfiltered register: listed whether or not the plugin is enabled) or on
# their own (a filtered register: only while the plugin is enabled).
external = []
DiscoursePluginRegistry
  ._raw_external_ai_features
  .each do |entry|
    agent_klass = entry[:value][:agent_klass]
    next if agent_klass.nil?
    agent_klass.new.tools.each do |klass|
      external << tool_record(klass).merge(plugin: entry[:plugin].name, via: "agent")
    end
  end
DiscoursePluginRegistry
  ._raw_external_ai_tools
  .each do |entry|
    external << tool_record(entry[:value]).merge(plugin: entry[:plugin].name, via: "standalone")
  end

# The system agents (built-in and registered by other plugins) by id: their
# name and description as the i18n keys Agent.name and .description read
# (or the text, for a class with names of its own), and whether they may
# have a bot user.
# What a prompt reads of the site is left as a %{name} for the port to fill.
def agent_runtime(klass)
  agent = klass.new
  setting = SiteSetting.singleton_class
  setting.alias_method(:recorded_default_locale, :default_locale)
  setting.define_method(:default_locale) { "%{default_locale}" }
  if klass == DiscourseAi::Agents::SqlHelper
    klass.instance_variable_set(
      :@schema,
      { priority_tables: "%{priority_tables}", other_tables: "%{other_tables}" },
    )
  end
  if klass == DiscourseAi::Agents::LocaleDetector
    agent.define_singleton_method(:configured_locale_lines) { "%{configured_locale_lines}" }
  end
  names = ->(tools) { tools.map { |tool| tool.to_s } }
  {
    system_prompt: agent.system_prompt,
    tools: names.call(agent.tools),
    required_tools: names.call(agent.required_tools),
    force_tool_use: names.call(agent.force_tool_use),
    forced_tool_count: agent.forced_tool_count,
    temperature: agent.temperature,
    top_p: agent.top_p,
    response_format: agent.response_format,
    examples: agent.examples,
    # The row's effort is used; kept to compare with the seeds.
    thinking_effort: agent.thinking_effort,
  }
ensure
  setting.alias_method(:default_locale, :recorded_default_locale)
  setting.remove_method(:recorded_default_locale)
end

agent_base = DiscourseAi::Agents::Agent.singleton_class
system_agents =
  DiscourseAi::Agents::Agent.system_agents.map do |klass, id|
    text = ->(m) do
      if klass.method(m).owner == agent_base
        { key: "discourse_ai.ai_bot.agents.#{klass.to_s.demodulize.underscore}.#{m}" }
      else
        { text: klass.public_send(m) }
      end
    end
    {
      id: id,
      class: klass.to_s,
      name: text.call(:name),
      description: text.call(:description),
      supports_bot_user: klass.supports_bot_user?,
      # A system agent runs as its class says, whatever its row does. Those of
      # other plugins build their prompts as they run, and run with them.
      runtime: (agent_runtime(klass) if klass.to_s.start_with?("DiscourseAi::")),
    }
  end

record = {
  builtin: builtin,
  system_agents: system_agents,
  researcher_assign_signature: researcher_assign,
  external: external,
  tool_discovery_minimum: DiscourseAi::Agents::ToolDiscovery::MINIMUM_SELECTED_TOOLS,
  subagent_max_prompt_length: DiscourseAi::Agents::SubagentRunner::MAX_PROMPT_LENGTH,
  # LocaleSiteSetting.language_names, for LocaleDetector's prompt.
  language_names: LocaleSiteSetting.language_names.transform_values { |names| names["name"] },
  # For checking the port's availability rules against the reference's
  # settings at recording time.
  available_now: DiscourseAi::Agents::Agent.all_available_tools.map { |k| k.to_s.split("::").last },
}

File.write(out, JSON.pretty_generate(record) + "\n")
puts "#{builtin.size} built-in tools, #{external.size} external"
