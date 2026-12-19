package classic

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"image"
	"image/jpeg"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
)

func sample(t *testing.T, v uint8) []byte {
	var b bytes.Buffer
	im := image.NewGray(image.Rect(0, 0, 8, 8))
	for i := range im.Pix {
		im.Pix[i] = v
	}
	if err := jpeg.Encode(&b, im, nil); err != nil {
		t.Fatal(err)
	}
	return b.Bytes()
}

func TestClientVideoRead(t *testing.T) {
	a, b, c := sample(t, 30), sample(t, 80), sample(t, 230)
	enc := base64.StdEncoding.EncodeToString
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		data, _ := io.ReadAll(r.Body)
		body := string(data)
		if strings.Contains(body, "temperature") || !strings.Contains(body, "reasoning.encrypted_content") || !strings.Contains(body, enc(c)) || strings.Contains(body, enc(a)) {
			t.Error("unexpected sampling options or frame disclosure")
		}
		switch calls.Add(1) {
		case 1:
			if strings.Contains(body, enc(b)) || !strings.Contains(body, "input_video_reference") {
				t.Error("unexpected initial video content")
			}
			io.WriteString(w, `{"status":"completed","output":[{"type":"reasoning","encrypted_content":"opaque"},{"type":"video_metadata_call","call_id":"m","execution":"client","video_id":"recent"},{"type":"video_read_call","video_id":"recent","execution":"client","call_id":"r","start_seconds":0.5,"end_seconds":1,"frames":{"fps":2},"modalities":["frames"],"compression":0.05}]}`)
		case 2:
			for _, want := range []string{enc(b), "opaque", "video_metadata_call_output", "video_read_call_output", `"compression":0.05`, `"timestamp_seconds":0.5`, `"duration_seconds":1`} {
				if !strings.Contains(body, want) {
					t.Error("missing requested frame or replay field")
				}
			}
			io.WriteString(w, `{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"{\"observe\":true,\"summary\":\"waiting for dialog\"}"}]}]}`)
		default:
			t.Error("unbounded video reads")
		}
	}))
	defer server.Close()
	p, err := NewOpenAIResponsesPlanner(OpenAICompatConfig{Endpoint: server.URL, Model: "gpt-6.3-astra", SendImage: true})
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()
	d, err := p.Plan(context.Background(), PlanRequest{JPEG: c, Clip: &Clip{FPS: 2, Frames: [][]byte{a, b}}})
	if err != nil || !d.Observe || calls.Load() != 2 {
		t.Fatalf("missing observation: %v", err)
	}
}

func TestLookbackBounds(t *testing.T) {
	a := sample(t, 30)
	c := Clip{FPS: 1, Frames: [][]byte{a}}
	if _, err := (&Clip{FPS: 4, Frames: make([][]byte, 25)}).metadata(); err == nil {
		t.Error("oversized clip")
	}
	for _, input := range []string{
		`{"start_seconds":0,"end_seconds":1,"frames":{"fps":1},"modalities":["audio"]}`,
		`{"start_seconds":-1,"end_seconds":1,"frames":{"fps":1},"modalities":["frames"]}`,
		`{"start_seconds":0,"end_seconds":1,"frames":{"fps":1000},"modalities":["frames"]}`,
	} {
		var call videoCall
		if err := json.Unmarshal([]byte(input), &call); err != nil {
			t.Fatal(err)
		}
		budget := 24
		if _, ok := c.read(call, &budget).(string); !ok || budget != 24 {
			t.Error("accepted invalid read")
		}
	}
	if _, err := c.plan(map[string]any{}, nil, func() ([]byte, error) {
		return []byte(`{"status":"completed","output":[{"type":"video_read_call","video_id":"another","execution":"client","call_id":"x"}]}`), nil
	}); err == nil {
		t.Error("accepted foreign clip")
	}
}
