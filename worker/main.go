// cua-planner is the unprivileged model side of a kmscua live session.
// It accepts one line of JSON and returns one proposal or decision per request.
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"image/jpeg"
	"io"
	"os"
	"strings"

	"github.com/crosstyan/kmscua/worker/internal/classic"
	"github.com/crosstyan/kmscua/worker/internal/decision"
)

type request struct {
	Kind string `json:"kind,omitempty"`
	ID   string `json:"id"`
	classic.PlanRequest
}

type reply struct {
	ID       string                `json:"id"`
	Decision *classic.PlanDecision `json:"decision,omitempty"`
	Error    string                `json:"error,omitempty"`
}

type decideRequest struct {
	Kind string `json:"kind"`
	ID   string `json:"id"`
	decision.Request
}

type decideReply struct {
	ID        string                     `json:"id"`
	LatencyMS *float64                   `json:"latency_ms,omitempty"`
	Answers   map[string]decision.Answer `json:"answers,omitempty"`
	Error     string                     `json:"error,omitempty"`
}

type planner interface {
	classic.Planner
	Close()
}

func defaultPlannerEndpoint(provider string) (string, error) {
	switch strings.TrimSpace(provider) {
	case "responses":
		return "https://api.openai.com/v1/responses", nil
	case "openai-compat":
		return "https://api.openai.com/v1/chat/completions", nil
	case "anthropic":
		return "https://api.anthropic.com/v1/messages", nil
	case "gemini":
		return "https://generativelanguage.googleapis.com/v1beta", nil
	default:
		return "", errors.New("unknown provider")
	}
}

func newPlanner(provider, endpoint, model string, key []byte) (planner, error) {
	provider = strings.TrimSpace(provider)
	endpoint = strings.TrimSpace(endpoint)
	model = strings.TrimSpace(model)
	if endpoint == "" {
		var err error
		endpoint, err = defaultPlannerEndpoint(provider)
		if err != nil {
			return nil, err
		}
	}
	if model == "" {
		return nil, errors.New("specify --model")
	}
	cfg := classic.OpenAICompatConfig{
		Endpoint: endpoint, Model: model, APIKeyBytes: key, SendImage: true,
	}
	switch provider {
	case "openai-compat":
		return classic.NewOpenAICompatPlanner(cfg)
	case "responses":
		return classic.NewOpenAIResponsesPlanner(cfg)
	case "anthropic":
		return classic.NewAnthropicCompatPlanner(classic.AnthropicCompatConfig{
			Endpoint: endpoint, Model: model, APIKeyBytes: key, SendImage: true,
		})
	case "gemini":
		return classic.NewGeminiPlanner(classic.GeminiConfig{
			Endpoint: endpoint, Model: model, APIKeyBytes: key, SendImage: true,
		})
	default:
		return nil, errors.New("unknown provider")
	}
}

func newDecider(provider, endpoint, model string, key []byte) (decision.Engine, error) {
	switch strings.TrimSpace(provider) {
	case "openai":
		return decision.NewOpenAIEngine(decision.OpenAIConfig{
			Endpoint: endpoint, Model: model, APIKeyBytes: key,
		})
	case "gemini":
		return decision.NewGeminiEngine(decision.GeminiConfig{
			Endpoint: endpoint, Model: model, APIKeyBytes: key,
		})
	default:
		return nil, errors.New("unknown decider provider")
	}
}

func plan(ctx context.Context, model classic.Planner, line []byte) reply {
	var req request
	if json.Unmarshal(line, &req) != nil || req.ID == "" || req.TaskID == "" ||
		strings.TrimSpace(req.Prompt) == "" || req.StepSeq < 1 {
		return reply{ID: req.ID, Error: "invalid planner request"}
	}
	image, err := jpeg.DecodeConfig(bytes.NewReader(req.JPEG))
	if err != nil || image.Width <= 0 || image.Height <= 0 {
		return reply{ID: req.ID, Error: "invalid JPEG header"}
	}
	req.Width, req.Height = image.Width, image.Height
	decision, err := model.Plan(ctx, req.PlanRequest)
	if err != nil {
		// Raw provider errors may include URLs, response text or echoed credentials.
		message := "planner request failed or model returned an invalid decision"
		var status classic.HTTPStatus
		if errors.As(err, &status) {
			message = status.Error()
		}
		return reply{ID: req.ID, Error: message}
	}
	return reply{ID: req.ID, Decision: &decision}
}

func decide(ctx context.Context, decider decision.Engine, fallbackID string, line []byte) decideReply {
	var req decideRequest
	if json.Unmarshal(line, &req) != nil || req.ID == "" {
		id := req.ID
		if id == "" {
			id = fallbackID
		}
		return decideReply{ID: id, Error: "invalid decide request"}
	}
	if len(req.JPEG) > 0 {
		image, err := jpeg.DecodeConfig(bytes.NewReader(req.JPEG))
		if err != nil || image.Width <= 0 || image.Height <= 0 {
			return decideReply{ID: req.ID, Error: "invalid JPEG header"}
		}
	}
	if err := req.Request.Validate(); err != nil {
		return decideReply{ID: req.ID, Error: "invalid decide request"}
	}
	resp, err := decider.Decide(ctx, req.Request)
	if err != nil {
		message := "decider request failed or provider returned an invalid answer"
		var status decision.HTTPStatus
		if errors.As(err, &status) {
			message = status.Error()
		}
		return decideReply{ID: req.ID, Error: message}
	}
	lat := resp.LatencyMS
	return decideReply{ID: req.ID, LatencyMS: &lat, Answers: resp.Answers}
}

func dispatch(ctx context.Context, model classic.Planner, decider decision.Engine, line []byte) any {
	var env struct {
		Kind string `json:"kind"`
		ID   string `json:"id"`
	}
	if json.Unmarshal(line, &env) != nil {
		return reply{Error: "invalid planner request"}
	}
	switch strings.TrimSpace(env.Kind) {
	case "", "plan":
		if model == nil {
			return reply{ID: env.ID, Error: "planner is not configured"}
		}
		return plan(ctx, model, line)
	case "decide":
		if decider == nil {
			return decideReply{ID: env.ID, Error: "decider is not configured"}
		}
		return decide(ctx, decider, env.ID, line)
	default:
		return reply{ID: env.ID, Error: "unknown request kind"}
	}
}

func serve(ctx context.Context, model classic.Planner, decider decision.Engine, in io.Reader, out io.Writer) error {
	scanner := bufio.NewScanner(in)
	scanner.Buffer(make([]byte, 64<<10), 64<<20)
	enc := json.NewEncoder(out)
	for scanner.Scan() {
		if err := enc.Encode(dispatch(ctx, model, decider, scanner.Bytes())); err != nil {
			return errors.New("cannot send planner reply")
		}
	}
	if scanner.Err() != nil {
		return errors.New("cannot read planner request (64 MiB line limit)")
	}
	return nil
}

func runArgs(args []string, in io.Reader, out io.Writer) error {
	fs := flag.NewFlagSet("cua-planner", flag.ContinueOnError)
	provider := fs.String("provider", "openai-compat", "openai-compat, responses, anthropic or gemini")
	endpoint := fs.String("endpoint", "", "full HTTPS URL or local loopback HTTP URL (defaults per provider)")
	model := fs.String("model", "", "vision model supporting the selected provider protocol")
	deciderProvider := fs.String("decider-provider", "", "decision engine provider: gemini or openai")
	deciderModel := fs.String("decider-model", "", "decision engine model (defaults per decider provider)")
	deciderEndpoint := fs.String("decider-endpoint", "", "decision engine endpoint URL (defaults per decider provider)")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if fs.NArg() != 0 {
		return errors.New("unexpected positional argument")
	}

	apiKey := []byte(os.Getenv("KMSCUA_API_KEY"))
	os.Unsetenv("KMSCUA_API_KEY")
	decKey := []byte(os.Getenv("KMSCUA_DECISION_API_KEY"))
	os.Unsetenv("KMSCUA_DECISION_API_KEY")
	if len(bytes.TrimSpace(decKey)) == 0 {
		clear(decKey)
		decKey = bytes.Clone(apiKey)
	}

	hasModel := strings.TrimSpace(*model) != ""
	hasDecider := strings.TrimSpace(*deciderProvider) != ""
	if !hasModel && !hasDecider {
		clear(apiKey)
		clear(decKey)
		return errors.New("specify --model or --decider-provider")
	}

	var (
		p   planner
		d   decision.Engine
		err error
	)
	if hasModel {
		p, err = newPlanner(*provider, *endpoint, *model, apiKey)
	}
	if err == nil && hasDecider {
		d, err = newDecider(*deciderProvider, *deciderEndpoint, *deciderModel, decKey)
	}
	clear(apiKey)
	clear(decKey)
	if err != nil {
		if p != nil {
			p.Close()
		}
		if d != nil {
			d.Close()
		}
		return err
	}
	if p != nil {
		defer p.Close()
	}
	if d != nil {
		defer d.Close()
	}
	return serve(context.Background(), p, d, in, out)
}

func run() error {
	return runArgs(os.Args[1:], os.Stdin, os.Stdout)
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "cua-planner:", err)
		os.Exit(1)
	}
}
