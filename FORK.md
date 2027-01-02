# flint-proxy/concord

Fork of [concord-net/concord](https://github.com/concord-net/concord), a proxy core written in Rust that reads
mihomo's configuration. Upstream takes no pull requests, so what our clients and routers need on top of it lives here:
one branch, `main`, which merges upstream as it moves and is never rewritten, and one line of releases.

It is the counterpart of [flint-proxy/mihomo](https://github.com/flint-proxy/mihomo): either core runs the same `config.yaml`.

| Uses it | How |
|---|---|
| [XKeen](https://github.com/flint-proxy/XKeen) on Keenetic, [Nikki](https://github.com/flint-proxy/OpenWrt-nikki) on OpenWrt | The Linux executable in place of `mihomo` |
| [Flint](https://github.com/flint-proxy/flint) for macOS, Windows and Linux | The core as a process of its own |
| [Flint for Android](https://github.com/flint-proxy/flint-android) | [libconcord-android](https://github.com/flint-proxy/libconcord-android), an `.aar` built from a release of this repository |

## What the fork changes

**In place of mihomo**

- mihomo's command line: `-d`, `-f`, `-t`, `-v`, `CLASH_HOME_DIR`, `CLASH_CONFIG_FILE`. The profile is run where it is
  and never rewritten. See [In Place Of mihomo](docs/usage.md#in-place-of-mihomo).
- `external-ui-url`: an empty `external-ui` is filled with a dashboard, and `POST /upgrade/ui` updates it.
- `GeoIP.dat` with `geodata-mode: true`, for lists that exist only in that format.
- A first profile that cannot run ends the process, so the firewall rules around it are taken back.
- Builds for 32-bit ARM and little-endian MIPS routers. Big-endian MIPS has none: BoringSSL does not support it.

**Like the browsers and servers of today**

- With REALITY, the `firefox` fingerprint is Firefox 158 and `chrome155` is Chrome 155. Over plain TLS Concord sends
  fingerprints of Chrome only.
- `reality-opts.client-version`, which Xray-core servers with `minClientVer` or `maxClientVer` check. Without it Concord
  names 26.12.31, where mihomo names 1.8.2 and such a server refuses it.
- XHTTP keeps the query of `path` as written, upper-cases `uplink-http-method`, takes Xray's defaults for padding and
  drops expired connections from reuse. The record size of VLESS Encryption is Xray's.
- The HTTP/2 of an XHTTP node is Chrome's: settings, windows, header order and how seldom it confirms what it has read.

**Groups and connections**

- A node that fails slowly is left sooner: two failed dials in a row start a health check, and UDP failures count in
  every group. flint-proxy/mihomo does the same.
- While a server of a gRPC or XHTTP node fails, its connections share one dial and its failure, and after a refusal the
  next dial waits for a pause of up to a second.
- Closing all connections no longer answers a client whose dial finishes at that moment.

**For an app that embeds the core**

- `profile.inspect`, `delay.run`, `config.fence` with `generation`, and an update of the geo databases in use that
  answers how each ended.

[CHANGELOG.md](CHANGELOG.md) has the details under Unreleased, together with what upstream changed since its release.

## Versions

A release is tagged `v<upstream>-flint.<n>`, for example `v0.1.1-flint.4`: the upstream version it is made from, then
the number of our build on it. `n` starts again at 1 on a new upstream version. `concord --version` prints it.

A tag runs `.github/workflows/flint-release.yaml`, which publishes the executable for Linux, macOS and Windows, named as
mihomo names its own, with `SHA256SUMS` and a build attestation:

```sh
gh attestation verify concord-linux-arm64-4k-<tag>.gz -R flint-proxy/concord
```

Releases up to `v0.1.1-flint.5` were built before the repository moved here from `oviron`: for them, give
`--owner oviron` in place of `-R flint-proxy/concord`.

Releases up to `v0.1.1-flint.3` hold the Android library, which now has a repository of its own. They stay where they
are, since released apps download from them. Upstream's own `release.yaml` does not run in a fork.

## Following upstream

Merge upstream's `main` into a branch, keep the changes above, and let CI pass on every platform before it lands. A
change that upstream takes or does better is dropped here together with its line in this file.
