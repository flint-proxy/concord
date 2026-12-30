The Concord core of this fork as one executable. It takes mihomo's command line (`-d`, `-f`, `-t`, `-v` and
`CLASH_HOME_DIR`), so a script that starts `mihomo` can start it instead, with the same `config.yaml`.

What the fork changes: [CHANGELOG.md](https://github.com/oviron/concord/blob/core-v@VERSION@/CHANGELOG.md).
Where Concord differs from mihomo: [docs/compatibility.md](https://github.com/oviron/concord/blob/core-v@VERSION@/docs/compatibility.md).

| File | For |
|---|---|
| `concord-linux-arm64-4k` | ARM64 routers (OpenWrt, Keenetic): kernels with 4 KiB pages |
| `concord-linux-arm64` | Other ARM64 Linux, any page size |
| `concord-linux-amd64` | x86-64 Linux |
| `concord-darwin-arm64`, `concord-darwin-amd64` | macOS 13 or later, not notarized |
| `concord-windows-amd64`, `concord-windows-arm64` | Windows, unsigned |

The Linux builds are static. Check a download against `SHA256SUMS`, or with
`gh attestation verify <file> -R oviron/concord`.
