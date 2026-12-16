# Varinomics RTP component releases

The `vnm-gcc` branch keeps the desktop idle-feedback correction in the ordinary
upstream GCC module. GitHub Actions builds only `gst-plugin-rtp`; the result is
the normal `gstrsrtp` plugin and `rtpgccbwe` element. Application builds download
the binary release and do not run Cargo or compile this fork.

`component.json` pins the upstream baseline, component version, Rust toolchain
and Windows SDK. The producer uses the existing workspace `Cargo.lock` without
updating it. Windows x64 targets the MSVC GStreamer runtime shared by the MSVC
and LLVM-MinGW application editions. Linux x64 targets Ubuntu 24.04, glibc 2.39
and distribution GStreamer 1.24 or newer. It is not a musl build.

## Congestion control in 0.15.4-vnm.2

When a desktop sends little data, its received bitrate can be far below
the available bandwidth. The controller measures the same packets against
the sender clock to estimate how much of the budget was used. If the sender
used less than 85% and extra queueing delay fits within the pacer's 30 ms
budget, each fresh delay-based cut keeps 85% of the current estimate. Further
limited cuts require 100 ms of new sender observations. GCC responds normally
to recent loss, a binding loss limit or queue growth beyond the pacer budget.

After a limited cut, a full 100 ms of new packets within one packet group's
timing tolerance (5 ms) of the earlier baseline permits 5% recovery steps
toward the previous estimate. That opportunity ends one second after the
first limited cut, on a 250 ms sender gap, loss or an ordinary cut. Silence
alone cannot raise the estimate. The independent loss controller and
configured bitrate limits still apply.

## Full delay cuts in 0.15.4-vnm.4

A queue beyond 30 ms still triggers the full cut on overuse. When a busy
sender encounters a sharp slowdown, the one-second average can include
traffic delivered before the change. GCC can lower the target to 85% of
recent delivery if at least 100 ms of ordered receiver feedback shows
more than 30 ms of queue growth at both the completed group and its closing
packet. This requires a sender using at least 85% of its estimate.

After a deep cut during light use or a measured service drop, GCC can
probe toward the previous estimate in steps of up to 5%. Each step needs
fresh, loss-free traffic over at least 100 ms on both clocks, at least
85% utilization on each, normal delay classification and packets within
5 ms of the earlier minimum delay. After a measured service drop, delivery
must first exceed that measured rate by at least 5%.

A 250 ms sender gap discards the packet history. The earlier bounds can
still limit a probe, but only new traffic can earn it. Loss and explicit
estimator or rate resets cancel the opportunity. The controller cannot
predict a sudden capacity drop before receiver feedback arrives.

## Build and publish

Pushes to `vnm-gcc` build and test both targets. Run the **Varinomics RTP plugin**
workflow on that branch with `publish=true` to publish a coherent release after
both targets pass. Increment the component version before changing a published
component. The publisher does not overwrite existing release assets. A failed
upload can leave an unpublished draft for inspection and removal before retry.

The release contains the two binary archives, `release.json`, `SHA256SUMS`, and
the matching source archive made with `git archive` from the exact fork commit.
Each binary archive contains `component.json`, the plugin under
`lib/gstreamer-1.0`, `THIRD_PARTY_NOTICES.txt` and `LICENSE-MPL-2.0`. The notices
retain the actual production Cargo dependency notices and the selected Rust
distribution's standard-library notices. Shared GStreamer/GLib runtime
libraries continue to come from the application's SDK or the distribution.

The consumer pins archive URLs and SHA-256 values from `release.json`; it also
checks the contained source identity, module hash and actual plugin version.
The component version is independent of the application's version. Rebuilding
the application reuses the downloaded component.

## Qualification

Each producer job builds the unmodified upstream RTP package and the patched
package against the same SDK. It runs the GCC unit regressions and the native
TWCC/pacer fixture: the stock package must reproduce the low budget, while the
patched package must preserve its budget through sparse healthy feedback and
still react to fresh congestion and loss. Feedback timestamps are synthetic;
this is not a physical-network, capture or encoder measurement.

The job seeds a plugin registry with the stock package, then verifies discovery
of the patched package through the application-local plugin path. It repeats
discovery from an installed directory with Cargo removed from PATH. On Linux
this checks coexistence with a stock plugin/registry without replacing system
files. Both application launch and availability probes must select the packaged
plugin path before GStreamer initialization.

For focused development checks with the pinned Rust compiler and native SDK:

```sh
python ci/varinomics/release.py verify --target linux-x86_64 --work /tmp/rtp-check
```

Windows also supplies `--sdk <GStreamer-SDK>`, in an MSVC developer environment.
`verify` allows an edited source tree and produces no release package. Production
`source` and `build` commands require committed, unchanged sources. The matching
`rust-docs` component is required for release notice collection.
