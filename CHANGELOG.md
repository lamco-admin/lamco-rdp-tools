# Changelog

All notable changes to lamco-rdp-tools are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/), and the project follows
[Semantic Versioning](https://semver.org/). Versions tag the toolkit as a whole;
both binaries (`rdpsee`, `rdpdo`) ship together.

## [Unreleased]

## [1.7.1] (2026-12-29)

This release fixes a crash in `rdpdo`.

### Fixed

- `rdpdo` no longer crashes on a text of more than 30 bytes, such as one for `type`, when its 30th byte is inside an accented letter, an emoji or another character of several bytes.

### Changed

- The libraries are updated to their latest compatible versions.

## [1.7.0] (2026-12-28)

This release closes a gap in how the tools check a server's certificate, and checks it by default. It also decodes full-color H.264 and can measure, frame by frame, how close the decoded picture is to what the server sent.

**Before you update scripts:** `rdpdo` and `rdpsee` now refuse a server whose certificate has changed since the last connection. If your scripts talk to machines that are installed again and again, give them `RDPDO_NO_CERT_CHECK=1`, or use `--accept-changed-cert` once after each installation.

### Security

- **`rdpdo` and `rdpsee` check the server's certificate by default.** The certificate of the first connection to a server is remembered, and a later connection is refused before the password is sent if the server shows another one. `--accept-changed-cert` accepts and remembers a changed certificate. `--no-cert-check` or `RDPDO_NO_CERT_CHECK=1` gives the earlier behavior. `RDPDO_KNOWN_CERTIFICATES=FILE` names another file to remember the certificates in. Commands that only inspect, `rdpsee cert`, `id` and `scan`, are as before.
- **`--cert-sha256` now makes the server prove that it holds the certificate's key.** Before, a server that showed a copy of the right certificate without having its key passed the check, so someone between the client and the server could get past it. This affects 1.6.0, the only release that had the option. `--verify-cert` wasn't affected.
- Libraries with known vulnerabilities are updated to fixed versions: curve25519-dalek 5.1.1, libz-sys 1.1.33, p521 0.14.1, serde_json 1.0.157 and url 2.5.9. `cargo audit` reports none now.

### Added

- `rdpdo` and `rdpsee` decode AVC444 and AVC444v2. With an OpenH264 library loaded they now offer the server EGFX V10.7 down to V8 (before, only V8.1 and V8), so a server that has full-color H.264 may use it, and the capture shows the full chroma. Without OpenH264 nothing changes.
- The release has an archive for macOS on Apple Silicon. Its programs have no Apple signature, so the README says how to clear the quarantine flag of a download.
- `rdpdo codec-info` prints which codecs painted what: frames and mixed frames, per-codec regions, pixels, approximate wire bytes and decode time (total, P50, P99, max), how many frames were made of which codecs, the share of the screen each codec last painted, and the share that is lossy. `RDPDO_GFX_TRACE=FILE` also writes one JSON line per painted region. `solid_fill`, `surface_copy` and `cache_blit` count as codecs, and Progressive is told apart from Uncompressed.
- `RDPDO_GFX_PICTURES=FILE` makes `rdpdo` record the picture it has decoded at the end of every EGFX frame, in the `.llcap` format lamco-rdp-server uses for the pictures it captured, with an index beside it (`FILE.index.ndjson`) that gives each picture's EGFX frame id. A desktop that changes size continues in `FILE-2`, `FILE-3` and so on.
- `rdpdo compare-pictures SOURCE.llcap CLIENT.llcap` compares, offline, the client's picture after each frame with the picture the server sent as that frame: frames compared, largest and mean difference of a color channel, PSNR, and pixels over a tolerance. With `--trace` (the `RDPDO_GFX_TRACE` file of the run) it gives the same figures for each codec's regions and for the part of each picture its frame didn't paint, and lists the regions that differ most. `frames_source_unrecorded` says how many of the frames it couldn't compare were sent with a picture that the server's recording dropped (server index schema 2).
- The `RDPDO_GFX_TRACE` file has a `record` field on every line, each region's place on screen (`out_x`, `out_y`), and a `frame` line after each frame's regions with the server's frame id (`egfx_frame_id`).
- `rdpdo codec-info` and the trace give the time inside the H.264 decoder for each picture (`decoder_ms`, `decoder_us`), measured around the decoder's call, and a frame line says when the client began painting the frame (`paint_started_ms`).
- `RDPDO_EGFX_CAPS` takes a comma-separated list of tiers to offer (`v8`, `v81`, `v10`, `v101` to `v107`), where it took only `v8`. `RDPDO_EGFX_CAPS=v81` restores the earlier offer. A name that is no tier is ignored.

### Changed

- The tools build on the IronRDP releases of 2026-12-18 (ironrdp-egfx 0.6, ironrdp-session 0.15, ironrdp-connector 0.14, ironrdp-graphics 0.12). Two decode fixes come with them: RemoteFX Progressive keeps the fractional precision of its inverse transform, and a clipped ClearCodec band no longer leaves stale columns behind.
- The examples in the documentation give passwords as `env:VARIABLE` and no longer in the command line itself, where they show in the process list.

## [1.6.0] (2026-12-16)

This release acts on a code audit of the toolkit. Two commands now fail where they used to go on, on purpose: `rdpsee scan --ci` refuses to run without an expectation, and `rdpdo expectclick` fails where it used to click the middle of the screen. Connections still accept any server certificate by default, and a literal password on the command line still works, but both now print a warning. Scratch files moved to a private per-user directory.

### Added

- `--verify-cert` and `--cert-sha256` on `rdpdo` and `rdpsee`, for commands that open a session. `--verify-cert` fails the connection unless the server's certificate chain verifies against the system trust roots and matches the host name. `--cert-sha256` takes the fingerprint that `rdpsee cert` prints, with or without colons and in any case, and fails unless the server's leaf certificate has it. Both can be given together. The check runs right after the TLS handshake and before CredSSP, so credentials are never sent to a server that fails it. The default is unchanged, so a self-signed test server still works with no flags. When neither option is given, one short warning on stderr says the certificate wasn't checked and names both options; `RDPDO_NO_CERT_WARNING=1` hides it. `cert`, `id` and `scan` only inspect and aren't affected.
- `RDPDO_PASSWORD`, read when no `-p` is given, and the `env:` and `file:` sources on `-p/--password`, which the unlock and login passwords already took. The password is resolved once at startup in both tools, so a `reconnect` in `rdpdo session` uses the resolved value.

### Changed

- `rdpsee scan --ci` with no `--expect`, or a blank one, now stops before probing with a usage error that tells you to pass `--expect`. With an empty expectation every target met it, including unreachable ones, so the gate could never fail.
- `rdpdo expectclick` with a needle whose match has no `click_point` now stops with an error that names the needle and says to add a `click_point` to its JSON file. It used to click the middle of the screen, which in a live session can hit a control you didn't mean.
- A literal password given on the command line, with `-p/--password` or as the positional unlock and login password, still works but prints one warning on stderr, because it shows in the process list. The warning names the safe forms.
- `rdpdo monitor list` now says where its layout comes from. The JSON has a `source` field (`requested-layout` or `frame-size`), a `server_reported` field that is always `false`, and a note, because the server never sends its monitor layout to the client and the old output read as if it did. The `monitors` array is unchanged.
- The `measure` label and the `checksum` region are built into JSON with `serde_json`, so a label with a quote, a backslash or a newline gives valid output. The fields are the same, the keys come out in alphabetical order, and the score still has four decimals.

### Fixed

- `rdpdo wait-change` returned as soon as any graphics frame arrived, so a redraw of the same picture satisfied it and a script waiting for a visible response could pass wrongly. It now hashes the screen when it starts and after each frame, and returns only when the hash differs. The timeout and disconnect cases still return false.
- Failure screenshots, baseline and diff images, the calibration page and the clipboard staging directory used fixed names under `/tmp`, where another local user could pre-create or link those names, and which don't exist on Windows. They now go to `$XDG_RUNTIME_DIR/rdpdo` when that is set, otherwise to `rdpdo-<user>` in the platform temp directory. On Unix that directory is created with mode 0700, and an existing one is refused if it is a symlink, open to other users or owned by someone else. The calibration page is saved on the remote host by a command typed into the session, and that command now makes a private directory there by the same rule.

### Internal

- CI runs `cargo test --release` on Linux, Windows and macOS. A first run hung the Windows job, so the live `openssl` tests skip on Windows, and every job now stops after 30 minutes.
- The blanket `allow(dead_code)` in `lib.rs`, which contradicted the `allow_attributes` deny setting, is gone, together with the dead code it was covering: `calibrate::apply_correction`, `InputInjector::type_scancode`, `HeadlessSession::send_key`, `HeadlessSession::time_since_last_frame`, `SessionRecorder::record_with_opts`, `provision::list_builtin_profiles`, `script::parse_script`, and the never-read `AudioState::ready` and `ReceivedFileInfo::size` fields.

## [1.5.1] (2026-12-09)

### Fixed

- `rdpdo session` rejected `quit` as an unknown command when stdin wasn't a
  terminal, so a session held through a fifo or pipe could only end on EOF. The
  piped session sent every line to the command parser, so none of the REPL-only
  commands that `rdpdo help session` lists ran there. Those are `quit`, `exit`,
  `!`, `set`, `get`, `vars`, `disconnect` and `reconnect`. Piped and interactive
  sessions now classify each line the same way, so all of them work in both.
- `disconnect` and then `reconnect` in `rdpdo session` hung against a server that
  takes one client at a time, such as the QEMU console target. `disconnect` only
  set a flag and left the connection open, and `reconnect` opened the new
  connection before it closed the old one, so the server never answered the new
  one. Both modes were affected. `disconnect` now sends the shutdown request,
  ends the stream and drops the socket, and `reconnect` does the same to the old
  connection before it opens the new one. Variables and the calibration offset
  carry over; the calibration offset was lost on every `reconnect` before. A
  `reconnect` that fails, or gets no answer within 20 seconds, leaves the
  session disconnected and ready for another `reconnect`, and a piped session
  stays open through it. The interactive prompt also printed "Server
  disconnected" every 200 ms after a `disconnect`; it prints once now.
- `rdpdo session` was cut off after 30 seconds with a timeout error and exit
  status 1, however long the script meant to hold it. The default
  `--timeout` covered the whole run, the session included. The clock now stands
  still while `session` reads commands, and it keeps bounding the connection and
  the commands before and after `session`. Time that ran before the session
  still counts against the budget. `rdpdo help session` and the man page say so.

## [1.5.0] (2026-12-09)

### Added

- macOS support on Apple Silicon, contributed by Octavio Schroeder
  (@oschroeder8) in #1: The tools find OpenH264 where Homebrew installs it
  (`/opt/homebrew/lib/libopenh264.dylib`, or `OPENH264_LIBRARY_PATH`), keep
  their configuration under `~/.config/rdpdo/` as on Linux, and build in CI on
  macOS. The binaries aren't signed, so a downloaded one needs its quarantine
  flag removed before it runs. This release has no macOS archive. Build from
  source as the README describes.

### Fixed

- `rdpdo` audio capture from a Windows desktop received no sound. A Windows host
  sends nothing on the RDPSND channel unless the client also advertises the RDPDR
  static channel (MS-RDPEA, product behavior note 1 on section 2.1), and rdpdo
  didn't. It now joins RDPDR with no devices, so nothing is redirected. On a
  Windows 11 client running mstsc against a Linux server, `audio-capture`
  recorded the server's 1 kHz tone where it had received no wave packets.

## [1.4.0] (2026-11-21)

### Changed

- **Breaking:** a `rdpdo` chain in which a `soft` command failed exits `3`. It
  exited `0`, so a caller couldn't tell it from a clean run without parsing
  stderr. A chain that also hit a hard failure still exits `1`. `--help`, the
  man page and the exit codes reference list the codes.
- `accept-portal --verify` is refused when the chain is parsed. The portal
  dialog closes on Cancel as well as on Share, so rdpdo's screen can't show
  which one happened, and the flag only ever logged a line.
- **Breaking:** a `rdpdo` chain cut short by the server disconnecting exits `1`.
  It printed a warning, skipped the remaining commands and exited `0`. The
  error names the last command that ran and how many didn't, the skipped
  commands are failed testcases in `--junit` output, and a disconnect inside
  `run`, `boot-sequence` or `play` fails the same way. A disconnect during or
  after the last command is still not an error, as nothing was left to run.
- **Breaking:** a `rdpdo` command that reads the screen fails when no screen
  content has been decoded for it. With nothing decoded by `--frame-wait`
  rdpdo only warned, and `expect`, `pixel`, `checksum`, `baseline check` and
  the rest then read the blank framebuffer, so a dark reference could match
  and `wait-checksum-change` passed when the first frame arrived. Commands that
  poll the screen wait up to their own timeout for content first, `repeat-key`
  keeps pressing but compares nothing until content arrives, and the others
  fail at once, as `capture` already did. It is an ordinary command failure,
  so `soft` makes it exit `3`.

### Fixed

- `unlock --verify` and `login --verify` check the result. They logged
  "not yet implemented" and passed. Each now keeps the screen as it is just
  before the profile's last input, waits up to 15 seconds for the screen to
  settle, and fails unless at least 25% of it changed, the result is not a
  single colour, and the server hasn't ended the session.

## [1.3.0] - 2026-11-07

### Added

- `RDPDO_EGFX_CAPS=v8` makes `rdpdo` advertise EGFX 8.0 alone instead of 8.1 and
  8.0. An 8.0 client has neither H.264 nor RemoteFX Progressive, so a server has
  to send it raw pixels; this is how to test that path, since `xfreerdp3` always
  advertises 8.1 and later.

### Fixed

- `rdpdo` paints RemoteFX Progressive. A server with no H.264 encoder sends an
  EGFX 8.1 client Progressive, which `ironrdp-egfx` 0.3 could not decode, so
  the screen stayed blank. The client decodes it since 0.4, along with
  RemoteFX, ClearCodec and Planar, and hands the tiles over as RGBA bitmap
  updates.
- Progressive no longer leaves stale 64-pixel columns on screen against
  Windows 11. When the server moved a surface to a new codec context, the
  decoder started a fresh tile grid and lost the tiles already painted;
  `ironrdp-egfx` 0.5 keeps one grid per surface (IronRDP #2117).
- Tiles a server paints from the EGFX bitmap cache reach the screen.
  `ironrdp-egfx` applies `SurfaceToCache`, `CacheToSurface` and
  `EvictCacheEntry` to its own compositor only, and `rdpdo` keeps its own
  surfaces, so those tiles stayed black. Windows Server 2025 paints most
  repeated tiles, plain white window areas among them, this way.
- Every EGFX bitmap update now reaches the framebuffer whole. Its rectangle is
  exclusive and was composited as an inclusive one, which dropped the update's
  bottom row and wrote one stray pixel past its right edge. Under Progressive
  that left the bottom row of every 64-pixel tile unpainted.
- `rdpdo capture` again refuses, as 1.1.2 promised, to save a capture before
  anything was decoded, and `rcapture` and `baseline update` now refuse too.
  The guard and the initial-frame wait counted EGFX frames, and a frame counts
  even when nothing in it was painted (an H.264 frame with no decoder, or an
  update dropped as undecodable), so a black framebuffer could be written. Both
  now wait for decoded content, as `rdpsee shot` already did.
- Decoded content now means content that reached the screen. An update to a
  surface the server never mapped to the output, or one with no pixel data,
  no longer marks a blank framebuffer as painted, and a Reset Graphics clears
  the mark along with the framebuffer. A `SolidFill` now counts, so a screen
  painted only by fills is captured instead of refused.
- A `SurfaceToSurface` whose source rectangle runs past its surface no longer
  copies pixels from the following row; the part outside is left transparent
  black. Both this and a bitmap update shorter than its rectangle are now
  logged at debug level with their sizes instead of passing silently.
- Dependency updates clear the published advisories against the lockfile:
  `rustls` 0.23.46, `rustls-webpki` 0.103.16, `aws-lc-sys` 0.47, `tokio` 1.54.1,
  `h2` 0.4.20, `libz-sys` 1.1.31, `crossbeam-epoch` 0.9.21, `crypto-bigint`
  0.7.10, `ctutils` 0.4.7, `cryptoki` 0.12.1, `chacha20` 0.10.2 and `imageproc`
  0.25.1. RUSTSEC-2023-0071 (`rsa`, through `ironrdp-connector`'s `sspi` and
  `picky`) has no fixed release and remains.

### Changed

- `rdpdo` and `rdpsee` advertise the graphics pipeline in the Client Core
  Data (`RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL`), which MS-RDPEGFX 1.5.1 asks
  of an EGFX client. gnome-remote-desktop closed the connection without it
  and now opens EGFX. Windows Server 2025 sent bitmap updates at 16-bit
  colour without it and now opens EGFX 8.1 at 32-bit. lamco-rdp-server
  ignores the flag.
- IronRDP crates move to the 2026-10-27 release wave (connector 0.12, session
  0.13, tokio 0.12, tls 0.3, pdu 0.11, core 0.3.1, cliprdr 0.9, dvc 0.10,
  egfx 0.5, graphics 0.11, rdpsnd 0.11, input 0.9, displaycontrol 0.10,
  svc 0.10), with `x509-cert` 0.3.
- **Breaking for source builds:** The minimum supported Rust version rises
  from 1.89 to 1.94, which the IronRDP crates now require. Release binaries
  are unaffected.
- H.264 (AVC420) is offered to the server only when the OpenH264 library
  loads. Without it, `rdpdo` used to end up offering EGFX 8.0 alone; it now
  offers 8.1 without H.264, so a server can still choose RemoteFX Progressive
  over raw pixels.
- AVIF encoding is no longer built in. `imageproc`'s defaults turned on every
  `image` format, and AVIF encoding brought in `rav1e`, `ravif` and the
  NCSA-licensed `libfuzzer-sys`. Every other format is still built, and
  `image` never read AVIF without its `avif-native` feature, so every image
  that loaded before still loads.
- RemoteFX is decoded by `ironrdp-egfx` too. rdpdo's own decoder, which painted
  the framebuffer but not the surface a later `SurfaceToSurface` copies from,
  is gone.
- `rdpdo audio-capture` takes the PCM format from the negotiated format list,
  which `ironrdp-rdpsnd` now passes with each wave, instead of guessing it
  from the observed data rate.
- The EGFX frame count (`perf`, `watch`, `wait-change`) counts `EndFrame`s. It
  counted bitmap updates, which `ironrdp-egfx` delivers per Progressive tile
  and per AVC420 region rectangle.

## [1.2.0] - 2026-09-29

### Added

- `rdpdo monitor set` now accepts a `WIDTHxHEIGHT[+WIDTHxHEIGHT...]` layout
  instead of a single primary monitor: each additional entry is tiled
  immediately to the right of the previous one (index 0 stays primary at
  (0,0)), sent as a proper N-entry `DisplayControl` `MonitorLayout` PDU.
  `monitor list` reports the layout actually requested this session
  (left/top/width/height per monitor) instead of a hardcoded single-monitor
  stub. Built to validate the server's new multi-monitor EGFX surfaces
  (`lamco-rdp-server` `c4b73fdc6`/`44143b649`); `capture <path> LEFT,TOP,W,H`
  is the existing mechanism for grabbing one monitor's region.

### Fixed

- `rdpdo` decodes AVC420 as full-range BT.709, as MS-RDPEGFX 3.3.8.3.1
  requires. Both decoder tiers used openh264's `write_rgba8`, which assumes
  limited-range BT.601, so captures of H.264 sessions came back with green
  about 16 low against the server's own screen and skewed `assert-pixel`,
  `find-color` and `checksum` baselines. The frame now converts through
  `yuv420_to_rgba` with the real plane strides (upstream fix: IronRDP #1923,
  not yet in a published `ironrdp-egfx`). Measured against a QMP screendump of
  the same frame: mean RGB (0.6, 66.2, 209.8) vs (1.0, 66.2, 210.1).
- `rdpdo audio-capture` no longer fails with "no wave packets arrived". The
  format lookup read a table that was never filled, and the wave format index
  cannot be resolved from outside `ironrdp-rdpsnd`, so the captured PCM format
  is now identified from the observed data rate. The WAV is written with the
  correct 16-bit / stereo / 44100 Hz header.
- `rdpdo exec` keeps answering the RDP server while the remote command runs.
  A server that fetches clipboard data only when an app pastes asks for it
  in the middle of `exec ... wl-paste`; rdpdo used to stop reading the
  connection during `exec`, so the paste and the `exec` waited on each other.
- `rdpdo set-clipboard` text is served for every paste until the server
  announces a copy of its own. Previously only the first request got the
  text and later pastes of the same copy got an error response.
- `rdpdo capture <path> <region>` no longer panics with an out-of-bounds
  slice when the desktop has resized between computing the region and
  capturing it (a real race, not just a multi-monitor edge case — any
  mid-session resize could trigger it). It now returns a clear error instead.

### Changed

- IronRDP crates move to the current release wave together (connector 0.10,
  session 0.11, pdu 0.9, cliprdr 0.7, dvc 0.8, egfx 0.3, graphics 0.9,
  rdpsnd 0.9, input 0.7, displaycontrol 0.8, svc 0.8, tls 0.2.2). Session
  reactivation now follows the `ironrdp-session` 0.11 ownership model. No
  command-line change.

## [1.1.2] - 2026-08-31

### Added

- `rdpsee cert` and `rdpsee id` now report the negotiated TLS protocol version
  and cipher suite (e.g. `TLSv1_3` / `TLS13_AES_256_GCM_SHA384`), sourced from
  `ironrdp_tls::negotiated()` (Devolutions/IronRDP PR #1384, shipped in
  `ironrdp-tls` 0.2.2). `None`/omitted when the active TLS backend can't
  report it. Informational only on `id`: not folded into the fingerprint
  hash, so existing fingerprints are unaffected by this release.

### Fixed

- `rdpdo capture` no longer accepts a blank first frame: it waits longer for
  the first real frame and refuses (rather than silently saving) a capture
  that never received one.
- `rdpdo capture` now warns when a capture is a single flat colour, since
  that usually means the screen hadn't finished rendering.

### Changed

- Cleared five clippy pedantic findings the current toolchain (1.98) added
  (`unneeded_wildcard_pattern`, `chunks_exact_to_as_chunks`) with no
  behavior change.

## [1.1.1] - 2026-06-26

### Fixed

- The session no longer aborts when a server opens a dynamic virtual channel we
  decline (for example xrdp's `ECHO` and `FreeRDP::Advanced::Input`) and then
  sends data on it. That PDU is skipped instead of ending the session, which
  previously surfaced as `access to non existing DVC channel` and failed a
  capture whenever the stray PDU arrived before the screen settled.
- OpenH264 discovery now follows the operating system library search path, so an
  `openh264.dll` installed in a system directory (System32 or on `PATH`) is found
  without copying it next to the executable.
- The library-load warning distinguishes a missing library from one that was
  found but failed to load.
- The initial-frame wait now counts EGFX decoded frames, not only legacy bitmap
  updates. EGFX frames arrive on the graphics pipeline and increment a separate
  counter, so against an AVC420 server the wait previously always timed out and
  logged a spurious "No initial frame received".

## [1.1.0] - 2026-06-26

Windows support.

### Added

- Self-contained Windows binaries: `rdpsee.exe` and `rdpdo.exe` for
  `x86_64-pc-windows-msvc`, statically linked (no Visual C++ redistributable
  required), on the pure-Rust rustls TLS stack.

### Changed

- The OpenH264 library is now discovered per platform (`libopenh264.so` on
  Linux, `openh264.dll` on Windows) and next to the executable, so a library
  placed beside the binary is found. Without it, other codecs still decode.
- The RDP client name now uses `COMPUTERNAME` on Windows.

## [1.0.0] - 2026-06-26

First public release.

### rdpsee (observe)

- Server inspection that never drives the session, across three tiers:
  - `scan` — connectionless pre-auth security probe for one or many targets
    (host, `host:port`, IPv4 CIDR), concurrent, with `--ci`/`--expect` gating.
  - `cert` — TLS certificate inspection (no authentication).
  - `id` — stable JA4-style server fingerprint plus certificate SHA-256.
  - `report` — negotiated capability report (security, desktop size, color
    depth, EGFX tier, advertised codecs, compression, joined channels).
  - `shot` — recon screenshot (login screen or post-login desktop).

### rdpdo (act)

- Headless RDP session automation over IronRDP: keyboard and mouse input
  (scancode and Unicode), screen capture (full, region, stdout, timelapse),
  visual matching (template, needle, region, measure, diff), screen-stability
  waits, pixel and color inspection, clipboard text and file transfer, audio
  capture and verification, display resize and multi-monitor control,
  provisioning (portal, login, unlock, boot sequence), click calibration,
  session record/replay, scripting, baselines, and `--json` / JUnit output.
- Graphics: EGFX with RemoteFX, and H.264/AVC420 decode via OpenH264 loaded at
  runtime (skipped when the library is absent).

### Project

- Dual-licensed MIT OR Apache-2.0.
- Dependencies pinned to published crates.io IronRDP releases (reproducible).
- Man pages for both binaries (`man rdpsee`, `man rdpdo`).
