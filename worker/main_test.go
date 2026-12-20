package main

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"image"
	"image/jpeg"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync/atomic"
	"testing"
)

func frame(t *testing.T) string {
	t.Helper()
	var buf bytes.Buffer
	if err := jpeg.Encode(&buf, image.NewGray(image.Rect(0, 0, 16, 10)), nil); err != nil {
		t.Fatal(err)
	}
	return base64.StdEncoding.EncodeToString(buf.Bytes())
}

func line(id, jpeg string) string {
	return fmt.Sprintf(`{"id":"%s","task_id":"demo","step":2,"focus":"Terminal - bash","history":[{"seq":1,"action_id":"a1","action_kind":"click","outcome":"submitted"}],"prompt":"Locate the field","jpeg":"%s"}`, id, jpeg) + "\n"
}

func ask(t *testing.T, provider, endpoint, input string) []reply {
	t.Helper()
	p, err := newPlanner(provider, endpoint, "fake-model", []byte("test-key"))
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()
	var buf bytes.Buffer
	if err := serve(context.Background(), p, nil, strings.NewReader(input), &buf); err != nil {
		t.Fatal(err)
	}
	if bytes.Contains(buf.Bytes(), []byte("sensitive-response")) || bytes.Contains(buf.Bytes(), []byte("test-key")) {
		t.Fatal("private data appeared in an error or unused field")
	}
	var replies []reply
	decoder := json.NewDecoder(&buf)
	for {
		var rep reply
		if err := decoder.Decode(&rep); err == io.EOF {
			break
		} else if err != nil {
			t.Fatal(err)
		}
		replies = append(replies, rep)
	}
	if len(replies) != strings.Count(input, "\n") {
		t.Fatalf("unexpected number of replies %d", len(replies))
	}
	return replies
}

func TestProviderProtocols(t *testing.T) {
	shot := frame(t)
	for _, tt := range []struct {
		provider, path, response, imageMarker string
	}{
		{"openai-compat", "/custom", `{"choices":[{"message":{"content":"{\"thought\":\"sensitive-response\",\"action\":{\"kind\":\"drag\",\"x\":0,\"y\":2,\"end_x\":7,\"end_y\":0}}"}}]}`, `"type":"image_url"`},
		{"responses", "/custom", `{"status":"completed","output":[{"content":[{"type":"output_text","text":"{\"action\":{\"kind\":\"drag\",\"x\":0,\"y\":2,\"end_x\":7,\"end_y\":0}}"}]}]}`, `"type":"input_image"`},
		{"anthropic", "/custom", `{"content":[{"type":"tool_use","name":"desktop_action","input":{"kind":"drag","x":0,"y":2,"end_x":7,"end_y":0}}]}`, `"type":"image"`},
		{"gemini", "/v1beta/models/fake-model:generateContent", `{"candidates":[{"finishReason":"STOP","content":{"parts":[{"thought":true,"text":"sensitive-response"},{"text":"{\"action\":{\"kind\":\"drag\",\"x\":0,\"y\":2,\"end_x\":7,\"end_y\":0}}"}]}}]}`, `"inline_data":{"data":`},
	} {
		t.Run(tt.provider, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				data, err := io.ReadAll(r.Body)
				if err != nil || !json.Valid(data) || r.Method != http.MethodPost || r.URL.Path != tt.path {
					t.Errorf("bad upstream request: method=%s path=%s want=%s", r.Method, r.URL.Path, tt.path)
				}
				switch tt.provider {
				case "anthropic":
					if r.Header.Get("x-api-key") != "test-key" || r.Header.Get("anthropic-version") == "" {
						t.Error("missing Anthropic headers")
					}
				case "gemini":
					if r.Header.Get("x-goog-api-key") != "test-key" {
						t.Error("missing Gemini API key header")
					}
				default:
					if r.Header.Get("Authorization") != "Bearer test-key" {
						t.Error("missing authorization")
					}
				}
				body := string(data)
				for _, want := range []string{shot, tt.imageMarker, "Screenshot: 16 x 10 pixels", "Focused: Terminal - bash", "Locate the field", "kind=click outcome=submitted"} {
					if !strings.Contains(body, want) {
						t.Errorf("missing image or prompt field %q in %s", want, body)
					}
				}
				if tt.provider != "gemini" && !strings.Contains(body, "fake-model") {
					t.Error("missing model in body")
				}
				if tt.provider == "responses" {
					var request struct {
						Input []struct{ Content []struct{ Text string } }
					}
					if json.Unmarshal([]byte(body), &request) != nil || len(request.Input) == 0 ||
						len(request.Input[0].Content) == 0 || !strings.Contains(request.Input[0].Content[0].Text, "JSON") {
						t.Error("JSON mode requires JSON in the input message")
					}
				}
				if tt.provider == "responses" && !strings.Contains(body, `"store":false`) {
					t.Error("storage must be disabled")
				}
				io.WriteString(w, tt.response)
			}))
			defer server.Close()
			ep := server.URL + "/custom"
			if tt.provider == "gemini" {
				ep = server.URL + "/v1beta"
			}
			rep := ask(t, tt.provider, ep, line("obs-1", shot))[0]
			if rep.ID != "obs-1" || rep.Decision == nil || rep.Decision.Action == nil {
				t.Fatalf("missing action: %+v", rep)
			}
			a := rep.Decision.Action
			if a.Kind != "drag" || a.X == nil || *a.X != 0 || a.Y == nil || *a.Y != 2 || a.EndX == nil || *a.EndX != 7 || a.EndY == nil || *a.EndY != 0 {
				t.Error("coordinates did not round-trip")
			}
		})
	}
}

func TestSessionIsolationAndRecovery(t *testing.T) {
	shot := frame(t)
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch calls.Add(1) {
		case 1:
			http.Error(w, "sensitive-response", http.StatusTooManyRequests)
		case 2:
			io.WriteString(w, `{"choices":[{"message":{"content":"{\"action\":{\"kind\":\"click\",\"x\":0}}"}}]}`)
		case 3:
			io.WriteString(w, `{"choices":[{"message":{"content":"{\"done\":true,\"action\":{\"kind\":\"click\",\"x\":1,\"y\":2}}"}}]}`)
		case 4:
			io.WriteString(w, `{"choices":[{"message":{"content":"{\"inspect_roi\":{\"x\":1,\"y\":2,\"width\":3,\"height\":4}}"}}]}`)
		case 5:
			io.WriteString(w, `{"choices":[{"message":{"content":"{\"done\":true}"}}]}`)
		}
	}))
	defer server.Close()
	input := "bad-request\n" + line("bad-image", "YWJj")
	for _, id := range []string{"busy", "missing", "ambiguous", "inspect", "done"} {
		input += line(id, shot)
	}
	replies := ask(t, "openai-compat", server.URL, input)
	if calls.Load() != 5 {
		t.Error("invalid frames reached the provider or session retried a request")
	}
	for _, r := range replies[:5] {
		if r.Decision != nil || r.Error == "" {
			t.Error("expected request failure")
		}
	}
	if replies[2].ID != "busy" || !strings.Contains(replies[2].Error, "429") {
		t.Error("missing HTTP status")
	}
	if r := replies[5]; r.ID != "inspect" || r.Decision == nil || r.Decision.InspectROI == nil || r.Decision.InspectROI.Width != 3 {
		t.Error("lost inspection")
	}
	if r := replies[6]; r.ID != "done" || r.Decision == nil || !r.Decision.Done {
		t.Error("failed to resume after bad response")
	}
}

func TestEndpointDefaultsAndRedirect(t *testing.T) {
	defaults := map[string]string{
		"responses":     "https://api.openai.com/v1/responses",
		"openai-compat": "https://api.openai.com/v1/chat/completions",
		"anthropic":     "https://api.anthropic.com/v1/messages",
		"gemini":        "https://generativelanguage.googleapis.com/v1beta",
	}
	for prov, want := range defaults {
		got, err := defaultPlannerEndpoint(prov)
		if err != nil || got != want {
			t.Fatalf("defaultPlannerEndpoint(%q) = (%q, %v), want %q", prov, got, err, want)
		}
		p, err := newPlanner(prov, "", "m", []byte("test-key"))
		if err != nil {
			t.Fatalf("newPlanner(%q, default) failed: %v", prov, err)
		}
		p.Close()
	}

	for _, raw := range []string{
		"http://example.com/",
		"https://user:pwd@example.com/",
		"https://example.com/path?key=test-key",
		"https://example.com/path#frag",
		"https://generativelanguage.googleapis.com/v1beta/models/m:generateContent?key=test-key",
	} {
		if _, err := newPlanner("anthropic", raw, "m", []byte("test-key")); err == nil {
			t.Fatalf("unsafe endpoint allowed for anthropic: %q", raw)
		}
		if _, err := newPlanner("gemini", raw, "m", []byte("test-key")); err == nil {
			t.Fatalf("unsafe endpoint allowed for gemini: %q", raw)
		}
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/" {
			t.Error("redirect followed")
			return
		}
		http.Redirect(w, r, "/other", http.StatusTemporaryRedirect)
	}))
	defer server.Close()
	rep := ask(t, "openai-compat", server.URL, line("original", frame(t)))[0]
	if rep.Error == "" {
		t.Error("expected rejection of redirect")
	}
}

func TestNoActionOnRefusalOrAmbiguousTools(t *testing.T) {
	input := line("frame", frame(t))
	cases := []struct{ provider, payload, expected string }{
		{"responses", `{"status":"completed","output":[{"content":[{"type":"refusal","refusal":"sensitive-response"}]}]}`, "refused"},
		{"responses", `{"status":"incomplete","output":[]}`, "error"},
		{"anthropic", `{"content":[{"type":"tool_use","name":"clarify","input":{"question":"Which field?"}}]}`, "clarify"},
		{"anthropic", `{"content":[{"type":"tool_use","name":"desktop_action","input":{"kind":"click","x":0,"y":0}},{"type":"tool_use","name":"finish_task","input":{"summary":"ok"}}]}`, "error"},
		{"gemini", `{"candidates":[{"finishReason":"SAFETY","content":{"parts":[{"text":"sensitive-response"}]}}]}`, "refused"},
		{"gemini", `{"promptFeedback":{"blockReason":"SAFETY"}}`, "refused"},
	}
	for _, tc := range cases {
		t.Run(tc.provider+"/"+tc.expected, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				io.WriteString(w, tc.payload)
			}))
			defer server.Close()
			r := ask(t, tc.provider, server.URL, input)[0]
			switch tc.expected {
			case "error":
				if r.Error == "" || r.Decision != nil {
					t.Error("invalid response was accepted")
				}
			case "refused":
				if r.Decision == nil || !r.Decision.Refused || r.Decision.Action != nil {
					t.Error("expected refusal without action")
				}
			case "clarify":
				if r.Decision == nil || r.Decision.ClarifyQuestion != "Which field?" || r.Decision.Action != nil {
					t.Error("expected clarification without action")
				}
			}
		})
	}
}

func TestMultiplexedPlanAndDecide(t *testing.T) {
	shot := frame(t)

	planSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("x-goog-api-key") != "plan-key" {
			t.Errorf("unexpected planner key: %q", r.Header.Get("x-goog-api-key"))
		}
		if os.Getenv("KMSCUA_API_KEY") != "" || os.Getenv("KMSCUA_DECISION_API_KEY") != "" {
			t.Error("API key env vars were not unset before serving")
		}
		io.WriteString(w, `{"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"{\"done\":true,\"summary\":\"all set\"}"}]}}]}`)
	}))
	defer planSrv.Close()

	var decideCalls atomic.Int32
	decSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer decision-key" {
			t.Errorf("unexpected decider key: %q", r.Header.Get("Authorization"))
		}
		if decideCalls.Add(1) == 3 {
			http.Error(w, "sensitive-response", http.StatusTooManyRequests)
			return
		}
		io.WriteString(w, `{"model":"gpt-6-luna","answers":[{"type":"predicate","name":"ready","probability":0.97},{"type":"choice","name":"mode","choice":"edit","probabilities":[{"value":"edit","probability":0.9},{"value":"view","probability":0.1}],"confidence":0.9}]}`)
	}))
	defer decSrv.Close()

	t.Setenv("KMSCUA_API_KEY", "plan-key")
	t.Setenv("KMSCUA_DECISION_API_KEY", "decision-key")

	decideLine := func(id, jpg string) string {
		if jpg != "" {
			return fmt.Sprintf(`{"kind":"decide","id":"%s","context":"check UI","jpeg":"%s","questions":[{"name":"ready","type":"predicate","instructions":"Ready?"},{"name":"mode","type":"choice","instructions":"Mode?","choices":[{"value":"edit","description":"Editing"},{"value":"view","description":"Viewing"}]}]}`, id, jpg) + "\n"
		}
		return fmt.Sprintf(`{"kind":"decide","id":"%s","context":"check UI","questions":[{"name":"ready","type":"predicate","instructions":"Ready?"},{"name":"mode","type":"choice","instructions":"Mode?","choices":[{"value":"edit","description":"Editing"},{"value":"view","description":"Viewing"}]}]}`, id) + "\n"
	}

	input := line("p1", shot) +
		fmt.Sprintf(`{"kind":"plan","id":"p2","task_id":"demo","step":1,"prompt":"Go","jpeg":"%s"}`, shot) + "\n" +
		decideLine("d-text", "") +
		decideLine("d-img", shot) +
		decideLine("d-429", "") +
		decideLine("d-badjpg", "YWJj") +
		`{"kind":"other","id":"x1"}` + "\n"

	var out bytes.Buffer
	err := runArgs([]string{
		"--provider", "gemini",
		"--endpoint", planSrv.URL + "/v1beta",
		"--model", "gemini-2.5-flash",
		"--decider-provider", "openai",
		"--decider-endpoint", decSrv.URL + "/v1/decisions",
		"--decider-model", "gpt-6-luna",
	}, strings.NewReader(input), &out)
	if err != nil {
		t.Fatalf("runArgs failed: %v", err)
	}
	if bytes.Contains(out.Bytes(), []byte("plan-key")) || bytes.Contains(out.Bytes(), []byte("decision-key")) || bytes.Contains(out.Bytes(), []byte("sensitive-response")) {
		t.Fatal("secret or upstream body leaked to stdout")
	}

	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 7 {
		t.Fatalf("expected 7 replies, got %d: %s", len(lines), out.String())
	}

	// Verify plan replies (omitted kind + explicit "plan")
	for i, wantID := range []string{"p1", "p2"} {
		var rep reply
		if err := json.Unmarshal([]byte(lines[i]), &rep); err != nil {
			t.Fatalf("decode reply %d: %v", i, err)
		}
		if rep.ID != wantID || rep.Decision == nil || !rep.Decision.Done {
			t.Fatalf("unexpected plan reply %d: %+v", i, rep)
		}
	}

	// Verify decide text & multimodal replies
	for i, wantID := range []string{"d-text", "d-img"} {
		var rep decideReply
		if err := json.Unmarshal([]byte(lines[i+2]), &rep); err != nil {
			t.Fatalf("decode decide reply %d: %v", i, err)
		}
		if rep.ID != wantID || rep.Error != "" || rep.LatencyMS == nil || *rep.LatencyMS < 0 {
			t.Fatalf("unexpected decide reply %s: %+v", wantID, rep)
		}
		if ans := rep.Answers["ready"]; ans.Type != "predicate" || ans.Probability == nil || *ans.Probability != 0.97 || ans.Confidence != 0.97 {
			t.Fatalf("unexpected predicate answer: %+v", ans)
		}
		if ans := rep.Answers["mode"]; ans.Type != "choice" || ans.Choice != "edit" || ans.Confidence != 0.9 || ans.Probabilities["edit"] != 0.9 {
			t.Fatalf("unexpected choice answer: %+v", ans)
		}
	}

	// Verify 429 reply
	var rep429 decideReply
	if err := json.Unmarshal([]byte(lines[4]), &rep429); err != nil {
		t.Fatal(err)
	}
	if rep429.ID != "d-429" || !strings.Contains(rep429.Error, "429") || rep429.Answers != nil {
		t.Fatalf("unexpected 429 reply: %+v", rep429)
	}

	// Verify bad JPEG in decide
	var repBadJPG decideReply
	if err := json.Unmarshal([]byte(lines[5]), &repBadJPG); err != nil {
		t.Fatal(err)
	}
	if repBadJPG.ID != "d-badjpg" || repBadJPG.Error != "invalid JPEG header" {
		t.Fatalf("unexpected bad JPEG reply: %+v", repBadJPG)
	}

	// Verify unknown kind
	var repOther reply
	if err := json.Unmarshal([]byte(lines[6]), &repOther); err != nil {
		t.Fatal(err)
	}
	if repOther.ID != "x1" || repOther.Error != "unknown request kind" {
		t.Fatalf("unexpected unknown-kind reply: %+v", repOther)
	}
}

func TestDecideOnlyModeAndKeyFallback(t *testing.T) {
	shot := frame(t)

	var seenKey string
	decSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenKey = r.Header.Get("x-goog-api-key")
		io.WriteString(w, `{"answers":{"ok":{"type":"noul","noul":0.91,"confidence":0.91}}}`)
	}))
	defer decSrv.Close()

	// Fallback: KMSCUA_DECISION_API_KEY empty -> falls back to KMSCUA_API_KEY
	t.Setenv("KMSCUA_API_KEY", "shared-fallback-key")
	t.Setenv("KMSCUA_DECISION_API_KEY", "")

	input := line("p-unconfigured", shot) +
		`{"kind":"decide","id":"d-only","context":"hello","questions":[{"name":"ok","type":"predicate","instructions":"Is it ok?"}]}` + "\n"

	var out bytes.Buffer
	err := runArgs([]string{
		"--decider-provider", "gemini",
		"--decider-endpoint", decSrv.URL + "/v1beta/decisions",
	}, strings.NewReader(input), &out)
	if err != nil {
		t.Fatalf("decide-only runArgs failed: %v", err)
	}
	if seenKey != "shared-fallback-key" {
		t.Fatalf("expected fallback key, got %q", seenKey)
	}
	if os.Getenv("KMSCUA_API_KEY") != "" || os.Getenv("KMSCUA_DECISION_API_KEY") != "" {
		t.Fatal("env keys not unset")
	}

	lines := strings.Split(strings.TrimSpace(out.String()), "\n")
	if len(lines) != 2 {
		t.Fatalf("expected 2 lines, got %d", len(lines))
	}
	var pRep reply
	if err := json.Unmarshal([]byte(lines[0]), &pRep); err != nil {
		t.Fatal(err)
	}
	if pRep.ID != "p-unconfigured" || pRep.Error != "planner is not configured" {
		t.Fatalf("unexpected plan reply in decide-only mode: %+v", pRep)
	}
	var dRep decideReply
	if err := json.Unmarshal([]byte(lines[1]), &dRep); err != nil {
		t.Fatal(err)
	}
	if dRep.ID != "d-only" || dRep.Error != "" || dRep.Answers["ok"].Type != "predicate" || *dRep.Answers["ok"].Probability != 0.91 {
		t.Fatalf("unexpected decide reply: %+v", dRep)
	}

	// Neither --model nor --decider-provider must fail at startup.
	if err := runArgs([]string{}, strings.NewReader(""), &bytes.Buffer{}); err == nil {
		t.Fatal("expected error when neither --model nor --decider-provider is set")
	}

	// Plan-only mode receiving a decide request returns error without crashing.
	planSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		io.WriteString(w, `{"choices":[{"message":{"content":"{\"done\":true}"}}]}`)
	}))
	defer planSrv.Close()
	var planOnlyOut bytes.Buffer
	if err := runArgs([]string{
		"--provider", "openai-compat",
		"--endpoint", planSrv.URL,
		"--model", "m",
	}, strings.NewReader(`{"kind":"decide","id":"d-no","context":"hi","questions":[{"name":"q","type":"predicate","instructions":"ok"}]}`+"\n"), &planOnlyOut); err != nil {
		t.Fatal(err)
	}
	var noDec decideReply
	if err := json.Unmarshal(planOnlyOut.Bytes(), &noDec); err != nil {
		t.Fatal(err)
	}
	if noDec.ID != "d-no" || noDec.Error != "decider is not configured" {
		t.Fatalf("unexpected reply in plan-only mode: %+v", noDec)
	}
}
