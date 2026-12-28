# JSON output reference

Both tools accept `--json` and then emit machine-readable JSON instead of the
human-readable text. This page documents the shape each command emits. Optional
fields are omitted when they have no value (for example `color_depth` appears
only when the server reported one), so consumers should treat absent fields as
"not available," not as an error.

`--json` is honored by every `rdpsee` command and by `rdpdo`'s reporting,
measurement, and pixel commands. Commands whose only result is success or
failure (most `rdpdo` action verbs) signal the outcome through the
[exit code](exit-codes.md), not JSON.

## rdpsee

### `scan`

Always an **array**, one object per target (even for a single target):

```json
[
  {
    "server": "192.168.1.10:3389",
    "reachable": true,
    "security": "HYBRID_EX",
    "nla_required": true,
    "egfx_capable": true,
    "restricted_admin": false,
    "redirected_auth": false,
    "extended_client_data": true
  }
]
```

`security` is omitted when the server is unreachable or rejected negotiation; in
the rejection case a `failure` field carries the failure code (for example
`HYBRID_REQUIRED_BY_SERVER`). An unreachable or non-RDP target carries a `note`
instead.

### `cert`

```json
{
  "server": "192.168.1.10:3389",
  "subject": "CN=host",
  "issuer": "CN=host",
  "self_signed": true,
  "not_before": "2026-06-10T03:52:18Z",
  "not_after": "2026-07-10T03:52:18Z",
  "serial": "2C:F7:0F:8C:...",
  "signature_algorithm": "SHA256-RSA",
  "public_key": "RSA",
  "subject_alt_names": ["DNS:host"],
  "sha256_fingerprint": "327438ad7e8e..."
}
```

`subject_alt_names` is omitted when the certificate has none.

### `id`

```json
{
  "server": "192.168.1.10:3389",
  "fingerprint": "rdp_se_Sr/244fe77e6a056182",
  "security": "SSL",
  "nla_required": false,
  "egfx_capable": false,
  "public_key": "RSA",
  "signature_algorithm": "SHA256-RSA",
  "self_signed": true,
  "cert_sha256": "327438ad7e8e..."
}
```

See [the fingerprint scheme](../explanation/fingerprint-scheme.md) for how
`fingerprint` is built.

### `report`

The negotiated capability report. Optional fields (`color_depth`, `compression`,
`egfx_caps`) and an empty `codecs` are omitted when not negotiated.

```json
{
  "connected": true,
  "security_protocol": "TLS",
  "desktop_size": { "width": 1280, "height": 800 },
  "static_channels": ["cliprdr", "drdynvc", "rdpsnd"],
  "egfx_active": true,
  "color_depth": 32,
  "egfx_caps": "V8.1 (AVC420)",
  "codecs": ["RemoteFX"]
}
```

### `shot`

```json
{ "server": "192.168.1.10", "path": "screenshot.png", "width": 1280, "height": 800 }
```

## rdpdo

### `info`

Identical in shape to `rdpsee report` above — both are built from the same
connection report.

### `perf`

```json
{
  "time_to_first_frame_ms": 38,
  "total_frames": 142,
  "avg_fps": 30.1,
  "bandwidth_kbps": 8200.0,
  "frame_interval_p50_ms": 32.0,
  "frame_interval_p99_ms": 110.0,
  "bytes_received": 5242880,
  "bytes_sent": 4096
}
```

`time_to_first_frame_ms`, `avg_fps`, `bandwidth_kbps`, and the percentiles are
omitted until enough frames have been observed to compute them.

### `codec-info`

```json
{
  "frames": 312,
  "mixed_frames": 40,
  "regions": 1180,
  "pixels": 9123456,
  "codecs": {
    "avc420": {
      "regions": 902,
      "pixels": 8001024,
      "wire_bytes_approx": 1480000,
      "decode_ms": { "total": 612.4, "p50": 0.6, "p99": 4.8, "max": 9.1 }
    },
    "clear_codec": {
      "regions": 278,
      "pixels": 1122432,
      "wire_bytes_approx": 96000,
      "decode_ms": { "total": 31.2, "p50": 0.1, "p99": 2.4, "max": 3.1 }
    }
  },
  "frame_composition": { "avc420": 272, "clear_codec+avc420": 40 },
  "screen_share": { "avc420": 0.88, "clear_codec": 0.12 },
  "lossy_share": 0.88,
  "pdu_processing_ms": { "total": 702.0, "p50": 5.7, "p99": 13.9, "max": 20.2 },
  "other_wire_bytes": 2048
}
```

What painted each region, for the session so far. The codec names are `uncompressed`,
`remote_fx`, `clear_codec`, `planar`, `progressive`, `avc420`, `avc444`, `avc444v2` and `alpha`, and
`solid_fill`, `surface_copy` and `cache_blit` for the commands that paint without a bitmap.
Progressive tiles come back from the decoder labeled uncompressed, so they are told apart by the
PDU that carried them.

- `mixed_frames` counts frames with regions of more than one codec, and `frame_composition` says
  which codecs made how many frames, in the order of the names above.
- `decode_ms` is the gap since the last event of the same PDU, so the first region of a PDU also
  carries the decompression and decode of the whole PDU. For Progressive and AVC444, where one PDU
  paints many regions, read the totals and `max`, and `pdu_processing_ms`, which is the time to
  process each PDU that painted something, and not the per-region percentiles.
- `wire_bytes_approx` is the bytes of the PDUs that painted the regions, with the PDUs before them
  on the same channel (a large frame arrives as several, and only the last paints), split over the
  regions by area, so it is approximate. Audio on the same dynamic channel lands in the nearest
  frame. `other_wire_bytes` is the bytes of other channels (audio on its own channel, clipboard),
  acknowledgements and anything between frames. Painted plus other bytes equal `perf`'s
  `bytes_received`.
- `screen_share` is the share of 16 by 16 pixel cells whose last painter was each codec, and
  `lossy_share` the share painted by a codec that loses data (RemoteFX, Progressive, AVC420,
  AVC444, AVC444v2). It is omitted until something has painted.
- Percentiles cover the first 200,000 regions of a codec; totals cover all of them.
- `decoder_ms`, beside a codec's `decode_ms`, is the time inside the H.264 decoder per picture,
  measured around the decoder's call. Only `avc420`, `avc444` and `avc444v2` have it.

With `RDPDO_GFX_TRACE=FILE` each region is also written to `FILE`, one JSON object per line,
and after a frame's regions a line for the frame:

```json
{"record":"region","seq":1,"at_ms":412.7,"frame":0,"kind":"avc420","surface":0,"x":0,"y":0,"width":1920,"height":1080,"out_x":0,"out_y":0,"decode_us":5120,"decoder_us":3980,"pdu_to_paint_us":5120,"wire_bytes_approx":21860}
{"record":"frame","at_ms":418.1,"paint_started_ms":412.4,"frame":0,"egfx_frame_id":57,"kinds":["avc420"],"regions":1,"decoder_us":3980}
```

- `frame` is the zero-based index of the frame the region belongs to, so grouping by it shows
  which codecs a frame mixed.
- `egfx_frame_id` is the id the server gave the frame, which the server's own records carry too.
- `decoder_us` is the time inside the H.264 decoder for the picture a region shows, measured
  around the decoder's call. It is on the first region of a picture and `null` on the others
  and on the regions of codecs `rdpdo` doesn't decode itself. On a frame line it is the sum for
  the frame. Unlike `decode_us`, which is a gap between events, it is exact.
- A frame's `paint_started_ms` is when the session began processing the PDU that painted the
  frame's first region, and `at_ms` is when the frame was complete, so the gap between them is
  the time the client took to decode and paint the frame. Both are milliseconds since the trace
  began. A frame that painted nothing has `null`.
- `x` and `y` are within the surface. `out_x` and `out_y` are the region's corner on screen, and
  are `null` when the surface isn't mapped to the screen.

### `compare-pictures`

`rdpdo compare-pictures SOURCE.llcap CLIENT.llcap [--trace FILE]` prints one object:

```json
{
  "width": 1920,
  "height": 1080,
  "tolerance": 16,
  "frames_compared": 412,
  "frames_without_source": 3,
  "frames_source_unrecorded": 2,
  "frames_without_frame_id": 0,
  "client_pictures_lost": 0,
  "frames_over_tolerance": 37,
  "whole": {
    "pixels": 854323200,
    "differing_pixels": 91234567,
    "pixels_over_tolerance": 48211,
    "max_diff": 61,
    "mean_abs_diff": 0.412,
    "psnr_db": 46.318
  },
  "kinds": {
    "avc420": {
      "regions": 398,
      "exact_regions": 0,
      "regions_over_tolerance": 35,
      "pixels": 301234567,
      "differing_pixels": 90000000,
      "pixels_over_tolerance": 48000,
      "max_diff": 61,
      "mean_abs_diff": 1.102,
      "psnr_db": 41.2
    },
    "clear_codec": {
      "regions": 5120,
      "exact_regions": 5120,
      "regions_over_tolerance": 0,
      "pixels": 20971520,
      "differing_pixels": 0,
      "pixels_over_tolerance": 0,
      "max_diff": 0,
      "mean_abs_diff": 0.0,
      "psnr_db": null
    }
  },
  "unpainted": {
    "pixels": 532117113,
    "differing_pixels": 1234567,
    "pixels_over_tolerance": 211,
    "max_diff": 44,
    "mean_abs_diff": 0.021,
    "psnr_db": 58.9
  },
  "unsent_changes": {
    "pixels": 0,
    "frames": 0,
    "still_unsent_at_end": 0,
    "worst_frames": []
  },
  "worst_regions": [
    {
      "egfx_frame_id": 233,
      "kind": "avc420",
      "x": 0,
      "y": 0,
      "width": 1920,
      "height": 1080,
      "pixels": 2073600,
      "differing_pixels": 801234,
      "pixels_over_tolerance": 3120,
      "max_diff": 61,
      "mean_abs_diff": 1.9,
      "psnr_db": 37.4
    }
  ]
}
```

- A client picture is the screen after one EGFX frame. It is compared with the picture the
  source's index gives the same `egfx_frame_id`. `frames_without_source` counts client pictures
  whose frame the source's index doesn't name or whose picture isn't in the source's recording,
  and `frames_without_frame_id` those the client's own index gives no frame for.
- `frames_source_unrecorded` is the part of `frames_without_source` that the source's index names
  with a null `t_us`: the server sent the frame, and its recording dropped the picture because it
  fell behind. An index of schema 1 has no line for such a frame, so the count is 0 there and says
  nothing.
- A difference is between one color channel of a pixel in the two pictures, 0 to 255. Alpha
  isn't compared. `max_diff` is the largest, `mean_abs_diff` the mean over all channels, and
  `psnr_db` is `null` when the pixels are identical. Each measure also has `luma_psnr_db` and
  `chroma_psnr_db`, the PSNR of brightness and of color apart (Y, and Cb with Cr, of BT.709 at
  full range), which the example leaves out. A pixel is over tolerance when any of its
  channels differs by more than `tolerance` (`--tolerance N`, default 16).
- `kinds`, `unpainted` and `worst_regions` need `--trace`. `kinds` measures the regions each
  codec painted in the compared frames, in the frame that painted them. `unpainted` is the rest
  of each compared picture: what earlier frames left there. `worst_regions` lists up to 20
  regions, largest `max_diff` first.
- `unsent_changes` counts pixels that changed between two pictures the server sent and that the
  later frame didn't paint. A lossy codec leaves differences in `unpainted`, but it can't cause
  these: they are changes the server sent no region for. `pixels` sums them over the frames,
  `still_unsent_at_end` is how many were never painted afterwards, and `worst_frames` lists up to
  10 frames with the most, each with the box around them. A frame that follows a picture that
  couldn't be compared isn't checked.
- The figures are measures. A lossy codec differs from its source by design, so the command
  exits 0 whatever they are.

The index of a recording is JSON lines. A line with `t_us` (the picture's time in its recording,
in microseconds) and `egfx_frame_id` names one picture; other lines are skipped. `rdpdo` writes
its own as `FILE.index.ndjson` beside the `RDPDO_GFX_PICTURES=FILE` recording:

```json
{"schema":1,"recording":"client.llcap","width":1920,"height":1080,"tile":16,"side":"client"}
{"picture":0,"t_us":412733,"egfx_frame_id":57}
{"gap":2,"t_us":530112}
```

A `gap` line says that many pictures before the next one weren't recorded, because the disk was
slower than the frames.

### `measure`

```json
{ "label": "login-time", "elapsed_ms": 4200, "matched": true }
```

### `status`

```json
{
  "server": "192.168.1.10:3389",
  "resolution": "1280x800",
  "graphics": "EGFX",
  "frames": 142,
  "avg_fps": 30.1,
  "bytes_rx": 5242880,
  "bytes_tx": 4096,
  "uptime_secs": 5,
  "disconnected": false
}
```

### `watch`

```json
{ "duration_secs": 10, "total_frames": 300, "avg_fps": 30.0 }
```

### `monitor list`

```json
{ "monitors": [{ "id": 1, "primary": true, "width": 1280, "height": 800 }] }
```

### Pixel and matching commands

`pixel`, `assert-pixel`, `find-color`, `checksum`, and `diff` also accept
`--json` and emit a command-specific result (for example `pixel` emits the
sampled color, `find-color` the matched clusters). Run `rdpdo help <command>`
for the exact fields of each.
