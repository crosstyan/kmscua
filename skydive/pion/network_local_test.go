//go:build !kmscua_exit

package main

import (
	"net"
	"testing"
)

func TestDefaultPeerCannotSelectExit(t *testing.T) {
	if conn, err := openSocket([]string{"8.8.8.8", "1.1.1.1:3478"}); err == nil {
		conn.Close()
		t.Fatal("ordinary build accepted exit arguments")
	}
	conn, err := openSocket(nil)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	ip := conn.LocalAddr().(*net.UDPAddr).IP
	if !ip.IsLoopback() || !remoteAllowed(ip) || remoteAllowed(net.ParseIP("8.8.8.8")) {
		t.Fatal("ordinary build must remain loopback-only")
	}
}
