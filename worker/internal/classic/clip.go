// A clip is a fixed view of the local timeline for one Responses turn.
// Only frames requested by video_read leave the worker. Never resolve paths,
// URLs or IDs supplied by the model against the live desktop.
package classic

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"image/jpeg"
	"math"
)

type Clip struct {
	Frames [][]byte `json:"frames"`
	FPS    int      `json:"fps"`
}

type videoCall struct {
	Type       string   `json:"type"`
	Execution  string   `json:"execution"`
	CallID     string   `json:"call_id"`
	VideoID    string   `json:"video_id"`
	Start      float64  `json:"start_seconds"`
	End        float64  `json:"end_seconds"`
	Modalities []string `json:"modalities"`
	Frames     struct {
		FPS  float64                            `json:"fps"`
		Size *struct{ Width, Height int }       `json:"size"`
		Crop *struct{ X, Y, Width, Height int } `json:"crop"`
	} `json:"frames"`
}

func (c *Clip) metadata() (map[string]any, error) {
	if c.FPS < 1 || c.FPS > 4 || len(c.Frames) < 1 || len(c.Frames) > 6*c.FPS {
		return nil, errors.New("invalid clip duration")
	}
	var width, height int
	for i, frame := range c.Frames {
		cfg, err := jpeg.DecodeConfig(bytes.NewReader(frame))
		if i == 0 {
			width, height = cfg.Width, cfg.Height
		}
		if err != nil || len(frame) > 1<<20 || cfg.Width != width || cfg.Height != height || width > 768 || height > 768 {
			return nil, errors.New("invalid clip frame")
		}
	}
	return map[string]any{"width": width, "height": height, "duration_seconds": float64(len(c.Frames)) / float64(c.FPS), "source_fps": c.FPS, "has_audio": false}, nil
}

func (c *Clip) read(call videoCall, budget *int) any {
	fps := call.Frames.FPS
	end := math.Min(call.End, float64(len(c.Frames))/float64(c.FPS))
	if len(call.Modalities) != 1 || call.Modalities[0] != "frames" || fps <= 0 || fps > float64(c.FPS) || call.Start < 0 || call.Start >= end {
		return "Request frames only, within the clip duration and at or below the source fps."
	}
	if call.Frames.Crop != nil || call.Frames.Size != nil {
		return "Request original frames without cropping or resizing."
	}
	var frames []map[string]any
	for n := 0; ; n++ {
		t := call.Start + float64(n)/fps
		if t >= end {
			break
		}
		if len(frames) >= *budget {
			return "Frame budget exceeded. Use fewer frames."
		}
		idx := int(t * float64(c.FPS))
		if idx >= len(c.Frames) {
			break
		}
		frames = append(frames, map[string]any{"timestamp_seconds": t, "image_url": "data:image/jpeg;base64," + base64.StdEncoding.EncodeToString(c.Frames[idx])})
	}
	*budget -= len(frames)
	return map[string]any{"frames": frames}
}

func (c *Clip) plan(body map[string]any, parts []map[string]any, send func() ([]byte, error)) (PlanDecision, error) {
	meta, err := c.metadata()
	if err != nil {
		return PlanDecision{}, err
	}
	body["tools"] = []any{map[string]string{"type": "video_read", "execution": "client"}}
	body["include"] = []string{"reasoning.encrypted_content"}
	body["instructions"] = classicSystemPrompt + fmt.Sprintf("\nThe silent recent clip is %.2f seconds at %d fps (%dx%d). Inspect it with video_read for changes over time. Request frames only at native size with no crop. Use ONLY the separate current screenshot for action coordinates. Never act on a target visible only in the past. If the goal requires waiting for an event that has not happened yet, return observe=true with a short summary and no action to request a newer window.", meta["duration_seconds"], c.FPS, meta["width"], meta["height"])
	parts = append(parts, map[string]any{"type": "input_video_reference", "execution": "client", "video_id": "recent"})
	input := []any{map[string]any{"type": "message", "role": "user", "content": parts}}
	budget := 24
	seen := map[string]bool{}
	for round := 0; round < 4; round++ {
		body["input"] = input
		raw, err := send()
		if err != nil {
			return PlanDecision{}, err
		}
		var response struct {
			Status string
			Error  any
			Output []json.RawMessage
		}
		if json.Unmarshal(raw, &response) != nil || response.Status != "completed" || response.Error != nil {
			return PlanDecision{}, errors.New("incomplete video response")
		}
		// Stateless replay must include the original calls, compression,
		// and encrypted reasoning, followed by results in call order.
		var results []any
		for _, item := range response.Output {
			input = append(input, item)
			var call videoCall
			if err := json.Unmarshal(item, &call); err != nil {
				return PlanDecision{}, err
			}
			if call.Type != "video_metadata_call" && call.Type != "video_read_call" {
				continue
			}
			if call.Execution != "client" || call.VideoID != "recent" || call.CallID == "" || seen[call.CallID] || len(seen) >= 8 {
				return PlanDecision{}, errors.New("unexpected video request")
			}
			seen[call.CallID] = true
			var output any = meta
			if call.Type == "video_read_call" {
				output = c.read(call, &budget)
			}
			results = append(results, map[string]any{"type": call.Type + "_output", "call_id": call.CallID, "execution": "client", "status": "completed", "output": output})
		}
		if len(results) == 0 {
			return decodeDecision(raw)
		}
		input = append(input, results...)
	}
	return PlanDecision{}, errors.New("video tool round limit reached")
}
