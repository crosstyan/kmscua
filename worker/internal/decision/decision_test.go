package decision

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"image"
	"image/jpeg"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func sampleJPEG(t *testing.T) []byte {
	t.Helper()
	var buf bytes.Buffer
	if err := jpeg.Encode(&buf, image.NewGray(image.Rect(0, 0, 8, 8)), nil); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func TestRequestValidate(t *testing.T) {
	validPred := Question{Name: "is_ready", Type: QuestionPredicate, Instructions: "Is the dialog open?"}
	validChoice := Question{
		Name:         "state",
		Type:         QuestionChoice,
		Instructions: "Select UI state",
		Choices: []ChoiceOption{
			{Value: "loading", Description: "Spinner shown"},
			{Value: "ready", Description: "Button enabled"},
		},
	}

	if err := (Request{Context: "ctx", Questions: []Question{validPred, validChoice}}).Validate(); err != nil {
		t.Fatalf("valid request rejected: %v", err)
	}

	tooManyQ := make([]Question, 17)
	for i := range tooManyQ {
		tooManyQ[i] = Question{Name: "q" + string(rune('a'+i)), Type: QuestionPredicate, Instructions: "ok"}
	}
	tooManyChoices := make([]ChoiceOption, 33)
	for i := range tooManyChoices {
		tooManyChoices[i] = ChoiceOption{Value: "c" + string(rune('a'+i%26)) + string(rune('0'+i/26))}
	}

	bad := []struct {
		name string
		req  Request
	}{
		{"empty input", Request{Questions: []Question{validPred}}},
		{"no questions", Request{Context: "ctx"}},
		{"17 questions", Request{Context: "ctx", Questions: tooManyQ}},
		{"empty name", Request{Context: "ctx", Questions: []Question{{Name: " ", Type: QuestionPredicate, Instructions: "x"}}}},
		{"duplicate name", Request{Context: "ctx", Questions: []Question{validPred, validPred}}},
		{"empty instructions", Request{Context: "ctx", Questions: []Question{{Name: "a", Type: QuestionPredicate}}}},
		{"predicate with choices", Request{Context: "ctx", Questions: []Question{{Name: "a", Type: QuestionPredicate, Instructions: "x", Choices: validChoice.Choices}}}},
		{"choice 1 option", Request{Context: "ctx", Questions: []Question{{Name: "a", Type: QuestionChoice, Instructions: "x", Choices: []ChoiceOption{{Value: "only"}}}}}},
		{"choice 33 options", Request{Context: "ctx", Questions: []Question{{Name: "a", Type: QuestionChoice, Instructions: "x", Choices: tooManyChoices}}}},
		{"choice empty value", Request{Context: "ctx", Questions: []Question{{Name: "a", Type: QuestionChoice, Instructions: "x", Choices: []ChoiceOption{{Value: "ok"}, {Value: " "}}}}}},
		{"choice dup value", Request{Context: "ctx", Questions: []Question{{Name: "a", Type: QuestionChoice, Instructions: "x", Choices: []ChoiceOption{{Value: "ok"}, {Value: "ok"}}}}}},
		{"unknown type", Request{Context: "ctx", Questions: []Question{{Name: "a", Type: "noul", Instructions: "x"}}}},
	}
	for _, tc := range bad {
		if err := tc.req.Validate(); err == nil {
			t.Errorf("%s: expected validation error", tc.name)
		}
	}
}

func TestOpenAIEngineTextAndMultimodal(t *testing.T) {
	img := sampleJPEG(t)
	b64 := base64.StdEncoding.EncodeToString(img)

	var seenBodies []map[string]any
	var seenAuth string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenAuth = r.Header.Get("Authorization")
		raw, err := io.ReadAll(r.Body)
		if err != nil {
			t.Fatal(err)
		}
		var body map[string]any
		if err := json.Unmarshal(raw, &body); err != nil {
			t.Fatal(err)
		}
		seenBodies = append(seenBodies, body)
		io.WriteString(w, `{
			"model": "gpt-6-luna",
			"answers": [
				{"type": "predicate", "name": "saved", "probability": 0.15},
				{"type": "choice", "name": "status", "choice": "done", "probabilities": [{"value": "done", "probability": 0.96}, {"value": "pending", "probability": 0.04}], "confidence": 0.96}
			]
		}`)
	}))
	defer server.Close()

	eng, err := NewOpenAIEngine(OpenAIConfig{
		Endpoint:    server.URL + "/v1/decisions",
		APIKeyBytes: []byte("openai-key"),
	})
	if err != nil {
		t.Fatal(err)
	}
	if eng.Name() != "openai:gpt-6-luna" {
		t.Fatalf("unexpected name: %s", eng.Name())
	}

	questions := []Question{
		{Name: "saved", Type: QuestionPredicate, Instructions: "Was the file saved?"},
		{
			Name:         "status",
			Type:         QuestionChoice,
			Instructions: "Pick status",
			Choices: []ChoiceOption{
				{Value: "done", Description: "Completed"},
				{Value: "pending", Description: "Still running"},
			},
		},
	}

	// Text-only request
	resp1, err := eng.Decide(context.Background(), Request{
		Context:   "Save banner not visible",
		Questions: questions,
	})
	if err != nil {
		t.Fatalf("text Decide failed: %v", err)
	}
	if seenAuth != "Bearer openai-key" {
		t.Fatalf("unexpected Authorization: %q", seenAuth)
	}
	if s, ok := seenBodies[0]["input"].(string); !ok || s != "Save banner not visible" {
		t.Fatalf("expected plain string input for text-only, got %#v", seenBodies[0]["input"])
	}
	qs := seenBodies[0]["questions"].([]any)
	predQ := qs[0].(map[string]any)
	if _, hasChoices := predQ["choices"]; hasChoices {
		t.Fatalf("predicate question must omit choices: %#v", predQ)
	}

	// Verify predicate confidence fallback max(p, 1-p) for p=0.15 -> 0.85
	savedAns := resp1.Answers["saved"]
	if savedAns.Type != QuestionPredicate || savedAns.Probability == nil || *savedAns.Probability != 0.15 {
		t.Fatalf("unexpected predicate answer: %+v", savedAns)
	}
	if math.Abs(savedAns.Confidence-0.85) > 1e-9 {
		t.Fatalf("expected fallback confidence 0.85, got %v", savedAns.Confidence)
	}
	statusAns := resp1.Answers["status"]
	if statusAns.Type != QuestionChoice || statusAns.Choice != "done" || statusAns.Confidence != 0.96 || statusAns.Probabilities["done"] != 0.96 {
		t.Fatalf("unexpected choice answer: %+v", statusAns)
	}

	// Multimodal request with JPEG
	if _, err := eng.Decide(context.Background(), Request{
		Context:   "Inspect screenshot",
		JPEG:      img,
		Questions: questions,
	}); err != nil {
		t.Fatalf("multimodal Decide failed: %v", err)
	}
	mmRaw, _ := json.Marshal(seenBodies[1]["input"])
	mmStr := string(mmRaw)
	for _, want := range []string{`"type":"message"`, `"role":"user"`, `"type":"input_text"`, `"text":"Inspect screenshot"`, `"type":"input_image"`, `"data:image/jpeg;base64,` + b64 + `"`} {
		if !strings.Contains(mmStr, want) {
			t.Errorf("multimodal input missing %s: %s", want, mmStr)
		}
	}

	// Close zeroes key and rejects future calls
	keyRef := eng.apiKey
	eng.Close()
	for i, b := range keyRef {
		if b != 0 {
			t.Fatalf("apiKey byte %d not zeroed on Close", i)
		}
	}
	if _, err := eng.Decide(context.Background(), Request{Context: "x", Questions: questions}); err == nil {
		t.Fatal("expected error after Close")
	}
}

func TestGeminiEngineTextAndMultimodal(t *testing.T) {
	img := sampleJPEG(t)
	b64 := base64.StdEncoding.EncodeToString(img)

	var seenBodies []map[string]any
	var seenKey string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenKey = r.Header.Get("x-goog-api-key")
		raw, err := io.ReadAll(r.Body)
		if err != nil {
			t.Fatal(err)
		}
		var body map[string]any
		if err := json.Unmarshal(raw, &body); err != nil {
			t.Fatal(err)
		}
		seenBodies = append(seenBodies, body)
		io.WriteString(w, `{
			"answers": {
				"logged_in": {"type": "noul", "noul": 0.98, "confidence": 0.98},
				"pane": {"type": "choice", "choice": "editor", "probabilities": {"editor": 0.95, "terminal": 0.05}, "confidence": 0.95}
			}
		}`)
	}))
	defer server.Close()

	eng, err := NewGeminiEngine(GeminiConfig{
		Endpoint:    server.URL + "/v1beta/decisions",
		APIKeyBytes: []byte("gemini-key"),
	})
	if err != nil {
		t.Fatal(err)
	}
	if eng.Name() != "gemini:gemini-decision-2" {
		t.Fatalf("unexpected name: %s", eng.Name())
	}

	questions := []Question{
		{Name: "logged_in", Type: QuestionPredicate, Instructions: "Is user signed in?"},
		{
			Name:         "pane",
			Type:         QuestionChoice,
			Instructions: "Active pane",
			Choices: []ChoiceOption{
				{Value: "editor", Description: "Code editor"},
				{Value: "terminal", Description: "Shell terminal"},
			},
		},
	}

	// Text-only request
	resp, err := eng.Decide(context.Background(), Request{
		Context:   "Editor is active",
		Questions: questions,
	})
	if err != nil {
		t.Fatalf("text Decide failed: %v", err)
	}
	if seenKey != "gemini-key" {
		t.Fatalf("unexpected x-goog-api-key: %q", seenKey)
	}
	if s, ok := seenBodies[0]["input"].(string); !ok || s != "Editor is active" {
		t.Fatalf("expected plain string input for text-only, got %#v", seenBodies[0]["input"])
	}
	qMap := seenBodies[0]["questions"].(map[string]any)
	noulQ := qMap["logged_in"].(map[string]any)
	if noulQ["type"] != "noul" {
		t.Fatalf("predicate must map to noul, got %#v", noulQ)
	}
	if _, hasCriteria := noulQ["criteria"]; hasCriteria {
		t.Fatalf("noul question must omit criteria: %#v", noulQ)
	}
	choiceQ := qMap["pane"].(map[string]any)
	criteria := choiceQ["criteria"].(map[string]any)
	if criteria["editor"] != "Code editor" || criteria["terminal"] != "Shell terminal" {
		t.Fatalf("unexpected criteria: %#v", criteria)
	}

	// Verify response mapping noul -> predicate
	li := resp.Answers["logged_in"]
	if li.Type != QuestionPredicate || li.Probability == nil || *li.Probability != 0.98 || li.Confidence != 0.98 {
		t.Fatalf("unexpected predicate answer: %+v", li)
	}
	pane := resp.Answers["pane"]
	if pane.Type != QuestionChoice || pane.Choice != "editor" || pane.Confidence != 0.95 || pane.Probabilities["editor"] != 0.95 {
		t.Fatalf("unexpected choice answer: %+v", pane)
	}

	// Multimodal request with JPEG
	if _, err := eng.Decide(context.Background(), Request{
		Context:   "Check active pane",
		JPEG:      img,
		Questions: questions,
	}); err != nil {
		t.Fatalf("multimodal Decide failed: %v", err)
	}
	mmRaw, _ := json.Marshal(seenBodies[1]["input"])
	mmStr := string(mmRaw)
	for _, want := range []string{`"type":"text"`, `"text":"Check active pane"`, `"type":"image"`, `"mime_type":"image/jpeg"`, `"data":"` + b64 + `"`} {
		if !strings.Contains(mmStr, want) {
			t.Errorf("multimodal input missing %s: %s", want, mmStr)
		}
	}

	// Close zeroes key and rejects future calls
	keyRef := eng.apiKey
	eng.Close()
	for i, b := range keyRef {
		if b != 0 {
			t.Fatalf("apiKey byte %d not zeroed on Close", i)
		}
	}
	if _, err := eng.Decide(context.Background(), Request{Context: "x", Questions: questions}); err == nil {
		t.Fatal("expected error after Close")
	}
}

func TestDecisionFailClosedResponses(t *testing.T) {
	req := Request{
		Context: "check",
		Questions: []Question{
			{Name: "p", Type: QuestionPredicate, Instructions: "yes or no"},
			{
				Name:         "c",
				Type:         QuestionChoice,
				Instructions: "pick",
				Choices:      []ChoiceOption{{Value: "a", Description: "A"}, {Value: "b", Description: "B"}},
			},
		},
	}

	openaiBad := []struct {
		name    string
		status  int
		payload string
		httpErr int
	}{
		{"invalid json", 200, "{bad", 0},
		{"missing answer", 200, `{"answers":[{"type":"predicate","name":"p","probability":0.5}]}`, 0},
		{"unknown question", 200, `{"answers":[{"type":"predicate","name":"p","probability":0.5},{"type":"choice","name":"c","choice":"a","probabilities":[{"value":"a","probability":1}],"confidence":1},{"type":"predicate","name":"extra","probability":0.5}]}`, 0},
		{"out of range prob", 200, `{"answers":[{"type":"predicate","name":"p","probability":1.2},{"type":"choice","name":"c","choice":"a","probabilities":[{"value":"a","probability":1}],"confidence":1}]}`, 0},
		{"invalid choice value", 200, `{"answers":[{"type":"predicate","name":"p","probability":0.5},{"type":"choice","name":"c","choice":"z","probabilities":[{"value":"a","probability":1}],"confidence":1}]}`, 0},
		{"missing choice confidence", 200, `{"answers":[{"type":"predicate","name":"p","probability":0.5},{"type":"choice","name":"c","choice":"a","probabilities":[{"value":"a","probability":1}]}]}`, 0},
		{"http 429", 429, `sensitive-openai-error`, 429},
		{"oversized", 200, strings.Repeat("x", maxDecisionResponseBytes+10), 0},
	}
	for _, tc := range openaiBad {
		t.Run("openai/"+tc.name, func(t *testing.T) {
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(tc.status)
				io.WriteString(w, tc.payload)
			}))
			defer srv.Close()
			eng, err := NewOpenAIEngine(OpenAIConfig{Endpoint: srv.URL})
			if err != nil {
				t.Fatal(err)
			}
			defer eng.Close()
			_, err = eng.Decide(context.Background(), req)
			if err == nil {
				t.Fatal("expected error")
			}
			if tc.httpErr != 0 {
				var hs HTTPStatus
				if !errors.As(err, &hs) || int(hs) != tc.httpErr {
					t.Fatalf("expected HTTPStatus(%d), got %v", tc.httpErr, err)
				}
			}
			if strings.Contains(err.Error(), "sensitive-openai-error") {
				t.Fatal("leaked body")
			}
		})
	}

	geminiBad := []struct {
		name    string
		status  int
		payload string
		httpErr int
	}{
		{"invalid json", 200, "{bad", 0},
		{"wrong predicate wire type", 200, `{"answers":{"p":{"type":"predicate","noul":0.5,"confidence":0.5},"c":{"type":"choice","choice":"a","probabilities":{"a":1},"confidence":1}}}`, 0},
		{"missing noul confidence", 200, `{"answers":{"p":{"type":"noul","noul":0.5},"c":{"type":"choice","choice":"a","probabilities":{"a":1},"confidence":1}}}`, 0},
		{"negative noul", 200, `{"answers":{"p":{"type":"noul","noul":-0.1,"confidence":0.9},"c":{"type":"choice","choice":"a","probabilities":{"a":1},"confidence":1}}}`, 0},
		{"null choice probability", 200, `{"answers":{"p":{"type":"noul","noul":0.5,"confidence":0.5},"c":{"type":"choice","choice":"a","probabilities":{"a":null},"confidence":1}}}`, 0},
		{"missing question", 200, `{"answers":{"p":{"type":"noul","noul":0.5,"confidence":0.5}}}`, 0},
		{"http 503", 503, `sensitive-gemini-error`, 503},
		{"oversized", 200, strings.Repeat("x", maxDecisionResponseBytes+10), 0},
	}
	for _, tc := range geminiBad {
		t.Run("gemini/"+tc.name, func(t *testing.T) {
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				w.WriteHeader(tc.status)
				io.WriteString(w, tc.payload)
			}))
			defer srv.Close()
			eng, err := NewGeminiEngine(GeminiConfig{Endpoint: srv.URL})
			if err != nil {
				t.Fatal(err)
			}
			defer eng.Close()
			_, err = eng.Decide(context.Background(), req)
			if err == nil {
				t.Fatal("expected error")
			}
			if tc.httpErr != 0 {
				var hs HTTPStatus
				if !errors.As(err, &hs) || int(hs) != tc.httpErr {
					t.Fatalf("expected HTTPStatus(%d), got %v", tc.httpErr, err)
				}
			}
			if strings.Contains(err.Error(), "sensitive-gemini-error") {
				t.Fatal("leaked body")
			}
		})
	}
}

func TestDecisionDefaultsAndRedirects(t *testing.T) {
	oe, err := NewOpenAIEngine(OpenAIConfig{})
	if err != nil {
		t.Fatalf("default openai engine failed: %v", err)
	}
	if oe.endpoint != DefaultOpenAIEndpoint || oe.model != DefaultOpenAIModel {
		t.Fatalf("unexpected openai defaults: %s %s", oe.endpoint, oe.model)
	}
	oe.Close()

	ge, err := NewGeminiEngine(GeminiConfig{})
	if err != nil {
		t.Fatalf("default gemini engine failed: %v", err)
	}
	if ge.endpoint != DefaultGeminiEndpoint || ge.model != DefaultGeminiModel {
		t.Fatalf("unexpected gemini defaults: %s %s", ge.endpoint, ge.model)
	}
	ge.Close()

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/" {
			t.Error("redirect followed")
			return
		}
		http.Redirect(w, r, "/other", http.StatusTemporaryRedirect)
	}))
	defer srv.Close()
	req := Request{Context: "x", Questions: []Question{{Name: "q", Type: QuestionPredicate, Instructions: "ok"}}}
	for _, eng := range []Engine{
		mustOpenAI(t, srv.URL),
		mustGemini(t, srv.URL),
	} {
		defer eng.Close()
		if _, err := eng.Decide(context.Background(), req); err == nil {
			t.Errorf("%s: expected redirect rejection", eng.Name())
		}
	}
}

func mustOpenAI(t *testing.T, ep string) *OpenAIEngine {
	t.Helper()
	e, err := NewOpenAIEngine(OpenAIConfig{Endpoint: ep})
	if err != nil {
		t.Fatal(err)
	}
	return e
}

func mustGemini(t *testing.T, ep string) *GeminiEngine {
	t.Helper()
	e, err := NewGeminiEngine(GeminiConfig{Endpoint: ep})
	if err != nil {
		t.Fatal(err)
	}
	return e
}
