package main

import (
	"bytes"
	"encoding/binary"
	"testing"
)

func TestOnlyLoopbackUDP(t *testing.T) {
	const local = "a=candidate:1 1 udp 123 127.0.0.1 62000 typ host\r\n"
	for _, tt := range []struct {
		sdp string
		ok  bool
	}{
		{local, true},
		{"", false},
		{local + "a=candidate:2 1 udp 123 192.0.2.1 12345 typ host", false},
		{"a=candidate:1 1 udp 1 host.local 10 typ host", false},
		{"a=candidate:1 1 tcp 1 127.0.0.1 10 typ host", false},
		{"a=candidate:1", false},
	} {
		var buf bytes.Buffer
		if err := writeFrame(&buf, []byte(tt.sdp)); err != nil {
			t.Fatal(err)
		}
		got, err := readAnswer(&buf, localOnly)
		if (err == nil) != tt.ok || (tt.ok && got != tt.sdp) {
			t.Fatalf("unexpected result for %q", tt.sdp)
		}
	}
}

func TestRejectInvalidLengths(t *testing.T) {
	for _, size := range []uint32{0, 123, maxSDP + 1} {
		var buf bytes.Buffer
		if err := binary.Write(&buf, binary.LittleEndian, size); err != nil {
			t.Fatal(err)
		}
		if _, err := readAnswer(&buf, localOnly); err == nil {
			t.Fatal("accepted malformed frame")
		}
	}
}

func TestRejectInvalidPreviewFrames(t *testing.T) {
	for _, message := range [][]byte{{0}, {31}, {8, 'A'}, {8, 'V', 0, 0, 0, 0}, {8, 'V', 1, 0, 64, 0}, {8, 'T', 1, 0, 1, 0}, {8, 'T', 3, 0, 0, 0, 1}} {
		if preview(bytes.NewReader(message), nil, nil) == nil {
			t.Fatal("accepted invalid message")
		}
	}
}
