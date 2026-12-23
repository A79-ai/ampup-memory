# Choosing a model

AmpUp Memory keeps and searches what it is given with no model at all. A language model is what it learns with:
it reads new episodes for facts, reconciles them with what is known, learns advice from sessions, judges runs,
routes `get_advice`, and dreams. One switch, `AMPUP_MEMORY_LLM`, sends all of that work to one place. A role can be
turned off alone (`AMPUP_MEMORY_DREAM=off`, ... in [configuration.md](configuration.md)), not sent elsewhere.

`ampup-memory serve --local` asks at its first run in a terminal and keeps the answer in `llm.json` in its data
directory, readable by you alone. `ampup-memory service install` and `ampup-memory service save-model` keep the
choice your shell's variables name there. The variables override `llm.json`. Delete the file to be asked again.

Embeddings are separate: they stay on the local model unless `AMPUP_MEMORY_EMBED` says otherwise. Choosing
Gemini, Claude Code or Codex here doesn't change them. `AMPUP_MEMORY_EMBED=off` embeds nothing: searches rank by
keyword alone, no model is fetched from Hugging Face and no embeddings API is called, whatever keys are set
(`/doctor`'s `embeddings` and each search's `"ranking": "keyword"` say so).

## The options

| Choice | Set | Default model | What leaves the machine |
|---|---|---|---|
| Ollama | `AMPUP_MEMORY_LLM=ollama` | `qwen2.5:3b` for every role | Nothing |
| Gemini API key | `AMPUP_MEMORY_LLM=gemini`, `GEMINI_API_KEY` (or `GOOGLE_API_KEY`) | `gemini-3.8-flash`; `gemini-pro-latest` to learn | Prompts, to Google |
| Claude Code | `AMPUP_MEMORY_LLM=claude` | `haiku`; `opus` to learn | Prompts, to Anthropic through Claude Code |
| Codex | `AMPUP_MEMORY_LLM=codex` | Codex's own default | Prompts, to OpenAI through Codex |
| Any CLI | `AMPUP_MEMORY_LLM=command`, `AMPUP_MEMORY_LLM_COMMAND="<command line>"` | Whatever the command runs | Whatever the command sends |
| OpenRouter key | `OPENROUTER_API_KEY` | `anthropic/claude-haiku-5.5`; `anthropic/claude-opus-5.5` to learn | Prompts, to OpenRouter |
| OpenAI key | `AMPUP_MEMORY_LLM=openai`, `OPENAI_API_KEY` | `gpt-5-mini` | Prompts, to OpenAI |
| Anthropic key | `AMPUP_MEMORY_LLM=anthropic`, `ANTHROPIC_API_KEY` | `claude-haiku-5-5`; `claude-opus-5-5` to learn | Prompts, to Anthropic |
| None (default) | `AMPUP_MEMORY_LLM=off`, or no `AMPUP_MEMORY_LLM`, provider key or saved choice | | Nothing; nothing is learned |

`AMPUP_MEMORY_LLM_MODEL` names one model for every role, the learning ones too; `AMPUP_MEMORY_ADVICE_MODEL` the one
that learns and compiles.

Only the backend you chose is called. Another key in the environment is never reached for. A decisions model
(a cheap yes/no judge) follows the choice: OpenAI's with an OpenAI key, OpenRouter's with an OpenRouter key, and
none with any other choice, where memory matches by shared words instead.

Which of a session's facts are worth keeping is judged with every choice. A session's record says much that is true
for an hour (a pull request is open, a commit isn't pushed yet); those statuses, what was looked up about other
companies, and private money matters are dropped, and what will still matter in a month is kept. With OpenAI or
OpenRouter the decisions model judges. With any other choice the model you chose is asked about the sessions read
together, up to 80 facts in one short prompt, so a CLI runs once more for a batch of sessions, not once a session. If
it fails, everything is kept. `AMPUP_MEMORY_EXTRACT_JUDGE=off` keeps everything.

A Gemini key set alone (`GEMINI_API_KEY`, with no other key) is adopted as an OpenRouter or Anthropic key is.
`GOOGLE_API_KEY` is read only where `AMPUP_MEMORY_LLM=gemini` asks for Gemini, since other Google tools set it too.

## Your coding agent's sign-in

`AMPUP_MEMORY_LLM=claude` or `codex` needs no key. Each model call runs the CLI you already use, signed in as you
are, and your plan's usage applies. AmpUp Memory never reads or copies the CLI's credentials. It only runs the
CLI. `service install` and the first run keep the path the CLI was found at, since a background service's `PATH`
is short.

Each run is cut off from your own setup:

- `claude -p --safe-mode` runs with no tools, hooks, plugins, MCP servers, skills or CLAUDE.md, and keeps no
  session.
- `codex exec --ephemeral` ignores your `config.toml` and rules, turns its tools off and runs in a read-only
  sandbox. A reply written after running a command is refused.
- Both run in an empty directory, with AmpUp Memory's own hooks off, so a call never records anything into
  memory itself.
- The prompt goes on stdin, never on the command line.

A run takes seconds to start, so this is slower than a key:

- `AMPUP_MEMORY_LLM_PARALLEL` (default 2) caps how many run at once, across every role.
- `AMPUP_MEMORY_MODEL_TIMEOUT_SECS` (default 600) stops one that runs too long.

`get_advice` checks that the advice it found fits the task before serving it. It waits 8 seconds for that
answer, or twice the routing model's slowest recent call where that is longer (at most 120; up to 120 until the
model has answered once since the server started), so a CLI that takes 10 to 20 seconds a run is waited for. A check that still isn't answered in time serves nothing, and its lookup
says so (`unchecked`, not `off_task`); the next check waits twice as long.

A CLI that isn't installed, isn't signed in, runs out of usage or times out counts as the model being down.
Episodes wait for it and are read once it works again. The server's log says which CLI and model it runs at
start.

With `AMPUP_MEMORY_LLM=command`, `AMPUP_MEMORY_LLM_COMMAND` may be `claude`, `codex` or any command line. A
command line runs through the shell, reads the prompt on stdin and writes the reply on stdout, and it gets
`AMPUP_MEMORY_LLM_MODEL` in its environment where that is set. Where the engine needs JSON, the prompt asks for it
and the reply is parsed as any model's is.

The `ask_memory` agent and `index`'s Memory Replay asked of the server (`POST /index/notes`) need a model that takes
tool calls. They aren't available on a CLI: use a key, or Ollama, for those.

`ask_memory`'s answers (and Studio's search overview, which shows them) have a switch of their own, off unless set,
so a model set up for everything else doesn't also start answering questions: `AMPUP_MEMORY_ANSWER` names the provider,
as `AMPUP_MEMORY_LLM` does (`openrouter`, `anthropic`, `openai`, ...), and `AMPUP_MEMORY_ANSWER_MODEL` the model,
the provider's small one by default (`anthropic/claude-haiku-5.5` on OpenRouter). Where both name one provider, answers
use its address and key (`AMPUP_MEMORY_LLM_URL`, `AMPUP_MEMORY_LLM_KEY`), and at a server of your own its model; another is called at its own address with its
own variable (`OPENROUTER_API_KEY`, ...). On Google Cloud, `AMPUP_MEMORY_ANSWER_MODEL` set alone to a Gemini
model answers through Vertex AI as the engine's service account, as before.
