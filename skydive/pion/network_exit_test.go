//go:build kmscua_exit

package main

import (
	"net"
	"net/netip"
	"strings"
	"testing"
	"time"

	"github.com/pion/stun/v3"
)

func TestExitAddressPolicy(t *testing.T) {
	const pin = "8.8.8.8" // fixture only, never contacted
	ip := netip.MustParseAddr(pin)
	addrs := []net.Addr{&net.IPNet{IP: net.ParseIP(pin), Mask: net.CIDRMask(24, 32)}}
	if !public(ip) || !assigned(ip, addrs) || !remoteAllowed(net.ParseIP(pin)) {
		t.Fatal("valid local public address refused")
	}
	if assigned(netip.MustParseAddr("8.8.8.9"), addrs) {
		t.Fatal("matched a subnet instead of the assigned address")
	}
	for _, s := range []string{
		"::ffff:8.8.8.8", "::1", "0.0.0.0", "0.1.2.3", "127.0.0.1",
		"10.0.0.1", "192.168.1.1", "172.31.255.255", "169.254.169.254",
		"100.64.0.1", "198.18.0.1", "192.0.2.1", "203.0.113.1", "198.51.100.1",
		"224.0.0.251", "240.0.0.1", "255.255.255.255",
	} {
		if public(netip.MustParseAddr(s)) {
			t.Fatalf("accepted %s", s)
		}
	}
}

func TestExitSDP(t *testing.T) {
	const session = "v=0\r\no=- 1 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\n"
	const good = "a=candidate:1 1 udp 123 8.8.8.8 62000 typ host\r\n"
	other := strings.Replace(good, "1 1 udp", "1 2 udp", 1)
	if !answerAllowed(session+good) || answerAllowed(session) {
		t.Fatal("unexpected answer validation")
	}
	for _, bad := range []string{
		other,
		strings.Replace(good, "udp", "tcp", 1),
		strings.Replace(good, "udp", "udpXYZ", 1),
		strings.Replace(good, "8.8.8.8", "8.8.8.8%zone", 1),
		strings.Replace(good, "62000", "0", 1),
		strings.Replace(good, "8.8.8.8", "private.local", 1),
		strings.Replace(good, "8.8.8.8", "127.0.0.1", 1),
		strings.Replace(good, "8.8.8.8", "10.0.0.1", 1),
		"a=candidate:bad\r\n",
	} {
		if answerAllowed(session + good + bad) {
			t.Fatalf("accepted bad secondary candidate %q", bad)
		}
	}
	local := &net.UDPAddr{IP: net.ParseIP("8.8.8.8"), Port: 62000}
	got, err := offerSDP(session+good+other, local)
	if err != nil || got != session+good {
		t.Fatalf("unexpected offer %q, %v", got, err)
	}
	local.Port++
	if _, err := offerSDP(session+good, local); err == nil {
		t.Fatal("accepted candidate from a different port")
	}
}

func loopbackSocket(t *testing.T) *net.UDPConn {
	t.Helper()
	conn, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.Close() })
	if err := conn.SetDeadline(time.Now().Add(5 * time.Second)); err != nil {
		t.Fatal(err)
	}
	return conn
}

func TestSTUNConfirmation(t *testing.T) {
	for _, name := range []string{"match", "port", "ip", "transaction", "source", "type"} {
		t.Run(name, func(t *testing.T) {
			client, server := loopbackSocket(t), loopbackSocket(t)
			address := server.LocalAddr().(*net.UDPAddr).AddrPort()
			done := make(chan error, 1)
			go func() { done <- checkMapping(client, address) }()
			var buf [1500]byte
			n, peer, err := server.ReadFromUDP(buf[:])
			if err != nil {
				t.Fatal(err)
			}
			req := &stun.Message{Raw: buf[:n]}
			if req.Decode() != nil || req.Type != stun.BindingRequest {
				t.Fatal("invalid STUN request")
			}
			mapped := &stun.XORMappedAddress{IP: peer.IP, Port: peer.Port}
			kind := stun.BindingSuccess
			switch name {
			case "port":
				mapped.Port--
			case "ip":
				mapped.IP = net.IPv4(127, 0, 0, 2)
			case "transaction":
				req.TransactionID[0] ^= 1
			case "source":
				server = loopbackSocket(t)
			case "type":
				kind = stun.BindingRequest
			}
			resp := stun.MustBuild(stun.NewTransactionIDSetter(req.TransactionID), kind, mapped)
			if _, err = server.WriteToUDP(resp.Raw, peer); err != nil {
				t.Fatal(err)
			}
			if err := <-done; (err == nil) != (name == "match") {
				t.Fatalf("unexpected STUN result: %v", err)
			}
		})
	}
}
