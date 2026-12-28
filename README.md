# lamco-rdp-tools

A toolkit of small, focused RDP utilities built on the
[IronRDP](https://github.com/Devolutions/IronRDP) protocol stack. It ships two
standalone binaries that are built, documented, and operated the same way:

- **`rdpsee`** *(observe)* inspects a server and reports on it, and never drives
  it: a connectionless pre-auth security scan (multi-target and CIDR), TLS
  certificate inspection, a JA4-style server fingerprint, a negotiated
  capability report, and a recon screenshot.
- **`rdpdo`** *(act)* drives an authenticated session: keyboard and mouse input,
  screen capture, visual matching, clipboard and file transfer, audio capture,
  display control, provisioning, calibration, session record/replay, and
  scripting. It is the headless RDP automation CLI that RDP never had, in the
  spirit of `vncdotool` but much expanded.

Neither tool needs a guest-side agent: both drive a standard RDP server over the
wire. **Website:** <https://lamco.ai/products/lamco-rdp-tools/>

## Tools

| Binary | Role | One line |
|---|---|---|
| `rdpsee` | observe | Inspect a server: scan, certificate, fingerprint, report, screenshot |
| `rdpdo` | act | Drive a session: input, capture, match, script, record |

Each is a single standalone binary. Both share one IronRDP connection core and
one help and flag style, accept the same connection flags (`-s/--server`,
`-u/--user`, `-p/--password`, `--no-nla`, `--no-auth`, `--timeout`,
`--width`/`--height`, `--verbose`), and honor `--json` on every reporting
command. Run `<tool> --help` for global flags and `<tool> help <command>` for
any command's full detail.

**Passwords.** Give one as `-p env:VARIABLE`, from an exported variable, or `-p file:PATH`.
Written out on the command line it shows in the process list, and the tools warn about it.

**Server certificates.** RDP servers mostly sign their own certificate, so rdpdo and
rdpsee treat them as SSH treats host keys. The first time you connect to a server, its
certificate is remembered and a note says so. From then on the server has to show the
same one, and prove that it holds the key to it, before a password is sent. If the
certificate has changed, the connection is refused.

| Option | Use |
|---|---|
| `--accept-changed-cert` | Once, after the server was installed again or got a new certificate |
| `--cert-sha256 <hex>` | Require this fingerprint, as `rdpsee cert` prints it (colons and case don't matter) |
| `--verify-cert` | Require a chain that verifies against the system trust roots and matches the host name |
| `--no-cert-check` | Check nothing, for test servers that are replaced all the time. Anyone in between can then read the password |

`RDPDO_NO_CERT_CHECK=1` does what `--no-cert-check` does, for scripts.
`RDPDO_KNOWN_CERTIFICATES=FILE` names another file than `rdpdo/known_certificates` in your
configuration directory, for example one that a CI job brings along. `RDPDO_NO_CERT_WARNING=1`
hides the notes. The checks apply to commands that open a session, not to `rdpsee cert`,
`id` or `scan`, which only inspect.

### rdpsee (observe)

Inspect an RDP server without driving it. **Model:** one action per invocation,
`rdpsee <command> [target]`, across three observation tiers.

| Command | Tier | What it does |
|---|---|---|
| `scan` | connectionless | Pre-auth security posture for one or many targets (host, `host:port`, IPv4 CIDR), probed concurrently. Reports the selected security protocol, NLA requirement, and pre-auth capability flags. `--ci`/`--expect` gate in CI. |
| `cert` | TLS, no auth | Server certificate: subject, issuer, validity, algorithms, SANs, SHA-256 |
| `id` | TLS, no auth | Stable JA4-style server fingerprint plus the certificate SHA-256 |
| `report` | session | Negotiated capabilities: security, desktop size, color depth, EGFX tier, advertised codecs, compression, joined channels |
| `shot` | session | Recon screenshot (PNG); login screen without credentials, desktop with them |

```bash
rdpsee -s host scan                       # pre-auth posture
rdpsee scan 10.0.0.0/24 --ci --expect tls,nla
rdpsee -s host cert                       # TLS certificate
rdpsee -s host id                         # server fingerprint
rdpsee -s host report                     # negotiated capabilities
rdpsee -s host -u user -p env:RDP_PASSWORD shot d.png # post-login screenshot
```

### rdpdo (act)

Drive an authenticated RDP session. **Model:** a chain of commands in one
invocation, run in order against one persistent connection,
`rdpdo -s host <cmd> <cmd> ...`.

| Category | Commands |
|---|---|
| Input | type, utype, key, click, doubleclick, drag, scroll, type-password, mouse-hide |
| Capture | capture (full/region/stdout), rcapture, timelapse |
| Visual matching | expect, waitfor, expectclick, rexpect, repeat-key, measure, diff, compare-pictures |
| Stability | wait-still, wait-change |
| Clipboard | set/get-clipboard, clipboard-send-file, clipboard-recv-file |
| Display | resize, monitor |
| Audio | audio-capture, audio-assert-playing, audio-verify |
| Pixel | pixel, assert-pixel, wait-pixel, checksum, find-color |
| Provisioning | accept-portal, unlock, login, boot-sequence |
| Calibration | calibrate (click-grid profile generation) |
| Scripting | run, play, convert, retry, soft |
| Baseline | baseline update/list/check |
| Info | info, perf, codec-info, status, watch, help |

```bash
rdpdo -s host type "hello" key enter pause 2 capture /tmp/out.png
rdpdo -s host -u user -p env:RDP_PASSWORD login user pass expect /tmp/desktop.png
rdpdo -s host --junit results.xml expect /tmp/app.png 0.95 30
rdpdo -s host --record /tmp/session.rdpdo run ./setup.rdpdo-script
```

It speaks EGFX (RemoteFX, RemoteFX Progressive, and H.264/AVC420 decode when
OpenH264 is present),
writes `--json` output for matching, pixel, and report commands, and can emit a
JUnit XML report for CI.

`rdpdo` exits `0` when every command succeeded, `1` when a command failed, the
connection failed, the server disconnected with commands still to run or
`--timeout` elapsed, `2` when a global flag couldn't be parsed, and `3` when the
chain ran to the end but a command marked `soft` failed. A command that reads
the screen fails, rather than read a blank framebuffer, when no screen content
has arrived for it. See [exit codes](docs/reference/exit-codes.md).

## Quick start

```bash
# Inspect a server (no login)
rdpsee -s 192.168.1.10 scan
rdpsee -s 192.168.1.10 report

# Drive a session
rdpdo -s 192.168.1.10 -u user -p env:RDP_PASSWORD type "hello" key enter capture /tmp/out.png
```

## Installation

Download a signed release binary from the
[releases page](https://github.com/lamco-admin/lamco-rdp-tools/releases), or
build from source:

```bash
git clone https://github.com/lamco-admin/lamco-rdp-tools.git
cd lamco-rdp-tools
cargo build --release
# binaries: target/release/rdpsee and target/release/rdpdo
```

### Windows

The release includes `rdpsee.exe` and `rdpdo.exe`, built for
`x86_64-pc-windows-msvc` and statically linked, so each runs as a single file
with no Visual C++ redistributable required. Unzip them and run from a terminal.
For H.264 decode, place `openh264.dll` next to the `.exe` (or point
`OPENH264_LIBRARY_PATH` at it); without it, other codecs still decode. The
binaries are not yet Authenticode-signed, so Windows SmartScreen shows a one-time
warning on first run. Configuration (profiles, calibration) lives under
`%APPDATA%\rdpdo\`.

### macOS

The release includes `rdpsee` and `rdpdo` for Apple Silicon
(`aarch64-apple-darwin`). They aren't signed with an Apple certificate, so macOS
refuses to open a copy you downloaded with a browser. Check the archive's GPG
signature first, unpack it, then clear the quarantine flag:

```bash
xattr -d com.apple.quarantine rdpsee rdpdo
```

Intel Macs aren't tested; build from source there. For H.264 decode, install
OpenH264 with Homebrew:

```bash
brew install openh264
```

The tools look for `/opt/homebrew/lib/libopenh264.dylib`. If it is installed
elsewhere, set `OPENH264_LIBRARY_PATH` to the full path. Configuration (profiles,
calibration, baselines) lives under `~/.config/rdpdo/`, the same as on Linux.

## Requirements

- Rust 1.94+ and edition 2024 (to build from source)
- A reachable RDP target (the tools are clients; they do not host a server)
- **Optional:** the OpenH264 shared library for H.264/AVC420 decode in
  `rdpsee shot` and `rdpdo` capture (`libopenh264.so` on Linux,
  `libopenh264.dylib` on macOS, `openh264.dll` on Windows). It is loaded at
  runtime; the tools look next to the executable, then in the system locations, or
  wherever `OPENH264_LIBRARY_PATH` points. Without it, the tools don't offer H.264
  to the server, so it sends another codec (RemoteFX Progressive, RemoteFX, planar
  or uncompressed), which still decodes. `rdpdo` refuses a capture, rather than
  saving it blank, while nothing has decoded yet.

## Documentation

- **Website:** <https://lamco.ai/products/lamco-rdp-tools/>
- **Guides and reference:** [`docs/`](docs/README.md) — a getting-started
  tutorial, task-oriented how-to guides, use cases, concept explanations, and
  JSON/exit-code reference
- **Releases:** <https://github.com/lamco-admin/lamco-rdp-tools/releases> (signed binaries)
- **Repository:** <https://github.com/lamco-admin/lamco-rdp-tools>
- Man pages: `man rdpsee`, `man rdpdo`

## Related

- [lamco-rdp-server](https://lamco.ai/products/lamco-rdp-server/) — the Lamco RDP
  server. `rdpsee` and `rdpdo` are used to inspect and test it, but both work
  against any standards-compliant RDP server.

## About

lamco-rdp-tools is developed by **Lamco Development LLC**
(<https://lamco.ai/about/>) and is licensed under **MIT OR Apache-2.0**.
