package classic

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestResolveGeminiEndpoint(t *testing.T) {
	cases := []struct {
		endpoint string
		model    string
		want     string
		wantErr  bool
	}{
		{
			endpoint: "https://generativelanguage.googleapis.com/v1beta",
			model:    "gemini-2.5-flash",
			want:     "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent",
		},
		{
			endpoint: "https://generativelanguage.googleapis.com/v1beta/",
			model:    "models/gemini-2.5-pro",
			want:     "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent",
		},
		{
			endpoint: "https://generativelanguage.googleapis.com/v1beta/models/custom:generateContent",
			model:    "ignored-model",
			want:     "https://generativelanguage.googleapis.com/v1beta/models/custom:generateContent",
		},
		{
			endpoint: "http://127.0.0.1:8080/v1beta/models/local:generateContent",
			model:    "local",
			want:     "http://127.0.0.1:8080/v1beta/models/local:generateContent",
		},
		{
			endpoint: "http://example.com/v1beta/models/foo:generateContent",
			model:    "foo",
			wantErr:  true,
		},
		{
			endpoint: "https://generativelanguage.googleapis.com/v1beta/models/foo:generateContent?key=secret",
			model:    "foo",
			wantErr:  true,
		},
		{
			endpoint: "https://generativelanguage.googleapis.com/v1beta/models/foo:generateContent#frag",
			model:    "foo",
			wantErr:  true,
		},
		{
			endpoint: "https://user:pass@generativelanguage.googleapis.com/v1beta",
			model:    "foo",
			wantErr:  true,
		},
		{
			endpoint: "https://generativelanguage.googleapis.com/v1beta",
			model:    "bad/model",
			wantErr:  true,
		},
	}
	for _, tc := range cases {
		got, err := ResolveGeminiEndpoint(tc.endpoint, tc.model)
		if tc.wantErr {
			if err == nil {
				t.Errorf("ResolveGeminiEndpoint(%q, %q) = %q, want error", tc.endpoint, tc.model, got)
			}
			continue
		}
		if err != nil {
			t.Errorf("ResolveGeminiEndpoint(%q, %q) unexpected error: %v", tc.endpoint, tc.model, err)
			continue
		}
		if got != tc.want {
			t.Errorf("ResolveGeminiEndpoint(%q, %q) = %q, want %q", tc.endpoint, tc.model, got, tc.want)
		}
	}
}

func TestGeminiPlannerRequestThoughtAndFence(t *testing.T) {
	img := sample(t, 120)
	b64 := base64.StdEncoding.EncodeToString(img)
	var gotPath, gotKey string
	var gotBody map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotKey = r.Header.Get("x-goog-api-key")
		raw, err := io.ReadAll(r.Body)
		if err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal(raw, &gotBody); err != nil {
			t.Fatal(err)
		}
		fenced := "```json\n{\"summary\":\"Click submit\",\"action\":{\"kind\":\"click\",\"x\":12,\"y\":34}}\n```"
		respPayload, _ := json.Marshal(map[string]any{
			"candidates": []map[string]any{{
				"finishReason": "STOP",
				"content": map[string]any{
					"parts": []map[string]any{
						{"thought": true, "text": `internal-secret-thought {"done":true}`},
						{"text": fenced},
					},
				},
			}},
		})
		w.Write(respPayload)
	}))
	defer server.Close()

	key := []byte("secret-gemini-key")
	p, err := NewGeminiPlanner(GeminiConfig{
		Endpoint:    server.URL + "/v1beta",
		Model:       "gemini-2.5-flash",
		APIKeyBytes: key,
		SendImage:   true,
	})
	if err != nil {
		t.Fatal(err)
	}

	dec, err := p.Plan(context.Background(), PlanRequest{
		TaskID:  "task-1",
		Prompt:  "Submit the form",
		StepSeq: 1,
		Focus:   "Firefox - Form",
		JPEG:    img,
		Width:   8,
		Height:  8,
	})
	if err != nil {
		t.Fatalf("Plan failed: %v", err)
	}
	if gotPath != "/v1beta/models/gemini-2.5-flash:generateContent" {
		t.Fatalf("unexpected path: %q", gotPath)
	}
	if gotKey != "secret-gemini-key" {
		t.Fatalf("unexpected x-goog-api-key: %q", gotKey)
	}
	rawBody, _ := json.Marshal(gotBody)
	bodyStr := string(rawBody)
	for _, want := range []string{
		`"systemInstruction"`,
		`"responseMimeType":"application/json"`,
		`"maxOutputTokens":1024`,
		`"mime_type":"image/jpeg"`,
		b64,
		"Focused: Firefox - Form\\n",
	} {
		if !strings.Contains(bodyStr, want) {
			t.Errorf("request body missing %q: %s", want, bodyStr)
		}
	}
	if dec.Done || dec.Action == nil || dec.Action.Kind != "click" || *dec.Action.X != 12 || *dec.Action.Y != 34 {
		t.Fatalf("unexpected decision: %+v", dec)
	}

	// Verify Close zeroes key bytes and prevents further calls.
	rawKeyRef := p.apiKey
	p.Close()
	for i, b := range rawKeyRef {
		if b != 0 {
			t.Fatalf("apiKey byte %d not zeroed on Close", i)
		}
	}
	if _, err := p.Plan(context.Background(), PlanRequest{TaskID: "t", Prompt: "p", StepSeq: 1, JPEG: img}); err == nil {
		t.Fatal("expected error after Close")
	}
}

func TestGeminiPlannerRefusalsAndFailures(t *testing.T) {
	img := sample(t, 40)
	cases := []struct {
		name       string
		status     int
		payload    string
		wantRefuse bool
		wantHTTP   int
	}{
		{
			name:       "finishReason SAFETY",
			status:     http.StatusOK,
			payload:    `{"candidates":[{"finishReason":"SAFETY","content":{"parts":[{"text":"ignored"}]}}]}`,
			wantRefuse: true,
		},
		{
			name:       "promptFeedback blockReason",
			status:     http.StatusOK,
			payload:    `{"promptFeedback":{"blockReason":"SAFETY"}}`,
			wantRefuse: true,
		},
		{
			name:    "thought only",
			status:  http.StatusOK,
			payload: `{"candidates":[{"finishReason":"STOP","content":{"parts":[{"thought":true,"text":"{\"done\":true}"}]}}]}`,
		},
		{
			name:     "http 429",
			status:   http.StatusTooManyRequests,
			payload:  `sensitive-error-body`,
			wantHTTP: http.StatusTooManyRequests,
		},
		{
			name:    "oversized body",
			status:  http.StatusOK,
			payload: strings.Repeat("a", maxClassicResponseBytes+10),
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(tc.status)
				io.WriteString(w, tc.payload)
			}))
			defer server.Close()
			p, err := NewGeminiPlanner(GeminiConfig{
				Endpoint:  server.URL + "/v1beta/models/g:generateContent",
				Model:     "g",
				SendImage: true,
			})
			if err != nil {
				t.Fatal(err)
			}
			defer p.Close()
			dec, err := p.Plan(context.Background(), PlanRequest{TaskID: "t", Prompt: "p", StepSeq: 1, JPEG: img, Width: 8, Height: 8})
			if tc.wantRefuse {
				if err != nil {
					t.Fatalf("unexpected error: %v", err)
				}
				if !dec.Refused || dec.Summary != "planner refused request" || dec.Action != nil {
					t.Fatalf("unexpected refusal decision: %+v", dec)
				}
				return
			}
			if err == nil {
				t.Fatalf("expected error, got %+v", dec)
			}
			if tc.wantHTTP != 0 {
				var hs HTTPStatus
				if !errors.As(err, &hs) || int(hs) != tc.wantHTTP {
					t.Fatalf("expected HTTPStatus(%d), got %v", tc.wantHTTP, err)
				}
			}
			if strings.Contains(err.Error(), "sensitive-error-body") {
				t.Fatal("leaked upstream response body")
			}
		})
	}
}
