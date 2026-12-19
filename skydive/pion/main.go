// Command cua-pion is a WebRTC peer for cua-skydive.
// Rust owns signaling, SOCKS, session validation and the process lifetime.
// KSP1 ends after setup. KSP2 adds typed video and text frames from Rust.
package main

import (
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"sync"
	"time"

	"github.com/pion/ice/v4"
	"github.com/pion/logging"
	"github.com/pion/webrtc/v4"
	"github.com/pion/webrtc/v4/pkg/media"
)

const maxSDP = 10 << 20
const maxEvent = 65536

func writeFrame(w io.Writer, data []byte) error {
	if err := binary.Write(w, binary.LittleEndian, uint32(len(data))); err != nil {
		return err
	}
	_, err := w.Write(data)
	return err
}

func readFrame(r io.Reader, limit uint32) ([]byte, error) {
	var n uint32
	if err := binary.Read(r, binary.LittleEndian, &n); err != nil {
		return nil, err
	}
	if n == 0 || n > limit {
		return nil, errors.New("invalid frame length")
	}
	buf := make([]byte, n)
	_, err := io.ReadFull(r, buf)
	return buf, err
}

func readAnswer(r io.Reader, allowed func(string) bool) (string, error) {
	buf, err := readFrame(r, maxSDP)
	if err != nil {
		return "", err
	}
	s := string(buf)
	if !allowed(s) {
		return "", errors.New("invalid ICE candidate")
	}
	return s, nil
}

// There is deliberately no audio or input-device operation in this protocol.
func preview(r io.Reader, video *webrtc.TrackLocalStaticSample, dc *webrtc.DataChannel) error {
	var fps uint8
	if err := binary.Read(r, binary.LittleEndian, &fps); err != nil {
		return err
	}
	if fps == 0 || fps > 30 {
		return errors.New("bad frame rate")
	}
	for {
		var tag [1]byte
		if _, err := io.ReadFull(r, tag[:]); err != nil {
			return err
		}
		switch tag[0] {
		case 'V':
			buf, err := readFrame(r, 4<<20)
			if err != nil {
				return err
			}
			if err = video.WriteSample(media.Sample{Data: buf, Duration: time.Second / time.Duration(fps)}); err != nil {
				return err
			}
		case 'T':
			buf, err := readFrame(r, maxEvent)
			if err != nil {
				return err
			}
			if err = dc.SendText(string(buf)); err != nil {
				return err
			}
		default:
			return errors.New("bad preview message")
		}
	}
}

// Refuse unrewritten or unresolvable addresses before passing SDP to ICE.
func localOnly(sdp string) bool {
	found := false
	for _, line := range strings.Split(sdp, "\n") {
		if !strings.HasPrefix(line, "a=candidate:") {
			continue
		}
		fields := strings.Fields(line)
		if len(fields) < 8 || fields[4] != "127.0.0.1" || !strings.EqualFold(fields[2], "udp") {
			return false
		}
		found = true
	}
	return found
}

func run() error {
	var preface [4]byte
	if _, err := io.ReadFull(os.Stdin, preface[:]); err != nil || (string(preface[:]) != "KSP1" && string(preface[:]) != "KSP2") {
		return errors.New("expected setup protocol")
	}
	conn, err := openSocket(os.Args[1:])
	if err != nil {
		return err
	}
	// Transport logs can contain packet addresses and SDP. Expose only state enums.
	logs := &logging.DefaultLoggerFactory{Writer: io.Discard, DefaultLogLevel: logging.LogLevelDisabled}
	mux := ice.NewUDPMuxDefault(ice.UDPMuxParams{UDPConn: conn, Logger: logs.NewLogger("ice")})
	defer mux.Close()
	settings := webrtc.SettingEngine{LoggerFactory: logs}
	settings.SetICEMulticastDNSMode(ice.MulticastDNSModeDisabled)
	settings.SetNetworkTypes([]webrtc.NetworkType{webrtc.NetworkTypeUDP4})
	local := conn.LocalAddr().(*net.UDPAddr)
	settings.SetIncludeLoopbackCandidate(local.IP.IsLoopback())
	settings.SetIPFilter(local.IP.Equal)
	settings.SetRemoteIPFilter(remoteAllowed)
	settings.SetICEUDPMux(mux)
	settings.SetICETimeouts(10*time.Second, 25*time.Second, time.Second)

	// Match the Rust preview's codecs and track order. Audio stays empty.
	media := &webrtc.MediaEngine{}
	codecs := []struct {
		kind   webrtc.RTPCodecType
		name   string
		params webrtc.RTPCodecParameters
	}{
		{webrtc.RTPCodecTypeVideo, "screen", webrtc.RTPCodecParameters{
			RTPCodecCapability: webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeH264, ClockRate: 90000, SDPFmtpLine: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"}, PayloadType: 102}},
		{webrtc.RTPCodecTypeAudio, "audio", webrtc.RTPCodecParameters{
			RTPCodecCapability: webrtc.RTPCodecCapability{MimeType: webrtc.MimeTypeOpus, ClockRate: 48000, Channels: 2, SDPFmtpLine: "minptime=10;useinbandfec=1"}, PayloadType: 111}},
	}
	for _, c := range codecs {
		if err = media.RegisterCodec(c.params, c.kind); err != nil {
			return err
		}
	}
	api := webrtc.NewAPI(webrtc.WithSettingEngine(settings), webrtc.WithMediaEngine(media))
	pc, err := api.NewPeerConnection(webrtc.Configuration{})
	if err != nil {
		return err
	}
	defer pc.Close()
	var video *webrtc.TrackLocalStaticSample
	for _, c := range codecs {
		track, err := webrtc.NewTrackLocalStaticSample(c.params.RTPCodecCapability, c.name, "skydive")
		if err != nil {
			return err
		}
		if _, err = pc.AddTrack(track); err != nil {
			return err
		}
		if c.kind == webrtc.RTPCodecTypeVideo {
			video = track
		}
	}
	negotiated, id := true, uint16(0)
	dc, err := pc.CreateDataChannel("", &webrtc.DataChannelInit{Negotiated: &negotiated, ID: &id})
	if err != nil {
		return err
	}
	stop := make(chan struct{})
	var once sync.Once
	finish := func() { once.Do(func() { close(stop) }) }
	pc.OnICEConnectionStateChange(func(s webrtc.ICEConnectionState) { fmt.Fprintln(os.Stderr, "Pion ICE", s) })
	pc.SCTP().Transport().OnStateChange(func(s webrtc.DTLSTransportState) { fmt.Fprintln(os.Stderr, "Pion DTLS", s) })
	pc.OnConnectionStateChange(func(s webrtc.PeerConnectionState) {
		if s == webrtc.PeerConnectionStateFailed {
			finish()
		}
	})
	dc.OnOpen(func() { fmt.Fprintln(os.Stderr, "Pion data channel open.") })
	dc.OnClose(finish)
	dc.OnError(func(error) { finish() })
	dc.OnMessage(func(msg webrtc.DataChannelMessage) {
		if len(msg.Data) > maxEvent || writeFrame(os.Stdout, msg.Data) != nil {
			finish()
		}
	})

	offer, err := pc.CreateOffer(nil)
	if err != nil {
		return err
	}
	gathered := webrtc.GatheringCompletePromise(pc)
	if err = pc.SetLocalDescription(offer); err != nil {
		return err
	}
	select {
	case <-gathered:
	case <-time.After(4 * time.Second):
		return errors.New("gathering timed out")
	}
	sdp, err := offerSDP(pc.LocalDescription().SDP, local)
	if err != nil {
		return err
	}
	if err = writeFrame(os.Stdout, []byte(sdp)); err != nil {
		return err
	}
	answer, err := readAnswer(os.Stdin, answerAllowed)
	if err == io.EOF {
		// --check-proxy stops after the offer.
		return nil
	}
	if err != nil {
		return err
	}
	if err = pc.SetRemoteDescription(webrtc.SessionDescription{Type: webrtc.SDPTypeAnswer, SDP: answer}); err != nil {
		return err
	}
	// Sample before closing the connection. Never print the candidate pair itself.
	defer func() {
		if pair, ok := pc.SCTP().Transport().ICETransport().GetSelectedCandidatePairStats(); ok {
			fmt.Fprintf(os.Stderr, "Pion selected ICE pair received %d responses, last round trip %.0f ms.\n",
				pair.ResponsesReceived, pair.CurrentRoundTripTime*1000)
		}
	}()
	// EOF from Rust ends either mode even if no server event arrives.
	done := make(chan error, 1)
	limit := 32 * time.Second
	if string(preface[:]) == "KSP2" {
		limit += 300 * time.Second
	}
	go func() {
		if string(preface[:]) == "KSP2" {
			done <- preview(os.Stdin, video, dc)
			return
		}
		var b [1]byte
		_, err := io.ReadFull(os.Stdin, b[:])
		if err == nil {
			err = errors.New("unexpected data during setup")
		}
		done <- err
	}()
	select {
	case err := <-done:
		if err == io.EOF {
			return nil
		}
		return err
	case <-stop:
		return nil
	case <-time.After(limit):
		return errors.New("session timed out")
	}
}

func main() {
	if run() != nil {
		fmt.Fprintln(os.Stderr, "Pion WebRTC session failed.")
		os.Exit(1)
	}
}
