# vendor/

Dependencies vendored for the FreeBSD `multimedia/moonshine` port.

## `ferriscope` and `ferriscope-smithay` (patched crates.io dependencies)

Vendored at published 0.6.3 and 0.7.3+dc1d71f, wired in through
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
