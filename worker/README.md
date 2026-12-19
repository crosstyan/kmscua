# cua-planner

A small, persistent Go process running the [Dive Makeup Classic planners](NOTICE.md).
It accepts a goal and a JPEG on stdin and proposes one next step on stdout.
Only the calling controller can capture the desktop or execute the proposal.
The worker has no built-in sandbox. Give it only images and history you intend
to share with the selected model provider.

## Build and test

Run in this directory with Go 1.22 or newer.

```sh
CGO_ENABLED=0 go build -o ../target/release/cua-planner .
CGO_ENABLED=0 go test ./...
```

The tests use synthetic images and local HTTP servers. No API key is needed.

## Run

For a local vision model with the OpenAI Chat Completions interface, use a full
endpoint URL and the model name your server exposes.

```sh
../target/release/cua-planner --provider openai-compat \
  --endpoint http://127.0.0.1:8000/v1/chat/completions --model my-vision-model
```

The other protocols are `responses` (OpenAI Responses) and `anthropic`
(Anthropic Messages). Set `KMSCUA_API_KEY` in the worker's environment for
authenticated requests. The key is sent to your chosen endpoint, including
loopback when set. Use HTTPS for remote servers. The worker rejects redirects
and URL credentials. Standard Go HTTP proxy settings apply, including
`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` and their lowercase forms.
It has no default endpoint and sends a request only
after receiving an observation.

## Protocol

Use one JSON object per line. An observation has a unique string `id`,
a string `task_id`, the user's `prompt`, a positive integer `step`,
optional `history` and a base64-encoded `jpeg`. Pass the raw base64 text
without a data URI prefix. The line limit is 64 MiB. History entries use
`seq`, `action_id`, `action_kind`, `summary`, `outcome` and `verified`.
Only the last eight entries go into the model prompt.

A response echoes `id` with a `decision` or an `error`. Errors contain no
provider response body. One possible response follows.

```json
{"id":"frame-7","decision":{"done":false,"summary":"Select the field","clarify_question":"","refused":false,"action":{"kind":"click","x":0,"y":235}}}
```

A decision contains one action, an `inspect_roi` rectangle, a clarification
question, a refusal, an observation request or a completion claim. Coordinates use the original JPEG
pixel space. The controller must validate each proposal against that exact
observation and handle permission, geometry, cancellation and verification.
Discard late replies after any change of session or target. Interrupt an
in-flight request by stopping the worker. HTTP requests time out after 20 s.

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
