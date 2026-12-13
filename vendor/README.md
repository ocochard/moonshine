# vendor/

Dependencies vendored for the FreeBSD `multimedia/moonshine` port.

## `inputtino` (git dependency)

The port pins both the sha256 and the compressed size of every distfile,
but GitHub's codeload endpoint gzips `git archive` output
nondeterministically. inputtino is the only git dependency left (pixelforge,
smithay and ash come from crates.io since upstream v0.17), so it is vendored
in-tree and referenced by path. It is Linux-only and never built on FreeBSD,
but Cargo still needs it to resolve the lockfile.

Verbatim snapshot of `games-on-whales/inputtino` at the rev pinned by
upstream's `Cargo.lock` (`d28ec79eb63324e68d73a7de22bcb5ff0a6f6bf8`), with
`[dev-dependencies]` stripped so they do not leak into `Cargo.lock`.
Re-vendor when upstream moves the pin.

## `tokio-enet` (patched crates.io dependency)

Vendored at published 0.1.1 with one change in `src/socket.rs`:
`EnetSocket::bind` calls `set_only_v6(false)` on the IPv6 branch.

Without it the socket inherits the system default for `IPV6_V6ONLY`,
which is dual-stack on Linux (`net.ipv6.bindv6only=0`) but IPv6-only on
FreeBSD (`net.inet6.ip6.v6only=1`). The control stream's bind lives inside
this crate and cannot be reached from `HostConfig`. On a wildcard `"::"`
bind under the FreeBSD default, an IPv4 client's control packets are
dropped, and since control carries the session keepalive the whole
session dies after 60 s.

Wired in through `[patch.crates-io]` in the workspace root. Drop it once
<https://github.com/hgaiser/tokio-enet/pull/4> lands in a release.

## `ferriscope` and `ferriscope-smithay` (patched crates.io dependencies)

Vendored at published 0.5.1 and 0.7.3+dc1d71f, wired in through
`[patch.crates-io]`. Both call `pidfd_open(2)`, which rustix only offers
on Linux, so neither builds on FreeBSD as published:

- `ferriscope-smithay` `src/xwayland/xserver.rs`: the Xwayland pidfd is
  `None` off Linux (it is optional already). Mainline Smithay has the
  same call.
- `ferriscope` `src/shell/schedule.rs`: `watch_child` does nothing off
  Linux, so the hosted child is polled, the fallback ferriscope already
  takes when `pidfd_open` fails.

Re-vendor when upstream moves either version, and drop each once the
fix lands upstream.
