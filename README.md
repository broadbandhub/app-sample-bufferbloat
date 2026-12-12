# app-sample-bufferbloat

A sample app from [cpecontainers](https://github.com/cpecontainers): it
measures latency while the line is loaded.

A test times round trips to a server three times: with the line idle,
while several streams download from the server, and while they upload
to it. The difference between idle and loaded is the latency the line
adds when it is busy. That is what a subscriber notices as a call
breaking up while someone else in the home uploads, and a speed test
does not show it.

It is built from the
[cpecontainers app template](https://github.com/cpecontainers/app-template).

## A test loads the line. Read this first.

Unlike a probe, this app moves real traffic and fills the line for
seconds at a time. So:

- **There is no default server.** It tests against the URLs it is
  given, and without one it exits. Point it at a server the ISP runs.
- **It tests rarely:** once a day by default, and never more often than
  every five minutes.
- **Gateways do not test together.** Each waits a random time before
  its first test and moves every later one by up to a tenth of the
  interval.
- **Each load has a byte cap,** 250 MB by default. A load that reaches
  it stops, and the report says `capped`.

A fleet of these still adds up. A hundred thousand gateways at the
defaults is, at the cap, 50 TB a day through the test servers.

## Settings

Environment variables, set at install.

| Variable | Sets | Default |
|---|---|---|
| `BUFFERBLOAT_DOWNLOAD_URL` | `http://` URL of a large or endless download. Required. Round trips are timed to its host and port | none |
| `BUFFERBLOAT_UPLOAD_URL` | `http://` URL that accepts a chunked POST and discards it. Unset, there is no upload phase | none |
| `BUFFERBLOAT_DURATION_SECONDS` | Length of each load, 2 to 30 | 10 |
| `BUFFERBLOAT_STREAMS` | Parallel streams, 1 to 8 | 4 |
| `BUFFERBLOAT_INTERVAL_SECONDS` | Time between tests, 300 or more | 86400 |
| `BUFFERBLOAT_START_JITTER_SECONDS` | The first test waits a random time up to this, 0 to 3600 | 300 |
| `BUFFERBLOAT_MAX_MEGABYTES` | Byte cap for each load | 250 |
| `BUFFERBLOAT_RESOLVER` | Resolver address | first `nameserver` in `/etc/resolv.conf`, or else the default gateway |
| `BUFFERBLOAT_COLLECTOR_URL` | `http://` URL each test's report is posted to. A `user:password@` in it is sent as HTTP Basic, as it is in the test URLs | none |

## The test server

Any HTTP server that can do two things: send a body that lasts the
test, and accept a POST with `Transfer-Encoding: chunked` and throw it
away. A download that ends early is fetched again. It should sit where
the ISP wants the line measured to, usually just past the access
network, with more capacity than the fastest line.

## Output

One line a test, on stdout and to the collector. This one is from a
link shaped to 8 Mbit/s down and 2 Mbit/s up with a 300 ms queue in each
direction:

```json
{"app":"bufferbloat","version":"0.1.0","time":1796954063,"server":"192.0.2.10","streams":4,"latency_method":"tcp-connect","idle":{"sent":30,"received":30,"min_us":58,"median_us":83,"p95_us":132,"max_us":148},"download":{"bytes":11477408,"seconds":12.2,"capped":false,"bits_per_second":7530180,"latency":{"sent":56,"received":56,"min_us":72,"median_us":185544,"p95_us":274103,"max_us":283177},"error":null},"upload":{"bytes":2977873,"seconds":12.7,"capped":false,"bits_per_second":1870036,"latency":{"sent":53,"received":53,"min_us":76,"median_us":243314,"p95_us":299591,"max_us":309944},"error":null},"added_latency_us":{"download":185461,"upload":243231}}
```

- `added_latency_us` is the loaded median round trip less the idle
  one: here 185 ms down and 243 ms up, on a link whose idle round trip
  is under a millisecond.
- Round trips are in microseconds. A phase with no answer reports
  `null`, never zero, and so does `added_latency_us` when either side
  of it is missing or the load moved nothing.
- A round trip is a TCP connect to the test server, five a second. It
  needs no privilege, and it queues behind the load like any packet.
- `bits_per_second` is what the load reached. For an upload, bytes the
  far end had not acknowledged when the load stopped are left out.

## Reading the numbers

- **It measures from where the container sits.** On most gateways that
  is behind the gateway's own NAT, on a bridge, so the gateway's
  forwarding is part of the path.
- **The gateway's CPU can be the limit.** On a fast line a small
  gateway may not source or sink the line's full rate from a container.
  Then the line is not saturated, and little added latency means only
  that the test did not load it. Compare `bits_per_second` with the
  line's rate before trusting a good result.
- **Hardware acceleration is not disabled** and nothing here tries to.

## Install

On prplOS:

```
Device.SoftwareModules.InstallDU(
  URL="docker://ghcr.io/cpecontainers/app-sample-bufferbloat:<version>-amd64",
  UUID="<a version 5 UUID>",
  ExecutionEnvRef="generic",
  NetworkConfig={AccessInterfaces=[{Reference="Lan"},{Reference="Wan"}]},
  EnvVariable=[{Key="BUFFERBLOAT_DOWNLOAD_URL",Value="http://<server>/down"},
               {Key="BUFFERBLOAT_UPLOAD_URL",Value="http://<server>/up"},
               {Key="BUFFERBLOAT_COLLECTOR_URL",Value="http://<collector>/reports"}])
```

The tag names the gateway's architecture. A release's plain tag,
`<version>`, is a multi-architecture image, which prplOS 5.2.1 cannot
pull; `<version>-amd64`, `<version>-arm64` and `<version>-armv7` each
name one architecture's image by itself.

What other firmware needs is in the template's
[gateway notes](https://github.com/cpecontainers/app-template/blob/main/docs/gateways.md).

## Footprint

| | |
|---|---|
| Binary, armv7 | 442 KB |
| Binary, aarch64 | 426 KB |
| Binary, x86_64 and the image | 459 KB |
| Resident memory at its peak, running on prplOS 5.2.1 | 436 KB |
| Threads during a load | one per stream, one sampling, one waiting |
| Writes to storage | none |

Each stream reads or writes through one 16 KB buffer, and nothing
received is kept. CI fails a binary over 1 MB.

## Where it has run

- **A shaped link between two containers,** which is where the output
  above comes from. With no shaping the added latency was 10
  microseconds; with a 300 ms queue it was 141 to 243 ms, and the rates
  reported were 7.5 of 8 Mbit/s down and 1.7 to 1.9 of 2 Mbit/s up.
  This shows the measurement is right, not that a gateway runs it.
- **prplOS 5.2.1, emulated,** in the
  [cpe-labs](https://github.com/ispx-limited/cpe-labs) harness: it
  installed, downloaded, uploaded and posted its report. The emulated
  link has no queue, so both loads hit the byte cap in under a second
  and the figures mean nothing. `compatibility.yaml` has the record.

It has not been run on a real line or on hardware.

## Build

```bash
BUFFERBLOAT_DOWNLOAD_URL=http://192.0.2.10/down cargo run -- --once   # one test now, then exit
docker build --target binaries -o out .                               # static binaries per architecture
```

## Releases

Each release publishes static binaries for armv7, aarch64 and x86_64
with `SHA256SUMS` and a build provenance attestation each, and an image
for the same architectures at
`ghcr.io/cpecontainers/app-sample-bufferbloat:<version>`, signed with
cosign's keyless signing. `image.txt` on the release gives the image by
digest.

Each architecture's image is also tagged by itself, `<version>-amd64`,
`<version>-arm64` and `<version>-armv7`, for gateways whose puller
cannot read a multi-architecture image. `images-by-architecture.txt` on
the release lists them by digest, and each is signed.

## Limitations

- Releases before 0.2.0 were signed when the organisation was named
  broadbandhub. To verify one, give
  `https://github.com/broadbandhub/app-sample-bufferbloat/` as the certificate identity.
- `http://` only: no TLS library is linked, so credentials in a URL
  cross the network in the clear.
- A test server given by name is looked up over IPv4.
- It runs on a schedule and cannot be started on demand: there is no
  USP command. Settings are read at start.
- No ICMP. Round trips are TCP connects, which include the server's
  accept.
- It does not know the line's rate, so it cannot say whether it
  saturated the line.
