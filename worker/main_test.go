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
	return fmt.Sprintf(`{"id":"%s","task_id":"demo","step":2,"history":[{"seq":1,"action_id":"a1","action_kind":"click","outcome":"submitted"}],"prompt":"Locate the field","jpeg":"%s"}`, id, jpeg) + "\n"
}

func ask(t *testing.T, provider, endpoint, input string) []reply {
	t.Helper()
	p, err := newPlanner(provider, endpoint, "fake-model", []byte("test-key"))
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()
	var buf bytes.Buffer
	if err := serve(context.Background(), p, strings.NewReader(input), &buf); err != nil {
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
	for _, tt := range []struct{ provider, response, imageKind string }{
		{"openai-compat", `{"choices":[{"message":{"content":"{\"thought\":\"sensitive-response\",\"action\":{\"kind\":\"drag\",\"x\":0,\"y\":2,\"end_x\":7,\"end_y\":0}}"}}]}`, "image_url"},
		{"responses", `{"status":"completed","output":[{"content":[{"type":"output_text","text":"{\"action\":{\"kind\":\"drag\",\"x\":0,\"y\":2,\"end_x\":7,\"end_y\":0}}"}]}]}`, "input_image"},
		{"anthropic", `{"content":[{"type":"tool_use","name":"desktop_action","input":{"kind":"drag","x":0,"y":2,"end_x":7,"end_y":0}}]}`, "image"},
	} {
		t.Run(tt.provider, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				data, err := io.ReadAll(r.Body)
				if err != nil || !json.Valid(data) || r.Method != http.MethodPost || r.URL.Path != "/custom" {
					t.Error("bad upstream request")
				}
				if tt.provider == "anthropic" {
					if r.Header.Get("x-api-key") != "test-key" || r.Header.Get("anthropic-version") == "" {
						t.Error("missing Anthropic headers")
					}
				} else if r.Header.Get("Authorization") != "Bearer test-key" {
					t.Error("missing authorization")
				}
				body := string(data)
				for _, want := range []string{shot, `"type":"` + tt.imageKind + `"`, "Screenshot: 16 x 10 pixels", "Locate the field", "kind=click outcome=submitted", "fake-model"} {
					if !strings.Contains(body, want) {
						t.Error("missing image or prompt fields")
					}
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
			rep := ask(t, tt.provider, server.URL+"/custom", line("obs-1", shot))[0]
			if rep.ID != "obs-1" || rep.Decision == nil || rep.Decision.Action == nil {
				t.Fatal("missing action")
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

func TestEndpointAndRedirect(t *testing.T) {
	for _, raw := range []string{"", "http://example.com/", "https://user:pwd@example.com/", "https://example.com/path?key=test-key"} {
		if _, err := newPlanner("anthropic", raw, "m", []byte("test-key")); err == nil {
			t.Fatal("unsafe endpoint allowed")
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
