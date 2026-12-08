# Scratch SMB qualification (Linux only)

The top-level test files overlay the upstream `smb_test` package at [`ce72e961596683991f54f9c452d5b569e56441bd`](https://github.com/go-filesystems/smb/tree/ce72e961596683991f54f9c452d5b569e56441bd). No Go module, runtime dependency, or SMB server was added to the Pithos distribution. Do not run these against a checkout or mount them on the host. The generated three-name backend only exists for the test.

To reproduce in a disposable Linux environment with Go 1.27.4, copy the three top-level `*_test.go` files into a fresh copy of the exact upstream revision. In that copy run:

```sh
GOTOOLCHAIN=local GOWORK=off go test -mod=readonly -run '^TestPithos(ScratchExchange|CloseIsNotDrain|RevokeWaitsForAcceptedWrite)$' -count=5 -timeout=90s -v .
```

This opens a random container-local loopback port, not a host listener. The client comes from the same package as the server. `TestPithosCloseIsNotDrain` is a characterization: passing means that a write already in progress **can finish after `Server.Close()` returns**, not that closing the server is safe evidence for view reuse. `TestPithosRevokeWaitsForAcceptedWrite` wraps the synchronous whole-file backend: a write accepted before revocation must return before the drain signal closes. Later callbacks cannot call any of its five mutation methods. This does not certify success after a backing error, data durability, or settlement after process loss. These tests do not check Mac kernel caching or Docker attachment. No separate software install is proposed for product users.

`applemode/mode_test.go` is a separate, encoder-only control for [macos-fuse-t/go-smb2 at 277a930](https://github.com/macos-fuse-t/go-smb2/tree/277a9300411249a881a05f7a910f5a83ae3395f2). In a disposable copy of that revision, place the test in `server/`, then run `go test -mod=mod ./server -run '^TestPithosAppleModeField$' -v`. Upstream did not include `go.sum`; this resolves dependencies in the disposable copy. No listener or share is created. This verifies bytes for two modes after assuming Apple extensions were negotiated, **not** actual Mac negotiation, chmod, or permission to ship that server.
