//go:build !kmscua_exit

package main

import (
	"errors"
	"net"
)

// No runtime option can turn the standard peer into a public UDP endpoint.
func openSocket(args []string) (*net.UDPConn, error) {
	if len(args) != 0 {
		return nil, errors.New("unexpected arguments")
	}
	return net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
}

func remoteAllowed(ip net.IP) bool { return ip.IsLoopback() }
func answerAllowed(s string) bool  { return localOnly(s) }

func offerSDP(s string, _ *net.UDPAddr) (string, error) {
	if !localOnly(s) {
		return "", errors.New("expected a loopback offer")
	}
	return s, nil
}
