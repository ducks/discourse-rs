# discourse_ai-tokenizers data

`claude-v1-tokenization.json` is the Anthropic tokenizer the reference's
`discourse_ai-tokenizers` gem (0.4.2, Gemfile.lock at the vendored commit)
ships in its `vendor/` directory, copied unchanged (sha256
c241737df24b4e7f7c9af4fdcee29a0ca903dcb288a8b753bc346a3092911767). The gem
took it from Anthropic's Python SDK, under the MIT License
(https://github.com/anthropics/anthropic-sdk-python/blob/main/LICENSE).

`DiscourseAi::Tokenizer::AnthropicTokenizer` reads it with the `tokenizers`
gem (Hugging Face tokenizers); src/plugins/ai/tokenizer/claude.rs reads it
here. OpenAI's o200k_base comes with the tiktoken-rs crate, the library
tiktoken_ruby wraps.

The gem's other vocabularies (Gemini, Llama 3, Mistral, Qwen and the
embedding models', 9 to 33 MB each) are not vendored: the LLM ones are
fetched, checksum-verified, by deploy/fetch-ai-tokenizers into
AI_TOKENIZERS_DIR (src/plugins/ai/tokenizer/vocabulary.rs), and a model
configured with one that is missing is refused where it would count tokens.
