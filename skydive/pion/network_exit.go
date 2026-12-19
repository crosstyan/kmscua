//go:build kmscua_exit

package main

import (
	"errors"
	"net"
	"net/netip"
	"os"
	"strings"
	"time"

	"github.com/pion/ice/v4"
	"github.com/pion/sdp/v3"
	"github.com/pion/stun/v3"
)

var reserved = []netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"),
	netip.MustParsePrefix("100.64.0.0/10"),
	netip.MustParsePrefix("192.0.0.0/24"),
	netip.MustParsePrefix("192.0.2.0/24"),
	netip.MustParsePrefix("192.88.99.0/24"),
	netip.MustParsePrefix("198.18.0.0/15"),
	netip.MustParsePrefix("198.51.100.0/24"),
	netip.MustParsePrefix("203.0.113.0/24"),
	netip.MustParsePrefix("240.0.0.0/4"),
}

func public(ip netip.Addr) bool {
	if !ip.Is4() || !ip.IsGlobalUnicast() || ip.IsPrivate() {
		return false
	}
	for _, prefix := range reserved {
		if prefix.Contains(ip) {
			return false
		}
	}
	return true
}

func remoteAllowed(ip net.IP) bool {
	addr, ok := netip.AddrFromSlice(ip)
	return ok && public(addr.Unmap())
}

func assigned(pin netip.Addr, addrs []net.Addr) bool {
	for _, addr := range addrs {
		if iface, ok := addr.(*net.IPNet); ok && iface.IP.Equal(net.IP(pin.AsSlice())) {
			return true
		}
	}
	return false
}

// No name lookup, wildcard bind or STUN packet until the public pin has been
// checked against a local interface. Never try a different socket on failure.
func openSocket(args []string) (*net.UDPConn, error) {
	if len(args) != 2 || os.Geteuid() == 0 {
		return nil, errors.New("expected unprivileged exit and two arguments")
	}
	pin, err := netip.ParseAddr(args[0])
	if err != nil || !public(pin) {
		return nil, errors.New("invalid exit address")
	}
	server, err := netip.ParseAddrPort(args[1])
	if err != nil || !public(server.Addr()) || server.Port() == 0 {
		return nil, errors.New("invalid STUN address")
	}
	addrs, err := net.InterfaceAddrs()
	if err != nil || !assigned(pin, addrs) {
		return nil, errors.New("expected exit address is not local")
	}
	conn, err := net.ListenUDP("udp4", &net.UDPAddr{IP: pin.AsSlice()})
	if err != nil {
		return nil, err
	}
	if err := checkMapping(conn, server); err != nil {
		conn.Close()
		return nil, err
	}
	return conn, nil
}

// Require the exact IP and port of the future ICE socket. This excludes NAT
// and avoids advertising a mapping established on a different socket.
func checkMapping(conn *net.UDPConn, server netip.AddrPort) error {
	req, err := stun.Build(stun.TransactionID, stun.BindingRequest)
	if err != nil {
		return err
	}
	local := conn.LocalAddr().(*net.UDPAddr)
	for _, wait := range []time.Duration{time.Second, 2 * time.Second} {
		if err := conn.SetDeadline(time.Now().Add(wait)); err != nil {
			return err
		}
		if _, err := conn.WriteToUDPAddrPort(req.Raw, server); err != nil {
			return err
		}
		var buf [1500]byte
		n, from, err := conn.ReadFromUDPAddrPort(buf[:])
		if errors.Is(err, os.ErrDeadlineExceeded) {
			continue
		}
		if err != nil {
			return err
		}
		msg := &stun.Message{Raw: buf[:n]}
		var mapped stun.XORMappedAddress
		if from != server || !stun.IsMessage(msg.Raw) || msg.Decode() != nil ||
			msg.Type != stun.BindingSuccess || msg.TransactionID != req.TransactionID ||
			mapped.GetFrom(msg) != nil || !local.IP.Equal(mapped.IP) || local.Port != mapped.Port {
			return errors.New("STUN failed to confirm the exit socket")
		}
		return conn.SetDeadline(time.Time{})
	}
	return errors.New("STUN timed out")
}

// Use the same parsers as Pion, including its media attribute handling.
func answerAllowed(raw string) bool {
	var desc sdp.SessionDescription
	if desc.Unmarshal([]byte(raw)) != nil {
		return false
	}
	found := false
	check := func(attrs []sdp.Attribute) bool {
		for _, attr := range attrs {
			if !attr.IsICECandidate() {
				continue
			}
			// Pion accepts transport names beginning with "udp" and strips
			// address zones. Require literal UDP and a plain IPv4 on the wire.
			fields := strings.Fields(attr.Value)
			if len(fields) < 8 || !strings.EqualFold(fields[2], "udp") {
				return false
			}
			ip, err := netip.ParseAddr(fields[4])
			if err != nil || !public(ip) {
				return false
			}
			c, err := ice.UnmarshalCandidate(attr.Value)
			if err != nil || c.NetworkType() != ice.NetworkTypeUDP4 || c.Address() != fields[4] ||
				c.Port() == 0 || c.Component() != 1 {
				return false
			}
			found = true
		}
		return true
	}
	if !check(desc.Attributes) {
		return false
	}
	for _, media := range desc.MediaDescriptions {
		if !check(media.Attributes) {
			return false
		}
	}
	return found
}

// Pion emits both RTP and RTCP component candidates. With rtcp-mux we
// advertise only component 1, and only the host socket confirmed by STUN.
func offerSDP(raw string, local *net.UDPAddr) (string, error) {
	var result strings.Builder
	found := false
	for _, line := range strings.SplitAfter(raw, "\n") {
		if value, ok := strings.CutPrefix(line, "a=candidate:"); ok {
			c, err := ice.UnmarshalCandidate(strings.TrimSpace(value))
			if err != nil || c.NetworkType() != ice.NetworkTypeUDP4 || c.Type() != ice.CandidateTypeHost ||
				c.Address() != local.IP.String() || c.Port() != local.Port {
				return "", errors.New("unexpected local candidate")
			}
			if c.Component() != 1 {
				continue
			}
			found = true
		}
		result.WriteString(line)
	}
	if !found {
		return "", errors.New("no matching local candidate")
	}
	return result.String(), nil
}
