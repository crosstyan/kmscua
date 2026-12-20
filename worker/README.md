# cua-planner

A small, persistent Go process running the [Dive Makeup Classic planners](NOTICE.md),
the native Google Gemini planner, and multimodal structured decision engines.
It accepts one JSON request per line on stdin and returns one proposal or
structured decision on stdout.
Only the calling controller can capture the desktop or execute proposals.
The worker has no built-in sandbox. Give it only images and history you intend
to share with the selected model provider.

## Build and test

Run in this directory with Go 1.22 or newer.

```sh
CGO_ENABLED=0 go build -o ../target/release/cua-planner .
CGO_ENABLED=0 go test ./...
```

For system installs, `KMSCUA_LIVE=1 packaging/install.sh` installs
`cua-planner` to `/usr/local/libexec/kmscua/cua-planner`. `cua live` and
`cua decide` resolve it automatically via `KMSCUA_LIBEXEC_DIR` → sibling of
`cua` → `/usr/local/libexec/kmscua/cua-planner` →
`/usr/libexec/kmscua/cua-planner` (or an explicit `--worker PATH`).

The tests use synthetic images and local HTTP servers. No API key is needed.

## Run

Planner protocols are `openai-compat` (default), `responses` (OpenAI Responses),
`anthropic` (Anthropic Messages) and `gemini` (Google Gemini `generateContent`).
When `--endpoint` is omitted, each planner uses its official HTTPS default:

* `openai-compat`: `https://api.openai.com/v1/chat/completions`
* `responses`: `https://api.openai.com/v1/responses`
* `anthropic`: `https://api.anthropic.com/v1/messages`
* `gemini`: `https://generativelanguage.googleapis.com/v1beta` (resolved to `<base>/models/<model>:generateContent` unless the endpoint already ends in `:generateContent`)

For a local vision model with the OpenAI Chat Completions interface:

```sh
../target/release/cua-planner --provider openai-compat \
  --endpoint http://127.0.0.1:8000/v1/chat/completions --model my-vision-model
```

To enable structured decisions alongside planning, add `--decider-provider`
(`openai` or `gemini`), with optional `--decider-model` and `--decider-endpoint`:

* `openai`: `https://api.openai.com/v1/decisions`, default model `gpt-6-luna`
* `gemini`: `https://generativelanguage.googleapis.com/v1beta/decisions`, default model `gemini-decision-2`

`--model` may be omitted only when `--decider-provider` is set (decide-only mode).

Set `KMSCUA_API_KEY` for planner authentication and optionally
`KMSCUA_DECISION_API_KEY` for the decider (falls back to `KMSCUA_API_KEY` when
unset or empty). When invoked through `cua live` or `cua decide`, the Rust
controller resolves providers and keys from `~/.config/kmscua/providers.toml`
(see [`docs/providers.example.toml`](../docs/providers.example.toml) and
`cua providers`) or standard env vars (`GEMINI_API_KEY` / `GOOGLE_AI_API_KEY`,
`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`), clears the child environment, and
passes only the single resolved key via `KMSCUA_API_KEY` /
`KMSCUA_DECISION_API_KEY` plus proxy vars. The worker reads both variables at
startup, immediately unsets them from the environment, and zeroes the key
buffers after initializing the engines (and on shutdown). Keys are sent to your
chosen endpoint, including loopback when set. Remote endpoints require HTTPS;
plain HTTP is allowed only on loopback (`127.0.0.1`, `::1`, `localhost`). The
worker rejects redirects, URL credentials, queries and fragments. Standard Go
HTTP proxy settings apply, including `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`
and their lowercase forms.

## Protocol

Use one JSON object per line (64 MiB line limit). Requests are dispatched by
`"kind"`:

### Plan requests (`"kind": "plan"` or omitted)

An observation has a unique string `id`, a string `task_id`, the user's
`prompt`, a positive integer `step`, optional `focus` (focused window/surface
label), optional `history` and a base64-encoded `jpeg`. Pass the raw base64
text without a data URI prefix. History entries use `seq`, `action_id`,
`action_kind`, `summary`, `outcome` and `verified`. Only the last eight entries
go into the model prompt.

A response echoes `id` with a `decision` or an `error`. Errors contain no
provider response body. One possible response follows.

```json
{"id":"frame-7","decision":{"done":false,"summary":"Select the field","clarify_question":"","refused":false,"action":{"kind":"click","x":0,"y":235}}}
```

A decision contains one action, an `inspect_roi` rectangle, a clarification
question, a refusal, an observation request or a completion claim. Coordinates
use the original JPEG pixel space. The controller must validate each proposal
against that exact observation and handle permission, geometry, cancellation
and verification. Discard late replies after any change of session or target.
Interrupt an in-flight request by stopping the worker. HTTP requests time out
after 20 s.

### Decide requests (`"kind": "decide"`)

A decide request evaluates 1–16 structured `predicate` or `choice` questions
against a text `context` and optional raw base64 `jpeg`:

```json
{"kind":"decide","id":"dec-1","context":"Did the save dialog close?","jpeg":"...","questions":[{"name":"closed","type":"predicate","instructions":"Is the save dialog closed?"},{"name":"state","type":"choice","instructions":"Current UI state","choices":[{"value":"ready","description":"Editor ready"},{"value":"busy","description":"Spinner visible"}]}]}
```

Each question requires a unique non-empty `name` and non-empty `instructions`.
Choice questions require 2–32 unique non-empty choice `value` entries. Responses
echo `id`, `latency_ms` and validated `answers` (or `error`), failing closed on
missing, unknown or out-of-range `[0, 1]` probabilities:

```json
{"id":"dec-1","latency_ms":123.4,"answers":{"closed":{"type":"predicate","probability":0.97,"confidence":0.97},"state":{"type":"choice","choice":"ready","probabilities":{"ready":0.95,"busy":0.05},"confidence":0.95}}}
```

### Local video reads

For GPT-6.3 Astra on Responses, the controller can add a `clip` object
with integer `fps` (1–4) and `frames` (chronological base64 JPEGs sampled
at that rate, up to six seconds). The worker offers the immutable clip
as `recent` with [client video reads](https://developers.openai.com/api/docs/guides/tools-video-understanding).
It sends the current JPEG and clip reference first. The model can request
metadata or original-size frames. Requests for audio, cropping, resizing or
higher rates get an unavailable-media result. Reads never open a path or URL.

Stateless replay includes earlier results and encrypted reasoning for this
turn. A turn allows four HTTP requests, eight tool calls and 24 sampled
frames across reads. The 20-second timeout applies per HTTP request.
An `observe: true` decision asks the controller for another turn and
is exclusive with all other decisions.
