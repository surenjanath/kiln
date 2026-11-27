Chat templates kiln supplies when a GGUF has no `tokenizer.chat_template` (Ollama keeps templates
in a separate Go-template layer, which llama.cpp cannot read).

- `gpt-oss.jinja`: OpenAI's harmony template, from https://huggingface.co/openai/gpt-oss-20b/blob/main/chat_template.jinja (Apache-2.0).
