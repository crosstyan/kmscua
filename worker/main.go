// cua-planner is the unprivileged model side of a kmscua live session.
// It accepts one line of JSON and returns one proposal per observation.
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
)

type request struct {
	ID string `json:"id"`
	classic.PlanRequest
}

type reply struct {
	ID       string                `json:"id"`
	Decision *classic.PlanDecision `json:"decision,omitempty"`
	Error    string                `json:"error,omitempty"`
}

type planner interface {
	classic.Planner
	Close()
}

func newPlanner(provider, endpoint, model string, key []byte) (planner, error) {
	if strings.TrimSpace(endpoint) == "" || strings.TrimSpace(model) == "" {
		return nil, errors.New("specify a full --endpoint URL and --model")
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
	default:
		return nil, errors.New("unknown provider")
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

func serve(ctx context.Context, model classic.Planner, in io.Reader, out io.Writer) error {
	scanner := bufio.NewScanner(in)
	scanner.Buffer(make([]byte, 64<<10), 64<<20)
	enc := json.NewEncoder(out)
	for scanner.Scan() {
		if err := enc.Encode(plan(ctx, model, scanner.Bytes())); err != nil {
			return errors.New("cannot send planner reply")
		}
	}
	if scanner.Err() != nil {
		return errors.New("cannot read planner request (64 MiB line limit)")
	}
	return nil
}

func run() error {
	provider := flag.String("provider", "openai-compat", "openai-compat, responses or anthropic")
	endpoint := flag.String("endpoint", "", "full HTTPS URL or local loopback HTTP URL")
	model := flag.String("model", "", "vision model supporting the selected provider protocol")
	flag.Parse()
	if flag.NArg() != 0 {
		return errors.New("unexpected positional argument")
	}
	key := []byte(os.Getenv("KMSCUA_API_KEY"))
	os.Unsetenv("KMSCUA_API_KEY")
	p, err := newPlanner(*provider, *endpoint, *model, key)
	clear(key)
	if err != nil {
		return err
	}
	defer p.Close()
	return serve(context.Background(), p, os.Stdin, os.Stdout)
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "cua-planner:", err)
		os.Exit(1)
	}
}
