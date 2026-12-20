// Structured multimodal decision engines for kmscua. MIT licensed.
package decision

import (
	"context"
	"errors"
	"fmt"
	"math"
	"strings"
	"time"
)

const (
	DefaultOpenAIEndpoint = "https://api.openai.com/v1/decisions"
	DefaultOpenAIModel    = "gpt-6-luna"

	DefaultGeminiEndpoint = "https://generativelanguage.googleapis.com/v1beta/decisions"
	DefaultGeminiModel    = "gemini-decision-2"

	defaultDecisionHTTPTimeout = 20 * time.Second
	maxDecisionResponseBytes   = 256 * 1024

	minQuestions = 1
	maxQuestions = 16
	minChoices   = 2
	maxChoices   = 32
)

// HTTPStatus reports an upstream HTTP error status without disclosing URLs or response bodies.
type HTTPStatus int

func (s HTTPStatus) Error() string {
	return fmt.Sprintf("decider returned HTTP %d", s)
}

// QuestionType distinguishes binary predicate questions from discrete choice questions.
type QuestionType string

const (
	QuestionPredicate QuestionType = "predicate"
	QuestionChoice    QuestionType = "choice"
)

// ChoiceOption describes one allowed outcome for a choice question.
type ChoiceOption struct {
	Value       string `json:"value"`
	Description string `json:"description,omitempty"`
}

// Question defines one structured decision question.
type Question struct {
	Name         string         `json:"name"`
	Type         QuestionType   `json:"type"`
	Instructions string         `json:"instructions"`
	Choices      []ChoiceOption `json:"choices,omitempty"`
}

// Request is a multimodal decision query sent to a decision engine.
type Request struct {
	Context   string     `json:"context"`
	JPEG      []byte     `json:"jpeg,omitempty"`
	Questions []Question `json:"questions"`
}

// Answer is the validated, provider-neutral answer to one Question.
type Answer struct {
	Type          QuestionType       `json:"type"`
	Probability   *float64           `json:"probability,omitempty"`
	Choice        string             `json:"choice,omitempty"`
	Probabilities map[string]float64 `json:"probabilities,omitempty"`
	Confidence    float64            `json:"confidence"`
}

// Response aggregates validated answers and end-to-end provider call latency.
type Response struct {
	Model     string            `json:"model,omitempty"`
	LatencyMS float64           `json:"latency_ms"`
	Answers   map[string]Answer `json:"answers"`
}

// Engine evaluates structured decision requests against an upstream provider.
type Engine interface {
	Name() string
	Decide(ctx context.Context, req Request) (Response, error)
	Close()
}

// Validate checks request bounds and invariants before any upstream request is issued.
func (r Request) Validate() error {
	if strings.TrimSpace(r.Context) == "" && len(r.JPEG) == 0 {
		return errors.New("decision: context or jpeg is required")
	}
	if len(r.Questions) < minQuestions || len(r.Questions) > maxQuestions {
		return fmt.Errorf("decision: expected %d..%d questions", minQuestions, maxQuestions)
	}
	seenNames := make(map[string]struct{}, len(r.Questions))
	for _, q := range r.Questions {
		name := strings.TrimSpace(q.Name)
		if name == "" {
			return errors.New("decision: question name must be non-empty")
		}
		if _, dup := seenNames[name]; dup {
			return errors.New("decision: duplicate question name")
		}
		seenNames[name] = struct{}{}
		if strings.TrimSpace(q.Instructions) == "" {
			return errors.New("decision: question instructions must be non-empty")
		}
		switch q.Type {
		case QuestionPredicate:
			if len(q.Choices) != 0 {
				return errors.New("decision: predicate question must not include choices")
			}
		case QuestionChoice:
			if len(q.Choices) < minChoices || len(q.Choices) > maxChoices {
				return fmt.Errorf("decision: choice question requires %d..%d choices", minChoices, maxChoices)
			}
			seenVals := make(map[string]struct{}, len(q.Choices))
			for _, c := range q.Choices {
				val := strings.TrimSpace(c.Value)
				if val == "" {
					return errors.New("decision: choice value must be non-empty")
				}
				if _, dup := seenVals[val]; dup {
					return errors.New("decision: duplicate choice value")
				}
				seenVals[val] = struct{}{}
			}
		default:
			return errors.New("decision: unsupported question type")
		}
	}
	return nil
}

type questionSpec struct {
	question Question
	choices  map[string]struct{}
}

func indexQuestions(questions []Question) map[string]questionSpec {
	idx := make(map[string]questionSpec, len(questions))
	for _, q := range questions {
		spec := questionSpec{question: q}
		if q.Type == QuestionChoice {
			spec.choices = make(map[string]struct{}, len(q.Choices))
			for _, c := range q.Choices {
				spec.choices[c.Value] = struct{}{}
			}
		}
		idx[q.Name] = spec
	}
	return idx
}

func validUnitFloat(v float64) bool {
	return !math.IsNaN(v) && !math.IsInf(v, 0) && v >= 0 && v <= 1
}

func validateAnswers(req Request, answers map[string]Answer) error {
	if len(answers) != len(req.Questions) {
		return errors.New("decision: answer count mismatch")
	}
	specs := indexQuestions(req.Questions)
	for name, spec := range specs {
		ans, ok := answers[name]
		if !ok {
			return errors.New("decision: missing answer for question")
		}
		if ans.Type != spec.question.Type {
			return errors.New("decision: mismatched answer type")
		}
		if !validUnitFloat(ans.Confidence) {
			return errors.New("decision: confidence out of unit interval")
		}
		switch spec.question.Type {
		case QuestionPredicate:
			if ans.Probability == nil || !validUnitFloat(*ans.Probability) {
				return errors.New("decision: invalid predicate probability")
			}
			if ans.Choice != "" || len(ans.Probabilities) > 0 {
				return errors.New("decision: unexpected choice fields on predicate answer")
			}
		case QuestionChoice:
			if ans.Probability != nil {
				return errors.New("decision: unexpected predicate probability on choice answer")
			}
			if _, ok := spec.choices[ans.Choice]; !ok {
				return errors.New("decision: choice answer not in allowed choices")
			}
			if len(ans.Probabilities) == 0 {
				return errors.New("decision: choice probabilities required")
			}
			for val, prob := range ans.Probabilities {
				if _, ok := spec.choices[val]; !ok {
					return errors.New("decision: probability key not in allowed choices")
				}
				if !validUnitFloat(prob) {
					return errors.New("decision: choice probability out of unit interval")
				}
			}
		default:
			return errors.New("decision: unsupported question type")
		}
	}
	return nil
}
