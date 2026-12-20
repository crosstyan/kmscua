// Native Google Gemini generateContent planner. kmscua code, MIT licensed.
package classic

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"
)

const geminiGenerateSuffix = ":generateContent"

// NewHardenedHTTPClient returns the client used by every worker provider: bounded timeout,
// no redirects, TLS 1.2 or newer and environment proxy settings.
func NewHardenedHTTPClient(timeout time.Duration) *http.Client { return newHardenedHTTPClient(timeout) }

// ResolveGeminiEndpoint returns the full generateContent URL. A base such as
// https://generativelanguage.googleapis.com/v1beta resolves to <base>/models/<model>:generateContent;
// a URL already ending in :generateContent is used unchanged.
func ResolveGeminiEndpoint(endpoint, model string) (string, error) {
	ep := strings.TrimSpace(endpoint)
	if err := ValidateDecisionEndpoint(ep); err != nil {
		return "", err
	}
	if strings.HasSuffix(ep, geminiGenerateSuffix) {
		return ep, nil
	}
	model = strings.TrimPrefix(strings.TrimSpace(model), "models/")
	if model == "" || strings.ContainsAny(model, "/?#:\\ \t\r\n") {
		return "", errors.New("gemini: invalid model name")
	}
	return strings.TrimRight(ep, "/") + "/models/" + url.PathEscape(model) + geminiGenerateSuffix, nil
}

// GeminiConfig configures the native Gemini planner.
type GeminiConfig struct {
	Endpoint    string
	Model       string
	APIKeyBytes []byte
	SendImage   bool
	Timeout     time.Duration
	HTTPClient  *http.Client
}

// GeminiPlanner implements Planner over the Gemini generateContent API.
type GeminiPlanner struct {
	mu        sync.Mutex
	closed    bool
	endpoint  string
	model     string
	apiKey    []byte
	sendImage bool
	client    *http.Client
}

func NewGeminiPlanner(cfg GeminiConfig) (*GeminiPlanner, error) {
	model := strings.TrimSpace(cfg.Model)
	if model == "" {
		return nil, errors.New("classic gemini: model is required")
	}
	ep, err := ResolveGeminiEndpoint(cfg.Endpoint, model)
	if err != nil {
		return nil, fmt.Errorf("classic gemini: %w", err)
	}
	cli := cfg.HTTPClient
	if cli == nil {
		cli = newHardenedHTTPClient(cfg.Timeout)
	}
	return &GeminiPlanner{
		endpoint:  ep,
		model:     model,
		apiKey:    bytes.Clone(bytes.TrimSpace(cfg.APIKeyBytes)),
		sendImage: cfg.SendImage,
		client:    cli,
	}, nil
}

// Close zeroes in-memory API key bytes and marks the planner closed.
func (p *GeminiPlanner) Close() {
	p.mu.Lock()
	clear(p.apiKey)
	p.apiKey = nil
	p.closed = true
	p.mu.Unlock()
}

func (p *GeminiPlanner) Name() string { return "gemini:" + p.model }

func (p *GeminiPlanner) Plan(ctx context.Context, req PlanRequest) (PlanDecision, error) {
	p.mu.Lock()
	if p.closed {
		p.mu.Unlock()
		return PlanDecision{}, errors.New("classic gemini: planner closed")
	}
	keyCopy := bytes.Clone(p.apiKey)
	p.mu.Unlock()
	defer clear(keyCopy)

	parts := []map[string]any{{"text": buildUserPromptText(req)}}
	if p.sendImage && len(req.JPEG) > 0 {
		parts = append(parts, map[string]any{"inline_data": map[string]string{
			"mime_type": "image/jpeg",
			"data":      base64.StdEncoding.EncodeToString(req.JPEG),
		}})
	}
	rawReq, err := json.Marshal(map[string]any{
		"systemInstruction": map[string]any{"parts": []map[string]any{{"text": classicSystemPrompt}}},
		"contents":          []map[string]any{{"role": "user", "parts": parts}},
		"generationConfig": map[string]any{
			"temperature":      0,
			"maxOutputTokens":  1024,
			"responseMimeType": "application/json",
		},
	})
	if err != nil {
		return PlanDecision{}, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, p.endpoint, bytes.NewReader(rawReq))
	if err != nil {
		return PlanDecision{}, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	if len(keyCopy) > 0 {
		httpReq.Header.Set("x-goog-api-key", string(keyCopy))
	}
	resp, err := p.client.Do(httpReq)
	if err != nil {
		return PlanDecision{}, errors.New("classic gemini: request failed")
	}
	defer func() { _ = resp.Body.Close() }()
	rawResp, err := io.ReadAll(io.LimitReader(resp.Body, maxClassicResponseBytes+1))
	if err != nil {
		return PlanDecision{}, errors.New("classic gemini: read body failed")
	}
	if len(rawResp) > maxClassicResponseBytes {
		return PlanDecision{}, errors.New("classic gemini: response exceeds 256 KiB cap")
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return PlanDecision{}, HTTPStatus(resp.StatusCode)
	}
	return decodeGeminiDecision(rawResp)
}

func decodeGeminiDecision(rawResp []byte) (PlanDecision, error) {
	var parsed struct {
		PromptFeedback *struct {
			BlockReason string `json:"blockReason"`
		} `json:"promptFeedback"`
		Candidates []struct {
			FinishReason string `json:"finishReason"`
			Content      struct {
				Parts []struct {
					Text    string `json:"text"`
					Thought bool   `json:"thought"`
				} `json:"parts"`
			} `json:"content"`
		} `json:"candidates"`
	}
	if err := json.Unmarshal(rawResp, &parsed); err != nil {
		return PlanDecision{}, errors.New("classic gemini: decode envelope failed")
	}
	refused := PlanDecision{Refused: true, Summary: "planner refused request"}
	if parsed.PromptFeedback != nil && strings.TrimSpace(parsed.PromptFeedback.BlockReason) != "" {
		return refused, nil
	}
	if len(parsed.Candidates) == 0 {
		return PlanDecision{}, errors.New("classic gemini: no candidates")
	}
	cand := parsed.Candidates[0]
	switch strings.ToUpper(strings.TrimSpace(cand.FinishReason)) {
	case "", "STOP":
	case "SAFETY", "PROHIBITED_CONTENT", "BLOCKLIST", "SPII", "IMAGE_SAFETY":
		return refused, nil
	default:
		return PlanDecision{}, fmt.Errorf("classic gemini: finish reason %s", sanitizePlannerText(cand.FinishReason))
	}
	var content strings.Builder
	for _, part := range cand.Content.Parts {
		if !part.Thought {
			content.WriteString(part.Text)
		}
	}
	txt := strings.TrimSpace(content.String())
	if txt == "" {
		return PlanDecision{}, errors.New("classic gemini: empty text")
	}
	var wire PlanDecision
	if err := json.Unmarshal([]byte(stripMarkdownFence(txt)), &wire); err != nil {
		return PlanDecision{}, errors.New("classic gemini: decode plan JSON failed")
	}
	return wire.checked()
}
