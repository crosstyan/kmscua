// Google Gemini GA /v1beta/decisions multimodal decision engine. kmscua code, MIT licensed.
package decision

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/crosstyan/kmscua/worker/internal/classic"
)

// GeminiConfig configures the Google Gemini /v1beta/decisions engine.
type GeminiConfig struct {
	Endpoint    string
	Model       string
	APIKeyBytes []byte
	Timeout     time.Duration
	HTTPClient  *http.Client
}

// GeminiEngine implements Engine over Google Gemini's /v1beta/decisions API.
type GeminiEngine struct {
	mu       sync.Mutex
	closed   bool
	endpoint string
	model    string
	apiKey   []byte
	client   *http.Client
}

// NewGeminiEngine validates endpoint and model settings and returns a hardened Gemini decision engine.
func NewGeminiEngine(cfg GeminiConfig) (*GeminiEngine, error) {
	ep := strings.TrimSpace(cfg.Endpoint)
	if ep == "" {
		ep = DefaultGeminiEndpoint
	}
	if err := classic.ValidateDecisionEndpoint(ep); err != nil {
		return nil, fmt.Errorf("decision gemini: %w", err)
	}
	model := strings.TrimSpace(cfg.Model)
	if model == "" {
		model = DefaultGeminiModel
	}
	cli := cfg.HTTPClient
	if cli == nil {
		timeout := cfg.Timeout
		if timeout <= 0 {
			timeout = defaultDecisionHTTPTimeout
		}
		cli = classic.NewHardenedHTTPClient(timeout)
	}
	return &GeminiEngine{
		endpoint: ep,
		model:    model,
		apiKey:   bytes.Clone(bytes.TrimSpace(cfg.APIKeyBytes)),
		client:   cli,
	}, nil
}

// Close zeroes in-memory API key bytes and marks the engine closed.
func (e *GeminiEngine) Close() {
	e.mu.Lock()
	clear(e.apiKey)
	e.apiKey = nil
	e.closed = true
	e.mu.Unlock()
}

func (e *GeminiEngine) Name() string { return "gemini:" + e.model }

func (e *GeminiEngine) Decide(ctx context.Context, req Request) (Response, error) {
	if err := req.Validate(); err != nil {
		return Response{}, err
	}
	e.mu.Lock()
	if e.closed {
		e.mu.Unlock()
		return Response{}, errors.New("decision gemini: engine closed")
	}
	keyCopy := bytes.Clone(e.apiKey)
	e.mu.Unlock()
	defer clear(keyCopy)

	var input any = req.Context
	if len(req.JPEG) > 0 {
		parts := make([]map[string]any, 0, 2)
		if strings.TrimSpace(req.Context) != "" {
			parts = append(parts, map[string]any{
				"type": "text",
				"text": req.Context,
			})
		}
		parts = append(parts, map[string]any{
			"type":      "image",
			"mime_type": "image/jpeg",
			"data":      base64.StdEncoding.EncodeToString(req.JPEG),
		})
		input = parts
	}

	type wireQuestion struct {
		Type         string            `json:"type"`
		Instructions string            `json:"instructions"`
		Criteria     map[string]string `json:"criteria,omitempty"`
	}
	questions := make(map[string]wireQuestion, len(req.Questions))
	for _, q := range req.Questions {
		switch q.Type {
		case QuestionPredicate:
			questions[q.Name] = wireQuestion{
				Type:         "noul",
				Instructions: q.Instructions,
			}
		case QuestionChoice:
			criteria := make(map[string]string, len(q.Choices))
			for _, c := range q.Choices {
				criteria[c.Value] = c.Description
			}
			questions[q.Name] = wireQuestion{
				Type:         "choice",
				Instructions: q.Instructions,
				Criteria:     criteria,
			}
		}
	}

	rawReq, err := json.Marshal(map[string]any{
		"model":     e.model,
		"input":     input,
		"questions": questions,
	})
	if err != nil {
		return Response{}, err
	}

	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, e.endpoint, bytes.NewReader(rawReq))
	if err != nil {
		return Response{}, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	if len(keyCopy) > 0 {
		httpReq.Header.Set("x-goog-api-key", string(keyCopy))
	}

	start := time.Now()
	resp, err := e.client.Do(httpReq)
	if err != nil {
		return Response{}, errors.New("decision gemini: request failed")
	}
	defer func() { _ = resp.Body.Close() }()

	rawResp, err := io.ReadAll(io.LimitReader(resp.Body, maxDecisionResponseBytes+1))
	if err != nil {
		return Response{}, errors.New("decision gemini: read body failed")
	}
	if len(rawResp) > maxDecisionResponseBytes {
		return Response{}, errors.New("decision gemini: response exceeds 256 KiB cap")
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return Response{}, HTTPStatus(resp.StatusCode)
	}

	out, err := decodeGeminiResponse(req, e.model, rawResp)
	if err != nil {
		return Response{}, err
	}
	out.LatencyMS = float64(time.Since(start).Microseconds()) / 1000.0
	return out, nil
}

func decodeGeminiResponse(req Request, defaultModel string, rawResp []byte) (Response, error) {
	var parsed struct {
		Model   string `json:"model"`
		Answers map[string]struct {
			Type          string              `json:"type"`
			Noul          *float64            `json:"noul"`
			Choice        string              `json:"choice"`
			Probabilities map[string]*float64 `json:"probabilities"`
			Confidence    *float64            `json:"confidence"`
		} `json:"answers"`
	}
	if err := json.Unmarshal(rawResp, &parsed); err != nil {
		return Response{}, errors.New("decision gemini: decode response failed")
	}
	specs := indexQuestions(req.Questions)
	answers := make(map[string]Answer, len(req.Questions))
	for name, item := range parsed.Answers {
		spec, ok := specs[name]
		if !ok {
			return Response{}, errors.New("decision gemini: unexpected question name in response")
		}
		switch item.Type {
		case "noul":
			if spec.question.Type != QuestionPredicate {
				return Response{}, errors.New("decision gemini: mismatched answer type")
			}
			if item.Noul == nil || !validUnitFloat(*item.Noul) {
				return Response{}, errors.New("decision gemini: invalid noul probability")
			}
			if item.Confidence == nil || !validUnitFloat(*item.Confidence) {
				return Response{}, errors.New("decision gemini: invalid noul confidence")
			}
			if item.Choice != "" || len(item.Probabilities) > 0 {
				return Response{}, errors.New("decision gemini: unexpected choice fields on noul answer")
			}
			p := *item.Noul
			answers[name] = Answer{
				Type:        QuestionPredicate,
				Probability: &p,
				Confidence:  *item.Confidence,
			}
		case "choice":
			if spec.question.Type != QuestionChoice {
				return Response{}, errors.New("decision gemini: mismatched answer type")
			}
			if item.Noul != nil {
				return Response{}, errors.New("decision gemini: unexpected noul field on choice answer")
			}
			if item.Confidence == nil || !validUnitFloat(*item.Confidence) {
				return Response{}, errors.New("decision gemini: invalid choice confidence")
			}
			if len(item.Probabilities) == 0 {
				return Response{}, errors.New("decision gemini: missing choice probabilities")
			}
			probs := make(map[string]float64, len(item.Probabilities))
			for val, prob := range item.Probabilities {
				if prob == nil || !validUnitFloat(*prob) {
					return Response{}, errors.New("decision gemini: invalid choice probability value")
				}
				probs[val] = *prob
			}
			answers[name] = Answer{
				Type:          QuestionChoice,
				Choice:        item.Choice,
				Probabilities: probs,
				Confidence:    *item.Confidence,
			}
		default:
			return Response{}, errors.New("decision gemini: unsupported answer type")
		}
	}
	if err := validateAnswers(req, answers); err != nil {
		return Response{}, err
	}
	model := strings.TrimSpace(parsed.Model)
	if model == "" {
		model = defaultModel
	}
	return Response{
		Model:   model,
		Answers: answers,
	}, nil
}
