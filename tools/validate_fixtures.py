#!/usr/bin/env python3
"""Validate the fixtures in ``fixtures/`` against the Aether engine contract.

Stdlib only — no ``jsonschema`` dependency. Two kinds of checks:

  (a) Structural checks of every ``fixtures/jobs/*.json`` (and the CSV/waypoint
      companions) against the required fields / enums documented in
      ``docs/CONTRACT.md`` and mirrored in ``schemas/``.
  (b) Byte-by-byte parsing of the binary fixtures in ``fixtures/formats/``
      (magic, header offsets, index/footer widths, row strides) per §6/§7.
  (c) Structure-only parsing of the license-key blobs in ``fixtures/keys/``
      (length discriminator, payload offsets, all-zero-fingerprint rule) per
      §10. The Ed25519 signature is deliberately NOT verified — that needs the
      vendor private key, which is out of scope for public fixtures by design.
  (d) Line-by-line checks of the CLI output fixtures in ``fixtures/outputs/``
      (``aether_converter probe`` JSON Lines, §1.2 / schemas/probe_output.schema.json).

Exit code 0 means every check passed. Any mismatch is reported loudly and the
script exits 1. Nothing here is wired into CI yet.
"""

import hashlib
import json
import os
import re
import struct
import sys

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
JOBS_DIR = os.path.join(REPO_ROOT, "fixtures", "jobs")
FORMATS_DIR = os.path.join(REPO_ROOT, "fixtures", "formats")
KEYS_DIR = os.path.join(REPO_ROOT, "fixtures", "keys")
OUTPUTS_DIR = os.path.join(REPO_ROOT, "fixtures", "outputs")

ERRORS = []


def check(cond, msg):
    if not cond:
        ERRORS.append(msg)
    return cond


def _req(obj, key, ctx):
    return check(isinstance(obj, dict) and key in obj, f"{ctx}: missing required key '{key}'")


def _is_num(v):
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def _enum(obj, key, allowed, ctx):
    if isinstance(obj, dict) and key in obj:
        check(obj[key] in allowed, f"{ctx}: '{key}'={obj[key]!r} not in {sorted(allowed)}")


# ── (a) JSON job validators ──────────────────────────────────────────────────

TASK_TYPES = {"SINGLE", "P2P", "BATCH_P2P", "PATH"}
PROP_MODELS = {"LOS", "SIMPLE_LOSS", "ITM", "MIN_ALT"}
BACKENDS = {"AUTO", "GPU", "CPU", "GPU_ONLY"}
MODES = {"AGL", "AMSL"}


def validate_job(obj, ctx):
    check(isinstance(obj, dict), f"{ctx}: job must be an object")
    if not isinstance(obj, dict):
        return

    # tx
    if _req(obj, "tx", ctx):
        tx = obj["tx"]
        check(isinstance(tx, dict), f"{ctx}.tx: must be object")
        if isinstance(tx, dict):
            if _req(tx, "freq_mhz", f"{ctx}.tx"):
                check(_is_num(tx["freq_mhz"]) and tx["freq_mhz"] > 0,
                      f"{ctx}.tx.freq_mhz: must be a positive number")
            _enum(tx, "mode", MODES, f"{ctx}.tx")

    # rx (optional)
    if isinstance(obj.get("rx"), dict):
        _enum(obj["rx"], "mode", MODES, f"{ctx}.rx")

    # analysis
    if _req(obj, "analysis", ctx):
        an = obj["analysis"]
        check(isinstance(an, dict), f"{ctx}.analysis: must be object")
        if isinstance(an, dict):
            if _req(an, "propagation_model", f"{ctx}.analysis"):
                check(an["propagation_model"] in PROP_MODELS,
                      f"{ctx}.analysis.propagation_model={an['propagation_model']!r} not in {sorted(PROP_MODELS)}")
            if _req(an, "max_range_km", f"{ctx}.analysis"):
                check(isinstance(an["max_range_km"], int) and not isinstance(an["max_range_km"], bool)
                      and an["max_range_km"] >= 0, f"{ctx}.analysis.max_range_km: must be a non-negative integer")
            if _req(an, "resolution_m", f"{ctx}.analysis"):
                check(_is_num(an["resolution_m"]) and an["resolution_m"] > 0,
                      f"{ctx}.analysis.resolution_m: must be a positive number")
            _enum(an, "task_type", TASK_TYPES, f"{ctx}.analysis")
            _enum(an, "compute_backend", BACKENDS, f"{ctx}.analysis")

            task = an.get("task_type", "SINGLE")
            if task == "PATH":
                check(isinstance(an.get("path_file"), str),
                      f"{ctx}.analysis: task_type PATH requires string 'path_file'")
            if task in ("BATCH_P2P", "P2P"):
                check(isinstance(an.get("batch_file"), str),
                      f"{ctx}.analysis: task_type {task} requires string 'batch_file'")

    # output
    if _req(obj, "output", ctx):
        out = obj["output"]
        if isinstance(out, dict):
            check(isinstance(out.get("directory"), str), f"{ctx}.output.directory: required string")
            check(isinstance(out.get("filename"), str), f"{ctx}.output.filename: required string")

    # propagation (optional)
    if isinstance(obj.get("propagation"), dict):
        pr = obj["propagation"]
        _enum(pr, "earth_radius_mode", {"FOUR_THIRDS", "REAL", "ADVANCED"}, f"{ctx}.propagation")
        _enum(pr, "pol", {0, 1}, f"{ctx}.propagation")
        if "radio_climate" in pr:
            check(pr["radio_climate"] in range(1, 8), f"{ctx}.propagation.radio_climate: expected 1..7")


def _is_abs_path(p):
    """Absolute on the platform that wrote it: POSIX `/…`, a Windows drive
    `C:\\…` / `C:/…`, or a UNC `\\\\server\\share\\…`."""
    return isinstance(p, str) and (p.startswith("/") or p.startswith("\\\\")
                                   or re.match(r"^[A-Za-z]:[\\/]", p) is not None)


def validate_pbf_list(j, c, batch):
    """Additive, changelog 51 (aether_converter >= 0.2.14): `buildings_pbf_list`
    on a download job or a batch ingest job — the absolute path of the list
    file; needs `buildings_pbf_dir`, excludes `buildings_pbf_ready`; a single
    ingest job (not an array) refuses it."""
    lst = j.get("buildings_pbf_list")
    if lst is None:
        return
    check(isinstance(lst, str) and lst != "", f"{c}.buildings_pbf_list: non-empty string or null")
    check(_is_abs_path(lst), f"{c}.buildings_pbf_list: must be an absolute path, got {lst!r}")
    check(isinstance(j.get("buildings_pbf_dir"), str),
          f"{c}: buildings_pbf_list needs buildings_pbf_dir (the listed names are files inside it)")
    check(j.get("buildings_pbf_ready") is None,
          f"{c}: buildings_pbf_list and buildings_pbf_ready exclude each other (the list is the ready signal)")
    check(batch, f"{c}: buildings_pbf_list is read by a batch ingest only (a JSON array of jobs)")
    w = j.get("buildings_pbf_wait_s")
    if w is not None:
        check(_is_num(w) and 0 <= w <= 86400, f"{c}.buildings_pbf_wait_s: number in [0, 86400]")


def validate_ingest(obj, ctx):
    jobs = obj if isinstance(obj, list) else [obj]
    # One decode per list (changelog 51): every job naming it gives the same
    # buildings_pbf_dir and buildings_pbf_wait_s.
    lists = {}
    for i, j in enumerate(jobs):
        c = f"{ctx}[{i}]" if isinstance(obj, list) else ctx
        check(isinstance(j, dict), f"{c}: must be object")
        if not isinstance(j, dict):
            continue
        for k in ("output_path", "ul_lat", "ul_lon", "resolution_m", "size_px"):
            _req(j, k, c)
        check(isinstance(j.get("output_path"), str), f"{c}.output_path: string")
        check(_is_num(j.get("ul_lat")), f"{c}.ul_lat: number")
        check(_is_num(j.get("ul_lon")), f"{c}.ul_lon: number")
        check(_is_num(j.get("resolution_m")) and j.get("resolution_m", 0) > 0, f"{c}.resolution_m: positive number")
        check(isinstance(j.get("size_px"), int) and not isinstance(j.get("size_px"), bool), f"{c}.size_px: integer")
        if "format" in j and j["format"] is not None:
            _enum(j, "format", {"r16sint", "bc6h"}, c)

        # Contract v2.0: terrain inputs are sources[]; base_tif/swiss_tifs are
        # deprecated aliases and combining the two surfaces is a hard error.
        sources = j.get("sources")
        has_legacy = bool(j.get("base_tif")) or bool(j.get("swiss_tifs"))
        if sources:
            check(isinstance(sources, list), f"{c}.sources: array")
            check(not has_legacy,
                  f"{c}: sources[] must not be combined with deprecated base_tif/swiss_tifs")
            if isinstance(sources, list):
                for si, s in enumerate(sources):
                    sc = f"{c}.sources[{si}]"
                    check(isinstance(s, dict), f"{sc}: must be object")
                    if not isinstance(s, dict):
                        continue
                    check(isinstance(s.get("path"), str), f"{sc}.path: required string")
                    if s.get("crs") is not None:
                        crs = s["crs"]
                        check(isinstance(crs, str) and (crs.upper().startswith("EPSG:") or crs.startswith("+")),
                              f"{sc}.crs: 'EPSG:nnnn' or a proj string starting with '+', got {crs!r}")
                    if s.get("nodata") is not None:
                        check(_is_num(s["nodata"]), f"{sc}.nodata: number")
        else:
            # Legacy form: swiss_tifs must at least be an array when present.
            if "swiss_tifs" in j:
                check(isinstance(j.get("swiss_tifs"), list), f"{c}.swiss_tifs: array (may be empty)")
        if j.get("void_fill_m") is not None:
            check(_is_num(j["void_fill_m"]), f"{c}.void_fill_m: number")
        validate_pbf_list(j, c, isinstance(obj, list))
        if isinstance(j.get("buildings_pbf_list"), str):
            mine = (j.get("buildings_pbf_dir"), j.get("buildings_pbf_wait_s"))
            first = lists.setdefault(j["buildings_pbf_list"], (c, mine))
            check(first[1] == mine,
                  f"{c}: buildings_pbf_list {j['buildings_pbf_list']!r} named with another "
                  f"buildings_pbf_dir / buildings_pbf_wait_s than in {first[0]}")


def validate_download(obj, ctx):
    check(isinstance(obj, dict), f"{ctx}: must be object")
    if not isinstance(obj, dict):
        return
    for k in ("url_template", "encoding", "output_dir", "zoom", "tiles"):
        _req(obj, k, ctx)
    check(isinstance(obj.get("url_template"), str), f"{ctx}.url_template: string")
    _enum(obj, "encoding", {"terrarium", "mapbox"}, ctx)
    check(isinstance(obj.get("output_dir"), str), f"{ctx}.output_dir: string")
    check(isinstance(obj.get("zoom"), int) and not isinstance(obj.get("zoom"), bool), f"{ctx}.zoom: integer")
    tiles = obj.get("tiles")
    check(isinstance(tiles, list) and len(tiles) >= 1, f"{ctx}.tiles: non-empty array")
    if isinstance(tiles, list):
        for i, t in enumerate(tiles):
            c = f"{ctx}.tiles[{i}]"
            for k in ("filename", "ul_lat", "ul_lon", "size_px", "resolution_m"):
                _req(t, k, c)
            if isinstance(t, dict):
                check(isinstance(t.get("filename"), str), f"{c}.filename: string")
                check(_is_num(t.get("ul_lat")), f"{c}.ul_lat: number")
                check(_is_num(t.get("ul_lon")), f"{c}.ul_lon: number")
                check(isinstance(t.get("size_px"), int) and not isinstance(t.get("size_px"), bool), f"{c}.size_px: integer")
                check(_is_num(t.get("resolution_m")) and t.get("resolution_m", 0) > 0, f"{c}.resolution_m: positive number")
    # Additive, changelog 51 (aether_converter >= 0.2.14).
    validate_pbf_list(obj, ctx, True)
    # Additive, changelog 49 (aether_converter >= 0.2.13): the seam filter.
    if obj.get("seam_filter") is not None:
        check(isinstance(obj["seam_filter"], bool), f"{ctx}.seam_filter: boolean or null")
    # Additive, changelog 28 (aether_converter >= 0.2.6).
    if obj.get("tile_deadline_s") is not None:
        v = obj["tile_deadline_s"]
        check(_is_num(v) and 0 < v <= 86400, f"{ctx}.tile_deadline_s: number in (0, 86400]")
    if obj.get("repair_source_tiles") is not None:
        r = obj["repair_source_tiles"]
        check(isinstance(r, list), f"{ctx}.repair_source_tiles: array of [z, x, y]")
        if isinstance(r, list):
            for i, t in enumerate(r):
                check(isinstance(t, list) and len(t) == 3
                      and all(isinstance(v, int) and not isinstance(v, bool) and v >= 0 for v in t),
                      f"{ctx}.repair_source_tiles[{i}]: [z, x, y] of non-negative integers")
                if isinstance(t, list) and t and isinstance(obj.get("zoom"), int):
                    check(t[0] == obj["zoom"], f"{ctx}.repair_source_tiles[{i}]: z must equal zoom")


def validate_batch_links(path, ctx):
    with open(path, encoding="utf-8") as f:
        rows = 0
        for ln in f:
            s = ln.strip()
            if not s or s.startswith("#"):
                continue
            parts = [p.strip() for p in s.split(",")]
            check(len(parts) >= 5, f"{ctx}: row needs >=5 columns, got {len(parts)}: {s!r}")
            if len(parts) >= 5:
                check(parts[0] in ("S", "T"), f"{ctx}: col0 Type must be S or T, got {parts[0]!r}")
                for idx, name in ((2, "Latitude"), (3, "Longitude"), (4, "Altitude_meters")):
                    try:
                        float(parts[idx])
                    except ValueError:
                        check(False, f"{ctx}: {name} not numeric: {parts[idx]!r}")
                if len(parts) >= 6:
                    check(parts[5].upper() in MODES, f"{ctx}: Mode must be AGL/AMSL, got {parts[5]!r}")
                rows += 1
        check(rows >= 1, f"{ctx}: needs at least one data row")


# ── (b) Binary fixture parsers ───────────────────────────────────────────────

def validate_abt(path, ctx):
    with open(path, "rb") as f:
        data = f.read()
    check(len(data) >= 44, f"{ctx}: shorter than the 44-byte header")
    if len(data) < 44:
        return
    check(data[0:4] == b"AETH", f"{ctx}: bad magic {data[0:4]!r} (expected b'AETH')")
    version = struct.unpack_from("<H", data, 4)[0]
    width = struct.unpack_from("<H", data, 6)[0]
    ul_lat = struct.unpack_from("<d", data, 8)[0]
    ul_lon = struct.unpack_from("<d", data, 16)[0]
    scale_y = struct.unpack_from("<d", data, 24)[0]
    scale_x = struct.unpack_from("<d", data, 32)[0]
    base_elev = struct.unpack_from("<h", data, 40)[0]
    row_stride = struct.unpack_from("<H", data, 42)[0]

    check(version in (1, 2), f"{ctx}: version {version} not in (1,2)")
    check(width == 16, f"{ctx}: expected width 16, got {width}")
    expected_stride = (width * 2 + 255) & ~255
    check(row_stride == expected_stride,
          f"{ctx}: row_stride {row_stride} != 256-aligned expected {expected_stride}")
    check(base_elev == 0, f"{ctx}: R16SINT base_elev should be 0, got {base_elev}")
    check(-90.0 <= ul_lat <= 90.0, f"{ctx}: ul_lat {ul_lat} out of range")
    check(-180.0 <= ul_lon <= 180.0, f"{ctx}: ul_lon {ul_lon} out of range")
    check(scale_x > 0 and scale_y > 0, f"{ctx}: scales must be positive ({scale_x}, {scale_y})")

    payload = data[44:]
    check(len(payload) == row_stride * width,
          f"{ctx}: payload {len(payload)} != row_stride*height {row_stride * width}")

    # Spot-check the deterministic ramp: raw(row,col) == row*16 + col.
    if version == 1:
        for (row, col) in ((0, 0), (5, 3), (15, 15)):
            off = 44 + row * row_stride + col * 2
            raw = struct.unpack_from("<h", data, off)[0]
            check(raw == row * 16 + col, f"{ctx}: elevation@({row},{col}) raw {raw} != {row * 16 + col}")


def _get_bit(buf, row_bytes, x, y):
    return (buf[y * row_bytes + (x >> 3)] >> (7 - (x & 7))) & 1


def validate_bit(path, sidecar_path, ctx):
    with open(path, "rb") as f:
        data = f.read()
    with open(sidecar_path, encoding="utf-8") as f:
        meta = json.load(f)

    check(len(data) >= 24, f"{ctx}: shorter than the 24-byte footer")
    if len(data) < 24:
        return
    footer = data[-24:]
    index_offset = struct.unpack_from("<Q", footer, 0)[0]
    tile_count = struct.unpack_from("<Q", footer, 8)[0]
    magic = footer[16:20]
    reserved = struct.unpack_from("<I", footer, 20)[0]

    check(magic == b"ATIL", f"{ctx}: bad footer magic {magic!r} (expected b'ATIL')")
    check(reserved == 0, f"{ctx}: footer reserved should be 0, got {reserved}")
    check(tile_count == 1, f"{ctx}: expected 1 tile, got {tile_count}")
    check(index_offset < len(data), f"{ctx}: index_offset {index_offset} beyond EOF {len(data)}")

    # Sidecar cross-checks.
    check(meta.get("output_format") == "1BIT_LOS", f"{ctx}: sidecar output_format != 1BIT_LOS")
    check(meta.get("tile_format") == "TILED", f"{ctx}: sidecar tile_format != TILED")
    ts = meta.get("tile_size")
    check(ts == 512, f"{ctx}: sidecar tile_size != 512")
    dims = meta.get("dimensions", {})
    width = dims.get("width")
    height = dims.get("height")
    check(width == 512 and height == 512, f"{ctx}: sidecar dimensions != 512x512")
    check(isinstance(meta.get("geotransform"), list) and len(meta["geotransform"]) == 6,
          f"{ctx}: sidecar geotransform must have 6 numbers")
    check(meta.get("projection") == "EPSG:4326", f"{ctx}: sidecar projection != EPSG:4326")

    # Parse the single 20-byte index entry.
    e = index_offset
    tx = struct.unpack_from("<I", data, e)[0]
    ty = struct.unpack_from("<I", data, e + 4)[0]
    offset = struct.unpack_from("<Q", data, e + 8)[0]
    size = struct.unpack_from("<I", data, e + 16)[0]
    check((tx, ty) == (0, 0), f"{ctx}: index entry (tx,ty) {(tx, ty)} != (0,0)")

    tile_bytes = (512 * 512) // 8  # 32768
    row_bytes = 512 // 8           # 64, u32-aligned (512/32*4)
    check(size == tile_bytes, f"{ctx}: tile size {size} != 1BIT_LOS tile bytes {tile_bytes}")
    check(row_bytes == ((512 + 31) // 32) * 4, f"{ctx}: 1-bit row stride {row_bytes} not u32-aligned")
    check(offset + size <= len(data), f"{ctx}: tile block [{offset}:{offset + size}] beyond EOF {len(data)}")
    check(offset + size <= index_offset, f"{ctx}: tile block overlaps the index region")

    # Verify the deterministic pattern (diagonal + top-left 8x8 block).
    tile = data[offset:offset + size]
    for i in (0, 100, 511):
        check(_get_bit(tile, row_bytes, i, i) == 1, f"{ctx}: diagonal bit ({i},{i}) not set")
    check(_get_bit(tile, row_bytes, 3, 3) == 1, f"{ctx}: top-left block bit (3,3) not set")
    check(_get_bit(tile, row_bytes, 20, 5) == 0, f"{ctx}: off-pattern bit (20,5) unexpectedly set")


# ── (c) License-key structural parsers (contract §10) ────────────────────────
#
# The committed blobs are *decoded* (post-Base58) and have a ZERO-FILLED 64-byte
# signature region — a valid signature needs the vendor private key, which is by
# design absent from a public repo. So these checks cover structure only (length
# discriminator + payload offsets + the all-zero-fingerprint rule); they never
# verify the signature. Values below mirror tools/make_fixtures.py and
# fixtures/keys/README.md.

KEY_EXP_DAYS = 730           # big-endian 0x02DA (expires 2028-01-01, epoch 2026-01-01)
KEY_MAINT_DAYS = 365         # big-endian 0x016D (maintenance through 2027-01-01)
KEY_SEED = b"SEEDSEEDSEEDSEED"                    # 16 bytes, synthetic
KEY_MACHINE_ID = b"0123456789abcdef0123456789abcdef"
KEY_FINGERPRINT = hashlib.sha256(KEY_MACHINE_ID).digest()   # 32 bytes


def _parse_key_blob(data, ctx):
    """Structure-only parse of a decoded license blob. Returns
    ``(version, exp_days, maint_days, seed, fingerprint_or_None)`` or ``None``
    on a length that is neither 84 (v1) nor 116 (v2)."""
    n = len(data)
    # Length discriminator: 84 => v1, 116 => v2, anything else => malformed (§10).
    if n == 84:
        version, payload_len = 1, 20
    elif n == 116:
        version, payload_len = 2, 52
    else:
        check(False, f"{ctx}: decoded blob length {n} is neither 84 (v1) nor 116 (v2)")
        return None
    exp_days = struct.unpack_from(">H", data, 0)[0]      # big-endian u16
    maint_days = struct.unpack_from(">H", data, 2)[0]    # big-endian u16
    seed = data[4:20]
    check(len(seed) == 16, f"{ctx}: master_seed must be 16 bytes, got {len(seed)}")
    fingerprint = data[20:52] if version == 2 else None
    if version == 2:
        check(len(fingerprint) == 32, f"{ctx}: v2 fingerprint must be 32 bytes, got {len(fingerprint)}")
    # Signature is the final 64 bytes; present but intentionally NOT verified.
    sig = data[payload_len:]
    check(len(sig) == 64, f"{ctx}: Ed25519 signature region must be 64 bytes, got {len(sig)}")
    return version, exp_days, maint_days, seed, fingerprint


def validate_key_fixtures():
    # (filename, expected_version, expected_node_locked)
    cases = (
        ("v1_unsigned.blob", 1, None),
        ("v2_nodelock_unsigned.blob", 2, True),
        ("v2_unlocked_unsigned.blob", 2, False),
    )
    for name, want_ver, want_locked in cases:
        p = os.path.join(KEYS_DIR, name)
        if not check(os.path.exists(p), f"missing key fixture {name}"):
            continue
        with open(p, "rb") as f:
            data = f.read()
        parsed = _parse_key_blob(data, name)
        if parsed is None:
            continue
        version, exp_days, maint_days, seed, fingerprint = parsed
        check(version == want_ver, f"{name}: decoded as v{version}, expected v{want_ver}")
        check(exp_days == KEY_EXP_DAYS, f"{name}: exp_days {exp_days} != {KEY_EXP_DAYS}")
        check(maint_days == KEY_MAINT_DAYS, f"{name}: maint_days {maint_days} != {KEY_MAINT_DAYS}")
        check(seed == KEY_SEED, f"{name}: master_seed {seed!r} != {KEY_SEED!r}")
        if version == 2:
            is_locked = any(fingerprint)  # all-zero fingerprint => not node-locked (§10)
            check(bool(is_locked) == want_locked,
                  f"{name}: node-locked={bool(is_locked)}, expected {want_locked} "
                  f"(all-zero fingerprint => runs anywhere)")
            if want_locked:
                check(fingerprint == KEY_FINGERPRINT,
                      f"{name}: fingerprint != SHA-256(example machine-id)")
            else:
                check(fingerprint == b"\x00" * 32,
                      f"{name}: unlocked fixture must have an all-zero fingerprint")
        # Structure-only: the signature region must be the zero-filled placeholder.
        check(data[-64:] == b"\x00" * 64,
              f"{name}: signature region must be zero-filled (unsigned structural golden)")
        print(f"  checked {name}")


# ── (d) CLI output fixtures ──────────────────────────────────────────────────

PROBE_DTYPES = {"u8", "i8", "u16", "i16", "u32", "i32", "u64", "i64", "f32", "f64"}
PROBE_OK_FIELDS = ("width", "height", "bands", "dtype", "compression", "predictor", "tiled",
                   "tile_w", "tile_h", "epsg", "proj", "geotransform", "rotated", "pixel_is_point",
                   "nodata", "scale", "offset", "overviews", "ifd_offset", "last_chunk_end")
PROBE_REASONS = ("cannot open", "cannot stat", "not a regular file", "not a TIFF file", "corrupt TIFF",
                 "corrupt BigTIFF header", "truncated TIFF", "read error", "multi-band", "palette",
                 "sub-byte samples", "complex samples", "unsupported sample type",
                 "photometric interpretation", "no geotransform", "GCP georeferencing",
                 "non-finite geotransform", "user-defined CRS", "GDAL_NODATA", "GDAL_METADATA")


def _is_int(v):
    return isinstance(v, int) and not isinstance(v, bool)


def validate_probe_line(o, ctx):
    """One `aether_converter probe` line (aether-probe/1, §1.2)."""
    if not check(isinstance(o, dict), f"{ctx}: a probe line must be an object"):
        return
    check(o.get("schema") == "aether-probe/1", f"{ctx}: schema {o.get('schema')!r} != 'aether-probe/1'")
    for k in ("path", "ok", "size", "mtime", "mtime_ns"):
        _req(o, k, ctx)
    check(isinstance(o.get("path"), str), f"{ctx}: path must be a string")
    check(isinstance(o.get("ok"), bool), f"{ctx}: ok must be a boolean")
    for k in ("size", "mtime", "mtime_ns"):
        check(o.get(k) is None or _is_int(o.get(k)), f"{ctx}: {k} must be an integer or null")
    if isinstance(o.get("mtime"), int) and isinstance(o.get("mtime_ns"), int):
        check(abs(o["mtime_ns"] // 10**9 - o["mtime"]) <= 1, f"{ctx}: mtime and mtime_ns disagree")
    if o.get("ok") is False:
        r = o.get("reason")
        check(isinstance(r, str) and r.startswith(PROBE_REASONS), f"{ctx}: reason {r!r} has no documented prefix")
        check(not any(k in o for k in PROBE_OK_FIELDS), f"{ctx}: an ok:false line carries no header facts")
        return
    check("reason" not in o, f"{ctx}: an ok:true line has no reason")
    for k in PROBE_OK_FIELDS:
        _req(o, k, ctx)
    for k in ("width", "height", "tile_w", "tile_h", "predictor"):
        check(_is_int(o.get(k)) and o.get(k) >= 1, f"{ctx}: {k} must be a positive integer")
    check(o.get("bands") == 1, f"{ctx}: bands must be 1 on an ok:true line")
    _enum(o, "dtype", PROBE_DTYPES, ctx)
    c = o.get("compression")
    check(isinstance(c, dict) and _is_int(c.get("code")) and isinstance(c.get("name"), str),
          f"{ctx}: compression must be {{code: int, name: str}}")
    for k in ("tiled", "rotated", "pixel_is_point"):
        check(isinstance(o.get(k), bool), f"{ctx}: {k} must be a boolean")
    check(o.get("epsg") is None or _is_int(o.get("epsg")), f"{ctx}: epsg must be an integer or null")
    check(o.get("proj") is None or isinstance(o.get("proj"), str), f"{ctx}: proj must be a string or null")
    gt = o.get("geotransform")
    if check(isinstance(gt, list) and len(gt) == 6 and all(_is_num(v) for v in gt),
             f"{ctx}: geotransform must be 6 numbers"):
        check(o.get("rotated") == (gt[2] != 0 or gt[4] != 0), f"{ctx}: rotated disagrees with geotransform")
    nd = o.get("nodata")
    check(nd is None or _is_num(nd) or nd in ("nan", "inf", "-inf"),
          f"{ctx}: nodata must be a number, null, 'nan', 'inf' or '-inf'")
    for k in ("scale", "offset"):
        check(o.get(k) is None or _is_num(o.get(k)), f"{ctx}: {k} must be a number or null")
    check(_is_int(o.get("overviews")) and o.get("overviews") >= 0, f"{ctx}: overviews must be a count")
    check(_is_int(o.get("ifd_offset")) and o.get("ifd_offset") >= 8, f"{ctx}: ifd_offset must be >= 8")
    # Changelog 35: where the pixel data ends (> size = cut off behind the header).
    end = o.get("last_chunk_end")
    check(end is None or (_is_int(end) and end >= 0),
          f"{ctx}: last_chunk_end must be a non-negative integer or null")
    if o.get("tiled") is False:
        check(o.get("tile_w") == o.get("width"), f"{ctx}: a stripped file's tile_w is its width")


def validate_probe_output(path, ctx):
    if not check(os.path.exists(path), f"missing fixture {ctx}"):
        return
    with open(path, encoding="utf-8") as f:
        lines = f.read().splitlines()
    check(len(lines) > 0, f"{ctx}: empty")
    seen_ok = set()
    for i, line in enumerate(lines, 1):
        try:
            o = json.loads(line)
        except json.JSONDecodeError as ex:
            check(False, f"{ctx}:{i}: invalid JSON: {ex}")
            continue
        validate_probe_line(o, f"{ctx}:{i}")
        if isinstance(o, dict):
            seen_ok.add(o.get("ok"))
    check(seen_ok == {True, False}, f"{ctx}: the fixture must show both ok:true and ok:false lines")


# ── Driver ───────────────────────────────────────────────────────────────────

def main():
    print("== (a) JSON job fixtures ==")
    job_files = {
        "coverage_los.json": validate_job,
        "coverage_itm.json": validate_job,
        "batch_p2p.json": validate_job,
        "path.json": validate_job,
        "ingest_job.json": validate_ingest,
        "ingest_job_legacy.json": validate_ingest,
        "download_job.json": validate_download,
    }
    for name, fn in job_files.items():
        p = os.path.join(JOBS_DIR, name)
        if not check(os.path.exists(p), f"missing fixture {name}"):
            continue
        with open(p, encoding="utf-8") as f:
            try:
                obj = json.load(f)
            except json.JSONDecodeError as ex:
                check(False, f"{name}: invalid JSON: {ex}")
                continue
        fn(obj, name)
        print(f"  checked {name}")

    validate_batch_links(os.path.join(JOBS_DIR, "batch_links.csv"), "batch_links.csv")
    print("  checked batch_links.csv")

    print("== (b) binary format fixtures ==")
    validate_abt(os.path.join(FORMATS_DIR, "tiny_16x16.abt"), "tiny_16x16.abt")
    print("  checked tiny_16x16.abt")
    validate_bit(
        os.path.join(FORMATS_DIR, "tiny_los.bit"),
        os.path.join(FORMATS_DIR, "tiny_los.json"),
        "tiny_los.bit",
    )
    print("  checked tiny_los.bit + tiny_los.json")

    print("== (c) license-key structural fixtures ==")
    validate_key_fixtures()

    print("== (d) CLI output fixtures ==")
    validate_probe_output(os.path.join(OUTPUTS_DIR, "probe_output.jsonl"), "probe_output.jsonl")
    print("  checked probe_output.jsonl")

    print()
    if ERRORS:
        print(f"FAILED: {len(ERRORS)} problem(s):", file=sys.stderr)
        for e in ERRORS:
            print(f"  - {e}", file=sys.stderr)
        sys.exit(1)
    print("OK: all fixtures conform to the contract.")


if __name__ == "__main__":
    main()
