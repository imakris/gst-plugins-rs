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
the available bandwidth. The first delay-based cut in a one-second window
keeps 85% of the current estimate if the sender used less than 85% of it
and the extra queueing delay fits within the pacer's 30 ms budget. The
controller estimates sender load over the same packets on the sender clock.
Recent loss, a binding loss limit, a growing queue beyond that budget or
continued overuse after another 100 ms of sent traffic retain the usual GCC
response. Delayed reports for the same short excursion cannot charge it twice.

After a limited cut, a full 100 ms of new packets within one packet group's
timing tolerance (5 ms) of the earlier baseline permits 5% recovery steps
toward the previous estimate. That opportunity ends after one second of
sender time, a 250 ms sender gap, loss or another cut. Silence alone cannot
raise the estimate. The independent loss controller and configured bitrate
limits still apply.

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
