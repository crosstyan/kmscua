# Dive Makeup attribution

Copyright 2026 web-casa / divemakeup contributors.

The files [providers.go](internal/classic/providers.go) and
[endpoint.go](internal/classic/endpoint.go) in [internal/classic](internal/classic)
derive from
[Dive Makeup at commit 4d127d3](https://github.com/web-casa/divemakeup/tree/4d127d3192392be14981fbaf9b3e759061f083c7).
They retain the [Apache License, Version 2.0](LICENSE.divemakeup).
Include this notice and the license with redistributed worker builds.

* [providers.go](internal/classic/providers.go) adapts
  [the Classic planners](https://github.com/web-casa/divemakeup/blob/4d127d3192392be14981fbaf9b3e759061f083c7/internal/engine/classic/providers.go).
  The adaptation replaces the desktop-specific types with the kmscua
  request and proposal format (including optional focused-surface context),
  uses JPEG coordinates, omits internal model reasoning, validates a single
  decision, honors environment proxy settings, requests JSON in the Responses
  input, supports Astra client-side video reads and reports HTTP status
  separately.
* [endpoint.go](internal/classic/endpoint.go) extracts the endpoint and
  prompt-cache helpers from upstream `internal/decision/http_helpers.go`,
  `internal/config/config.go` and `internal/config/secrets.go`. The worker also
  rejects query parameters and fragments in endpoint URLs while allowing
  Gemini `:generateContent` paths.

The command, `internal/classic/clip.go`, `internal/classic/gemini.go`,
`internal/decision/*` and tests are kmscua code under the
[project MIT license](../LICENSE).
The worker builds with the Go standard library alone. It uses none of the
third-party Go modules listed in Dive Makeup's application notices.
