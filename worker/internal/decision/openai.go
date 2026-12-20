// OpenAI GA /v1/decisions multimodal decision engine. kmscua code, MIT licensed.
package decision

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/crosstyan/kmscua/worker/internal/classic"
)

// OpenAIConfig configures the OpenAI /v1/decisions engine.
type OpenAIConfig struct {
	Endpoint    string
	Model       string
	APIKeyBytes []byte
	Timeout     time.Duration
	HTTPClient  *http.Client
}

// OpenAIEngine implements Engine over OpenAI's /v1/decisions API.
type OpenAIEngine struct {
	mu       sync.Mutex
	closed   bool
	endpoint string
	model    string
	apiKey   []byte
	client   *http.Client
}

// NewOpenAIEngine validates endpoint and model settings and returns a hardened OpenAI decision engine.
func NewOpenAIEngine(cfg OpenAIConfig) (*OpenAIEngine, error) {
	ep := strings.TrimSpace(cfg.Endpoint)
	if ep == "" {
		ep = DefaultOpenAIEndpoint
	}
	if err := classic.ValidateDecisionEndpoint(ep); err != nil {
		return nil, fmt.Errorf("decision openai: %w", err)
	}
	model := strings.TrimSpace(cfg.Model)
	if model == "" {
		model = DefaultOpenAIModel
	}
	cli := cfg.HTTPClient
	if cli == nil {
		timeout := cfg.Timeout
		if timeout <= 0 {
			timeout = defaultDecisionHTTPTimeout
		}
		cli = classic.NewHardenedHTTPClient(timeout)
	}
	return &OpenAIEngine{
		endpoint: ep,
		model:    model,
		apiKey:   bytes.Clone(bytes.TrimSpace(cfg.APIKeyBytes)),
		client:   cli,
	}, nil
}

// Close zeroes in-memory API key bytes and marks the engine closed.
func (e *OpenAIEngine) Close() {
	e.mu.Lock()
	clear(e.apiKey)
	e.apiKey = nil
	e.closed = true
	e.mu.Unlock()
}

func (e *OpenAIEngine) Name() string { return "openai:" + e.model }

func (e *OpenAIEngine) Decide(ctx context.Context, req Request) (Response, error) {
	if err := req.Validate(); err != nil {
		return Response{}, err
	}
	e.mu.Lock()
	if e.closed {
		e.mu.Unlock()
		return Response{}, errors.New("decision openai: engine closed")
	}
	keyCopy := bytes.Clone(e.apiKey)
	e.mu.Unlock()
	defer clear(keyCopy)

	var input any = req.Context
	if len(req.JPEG) > 0 {
		parts := make([]map[string]any, 0, 2)
		if strings.TrimSpace(req.Context) != "" {
			parts = append(parts, map[string]any{
				"type": "input_text",
				"text": req.Context,
			})
		}
		parts = append(parts, map[string]any{
			"type":      "input_image",
			"image_url": "data:image/jpeg;base64," + base64.StdEncoding.EncodeToString(req.JPEG),
		})
		input = []map[string]any{
			{
				"type":    "message",
				"role":    "user",
				"content": parts,
			},
		}
	}

	type wireQuestion struct {
		Name         string         `json:"name"`
		Type         QuestionType   `json:"type"`
		Instructions string         `json:"instructions"`
		Choices      []ChoiceOption `json:"choices,omitempty"`
	}
	questions := make([]wireQuestion, 0, len(req.Questions))
	for _, q := range req.Questions {
		wq := wireQuestion{
			Name:         q.Name,
			Type:         q.Type,
			Instructions: q.Instructions,
		}
		if q.Type == QuestionChoice {
			wq.Choices = q.Choices
		}
		questions = append(questions, wq)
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
		httpReq.Header.Set("Authorization", "Bearer "+string(keyCopy))
	}

	start := time.Now()
	resp, err := e.client.Do(httpReq)
	if err != nil {
		return Response{}, errors.New("decision openai: request failed")
	}
	defer func() { _ = resp.Body.Close() }()

	rawResp, err := io.ReadAll(io.LimitReader(resp.Body, maxDecisionResponseBytes+1))
	if err != nil {
		return Response{}, errors.New("decision openai: read body failed")
	}
	if len(rawResp) > maxDecisionResponseBytes {
		return Response{}, errors.New("decision openai: response exceeds 256 KiB cap")
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return Response{}, HTTPStatus(resp.StatusCode)
	}

	out, err := decodeOpenAIResponse(req, e.model, rawResp)
	if err != nil {
		return Response{}, err
	}
	out.LatencyMS = float64(time.Since(start).Microseconds()) / 1000.0
	return out, nil
}

func decodeOpenAIResponse(req Request, defaultModel string, rawResp []byte) (Response, error) {
	var parsed struct {
		Model   string `json:"model"`
		Answers []struct {
			Type          string   `json:"type"`
			Name          string   `json:"name"`
			Probability   *float64 `json:"probability"`
			Choice        string   `json:"choice"`
			Probabilities []struct {
				Value       string   `json:"value"`
				Probability *float64 `json:"probability"`
			} `json:"probabilities"`
			Confidence *float64 `json:"confidence"`
		} `json:"answers"`
	}
	if err := json.Unmarshal(rawResp, &parsed); err != nil {
		return Response{}, errors.New("decision openai: decode response failed")
	}
	specs := indexQuestions(req.Questions)
	answers := make(map[string]Answer, len(req.Questions))
	for _, item := range parsed.Answers {
		spec, ok := specs[item.Name]
		if !ok {
			return Response{}, errors.New("decision openai: unexpected question name in response")
		}
		if _, dup := answers[item.Name]; dup {
			return Response{}, errors.New("decision openai: duplicate answer in response")
		}
		switch QuestionType(item.Type) {
		case QuestionPredicate:
			if spec.question.Type != QuestionPredicate {
				return Response{}, errors.New("decision openai: mismatched answer type")
			}
			if item.Probability == nil || !validUnitFloat(*item.Probability) {
				return Response{}, errors.New("decision openai: invalid predicate probability")
			}
			if item.Choice != "" || len(item.Probabilities) > 0 {
				return Response{}, errors.New("decision openai: unexpected choice fields on predicate")
			}
			p := *item.Probability
			conf := math.Max(p, 1.0-p)
			if item.Confidence != nil {
				if !validUnitFloat(*item.Confidence) {
					return Response{}, errors.New("decision openai: invalid predicate confidence")
				}
				conf = *item.Confidence
			}
			answers[item.Name] = Answer{
				Type:        QuestionPredicate,
				Probability: &p,
				Confidence:  conf,
			}
		case QuestionChoice:
			if spec.question.Type != QuestionChoice {
				return Response{}, errors.New("decision openai: mismatched answer type")
			}
			if item.Probability != nil {
				return Response{}, errors.New("decision openai: unexpected predicate probability on choice")
			}
			if item.Confidence == nil || !validUnitFloat(*item.Confidence) {
				return Response{}, errors.New("decision openai: invalid choice confidence")
			}
			if len(item.Probabilities) == 0 {
				return Response{}, errors.New("decision openai: missing choice probabilities")
			}
			probs := make(map[string]float64, len(item.Probabilities))
			for _, pe := range item.Probabilities {
				if pe.Probability == nil || !validUnitFloat(*pe.Probability) {
					return Response{}, errors.New("decision openai: invalid choice probability value")
				}
				if _, dup := probs[pe.Value]; dup {
					return Response{}, errors.New("decision openai: duplicate choice probability entry")
				}
				probs[pe.Value] = *pe.Probability
			}
			answers[item.Name] = Answer{
				Type:          QuestionChoice,
				Choice:        item.Choice,
				Probabilities: probs,
				Confidence:    *item.Confidence,
			}
		default:
			return Response{}, errors.New("decision openai: unsupported answer type")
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
