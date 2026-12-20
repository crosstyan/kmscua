// Copyright 2026 web-casa / divemakeup contributors
// SPDX-License-Identifier: Apache-2.0
// Adapted for kmscua from Dive Makeup at 4d127d3. See ../../NOTICE.md.
// Extracted only the endpoint and prompt-cache helpers used by the planners.
package classic

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"net/netip"
	"net/url"
	"strings"
)

// ValidateDecisionEndpoint enforces HTTPS on all remote decision endpoints, permitting plain HTTP
// ONLY for explicit loopback addresses (127.0.0.1 / ::1 / localhost) in local tests (Pi P2-3).
func ValidateDecisionEndpoint(raw string) error {
	s := strings.TrimSpace(raw)
	u, err := url.Parse(s)
	if err != nil || u.Hostname() == "" {
		return errors.New("decision: invalid endpoint URL")
	}
	if u.User != nil || u.RawQuery != "" || u.ForceQuery || u.Fragment != "" || strings.Contains(s, "#") {
		return errors.New("decision: endpoint URL must not embed credentials, queries or fragments")
	}
	switch strings.ToLower(u.Scheme) {
	case "https":
		return nil
	case "http":
		host := strings.ToLower(u.Hostname())
		if host == "127.0.0.1" || host == "::1" || host == "localhost" {
			return nil
		}
		return errors.New("decision: plain HTTP endpoint disallowed outside loopback (HTTPS required)")
	default:
		return fmt.Errorf("decision: unsupported endpoint scheme %q", u.Scheme)
	}
}

// IsLoopbackHost reports whether host refers exclusively to the local loopback interface
// (localhost, 127.0.0.0/8, ::1) where plain http:// (e.g. Ollama / LM Studio) is safe.
func IsLoopbackHost(host string) bool {
	h := strings.ToLower(strings.TrimSpace(host))
	if h == "localhost" {
		return true
	}
	if addr, err := netip.ParseAddr(h); err == nil {
		return addr.IsLoopback()
	}
	return false
}

// IsLoopbackEndpoint reports whether raw parses as an HTTP/HTTPS URL targeting a loopback host.
func IsLoopbackEndpoint(raw string) bool {
	u, err := url.Parse(strings.TrimSpace(raw))
	if err != nil {
		return false
	}
	return (u.Scheme == "http" || u.Scheme == "https") && IsLoopbackHost(u.Hostname())
}

// IsOfficialOpenAIEndpoint reports whether rawURL targets OpenAI's official HTTPS API host.
// Shared single-source allowlist for vendor-specific prompt-cache extensions (ZCode B P2-3).
func IsOfficialOpenAIEndpoint(rawURL string) bool {
	u, err := url.Parse(strings.TrimSpace(rawURL))
	if err != nil {
		return false
	}
	return strings.EqualFold(u.Scheme, "https") && strings.EqualFold(u.Hostname(), "api.openai.com")
}

// IsOfficialAnthropicEndpoint reports whether rawURL targets Anthropic's official HTTPS API host.
// Shared single-source allowlist for vendor-specific prompt-cache extensions (ZCode B P2-3).
func IsOfficialAnthropicEndpoint(rawURL string) bool {
	u, err := url.Parse(strings.TrimSpace(rawURL))
	if err != nil {
		return false
	}
	return strings.EqualFold(u.Scheme, "https") && strings.EqualFold(u.Hostname(), "api.anthropic.com")
}

// StableAnonymousCacheKey computes a non-reversible anonymous prompt-cache routing key derived
// from prefix and scope (e.g. sessionID or taskID) without disclosing raw identifiers or prompts.
func StableAnonymousCacheKey(prefix, scope string) string {
	scope = strings.TrimSpace(scope)
	if scope == "" {
		return ""
	}
	sum := sha256.Sum256([]byte(prefix + ":" + scope))
	return "dive-" + prefix + "-" + hex.EncodeToString(sum[:8])
}
