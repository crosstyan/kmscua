# Run the Skydive WebRTC peer on a trusted SSH exit (deprecated legacy fallback)

> **Deprecated legacy fallback:** Now that **native single-binary Rust
> `cua-skydive` (`webrtc 0.21` / `rtc 0.21`, without `--pion`)** connects
> reliably (`4/4` verified) over direct L3 TUN (`--netns-tun tun0` inside
> `caisson` / `cage-l3d` v2, currently closed-source; see
> [docs/skydive-linux.md](skydive-linux.md#connect-over-direct-cage-l3-tun-recommended)),
> **both** `--exit` (remote SSH exit peer: `cua-pion-ssh` /
> `cua-pion-exit-v1`) **and** `--pion` (local Go `cua-pion` helper) are
> deprecated legacy fallbacks.

Use this fallback only when a direct L3 TUN namespace is unavailable and a
local SOCKS5 UDP proxy cannot carry WebRTC. With `--exit`, the workstation
keeps sign-in, signaling, capture, encoding, and input decisions; the
[exit peer](../skydive/pion/network_exit.go) terminates WebRTC. **Its operator
can see the shared screen, prompt, events, and SDP.** Choose an exit you trust
with all of them.

The normal Go build stays on loopback. Only the `kmscua_exit` build can bind
a public socket. It runs for one session over SSH with the same KSP1 setup and
KSP2 preview protocol as the [local peer](live-session.md). There is no
persistent service or separate listening TCP port.

## Prerequisites

- Use a Linux exit with its public IPv4 assigned directly to an interface and
  UDP permitted for STUN and WebRTC. An address translated by NAT will fail
  verification. Choose a numeric, public IPv4 STUN endpoint.
- Use an existing SSH alias, an independently verified key in `known_hosts`,
  and a key file that can authenticate in batch mode without an agent. Keep
  the alias configuration simple and trusted. Avoid `Match exec`, external
  host-key commands, and custom routing hooks. The remote login shell must
  accept POSIX shell commands and keep stdout clean.
- The workstation needs OpenSSH, Ncat with `--proxy-dns remote`, `awk`, and
  standard utilities in `/usr/bin`. The exit needs GNU coreutils. Prefer a
  dedicated unprivileged account. For an existing root login, the launcher
  requires `/usr/bin/setpriv` and drops to UID/GID 65534 with supplementary
  groups and capabilities removed. The exit executable itself refuses UID 0.
- Provide a loopback SOCKS5 listener for SSH and a loopback mixed HTTP/SOCKS5
  listener for signaling. They may be the same listener. Ensure the proxy
  routes SSH to the intended exit. The launcher forces Ncat over SOCKS5 with
  remote DNS, disables connection reuse and forwarding, and requires strict
  host-key checking with no direct fallback.

## Build and deploy

For a system install, `KMSCUA_PION=1 packaging/install.sh` builds and installs
`cua-skydive`, `cua-pion`, `cua-pion-ssh`, and `cua-pion-exit-v1` into
`/usr/local/libexec/kmscua/` (resolved automatically via `KMSCUA_LIBEXEC_DIR`
→ sibling → `/usr/local/libexec/kmscua/` → `/usr/libexec/kmscua/`).

For an in-tree build from the repository root (set `GOARCH=arm64` for an
arm64 exit):

```sh
cargo build --release --locked --manifest-path skydive/Cargo.toml
cp skydive/target/release/cua-skydive target/release/
skydive/exit/build.sh target/release
```

Set the following values for your installation before deploying or checking
(use `/usr/local/libexec/kmscua` as `libexec` for a system install, or
`target/release` for an in-tree build):

```sh
libexec=/usr/local/libexec/kmscua
alias_name=my-exit
export KMSCUA_SKYDIVE_SSH_PROXY=127.0.0.1:1080
export KMSCUA_SKYDIVE_PROXY=127.0.0.1:1080
export KMSCUA_SKYDIVE_EXIT_IP='<public IPv4 assigned to the exit>'
export KMSCUA_SKYDIVE_STUN='<public STUN IPv4>:3478'
```

The explicit deployment command copies `cua-pion-exit-v1` through the same
forced SSH relay. It checks the received length before atomically replacing
`~/.local/libexec/kmscua/cua-pion-exit-v1` for an unprivileged login or
`/usr/local/libexec/kmscua/cua-pion-exit-v1` for root. Run it again when the
peer changes. To retire it, remove that one file on the exit. Normal sessions
never upload a binary.

```sh
"$libexec/cua-pion-ssh" --deploy "$alias_name" "$KMSCUA_SKYDIVE_SSH_PROXY"
```

## Verify before sharing

```sh
"$libexec/cua-skydive" --pion --exit "$alias_name" --check-proxy
```

This opens SSH and tests STUN without sign-in, signaling, a prompt, or screen
frames. Before sending any UDP, the peer requires the configured IPv4 on a
local interface and binds to that exact address. The STUN response must match
the server, transaction, IP, and ephemeral port. Rust checks the offered
address against the pin independently.

For an authorized hosted setup check that uses sign-in and waits for
`session.created` without sharing media:

```sh
"$libexec/cua-skydive" --pion --exit "$alias_name" --connect --check-connection
```

The exit accepts only public UDP/IPv4 answer candidates; mDNS is disabled.
The launcher suppresses SSH diagnostics that could contain addresses. The exit
IP and STUN endpoint are arguments, so users able to inspect processes may see
them.

## Local tests

The launcher tests substitute a mock for SSH and syntax-check both remote
commands. The Go tests use loopback sockets for STUN.

```sh
python3 skydive/exit/test_launcher.py
(cd skydive/pion && go test ./... && go test -tags kmscua_exit ./...)
```
