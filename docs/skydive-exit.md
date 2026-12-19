# Run the Skydive WebRTC peer on a trusted exit

Use this optional transport when the local SOCKS5 UDP path cannot carry
WebRTC. The workstation keeps the sign-in, signaling, capture, encoding
and input decisions. The [exit peer](../skydive/pion/network_exit.go)
terminates WebRTC. **Its operator can see the shared screen, prompt,
events and SDP.** Choose an exit you trust with all of them.

The normal Go build stays on loopback. Only the `kmscua_exit` build can
bind a public socket. It runs for one session over SSH with the same
KSP1 setup and KSP2 preview protocol as the [local peer](live-session.md).
There is no persistent service or separate listening TCP port.

## Prerequisites

- Use a Linux exit with its public IPv4 assigned directly to an interface
  and UDP permitted for STUN and WebRTC. An address translated by NAT
  will fail verification. Choose a numeric, public IPv4 STUN endpoint.
- Use an existing SSH alias, an independently verified key in known_hosts
  and a key file that can authenticate in batch mode without an agent.
  Keep the alias configuration simple and trusted. OpenSSH still reads
  user and system configuration, including any executable hooks. Avoid
  `Match exec`, external host-key commands and custom routing hooks.
  The remote login shell must accept POSIX shell commands and keep
  stdout clean.
- The workstation needs OpenSSH, Ncat with `--proxy-dns remote`, awk
  and standard utilities in `/usr/bin`. The exit needs GNU coreutils.
  Prefer a dedicated unprivileged account. For an existing root login,
  the launcher requires `/usr/bin/setpriv` and drops to UID and GID
  65534 with supplementary groups and capabilities removed. The exit
  executable itself refuses UID 0.
- Provide a loopback SOCKS5 listener for SSH and a loopback mixed
  HTTP/SOCKS5 listener for signaling. They may be the same listener.
  Ensure the proxy routes SSH to the intended exit. The launcher forces
  Ncat over SOCKS5 with remote DNS, disables connection reuse and
  forwarding, and requires strict host-key checking. It has no direct
  fallback.

## Build and deploy

Run from the repository root. Use the release directory containing
`cua-skydive` if you use a custom Cargo target directory. The build
script targets Linux amd64 by default. Set `GOARCH=arm64` for an arm64 exit.

```sh
cargo build --release --locked --manifest-path skydive/Cargo.toml
bin=skydive/target/release
skydive/exit/build.sh "$bin"
```

If you copied the helper to `target/release` for the
[desktop controller](../README.md#optional-pion-peer), use that directory
as `bin` and run `skydive/exit/build.sh "$bin"` there as well.

Set the following values for your own installation. Replace the alias,
listener ports and both public addresses before running a check.

```sh
alias_name=my-exit
export KMSCUA_SKYDIVE_SSH_PROXY=127.0.0.1:1080
export KMSCUA_SKYDIVE_PROXY=127.0.0.1:1080
export KMSCUA_SKYDIVE_EXIT_IP='<public IPv4 assigned to the exit>'
export KMSCUA_SKYDIVE_STUN='<public STUN IPv4>:3478'
```

The explicit deployment command copies the sibling static binary through
the same forced SSH relay. It checks the received length before atomically
replacing `~/.local/libexec/kmscua/cua-pion-exit-v1` for an unprivileged
login or `/usr/local/libexec/kmscua/cua-pion-exit-v1` for root. Run it
again when the peer changes. To retire it, remove that one file on the
exit. Normal sessions never upload a binary.

```sh
"$bin/cua-pion-ssh" --deploy "$alias_name" "$KMSCUA_SKYDIVE_SSH_PROXY"
```

## Verify before sharing

```sh
"$bin/cua-skydive" --pion --exit "$alias_name" --check-proxy
```

This opens SSH and tests STUN without sign-in, signaling, a prompt or
screen frames. Before sending any UDP, the peer requires the configured
IPv4 on a local interface and binds to that exact address. The STUN
response must match the server, transaction, IP and ephemeral port.
The socket then becomes the Pion ICE socket. Rust checks the offered
address against the pin independently. STUN checks the mapping, while
SSH authenticates the exit. The check cannot establish that the exit
operator is trustworthy or that a full WebRTC session will succeed.

For an authorized hosted setup check that uses sign-in and waits for
`session.created` without sharing media, run the following command.

```sh
"$bin/cua-skydive" --pion --exit "$alias_name" --connect --check-connection
```

The exit accepts only public UDP/IPv4 answer candidates. Multicast DNS
is disabled. The launcher suppresses SSH diagnostics that could contain
addresses. On failure, verify the alias, known host key, batch identity,
proxy route, binary architecture, executable permissions, public address
and STUN reachability. The exit IP and STUN endpoint are arguments, so
users able to inspect processes may see them.

## Local tests

The launcher tests substitute a mock for SSH and syntax-check both
remote commands. The Go tests use loopback sockets for STUN.

```sh
python3 skydive/exit/test_launcher.py
(cd skydive/pion && go test ./... && go test -tags kmscua_exit ./...)
```
