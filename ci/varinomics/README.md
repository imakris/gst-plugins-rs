# Varinomics RTP component releases

The `vnm-gcc` branch keeps a line estimate for desktop pictures in the ordinary
upstream GCC module. GitHub Actions builds only `gst-plugin-rtp`; the result is
the normal `gstrsrtp` plugin and `rtpgccbwe` element. Application builds download
the binary release and do not run Cargo or compile this fork.

`component.json` pins the upstream baseline, component version, Rust toolchain
and Windows SDK. The producer uses the existing workspace `Cargo.lock` without
updating it. Windows x64 targets the MSVC GStreamer runtime shared by the MSVC
and LLVM-MinGW application editions. Linux x64 targets Ubuntu 24.04, glibc 2.39
and distribution GStreamer 1.24 or newer. It is not a musl build.

## The estimate of the line

GCC derives its value from continuous traffic. A desktop sends little or nothing
for seconds and then a large picture, so the value here is measured on the
packets of each picture (`net/rtp/src/gcc/imp/line.rs`).

- **Proof.** The first ten packets of a picture leave without a gap. What they
  carried is their bytes after the first packet divided by the longest of three
  times: first to last departure, first to last arrival, and first departure to
  last arrival without the shortest transit of the last 10 s. The variation of
  the transit is added to the time. A report raises the value to that figure at
  once, to at most 1.5 times what the whole picture carried. A picture that
  proves less changes nothing.
- **Without proof** the value climbs 8% a second while at least 85% of it is
  really being sent and no queue grows. It never climbs past 1.5 times what
  arrived. Otherwise it holds.
- **Down.** GCC's delay detector is unchanged. When it reports a growing queue on
  a busy line, the value falls to 85% of what arrived in the newest 100 ms. When
  the line was not busy, it falls by 15%. Only traffic that left after a cut can
  cause the next one. Loss above 10% acts as in GCC.
- **No report** for four round trips and the time of two packets: the value is
  halved. Silence of the sender changes nothing.
- **Opening.** Nothing is known about a new line and `estimated-bitrate` is 0.
  Ten packets leave, and the rest waits for their report or for one second, then
  two, then four. The receiver reports when a picture ends, so a first picture of
  more than ten packets leaves to its end. Setting `estimated-bitrate` to 0 opens
  the line again after the connection moved to another pair of addresses.
- **Pacing.** The first ten packets of a picture leave at once and the rest at the
  value. With `paced-by-transport`, for TCP, the whole picture leaves at once.
  `waiting-bytes` tells how much has not left yet.

The element has no limits of its own. `min-bitrate` and `max-bitrate` are gone;
the application limits its encoder. `webrtcsink` in this tree still sets them, so it
does not work with this element. We do not build it.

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

Each producer job builds the patched package and the unmodified upstream RTP
package against the same SDK. It runs the unit tests of the estimator, where made-up
lines answer the element's packets in made-up time, and the native fixture, which
reads the plugin's public interface: opening, proof, sparse traffic, congestion,
loss and pacing. Feedback timestamps are synthetic; this is not a
physical-network, capture or encoder measurement.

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
