// rust/aether_converter/src/download.rs
//
// Async streaming XYZ terrain downloader → .abt directly.
// Uses reqwest (HTTP/2, connection pooling, true async I/O) with
// tokio for maximum download throughput.
// Processes tiles in strips to bound memory.

use anyhow::{Context, Result};
use byteorder::{LittleEndian, WriteBytesExt};
use futures::stream::{self, StreamExt};
use serde::Deserialize;
#[cfg(feature = "native")]
use std::fs::{self, File};
use std::io::Write;
#[cfg(feature = "native")]
use std::io::{BufWriter, Seek, SeekFrom};
#[cfg(feature = "native")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

// std::time::Instant panics on wasm32 — use a simple f64 (ms) wrapper instead.
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy)]
struct Instant(f64);

#[cfg(target_arch = "wasm32")]
impl Instant {
    fn now() -> Self { Self(js_sys::Date::now()) }
    fn elapsed(&self) -> std::time::Duration { wall_elapsed(self.0, js_sys::Date::now()) }
}

/// The time between two readings of `Date.now()`, in ms. That is the wall
/// clock, and a system may set it back while a run is under way (time sync, a
/// machine that wakes up); `from_secs_f64` panics on a negative duration, which
/// ended the run in a trap the page reported as "out of memory" (2026-12-22).
#[cfg(any(test, target_arch = "wasm32"))]
fn wall_elapsed(start_ms: f64, now_ms: f64) -> std::time::Duration {
    std::time::Duration::from_secs_f64(((now_ms - start_ms) / 1000.0).max(0.0))
}
#[cfg(feature = "native")]
use sysinfo::{Disks, System};
use tokio::sync::Semaphore;

// The raw source-tile cache of the CLI `download` (`cache_dir`, changelog
// 38). Native only: the wasm build neither compiles nor needs it.
#[cfg(feature = "native")]
mod tile_cache;
#[cfg(feature = "native")]
use tile_cache::{Cached, TileCache};

// The seam filter of the CLI `download` (`seam_filter`, changelog 49):
// samples of a mosaic seam turned into voids before the parent fill.
#[cfg(feature = "native")]
mod seam;
#[cfg(feature = "native")]
use seam::SEAM_VOID_M;

#[derive(Deserialize, Debug, Clone)]
pub struct DownloadJob {
    pub url_template: String,
    pub encoding: String,
    pub output_dir: PathBuf,
    pub tiles: Vec<SubTileSpec>,
    pub zoom: u32,
    pub max_connections: Option<usize>,
    /// Directory of `{z}_{x}_{y}.pbf` vector tiles to fuse onto the downloaded
    /// terrain, in the same encoding `IngestJob::buildings_pbf_dir` accepts.
    ///
    /// Optional and absent from older jobs, so existing callers are unaffected.
    /// Without it a caller that wants buildings has to abandon this downloader
    /// entirely and route terrain through a GeoTIFF export + ingest, which is
    /// one to two orders of magnitude slower.
    #[serde(default)]
    pub buildings_pbf_dir: Option<PathBuf>,
    /// File name inside `buildings_pbf_dir` whose existence declares the
    /// directory complete (additive, CONTRACT §9b, changelog 45;
    /// `aether_converter` 0.2.10), so a caller can fetch the building tiles
    /// WHILE this job downloads the terrain. With it the CLI `download` reads
    /// nothing in the directory before its buildings post-pass, and there
    /// first waits for `<buildings_pbf_dir>/<buildings_pbf_ready>` to exist
    /// (polled every 250 ms, for at most `buildings_pbf_wait_s`); a marker
    /// that never comes fails the run. Absent: the post-pass reads the
    /// directory as it finds it, as before. Full CLI runs only: repair jobs
    /// and the in-memory/WASM downloaders ignore it. See
    /// [`buildings_marker`] / [`wait_for_buildings_marker`].
    #[serde(default)]
    pub buildings_pbf_ready: Option<String>,
    /// How long the buildings post-pass waits for `buildings_pbf_ready` (or
    /// for the `buildings_pbf_list` file, changelog 51), in seconds
    /// (additive, changelog 45). Absent → [`BUILDINGS_WAIT_DEFAULT_S`]
    /// (1800). Read only together with one of those two.
    #[serde(default)]
    pub buildings_pbf_wait_s: Option<f64>,
    /// Absolute path of a UTF-8 text file naming, one per line, the building
    /// tile files (`{z}_{x}_{y}.pbf`) of `buildings_pbf_dir` the post-pass
    /// burns (additive, CONTRACT §9b, changelog 51; `aether_converter`
    /// 0.2.14): only those are read — the directory itself is never listed,
    /// so it may be a store of far more tiles. The file is also the ready
    /// signal, as `buildings_pbf_ready`'s marker is: the post-pass waits for
    /// it (polled every 250 ms, for at most `buildings_pbf_wait_s`), then
    /// reads it and decodes the listed tiles; a list that never comes, or a
    /// listed tile that is not in the directory, fails the run. Requires
    /// `buildings_pbf_dir`; excludes `buildings_pbf_ready`. CLI `download`
    /// full runs and repair jobs alike — a repair burns the listed tiles
    /// onto its repaired pixels and waits for the list as a full run does
    /// (it ignores only the marker); the in-memory/WASM downloaders ignore
    /// it.
    #[serde(default)]
    pub buildings_pbf_list: Option<PathBuf>,
    /// Optional fetch region of interest (degrees). When present, only the
    /// source tiles intersecting this box are downloaded and decoded; every
    /// pixel outside keeps the pre-filled `VOID_ELEV` sentinel. The output
    /// tile grid, geometry and `.abt` layout are unchanged — this trims the
    /// fetch set, nothing else. Callers pass the area they actually need
    /// (the web passes its simulation bbox inflated by 2 %, covering the
    /// engine's own 1 % bounds margin), because the grid-derived rectangle
    /// can span far more ground than the request (a 2048 px output tile at
    /// 90 m covers 184 km).
    ///
    /// Additive and absent from older jobs (CONTRACT §9b). Supported by the
    /// in-memory downloader only; the file-based `run_download` rejects it,
    /// because its writer produces sparse files whose unwritten rows would
    /// read as 0 m sea level instead of void.
    #[serde(default)]
    pub fetch_bounds: Option<FetchBounds>,
    /// URL template (`{z}`/`{x}`/`{y}`) of vector tiles in the OpenMapTiles
    /// schema whose layer `water` says where the sea is (additive, CONTRACT
    /// §9b, changelog 54; `aether_converter` 0.2.16). With it every source
    /// sample below 0 m that an `ocean` polygon reaches, and no `lake`, reads
    /// as 0 m before the samples are averaged into cells ([`crate::sea`]):
    /// AWS Terrarium carries the sea floor. Only tiles with something below
    /// 0 m cost a request. A vector tile that cannot be read leaves its
    /// terrain as the source has it; the caller learns how many through
    /// progress phase 3.
    ///
    /// In-memory downloader only; the file-based `run_download` rejects it
    /// rather than leave a caller believing its sea is level.
    #[serde(default)]
    pub sea_pbf_template: Option<String>,
    /// Source tiles `[z, x, y]` to re-fetch into the job's EXISTING `.abt`
    /// files (additive, CONTRACT §9b, changelog 28; `aether_converter`
    /// 0.2.6+). When present, the CLI `download` fetches only these tiles
    /// (normal retry / parent-fill rules) and rewrites only the output pixels
    /// they fully determine; every other byte of every file stays as it was.
    /// See [`run_repair_async`].
    #[serde(default)]
    pub repair_source_tiles: Option<Vec<[u32; 3]>>,
    /// Per-source-tile wall-clock cap in seconds across all attempts,
    /// back-offs and `Retry-After` waits (additive, changelog 28). Absent →
    /// [`TILE_DEADLINE`] (20 s since changelog 30). CLI `download` only.
    #[serde(default)]
    pub tile_deadline_s: Option<f64>,
    /// Directory of the raw source-tile cache (additive, CONTRACT §9b,
    /// changelog 38; `aether_converter` 0.2.8). Absent, null or empty: no
    /// cache, the run is exactly as before. Set: every source tile is looked
    /// up in `<cache_dir>/<service_key>/z<zoom>/x<x>_y<y/256>.pack` before any
    /// request, and every answer the run fetches that is worth keeping — an
    /// HTTP 200 body that decoded, or a 404 — is written into it, so later
    /// jobs (any zoom, any service) fetch only what it lacks; since 0.2.9 a
    /// tile without an entry is derived from the cached tiles of up to four
    /// finer zooms when they cover it (changelog 40, `TileCache::derive`).
    /// A directory that cannot be used is a warning, never an error. CLI
    /// `download` only (incl. repair jobs, which refetch their listed tiles
    /// and rewrite their entries); the in-memory and browser downloaders
    /// ignore it. See `download/tile_cache.rs`.
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// The seam filter (additive, CONTRACT §9b, changelog 49;
    /// `aether_converter` 0.2.13). Absent, `null` or `true`: every Terrarium
    /// tile of zoom 11 or finer the CLI `download` decodes — fetched, from
    /// the cache, derived, or a parent of the backfill — has the samples of
    /// a mosaic seam (both row or both column neighbours more than 2,200 m
    /// higher) turned into voids, which the parent fill then fills from the
    /// coarser zooms (`download/seam.rs`). `false`: off — the decode of
    /// 0.2.12, for A/B runs. Mapbox jobs, the in-memory and the browser
    /// downloaders are never filtered.
    #[serde(default)]
    pub seam_filter: Option<bool>,
}

impl DownloadJob {
    /// What the buildings post-pass of a full CLI run burns, `None` without
    /// a `buildings_pbf_dir`: the whole directory, or the tiles its
    /// `buildings_pbf_list` names there (changelog 51).
    #[cfg(feature = "native")]
    fn pbf_source(&self) -> Option<crate::buildings::PbfSource> {
        let dir = self.buildings_pbf_dir.clone()?;
        Some(match &self.buildings_pbf_list {
            Some(list) => crate::buildings::PbfSource::List { list: list.clone(), dir },
            None => crate::buildings::PbfSource::Dir(dir),
        })
    }
}

/// Region of interest for [`DownloadJob::fetch_bounds`], in degrees.
// dead_code: the CLI binary never reaches the in-memory path, so its
// reachability pass flags these pub fields; the lib (WASM) reads them all.
#[allow(dead_code)]
#[derive(Deserialize, Debug, Clone, Copy)]
pub struct FetchBounds {
    pub south: f64,
    pub north: f64,
    pub west: f64,
    pub east: f64,
}

#[derive(Deserialize, Debug, Clone)]
pub struct SubTileSpec {
    pub filename: String,
    pub ul_lat: f64,
    pub ul_lon: f64,
    pub size_px: u32,
    pub resolution_m: f64,
}

// -- Tile math ----------------------------------------------------------------

pub fn lon2tx(lon: f64, z: u32) -> u32 {
    let n = 2f64.powi(z as i32);
    ((lon + 180.0) / 360.0 * n).floor().max(0.0) as u32
}
pub fn lat2ty(lat: f64, z: u32) -> u32 {
    let n = 2f64.powi(z as i32);
    let r = lat.to_radians();
    ((1.0 - r.tan().asinh() / std::f64::consts::PI) / 2.0 * n).floor().max(0.0) as u32
}
pub fn ty2lat(y: u32, z: u32) -> f64 {
    let n = 2f64.powi(z as i32);
    (std::f64::consts::PI * (1.0 - 2.0 * y as f64 / n)).sinh().atan().to_degrees()
}
pub fn tx2lon(x: u32, z: u32) -> f64 {
    let n = 2f64.powi(z as i32);
    x as f64 / n * 360.0 - 180.0
}

// -- Decode -------------------------------------------------------------------

#[inline]
pub fn dec_terrarium(r: u8, g: u8, b: u8) -> f32 {
    (r as f32 * 256.0 + g as f32 + b as f32 / 256.0) - 32768.0
}
#[inline]
pub fn dec_mapbox(r: u8, g: u8, b: u8) -> f32 {
    -10000.0 + (r as f32 * 6553.6 + g as f32 * 25.6 + b as f32 * 0.1)
}

/// The Terrarium RGB of `v` metres, the inverse of [`dec_terrarium`]:
/// `v = (R·256 + G + B/256) − 32768`, i.e. `k = R·65536 + G·256 + B =
/// (v + 32768)·256` rounded to the nearest integer (ties up) and clamped to
/// `0 ..= 2²⁴ − 1`. [`dec_terrarium`] is exact in f32 (every `k / 256 −
/// 32768` is representable), so the round trip is exact:
/// `enc_terrarium(dec_terrarium(r, g, b) as f64) == [r, g, b]` for every
/// triple. NaN encodes as `0, 0, 0` (−32768 m, Terrarium's void). Used by the
/// raw source-tile cache to store the tiles it derives (changelog 40).
pub fn enc_terrarium(v: f64) -> [u8; 3] {
    let k = ((v + 32768.0) * 256.0).round().clamp(0.0, 16_777_215.0);
    let k = if k.is_nan() { 0 } else { k as u32 };
    [(k >> 16) as u8, (k >> 8) as u8, k as u8]
}

/// The Mapbox Terrain-RGB of `v` metres, the inverse of [`dec_mapbox`]:
/// `v = −10000 + (R·65536 + G·256 + B)·0.1`. [`dec_mapbox`] rounds in f32,
/// so its value for `n = R·65536 + G·256 + B` can sit a little off
/// `−10000 + n/10`; of `n = round((v + 10000)·10)` (clamped to
/// `0 ..= 2²⁴ − 1`) and its neighbours within ±4 the one whose DECODED value
/// is nearest `v` wins (on a tie the lower `n`). Every value the decoder
/// produces therefore comes back exactly: `dec_mapbox(enc_mapbox(v)) == v`
/// for `v = dec_mapbox(r, g, b)`, checked for all 2²⁴ triples (the f32
/// rounding moves `n` by at most 2) — and as the same triple for every
/// `n < 10 485 763` (below +1 038 576 m; above, the decoder maps some
/// neighbouring `n` to one f32 and any of them is returned). NaN encodes as
/// `0, 0, 0` (−10000 m; Mapbox has no void value). Used by the raw
/// source-tile cache to store the tiles it derives (changelog 40).
pub fn enc_mapbox(v: f64) -> [u8; 3] {
    const MAX: i64 = (1 << 24) - 1;
    let rgb = |n: i64| [(n >> 16) as u8, (n >> 8) as u8, n as u8];
    let n0 = ((v + 10000.0) * 10.0).round().clamp(0.0, MAX as f64);
    if n0.is_nan() {
        return [0, 0, 0];
    }
    let n0 = n0 as i64;
    let mut best = (f64::INFINITY, n0);
    for n in (n0 - 4).max(0)..=(n0 + 4).min(MAX) {
        let [r, g, b] = rgb(n);
        let err = (dec_mapbox(r, g, b) as f64 - v).abs();
        if err < best.0 {
            best = (err, n);
        }
    }
    rgb(best.1)
}

/// Marks a decode failure that condemns the whole run rather than one tile.
///
/// Tile geometry is a property of the *service*: a source that answers with a
/// non-square or a 16-bit tile answers every request that way, so counting it
/// as one lost tile and carrying on assembles nothing but folded or garbage
/// terrain. Both the retry classifier and the assembly loop key off this
/// prefix — the first tile carrying it stops the run naming what arrived.
pub const TILE_GEOMETRY_ERR: &str = "XYZ tile geometry";

/// The tile edge assumed before any tile has been decoded — the XYZ default.
const DEFAULT_TILE_PX: usize = 256;

/// The largest tile edge a service is assumed to serve, for sizing estimates
/// made before the first tile arrives. MapTiler's `@2x` terrain-RGB is 512.
const MAX_TILE_PX: usize = 512;

/// The largest tile edge [`decode_tile`] accepts, checked from the header
/// before any pixel buffer is allocated. Terrain services serve 256 or 512 px
/// (some `@2x` variants 1024); a larger edge is refused as tile geometry
/// ([`TILE_GEOMETRY_ERR`]) rather than decoded into a buffer the header
/// alone sized — a 58 KB PNG claiming 4096² costs 64 MiB, a 16383² WebP 1 GiB.
pub const MAX_TILE_EDGE_PX: usize = 4096;

/// The largest response body one tile or building-PBF request may deliver,
/// and the largest a gzipped PBF may inflate to ([`crate::mvt::maybe_gunzip`]).
/// Real terrain tiles are below ~2 MB and vector tiles below ~4 MB; past this
/// the body is refused (a declared `Content-Length` before reading, a
/// streamed body as soon as it grows past it) instead of being buffered.
pub const MAX_TILE_BODY_BYTES: usize = 64 << 20;

/// A tile response body larger than [`MAX_TILE_BODY_BYTES`]. Never retried
/// ([`is_retryable`]); classed `decode` ([`FetchFailure::of`]) — the server
/// answered, with nothing usable as a tile.
#[derive(Debug)]
struct TileBodyTooLarge {
    /// The size seen: the declared `Content-Length`, or what had arrived.
    bytes: u64,
    declared: bool,
}

impl std::fmt::Display for TileBodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = if self.declared { "declared Content-Length" } else { "body" };
        write!(
            f,
            "tile body refused before decode: {what} {} bytes exceeds the {MAX_TILE_BODY_BYTES}-byte limit",
            self.bytes
        )
    }
}

impl std::error::Error for TileBodyTooLarge {}

/// `Err` when a declared `Content-Length` is over [`MAX_TILE_BODY_BYTES`].
fn check_declared_body_len(declared: Option<u64>) -> Result<()> {
    match declared {
        Some(n) if n > MAX_TILE_BODY_BYTES as u64 => {
            Err(TileBodyTooLarge { bytes: n, declared: true }.into())
        }
        _ => Ok(()),
    }
}

/// The most a response's declared length may reserve up front. A body grows
/// as it arrives; the hint only saves the first reallocations. It must stay
/// small: a run holds up to `max_connections` (default 256) bodies at once,
/// so a hint of the full cap let a server reserve 256 x 64 MiB with headers
/// alone, without sending a byte of body. (Native only: in the browser the
/// fetch API buffers the body itself.)
#[cfg(not(target_arch = "wasm32"))]
const BODY_HINT_MAX_BYTES: usize = 1 << 20;

/// The capacity to start a body buffer with, given the declared length.
#[cfg(not(target_arch = "wasm32"))]
fn body_capacity_hint(declared: Option<u64>) -> usize {
    declared.unwrap_or(0).min(BODY_HINT_MAX_BYTES as u64) as usize
}

/// `Err` when a body of `len` bytes (so far) is over [`MAX_TILE_BODY_BYTES`].
fn check_body_len(len: usize) -> Result<()> {
    if len > MAX_TILE_BODY_BYTES {
        return Err(TileBodyTooLarge { bytes: len as u64, declared: false }.into());
    }
    Ok(())
}

/// Read a whole response body, refusing one over [`MAX_TILE_BODY_BYTES`]:
/// up front when its `Content-Length` says so, else as soon as the bytes
/// that arrived exceed it (a chunked or close-delimited body has no length).
#[cfg(not(target_arch = "wasm32"))]
async fn read_body_capped(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    check_declared_body_len(resp.content_length())?;
    let mut body = Vec::with_capacity(body_capacity_hint(resp.content_length()));
    while let Some(c) = resp.chunk().await? {
        check_body_len(body.len().saturating_add(c.len()))?;
        body.extend_from_slice(&c);
    }
    Ok(body)
}

/// Decode one terrain tile — PNG or WebP — into metres, with the square tile
/// edge it came at.
///
/// The format is read from the bytes, never from the URL or a content type:
/// AWS Terrarium serves PNG, Mapterhorn serves lossless WebP (`VP8L`) under the
/// same Terrarium encoding, MapTiler's Terrain-RGB v2 serves WebP as well. A
/// job therefore carries no format field and a source may switch formats
/// without anyone noticing.
///
/// The edge is returned rather than assumed: MapTiler's terrain-RGB v1 serves
/// **512 px** (`"scale": "2.000000"`) tiles where AWS Terrarium serves 256, and
/// indexing a 512-wide tile with a 256-wide row stride folds it in half — the
/// west half onto the even output rows, the east half onto the odd ones. That
/// produced terrain off by ~555 m at p95 while looking entirely plausible.
///
/// Anything this cannot read as 8-bit RGB(A) is refused instead of being
/// decoded into confident nonsense: a non-square tile has no assembly stride,
/// and a 16-bit tile puts two bytes where the decoder reads one channel.
pub fn decode_tile(body: &[u8], dec: fn(u8, u8, u8) -> f32) -> Result<(Vec<f32>, usize)> {
    if body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        return decode_webp(body, dec);
    }
    let decoder = png::Decoder::new(std::io::Cursor::new(body));
    let mut reader = decoder.read_info()?;
    let info = reader.info().clone();
    check_tile_edge(info.width as usize, info.height as usize)?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buf)?;
    let bytes = &buf[..frame.buffer_size()];
    let (w, h) = (info.width as usize, info.height as usize);
    if w != h || w == 0 {
        anyhow::bail!("{TILE_GEOMETRY_ERR}: tile is {w}x{h} px; XYZ tiles must be square");
    }
    if info.bit_depth != png::BitDepth::Eight {
        anyhow::bail!(
            "{TILE_GEOMETRY_ERR}: tile is {}-bit; XYZ terrain tiles must be 8 bits per channel",
            info.bit_depth as u8
        );
    }
    let ch = if info.color_type == png::ColorType::Rgba { 4 } else { 3 };
    Ok((samples_to_metres(bytes, w, h, ch, dec), w))
}

/// The WebP arm of [`decode_tile`]. `image-webp` always hands back 8-bit
/// RGB(A), so only the square check applies; its errors are prefixed
/// `WebP decode error` so the retry classifier files them as decode, not network.
fn decode_webp(body: &[u8], dec: fn(u8, u8, u8) -> f32) -> Result<(Vec<f32>, usize)> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(body))
        .map_err(|e| anyhow::anyhow!("WebP decode error: {e}"))?;
    let (w, h) = decoder.dimensions();
    let (w, h) = (w as usize, h as usize);
    check_tile_edge(w, h)?;
    if w != h || w == 0 {
        anyhow::bail!("{TILE_GEOMETRY_ERR}: tile is {w}x{h} px; XYZ tiles must be square");
    }
    let ch = if decoder.has_alpha() { 4 } else { 3 };
    let n = decoder
        .output_buffer_size()
        .ok_or_else(|| anyhow::anyhow!("WebP decode error: output size overflows"))?;
    let mut buf = vec![0u8; n];
    decoder
        .read_image(&mut buf)
        .map_err(|e| anyhow::anyhow!("WebP decode error: {e}"))?;
    Ok((samples_to_metres(&buf, w, h, ch, dec), w))
}

/// Refuse, from the header alone, a tile whose edge is over
/// [`MAX_TILE_EDGE_PX`] — before the decoder allocates its output buffer.
fn check_tile_edge(w: usize, h: usize) -> Result<()> {
    if w.max(h) > MAX_TILE_EDGE_PX {
        anyhow::bail!(
            "{TILE_GEOMETRY_ERR}: tile is {w}x{h} px; XYZ tile edges above {MAX_TILE_EDGE_PX} px are refused"
        );
    }
    Ok(())
}

/// Interleaved 8-bit samples (`ch` per pixel, RGB first) → metres via `dec`.
fn samples_to_metres(
    bytes: &[u8], w: usize, h: usize, ch: usize, dec: fn(u8, u8, u8) -> f32,
) -> Vec<f32> {
    let mut out = vec![0.0f32; w * h];
    for i in 0..w * h {
        let o = i * ch;
        if o + 2 < bytes.len() {
            out[i] = dec(bytes[o], bytes[o + 1], bytes[o + 2]);
        }
    }
    out
}

/// What a derived Terrarium body (raw tile cache, status 3) stores for a
/// sample the seam filter voided — RGB `0, 0, 1`, a void to every decoder
/// (−32767.996 m, below `NODATA_M`), where the service's own void is
/// `0, 0, 0` (changelog 49). [`TileDecoder::decode`] reads it back as
/// [`SEAM_VOID_M`], so a seam void stays one across runs.
#[cfg(feature = "native")]
const SEAM_VOID_RGB: [u8; 3] = [0, 0, 1];

/// How a CLI `download` run turns tile bytes into samples: the encoding's
/// decoder, and whether the seam filter (changelog 49, [`seam`]) runs on
/// every tile it decodes. Every decode of the run's tiles goes through
/// [`Self::decode`] — fetched, cached, the children a derived tile is built
/// from, the parent fill's coarser tiles — so the filter has one place.
#[cfg(feature = "native")]
#[derive(Clone, Copy)]
struct TileDecoder {
    dec: fn(u8, u8, u8) -> f32,
    /// The seam filter is on: a Terrarium job without `seam_filter: false`.
    seam: bool,
}

#[cfg(feature = "native")]
impl TileDecoder {
    /// The job's decoder: its encoding (an unknown one is an error) and
    /// `seam_filter` (absent → on; Terrarium only — a Mapbox tile has no
    /// void value and its services were not surveyed).
    fn of(job: &DownloadJob) -> Result<Self> {
        let enc = job.encoding.to_lowercase();
        let dec: fn(u8, u8, u8) -> f32 = match enc.as_str() {
            "terrarium" => dec_terrarium,
            "mapbox" => dec_mapbox,
            o => anyhow::bail!("Unknown encoding '{o}'"),
        };
        Ok(TileDecoder { dec, seam: enc == "terrarium" && job.seam_filter.unwrap_or(true) })
    }

    /// The decoder without the seam filter (tests; callers outside a run).
    #[cfg_attr(not(test), allow(dead_code))]
    fn plain(dec: fn(u8, u8, u8) -> f32) -> Self {
        TileDecoder { dec, seam: false }
    }

    /// [`decode_tile`], then — with the filter on — a derived body's
    /// [`SEAM_VOID_RGB`] samples back to [`SEAM_VOID_M`] (`derived`: the
    /// body is a status-3 entry of the raw tile cache) and the seam filter
    /// over the zoom-`zoom` tile ([`Self::filter`]).
    fn decode(&self, body: &[u8], zoom: u32, derived: bool) -> Result<(Vec<f32>, usize)> {
        let (mut grid, edge) = decode_tile(body, self.dec)?;
        if self.seam {
            if derived {
                let marked = (self.dec)(SEAM_VOID_RGB[0], SEAM_VOID_RGB[1], SEAM_VOID_RGB[2]);
                for v in grid.iter_mut().filter(|v| **v == marked) {
                    *v = SEAM_VOID_M;
                }
            }
            self.filter(&mut grid, edge, zoom);
        }
        Ok((grid, edge))
    }

    /// The seam filter over a decoded or derived zoom-`zoom` tile: its seam
    /// samples become [`SEAM_VOID_M`]; returns how many. Nothing when the
    /// filter is off, or below [`seam::SEAM_MIN_ZOOM`].
    fn filter(&self, grid: &mut [f32], edge: usize, zoom: u32) -> usize {
        if self.seam { seam::void_seam_notches(grid, edge, zoom) } else { 0 }
    }
}

// Terrarium NODATA backfill ---------------------------------------------------
//
// Terrarium has NODATA voids at high zoom — whole or partial blank tiles
// (RGB 0,0,0 -> -32768 m) where the COARSER parent tile still holds real data
// (verified: 14/8646/5700 is blank but its 13/4323/2850 parent is full).
// Passing those through bakes a -16 km pit that renders as a stripe. Instead,
// replace only the void pixels with the correctly-mapped (upsampled) parent
// pixel, climbing z-1, z-2, ... until filled or MIN_ZOOM is reached.

const NODATA_M: f32 = -11000.0; // below the deepest ocean -> anything lower is a void
const NODATA_FILL_MIN_ZOOM: u32 = 6;

/// The assembly-grid value for "no tile ever covered this sample".
///
/// Distinct from a source void (a blank Terrarium pixel, ~-32768 m) only in
/// magnitude, and far below [`NODATA_M`], so the void-exclusion in [`avg_cell`]
/// already keeps it out of any mean it shares a footprint with. It exists so
/// that a tile which never arrived reads as *absent* rather than as 0 m: 0 is a
/// perfectly valid sea-level elevation, and writing it marks fabricated ocean
/// as real ground that no consumer can tell from surveyed terrain.
const NO_TILE_M: f32 = -1.0e30;

/// The `.abt` no-data sentinel, shared with the ingest path — one convention
/// for "no terrain here" across both writers (§6 of the contract).
use crate::ingest::VOID_ELEV;
/// The floor a `[Tile] … voids=` count takes in (changelog 46; CLI only).
#[cfg(feature = "native")]
use crate::ingest::VOID_FLOOR;

// Assembly resampling ---------------------------------------------------------
//
// An output cell covers `resolution_m / (tile ground sample distance)` source
// samples, and `tile_zoom` picks a zoom slightly FINER than the target, so that
// ratio sits just above 1 — a footprint of one or two samples per axis. Taking
// one of them and dropping the rest (what the nearest-neighbour lookup here used
// to do) aliases the discarded samples into the tile as speckle, so the cell is
// area-averaged over its whole footprint instead.

/// The half-open span of source samples whose **centres** fall inside `[lo, hi)`,
/// in source-sample units, clipped to `[0, n)`.
///
/// Sample `i` covers `[i, i+1)` and is centred at `i + 0.5`, so the cell owns
/// `round(lo) .. round(hi)`. An empty span means the output cell is finer than
/// the source: it falls back to the single sample **containing** the cell's
/// centre, which is the continuous limit of the same rule — at ratio 1 the one
/// sample whose centre is inside the cell is the one containing the cell's
/// centre, so nothing jumps as the ratio crosses 1.
///
/// The old lookup rounded the centre's grid coordinate to an index instead
/// (`((lon - gul_lon) / gpx).round()`), which reads a grid whose samples are
/// centred on integers. The assembly grid is not that grid — column `i` covers
/// `[i, i+1)` — so that lookup sat half a source sample east of, and south of,
/// where it belonged. Correcting it moves the sampled point, so `.abt` bytes
/// change for that reason as well as for the averaging.
#[inline]
fn grid_span(lo: f64, hi: f64, n: usize) -> (usize, usize) {
    // The nudge decides a sample centre that lands exactly on a cell edge the
    // same way every time, instead of leaving it to the last bit of the
    // coordinate arithmetic; adjacent cells share the edge, so the spans still
    // tile. A billionth of a sample is far below any real geometry.
    const EPS: f64 = 1e-9;
    let start = (lo + 0.5 + EPS) as usize;
    let end = ((hi + 0.5 + EPS) as usize).min(n);
    if start < end {
        return (start, end);
    }
    let c = (lo + hi) * 0.5;
    if c >= 0.0 {
        let i = c as usize;
        if i < n {
            return (i, i + 1);
        }
    }
    (0, 0)
}

/// The source rows of an `n`-row tile-row that one output row covers.
///
/// `n` is the decoded tile edge, not a constant: a 512 px `@2x` tile carries
/// twice the rows a 256 px one does over the same ground.
///
/// Callers only reach this for an output row whose centre lies inside the
/// tile-row, so an empty span is a floating-point edge case at the boundary;
/// it resolves to the clamped nearest row, as the old `.round().min(255)` did.
/// A footprint that reaches past the tile-row is clipped to it — the row is
/// averaged over the part of its footprint this tile-row holds, because the
/// assembly only ever has one tile-row of the grid in memory.
#[inline]
fn tile_row_span(lo: f64, hi: f64, n: usize) -> (usize, usize) {
    let (a, b) = grid_span(lo, hi, n);
    if a < b {
        (a, b)
    } else {
        let c = (((lo + hi) * 0.5) as usize).min(n.saturating_sub(1));
        (c, c + 1)
    }
}

/// Per-output-column source spans into the assembly grid, built once per tile.
///
/// Column `x` covers `[ul_lon + x*pd, ul_lon + (x+1)*pd)`; `gul_lon`/`gpx` place
/// and scale the grid. A column whose footprint misses the grid entirely gets an
/// empty span, which [`avg_cell`] writes as the `-9999` void sentinel — the same
/// thing a tile that never arrived writes.
fn x_span_table(
    sz: usize, ul_lon: f64, pd: f64, gul_lon: f64, gpx: f64, gw: usize,
) -> Vec<(u32, u32)> {
    (0..sz)
        .map(|x| {
            let lo = (ul_lon + x as f64 * pd - gul_lon) / gpx;
            let hi = (ul_lon + (x + 1) as f64 * pd - gul_lon) / gpx;
            let (a, b) = grid_span(lo, hi, gw);
            (a as u32, b as u32)
        })
        .collect()
}

/// Metres to the `.abt` half-metre unit, rounding half away from zero.
///
/// The same value `(v * 2.0).round() as i16` produces, without the libm call
/// `f32::round` lowers to on a baseline x86-64 target — this runs once per
/// output pixel of every tile. Adding the half is exact here: an elevation in
/// half-metres is far below the 2^24 at which an `f32` stops holding integers.
#[inline(always)]
fn half_metres(v: f32) -> i16 {
    let t = v * 2.0;
    (t + if t >= 0.0 { 0.5 } else { -0.5 }) as i16
}

/// Area-average one output cell out of the assembly grid, in half-metres.
///
/// Voids are excluded from the mean rather than averaged into it: a Terrarium
/// pixel the parent-tile backfill could not repair is ~-32768 m, a sample no
/// tile ever covered is [`NO_TILE_M`], and letting either into a mean would drag
/// the whole cell into a pit. A cell with nothing but voids under it, and a cell
/// whose footprint misses the grid entirely, are written as the `-9999`
/// [`VOID_ELEV`] sentinel — **not** as 0 m, which is a valid sea-level elevation
/// and would present a tile that never downloaded as real ocean.
///
/// One-sample cells (the target finer than the source) skip the accumulator
/// entirely, so they cost what the nearest-neighbour lookup cost.
#[inline(always)]
fn avg_cell(grid: &[f32], gw: usize, c0: usize, c1: usize, r0: usize, r1: usize) -> i16 {
    if c0 >= c1 {
        return VOID_ELEV;
    }
    if c1 - c0 == 1 && r1 - r0 == 1 {
        let v = grid[r0 * gw + c0];
        return if v <= NODATA_M { VOID_ELEV } else { half_metres(v) };
    }
    // Sum and track the minimum in one branchless pass. A void is far below any
    // terrain, so the minimum alone says whether one is present, and the
    // exclusion pass then runs only for the handful of cells that touch one.
    let mut sum = 0.0f32;
    let mut lo = f32::MAX;
    for r in r0..r1 {
        let off = r * gw;
        for &v in &grid[off + c0..off + c1] {
            sum += v;
            lo = lo.min(v);
        }
    }
    let n = (r1 - r0) * (c1 - c0);
    if lo > NODATA_M {
        return half_metres(sum * recip(n));
    }
    let mut vsum = 0.0f32;
    let mut cnt = 0u32;
    for r in r0..r1 {
        let off = r * gw;
        for &v in &grid[off + c0..off + c1] {
            if v > NODATA_M {
                vsum += v;
                cnt += 1;
            }
        }
    }
    if cnt == 0 {
        return VOID_ELEV;
    }
    half_metres(vsum * recip(cnt as usize))
}

/// One `.abt` row of void, padded to `stride` — what a row no tile covered
/// looks like on disk.
///
/// The `size_px * 2` payload bytes are the `-9999` sentinel; the stride padding
/// stays zero, because it is alignment slack and not pixel data (§6 of the
/// contract puts the row payload at `44 + row*stride`, `size_px` samples wide).
fn void_row_bytes(size_px: usize, stride: usize) -> Vec<u8> {
    let mut row = vec![0u8; stride];
    let void = VOID_ELEV.to_le_bytes();
    for x in 0..size_px {
        row[x * 2..x * 2 + 2].copy_from_slice(&void);
    }
    row
}

/// Bring an output `.abt` of `sz` rows of `stride` bytes to full length with
/// void rows ([`void_row_bytes`]): the rows after the last one the assembly
/// wrote, which no tile-row covered. `AbtWriter::create` skips the `set_len`
/// pre-allocation, and `set_len`'s zeros would read as 0 m sea level.
/// Returns the number of rows written — each wholly void, for the tile's
/// `[Tile] … voids=` count (changelog 46).
#[cfg(feature = "native")]
fn fill_tail_with_void(mut f: &File, sz: usize, stride: usize) -> Result<u64> {
    let expected = 44 + stride as u64 * sz as u64;
    let actual = f.metadata()?.len();
    if actual >= expected {
        return Ok(0);
    }
    // Rows are written whole, so the tail starts on a row boundary;
    // a partial one (an interrupted flush) is rewritten from its start.
    let written = actual.saturating_sub(44) / stride as u64;
    let row = void_row_bytes(sz, stride);
    f.seek(SeekFrom::Start(44 + written * stride as u64))?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    for _ in written..sz as u64 {
        w.write_all(&row)?;
    }
    w.flush()?;
    Ok(sz as u64 - written)
}

/// `1.0 / n`, from a table for the small counts a footprint actually has.
#[inline(always)]
fn recip(n: usize) -> f32 {
    const R: [f32; 17] = [
        0.0, 1.0, 1.0 / 2.0, 1.0 / 3.0, 1.0 / 4.0, 1.0 / 5.0, 1.0 / 6.0, 1.0 / 7.0,
        1.0 / 8.0, 1.0 / 9.0, 1.0 / 10.0, 1.0 / 11.0, 1.0 / 12.0, 1.0 / 13.0,
        1.0 / 14.0, 1.0 / 15.0, 1.0 / 16.0,
    ];
    if n < R.len() { R[n] } else { 1.0 / n as f32 }
}

/// One fetch + decode of a single zoom-`zoom` tile (no retry) -> (grid,
/// tile edge), or None; with `keep`, also the answer the raw source-tile
/// cache keeps of it (changelog 38): the body when it decoded — as it
/// arrived, before the seam filter — [`Cached::NoTile`] for a 404, nothing
/// for any other outcome.
#[cfg(feature = "native")]
async fn fetch_decode_raw(
    client: &reqwest::Client, url: &str, decoder: TileDecoder, zoom: u32, keep: bool,
) -> (Option<(Vec<f32>, usize)>, Option<Cached>) {
    let Ok(resp) = client.get(url).send().await else { return (None, None) };
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return (None, keep.then_some(Cached::NoTile));
    }
    if !resp.status().is_success() {
        return (None, None);
    }
    let Ok(body) = read_body_capped(resp).await else { return (None, None) };
    match decoder.decode(&body, zoom, false) {
        Ok(grid) => (Some(grid), keep.then_some(Cached::Body(body))),
        Err(_) => (None, None),
    }
}

/// Wall-clock budget for one tile's whole parent backfill (all ancestor levels).
///
/// The ancestors are fetched **concurrently** and whatever has arrived when
/// this expires is used; a level still in flight is dropped. A tile's worst
/// case is therefore its own retries plus this, once — not, as when the levels
/// were fetched one after another with the client's 30 s timeout each and no
/// deadline, retries plus `(zoom - NODATA_FILL_MIN_ZOOM) × 30 s` (8 × 30 s =
/// 240 s at z14, which is how one stalled tile held a strip for ~5 minutes).
///
/// Native `download_tiles` has no total per-request timeout (see
/// [`READ_IDLE_TIMEOUT`]) but a per-tile cap over all attempts
/// ([`TILE_DEADLINE`], 20 s), so a silent or trickling server costs a tile
/// 20 + 30 = 50 s at most (it was 6 × 15 + 23 + 30 = 143 s for a silent one
/// and unbounded for a trickle), while a slow but steadily arriving body is
/// allowed to finish inside the cap.
///
/// Each ancestor request is itself capped at this, from when it starts; it
/// is fetched once per run and shared ([`AncestorCache`]).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
const PARENT_FILL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Decoded-ancestor memory the per-run [`AncestorCache`] keeps (f32 samples:
/// 1 MiB per 512 px tile, 256 KiB per 256 px tile). Beyond it the oldest
/// decoded entries are dropped; a dropped ancestor that is needed again is
/// fetched again. Failures cost nothing and are kept for the whole run.
#[cfg(feature = "native")]
const ANCESTOR_CACHE_BUDGET: usize = 256 << 20;

/// A decoded ancestor tile: (samples, edge).
#[cfg(feature = "native")]
type AncestorGrid = Arc<(Vec<f32>, usize)>;

/// One ancestor fetch every requester awaits: resolves to the decoded tile,
/// or `None` (non-2xx, transport error, undecodable, or over
/// [`PARENT_FILL_DEADLINE`]).
#[cfg(feature = "native")]
type AncestorFetch =
    futures::future::Shared<futures::future::BoxFuture<'static, Option<AncestorGrid>>>;

#[cfg(feature = "native")]
#[derive(Default)]
struct AncestorState {
    entries: std::collections::HashMap<(u32, u32, u32), AncestorFetch>,
    /// Decoded entries in admission order, with their sample bytes.
    order: std::collections::VecDeque<((u32, u32, u32), usize)>,
    bytes: usize,
    /// Ancestor requests started (one per distinct (z, x, y) while cached).
    started: usize,
}

/// Per-run de-duplication and cache of the ancestor tiles the parent fill
/// needs (CONTRACT changelog 28).
///
/// Without it every failed or 404 tile fetched all of its ancestors itself:
/// four z15 siblings asked for the same z14 parent four times, 4^k children
/// the same z(15-k) ancestor 4^k times — an all-404 z15 run of 13,700 tiles
/// made 123,300 ancestor requests. Now each `(z, x, y)` is requested at most
/// once per run (while its decoded grid is within [`ANCESTOR_CACHE_BUDGET`]):
/// the first requester spawns the fetch, everyone else — concurrent or later —
/// awaits the same shared result, and a failed ancestor is remembered as
/// failed, so a dead parent is not re-asked for every child.
///
/// The fetch runs as its own task, so a requester whose own deadline expires
/// does not cancel it for the siblings still waiting. Pixels are cut exactly
/// as before ([`fill_from_parents_cached`]), so for the same tile answers the
/// output bytes are identical.
#[cfg(feature = "native")]
struct AncestorCache {
    client: reqwest::Client,
    url_template: String,
    /// The run's decoder: an ancestor gets the seam filter like every tile
    /// of the run (changelog 49).
    decoder: TileDecoder,
    budget: usize,
    state: std::sync::Mutex<AncestorState>,
    /// The run's raw source-tile cache (changelog 38): an ancestor it holds
    /// is not requested, and one that is fetched is written into it.
    tile_cache: Option<Arc<TileCache>>,
}

#[cfg(feature = "native")]
impl AncestorCache {
    /// Without the seam filter and without a tile cache (tests; callers
    /// outside a run).
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(client: reqwest::Client, url_template: &str, dec: fn(u8, u8, u8) -> f32) -> Arc<Self> {
        Self::with_budget(client, url_template, dec, ANCESTOR_CACHE_BUDGET)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn with_budget(
        client: reqwest::Client, url_template: &str, dec: fn(u8, u8, u8) -> f32, budget: usize,
    ) -> Arc<Self> {
        Self::build(client, url_template, TileDecoder::plain(dec), budget, None)
    }

    /// The run's ancestor cache: its decoder, and its raw source-tile
    /// cache if it has one.
    fn with_tile_cache(
        client: reqwest::Client, url_template: &str, decoder: TileDecoder,
        tile_cache: Option<Arc<TileCache>>,
    ) -> Arc<Self> {
        Self::build(client, url_template, decoder, ANCESTOR_CACHE_BUDGET, tile_cache)
    }

    fn build(
        client: reqwest::Client, url_template: &str, decoder: TileDecoder, budget: usize,
        tile_cache: Option<Arc<TileCache>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            client,
            url_template: url_template.to_owned(),
            decoder,
            budget,
            state: std::sync::Mutex::new(AncestorState::default()),
            tile_cache,
        })
    }

    /// One ancestor tile, decoded: from the raw source-tile cache when it
    /// holds the tile (a cached 404 is `None` without a request; a cached
    /// body that does not decode is fetched again), else one GET capped at
    /// [`PARENT_FILL_DEADLINE`] whose 200-and-decoded or 404 answer is cached.
    async fn fetch(&self, z: u32, x: u32, y: u32, url: &str) -> Option<(Vec<f32>, usize)> {
        use tile_cache::Use;
        let tc = self.tile_cache.as_deref();
        if let Some(tc) = tc {
            // A derived tile (status 3, changelog 40) is used like the
            // service's own; the parent fill never derives one itself.
            match tc.lookup(z, x, y) {
                Some(Cached::NoTile) => {
                    tc.count(Use::ParentHit);
                    return None;
                }
                Some(c) => {
                    let derived = matches!(c, Cached::Derived(_));
                    if let Some(Ok(grid)) = c.body().map(|b| self.decoder.decode(b, z, derived)) {
                        tc.count(Use::ParentHit);
                        return Some(grid);
                    }
                }
                None => {}
            }
            tc.count(Use::ParentFetched);
        }
        let (got, keep) = tokio::time::timeout(
            PARENT_FILL_DEADLINE, fetch_decode_raw(&self.client, url, self.decoder, z, tc.is_some()),
        )
        .await
        .unwrap_or((None, None));
        if let (Some(tc), Some(item)) = (tc, keep) {
            tc.store(z, x, y, item, true).await;
        }
        got
    }

    /// Ancestor requests started so far.
    #[cfg_attr(not(test), allow(dead_code))]
    fn started(&self) -> usize {
        self.state.lock().map(|s| s.started).unwrap_or(0)
    }

    /// The shared fetch of tile `(z, x, y)`, started on first request.
    fn get(self: &Arc<Self>, z: u32, x: u32, y: u32) -> AncestorFetch {
        use futures::FutureExt;
        let key = (z, x, y);
        let mut st = self.state.lock().expect("ancestor cache poisoned");
        if let Some(f) = st.entries.get(&key) {
            return f.clone();
        }
        st.started += 1;
        let me = Arc::clone(self);
        let url = self.url_template
            .replace("{z}", &z.to_string())
            .replace("{x}", &x.to_string())
            .replace("{y}", &y.to_string());
        let task = tokio::spawn(async move {
            let got = me.fetch(z, x, y, &url).await.map(Arc::new);
            if let Some(g) = &got {
                me.admit(key, g.0.len() * std::mem::size_of::<f32>());
            }
            got
        });
        let shared = async move { task.await.ok().flatten() }.boxed().shared();
        st.entries.insert(key, shared.clone());
        shared
    }

    /// Account a decoded entry; drop the oldest decoded ones over budget.
    fn admit(&self, key: (u32, u32, u32), bytes: usize) {
        let Ok(mut st) = self.state.lock() else { return };
        st.bytes += bytes;
        st.order.push_back((key, bytes));
        while st.bytes > self.budget && st.order.len() > 1 {
            let Some((old, b)) = st.order.pop_front() else { break };
            st.entries.remove(&old);
            st.bytes -= b;
        }
    }
}

/// What [`fill_from_parents`] produced.
#[cfg(feature = "native")]
struct ParentFill {
    grid: Vec<f32>,
    edge: usize,
    /// The coarsest zoom that supplied at least one pixel; `None` if no
    /// ancestor supplied any (only possible when the tile itself arrived).
    coarsest_zoom: Option<u32>,
    /// `(zoom, samples)` each ancestor supplied, finest first, only those
    /// that supplied any (the `[Backfill]` lines, changelog 49).
    filled: Vec<(u32, usize)>,
}

/// [`fill_from_parents_cached`] with a cache of its own — one tile, no
/// sharing. Kept for callers outside a run.
#[cfg(feature = "native")]
#[allow(dead_code)] // tests; the run path shares one cache
async fn fill_from_parents(
    client: &reqwest::Client, url_template: &str, z: u32, x: u32, y: u32,
    dec: fn(u8, u8, u8) -> f32, have: Option<(Vec<f32>, usize)>,
    deadline: std::time::Duration,
) -> Option<ParentFill> {
    let cache = AncestorCache::new(client.clone(), url_template, dec);
    fill_from_parents_cached(&cache, z, x, y, have, deadline).await
}

/// Fill the NODATA pixels of a zoom-`z` tile from progressively coarser parents.
///
/// `have` is the decoded tile, or `None` when the tile itself never arrived. A
/// tile that 404'd is a tile that is 100 % void, and the ancestor covering it is
/// exactly as good a source for all of its pixels as it is for a few of them.
/// With `None` the finest ancestor that decodes fixes the tile edge, so the grid
/// synthesised here has the stride the rest of the run assembles at. `None` comes
/// back only when no ancestor at any zoom supplied a single pixel — a genuine
/// hole, which the caller must keep writing as void rather than as 0 m.
///
/// Every candidate level (z-1 down to [`NODATA_FILL_MIN_ZOOM`]) is requested at
/// once through the run's [`AncestorCache`] (each ancestor fetched once per
/// run, shared by all its descendants) and this tile's wait is bounded by
/// `deadline` (normally [`PARENT_FILL_DEADLINE`]); pixels are still taken
/// finest level first.
#[cfg(feature = "native")]
async fn fill_from_parents_cached(
    cache: &Arc<AncestorCache>, z: u32, x: u32, y: u32,
    have: Option<(Vec<f32>, usize)>, deadline: std::time::Duration,
) -> Option<ParentFill> {
    use futures::stream::FuturesUnordered;

    let (mut grid, mut ts) = have.map_or_else(|| (Vec::new(), 0), |(g, t)| (g, t));
    let mut missing: Vec<usize> =
        (0..grid.len()).filter(|&i| grid[i] <= NODATA_M).collect();
    let had_tile = ts != 0;
    if had_tile && missing.is_empty() {
        return Some(ParentFill { grid, edge: ts, coarsest_zoom: None, filled: Vec::new() });
    }

    let levels = z.saturating_sub(NODATA_FILL_MIN_ZOOM) as usize;
    let mut fetched: Vec<Option<AncestorGrid>> = vec![None; levels];
    {
        let mut pending: FuturesUnordered<_> = (1..=levels as u32)
            .map(|level| {
                let f = cache.get(z - level, x >> level, y >> level);
                async move { (level, f.await) }
            })
            .collect();
        let slots = &mut fetched;
        // Expiry stops waiting; what arrived is kept. The shared fetches
        // themselves run on for the siblings that still need them.
        let _ = tokio::time::timeout(deadline, async {
            while let Some((level, got)) = pending.next().await {
                slots[level as usize - 1] = got;
            }
        })
        .await;
    }

    let mut coarsest_zoom = None;
    let mut filled = Vec::new();
    for (i, anc) in fetched.into_iter().enumerate() {
        if had_tile && missing.is_empty() { break; }
        let Some(anc) = anc else { continue };
        let (anc, aedge) = (&anc.0, anc.1);
        let level = i as u32 + 1;
        if ts == 0 {
            ts = aedge;
            grid = vec![NO_TILE_M; ts * ts];
            missing = (0..grid.len()).collect();
        }
        // The parent has to be the same tile size as the child — one
        // service, one grid. A parent of a different size is not a parent
        // this pixel mapping can address, so skip it rather than fold it.
        if aedge == ts && anc.len() == ts * ts {
            let t = ts as u64;
            let (ax, ay) = (x >> level, y >> level);
            let (base_x, base_y) = (ax as u64 * t, ay as u64 * t);
            let before = missing.len();
            missing.retain(|&i| {
                let (px, py) = ((i % ts) as u64, (i / ts) as u64);
                let apx = (((x as u64) * t + px) >> level) - base_x;
                let apy = (((y as u64) * t + py) >> level) - base_y;
                let v = anc[(apy * t + apx) as usize];
                if v > NODATA_M { grid[i] = v; false } else { true }
            });
            if missing.len() < before {
                coarsest_zoom = Some(z - level);
                filled.push((z - level, before - missing.len()));
            }
        }
    }
    // Without the tile itself, an ancestor that decoded to all-void supplied
    // no terrain either: that is a hole, not a repair.
    (had_tile || coarsest_zoom.is_some())
        .then_some(ParentFill { grid, edge: ts, coarsest_zoom, filled })
}

/// Why a source-tile fetch failed, after all its retries.
///
/// One classifier feeds both the per-class error tallies and the `reason=`
/// field of the `[Degraded]` line, so the two can never disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchFailure {
    Timeout,
    Connect,
    /// A non-2xx answer, with its status code.
    Http(u16),
    Decode,
    Other,
}

impl FetchFailure {
    /// Classify a failed fetch from the error's type: [`HttpStatus`] → its
    /// code; a reqwest transport error → `Timeout` when it timed out (connect
    /// or read-idle), else `Connect` (refused, reset, truncated body); our own
    /// errors (decode, geometry) fall back to [`Self::classify`] on the text.
    fn of(e: &anyhow::Error) -> Self {
        if e.downcast_ref::<TileDeadlineExpired>().is_some() {
            return FetchFailure::Timeout;
        }
        if e.downcast_ref::<TileBodyTooLarge>().is_some() {
            return FetchFailure::Decode;
        }
        if let Some(s) = e.downcast_ref::<HttpStatus>() {
            return FetchFailure::Http(s.code);
        }
        if let Some(r) = e.downcast_ref::<reqwest::Error>() {
            return if r.is_timeout() {
                FetchFailure::Timeout
            } else if r.is_builder() || r.is_redirect() {
                FetchFailure::Other
            } else {
                FetchFailure::Connect
            };
        }
        Self::classify(&format!("{e:#}"))
    }

    fn classify(msg: &str) -> Self {
        if msg.contains("HTTP ") {
            let code: u16 = msg.split("HTTP ")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if code == 0 { FetchFailure::Other } else { FetchFailure::Http(code) }
        } else if msg.contains("timed out") || msg.contains("operation timed out") {
            FetchFailure::Timeout
        } else if msg.contains("onnect") || msg.contains("dns") || msg.contains("resolve") {
            FetchFailure::Connect
        } else if msg.contains("decode")
            || msg.contains("png")
            || msg.contains("PNG")
            || msg.contains("nvalid")
            || msg.contains(TILE_GEOMETRY_ERR)
        {
            FetchFailure::Decode
        } else {
            FetchFailure::Other
        }
    }

    /// The `reason=` token of the `[Degraded]` line.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
    fn reason(self) -> String {
        match self {
            FetchFailure::Timeout => "timeout".into(),
            FetchFailure::Connect => "connect".into(),
            FetchFailure::Http(code) => format!("http_{code}"),
            FetchFailure::Decode => "decode".into(),
            FetchFailure::Other => "other".into(),
        }
    }
}

/// Strips assembled out of index order (tests prove completion-order assembly).
#[cfg(test)]
static OUT_OF_ORDER_STRIPS: AtomicUsize = AtomicUsize::new(0);

/// How many `[Download] STALL tile` lines a run prints before suppressing.
const STALL_LINES: usize = 5;

/// How many `[Degraded]` lines a run prints before summarising the rest.
const DEGRADED_LIST_CAP: usize = 20_000;

/// The per-tile `[Degraded]` line (parsed by the Waveshed plugin; frozen).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
fn degraded_line(z: u32, x: u32, y: u32, why: FetchFailure, filled_from: u32) -> String {
    format!("[Degraded] z={z} x={x} y={y} reason={} filled_from=z{filled_from}", why.reason())
}

/// How many `[Backfill]` tile lines a run writes to the `AETHER_DIAG_FILE`
/// before it only counts (changelog 49).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
const BACKFILL_LIST_CAP: usize = 20_000;

/// The per-tile `[Backfill]` line (diagnostic, `AETHER_DIAG_FILE` only;
/// changelog 49): one arrived tile's void samples — `seam` of them made by
/// the seam filter — the samples each coarser zoom filled, and those left
/// void. E.g. `[Backfill] z=15 x=17294 y=11552: 512 void px (512 seam),
/// 512 filled (z13 512), 0 left void`.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
fn backfill_line(z: u32, x: u32, y: u32, void: usize, seam: usize, left: usize, filled: &[(u32, usize)]) -> String {
    let from: Vec<String> = filled.iter().map(|(fz, n)| format!("z{fz} {n}")).collect();
    let from = if from.is_empty() { String::new() } else { format!(" ({})", from.join(", ")) };
    format!(
        "[Backfill] z={z} x={x} y={y}: {void} void px ({seam} seam), {} filled{from}, {left} left void",
        void - left
    )
}

/// The in-tile backfill of a run (changelog 49): the tiles that arrived —
/// fetched, from the raw tile cache or derived — with void samples, the
/// service's own (at or below `NODATA_M`) and those the seam filter made.
/// A tile that never arrived and was repaired whole is counted by
/// `[Stats] Repaired from coarser parent tiles:` as before, not here.
#[derive(Default)]
struct BackfillStats {
    /// Tiles with at least one sample filled, the samples filled, and how
    /// many of those were seam samples.
    tiles: AtomicUsize,
    px: AtomicU64,
    seam_px: AtomicU64,
    /// Tiles with void samples no coarser zoom filled, those samples, and
    /// how many of those were seam samples.
    left_tiles: AtomicUsize,
    left_px: AtomicU64,
    left_seam_px: AtomicU64,
    /// Tiles noted (the `[Backfill]` lines written, up to the cap).
    noted: AtomicUsize,
}

/// The XYZ tile edge this run assembles for, taken from the tiles themselves.
///
/// Tile size is a property of the service, not of the job: MapTiler's
/// terrain-rgb serves 512 px (`@2x`) tiles, AWS Terrarium serves 256, and the
/// URL says nothing about which. So the first tile that decodes fixes the edge
/// for the run, and any later tile that disagrees stops it — one assembly grid
/// has one stride, and guessing which of the two sizes is "right" would fold
/// half the tiles either way.
///
/// The zoom, and therefore the ground resolution, is the caller's choice and is
/// untouched by this: a 512 px z12 tile simply carries finer samples over the
/// same ground, and the area-averaging in [`avg_cell`] absorbs them.
#[derive(Default)]
struct TileSize {
    edge: Option<usize>,
}

impl TileSize {
    /// Adopt this strip's tiles and return the edge to assemble it with.
    ///
    /// Fails on a mixed-size source, and on any tile whose decode was refused
    /// for its geometry — both are the source being wrong for every tile, not
    /// one tile being lost. Returns [`DEFAULT_TILE_PX`] while nothing has
    /// decoded yet; such a strip has no tile data to place, so the grid it
    /// sizes is written out as void whatever the edge.
    fn adopt(&mut self, results: &[(u32, u32, Result<(Vec<f32>, usize)>)]) -> Result<usize> {
        for (tx, ty, r) in results {
            match r {
                Ok((_, edge)) => match self.edge {
                    None => self.edge = Some(*edge),
                    Some(e) if e != *edge => anyhow::bail!(
                        "{TILE_GEOMETRY_ERR}: tile x={tx} y={ty} is {edge}x{edge} px but \
                         this source already served {e}x{e} px tiles; one XYZ service \
                         cannot mix tile sizes — the assembly grid has one stride."
                    ),
                    _ => {}
                },
                Err(e) => {
                    let msg = format!("{e:#}");
                    if msg.contains(TILE_GEOMETRY_ERR) {
                        anyhow::bail!("{msg} (tile x={tx} y={ty})");
                    }
                }
            }
        }
        Ok(self.edge.unwrap_or(DEFAULT_TILE_PX))
    }
}

// -- Download diagnostics -----------------------------------------------------

struct DownloadStats {
    ok_count: AtomicUsize,
    bytes_downloaded: AtomicU64,
    retries: AtomicUsize,
    err_timeout: AtomicUsize,
    err_connect: AtomicUsize,
    err_http_429: AtomicUsize,
    /// HTTP 404 — the service answered, and the answer is "no tile here".
    /// Counted apart from every other error because it is DATA, not failure:
    /// a bounded source (a local fixture, a regional DEM service) answers 404
    /// for the whole world outside its coverage, and those pixels are written
    /// as void — which consumers that fill voids (Waveshed Site Analysis,
    /// `void_fill_m: 0.0`) read as 0 m sea level. However many there are,
    /// they never make the run fatal; see [`fetch_failure_is_fatal`].
    err_http_404: AtomicUsize,
    err_http_4xx: AtomicUsize,
    err_http_5xx: AtomicUsize,
    err_decode: AtomicUsize,
    err_other: AtomicUsize,
    in_flight: AtomicUsize,
    peak_in_flight: AtomicUsize,
    tile_us_sum: AtomicU64,
    tile_us_max: AtomicU64,
    tile_us_min: AtomicU64,
    /// Request attempts timed by [`Self::note_first_byte`], and the sum of
    /// their waits for the response head (`[Stats] Tile latency:`'s
    /// `first-byte avg`, changelog 36). The browser path times nothing.
    first_byte_n: AtomicU64,
    first_byte_us_sum: AtomicU64,
    /// Tiles with an attempt that stalled (see [`STALL_THRESHOLD`]).
    stalled: AtomicUsize,
    /// The source tile edge, from the first tile that decoded (0 = none yet).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
    tile_edge: AtomicUsize,
    /// The `[Stats] Connection window:` line, when an adaptive gate ran.
    window_line: std::sync::Mutex<Option<String>>,
    backfilled: AtomicUsize,
    /// Tiles whose fetch FAILED (anything but 404) and were then filled from a
    /// coarser zoom. A subset of `backfilled`; tallied in the error classes,
    /// never in `ok_count`, and excluded from [`Self::fatal_errors`].
    degraded: AtomicUsize,
    /// The raw source-tile cache's `[Stats] Cache…` lines (changelog 38),
    /// printed last in the block; empty when the run had no cache.
    cache_lines: std::sync::Mutex<Vec<String>>,
    /// The in-tile backfill (`[Stats] Backfill:`, changelog 49).
    backfill: BackfillStats,
}

impl DownloadStats {
    fn new() -> Self {
        Self {
            ok_count: AtomicUsize::new(0),
            bytes_downloaded: AtomicU64::new(0),
            retries: AtomicUsize::new(0),
            err_timeout: AtomicUsize::new(0),
            err_connect: AtomicUsize::new(0),
            err_http_429: AtomicUsize::new(0),
            err_http_404: AtomicUsize::new(0),
            err_http_4xx: AtomicUsize::new(0),
            err_http_5xx: AtomicUsize::new(0),
            err_decode: AtomicUsize::new(0),
            err_other: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            peak_in_flight: AtomicUsize::new(0),
            tile_us_sum: AtomicU64::new(0),
            tile_us_max: AtomicU64::new(0),
            tile_us_min: AtomicU64::new(u64::MAX),
            first_byte_n: AtomicU64::new(0),
            first_byte_us_sum: AtomicU64::new(0),
            stalled: AtomicUsize::new(0),
            tile_edge: AtomicUsize::new(0),
            window_line: std::sync::Mutex::new(None),
            backfilled: AtomicUsize::new(0),
            degraded: AtomicUsize::new(0),
            cache_lines: std::sync::Mutex::new(Vec::new()),
            backfill: BackfillStats::default(),
        }
    }

    fn total_errors(&self) -> usize {
        self.err_timeout.load(Ordering::Relaxed)
            + self.err_connect.load(Ordering::Relaxed)
            + self.err_http_429.load(Ordering::Relaxed)
            + self.err_http_404.load(Ordering::Relaxed)
            + self.err_http_4xx.load(Ordering::Relaxed)
            + self.err_http_5xx.load(Ordering::Relaxed)
            + self.err_decode.load(Ordering::Relaxed)
            + self.err_other.load(Ordering::Relaxed)
    }

    /// Requests the service answered with HTTP 404 — "no tile here".
    fn no_data_count(&self) -> usize {
        self.err_http_404.load(Ordering::Relaxed)
    }

    /// Errors that mean the download itself FAILED — everything except 404.
    ///
    /// A timeout, a refused connection, a 403 (bad key), a 429, a 5xx or a
    /// decode error says "I could not get the data that is there"; a 404 says
    /// "there is no data there". Only the first kind can make a run fatal —
    /// judging fatality on the sum let a bounded source's legitimate
    /// off-coverage 404s abort a run whose in-coverage half was perfect.
    ///
    /// Degraded tiles (failed, then filled from a coarser zoom) are failures in
    /// the tallies but not toward fatality: their pixels exist, coarse, and a
    /// coarse patch is better for this run than the hole a refusal leaves.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
    fn fatal_errors(&self) -> usize {
        self.total_errors() - self.no_data_count() - self.degraded_count()
    }

    fn degraded_count(&self) -> usize {
        self.degraded.load(Ordering::Relaxed)
    }

    /// Tally one tile's final failure in its error class (after all retries).
    /// Prints the one-per-class "first …" diagnostic line (stderr, and the
    /// `AETHER_DIAG_FILE` too — changelog 46).
    fn record_failure(&self, why: FetchFailure, z: u32, x: u32, y: u32, msg: &str) {
        let first = |prev: usize, what: &str| if prev == 0 {
            crate::diag::err_kept(&format!("[Download] first {what}: z={z}/x={x}/y={y} — {msg}"));
        };
        match why {
            FetchFailure::Http(429) => { self.err_http_429.fetch_add(1, Ordering::Relaxed); }
            // 404 is data ("no tile here"), not failure — never fatal, whatever the count.
            FetchFailure::Http(404) => { self.err_http_404.fetch_add(1, Ordering::Relaxed); }
            FetchFailure::Http(400..=499) => { self.err_http_4xx.fetch_add(1, Ordering::Relaxed); }
            FetchFailure::Http(500..=599) => { self.err_http_5xx.fetch_add(1, Ordering::Relaxed); }
            FetchFailure::Http(_) => { self.err_other.fetch_add(1, Ordering::Relaxed); }
            FetchFailure::Timeout => {
                if self.err_timeout.fetch_add(1, Ordering::Relaxed) == 0 {
                    crate::diag::err_kept(&format!("[Download] first timeout: z={z}/x={x}/y={y}"));
                }
            }
            FetchFailure::Connect => first(self.err_connect.fetch_add(1, Ordering::Relaxed), "connect error"),
            FetchFailure::Decode => first(self.err_decode.fetch_add(1, Ordering::Relaxed), "decode error"),
            FetchFailure::Other => first(self.err_other.fetch_add(1, Ordering::Relaxed), "unknown error"),
        }
    }

    /// Count one degraded tile; returns its `[Degraded]` line while under
    /// [`DEGRADED_LIST_CAP`], `None` beyond it (the summary names the rest).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
    fn note_degraded(
        &self, z: u32, x: u32, y: u32, why: FetchFailure, filled_from: u32,
    ) -> Option<String> {
        let prev = self.degraded.fetch_add(1, Ordering::Relaxed);
        (prev < DEGRADED_LIST_CAP).then(|| degraded_line(z, x, y, why, filled_from))
    }

    /// The degraded part of the `[Stats]` block: the overflow line when more
    /// tiles degraded than were listed, then the `[Stats] DEGRADED:` line.
    /// Empty when nothing degraded.
    fn degraded_summary_lines(&self) -> Vec<String> {
        let n = self.degraded_count();
        let mut out = Vec::new();
        if n > DEGRADED_LIST_CAP {
            out.push(format!("[Degraded] … {} more not listed", n - DEGRADED_LIST_CAP));
        }
        if n > 0 {
            out.push(format!(
                "[Stats] DEGRADED: {} of {} source tile(s) filled from coarser zooms \
                 after a failed fetch",
                n, self.total_tiles()
            ));
        }
        out
    }

    /// Count one arrived tile's void samples and what the parent fill made
    /// of them (changelog 49): `void` of the tile's samples were void before
    /// the fill (`seam` of them made by the seam filter), `left` (`seam_left`)
    /// still are, `filled` says which zoom supplied how many. Each such tile,
    /// while under [`BACKFILL_LIST_CAP`], gets a `[Backfill]` line in the
    /// `AETHER_DIAG_FILE` — never on the console, where a GUI showing the
    /// converter's output would drown in them.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
    #[allow(clippy::too_many_arguments)]
    fn note_backfill(
        &self, z: u32, x: u32, y: u32, void: usize, seam: usize, left: usize, seam_left: usize,
        filled: &[(u32, usize)],
    ) {
        let b = &self.backfill;
        if void > left {
            b.tiles.fetch_add(1, Ordering::Relaxed);
            b.px.fetch_add((void - left) as u64, Ordering::Relaxed);
            b.seam_px.fetch_add(seam.saturating_sub(seam_left) as u64, Ordering::Relaxed);
        }
        if left > 0 {
            b.left_tiles.fetch_add(1, Ordering::Relaxed);
            b.left_px.fetch_add(left as u64, Ordering::Relaxed);
            b.left_seam_px.fetch_add(seam_left as u64, Ordering::Relaxed);
        }
        if b.noted.fetch_add(1, Ordering::Relaxed) < BACKFILL_LIST_CAP {
            crate::diag::keep(&backfill_line(z, x, y, void, seam, left, filled));
        }
    }

    /// The `[Stats] Backfill:` line (informational, changelog 49), or
    /// `None` when no arrived tile had a void sample:
    /// `[Stats] Backfill: <n> px in <m> tile(s) filled from coarser zooms
    /// (<k> px seam samples)`, followed by `; <l> px in <t> tile(s) left
    /// void (<s> px seam samples)` when some found no coarser data.
    fn backfill_summary(&self) -> Option<String> {
        let b = &self.backfill;
        let px = b.px.load(Ordering::Relaxed);
        let left = b.left_px.load(Ordering::Relaxed);
        if px + left == 0 {
            return None;
        }
        let mut line = format!(
            "[Stats] Backfill: {} px in {} tile(s) filled from coarser zooms ({} px seam samples)",
            px, b.tiles.load(Ordering::Relaxed), b.seam_px.load(Ordering::Relaxed)
        );
        if left > 0 {
            line.push_str(&format!(
                "; {} px in {} tile(s) left void ({} px seam samples)",
                left, b.left_tiles.load(Ordering::Relaxed), b.left_seam_px.load(Ordering::Relaxed)
            ));
        }
        Some(line)
    }

    /// Count a stalled tile; prints its `[Download] STALL` line for the first
    /// [`STALL_LINES`], then one suppression note (the summary counts all) —
    /// on stderr, and in the `AETHER_DIAG_FILE` too (changelog 46).
    fn note_stall(&self, z: u32, x: u32, y: u32, t: &FetchTiming) {
        let prev = self.stalled.fetch_add(1, Ordering::Relaxed);
        if prev < STALL_LINES {
            crate::diag::err_kept(&format!(
                "[Download] STALL tile z={z}/x={x}/y={y}: first byte after {:.1}s, \
                 longest body gap {:.1}s",
                t.first_byte.as_secs_f64(), t.max_gap.as_secs_f64()
            ));
        } else if prev == STALL_LINES {
            crate::diag::err_kept("[Download] (suppressing further stall warnings; [Stats] STALL counts them all)");
        }
    }

    /// Account one request attempt's wait for its response head — connect,
    /// TLS, the server's time; an attempt that failed before a head counts
    /// the time until it failed.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
    fn note_first_byte(&self, t: &FetchTiming) {
        self.first_byte_us_sum.fetch_add(t.first_byte.as_micros() as u64, Ordering::Relaxed);
        self.first_byte_n.fetch_add(1, Ordering::Relaxed);
    }

    fn total_tiles(&self) -> usize {
        self.ok_count.load(Ordering::Relaxed) + self.total_errors()
    }

    /// The per-class error tally, e.g. `"decode=1369"` or `"timeout=4, HTTP_4xx=2"`.
    ///
    /// Rendered both by the `[Stats] ERRORS` line and by the fatal
    /// `Tile download failed:` bail, so a caller that only sees the failure
    /// message still learns *which* failure it was: a source serving bytes the
    /// decoder cannot read (`decode=N`) is a different repair from an
    /// unreachable one (`connect=N`).
    /// Only non-zero classes appear; `"none"` if there are no errors at all.
    fn error_breakdown(&self) -> String {
        let mut parts = Vec::new();
        let mut push = |label: &str, n: usize| {
            if n > 0 { parts.push(format!("{}={}", label, n)); }
        };
        push("timeout", self.err_timeout.load(Ordering::Relaxed));
        push("connect", self.err_connect.load(Ordering::Relaxed));
        push("HTTP_429_rate_limited", self.err_http_429.load(Ordering::Relaxed));
        push("HTTP_404_no_data", self.err_http_404.load(Ordering::Relaxed));
        push("HTTP_4xx", self.err_http_4xx.load(Ordering::Relaxed));
        push("HTTP_5xx", self.err_http_5xx.load(Ordering::Relaxed));
        push("decode", self.err_decode.load(Ordering::Relaxed));
        push("other", self.err_other.load(Ordering::Relaxed));
        if parts.is_empty() { "none".to_string() } else { parts.join(", ") }
    }

    /// `retries` says what the `[Stats] Retries:` line may claim for the path
    /// that ran: [`Retries::Counted`] with that path's per-tile maximum, or
    /// [`Retries::Browser`] when the browser retried and nothing was counted.
    /// `peak_rss` is the CLI `download`'s `[Stats] Peak RSS:` line
    /// ([`Self::log_cli_summary`]); `None` on the in-memory and browser paths,
    /// which run inside another program's process.
    fn log_summary(&self, elapsed: f64, retries: Retries, peak_rss: Option<&str>) {
        // Every line of the block goes to stderr as before and, when
        // `AETHER_DIAG_FILE` is set, into that file too (changelog 46).
        macro_rules! out {
            ($($arg:tt)*) => { crate::diag::err_kept(&format!($($arg)*)) };
        }
        let ok = self.ok_count.load(Ordering::Relaxed);
        let total = self.total_tiles();
        let bytes = self.bytes_downloaded.load(Ordering::Relaxed);
        let mb = bytes as f64 / (1024.0 * 1024.0);
        let throughput = if elapsed > 0.0 { mb / elapsed } else { 0.0 };

        out!("[Stats] Tiles: {}/{} OK ({:.1}% success)",
            ok, total,
            if total > 0 { ok as f64 / total as f64 * 100.0 } else { 100.0 });
        out!("[Stats] Downloaded: {:.1} MB in {:.1}s = {:.1} MB/s",
            mb, elapsed, throughput);
        match retries {
            Retries::Counted(max) => out!("[Stats] Retries: {} (up to {} per failed tile)",
                self.retries.load(Ordering::Relaxed), max),
            Retries::Browser(max) => out!("[Stats] Retries: not counted (the browser \
                retries up to {} per failed tile)", max),
        }
        let repaired = self.backfilled.load(Ordering::Relaxed);
        if repaired > 0 {
            out!("[Stats] Repaired from coarser parent tiles: {} \
                       (missing at this zoom, present at a lower one)", repaired);
        }
        for line in self.degraded_summary_lines() {
            out!("{line}");
        }
        out!("[Stats] Peak concurrent requests: {}",
            self.peak_in_flight.load(Ordering::Relaxed));

        if total > 0 {
            let avg_ms = self.tile_us_sum.load(Ordering::Relaxed) as f64
                / total as f64 / 1000.0;
            let max_ms = self.tile_us_max.load(Ordering::Relaxed) as f64 / 1000.0;
            let min_raw = self.tile_us_min.load(Ordering::Relaxed);
            let min_ms = if min_raw == u64::MAX { 0.0 } else { min_raw as f64 / 1000.0 };
            // ` first-byte avg=` is additive (changelog 36): the mean wait of
            // a request attempt for its response head, against the whole
            // tile's `avg` — a slow link shows in the gap between the two, a
            // slow server or connection setup in the first.
            let timed = self.first_byte_n.load(Ordering::Relaxed);
            let first_byte = if timed > 0 {
                format!(" first-byte avg={:.0}ms",
                    self.first_byte_us_sum.load(Ordering::Relaxed) as f64 / timed as f64 / 1000.0)
            } else {
                String::new()
            };
            out!("[Stats] Tile latency: min={:.0}ms avg={:.0}ms max={:.0}ms{}",
                min_ms, avg_ms, max_ms, first_byte);
        }
        let stalled = self.stalled.load(Ordering::Relaxed);
        if stalled > 0 {
            out!("[Stats] STALL: {} of {} tile(s) waited > {} s for the first byte \
                       or between body chunks", stalled, total, STALL_THRESHOLD.as_secs());
        }
        if let Some(line) = self.window_line.lock().ok().and_then(|g| g.clone()) {
            out!("{line}");
        }

        let errs = self.total_errors();
        if errs > 0 {
            out!("[Stats] ERRORS ({}): {}", errs, self.error_breakdown());

            // No-data is not failure, so it gets its own machine-readable
            // line: callers (the Waveshed plugin parses this) turn it into a
            // user-facing "part of your area has no data and reads as 0 m sea
            // level" warning instead of a network diagnosis.
            let n404 = self.no_data_count();
            if n404 > 0 {
                out!("[Stats] NO-DATA (HTTP 404): {} of {} tile(s) — the \
                           service has no data there; written as void", n404, total);
                if ok == 0 && self.degraded_count() == 0 {
                    out!("[Stats] >>> every answered request was 404 — the \
                               area is entirely outside this service's coverage, \
                               or the source does not serve this zoom. The output \
                               is all void (0 m sea level where the consumer \
                               fills voids).");
                }
            }

            // The hints below need three of the counts back.
            let t = self.err_timeout.load(Ordering::Relaxed);
            let c = self.err_connect.load(Ordering::Relaxed);
            let r429 = self.err_http_429.load(Ordering::Relaxed);

            if r429 > 0 {
                out!("[Stats] >>> Server rate-limiting detected (HTTP 429). Reduce download connections.");
            }
            if t > total / 4 {
                out!("[Stats] >>> >25% timeouts — network saturated or server overloaded.");
            }
            if c > total / 10 {
                out!("[Stats] >>> >10% connection errors — too many connections for network/router.");
            }
        }

        // The in-tile backfill (changelog 49; informational): before the
        // cache lines, which stay last; every earlier line keeps its place.
        // Its per-tile lines went to the diagnostic file only, and so does
        // the note on those past the cap.
        if let Some(line) = self.backfill_summary() {
            out!("{line}");
        }
        let noted = self.backfill.noted.load(Ordering::Relaxed);
        if noted > BACKFILL_LIST_CAP {
            crate::diag::keep(&format!("[Backfill] … {} more tile(s) not listed", noted - BACKFILL_LIST_CAP));
        }

        // The process's peak memory (changelog 50; informational): after
        // every other line but the cache lines, which stay last.
        if let Some(line) = peak_rss {
            out!("{line}");
        }

        // The raw source-tile cache (changelog 38; informational): last, so
        // every earlier line keeps its place in the block.
        for line in self.cache_lines.lock().map(|l| l.clone()).unwrap_or_default() {
            out!("{line}");
        }
    }

    /// The `[Stats]` block of a CLI `download` pass — a full run, whose
    /// `ram_budget` it names, or a repair (`None`: a repair has no budget) —
    /// on success and on the fatal path alike: [`Self::log_summary`] with the
    /// process's peak resident memory so far ([`peak_rss_line`], changelog
    /// 50).
    #[cfg(feature = "native")]
    fn log_cli_summary(&self, elapsed: f64, ram_budget: Option<usize>) {
        let peak_rss = peak_rss_line(crate::proc_usage::read().peak_rss, ram_budget);
        self.log_summary(elapsed, Retries::Counted(STRIP_MAX_RETRIES), peak_rss.as_deref());
    }
}

/// The `[Stats] Peak RSS:` line (CLI `download`, changelog 50; informational,
/// not parsed): `[Stats] Peak RSS: <mb> MB (RAM budget <mb> MB)` — the
/// process's peak resident memory in MB with one decimal, and the run's RAM
/// budget as `[Download] RAM budget:` printed it (`>> 20`); a repair, which
/// has no budget, ends at `MB`. `None` when the OS did not give the peak
/// ([`crate::proc_usage`]): no line, never 0.
#[cfg(feature = "native")]
fn peak_rss_line(peak_rss: Option<u64>, ram_budget: Option<usize>) -> Option<String> {
    let peak = crate::proc_usage::mb(peak_rss?);
    Some(match ram_budget {
        Some(budget) => format!("[Stats] Peak RSS: {peak} MB (RAM budget {} MB)", budget >> 20),
        None => format!("[Stats] Peak RSS: {peak} MB"),
    })
}

/// The per-tile retry budget a `[Stats] Retries:` line describes.
#[derive(Clone, Copy)]
#[allow(dead_code)] // each target constructs only its own variant
enum Retries {
    /// Retries counted in `DownloadStats::retries`, at most this many per tile.
    Counted(u32),
    /// The browser's fetch pool retried (at most this many per tile) and
    /// reported nothing back, so there is no count to print.
    Browser(u32),
}

/// `download_strip` (native CLI `download`): retries per failed tile.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // CLI `download` only
const STRIP_MAX_RETRIES: u32 = 5;
/// `download_strip_raw` (native in-memory `run_download_mem`): retries per tile.
const RAW_MAX_RETRIES: u32 = 3;
/// `download_all_tiles_web` (browser fetch pool, `doFetch(i, 3)`): retries per tile.
#[allow(dead_code)] // read on wasm32 only
const WEB_MAX_RETRIES: u32 = 3;

// -- Resource helpers ---------------------------------------------------------

/// Free bytes on the volume that holds (or will hold) `path`, or `None` when
/// that cannot be determined — never a guess.
///
/// `path` may not exist yet (the output directory is created later), so the
/// lookup uses its nearest existing ancestor. The mount point is matched on the
/// path made absolute **as written**, not on `canonicalize`: on Windows that
/// returns `\\?\C:\...`, whose verbatim prefix never `starts_with` a disk's
/// `C:\` mount point, so the check silently never fired there. Longest matching
/// mount point wins.
///
/// On Unix the chosen mount must also be the same device as the directory:
/// sysinfo does not list every filesystem (tmpfs, some bind mounts), and the
/// longest listed prefix is then `/` — which reports the root disk's free space
/// for, e.g., a 64 MB `/dev/shm`. Unknown is reported as unknown.
#[cfg(feature = "native")]
fn available_disk_space(path: &Path) -> Option<u64> {
    let abs = std::path::absolute(path).ok()?;
    let mut dir = abs.as_path();
    while !dir.exists() {
        dir = dir.parent()?;
    }
    let disks = Disks::new_with_refreshed_list();
    let best = disks
        .iter()
        .filter(|d| dir.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dir_dev = fs::metadata(dir).ok()?.dev();
        let mount_dev = fs::metadata(best.mount_point()).ok()?.dev();
        if dir_dev != mount_dev {
            return None;
        }
    }
    Some(best.available_space())
}

/// Descriptors kept free beside the connections: the `.abt` files the (up
/// to two concurrent) assemblies open where the outputs are not held open
/// ([`hold_outputs_open`]; held outputs are counted on their own), the job
/// file, the runtime's own, stdio, and the raw source-tile cache (changelog
/// 38): up to 16 kept pack readers (`tile_cache::OPEN_READERS`), one
/// transient pack open per worker thread, and the cache writer's handle.
#[cfg(feature = "native")]
const FD_RESERVE: u64 = 96;

/// Whether a CLI `download` keeps its `outputs` output files open for the
/// whole run (changelog 39) beside `conns` connections under an open-file
/// limit of `limit` descriptors (`None`: no such limit): when
/// [`fds_needed`]`(conns) + outputs` fits. Otherwise every row block opens
/// its file for that one write, as all writes did before — the connections
/// keep their descriptors either way. Platforms without positional writes
/// never share a handle between writers, so they always reopen.
#[cfg(feature = "native")]
fn hold_outputs_open(conns: usize, outputs: usize, limit: Option<u64>) -> bool {
    cfg!(any(unix, windows)) && limit.is_none_or(|l| fds_needed(conns) + outputs as u64 <= l)
}

/// Descriptors a CLI `download` with `conns` connections may hold at once:
/// up to `conns` sockets in use, up to as many again idle in the client's
/// pool (`pool_max_idle_per_host` is `conns`), resolver sockets while
/// connections open, and [`FD_RESERVE`]. Measured on Linux at 256
/// connections: peaks of 263 to 548 open descriptors.
#[cfg(feature = "native")]
fn fds_needed(conns: usize) -> u64 {
    2 * conns as u64 + FD_RESERVE
}

/// The connections a run can hold under an open-file limit of `limit`
/// descriptors (`None`: no such limit): `conns`, or as many as
/// [`fds_needed`] fits when the limit is lower — at least 1.
#[cfg(feature = "native")]
fn connections_within(conns: usize, limit: Option<u64>) -> usize {
    match limit {
        Some(l) if fds_needed(conns) > l => {
            ((l.saturating_sub(FD_RESERVE) / 2) as usize).clamp(1, conns.max(1))
        }
        _ => conns,
    }
}

/// This process's open-file soft limit, first raised — best effort, never
/// fatal — towards the hard limit when it is below `need` descriptors.
/// `None` where there is no such limit: on Windows sockets and files are
/// handles, not descriptors, and no per-process cap of this kind applies.
///
/// macOS starts every process at a soft limit of 256 and many Linux systems
/// at 1 024; a run at the default 256 connections exceeds the first (see
/// [`fds_needed`]), and at the limit `socket()` fails with EMFILE — and so
/// does the `open()` of an output tile, which fails the run.
/// macOS refuses (EINVAL) a soft limit above `kern.maxfilesperproc`, so the
/// target is clamped to that there; a refused raise falls back to `need`.
#[cfg(feature = "native")]
fn open_file_limit(need: u64) -> Option<u64> {
    #[cfg(unix)]
    {
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: getrlimit only writes the struct it is handed.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
            return None;
        }
        let soft = lim.rlim_cur;
        let want = need as libc::rlim_t;
        if soft >= want || soft >= lim.rlim_max {
            return Some(soft as u64);
        }
        #[allow(unused_mut)]
        let mut hard_target = lim.rlim_max;
        #[cfg(target_vendor = "apple")]
        {
            hard_target = hard_target.min(max_files_per_proc());
        }
        for target in [hard_target, want.min(lim.rlim_max)] {
            if target <= soft {
                continue;
            }
            let raised = libc::rlimit { rlim_cur: target, rlim_max: lim.rlim_max };
            // SAFETY: setrlimit only reads the struct it is handed.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
                return Some(target as u64);
            }
        }
        Some(soft as u64)
    }
    #[cfg(not(unix))]
    {
        let _ = need;
        None
    }
}

/// `kern.maxfilesperproc`, the highest soft open-file limit macOS accepts;
/// 10 240 (`OPEN_MAX`) when it cannot be read.
#[cfg(all(feature = "native", target_vendor = "apple"))]
fn max_files_per_proc() -> libc::rlim_t {
    let mut n: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name, and an output buffer of the size passed.
    let rc = unsafe {
        libc::sysctlbyname(
            b"kern.maxfilesperproc\0".as_ptr().cast(),
            (&mut n as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && n > 0 { n as libc::rlim_t } else { 10_240 }
}

#[cfg(feature = "native")]
fn estimate_abt_bytes(tiles: &[SubTileSpec]) -> u64 {
    tiles.iter().map(|spec| {
        let bpr = spec.size_px as u64 * 2;
        let stride = (bpr + 255) & !255;
        44 + stride * spec.size_px as u64
    }).sum()
}

// -- .abt writer --------------------------------------------------------------

/// Write consecutive output rows of `file` (`path` names it in errors; the
/// first row's `y` gives the offset) as one block — each row's `size_px`
/// samples, then the stride's zero padding, exactly the bytes the per-row
/// writes before changelog 39 produced — in one positional write.
///
/// A positional write moves no cursor another writer relies on, so two
/// assemblies may write different rows of one file through one handle at
/// once, without a lock (changelog 39).
#[cfg(feature = "native")]
fn write_rows_at(file: &File, path: &Path, size_px: usize, stride: usize, rows: &[(u32, Vec<i16>)]) -> Result<()> {
    let Some(&(y0, _)) = rows.first() else { return Ok(()) };
    debug_assert!(rows.windows(2).all(|w| w[1].0 == w[0].0 + 1), "rows are consecutive");
    let mut block = vec![0u8; rows.len() * stride];
    for (k, (_, row_data)) in rows.iter().enumerate() {
        block[k * stride..k * stride + size_px * 2].copy_from_slice(bytemuck::cast_slice(row_data));
    }
    write_all_at(file, &block, 44 + y0 as u64 * stride as u64).with_context(|| {
        format!("write rows {}..{} of {}", y0, y0 as usize + rows.len(), path.display())
    })
}

/// All of `buf` at byte `offset` of `file`: positional writes (unix `pwrite`,
/// Windows `WriteFile` at an offset), retried until every byte is written.
/// Elsewhere through the handle's own cursor — such a handle is never shared
/// there ([`hold_outputs_open`]).
#[cfg(feature = "native")]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let at = offset + done as u64;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, &buf[done..], at);
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, &buf[done..], at);
        #[cfg(not(any(unix, windows)))]
        let n = {
            let mut f = file;
            f.seek(SeekFrom::Start(at)).and_then(|_| f.write(&buf[done..]))
        };
        match n {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Run `write` on output `path`'s file: `held`, the handle kept open for the
/// run (changelog 39), or — where the open-file limit could not hold every
/// output ([`hold_outputs_open`]) — the file opened now for this write
/// only, as every write did before.
#[cfg(feature = "native")]
fn with_output<T>(
    held: Option<&File>,
    path: &Path,
    purpose: &str,
    write: impl FnOnce(&File) -> Result<T>,
) -> Result<T> {
    match held {
        Some(f) => write(f),
        None => {
            let f = fs::OpenOptions::new().write(true).open(path)
                .with_context(|| format!("open {} for {purpose}", path.display()))?;
            write(&f)
        }
    }
}

#[cfg(feature = "native")]
struct AbtWriter {
    writer: BufWriter<File>,
    size_px: u32,
    stride: usize,
}

#[cfg(feature = "native")]
impl AbtWriter {
    fn create(path: &Path, sz: u32, ul_lat: f64, ul_lon: f64, pd: f64) -> Result<Self> {
        let bpr = sz as usize * 2;
        let stride = (bpr + 255) & !255;

        let f = File::create(path)?;
        // Skip set_len pre-allocation — file grows as strips write data.
        // Prevents "disk full" from allocating all output files upfront.
        let mut w = BufWriter::with_capacity(1024 * 1024, f);

        w.write_all(b"AETH")?;
        w.write_u16::<LittleEndian>(1)?;
        w.write_u16::<LittleEndian>(sz as u16)?;
        w.write_f64::<LittleEndian>(ul_lat)?;
        w.write_f64::<LittleEndian>(ul_lon)?;
        w.write_f64::<LittleEndian>(pd)?;
        w.write_f64::<LittleEndian>(pd)?;
        w.write_i16::<LittleEndian>(0)?;
        w.write_u16::<LittleEndian>(stride as u16)?;
        w.flush()?;

        Ok(AbtWriter { writer: w, size_px: sz, stride })
    }

    fn open_existing(path: &Path, sz: u32) -> Result<Self> {
        let bpr = sz as usize * 2;
        let stride = (bpr + 255) & !255;
        let f = fs::OpenOptions::new().write(true).open(path)?;
        let w = BufWriter::with_capacity(1024 * 1024, f);
        Ok(AbtWriter { writer: w, size_px: sz, stride })
    }

    #[allow(dead_code)]
    fn write_row(&mut self, y: u32, row: &[i16]) -> Result<()> {
        let offset = 44u64 + y as u64 * self.stride as u64;
        self.writer.seek(SeekFrom::Start(offset))?;
        // Bulk write — native LE byte order matches .abt format on x86.
        self.writer.write_all(bytemuck::cast_slice(row))?;
        let pad = self.stride - self.size_px as usize * 2;
        if pad > 0 {
            const ZEROS: [u8; 256] = [0u8; 256];
            self.writer.write_all(&ZEROS[..pad])?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> { self.writer.flush()?; Ok(()) }

    /// Flush and hand over the open file (the CLI `download` keeps every
    /// output open for its run, changelog 39).
    fn into_file(self) -> Result<File> {
        self.writer.into_inner().map_err(|e| e.into_error().into())
    }
}

// -- Tile fetch: typed failures, idle timeouts, stall timing ------------------

/// Connect timeout (TCP + TLS) for every native tile client.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Read-idle timeout for every native tile client: a response that delivers
/// no byte — header or body — for this long fails as a timeout.
///
/// Deliberately *not* a total timeout. The old client capped each request at
/// 30 s end to end, so on a link where 256 connections share a few Mbit/s a
/// tile that was arriving steadily was cut off near the end, its partial body
/// thrown away and re-fetched — and the waste compounded (measured: 7 Mbit/s,
/// 256 connections, 4925 timeouts, 248 MB discarded, fatal after 809 s; the
/// same link with this rule finishes in 148 s with no error).
pub const READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// A request that waits longer than this for its first byte, or between two
/// body chunks, is a STALLED tile (reported, not failed). Wall time is not the
/// measure: with 256 connections sharing a link, every tile takes
/// `connections × size / bandwidth` while moving at full speed.
const STALL_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(5);

/// The longest `Retry-After` honoured; a longer one is clamped to this.
const RETRY_AFTER_CAP: std::time::Duration = std::time::Duration::from_secs(120);

/// The HTTP client every native tile request goes through (CLI `download`).
#[cfg(not(target_arch = "wasm32"))]
fn tile_client(conns: usize) -> reqwest::Result<reqwest::Client> {
    tile_client_with(conns, CONNECT_TIMEOUT, READ_IDLE_TIMEOUT)
}

/// How long a pooled keep-alive socket may sit idle before the client closes
/// it (changelog 36; 5 s before). A run has idle gaps of a few seconds — a
/// strip boundary, two strips waiting for the RAM budget — and at 5 s each
/// such gap closed hundreds of warm sockets (measured ~700 at ≥ 512
/// connections) that the next strip then had to reconnect, TLS and all.
#[cfg(not(target_arch = "wasm32"))]
const POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// [`tile_client`] with explicit timeouts (tests shorten them).
///
/// "connection closed before message completed" comes from hyper reusing a
/// pooled keep-alive socket the server already closed; TCP keepalive detects
/// dead ones, and the per-tile retry (a reset is retried, changelog 27)
/// recovers the race that remains.
#[cfg(not(target_arch = "wasm32"))]
fn tile_client_with(
    conns: usize, connect: std::time::Duration, idle: std::time::Duration,
) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .pool_max_idle_per_host(conns)
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .tcp_keepalive(std::time::Duration::from_secs(15))
        .connect_timeout(connect)
        .read_timeout(idle)
        .redirect(tile_redirect_policy())
        .build()
}

/// How many redirects one tile request follows — reqwest's default.
#[cfg(not(target_arch = "wasm32"))]
const MAX_REDIRECTS: usize = 10;

/// Why a redirect is refused: it would leave `https` for a scheme without
/// transport security (a body fetched that way lands in the raw-tile cache).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct RedirectDowngrade {
    to: String,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Display for RedirectDowngrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused redirect from https to non-https URL {}", self.to)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl std::error::Error for RedirectDowngrade {}

/// `Err` when a redirect from `from` (the URL that answered 3xx) to `to`
/// would leave `https`. Any other redirect — another host included: tile
/// hosts and object stores redirect across hosts — is allowed.
#[cfg(not(target_arch = "wasm32"))]
fn redirect_allowed(from: Option<&reqwest::Url>, to: &reqwest::Url) -> std::result::Result<(), RedirectDowngrade> {
    match from {
        Some(f) if f.scheme() == "https" && to.scheme() != "https" => {
            Err(RedirectDowngrade { to: to.to_string() })
        }
        _ => Ok(()),
    }
}

/// The native tile client's redirect policy: reqwest's default (follow up to
/// [`MAX_REDIRECTS`]) minus any `https` → non-`https` step. A refusal is a
/// reqwest redirect error, which — like "too many redirects" before it — is
/// never retried and is classed `other`.
#[cfg(not(target_arch = "wasm32"))]
fn tile_redirect_policy() -> reqwest::redirect::Policy {
    let limited = reqwest::redirect::Policy::limited(MAX_REDIRECTS);
    reqwest::redirect::Policy::custom(move |attempt| {
        match redirect_allowed(attempt.previous().last(), attempt.url()) {
            Ok(()) => limited.redirect(attempt),
            Err(e) => attempt.error(e),
        }
    })
}

/// A tile request the server answered with a non-2xx status.
///
/// Displays as `HTTP <code>`, the text the tallies and logs always carried.
#[derive(Debug)]
struct HttpStatus {
    code: u16,
    /// `Retry-After`, in delta-seconds form only (an HTTP-date is ignored).
    retry_after: Option<std::time::Duration>,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.code)
    }
}

impl std::error::Error for HttpStatus {}

/// The per-tile cap ([`TILE_DEADLINE`]) ran out — across attempts, back-offs
/// and `Retry-After` waits. Classed `timeout` ([`FetchFailure::of`]), never
/// retried; like every timeout it never moves the connection window.
#[derive(Debug)]
struct TileDeadlineExpired;

impl std::fmt::Display for TileDeadlineExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tile deadline expired (timed out across all attempts)")
    }
}

impl std::error::Error for TileDeadlineExpired {}

/// Wall-clock cap for one source tile across ALL its attempts, back-off
/// sleeps and `Retry-After` waits (CLI `download`; changelog 28). When it
/// runs out the tile stops, is classed `timeout`, and goes to the parent fill
/// like any other failure ([`PARENT_FILL_DEADLINE`] on top: 50 s worst case).
///
/// The read-idle timeout alone left two holes: a silent server cost
/// 6 × 15 s attempts + 23 s back-off before the fill (113 s), and a trickle
/// whose gaps stay under 15 s had no limit at all. 20 s since changelog 30
/// (60 s before): a tile still failing then is filled from a coarser zoom
/// and reported `[Degraded]`, which the consumer's repair job refetches —
/// holding a connection longer for one tile cost the whole pass more than
/// that refetch does. A job may set its own via `tile_deadline_s`.
pub const TILE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

fn parse_retry_after(v: Option<&reqwest::header::HeaderValue>) -> Option<std::time::Duration> {
    let secs: u64 = v?.to_str().ok()?.trim().parse().ok()?;
    Some(std::time::Duration::from_secs(secs).min(RETRY_AFTER_CAP))
}

/// Whether a failed attempt is worth another try — decided from the error's
/// TYPE, never from its message.
///
/// The message cannot be used: reqwest quotes the URL in every transport
/// error, so a check for decode words (`"png"`) matched every `….png` tile
/// URL and silently disabled the retries for all connection resets and
/// pre-header timeouts against PNG services (AWS Terrarium among them).
///
/// * a transport failure of any kind (connect, reset, timeout, truncated
///   body) — retry;
/// * HTTP 429 and 5xx — retry; any other status (404, 403, 410 …) is the
///   server's final answer;
/// * anything of our own (decode, tile geometry) — permanent.
fn is_retryable(e: &anyhow::Error) -> bool {
    if let Some(s) = e.downcast_ref::<HttpStatus>() {
        return s.code == 429 || (500..=599).contains(&s.code);
    }
    if let Some(r) = e.downcast_ref::<reqwest::Error>() {
        return !(r.is_builder() || r.is_redirect());
    }
    false
}

/// How one fetch attempt went, whether or not it succeeded.
#[derive(Clone, Copy, Debug, Default)]
struct FetchTiming {
    /// From sending the request to the response head (includes connect).
    first_byte: std::time::Duration,
    /// Longest wait between two body chunks (0 when the body came in one).
    max_gap: std::time::Duration,
}

impl FetchTiming {
    fn stalled(&self) -> bool {
        self.first_byte > STALL_THRESHOLD || self.max_gap > STALL_THRESHOLD
    }
}

/// One GET of one tile: the body, or a typed error ([`HttpStatus`] or the
/// `reqwest::Error` itself), plus its stall timing. No retry here.
async fn fetch_tile_body(
    client: &reqwest::Client, url: &str,
) -> (Result<Vec<u8>>, FetchTiming) {
    fetch_tile_body_until(client, url, None).await
}

/// [`fetch_tile_body`], abandoned at `deadline` (the tile's
/// [`TILE_DEADLINE`]) with a [`TileDeadlineExpired`] error. The timing is
/// still reported for the part that ran: an expiry before the response head
/// counts its wait as `first_byte`, one in the body counts the open gap.
/// `None` never touches the timer (the wasm32 build passes `None`).
async fn fetch_tile_body_until(
    client: &reqwest::Client, url: &str, deadline: Option<tokio::time::Instant>,
) -> (Result<Vec<u8>>, FetchTiming) {
    let mut timing = FetchTiming::default();
    let t0 = Instant::now();
    let send = client.get(url).send();
    let sent = match deadline {
        None => Some(send.await),
        Some(d) => tokio::time::timeout_at(d, send).await.ok(),
    };
    let resp = match sent {
        Some(Ok(r)) => r,
        Some(Err(e)) => {
            timing.first_byte = t0.elapsed();
            return (Err(e.into()), timing);
        }
        None => {
            timing.first_byte = t0.elapsed();
            return (Err(TileDeadlineExpired.into()), timing);
        }
    };
    timing.first_byte = t0.elapsed();
    let status = resp.status();
    if !status.is_success() {
        let err = HttpStatus {
            code: status.as_u16(),
            retry_after: parse_retry_after(resp.headers().get(reqwest::header::RETRY_AFTER)),
        };
        return (Err(err.into()), timing);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut resp = resp;
        // A declared length over the cap is refused before reading, and the
        // hint reserves at most BODY_HINT_MAX_BYTES (it once reserved whatever
        // the header claimed: 10^15 bytes aborted the process).
        if let Err(e) = check_declared_body_len(resp.content_length()) {
            return (Err(e), timing);
        }
        let mut body = Vec::with_capacity(body_capacity_hint(resp.content_length()));
        let mut last = Instant::now();
        loop {
            let next = match deadline {
                None => Some(resp.chunk().await),
                Some(d) => tokio::time::timeout_at(d, resp.chunk()).await.ok(),
            };
            match next {
                Some(Ok(Some(c))) => {
                    let gap = last.elapsed();
                    if gap > timing.max_gap { timing.max_gap = gap; }
                    last = Instant::now();
                    // Stop reading the moment the body outgrows the cap.
                    if let Err(e) = check_body_len(body.len().saturating_add(c.len())) {
                        return (Err(e), timing);
                    }
                    body.extend_from_slice(&c);
                }
                Some(Ok(None)) => return (Ok(body), timing),
                Some(Err(e)) => {
                    let gap = last.elapsed();
                    if gap > timing.max_gap { timing.max_gap = gap; }
                    return (Err(e.into()), timing);
                }
                None => {
                    let gap = last.elapsed();
                    if gap > timing.max_gap { timing.max_gap = gap; }
                    return (Err(TileDeadlineExpired.into()), timing);
                }
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = deadline;
        // The browser's fetch buffers the body itself and cannot be cut off
        // mid-stream from here: refuse a declared length over the cap before
        // asking for the bytes, and what arrived over it before copying it.
        if let Err(e) = check_declared_body_len(resp.content_length()) {
            return (Err(e), timing);
        }
        match resp.bytes().await {
            Ok(b) => match check_body_len(b.len()) {
                Ok(()) => (Ok(b.to_vec()), timing),
                Err(e) => (Err(e), timing),
            },
            Err(e) => (Err(e.into()), timing),
        }
    }
}

// -- Connection limiter -------------------------------------------------------

/// HTTP 429/503 answers within one second that cut the window.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the browser path has its own fetch pool
const THROTTLE_EVENTS_TO_CUT: usize = 3;

/// The lowest the connection window goes: a quarter of the configured
/// connections, at least 16 — and never above the configured value.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the browser path has its own fetch pool
fn throttle_floor(max: usize) -> usize {
    (max / 4).max(16).min(max)
}

/// One per-second window decision (CLI `download`, CONTRACT changelog 30).
///
/// * `throttled >= 3` (that many responses in the second were HTTP 429 or
///   503) — cut by 25 %, not below `floor`: the server asked us to slow down;
/// * no such response — grow by 10 % (at least 1), not above `max`;
/// * 1–2 — hold: a lone 503 is the server's business, not a trend.
///
/// Nothing else moves it: timeouts, connection resets and slow bodies are
/// the network's weather, and shrinking the window on them is what collapsed
/// a 250 Mbit/s link to a trickle (the old AIMD halved on any of them).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the browser path has its own fetch pool
fn throttle_step(window: usize, floor: usize, max: usize, throttled: usize) -> usize {
    if throttled >= THROTTLE_EVENTS_TO_CUT {
        (window - window / 4).max(floor)
    } else if throttled == 0 {
        (window + (window / 10).max(1)).min(max)
    } else {
        window
    }
}

/// The connection gate of one CLI `download` run: at most `max` (the job's
/// `max_connections`, default 256) source-tile requests at once — a fixed
/// semaphore, as the fast 0.2.x builds had — with one throttle on top: a
/// window that a burst of HTTP 429/503 answers cuts by 25 % a second (floor
/// [`throttle_floor`]) and clean seconds grow back by 10 %.
///
/// A cut applies to NEW acquisitions only: nothing is withdrawn from
/// requests in flight and nothing is owed — a slot is admitted whenever fewer
/// than `window` are active, so the moment a cut is lifted (or the window
/// grows) waiting tiles start at once. A tile keeps its slot through its
/// retries and back-offs (that is the implicit throttle of a failing server)
/// and hands it back before the parent fill.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the browser path has its own fetch pool
struct ConnGate {
    /// `max` permits, never resized: the FIFO queue of waiting tiles.
    sem: Semaphore,
    max: usize,
    floor: usize,
    window: AtomicUsize,
    /// Slots admitted and not yet handed back.
    active: AtomicUsize,
    /// Wakes a tile waiting for admission (a slot came back, the window grew).
    admit: tokio::sync::Notify,
    /// HTTP 429/503 answers in the current second.
    throttled: AtomicUsize,
    /// `Retry-After` gate: no new request before this, in ms since `t0`.
    not_before_ms: AtomicU64,
    t0: Instant,
    min_seen: AtomicUsize,
    cuts: AtomicUsize,
}

/// One admitted request slot of a [`ConnGate`]; handed back on drop.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the browser path has its own fetch pool
struct Slot<'a> {
    _permit: tokio::sync::SemaphorePermit<'a>,
    gate: &'a ConnGate,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.gate.active.fetch_sub(1, Ordering::AcqRel);
        self.gate.admit.notify_one();
    }
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // the browser path has its own fetch pool
impl ConnGate {
    fn new(max: usize) -> Self {
        let max = max.max(1);
        Self {
            sem: Semaphore::new(max),
            max,
            floor: throttle_floor(max),
            window: AtomicUsize::new(max),
            active: AtomicUsize::new(0),
            admit: tokio::sync::Notify::new(),
            throttled: AtomicUsize::new(0),
            not_before_ms: AtomicU64::new(0),
            t0: Instant::now(),
            min_seen: AtomicUsize::new(max),
            cuts: AtomicUsize::new(0),
        }
    }

    fn window(&self) -> usize { self.window.load(Ordering::Relaxed) }

    /// Slots currently admitted.
    #[cfg_attr(not(test), allow(dead_code))]
    fn active(&self) -> usize { self.active.load(Ordering::Relaxed) }

    /// Wait out any `Retry-After`, queue for a slot (FIFO), then wait until
    /// fewer than `window` slots are active.
    async fn acquire(&self) -> Slot<'_> {
        self.wait_retry_after().await;
        let permit = self.sem.acquire().await.expect("download gate never closes");
        loop {
            // Registered before the check: a slot handed back in between
            // leaves a stored wake-up instead of being missed.
            let woken = self.admit.notified();
            let a = self.active.load(Ordering::Acquire);
            if a < self.window.load(Ordering::Acquire) {
                if self.active
                    .compare_exchange(a, a + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Slot { _permit: permit, gate: self };
                }
                continue;
            }
            woken.await;
        }
    }

    async fn wait_retry_after(&self) {
        let nb = self.not_before_ms.load(Ordering::Relaxed);
        let now = self.t0.elapsed().as_millis() as u64;
        if nb > now {
            tokio::time::sleep(std::time::Duration::from_millis(nb - now)).await;
        }
    }

    /// Record one finished attempt: only HTTP 429/503 count toward a cut;
    /// a `Retry-After` also holds back every new request until it passes.
    fn observe(&self, failure: Option<FetchFailure>, retry_after: Option<std::time::Duration>) {
        if matches!(failure, Some(FetchFailure::Http(429 | 503))) {
            self.throttled.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(d) = retry_after {
            let until = (self.t0.elapsed() + d).as_millis() as u64;
            self.not_before_ms.fetch_max(until, Ordering::Relaxed);
        }
    }

    /// The once-a-second decision ([`throttle_step`]).
    fn tick(&self) {
        let throttled = self.throttled.swap(0, Ordering::Relaxed);
        let old = self.window();
        let new = throttle_step(old, self.floor, self.max, throttled);
        if new == old {
            return;
        }
        self.window.store(new, Ordering::Release);
        if new < old {
            self.cuts.fetch_add(1, Ordering::Relaxed);
            self.min_seen.fetch_min(new, Ordering::Relaxed);
        } else {
            // Admit up to the growth at once — no debt to pay off first.
            for _ in 0..new - old {
                self.admit.notify_one();
            }
        }
    }

    /// The `[Stats] Connection window:` line (additive, CONTRACT §1.2).
    fn summary_line(&self) -> String {
        format!(
            "[Stats] Connection window: start {}, min {}, final {} (adaptive {}..={}, {} back-off(s))",
            self.max, self.min_seen.load(Ordering::Relaxed), self.window(),
            self.floor, self.max, self.cuts.load(Ordering::Relaxed)
        )
    }
}

// -- Async download -----------------------------------------------------------

/// One source tile as [`download_tiles`] hands it back: `(x, y, samples and
/// edge)`, or the failure when neither the tile nor an ancestor supplied it.
#[cfg(feature = "native")]
type TileResult = (u32, u32, Result<(Vec<f32>, usize)>);

/// How long a CLI `download` waits for its first source tile — the edge
/// probe — before it sizes the first strip without it (changelog 36). A tile
/// still out by then is a stall by [`STALL_THRESHOLD`]'s own measure; the
/// first strip is then sized for [`MAX_TILE_PX`] tiles, as every strip before
/// the first decode used to be, and takes the probe over when it lands.
#[cfg(feature = "native")]
const EDGE_PROBE_WAIT: std::time::Duration = STALL_THRESHOLD;

/// The edge probe of a CLI `download` run: the first tile of the first
/// strip, fetched alone before any strip is sized, then handed to that
/// strip (never fetched again).
#[cfg(feature = "native")]
enum EdgeProbe {
    /// Finished within [`EDGE_PROBE_WAIT`].
    Done(Vec<TileResult>),
    /// Still running; the first strip awaits it.
    Running(tokio::task::JoinHandle<Vec<TileResult>>),
}

/// The per-run context [`download_tiles`] fetches through (CLI `download`).
///
/// Owned and cheap to clone (reference counts only): every tile runs as its
/// own task (see [`download_tiles`]) and takes its own copy.
#[cfg(feature = "native")]
#[derive(Clone)]
struct FetchCtx {
    client: reqwest::Client,
    url_template: Arc<str>,
    zoom: u32,
    /// The run's decoder, seam filter included (changelog 49).
    decoder: TileDecoder,
    /// Tile tasks one [`download_tiles`] call keeps alive at once (what its
    /// `buffer_unordered` allowed before changelog 36); the gate decides how
    /// many of them request at once.
    concurrency: usize,
    progress: Arc<AtomicUsize>,
    total: usize,
    stats: Arc<DownloadStats>,
    start_time: Instant,
    gate: Arc<ConnGate>,
    /// Tiles handed to [`download_tiles`] that have not been admitted by the
    /// gate yet; each admission takes one off. The strip launcher reads it to
    /// start the next strip before the pool runs dry (`None`: not tracked).
    unstarted: Option<Arc<AtomicUsize>>,
    /// Shared ancestor fetches for the parent fill (one per run).
    ancestors: Arc<AncestorCache>,
    /// Per-tile cap over all attempts ([`TILE_DEADLINE`] unless the job sets
    /// `tile_deadline_s`).
    tile_deadline: std::time::Duration,
    /// The run's raw source-tile cache (`cache_dir`, changelog 38).
    cache: Option<CacheUse>,
    /// Called where each tile body is decoded (tests: proves that the tiles
    /// of one call decode in parallel).
    #[cfg(test)]
    on_decode: Option<fn()>,
}

/// How one CLI `download` run uses its raw source-tile cache (changelog 38).
#[cfg(feature = "native")]
#[derive(Clone)]
struct CacheUse {
    cache: Arc<TileCache>,
    /// The fetch set's index entries that can be hits, looked up once before
    /// any request (`(x, y)` at the run's zoom).
    index: Arc<std::collections::HashMap<(u32, u32), tile_cache::Entry>>,
    /// The fetch-set tiles without such an entry that the cache can derive
    /// from finer cached tiles (changelog 40), found by the same lookup.
    derivable: Arc<std::collections::HashSet<(u32, u32)>>,
    /// Whether the run's own tiles are read from the cache. A repair job's
    /// are not — it refetches its listed tiles on purpose — but their fresh
    /// answers are still written, replacing the cached ones.
    read: bool,
}

#[cfg(feature = "native")]
impl CacheUse {
    /// Tile `(x, y)` from the cache, if its entry is there and its body
    /// still checks out: `Ok` the decoded tile (the seam filter run on it,
    /// as on a fetched one — changelog 49), `Err` a cached HTTP 404. A body
    /// that fails its CRC or its decode is no hit (`None`): the tile is
    /// fetched and its entry rewritten.
    fn hit(&self, zoom: u32, x: u32, y: u32, decoder: TileDecoder) -> Option<Result<(Vec<f32>, usize)>> {
        if !self.read {
            return None;
        }
        let e = self.index.get(&(x, y))?;
        match self.cache.read(zoom, x, y, e)? {
            Cached::NoTile => Some(Err(HttpStatus { code: 404, retry_after: None }.into())),
            Cached::Body(body) => decoder.decode(&body, zoom, false).ok().map(Ok),
            Cached::Derived(body) => decoder.decode(&body, zoom, true).ok().map(Ok),
        }
    }

    /// Tile `(x, y)` derived from the finer tiles the cache holds
    /// (changelog 40) when [`Self::hit`] had none: `Ok` the derived samples,
    /// `Err` an HTTP 404 when none of its children has a tile, `None` when
    /// it cannot be derived after all — the tile is then fetched (nothing is
    /// ever requested for a child). Tried for the tiles the run-start lookup
    /// found derivable and for those whose own entry failed its CRC or
    /// decode; never for a repair job's tiles.
    async fn derive(&self, zoom: u32, x: u32, y: u32) -> Option<Result<(Vec<f32>, usize)>> {
        if !self.read || !(self.derivable.contains(&(x, y)) || self.index.contains_key(&(x, y))) {
            return None;
        }
        match self.cache.derive(zoom, x, y).await? {
            tile_cache::Derived::NoTile => Some(Err(HttpStatus { code: 404, retry_after: None }.into())),
            tile_cache::Derived::Body(grid, edge) => Some(Ok((grid, edge))),
        }
    }
}

/// Whether a final fetch error is the service's HTTP 404, "no tile here".
#[cfg(feature = "native")]
fn is_http_404(e: &anyhow::Error) -> bool {
    e.downcast_ref::<HttpStatus>().is_some_and(|h| h.code == 404)
}

/// Open the job's raw source-tile cache, if it names one (changelog 38). A
/// directory that cannot be used costs one `[Warn]` line and the run goes on
/// without a cache — never an error. It derives with the run's seam filter
/// (changelog 49).
#[cfg(feature = "native")]
fn open_tile_cache(job: &DownloadJob, decoder: TileDecoder) -> Option<Arc<TileCache>> {
    let dir = job.cache_dir.as_deref().filter(|d| !d.as_os_str().is_empty())?;
    match TileCache::open_for_run(dir, &job.url_template, &job.encoding, decoder.seam) {
        Ok(c) => Some(c),
        Err(reason) => {
            eprintln!("[Warn] cache_dir {} cannot be used ({reason}); downloading without cache",
                      dir.display());
            None
        }
    }
}

/// Fetch, retry, parent-fill, classify and report each tile in `coords`.
///
/// Each tile is its own tokio task (changelog 36), so the runtime spreads the
/// TLS, body copies and decodes of one strip over all its worker threads.
/// They used to be futures of one `buffer_unordered` stream inside the
/// strip's single task — one thread at a time: at 256 connections that
/// thread sat at ~100 % CPU while the run plateaued at ~230 tiles/s. At most
/// `concurrency` tile tasks of one call are alive at once, as that stream
/// allowed; the run's [`ConnGate`] still decides how many of them request at
/// once, and each holds its decoded tile until the caller takes the results,
/// as before. Results come back in completion order, as before.
#[cfg(feature = "native")]
async fn download_tiles(ctx: &FetchCtx, coords: Vec<(u32, u32)>) -> Vec<TileResult> {
    let cap = ctx.concurrency.max(1);
    let mut todo = coords.into_iter();
    let mut out = Vec::with_capacity(todo.len());
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        while tasks.len() < cap {
            let Some((tx, ty)) = todo.next() else { break };
            let ctx = ctx.clone();
            tasks.spawn(async move { fetch_tile(&ctx, tx, ty).await });
        }
        match tasks.join_next().await {
            Some(Ok(r)) => out.push(r),
            // A tile that panics fails its strip, as it did when it ran
            // inside the strip's task. Nothing cancels a tile task but the
            // runtime shutting down, which takes this caller with it.
            Some(Err(e)) => match e.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(e) => panic!("tile task cancelled: {e}"),
            },
            None => break,
        }
    }
    out
}

/// The network half of [`fetch_tile`]: wait for a gate slot, fetch with
/// retries and back-offs inside the tile deadline, decode, hand the slot
/// back. Returns when the tile was admitted, its result, its first stalled
/// attempt, and — when the run has a raw source-tile cache — the body that
/// decoded.
#[cfg(feature = "native")]
async fn fetch_over_network(
    ctx: &FetchCtx, tx: u32, ty: u32,
) -> (Instant, Result<(Vec<f32>, usize)>, Option<FetchTiming>, Option<Vec<u8>>) {
    let (zoom, decoder, tile_deadline) = (ctx.zoom, ctx.decoder, ctx.tile_deadline);
    let (stats, gate) = (&*ctx.stats, &*ctx.gate);
    let url = ctx.url_template
        .replace("{x}", &tx.to_string())
        .replace("{y}", &ty.to_string())
        .replace("{z}", &zoom.to_string());

    // The run's connection gate (fixed `max_connections`, cut only by
    // 429/503 bursts) — also what keeps several strips in flight from
    // multiplying the connections.
    let slot = gate.acquire().await;
    if let Some(u) = &ctx.unstarted {
        u.fetch_sub(1, Ordering::Relaxed);
    }
    let t0 = Instant::now();
    // The tile's whole budget: attempts, back-offs, Retry-After.
    let deadline = tokio::time::Instant::now() + tile_deadline;
    let cur_flight = stats.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
    stats.peak_in_flight.fetch_max(cur_flight, Ordering::Relaxed);

    // Retry loop: up to STRIP_MAX_RETRIES retries, capped exponential
    // backoff (1, 2, 4, 8, 8 s) or the server's Retry-After when it asks for
    // longer. What retries is decided by the error's type ([`is_retryable`]):
    // transport failures, 429 and 5xx do; other statuses and decode errors do
    // not. The extra attempts target the largest tiles: their first try can
    // fail under peak concurrency, but once the backoff elapses the strip has
    // drained and a retry gets the bandwidth.
    const MAX_RETRIES: u32 = STRIP_MAX_RETRIES;
    let mut result: Result<(Vec<f32>, usize)> = Err(anyhow::anyhow!("not started"));
    let mut stall: Option<FetchTiming> = None;
    let mut retry_after: Option<std::time::Duration> = None;
    // The body that decoded, for the raw source-tile cache (`None` without one).
    let mut kept: Option<Vec<u8>> = None;

    // All of it runs inside the tile's TILE_DEADLINE: an attempt still in
    // flight at the deadline is abandoned, and a back-off or Retry-After that
    // would end past it is not slept — either way the tile stops as a
    // `timeout` failure (TileDeadlineExpired) and goes to the parent fill.
    // That bounds the silent server and the trickle. The slot is HELD through
    // every back-off: a failing server sees fewer requests without any window
    // cut.
    for attempt in 0..=MAX_RETRIES {
        if attempt > 0 {
            let backoff = std::time::Duration::from_millis((1000u64 << (attempt - 1)).min(8000));
            let wait = backoff.max(retry_after.unwrap_or_default());
            if tokio::time::Instant::now() + wait >= deadline {
                result = Err(TileDeadlineExpired.into());
                break;
            }
            stats.retries.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(wait).await;
            if tokio::time::timeout_at(deadline, gate.wait_retry_after()).await.is_err() {
                result = Err(TileDeadlineExpired.into());
                break;
            }
        }
        let (body, timing) = fetch_tile_body_until(&ctx.client, &url, Some(deadline)).await;
        stats.note_first_byte(&timing);
        if stall.is_none() && timing.stalled() { stall = Some(timing); }
        result = match body {
            Ok(body) => {
                stats.bytes_downloaded.fetch_add(body.len() as u64, Ordering::Relaxed);
                // Decoded inline, on the tile's worker (1.6 ms mean, 3.4 ms
                // max per 256 px tile, measured): `spawn_blocking` spread it
                // over ~90 more threads and ran 20–30 % fewer tiles/s once the
                // CPUs were the limit (changelog 36).
                #[cfg(test)]
                if let Some(hook) = ctx.on_decode { hook(); }
                // The seam filter runs here too (changelog 49); the cache
                // keeps the body as it arrived.
                let decoded = decoder.decode(&body, zoom, false);
                if decoded.is_ok() && ctx.cache.is_some() {
                    kept = Some(body);
                }
                decoded
            }
            Err(e) => Err(e),
        };
        retry_after = result.as_ref().err()
            .and_then(|e| e.downcast_ref::<HttpStatus>())
            .and_then(|h| h.retry_after);
        gate.observe(result.as_ref().err().map(FetchFailure::of), retry_after);
        match &result {
            Ok(_) => break,
            Err(e) if !is_retryable(e) => break,
            Err(_) => {}
        }
    }

    // The request part is over: hand the slot back before the parent fill,
    // whose ancestor fetches are shared per run and capped by their own
    // deadline — a slot held idle through them (up to 30 s) is a connection
    // no tile can use.
    stats.in_flight.fetch_sub(1, Ordering::Relaxed);
    drop(slot);
    (t0, result, stall, kept)
}

/// One source tile's whole life in a CLI `download` run: answered from the
/// raw source-tile cache when it holds the tile (no slot, no request), else
/// fetched ([`fetch_over_network`]) and its answer cached; then, for both
/// alike, parent-fill, classify, report.
#[cfg(feature = "native")]
async fn fetch_tile(ctx: &FetchCtx, tx: u32, ty: u32) -> TileResult {
    let (zoom, decoder, total) = (ctx.zoom, ctx.decoder, ctx.total);
    let (stats, gate, progress) = (&*ctx.stats, &*ctx.gate, &*ctx.progress);

    // The raw source-tile cache (changelog 38). A hit takes no connection
    // slot and makes no request: it counts as started at once (`unstarted`,
    // which the strip launcher watches) and is decoded from the cached
    // bytes. From the parent fill on, a hit and a fetched tile are the same
    // tile — same pixels, same counts, same progress line. A cached 404 is
    // the 404 the service gave, and goes to the parent fill as one. A tile
    // the cache does not hold but can derive from the finer tiles it does
    // (changelog 40) is the same kind of hit — no slot, no request, derived
    // here on the tile's worker — and a derived 404 (none of its children
    // has a tile) goes to the parent fill like a cached one.
    let t_hit = Instant::now();
    let mut used = tile_cache::Use::Hit;
    let mut hit = ctx.cache.as_ref().and_then(|c| c.hit(zoom, tx, ty, decoder));
    if hit.is_none() {
        if let Some(c) = &ctx.cache {
            hit = c.derive(zoom, tx, ty).await;
            used = tile_cache::Use::Derived;
        }
    }
    let (t0, mut result, stall) = match hit {
        Some(r) => {
            if let Some(c) = &ctx.cache {
                c.cache.count(used);
            }
            if let Some(u) = &ctx.unstarted {
                u.fetch_sub(1, Ordering::Relaxed);
            }
            (t_hit, r, None)
        }
        None => {
            let (t0, result, stall, body) = fetch_over_network(ctx, tx, ty).await;
            if let Some(c) = &ctx.cache {
                c.cache.count(tile_cache::Use::Fetched);
                // Worth keeping: a body that decoded, and a 404. Never a
                // failure, a timeout or an undecodable body — nor anything
                // the parent fill below makes of the tile.
                let keep = match (&result, body) {
                    (Ok(_), Some(body)) => Some(Cached::Body(body)),
                    (Err(e), _) if is_http_404(e) => Some(Cached::NoTile),
                    _ => None,
                };
                if let Some(item) = keep {
                    c.cache.store(zoom, tx, ty, item, false).await;
                }
            }
            (t0, result, stall)
        }
    };

    // Terrarium NODATA voids: if this tile came back with blank pixels,
    // backfill only those from real (upsampled) data in the coarser parent
    // tiles instead of leaving a -16 km pit / stripe. A tile that never
    // arrived at all is the same hole at a larger scale, so it gets the same
    // repair. `result` keeps the failure, so the classification below still
    // sees it: the backfill supplies pixels, it does not un-fail the request.
    // Bounded by PARENT_FILL_DEADLINE (see there for the worst case).
    let mut repair: Option<ParentFill> = None;
    // Ancestors come from the run's shared AncestorCache: each one is fetched
    // once, however many descendants need it.
    if result.is_err() {
        repair = fill_from_parents_cached(
            &ctx.ancestors, zoom, tx, ty, None, PARENT_FILL_DEADLINE,
        ).await;
        if repair.is_some() {
            stats.backfilled.fetch_add(1, Ordering::Relaxed);
        }
    } else if matches!(&result, Ok((g, _)) if g.iter().any(|&v| v <= NODATA_M)) {
        if let Ok((g, ts)) = result {
            // The void samples before the fill — the service's own and the
            // seam filter's (SEAM_VOID_M, also below NODATA_M) — and after:
            // `[Stats] Backfill:` and the tile's `[Backfill]` line
            // (changelog 49). They used to be filled without a word.
            let seam = |g: &[f32]| if decoder.seam { g.iter().filter(|&&v| v == SEAM_VOID_M).count() } else { 0 };
            let void = g.iter().filter(|&&v| v <= NODATA_M).count();
            let seam_before = seam(&g);
            let fill = fill_from_parents_cached(
                &ctx.ancestors, zoom, tx, ty, Some((g, ts)), PARENT_FILL_DEADLINE,
            )
            .await;
            if let Some(f) = &fill {
                let left = f.grid.iter().filter(|&&v| v <= NODATA_M).count();
                stats.note_backfill(zoom, tx, ty, void, seam_before, left, seam(&f.grid), &f.filled);
            }
            result = fill
                .map(|f| (f.grid, f.edge))
                .ok_or_else(|| anyhow::anyhow!("unreachable: edge was known"));
        }
    }

    let tile_us = t0.elapsed().as_micros() as u64;
    stats.tile_us_sum.fetch_add(tile_us, Ordering::Relaxed);
    stats.tile_us_max.fetch_max(tile_us, Ordering::Relaxed);
    stats.tile_us_min.fetch_min(tile_us, Ordering::Relaxed);
    if let Ok((_, edge)) = &result {
        let _ = stats.tile_edge.compare_exchange(0, *edge, Ordering::Relaxed, Ordering::Relaxed);
    }

    // Classify final result (only after all retries exhausted).
    //
    // A 404 the parent backfill repaired is DATA — the service has no tile at
    // this zoom and the coarser one is what exists — so it counts as OK, as
    // before (CONTRACT changelog 16).
    //
    // Any other failure the backfill repaired is DEGRADED: the tile exists at
    // this zoom and we failed to get it, so its pixels are a coarser
    // stand-in. It is classified in the error tallies like an unrepaired
    // failure and NOT counted as OK — reporting it as OK let a consumer cache
    // 2 m near-field terrain that was silently z14-or-coarser. One
    // `[Degraded]` line per tile names it; it stays out of the fatal majority
    // (see `fatal_errors`), because its output is coarse, not void.
    match (&result, &repair) {
        (Ok(_), _) => { stats.ok_count.fetch_add(1, Ordering::Relaxed); }
        (Err(e), repair) => {
            let msg = format!("{:#}", e);
            let why = FetchFailure::of(e);
            match repair {
                Some(_) if why == FetchFailure::Http(404) => {
                    stats.ok_count.fetch_add(1, Ordering::Relaxed);
                }
                Some(fill) => {
                    stats.record_failure(why, zoom, tx, ty, &msg);
                    let from = fill.coarsest_zoom.unwrap_or(zoom.saturating_sub(1));
                    if let Some(line) = stats.note_degraded(zoom, tx, ty, why, from) {
                        // stderr, and the `AETHER_DIAG_FILE` too (changelog 46).
                        crate::diag::err_kept(&line);
                    }
                }
                None => stats.record_failure(why, zoom, tx, ty, &msg),
            }
        }
    }

    // Warn about tiles that STALLED — waited past STALL_THRESHOLD for a first
    // byte or between body chunks. Not wall time: under a shared link every
    // tile is slow while moving at full speed.
    if let Some(t) = &stall {
        stats.note_stall(zoom, tx, ty, t);
    }

    // Progress line with running throughput + error count, every whole
    // percent (CONTRACT §1.2): a large job used to sit silent for minutes
    // between 10 % lines. Tiles finish on several threads at once now, so
    // the count is taken and its line written under stderr's lock: the lines
    // reach the stream in count order, as they did when one thread ran a
    // strip. (No await below: the lock never travels with the task.) Each
    // line also goes to the `AETHER_DIAG_FILE` when that is set (changelog
    // 46), in the same order: the sink is resolved here, before the lock
    // (see `diag::err_kept`).
    crate::diag::to_file();
    {
        let _in_order = std::io::stderr().lock();
        let done = progress.fetch_add(1, Ordering::Relaxed) + 1;
        let pct = done * 100 / total;
        let prev_pct = (done - 1) * 100 / total;
        if pct > prev_pct || done == total {
            let elapsed = ctx.start_time.elapsed().as_secs_f64();
            let mb = stats.bytes_downloaded.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
            let tp = if elapsed > 0.0 { mb / elapsed } else { 0.0 };
            let errs = stats.total_errors();
            let in_fl = stats.in_flight.load(Ordering::Relaxed);
            // `window` is a trailing field (changelog 30): the plugin matches
            // the prefix `[Download] <pct>% (<done>/<total>)`. `err_kept`
            // re-takes the (reentrant) lock this thread already holds.
            crate::diag::err_kept(&format!(
                "[Download] {}% ({}/{}) — {:.1} MB/s, {} errors, {} in-flight, window {}",
                pct, done, total, tp, errs, in_fl, gate.window()
            ));
        }
    }

    (tx, ty, repair.map(|f| Ok((f.grid, f.edge))).unwrap_or(result))
}

// -- Raw-bytes download (no decode) for WASM single-threaded mode -------------
//
// In WASM, `download_strip` calls `decode_png()` inside each async future.
// Since WASM is single-threaded, only one PNG decodes at a time even though
// `buffer_unordered(600)` queues many requests — the synchronous CPU work
// serialises all futures at the decode step.
//
// `download_strip_raw` separates download from decode: it fetches ALL tiles as
// raw `Vec<u8>` bytes concurrently (the browser handles ~100 HTTP/2 streams),
// then the caller decodes PNGs sequentially after the network phase completes.
// This fully saturates the network instead of alternating fetch→decode→fetch.

#[allow(dead_code)] // Used by native path; WASM uses download_all_tiles_web.
async fn download_strip_raw(
    client: &reqwest::Client,
    url_template: &str,
    zoom: u32,
    x0: u32, x1: u32,
    strip_y0: u32, strip_y1: u32,
    concurrency: usize,
    progress: &AtomicUsize,
    total: usize,
    stats: &DownloadStats,
    start_time: Instant,
    semaphore: &Semaphore,
    #[cfg(not(target_arch = "wasm32"))]
    on_progress: Option<&(dyn Fn(usize, usize) + Send + Sync)>,
    #[cfg(target_arch = "wasm32")]
    on_progress: Option<&dyn Fn(usize, usize)>,
) -> Vec<(u32, u32, Result<Vec<u8>>)> {
    let coords: Vec<_> = (strip_y0..=strip_y1)
        .flat_map(|ty| (x0..=x1).map(move |tx| (tx, ty)))
        .collect();

    stream::iter(coords)
        .map(|(tx, ty)| {
            let client = client.clone();
            let url = url_template
                .replace("{x}", &tx.to_string())
                .replace("{y}", &ty.to_string())
                .replace("{z}", &zoom.to_string());
            let progress = progress;
            let stats = stats;
            let semaphore = semaphore;
            let on_progress = on_progress;
            async move {
                // Global concurrency gate — prevents connection explosion.
                let permit = semaphore.acquire().await.unwrap();
                let t0 = Instant::now();
                let cur_flight = stats.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                stats.peak_in_flight.fetch_max(cur_flight, Ordering::Relaxed);

                // Retry loop: up to 3 retries with exponential backoff (1s, 2s, 4s),
                // or the server's Retry-After when longer; decided by the
                // error's type ([`is_retryable`]).
                const MAX_RETRIES: u32 = RAW_MAX_RETRIES;
                let mut result: Result<Vec<u8>> = Err(anyhow::anyhow!("not started"));
                let mut stall: Option<FetchTiming> = None;
                let mut retry_after: Option<std::time::Duration> = None;

                for attempt in 0..=MAX_RETRIES {
                    if attempt > 0 {
                        stats.retries.fetch_add(1, Ordering::Relaxed);
                        let backoff = std::time::Duration::from_millis(1000u64 << (attempt - 1));
                        tokio::time::sleep(backoff.max(retry_after.unwrap_or_default())).await;
                    }
                    let (body, timing) = fetch_tile_body(&client, &url).await;
                    if stall.is_none() && timing.stalled() { stall = Some(timing); }
                    if let Ok(b) = &body {
                        stats.bytes_downloaded.fetch_add(b.len() as u64, Ordering::Relaxed);
                    }
                    result = body;
                    retry_after = result.as_ref().err()
                        .and_then(|e| e.downcast_ref::<HttpStatus>())
                        .and_then(|h| h.retry_after);
                    match &result {
                        Ok(_) => break,
                        Err(e) if !is_retryable(e) => break,
                        Err(_) => {}
                    }
                }

                stats.in_flight.fetch_sub(1, Ordering::Relaxed);
                drop(permit);
                let tile_us = t0.elapsed().as_micros() as u64;
                stats.tile_us_sum.fetch_add(tile_us, Ordering::Relaxed);
                stats.tile_us_max.fetch_max(tile_us, Ordering::Relaxed);
                stats.tile_us_min.fetch_min(tile_us, Ordering::Relaxed);

                // Classify final result (only after all retries exhausted).
                // Same classes and rules as download_strip: 404 = no data.
                match &result {
                    Ok(_) => { stats.ok_count.fetch_add(1, Ordering::Relaxed); }
                    Err(e) => stats.record_failure(FetchFailure::of(e), zoom, tx, ty, &format!("{e:#}")),
                }

                // Warn about tiles that STALLED — waited past STALL_THRESHOLD
                // for a first byte or between body chunks. Not wall time: under
                // a shared link every tile is slow while moving at full speed.
                if let Some(t) = &stall {
                    stats.note_stall(zoom, tx, ty, t);
                }

                // Enhanced progress line with running throughput + error count.
                let done = progress.fetch_add(1, Ordering::Relaxed) + 1;
                let pct = done * 100 / total;
                let prev_pct = (done - 1) * 100 / total;

                // Fire callback every 5%
                if let Some(cb) = on_progress {
                    if pct / 5 > prev_pct / 5 || done == total || done == 1 {
                        cb(done, total);
                    }
                }

                // Every whole percent (CONTRACT §1.2): a large job used to sit
                // silent for minutes between 10 % lines.
                if pct > prev_pct || done == total {
                    let elapsed = start_time.elapsed().as_secs_f64();
                    let mb = stats.bytes_downloaded.load(Ordering::Relaxed) as f64
                        / (1024.0 * 1024.0);
                    let tp = if elapsed > 0.0 { mb / elapsed } else { 0.0 };
                    let errs = stats.total_errors();
                    let in_fl = stats.in_flight.load(Ordering::Relaxed);
                    // stderr, and the `AETHER_DIAG_FILE` too (changelog 46).
                    crate::diag::err_kept(&format!(
                        "[Download] {}% ({}/{}) — {:.1} MB/s, {} errors, {} in-flight",
                        pct, done, total, tp, errs, in_fl
                    ));
                }

                (tx, ty, result)
            }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await
}

// -- Browser-native batch download (WASM only) ----------------------------------
//
// Bypasses reqwest. Uses browser-native fetch() via Promise.allSettled.
// Domain sharding spreads tiles across multiple S3 hostnames to increase the
// browser's per-origin connection/stream budget.

/// Given an S3 path-style or virtual-hosted URL template, return multiple
/// equivalent URL templates using different S3 hostnames for domain sharding.
/// Falls back to a single template if the URL isn't recognised as S3.
fn shard_s3_templates(url_template: &str) -> Vec<String> {
    // Try path-style: https://s3.amazonaws.com/BUCKET/path...
    if let Some(rest) = url_template.strip_prefix("https://s3.amazonaws.com/") {
        if let Some((bucket, path)) = rest.split_once('/') {
            return make_s3_shards(bucket, path);
        }
    }
    // Try virtual-hosted: https://BUCKET.s3.amazonaws.com/path...
    if let Some(rest) = url_template.strip_prefix("https://") {
        if let Some((host, path)) = rest.split_once('/') {
            if let Some(bucket) = host.strip_suffix(".s3.amazonaws.com") {
                return make_s3_shards(bucket, path);
            }
        }
    }
    vec![url_template.to_string()]
}

fn make_s3_shards(bucket: &str, path: &str) -> Vec<String> {
    vec![
        format!("https://s3.amazonaws.com/{bucket}/{path}"),
        format!("https://{bucket}.s3.amazonaws.com/{path}"),
        format!("https://s3.us-east-1.amazonaws.com/{bucket}/{path}"),
        format!("https://{bucket}.s3.us-east-1.amazonaws.com/{path}"),
        format!("https://s3.dualstack.us-east-1.amazonaws.com/{bucket}/{path}"),
        format!("https://{bucket}.s3.dualstack.us-east-1.amazonaws.com/{path}"),
    ]
}

/// The exact `(tx, ty, URL)` list the web downloader fetches for a source-tile
/// rectangle, shard assignment included. Every consumer of tile URLs (the
/// downloader itself and the `tile_urls_for_job` prefetch export) goes through
/// this one function so the fetch set and the warmed set can never drift.
///
/// The shard is chosen from the tile *coordinates* — `(tx + ty) % n` — not
/// from the enumeration index, so a given tile has the same URL in every run
/// and in the prefetcher. Stable URLs are what let the browser HTTP cache
/// work across runs; `(x + y) % n` also balances contiguous rectangles as
/// tightly as round-robin, which a scrambling hash does not (measured
/// worst-case 2–3× per-host load on small rectangles).
pub fn plan_tile_urls(
    url_template: &str,
    zoom: u32,
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
) -> Vec<(u32, u32, String)> {
    let templates = shard_s3_templates(url_template);
    let shard_count = templates.len();
    (y0..=y1)
        .flat_map(|ty| (x0..=x1).map(move |tx| (tx, ty)))
        .map(|(tx, ty)| {
            let url = templates[((tx as u64 + ty as u64) % shard_count as u64) as usize]
                .replace("{z}", &zoom.to_string())
                .replace("{x}", &tx.to_string())
                .replace("{y}", &ty.to_string());
            (tx, ty, url)
        })
        .collect()
}

/// Full source-tile rectangle of a job (derived from its output-tile grid),
/// intersected with `fetch_bounds` when present. `None` means the ROI misses
/// the grid entirely — nothing to fetch, all-void terrain.
pub fn job_fetch_rect(job: &DownloadJob) -> Option<(u32, u32, u32, u32)> {
    let (mut bb_s, mut bb_n, mut bb_w, mut bb_e) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for t in &job.tiles {
        let pd = t.resolution_m / 111_111.0;
        let sp = t.size_px as f64 * pd;
        bb_s = bb_s.min(t.ul_lat - sp);
        bb_n = bb_n.max(t.ul_lat);
        bb_w = bb_w.min(t.ul_lon);
        bb_e = bb_e.max(t.ul_lon + sp);
    }
    let (x0, x1) = (lon2tx(bb_w, job.zoom), lon2tx(bb_e, job.zoom));
    let (y0, y1) = (lat2ty(bb_n, job.zoom), lat2ty(bb_s, job.zoom));
    intersect_fetch_rect(x0, x1, y0, y1, job.fetch_bounds.as_ref(), job.zoom)
}

/// Intersect a source-tile rectangle with an optional [`FetchBounds`].
fn intersect_fetch_rect(
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
    fb: Option<&FetchBounds>,
    zoom: u32,
) -> Option<(u32, u32, u32, u32)> {
    match fb {
        None => Some((x0, x1, y0, y1)),
        Some(fb) => {
            let ix0 = x0.max(lon2tx(fb.west, zoom));
            let ix1 = x1.min(lon2tx(fb.east, zoom));
            let iy0 = y0.max(lat2ty(fb.north, zoom));
            let iy1 = y1.min(lat2ty(fb.south, zoom));
            if ix0 > ix1 || iy0 > iy1 { None } else { Some((ix0, ix1, iy0, iy1)) }
        }
    }
}

/// A source tile of an in-memory strip after its decode: `(x, y, (samples, edge))`.
type DecodedTile = (u32, u32, Result<(Vec<f32>, usize)>);

/// The sea rule ([`crate::sea`]) of one in-memory run with `sea_pbf_template`.
#[derive(Default)]
struct SeaStage {
    /// The vector tiles asked for so far; `None`: it could not be read.
    polys: std::collections::HashMap<crate::sea::TileId, Option<crate::sea::SeaPolygons>>,
    /// Samples raised to 0 m.
    raised: usize,
}

impl SeaStage {
    /// The vector tiles these terrain tiles need and no earlier strip asked
    /// for: one per terrain tile with something below 0 m, each once.
    fn wanted(&self, zoom: u32, tiles: &[DecodedTile]) -> Vec<crate::sea::TileId> {
        let mut ids: Vec<_> = tiles
            .iter()
            .filter(|(_, _, r)| r.as_ref().is_ok_and(|(g, _)| crate::sea::has_below_zero(g)))
            .map(|&(x, y, _)| crate::sea::sea_tile_for((zoom, x, y)))
            .filter(|id| !self.polys.contains_key(id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Take the answers for *ids*, in order; returns those without a readable one.
    fn read(&mut self, ids: Vec<crate::sea::TileId>, bodies: Vec<Option<Vec<u8>>>) -> Vec<crate::sea::TileId> {
        let mut unread = Vec::new();
        for (id, body) in ids.into_iter().zip(bodies) {
            match body.and_then(|b| crate::sea::sea_polygons(&b).ok()) {
                Some(p) => {
                    self.polys.insert(id, Some(p));
                }
                None => unread.push(id),
            }
        }
        unread
    }

    /// Raise the real sea of these terrain tiles to 0 m.
    fn level(&mut self, zoom: u32, tiles: &mut [DecodedTile]) {
        for (x, y, r) in tiles {
            let Ok((grid, edge)) = r else { continue };
            if !crate::sea::has_below_zero(grid) {
                continue;
            }
            let (t, v) = ((zoom, *x, *y), crate::sea::sea_tile_for((zoom, *x, *y)));
            let Some(Some(p)) = self.polys.get(&v) else { continue };
            if let Some(mask) = crate::sea::sea_mask(p, v, t, *edge) {
                self.raised += crate::sea::level_sea(grid, &mask);
            }
        }
    }

    /// Vector tiles read, and asked for.
    fn read_of(&self) -> (usize, usize) {
        (self.polys.values().filter(|p| p.is_some()).count(), self.polys.len())
    }
}

/// Times a vector tile of the sea rule is asked for before its terrain keeps
/// the source's heights.
const SEA_TILE_ATTEMPTS: usize = 3;

/// Native counterpart of [`fetch_bodies_web`]: every URL once, the bodies that
/// answered 2xx, `None` for anything else.
#[cfg(not(target_arch = "wasm32"))]
async fn fetch_bodies(client: &reqwest::Client, urls: &[String]) -> Vec<Option<Vec<u8>>> {
    stream::iter(urls.iter().map(|u| async move {
        let r = client.get(u).send().await.ok()?;
        if !r.status().is_success() {
            return None;
        }
        read_body_capped(r).await.ok()
    }))
    .buffered(8)
    .collect()
    .await
}

/// What the in-memory strip loop gets per source tile: the bytes the service
/// sent, or — for a tile the service answered **404** and the browser path
/// repaired from a coarser zoom — the grid already decoded, since the repair
/// works on samples, not on PNG/WebP bytes.
enum RawTile {
    Bytes(Vec<u8>),
    Decoded(Vec<f32>, usize),
}

/// The zoom-`z` child tile `(x, y)` cut out of its ancestor `level` zooms up
/// and upsampled by sample repetition — the pixel mapping of
/// [`fill_from_parents`] for a child that never arrived at all. Ancestor
/// voids stay void ([`NO_TILE_M`]), as in the native repair.
fn upsample_from_ancestor(anc: &[f32], edge: usize, level: u32, x: u32, y: u32) -> Vec<f32> {
    let t = edge as u64;
    let (bx, by) = ((x >> level) as u64 * t, (y >> level) as u64 * t);
    let mut out = vec![NO_TILE_M; edge * edge];
    if anc.len() != edge * edge {
        return out;
    }
    for py in 0..t {
        for px in 0..t {
            let apx = (((x as u64) * t + px) >> level) - bx;
            let apy = (((y as u64) * t + py) >> level) - by;
            let v = anc[(apy * t + apx) as usize];
            if v > NODATA_M {
                out[(py * t + px) as usize] = v;
            }
        }
    }
    out
}

/// Fetch every URL once through the page's fetch (or the global one) and hand
/// back the bodies that answered 2xx — `None` for anything else, no retry.
/// Used for ancestor tiles and the sea's vector tiles; the main pool is
/// [`download_all_tiles_web`].
#[cfg(target_arch = "wasm32")]
async fn fetch_bodies_web(urls: &[String], js_fetch: Option<&js_sys::Function>) -> Vec<Option<Vec<u8>>> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let all = js_sys::Function::new_with_args(
        "urls,f",
        "return Promise.all(urls.map(function(u){\
            return (f||fetch)(u).then(function(r){return r.ok?r.arrayBuffer():null})\
                .catch(function(){return null});\
        }))",
    );
    let js_urls = js_sys::Array::new_with_length(urls.len() as u32);
    for (i, u) in urls.iter().enumerate() {
        js_urls.set(i as u32, wasm_bindgen::JsValue::from_str(u));
    }
    let fetch_val: wasm_bindgen::JsValue = match js_fetch {
        Some(f) => f.clone().into(),
        None => wasm_bindgen::JsValue::NULL,
    };
    let promise = match all.call2(&wasm_bindgen::JsValue::NULL, &js_urls, &fetch_val) {
        Ok(p) => js_sys::Promise::from(p),
        Err(_) => return vec![None; urls.len()],
    };
    match JsFuture::from(promise).await {
        Ok(settled) => {
            let arr: js_sys::Array = settled.unchecked_into();
            (0..urls.len() as u32)
                .map(|i| {
                    let v = arr.get(i);
                    if v.is_null() || v.is_undefined() {
                        None
                    } else {
                        // Over the cap: not copied into wasm memory, no tile.
                        let buf = js_sys::Uint8Array::new(&v);
                        check_body_len(buf.length() as usize).ok().map(|()| buf.to_vec())
                    }
                })
                .collect()
        }
        Err(_) => vec![None; urls.len()],
    }
}

/// Browser-path counterpart of [`fill_from_parents`] for tiles the service
/// answered **404**: "no tile at this zoom" is data, and the coarsest zoom
/// that has one is the terrain that exists there. Mapterhorn is the case this
/// serves — z12 worldwide, z13–z17 only where a country publishes finer data —
/// so without it a 10 m run outside those regions came back as void strips.
///
/// One zoom level at a time: the unique ancestors of every still-missing child
/// are fetched once (four siblings share a parent; the page's fetch de-duplicates
/// and caches them on top), decoded, and cut into the children with
/// [`upsample_from_ancestor`]. Children whose ancestor is missing too go one
/// level coarser, down to [`NODATA_FILL_MIN_ZOOM`]. Failures other than 404 are
/// not repaired here, as before — they stay holes, and the run stays honest
/// about them (contract item 24: the browser path has no degraded tiles).
#[cfg(target_arch = "wasm32")]
async fn fill_404_from_parents_web(
    url_template: &str,
    zoom: u32,
    missing: Vec<(u32, u32)>,
    dec: fn(u8, u8, u8) -> f32,
    js_fetch: Option<&js_sys::Function>,
) -> std::collections::HashMap<(u32, u32), (Vec<f32>, usize)> {
    let mut filled = std::collections::HashMap::new();
    let mut todo = missing;
    for level in 1..=zoom.saturating_sub(NODATA_FILL_MIN_ZOOM) {
        if todo.is_empty() {
            break;
        }
        let az = zoom - level;
        let mut parents: Vec<(u32, u32)> = todo.iter().map(|&(x, y)| (x >> level, y >> level)).collect();
        parents.sort_unstable();
        parents.dedup();
        let urls: Vec<String> = parents
            .iter()
            .map(|&(ax, ay)| {
                url_template
                    .replace("{z}", &az.to_string())
                    .replace("{x}", &ax.to_string())
                    .replace("{y}", &ay.to_string())
            })
            .collect();
        let bodies = fetch_bodies_web(&urls, js_fetch).await;
        let mut grids: std::collections::HashMap<(u32, u32), (Vec<f32>, usize)> =
            std::collections::HashMap::new();
        for (p, body) in parents.iter().zip(bodies) {
            if let Some(b) = body {
                if let Ok(g) = decode_tile(&b, dec) {
                    grids.insert(*p, g);
                }
            }
        }
        todo.retain(|&(x, y)| match grids.get(&(x >> level, y >> level)) {
            Some((anc, edge)) => {
                filled.insert((x, y), (upsample_from_ancestor(anc, *edge, level, x, y), *edge));
                false
            }
            None => true,
        });
    }
    filled
}

#[cfg(target_arch = "wasm32")]
async fn download_all_tiles_web(
    url_template: &str,
    zoom: u32,
    x0: u32, x1: u32,
    y0: u32, y1: u32,
    max_concurrent: usize,
    stats: &DownloadStats,
    start_time: Instant,
    js_progress: Option<&js_sys::Function>,
    // Optional JS fetch replacement: `(url) => Promise<{ok, status, arrayBuffer()}>`.
    // When absent the snippet uses the global `fetch`, byte-identical to before.
    js_fetch: Option<&js_sys::Function>,
    dec: fn(u8, u8, u8) -> f32,
) -> std::collections::HashMap<(u32, u32), RawTile> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let nx = (x1 - x0 + 1) as usize;
    let ny = (y1 - y0 + 1) as usize;
    let total = nx * ny;
    let mut result_map = std::collections::HashMap::with_capacity(total);
    // Tiles the service answered 404, repaired from coarser zooms below.
    let mut missing_404: Vec<(u32, u32)> = Vec::new();

    // Domain sharding: expand single S3 URL into multiple hostnames.
    // Browser allows 6 HTTP/1.1 connections per hostname.
    let shard_count = shard_s3_templates(url_template).len();
    if shard_count > 1 {
        eprintln!("[DownloadWeb] Domain sharding: {} hostnames × 6 conn = {} concurrent",
            shard_count, shard_count * 6);
    }

    // One planner builds every tile URL (shared with `tile_urls_for_job`).
    let tile_info = plan_tile_urls(url_template, zoom, x0, x1, y0, y1);

    // ── Concurrency: saturate the browser's HTTP/2 stream budget ──
    // HTTP/2 multiplexes ~100 streams per connection.  Domain sharding
    // adds parallel TCP connections when the browser uses HTTP/1.1.
    // A high in-flight count fills the pipe regardless of protocol.
    let concurrency = total.min(max_concurrent);

    // ── Streaming fetch pool with retry + 5 % progress ─────────
    // Each failed tile retries up to 3× with exponential backoff
    // (500 ms, 1 s, 1.5 s) — except on a 4xx other than 429, which is
    // the service's final answer (the native paths draw the same line).
    // `prog(phase, done, total)` is called every 5 % of tiles (plus
    // first and last) so the UI stays live.
    let fetch_pool = js_sys::Function::new_with_args(
        "urls,conc,prog,f",
        "return new Promise(function(resolve){\
            var r=new Array(urls.length),n=0,d=0,t=urls.length,lp=-1;\
            function doFetch(i,retries){\
                (f||fetch)(urls[i]).then(function(resp){\
                    if(!resp.ok){\
                        var e=new Error('HTTP '+resp.status);\
                        e.final=resp.status>=400&&resp.status<500&&resp.status!==429;\
                        throw e;\
                    }\
                    return resp.arrayBuffer();\
                }).then(function(buf){\
                    r[i]={status:'fulfilled',value:buf};\
                    fin();\
                }).catch(function(err){\
                    if(retries>0&&!err.final){\
                        setTimeout(function(){doFetch(i,retries-1)},(4-retries)*500);\
                    }else{\
                        r[i]={status:'rejected',reason:String(err)};\
                        fin();\
                    }\
                });\
            }\
            function fin(){\
                d++;\
                var p5=Math.floor(d*20/t);\
                if(prog&&(p5>lp||d===t||d===1)){lp=p5;try{prog(0,d,t)}catch(x){}}\
                if(d===t){\
                    try{\
                        var e=performance.getEntriesByType('resource'),p={};\
                        for(var j=Math.max(0,e.length-t);j<e.length;j++){\
                            var k=e[j].nextHopProtocol||'?';p[k]=(p[k]||0)+1;}\
                        console.log('[AETHER] tile protocols:',JSON.stringify(p));\
                    }catch(x){}\
                    resolve(r);\
                }else go();\
            }\
            function go(){\
                if(n>=t)return;\
                var i=n++;\
                doFetch(i,3);\
            }\
            for(var i=0;i<Math.min(conc,t);i++)go();\
        })",
    );

    // Build JS URL array — all tiles at once, no batching.
    let js_urls = js_sys::Array::new_with_length(total as u32);
    for (i, (_, _, url)) in tile_info.iter().enumerate() {
        js_urls.set(i as u32, wasm_bindgen::JsValue::from_str(url));
    }

    eprintln!("[DownloadWeb] Fetching {} tiles, concurrency={}", total, concurrency);

    let prog_val: wasm_bindgen::JsValue = match js_progress {
        Some(f) => f.clone().into(),
        None => wasm_bindgen::JsValue::NULL,
    };
    let fetch_val: wasm_bindgen::JsValue = match js_fetch {
        Some(f) => f.clone().into(),
        None => wasm_bindgen::JsValue::NULL,
    };
    let pool_args = js_sys::Array::of4(
        &js_urls,
        &wasm_bindgen::JsValue::from(concurrency as u32),
        &prog_val,
        &fetch_val,
    );
    let promise = match fetch_pool.apply(&wasm_bindgen::JsValue::NULL, &pool_args) {
        Ok(p) => js_sys::Promise::from(p),
        Err(e) => {
            eprintln!("[DownloadWeb] Failed to start pool: {:?}", e);
            stats.err_other.fetch_add(total, Ordering::Relaxed);
            return result_map;
        }
    };

    match JsFuture::from(promise).await {
        Ok(settled) => {
            let arr: js_sys::Array = settled.unchecked_into();
            for (i, (tx, ty, _)) in tile_info.iter().enumerate() {
                let entry = arr.get(i as u32);
                let status = js_sys::Reflect::get(&entry, &"status".into())
                    .ok()
                    .and_then(|s| s.as_string())
                    .unwrap_or_default();

                if status == "fulfilled" {
                    let value = js_sys::Reflect::get(&entry, &"value".into()).unwrap();
                    let buf = js_sys::Uint8Array::new(&value);
                    // A body over the cap is not copied into wasm memory.
                    if let Err(e) = check_body_len(buf.length() as usize) {
                        eprintln!("[DownloadWeb] tile x={tx} y={ty}: {e}");
                        stats.err_other.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let bytes = buf.to_vec();
                    stats.bytes_downloaded.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    stats.ok_count.fetch_add(1, Ordering::Relaxed);
                    result_map.insert((*tx, *ty), RawTile::Bytes(bytes));
                } else {
                    let reason = js_sys::Reflect::get(&entry, &"reason".into())
                        .ok()
                        .and_then(|r| {
                            r.dyn_ref::<js_sys::Error>()
                                .map(|e| String::from(e.message()))
                                .or_else(|| r.as_string())
                        })
                        .unwrap_or_else(|| "unknown".into());

                    if reason.contains("429") {
                        stats.err_http_429.fetch_add(1, Ordering::Relaxed);
                    } else if reason.contains("404") {
                        // Same rule as the native paths: 404 = no data there,
                        // and the coarser zoom that has data stands in for it.
                        missing_404.push((*tx, *ty));
                    } else if reason.contains("HTTP 5") {
                        stats.err_http_5xx.fetch_add(1, Ordering::Relaxed);
                    } else if reason.contains("HTTP 4") {
                        stats.err_http_4xx.fetch_add(1, Ordering::Relaxed);
                    } else {
                        stats.err_other.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("[DownloadWeb] Pool rejected: {:?}", e);
            stats.err_other.fetch_add(total, Ordering::Relaxed);
        }
    }

    // A 404 repaired from a coarser zoom is OK, as on the native paths
    // (contract items 16, 24); one the ancestors could not supply stays the
    // "no data there" it always was.
    if !missing_404.is_empty() {
        let n404 = missing_404.len();
        let filled = fill_404_from_parents_web(url_template, zoom, missing_404.clone(), dec, js_fetch).await;
        for key in missing_404 {
            if filled.contains_key(&key) {
                stats.ok_count.fetch_add(1, Ordering::Relaxed);
                stats.backfilled.fetch_add(1, Ordering::Relaxed);
            } else {
                stats.err_http_404.fetch_add(1, Ordering::Relaxed);
            }
        }
        eprintln!(
            "[DownloadWeb] {} tile(s) answered 404 at z{}; {} filled from coarser zooms",
            n404, zoom, filled.len()
        );
        for (key, (grid, edge)) in filled {
            result_map.insert(key, RawTile::Decoded(grid, edge));
        }
    }

    // Signal download-phase completion (phase 0).
    if let Some(f) = js_progress {
        let _ = f.call3(
            &wasm_bindgen::JsValue::NULL,
            &wasm_bindgen::JsValue::from(0u32),
            &wasm_bindgen::JsValue::from(total as u32),
            &wasm_bindgen::JsValue::from(total as u32),
        );
    }

    let elapsed = start_time.elapsed().as_secs_f64();
    let mb = stats.bytes_downloaded.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    eprintln!(
        "[DownloadWeb] {:.1} MB in {:.1}s = {:.1} MB/s ({:.0} Mbit/s), {}/{} OK",
        mb, elapsed,
        if elapsed > 0.0 { mb / elapsed } else { 0.0 },
        if elapsed > 0.0 { mb * 8.0 / elapsed } else { 0.0 },
        result_map.len(), total,
    );

    result_map
}

// -- Entry point (sync wrapper around async) ----------------------------------

/// The job's per-tile cap: `tile_deadline_s` when given (must be a positive
/// finite number of seconds), else [`TILE_DEADLINE`].
#[cfg(feature = "native")]
fn job_tile_deadline(job: &DownloadJob) -> Result<std::time::Duration> {
    match job.tile_deadline_s {
        None => Ok(TILE_DEADLINE),
        Some(s) if s.is_finite() && s > 0.0 && s <= 86_400.0 => {
            Ok(std::time::Duration::from_secs_f64(s))
        }
        Some(s) => anyhow::bail!("tile_deadline_s must be a positive number of seconds, got {s}"),
    }
}

/// Knobs of [`run_download_tuned`] for tests and diagnosis. The output bytes
/// never depend on them; `Default` is exactly what the CLI runs.
#[cfg(feature = "native")]
#[derive(Debug, Clone, Copy, Default)]
pub struct DownloadTuning {
    /// Upper bound on tile-rows per strip; the RAM budget may choose fewer.
    pub max_strip_rows: Option<u32>,
    /// Fetch every source tile of the job's bounding rectangle, as builds
    /// before changelog 30 did, instead of only the tiles that touch a
    /// requested output tile (comparison runs).
    pub fetch_whole_rect: bool,
    /// A fixed RAM budget in bytes instead of min(available / 4, 2 GiB)
    /// (tests: strip sizing that does not depend on the machine's RAM).
    pub ram_budget: Option<usize>,
}

/// What a [`run_download_tuned`] run did (tests and diagnosis).
#[cfg(feature = "native")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DownloadReport {
    /// Source tiles fetched (the `[Download] z=…` header's total).
    pub tiles_fetched: usize,
    /// Strips launched (0 for a repair job).
    pub strips: usize,
    /// The most tile-rows any strip had.
    pub max_strip_rows: u32,
    /// Tile-rows of the first strip — sized from the probed tile edge, or
    /// for 512 px tiles when the probe failed or was slow (changelog 36).
    pub first_strip_rows: u32,
    /// Bytes the launch gate still counted as held when the run ended:
    /// always 0 — every strip hands back exactly what its launch added,
    /// tile-row by tile-row (changelog 39).
    pub held_at_end: usize,
}

#[cfg(feature = "native")]
pub fn run_download(job_file: &Path) -> Result<()> {
    run_download_tuned(job_file, DownloadTuning::default()).map(|_| ())
}

/// Refuse a job whose `tiles[].filename` is not a plain file name inside
/// `output_dir`: empty, `.`, `..` anywhere in it, a `/` or `\` separator, or a
/// `:` (a Windows drive prefix or NTFS stream). Absolute paths need one of
/// those, so none gets through. Checked before anything runs — no request,
/// no file. The consumers' names (`tile_N47.50E8.00_10m.abt`, the
/// `aether-plan/1` pattern) contain none of them.
#[cfg(feature = "native")]
fn check_output_filenames(job: &DownloadJob) -> Result<()> {
    for (i, spec) in job.tiles.iter().enumerate() {
        let name = spec.filename.as_str();
        let mut parts = Path::new(name).components();
        let one_plain_part = matches!(
            (parts.next(), parts.next()),
            (Some(std::path::Component::Normal(_)), None)
        );
        if name.is_empty()
            || name.contains(['/', '\\', ':'])
            || name.contains("..")
            || name == "."
            || !one_plain_part
        {
            anyhow::bail!(
                "tiles[{i}].filename {name:?} is not a plain file name: an output tile is \
                 written inside output_dir, so its name may not be empty, contain '/', '\\', \
                 ':' or '..', or be absolute"
            );
        }
    }
    Ok(())
}

/// [`run_download`] with explicit [`DownloadTuning`].
#[cfg(feature = "native")]
pub fn run_download_tuned(job_file: &Path, tuning: DownloadTuning) -> Result<DownloadReport> {
    let content = fs::read_to_string(job_file)?;
    let mut job: DownloadJob = serde_json::from_str(&content)?;
    check_output_filenames(&job)?;

    // Make room for the connections under the open-file limit (unix: raise
    // the soft limit, best effort); where even the raised limit cannot hold
    // them, run fewer connections rather than fail on EMFILE (changelog 36).
    // A full run also holds every output file open (changelog 39; a repair
    // opens one at a time), so the raise makes room for those too — but
    // they never take descriptors from the connections: where they do not
    // fit beside them, each write opens its file, as before.
    let want = job.max_connections.unwrap_or(256);
    let outputs = if job.repair_source_tiles.is_some() { 0 } else { job.tiles.len() };
    let limit = open_file_limit(fds_needed(want) + outputs as u64);
    let conns = connections_within(want, limit);
    if conns < want {
        eprintln!(
            "[Download] open-file limit {}: {} connections instead of max_connections {} \
             ({} descriptors would not fit)",
            limit.unwrap_or(0), conns, want, fds_needed(want)
        );
        job.max_connections = Some(conns);
    }
    let hold_outputs = hold_outputs_open(conns, outputs, limit);
    match limit {
        Some(l) if !hold_outputs && outputs > 0 => eprintln!(
            "[Download] open-file limit {}: {} output tiles are opened for each write instead \
             of held open ({} descriptors would not fit)",
            l, outputs, fds_needed(conns) + outputs as u64
        ),
        _ => {}
    }

    // The file-based path seek-writes sparse .abt files ("file grows as
    // strips write data"), so rows a fetch ROI skipped would read back as
    // 0 m sea level instead of the void sentinel — a no-data contract
    // violation. Reject loudly rather than mis-support it; the in-memory
    // path (`run_download_mem`) pre-fills void and supports `fetch_bounds`.
    if job.fetch_bounds.is_some() {
        anyhow::bail!(
            "fetch_bounds is not supported by the file-based download path \
             (sparse output files would read skipped rows as 0 m sea level); \
             omit it, or use the in-memory downloader"
        );
    }
    if job.sea_pbf_template.is_some() {
        anyhow::bail!(
            "sea_pbf_template is not supported by the file-based download path \
             (it would leave the source's sea floor in place); omit it, or use \
             the in-memory downloader"
        );
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match job.repair_source_tiles.clone() {
        Some(list) => rt.block_on(run_repair_async(job, list)).map(|_| DownloadReport::default()),
        None => rt.block_on(run_download_async(job, tuning, hold_outputs)),
    }
}

/// Parse and check the header of an existing `.abt` output file of `spec`:
/// it must be exactly the file this job's full run writes for it (magic,
/// edge, geometry, length), so a repair can never patch a foreign file.
#[cfg(feature = "native")]
fn check_existing_abt(path: &Path, spec: &SubTileSpec) -> Result<Vec<u8>> {
    let buf = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
            "repair_source_tiles: output tile {} does not exist — a repair patches the \
             files of a finished download; run the job without repair_source_tiles first",
            path.display()
        ),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let sz = spec.size_px as usize;
    let stride = (sz * 2 + 255) & !255;
    let pd = spec.resolution_m / 111_111.0;
    let mut want = Vec::with_capacity(44);
    want.extend_from_slice(b"AETH");
    want.extend_from_slice(&1u16.to_le_bytes());
    want.extend_from_slice(&(spec.size_px as u16).to_le_bytes());
    for v in [spec.ul_lat, spec.ul_lon, pd, pd] {
        want.extend_from_slice(&v.to_le_bytes());
    }
    want.extend_from_slice(&0i16.to_le_bytes());
    want.extend_from_slice(&(stride as u16).to_le_bytes());
    if buf.len() != 44 + stride * sz || buf[..44] != want[..] {
        anyhow::bail!(
            "repair_source_tiles: {} is not this job's output tile (its header or length \
             differs from what the job's spec \"{}\" produces)",
            path.display(), spec.filename
        );
    }
    Ok(buf)
}

/// Whether XYZ tile `(x, y)` at `zoom` overlaps the ground of `spec`.
#[cfg(feature = "native")]
fn tile_touches_spec(x: u32, y: u32, zoom: u32, spec: &SubTileSpec) -> bool {
    let pd = spec.resolution_m / 111_111.0;
    let span = spec.size_px as f64 * pd;
    let (w, e) = (tx2lon(x, zoom), tx2lon(x + 1, zoom));
    let (n, s) = (ty2lat(y, zoom), ty2lat(y + 1, zoom));
    w < spec.ul_lon + span && e > spec.ul_lon && s < spec.ul_lat && n > spec.ul_lat - span
}

/// The source tiles of the rectangle `x0..=x1 × y0..=y1` that touch at least
/// one of `specs` ([`tile_touches_spec`]), per tile-row (`[ty - y0]`), each
/// row's columns ascending (changelog 30).
///
/// Exactly the tiles any output pixel can sample: a pixel averages the source
/// samples whose centres fall in its footprint (or the one containing its
/// centre), and its row samples the tile-row holding its centre — all inside
/// its spec's ground, at least half a sample clear of any tile edge the
/// predicate compares against. Each spec scans only its own tile range (plus
/// one tile of slack per side for the floor rounding of `lon2tx`/`lat2ty`);
/// the predicate decides.
#[cfg(feature = "native")]
fn tiles_to_fetch(
    specs: &[SubTileSpec], zoom: u32, (x0, x1, y0, y1): (u32, u32, u32, u32),
) -> Vec<Vec<u32>> {
    let nx = (x1 - x0 + 1) as usize;
    let ny = (y1 - y0 + 1) as usize;
    let mut want = vec![false; nx * ny];
    for spec in specs {
        let span = spec.size_px as f64 * (spec.resolution_m / 111_111.0);
        let cx0 = lon2tx(spec.ul_lon, zoom).saturating_sub(1).max(x0);
        let cx1 = lon2tx(spec.ul_lon + span, zoom).saturating_add(1).min(x1);
        let cy0 = lat2ty(spec.ul_lat, zoom).saturating_sub(1).max(y0);
        let cy1 = lat2ty(spec.ul_lat - span, zoom).saturating_add(1).min(y1);
        for ty in cy0..=cy1 {
            for tx in cx0..=cx1 {
                let i = (ty - y0) as usize * nx + (tx - x0) as usize;
                if !want[i] && tile_touches_spec(tx, ty, zoom, spec) {
                    want[i] = true;
                }
            }
        }
    }
    (0..ny)
        .map(|r| {
            (0..nx)
                .filter(|&c| want[r * nx + c])
                .map(|c| x0 + c as u32)
                .collect()
        })
        .collect()
}

/// The download's RAM budget from the RAM available at the start of the run
/// (changelog 30; read once and fixed for the run since changelog 39): a
/// quarter of it, at most 2 GiB, at least 256 MiB.
#[cfg(feature = "native")]
fn download_ram_budget(available: u64) -> usize {
    const CAP: u64 = 2 << 30;
    const FLOOR: u64 = 256 << 20;
    (available / 4).min(CAP).max(FLOOR) as usize
}

/// Tile-rows per strip: as many as let two strips of `nx` tiles of `edge`²
/// f32 samples fit in `budget` (one strip finishing or being assembled, the
/// next downloading), clamped to 1..=32 and to `cap` when given.
#[cfg(feature = "native")]
fn strip_rows_for(budget: usize, nx: usize, edge: usize, cap: Option<u32>) -> u32 {
    let row = (nx * edge * edge * 4).max(1);
    let rows = (budget / 2 / row).clamp(1, 32) as u32;
    cap.map_or(rows, |c| rows.min(c.max(1)))
}

/// A strip's accounted `bytes` apportioned over its tile-rows by their tile
/// counts (`tiles_per_row`, in row order), the last row taking the rounding
/// remainder: the shares always sum to exactly `bytes` (changelog 39).
#[cfg(feature = "native")]
fn row_shares(bytes: usize, tiles_per_row: &[usize]) -> Vec<usize> {
    let n: u128 = tiles_per_row.iter().map(|&k| k as u128).sum();
    let mut shares: Vec<usize> = tiles_per_row.iter()
        .map(|&k| if n == 0 { 0 } else { (bytes as u128 * k as u128 / n) as usize })
        .collect();
    if let Some(last) = shares.len().checked_sub(1) {
        let rest: usize = shares[..last].iter().sum();
        shares[last] = bytes - rest;
    }
    shares
}

/// One launched strip's bytes in the launch gate's count of decoded tiles
/// (`held`, step 5 of `run_download_async`): added at launch, handed back
/// tile-row by tile-row as the assembly drops each row's tiles (changelog
/// 39), and whatever is left — every row of a strip that failed, part-way
/// or before its assembly started — when it drops. In total it always hands
/// back exactly what its launch added.
#[cfg(feature = "native")]
struct StripHold {
    held: Arc<AtomicUsize>,
    /// Each tile-row's share not yet handed back ([`row_shares`]).
    rows: Vec<usize>,
    /// Bytes not yet handed back.
    left: usize,
}

#[cfg(feature = "native")]
impl StripHold {
    fn new(held: &Arc<AtomicUsize>, bytes: usize, tiles_per_row: &[usize]) -> Self {
        held.fetch_add(bytes, Ordering::AcqRel);
        StripHold { held: held.clone(), rows: row_shares(bytes, tiles_per_row), left: bytes }
    }

    /// Tile-row `tr` of the strip (0-based) holds no tiles any more: hand
    /// its share back. A second call for the same row hands back nothing.
    fn release_row(&mut self, tr: usize) {
        let n = self.rows.get_mut(tr).map_or(0, std::mem::take).min(self.left);
        self.left -= n;
        self.held.fetch_sub(n, Ordering::AcqRel);
    }
}

#[cfg(feature = "native")]
impl Drop for StripHold {
    fn drop(&mut self) {
        self.held.fetch_sub(self.left, Ordering::AcqRel);
    }
}

/// `download` with `repair_source_tiles` (CONTRACT §9b, changelog 28): fetch
/// only the listed source tiles — same retries, deadline, parent fill,
/// classification and `[Download]`/`[Degraded]`/`[Stats]` lines as a full run,
/// counted over the listed tiles — and patch them into the job's EXISTING
/// `.abt` files.
///
/// An output pixel is rewritten only when every source sample under its
/// footprint belongs to a listed tile that produced data; it then gets
/// exactly the value a full run with the same tile answers writes (same grid
/// geometry, same [`avg_cell`]). Every other byte of every file is left as
/// it was — including pixels on the border with an unlisted tile (their
/// footprint mixes in samples this run does not have) and the pixels of a
/// listed tile that failed with no ancestor to fill it (a void would be no
/// better than what is there). Nothing is written when the run is fatal by
/// the usual majority rule.
#[cfg(feature = "native")]
async fn run_repair_async(job: DownloadJob, list: Vec<[u32; 3]>) -> Result<()> {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    let start = Instant::now();
    let conns = job.max_connections.unwrap_or(256);
    // The encoding's decoder and the seam filter (changelog 49): a repair
    // decodes its tiles exactly as the full run did.
    let decoder = TileDecoder::of(&job)?;
    let tile_deadline = job_tile_deadline(&job)?;
    // `buildings_pbf_list` (changelog 51) is honoured as by a full run: its
    // fields checked here, before any request, by the same rules; the list
    // waited for and decoded at the burn below. Without a list the marker
    // and its wait are ignored, as always (changelog 45) — not even checked.
    let list_signal = match &job.buildings_pbf_list {
        Some(_) => buildings_marker(&job)?,
        None => None,
    };
    if list.is_empty() {
        anyhow::bail!("repair_source_tiles is empty — nothing to repair");
    }
    let zoom = job.zoom;
    let (x0, x1, y0, y1) = job_fetch_rect(&job)
        .ok_or_else(|| anyhow::anyhow!("the job's output tiles cover no source tile"))?;
    let nx = (x1 - x0 + 1) as usize;
    let gul_lon = tx2lon(x0, zoom);
    let glr_lon = tx2lon(x1 + 1, zoom);

    // Validate the list: the job's zoom, inside its grid, touching an output tile.
    let mut want: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut touched: BTreeSet<usize> = BTreeSet::new();
    for &[z, x, y] in &list {
        if z != zoom {
            anyhow::bail!("repair_source_tiles: tile [{z}, {x}, {y}] is not at the job's zoom {zoom}");
        }
        let hits: Vec<usize> = job.tiles.iter().enumerate()
            .filter(|(_, sp)| tile_touches_spec(x, y, zoom, sp))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() || x < x0 || x > x1 || y < y0 || y > y1 {
            anyhow::bail!(
                "repair_source_tiles: tile [{z}, {x}, {y}] does not intersect any output tile of this job"
            );
        }
        touched.extend(hits);
        want.insert((x, y));
    }

    // The files to patch must exist and be this job's.
    let mut files: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    for &i in &touched {
        let spec = &job.tiles[i];
        files.insert(i, check_existing_abt(&job.output_dir.join(&spec.filename), spec)?);
    }

    let total = want.len();
    eprintln!(
        "[Download] repair: z={} {} source tile(s) into {} existing output tile(s) connections={}",
        zoom, total, files.len(), conns
    );
    // The raw source-tile cache (changelog 38): a repair refetches its listed
    // tiles on purpose, so it reads none of them from the cache, and writes
    // their fresh answers over the cached ones. The parent fill uses the
    // cache as in a full run.
    let tile_cache = open_tile_cache(&job, decoder);
    if tile_cache.is_some() {
        eprintln!("[Download] cache: 0 of {total} source tiles from cache (a repair refetches every listed tile)");
    }

    let client = tile_client(conns)?;
    let stats = Arc::new(DownloadStats::new());
    let gate = Arc::new(ConnGate::new(conns));
    let ticker = {
        let g = gate.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(1));
            every.tick().await;
            loop { every.tick().await; g.tick(); }
        })
    };
    let ancestors = AncestorCache::with_tile_cache(client.clone(), &job.url_template, decoder, tile_cache.clone());
    let ctx = FetchCtx {
        client, url_template: job.url_template.as_str().into(), zoom, decoder, concurrency: conns,
        progress: Arc::new(AtomicUsize::new(0)), total, stats: stats.clone(), start_time: start,
        gate: gate.clone(), unstarted: None, ancestors, tile_deadline,
        cache: tile_cache.as_ref().map(|c| CacheUse {
            cache: c.clone(), index: Arc::default(), derivable: Arc::default(), read: false,
        }),
        #[cfg(test)]
        on_decode: None,
    };
    let results = download_tiles(&ctx, want.iter().copied().collect()).await;
    ticker.abort();
    if let Ok(mut w) = stats.window_line.lock() { *w = Some(gate.summary_line()); }
    if let Some(c) = &tile_cache {
        let lines = c.finish().lines(c.dir());
        if let Ok(mut l) = stats.cache_lines.lock() { *l = lines; }
    }

    let mut tile_size = TileSize::default();
    let ts = tile_size.adopt(&results)?;

    let failed = stats.fatal_errors();
    let attempted = stats.total_tiles();
    if fetch_failure_is_fatal(failed, attempted) {
        stats.log_cli_summary(start.elapsed().as_secs_f64(), None);
        anyhow::bail!(
            "Tile download failed: {} of {} listed repair tiles ({}%) could not be fetched; \
             nothing was written — the existing .abt files are unchanged. Errors: {}.",
            failed, attempted, failed * 100 / attempted.max(1), stats.error_breakdown()
        );
    }

    // Tiles with data (arrived, or filled from an ancestor), by tile-row.
    let mut rows: BTreeMap<u32, HashMap<u32, &[f32]>> = BTreeMap::new();
    let mut still_failed = 0usize;
    for (tx, ty, r) in &results {
        match r {
            Ok((g, _)) => { rows.entry(*ty).or_default().insert(*tx, g.as_slice()); }
            Err(_) => still_failed += 1,
        }
    }

    // Patch. Same grid geometry as the full run (x0, gw, gpx), so the column
    // spans and every averaged value are the full run's.
    let gw = nx * ts;
    let gpx = (glr_lon - gul_lon) / gw as f64;
    let mut masks: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
    let mut patched_px = 0usize;
    for (&ty, have) in &rows {
        let tmin = *have.keys().min().expect("row has a tile");
        let tmax = *have.keys().max().expect("row has a tile");
        let off = (tmin - x0) as usize * ts;
        let lw = (tmax - tmin + 1) as usize * ts;
        let mut grid = vec![NO_TILE_M; lw * ts];
        for (&tx, elev) in have {
            let col = (tx - tmin) as usize * ts;
            for py in 0..ts {
                grid[py * lw + col..py * lw + col + ts].copy_from_slice(&elev[py * ts..py * ts + ts]);
            }
        }
        let tr_top = ty2lat(ty, zoom);
        let tr_bot = ty2lat(ty + 1, zoom);
        let tr_spy = (tr_top - tr_bot) / ts as f64;

        for (&sti, buf) in files.iter_mut() {
            let spec = &job.tiles[sti];
            let pd = spec.resolution_m / 111_111.0;
            let sz = spec.size_px as usize;
            let spec_bot = spec.ul_lat - sz as f64 * pd;
            if spec.ul_lat <= tr_bot || spec_bot >= tr_top {
                continue;
            }
            let stride = (sz * 2 + 255) & !255;
            let x_lut = x_span_table(sz, spec.ul_lon, pd, gul_lon, gpx, gw);
            let mask = masks.entry(sti).or_insert_with(|| vec![false; sz * sz]);
            for y in 0..sz {
                let lat = spec.ul_lat - (y as f64 + 0.5) * pd;
                if lat > tr_top || lat <= tr_bot { continue; }
                let (r0, r1) = tile_row_span(
                    (tr_top - (spec.ul_lat - y as f64 * pd)) / tr_spy,
                    (tr_top - (spec.ul_lat - (y + 1) as f64 * pd)) / tr_spy,
                    ts,
                );
                for (x, &(c0, c1)) in x_lut.iter().enumerate() {
                    let (c0, c1) = (c0 as usize, c1 as usize);
                    if c0 >= c1 { continue; }
                    // Every source column under the footprint must be a
                    // listed tile with data in this row.
                    let (ta, tb) = (x0 + (c0 / ts) as u32, x0 + ((c1 - 1) / ts) as u32);
                    if !(ta..=tb).all(|t| have.contains_key(&t)) { continue; }
                    let v = avg_cell(&grid, lw, c0 - off, c1 - off, r0, r1);
                    let o = 44 + y * stride + x * 2;
                    buf[o..o + 2].copy_from_slice(&v.to_le_bytes());
                    mask[y * sz + x] = true;
                    patched_px += 1;
                }
            }
        }
    }

    // Buildings: rasterize onto a copy that holds the repaired terrain and
    // take only the repaired pixels from it — every other pixel already
    // carries the original run's buildings and stays as it is. A repair
    // ignores `buildings_pbf_ready` / `buildings_pbf_wait_s` (changelog 45):
    // it patches a finished run, whose post-pass already waited for the
    // marker, and reads the directory as it finds it. A `buildings_pbf_list`
    // (changelog 51) it honours as a full run's post-pass does: the same
    // tiles — the listed ones, the directory never listed — and, before
    // them, the same wait for the list when it is not there (a repair that
    // rewrote no pixel burns nothing and looks for nothing). A list that
    // does not come, or names a tile the directory does not hold, fails the
    // repair here, before any file is written.
    let mut waited = std::time::Duration::ZERO;
    if let Some(source) = job.pbf_source() {
        if patched_px > 0 {
            use crate::buildings::{rasterize_buildings, AbtGrid, RasterOpts, TileRef};
            if let Some((signal, wait)) = &list_signal {
                waited = wait_for_buildings_marker(signal, *wait).await?;
            }
            let set = source.load()?;
            let opts = RasterOpts::default();
            let mut px_b = 0usize;
            for (&sti, mask) in &masks {
                let spec = &job.tiles[sti];
                let buf = files.get_mut(&sti).expect("patched file is loaded");
                let sz = spec.size_px as usize;
                let stride = (sz * 2 + 255) & !255;
                let pd = spec.resolution_m / 111_111.0;
                let mut copy = buf.clone();
                let tile = TileRef {
                    ul_lat: spec.ul_lat, ul_lon: spec.ul_lon, scale_x: pd, scale_y: pd,
                    size_px: spec.size_px,
                };
                let mut g = AbtGrid { buf: &mut copy, size: spec.size_px, stride };
                rasterize_buildings(&mut g, &tile, &set.buildings, &opts);
                for (i, _) in mask.iter().enumerate().filter(|(_, m)| **m) {
                    let o = 44 + (i / sz) * stride + (i % sz) * 2;
                    if buf[o..o + 2] != copy[o..o + 2] {
                        buf[o..o + 2].copy_from_slice(&copy[o..o + 2]);
                        px_b += 1;
                    }
                }
            }
            eprintln!("[Buildings] repair: {} building(s), {} repaired px raised", set.buildings.len(), px_b);
        }
    }

    // Write back only the rows that hold a repaired pixel.
    let mut files_patched = 0usize;
    for (&sti, mask) in &masks {
        let spec = &job.tiles[sti];
        let sz = spec.size_px as usize;
        let stride = (sz * 2 + 255) & !255;
        let buf = &files[&sti];
        let path = job.output_dir.join(&spec.filename);
        let mut w: Option<AbtWriter> = None;
        for y in 0..sz {
            if !mask[y * sz..(y + 1) * sz].iter().any(|&m| m) { continue; }
            let o = 44 + y * stride;
            let row: Vec<i16> = buf[o..o + sz * 2]
                .chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
            if w.is_none() {
                w = Some(AbtWriter::open_existing(&path, spec.size_px)
                    .with_context(|| format!("open {} for repair", path.display()))?);
            }
            w.as_mut().expect("opened").write_row(y as u32, &row)?;
        }
        if let Some(w) = w {
            w.finish()?;
            files_patched += 1;
        }
    }

    let elapsed = start.elapsed().as_secs_f64();
    // The wait for the list is not download time (as in a full run): 0
    // without a list, so such a repair prints exactly what it did before.
    stats.log_cli_summary(elapsed - waited.as_secs_f64(), None);
    if still_failed > 0 {
        eprintln!("[Download] repair: {} listed tile(s) still failed with no coarser fill; \
                   their pixels were left unchanged", still_failed);
    }
    eprintln!("[Download] repair: {} px rewritten in {} output tile(s)", patched_px, files_patched);
    eprintln!("[Download] TOTAL: {:.1}s", elapsed);
    Ok(())
}

/// Whether *failed* genuinely-failed fetches of *attempted* XYZ tiles must
/// fail the whole run.
///
/// *failed* is [`DownloadStats::fatal_errors`] — timeouts, refused
/// connections, 403/429/5xx, decode errors — and deliberately NOT the 404s.
/// An HTTP 404 is the service answering "no tile here": a bounded source (a
/// regional DEM service, a local fixture) 404s the entire world outside its
/// coverage, and a run over its edge is a legitimate run whose off-coverage
/// pixels are written as the `-9999` void sentinel — which a consumer that
/// fills voids (Waveshed Site Analysis, `void_fill_m: 0.0`) reads as 0 m sea
/// level, by contract. Any number of 404s therefore stays non-fatal; they are
/// reported on their own `[Stats] NO-DATA` line instead, so the caller can
/// tell the user which part of the result is sea, loudly, without killing the
/// part that is terrain.
///
/// The failures that CAN be fatal mean "the data is there and I could not get
/// it": there the line is drawn at a **majority** of the requested tiles.
/// Below it the output is still mostly real terrain and the `[Stats] ERRORS`
/// summary is the right response; above it (the network died, the key
/// expired, the source serves JPEG to a PNG/WebP decoder) there is nothing worth
/// keeping — a mostly-void output that LOOKS like a bounded source is exactly
/// the silent flat-sea failure this guard exists for.
#[cfg(feature = "native")]
fn fetch_failure_is_fatal(failed: usize, attempted: usize) -> bool {
    attempted > 0 && failed * 2 > attempted
}

/// Removes the `.abt` files a run created, unless it reached [`AbtCleanup::keep`].
///
/// Every output file is created with a valid header *before* the first tile is
/// fetched and is sized to full length once assembly ends — so a run that bails
/// out afterwards leaves a complete, well-formed `.abt` behind, void where the
/// tiles never arrived and real terrain where a few did. Callers pool tiles by
/// filename, so that file is a cache hit for every later run: one refusal
/// poisons the pool with a mostly-empty tile. A failed download must therefore
/// leave nothing reusable behind.
///
/// It is a drop guard rather than a cleanup call at the fatal branch because
/// that branch is not the only way out: the tile-assembly `h.await??`, the
/// buildings post-pass and every other `?` between file creation and the end of
/// the run exit with the same half-written files on disk.
#[cfg(feature = "native")]
#[derive(Default)]
struct AbtCleanup {
    paths: Vec<PathBuf>,
}

#[cfg(feature = "native")]
impl AbtCleanup {
    /// Register a file as provisional. Called before it is created, so a file
    /// that only half-exists (created, then the header write failed) also goes.
    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    /// The run succeeded — the files are real output now, so keep them.
    fn keep(mut self) {
        self.paths.clear();
    }
}

#[cfg(feature = "native")]
impl Drop for AbtCleanup {
    fn drop(&mut self) {
        let removed = self.paths.iter().filter(|p| fs::remove_file(p).is_ok()).count();
        if removed > 0 {
            eprintln!(
                "[Download] Removed {} incomplete .abt file(s) — a failed download \
                 leaves nothing reusable behind; the next run must fetch again.",
                removed
            );
        }
    }
}

/// The CLI `download` of a full job. `hold_outputs`: keep every output file
/// open for the run ([`hold_outputs_open`]), else open it for each write.
#[cfg(feature = "native")]
async fn run_download_async(job: DownloadJob, tuning: DownloadTuning, hold_outputs: bool) -> Result<DownloadReport> {
    let start = Instant::now();
    let conns = job.max_connections.unwrap_or(256);

    // The encoding's decoder and the seam filter (`seam_filter`, changelog
    // 49): every tile this run decodes goes through it.
    let decoder = TileDecoder::of(&job)?;

    // The building-tile hand-over (`buildings_pbf_ready`, changelog 45, or
    // `buildings_pbf_list`, changelog 51): checked here, before any request
    // or file; neither the directory nor the list is looked at until the
    // buildings post-pass at the end.
    let marker = buildings_marker(&job)?;

    // 1. Full bbox.
    let (mut bb_s, mut bb_n, mut bb_w, mut bb_e) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for t in &job.tiles {
        let pd = t.resolution_m / 111_111.0;
        let sp = t.size_px as f64 * pd;
        bb_s = bb_s.min(t.ul_lat - sp);
        bb_n = bb_n.max(t.ul_lat);
        bb_w = bb_w.min(t.ul_lon);
        bb_e = bb_e.max(t.ul_lon + sp);
    }

    // 2. Tile range. The bounding rectangle fixes the assembly grid (origin
    //    and sample pitch) exactly as before; only the source tiles that
    //    touch a requested output tile are FETCHED (changelog 30). Every
    //    sample an output pixel reads lies in such a tile, so skipping the
    //    rest — a plugin re-running an area it mostly has, two far corners of
    //    one bbox — cannot change a byte; it used to fetch the whole rectangle.
    let (x0, x1) = (lon2tx(bb_w, job.zoom), lon2tx(bb_e, job.zoom));
    let (y0, y1) = (lat2ty(bb_n, job.zoom), lat2ty(bb_s, job.zoom));
    let nx = (x1 - x0 + 1) as usize;
    let ny = (y1 - y0 + 1) as usize;
    let row_tiles: Vec<Vec<u32>> = if tuning.fetch_whole_rect {
        (y0..=y1).map(|_| (x0..=x1).collect()).collect()
    } else {
        tiles_to_fetch(&job.tiles, job.zoom, (x0, x1, y0, y1))
    };
    // The tiles this run fetches: the `[Download] z=…` header's total, the
    // progress denominator and `[Stats] Tiles:`'s `<total>`.
    let total: usize = row_tiles.iter().map(Vec::len).sum();
    let gul_lon = tx2lon(x0, job.zoom);
    let gul_lat = ty2lat(y0, job.zoom);
    let glr_lon = tx2lon(x1 + 1, job.zoom);
    let glr_lat = ty2lat(y1 + 1, job.zoom);

    // The assembly grid is `nx * tile_edge` samples wide, and the tile edge is
    // not known until a tile has been decoded — see `TileSize`. Geometry is
    // therefore derived per strip, below; only the RAM estimate has to guess,
    // and it guesses high.
    let mut tile_size = TileSize::default();

    let tile_size_kb = 200;
    let est_mb = total * tile_size_kb / 1024;
    eprintln!("[Download] z={} tiles={}x{}={} (~{}MB) connections={}",
        job.zoom, nx, ny, total, est_mb, conns);
    if total < nx * ny {
        eprintln!("[Download] fetching {} of the {} source tiles in the bounding rectangle; \
                   the other {} touch no requested output tile",
            total, nx * ny, nx * ny - total);
    }

    // 2b. Resource checks — fail early with clear errors.
    let total_abt_bytes = estimate_abt_bytes(&job.tiles);
    let total_abt_mb = total_abt_bytes / (1024 * 1024);
    eprintln!("[Download] Output: {} .abt files, ~{} MB disk needed",
        job.tiles.len(), total_abt_mb);

    if let Some(avail) = available_disk_space(&job.output_dir) {
        let avail_mb = avail / (1024 * 1024);
        if total_abt_bytes > avail {
            anyhow::bail!(
                "Insufficient disk space: need ~{} MB for {} .abt output files, \
                 only {} MB available in {:?}. Free disk space or reduce area/resolution.",
                total_abt_mb, job.tiles.len(), avail_mb, job.output_dir
            );
        }
        if total_abt_bytes > avail * 4 / 5 {
            eprintln!("[Download] WARNING: disk space is tight — need {} MB, {} MB available",
                total_abt_mb, avail_mb);
        }
    }

    // 2c. The raw source-tile cache (`cache_dir`, changelog 38): every tile of
    //     the fetch set is looked up before any request — one index read per
    //     pack — and a hit is decoded from the cached bytes when its turn
    //     comes, without a connection slot (`fetch_tile`). A tile without an
    //     entry that the cache can derive from the finer tiles it holds
    //     (changelog 40; judged from their index entries here, built when its
    //     turn comes) is a hit the same way. `<n>` counts both, `<derived>`
    //     the latter; an entry whose bytes then fail their CRC or decode, or
    //     a derivation that fails after all, is fetched, which `[Stats]
    //     Cache:` reports.
    let tile_cache = open_tile_cache(&job, decoder);
    let cache_use = tile_cache.as_ref().map(|c| {
        let tiles = row_tiles.iter().zip(y0..).flat_map(|(cols, ty)| cols.iter().map(move |&tx| (tx, ty)));
        let index = c.index(job.zoom, tiles);
        eprintln!("[Download] cache: {} of {} source tiles from cache ({} derived)",
                  index.hits.len() + index.derivable.len(), total, index.derivable.len());
        CacheUse {
            cache: c.clone(), index: Arc::new(index.hits), derivable: Arc::new(index.derivable), read: true,
        }
    });

    // 3. Single HTTP client — reqwest handles connection pooling internally.
    //    10 s connect timeout, 15 s read-idle timeout, no total timeout: see
    //    `tile_client` / READ_IDLE_TIMEOUT.
    let client = tile_client(conns)?;

    // 4. Prepare .abt files: write each header and keep the file open for the
    //    whole run (changelog 39). Assembly writes each (output, tile-row)
    //    block through that one handle with one positional write, so two
    //    assemblies writing rows of one file need no lock and no shared
    //    cursor. Before, every such block opened, seeked, wrote and closed its
    //    file. Where the open-file limit cannot hold every output beside the
    //    connections (`hold_outputs` false, see `hold_outputs_open`), each
    //    write still opens its file. The handles close after the tail fill.
    //    Everything created from here on is provisional: until `cleanup.keep()`
    //    at the end of a successful run, any exit removes these files again
    //    rather than leaving flat 0 m tiles for the next run to pool as a hit.
    fs::create_dir_all(&job.output_dir)?;
    let mut cleanup = AbtCleanup::default();
    let mut files: Vec<Option<File>> = Vec::with_capacity(job.tiles.len());
    let abt_specs: Vec<(SubTileSpec, PathBuf)> = {
        let mut specs = Vec::new();
        for spec in &job.tiles {
            let pd = spec.resolution_m / 111_111.0;
            let path = job.output_dir.join(&spec.filename);
            cleanup.track(path.clone());
            let writer = AbtWriter::create(&path, spec.size_px, spec.ul_lat, spec.ul_lon, pd)?;
            files.push(if hold_outputs {
                Some(writer.into_file().with_context(|| format!("write {}", path.display()))?)
            } else {
                writer.finish()?;
                None
            });
            specs.push((spec.clone(), path));
        }
        specs
    };
    let outputs: Arc<Vec<Option<File>>> = Arc::new(files);
    // The void samples each output holds — at or below `VOID_FLOOR` (-2500 m):
    // the `VOID_ELEV` sentinel, and bathymetry a consumer fills like it — for
    // its `[Tile] <name> voids=<n>` line (changelog 46): counted in the rows
    // the assembly writes, as it writes them, plus the void rows of the tail
    // fill, then lowered by what the buildings post-pass lifts above the
    // floor — never by reading a file back. Each output row is written once
    // (it samples exactly one tile-row), so the sums are the files' contents.
    let tile_voids: Arc<Vec<AtomicU64>> = Arc::new(abt_specs.iter().map(|_| AtomicU64::new(0)).collect());

    // 4b. Assembly thread pool. One strip at a time on a quarter of the CPUs
    //     assembled ~450 tiles/s on 16 CPUs — the limit once the download
    //     itself got faster (changelog 36) — so two strips assemble at once
    //     (MAX_CONCURRENT_ASM below) on half the CPUs; the other half stays
    //     with the tokio workers that run the tile tasks.
    let num_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let asm_threads = (num_cpus / 2).max(2);
    let asm_pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(asm_threads)
            .build()?,
    );

    // 5. Process in strips sized from a RAM budget (changelog 30). A strip's
    //    tiles are held decoded (f32) from arrival until the assembly has
    //    copied their tile-row into its grid, so a strip costs
    //    `tiles × edge² × 4 B` — proportional to the area's WIDTH: at 32
    //    tile-rows × full width a wide z15 pass held several GB per strip,
    //    three strips at once. The budget (`download_ram_budget`:
    //    min(available / 4, 2 GiB), at least 256 MiB) is read ONCE, after the
    //    edge probe (5a), and fixed for the run (changelog 39): re-read before
    //    every launch, it sank with the RAM the run's own unflushed output
    //    writes took from "available" — on Windows strips shrank to one
    //    tile-row of 611 tiles, and with two strips assembling only one could
    //    download, so the connections drained to zero between strips. Each
    //    strip gets the rows two strips fit in (`strip_rows_for`, 1..=32):
    //    one finishing its last tiles or being assembled, the next
    //    downloading. A strip launches only when its bytes and those still
    //    held by every launched strip fit the budget (or nothing is
    //    outstanding), and only once the strips in flight have fewer
    //    unstarted tiles than the connection window — so the pool is kept fed
    //    without strips piling up in memory. Each output row samples exactly
    //    one tile-row, so strip boundaries never change a byte. Two strips may
    //    assemble at once (MAX_CONCURRENT_ASM, changelog 36) inside the same
    //    budget: a strip's bytes leave `held` tile-row by tile-row as its
    //    assembly drops each row's tiles (`StripHold`, changelog 39), so the
    //    next strip launches as soon as enough rows have drained; each
    //    assembly adds its one tile-row of grid (`nx × edge² × 4 B`) on top,
    //    as the single one did.
    const MAX_PREFETCH: usize = 5;
    const MAX_CONCURRENT_ASM: usize = 2;

    let zoom = job.zoom;
    let stats = Arc::new(DownloadStats::new());
    let gate = Arc::new(ConnGate::new(conns));
    let asm_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_ASM));
    // Tiles of launched strips the gate has not admitted yet.
    let unstarted = Arc::new(AtomicUsize::new(0));
    // Bytes of launched strips' tiles not yet dropped by their assembly (in
    // flight, queued, or in tile-rows not yet assembled) — see `StripHold`.
    let held = Arc::new(AtomicUsize::new(0));
    // One window decision per second (see `throttle_step`).
    let ticker = {
        let g = gate.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(1));
            every.tick().await;
            loop { every.tick().await; g.tick(); }
        })
    };

    type StripHandle = tokio::task::JoinHandle<Vec<TileResult>>;

    let tile_deadline = job_tile_deadline(&job)?;
    let fetch = FetchCtx {
        client: client.clone(), url_template: job.url_template.as_str().into(), zoom, decoder,
        concurrency: conns, progress: Arc::new(AtomicUsize::new(0)), total,
        stats: stats.clone(), start_time: start, gate: gate.clone(),
        unstarted: Some(unstarted.clone()),
        // One ancestor cache for the whole run: the parent fill of every
        // strip shares it, so each ancestor is fetched once (changelog 28) —
        // or not at all when the raw source-tile cache has it (changelog 38).
        ancestors: AncestorCache::with_tile_cache(client.clone(), &job.url_template, decoder, tile_cache.clone()),
        tile_deadline,
        cache: cache_use,
        #[cfg(test)]
        on_decode: None,
    };
    let spawn_strip = |coords: Vec<(u32, u32)>| -> StripHandle {
        let ctx = fetch.clone();
        tokio::spawn(async move { download_tiles(&ctx, coords).await })
    };

    // 5a. Learn the source tile edge BEFORE sizing any strip (changelog 36).
    //     Strips used to be sized for 512 px tiles until one had decoded: a
    //     wide 256 px pass got a first strip of a quarter of the rows it could
    //     have had ("strip rows: 1 … 367 strips"), and at ≥ 512 connections
    //     the first two such strips reserved 2 × 1 GB of the 2 GiB budget and
    //     the pipeline idled 2–4 s until both were assembled. The first tile
    //     of the first strip is fetched alone, through the normal path (gate,
    //     retries, deadline, parent fill, stats, progress line), and its
    //     result is handed to that strip — it is never fetched twice. A probe
    //     that fails, or has not finished after EDGE_PROBE_WAIT, leaves the
    //     first strip sized for MAX_TILE_PX as before (that strip then awaits
    //     the probe); every later strip is sized from the edge once known.
    let first_tile = row_tiles.iter().zip(y0..)
        .find_map(|(cols, ty)| cols.first().map(|&tx| (tx, ty)));
    let mut probe: Option<((u32, u32), EdgeProbe)> = None;
    if let Some(tile) = first_tile {
        unstarted.fetch_add(1, Ordering::Relaxed);
        let mut h = spawn_strip(vec![tile]);
        let got = match tokio::time::timeout(EDGE_PROBE_WAIT, &mut h).await {
            Ok(joined) => {
                let r = joined?;
                // Also a tile filled from an ancestor: one service, one edge.
                if let Some((_, _, Ok((_, edge)))) = r.first() {
                    let _ = stats.tile_edge.compare_exchange(
                        0, *edge, Ordering::Relaxed, Ordering::Relaxed);
                }
                EdgeProbe::Done(r)
            }
            Err(_) => EdgeProbe::Running(h),
        };
        probe = Some((tile, got));
    }
    let edge_now = || match stats.tile_edge.load(Ordering::Relaxed) {
        0 => MAX_TILE_PX,
        known => known,
    };

    // The RAM budget: read here, once, and fixed for the run (changelog 39;
    // see 5.). Only the tile edge can still change the strip rows.
    let avail0 = {
        let mut sys = System::new();
        sys.refresh_memory();
        sys.available_memory()
    };
    let budget = tuning.ram_budget.unwrap_or_else(|| download_ram_budget(avail0));
    let rows0 = strip_rows_for(budget, nx, edge_now(), tuning.max_strip_rows);
    eprintln!("[Download] RAM budget: {} MB, strip rows: {} ({:.1} GB available at start; \
               fixed for the run)",
        budget >> 20, rows0, avail0 as f64 / 1e9);
    eprintln!("[Download] {} strips, {} tile-rows/strip, assembly {}/{} threads (max {} concurrent)",
        (ny as u32).div_ceil(rows0), rows0, asm_threads, num_cpus, MAX_CONCURRENT_ASM);

    // Strips download concurrently and are assembled in COMPLETION order, so
    // one straggler strip does not idle the strips behind it. Strips cover
    // disjoint tile-rows and every output row is written at its own offset,
    // so neither the order nor the strip boundaries change a byte.
    let mut pipeline = futures::stream::FuturesUnordered::new();
    let mut assembly_handles: Vec<tokio::task::JoinHandle<Result<()>>> = Vec::new();
    let mut next_row = y0; // first tile-row not launched yet
    let mut launched = 0usize;
    let mut expected_next = 0usize;
    let mut shown_rows = rows0;
    let mut max_rows = 0u32;
    let mut first_rows = 0u32;
    let mut edge_known = false;
    // Time the launcher waited with nothing in flight because the next strip
    // did not fit (the sleep below): the network idle behind the assembly.
    let mut gate_closed = std::time::Duration::ZERO;

    loop {
        // A failed assembly stops the run as soon as it ends.
        let mut i = 0;
        while i < assembly_handles.len() {
            if assembly_handles[i].is_finished() {
                assembly_handles.swap_remove(i).await??;
            } else {
                i += 1;
            }
        }

        // Launch while the budget, the depth and the pool's appetite allow.
        loop {
            // Rows no requested output tile touches: nothing to fetch, and
            // no output row samples them.
            while next_row <= y1 && row_tiles[(next_row - y0) as usize].is_empty() {
                next_row += 1;
            }
            if next_row > y1 {
                break;
            }
            let known = stats.tile_edge.load(Ordering::Relaxed);
            let edge = edge_now();
            let rows = strip_rows_for(budget, nx, edge, tuning.max_strip_rows);
            let (sy0, sy1) = (next_row, (next_row + (rows - 1)).min(y1));
            let tiles_per_row: Vec<usize> =
                (sy0..=sy1).map(|ty| row_tiles[(ty - y0) as usize].len()).collect();
            let n_tiles: usize = tiles_per_row.iter().sum();
            let bytes = n_tiles * edge * edge * 4;
            let depth = (budget / bytes.max(1)).clamp(1, MAX_PREFETCH);
            if known != 0 && !edge_known {
                edge_known = true;
                eprintln!("[Download] source tiles are {known} px: prefetch depth {depth}");
            }
            let outstanding = held.load(Ordering::Acquire);
            let fits = outstanding == 0 || outstanding + bytes <= budget;
            let hungry = pipeline.is_empty()
                || (pipeline.len() < depth && unstarted.load(Ordering::Relaxed) < gate.window());
            if !(fits && hungry) {
                break;
            }
            // The budget is fixed, so only the tile edge changes the rows:
            // once, when it is learnt after the first strip was sized for
            // MAX_TILE_PX (the probe failed or was slow).
            if rows != shown_rows {
                shown_rows = rows;
                eprintln!("[Download] RAM budget: {} MB, strip rows: {} (re-sized for {} px source tiles)",
                    budget >> 20, rows, edge);
            }
            let mut coords: Vec<(u32, u32)> = (sy0..=sy1)
                .flat_map(|ty| row_tiles[(ty - y0) as usize].iter().map(move |&tx| (tx, ty)))
                .collect();
            // The first strip starts at the probe's row and takes the probe
            // over: its tile is not fetched again (`unstarted` counted it
            // when it started), its bytes are in this strip's `bytes`.
            let taken = probe.take();
            if let Some((tile, _)) = &taken {
                debug_assert_eq!(coords.first(), Some(tile), "the first strip holds the probe tile");
                coords.retain(|c| c != tile);
            }
            // With a raw source-tile cache, column by column: a pack holds one
            // tile column, so consecutive hits read through one kept pack
            // handle instead of each opening its pack (changelog 38). Order
            // within a strip changes no byte — results are placed by (x, y).
            if fetch.cache.is_some() {
                coords.sort_unstable();
            }
            // Strips this run will have if the rows stay as they are now.
            let of = launched + 1 + ((y1 - sy1) as usize).div_ceil(rows as usize);
            // Its bytes enter `held` now and leave it row by row (StripHold).
            let hold = StripHold::new(&held, bytes, &tiles_per_row);
            unstarted.fetch_add(coords.len(), Ordering::Relaxed);
            let h = spawn_strip(coords);
            let meta = (launched, of, sy0, sy1, hold);
            pipeline.push(async move {
                let mut joined = h.await;
                if let Some((_, got)) = taken {
                    // The probe's tile first: `TileSize::adopt` then fixes
                    // the edge the strips were sized with.
                    let first = match got {
                        EdgeProbe::Done(r) => Ok(r),
                        EdgeProbe::Running(h) => h.await,
                    };
                    joined = match (first, joined) {
                        (Ok(mut all), Ok(rest)) => {
                            all.extend(rest);
                            Ok(all)
                        }
                        (Err(e), _) | (_, Err(e)) => Err(e),
                    };
                }
                (meta, joined)
            });
            if launched == 0 {
                first_rows = sy1 - sy0 + 1;
            }
            launched += 1;
            max_rows = max_rows.max(sy1 - sy0 + 1);
            next_row = sy1 + 1;
        }

        if pipeline.is_empty() {
            if next_row > y1 {
                break; // every strip launched and collected
            }
            // Nothing in flight and the next strip does not fit yet: queued
            // assemblies still hold the budget. Let them drain rows.
            let closed_at = Instant::now();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            gate_closed += closed_at.elapsed();
            continue;
        }
        // Wake at least every 50 ms to re-check the launch conditions (the
        // strips in flight running low on unstarted tiles, rows drained).
        let ((strip_idx, of, sy0, sy1, hold), joined) =
            match tokio::time::timeout(std::time::Duration::from_millis(50), pipeline.next()).await {
                Ok(Some(done)) => done,
                Ok(None) | Err(_) => continue,
            };
        if strip_idx != expected_next {
            #[cfg(test)]
            OUT_OF_ORDER_STRIPS.fetch_add(1, Ordering::Relaxed);
        }
        expected_next = strip_idx + 1;
        let results = joined?;

        // Fix (or re-check) the tile edge this run assembles for, and derive
        // the grid from it. A source that mixes sizes, or that served a tile
        // this decoder refused on its geometry, stops the run here.
        let ts = tile_size.adopt(&results)?;
        let gw = nx * ts;
        let gpx = (glr_lon - gul_lon) / gw as f64;

        // Log strip download results.
        let strip_ok = results.iter().filter(|(_, _, r)| r.is_ok()).count();
        let strip_total = results.len();
        let strip_err = strip_total - strip_ok;
        if strip_err > 0 {
            // Diagnostic (changelog 36/37): `AETHER_DIAG_FILE`, else stderr.
            crate::diag::err(&format!("[Strip {}/{}] {} tiles: {} ok, {} FAILED",
                strip_idx + 1, of, strip_total, strip_ok, strip_err));
        }

        // Spawn assembly — process one tile-row at a time. Each row's bytes
        // leave the budget as soon as its tiles are in the grid; whatever is
        // left when the assembly ends (a failure part-way) leaves with
        // `hold`, success or not.
        assembly_handles.push(tokio::spawn({
            let specs = abt_specs.clone();
            let outputs = outputs.clone();
            let tile_voids = tile_voids.clone();
            let pool = asm_pool.clone();
            let asm_sem = asm_semaphore.clone();
            let si = strip_idx + 1;
            let ns = of;
            async move {
                let _permit = asm_sem.acquire().await.unwrap();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut hold = hold;
                    let asm_start = Instant::now();
                    let sny = (sy1 - sy0 + 1) as usize;

                    // Setup: move each tile's samples into its tile-row's own
                    // vector (in arrival order, as before), pre-compute x_luts.
                    let t_setup = Instant::now();
                    let mut tiles_by_row: Vec<Vec<(u32, Vec<f32>)>> = (0..sny).map(|_| Vec::new()).collect();
                    for (tx, ty, r) in results {
                        if let Ok((elev, _)) = r {
                            tiles_by_row[(ty - sy0) as usize].push((tx, elev));
                        }
                    }

                    let x_luts: Vec<Vec<(u32, u32)>> = specs.iter().map(|(spec, _)| {
                        let pd = spec.resolution_m / 111_111.0;
                        let sz = spec.size_px as usize;
                        x_span_table(sz, spec.ul_lon, pd, gul_lon, gpx, gw)
                    }).collect();

                    let strides: Vec<usize> = specs.iter().map(|(spec, _)| {
                        let bpr = spec.size_px as usize * 2;
                        (bpr + 255) & !255
                    }).collect();
                    let setup_ms = t_setup.elapsed().as_millis();

                    // Process one tile-row at a time. The grid is one tile-row
                    // of the full width, gw × ts × 4 B (611 tiles of 256 px:
                    // 152.75 MiB), on top of the budget (see 5.).
                    let t_work = Instant::now();
                    let mut mini_grid = vec![NO_TILE_M; gw * ts];
                    let mut total_rows = 0usize;
                    let mut total_px = 0usize;

                    for (tr, tiles) in tiles_by_row.into_iter().enumerate() {
                        let ty = sy0 + tr as u32;

                        // Clear the mini-grid so failed tiles don't leak stale
                        // data from previous tile-rows. The clear value is
                        // "no tile", not 0 m: whatever a failed tile leaves
                        // behind is what gets written out for it.
                        mini_grid.fill(NO_TILE_M);

                        for (tx, elev) in &tiles {
                            let col = (tx - x0) as usize * ts;
                            for py in 0..ts {
                                let cw = ts.min(gw - col);
                                mini_grid[py * gw + col..py * gw + col + cw]
                                    .copy_from_slice(&elev[py * ts..py * ts + cw]);
                            }
                        }
                        // The grid holds this tile-row now: free its tiles and
                        // hand their share of the strip's bytes back to the
                        // launch gate (changelog 39), before the row is
                        // sampled and written — the next strip may launch
                        // while it is.
                        drop(tiles);
                        hold.release_row(tr);

                        let tr_top = ty2lat(ty, zoom);
                        let tr_bot = ty2lat(ty + 1, zoom);
                        let tr_spy = (tr_top - tr_bot) / ts as f64;

                        // Sample + write output rows that fall within this tile-row.
                        // Parallel across sub-tiles (each writes to its own file).
                        // Each sub-tile's rows come with the void samples they
                        // hold (changelog 46), counted while the row is hot.
                        let grid_ref: &[f32] = &mini_grid;
                        let per_tile: Vec<(Vec<(u32, Vec<i16>)>, u64)> = pool.install(|| {
                            use rayon::prelude::*;
                            specs.par_iter().enumerate().map(|(sti, (spec, _))| {
                                let pd = spec.resolution_m / 111_111.0;
                                let sz = spec.size_px as usize;
                                let x_lut = &x_luts[sti];

                                // Skip sub-tiles that don't overlap this tile-row.
                                let spec_bot = spec.ul_lat - sz as f64 * pd;
                                if spec.ul_lat <= tr_bot || spec_bot >= tr_top {
                                    return (Vec::new(), 0);
                                }

                                let mut voids = 0u64;
                                let rows = (0..sz).filter_map(|y| {
                                    let lat = spec.ul_lat - (y as f64 + 0.5) * pd;
                                    if lat > tr_top || lat <= tr_bot { return None; }
                                    let (r0, r1) = tile_row_span(
                                        (tr_top - (spec.ul_lat - y as f64 * pd)) / tr_spy,
                                        (tr_top - (spec.ul_lat - (y + 1) as f64 * pd)) / tr_spy,
                                        ts,
                                    );

                                    let mut row_data = vec![0i16; sz];
                                    for x in 0..sz {
                                        let (c0, c1) = x_lut[x];
                                        row_data[x] = avg_cell(
                                            grid_ref, gw, c0 as usize, c1 as usize, r0, r1,
                                        );
                                    }
                                    voids += row_data.iter().filter(|&&v| v <= VOID_FLOOR).count() as u64;
                                    Some((y as u32, row_data))
                                }).collect();
                                (rows, voids)
                            }).collect()
                        });

                        // Write rows: one positional write per sub-tile, in
                        // order, through the handle held for the run.
                        for (sti, (rows, voids)) in per_tile.iter().enumerate() {
                            if rows.is_empty() { continue; }
                            total_rows += rows.len();
                            total_px += rows.len() * specs[sti].0.size_px as usize;
                            // A failure aborts the run — a skipped row would
                            // read back as 0 m.
                            let (spec, path) = &specs[sti];
                            with_output(outputs[sti].as_ref(), path, "strip rows", |f| {
                                write_rows_at(f, path, spec.size_px as usize, strides[sti], rows)
                            })?;
                            // Counted once the rows are on disk.
                            tile_voids[sti].fetch_add(*voids, Ordering::Relaxed);
                        }
                    }

                    let work_ms = t_work.elapsed().as_millis();
                    let out_mb = total_px as f64 * 2.0 / (1024.0 * 1024.0);
                    // Diagnostic, one per strip: `AETHER_DIAG_FILE`, else stderr.
                    crate::diag::err(&format!(
                        "[Strip {}/{}] setup={}ms work={}ms({} rows, {:.1}Mpx, {:.0}MB) total={:.2}s",
                        si, ns, setup_ms, work_ms, total_rows,
                        total_px as f64 / 1e6, out_mb, asm_start.elapsed().as_secs_f64(),
                    ));
                    Ok(())
                }).await?
            }
        }));
    }

    // Wait for all assembly tasks.
    for h in assembly_handles {
        h.await??;
    }
    // Every strip has handed back exactly the bytes its launch added.
    let held_at_end = held.load(Ordering::Acquire);
    debug_assert_eq!(held_at_end, 0, "strip bytes left in the launch gate at the end of the run");
    // Diagnostic (changelog 39), once per run: how long the launcher sat with
    // nothing downloading because the next strip did not fit the budget.
    crate::diag::err(&format!(
        "[Download] launch gate closed for {:.1} s (assembly behind the network)",
        gate_closed.as_secs_f64()
    ));

    // Bring every file to full length — assembly only wrote the rows some
    // tile-row covered, and `AbtWriter::create` deliberately skips the
    // `set_len` pre-allocation. The tail is written as void rather than
    // `set_len`'s zeros, for the same reason the grid is: 0 m is sea level.
    for (((spec, path), held_file), voids) in abt_specs.iter().zip(outputs.iter()).zip(tile_voids.iter()) {
        let sz = spec.size_px as usize;
        let stride = ((sz * 2) + 255) & !255;
        let tail_rows = with_output(held_file.as_ref(), path, "tail fill", |f| fill_tail_with_void(f, sz, stride))?;
        // A tail row is all void, and none of it was written by an assembly
        // (every block ends on a row boundary, and the file ended before it).
        voids.fetch_add(tail_rows * sz as u64, Ordering::Relaxed);
    }
    // Every output is complete: close the handles held for the run.
    drop(outputs);
    // What each file holds now, before the buildings post-pass moves it.
    let mut tile_voids: Vec<u64> = tile_voids.iter().map(|v| v.load(Ordering::Relaxed)).collect();

    // A run that genuinely FAILED to fetch a majority of its tiles is not a
    // successful run — the network died, the key expired, or the source serves
    // bytes the decoder cannot read, and a mostly-void output would cache as
    // plausible flat sea. Name the error class: "could not be fetched" alone
    // reads as a network fault even when the real cause is a source serving
    // JPEG to a PNG/WebP decoder. `cleanup` takes the files with it.
    //
    // 404s are deliberately NOT in `failed`: the service answering "no tile
    // here" is data, not failure. A run over the edge of a bounded source (or
    // entirely outside it) keeps its output — void where the service has
    // nothing, which consumers that fill voids read as 0 m sea level — and
    // the `[Stats] NO-DATA` line in the summary above is the loud version of
    // that story. See `fetch_failure_is_fatal`.
    let failed = stats.fatal_errors();
    let attempted = stats.total_tiles();
    ticker.abort();
    if let Ok(mut w) = stats.window_line.lock() { *w = Some(gate.summary_line()); }
    // Every tile is in: let the cache writer finish what is queued (also on
    // the fatal path — what did arrive is worth keeping).
    if let Some(c) = &tile_cache {
        let lines = c.finish().lines(c.dir());
        if let Ok(mut l) = stats.cache_lines.lock() { *l = lines; }
    }
    if fetch_failure_is_fatal(failed, attempted) {
        stats.log_cli_summary(start.elapsed().as_secs_f64(), Some(budget));
        let no_data = stats.no_data_count();
        let degraded = stats.degraded_count();
        anyhow::bail!(
            "Tile download failed: {} of {} terrain tiles ({}%) could not be fetched; \
             the output would be mostly void, not terrain. Errors: {}.{} Check that \
             the tile source serves zoom {} over this area and that the network is \
             reachable.",
            failed,
            attempted,
            failed * 100 / attempted.max(1),
            stats.error_breakdown(),
            format!(
                "{}{}",
                if no_data > 0 {
                    format!(" (A further {} tile(s) answered HTTP 404 — no data there — \
                             which alone would not fail the run.)", no_data)
                } else {
                    String::new()
                },
                if degraded > 0 {
                    format!(" (A further {} tile(s) failed but were filled from coarser \
                             zooms — degraded, not lost — which alone would not fail the \
                             run.)", degraded)
                } else {
                    String::new()
                },
            ),
            job.zoom
        );
    }

    // With `buildings_pbf_ready` the directory may still be filling while
    // the terrain came in: wait for its marker first (changelog 45) — with
    // `buildings_pbf_list`, for the list (changelog 51). A marker or list
    // that never comes is an error, so `cleanup` removes the outputs —
    // terrain without the buildings the job asked for is never left behind
    // to be pooled as terrain with them; so is a listed tile that is not in
    // the directory.
    let mut waited = std::time::Duration::ZERO;
    if let Some(source) = job.pbf_source() {
        if let Some((signal, wait)) = &marker {
            waited = wait_for_buildings_marker(signal, *wait).await?;
        }
        apply_buildings_post_pass(&source, &abt_specs, &mut tile_voids)?;
    }

    // Every output is finished: one `[Tile] <name> voids=<n>` line per output,
    // in job order, before the `[Stats]` block (changelog 46). Parsed by the
    // Waveshed plugin, which no longer reads every tile to find its voids. A
    // run that fails prints none — it removes its outputs.
    print_tile_void_lines(&abt_specs, &tile_voids);

    let elapsed = start.elapsed().as_secs_f64();
    // The wait for the building tiles is not download time: `[Stats]
    // Downloaded: … in <s>` leaves it out, `TOTAL` keeps it (0 without a
    // marker, so such a run prints exactly what it did before).
    stats.log_cli_summary(elapsed - waited.as_secs_f64(), Some(budget));
    eprintln!("[Download] TOTAL: {:.1}s", elapsed);
    cleanup.keep();
    Ok(DownloadReport {
        tiles_fetched: total, strips: launched, max_strip_rows: max_rows,
        first_strip_rows: first_rows, held_at_end,
    })
}

/// Fuse vector-tile buildings onto the `.abt` tiles the downloader just wrote.
///
/// The downloader streams each tile to disk row by row, so buildings cannot be
/// applied mid-stream: resolving a footprint's roof needs the terrain under the
/// whole footprint to be present. This runs as a post-pass over the finished
/// files instead.
///
/// Cost is `O(pbf tiles + abt tiles)`, not their product — the PBF set is
/// decoded **once** for the run and then rasterized per tile. Tiles are read,
/// modified and written back one at a time, so peak memory stays at one `.abt`
/// plus the decoded building model.
///
/// *voids* holds each tile's void-sample count (`[Tile] … voids=`, changelog
/// 46) and loses what the burn lifts above the floor: a roof resolved on
/// valid ground lands on the void samples its footprint reaches (see
/// [`crate::buildings::RasterizeStats::voids_filled`]).
#[cfg(feature = "native")]
fn apply_buildings_post_pass(
    source: &crate::buildings::PbfSource,
    abt_specs: &[(SubTileSpec, PathBuf)],
    voids: &mut [u64],
) -> Result<()> {
    use crate::buildings::{rasterize_buildings, AbtGrid, RasterOpts, TileRef};

    let t0 = Instant::now();

    // 1. Decode every PBF tile once — the directory's, or with
    //    `buildings_pbf_list` the listed ones only (changelog 51). The shared
    //    loader also refuses mixed zooms, which would apply every
    //    above-ground height twice — see `load_pbf_building_dir`.
    let set = source.load()?;

    if set.buildings.is_empty() {
        eprintln!("[Buildings] {} pbf tile(s), no buildings in extent", set.tiles_read);
        return Ok(());
    }

    // 2. Rasterize onto each finished tile, one at a time.
    let opts = RasterOpts::default();
    let (mut tiles_hit, mut px_total) = (0usize, 0u64);
    for ((spec, path), voids) in abt_specs.iter().zip(voids.iter_mut()) {
        let mut buf = match fs::read(path) {
            Ok(b) if b.len() >= 44 => b,
            // A tile the download never produced is a download failure and is
            // already reported as one; do not turn it into a buildings error.
            _ => continue,
        };

        let pd = spec.resolution_m / 111_111.0;
        let stride = (spec.size_px as usize * 2 + 255) & !255;
        let tile = TileRef {
            ul_lat: spec.ul_lat,
            ul_lon: spec.ul_lon,
            scale_x: pd,
            scale_y: pd,
            size_px: spec.size_px,
        };
        let mut grid = AbtGrid { buf: &mut buf, size: spec.size_px, stride };
        let stats = rasterize_buildings(&mut grid, &tile, &set.buildings, &opts);

        if stats.pixels_modified > 0 {
            fs::write(path, &buf)?;
            tiles_hit += 1;
            px_total += stats.pixels_modified as u64;
            *voids = voids.saturating_sub(stats.voids_filled as u64);
        }
    }

    eprintln!(
        "[Buildings] {} pbf tile(s) → {} building(s) ({} dup dropped) → {}/{} abt tile(s), {} px in {:.1}s",
        set.tiles_read,
        set.buildings.len(),
        set.duplicates_dropped(),
        tiles_hit,
        abt_specs.len(),
        px_total,
        t0.elapsed().as_secs_f64(),
    );
    Ok(())
}

/// The `[Tile] <output file name> voids=<n>` lines of a finished CLI
/// `download` (CONTRACT §1.2, changelog 46; parsed): one per output, in job
/// order, on stderr, flushed together. `<n>` is the number of samples the
/// file holds at or below `VOID_FLOOR` (the `VOID_ELEV` sentinel included);
/// the name is the last component of the output path, as the ingest
/// `[Tile]` line names its tile.
#[cfg(feature = "native")]
fn print_tile_void_lines(abt_specs: &[(SubTileSpec, PathBuf)], voids: &[u64]) {
    // Each line also goes to `AETHER_DIAG_FILE` when that is set (changelog
    // 48), in stderr's order; the sink is resolved before the lock (see
    // `diag::err_kept`).
    crate::diag::to_file();
    let mut err = std::io::stderr().lock();
    for ((spec, path), n) in abt_specs.iter().zip(voids) {
        let name = path.file_name().map_or_else(|| spec.filename.clone(), |n| n.to_string_lossy().into_owned());
        // `err_kept` re-takes the (reentrant) lock held here.
        crate::diag::err_kept(&format!("[Tile] {name} voids={n}"));
    }
    let _ = err.flush();
}

/// Default of [`DownloadJob::buildings_pbf_wait_s`], in seconds.
pub const BUILDINGS_WAIT_DEFAULT_S: f64 = 1800.0;

/// How often the buildings post-pass looks for the `buildings_pbf_ready`
/// marker (a batch `ingest`'s watcher too, changelog 48) or the
/// `buildings_pbf_list` file (changelog 51).
#[cfg(feature = "native")]
pub(crate) const BUILDINGS_MARKER_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// What declares a job's building tiles complete, by its path — the file
/// the converter waits for: the `buildings_pbf_ready` marker inside
/// `buildings_pbf_dir` (changelog 45, 48), or the `buildings_pbf_list` file
/// itself (changelog 51).
#[cfg(feature = "native")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadySignal {
    /// `<buildings_pbf_dir>/<buildings_pbf_ready>`.
    Marker(PathBuf),
    /// `buildings_pbf_list`.
    List(PathBuf),
}

#[cfg(feature = "native")]
impl ReadySignal {
    /// The file waited for.
    pub fn path(&self) -> &Path {
        match self {
            ReadySignal::Marker(p) | ReadySignal::List(p) => p,
        }
    }

    /// What did not come, in the `Building tiles not ready:` error: `the
    /// marker file <path> (buildings_pbf_ready)` or `the list file <path>
    /// (buildings_pbf_list)`.
    pub fn subject(&self) -> String {
        match self {
            ReadySignal::Marker(p) => format!("the marker file {} (buildings_pbf_ready)", p.display()),
            ReadySignal::List(p) => format!("the list file {} (buildings_pbf_list)", p.display()),
        }
    }
}

/// The building-tile hand-over of a full CLI `download`: the marker's
/// (`buildings_pbf_ready`, changelog 45) or list's (`buildings_pbf_list`,
/// changelog 51) path and how long to wait for it, or `None` for a job with
/// neither, whose post-pass runs as it always did.
///
/// Checked before any request. The marker must be one plain file name (no
/// separator, not `.`/`..`), and not one the building loader would take for
/// a `{z}_{x}_{y}.pbf` tile; the list an absolute path, not given together
/// with a marker; either needs `buildings_pbf_dir`; `buildings_pbf_wait_s`
/// (absent → [`BUILDINGS_WAIT_DEFAULT_S`]) is a number of seconds from 0 to
/// 86400 and is not read without one of them. Nothing in the directory and
/// not the list is looked at until the post-pass; only with a list must the
/// directory itself exist already ([`listed_store_exists`]).
#[cfg(feature = "native")]
fn buildings_marker(job: &DownloadJob) -> Result<Option<(ReadySignal, std::time::Duration)>> {
    let marker = buildings_ready_marker(
        job.buildings_pbf_ready.as_deref(),
        job.buildings_pbf_list.as_deref(),
        job.buildings_pbf_dir.as_deref(),
        job.buildings_pbf_wait_s,
    )?;
    if let (Some((ReadySignal::List(_), _)), Some(dir)) = (&marker, &job.buildings_pbf_dir) {
        listed_store_exists(dir)?;
    }
    Ok(marker)
}

/// With `buildings_pbf_list` (changelog 51), `buildings_pbf_dir` — the
/// store the listed tiles are read from — must exist when the job starts:
/// the caller creates it before launching (the Waveshed plugin does), as a
/// batch decoding a directory at launch has always needed it. A job naming
/// one that is not there is refused before it runs, with the directory
/// loader's message and why; only the directory's existence is looked at,
/// never its listing. (A `buildings_pbf_ready` directory, by contrast, need
/// not exist until its marker does.)
#[cfg(feature = "native")]
pub(crate) fn listed_store_exists(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        anyhow::bail!(
            "buildings_pbf_dir {dir:?} is not a directory; with buildings_pbf_list it must exist when the \
             job starts — the listed tiles are read from it"
        );
    }
    Ok(())
}

/// The building-tile hand-over of a job — what to wait for and for how
/// long, or `None` without `buildings_pbf_ready` and `buildings_pbf_list` —
/// from those two, `buildings_pbf_dir` and `buildings_pbf_wait_s`: the rules
/// and messages of [`buildings_marker`], shared by the CLI `download`
/// (changelog 45, 51) and a batch `ingest` (changelog 48, 51). Touches no
/// disk.
#[cfg(feature = "native")]
pub(crate) fn buildings_ready_marker(
    ready: Option<&str>,
    list: Option<&Path>,
    dir: Option<&Path>,
    wait_s: Option<f64>,
) -> Result<Option<(ReadySignal, std::time::Duration)>> {
    let signal = match (ready, list) {
        (None, None) => return Ok(None),
        (Some(_), Some(_)) => anyhow::bail!(
            "buildings_pbf_list and buildings_pbf_ready exclude each other: the list file is \
             itself the ready signal (it is read once it exists); give buildings_pbf_list alone"
        ),
        (None, Some(list)) => {
            if dir.is_none() {
                anyhow::bail!(
                    "buildings_pbf_list {list:?} needs buildings_pbf_dir: the listed tile names \
                     are files inside that directory"
                );
            }
            if !list.is_absolute() {
                anyhow::bail!("buildings_pbf_list must be the absolute path of a file, got {list:?}");
            }
            ReadySignal::List(list.to_path_buf())
        }
        (Some(name), None) => {
            let Some(dir) = dir else {
                anyhow::bail!(
                    "buildings_pbf_ready {name:?} needs buildings_pbf_dir: the marker is a file \
                     inside that directory"
                );
            };
            let mut parts = Path::new(name).components();
            let plain = !name.contains(['/', '\\'])
                && matches!((parts.next(), parts.next()), (Some(std::path::Component::Normal(_)), None));
            if !plain {
                anyhow::bail!("buildings_pbf_ready must be a file name inside buildings_pbf_dir, got {name:?}");
            }
            if crate::ingest::parse_pbf_tile_name(name).is_some() {
                anyhow::bail!(
                    "buildings_pbf_ready {name:?} is named like a building tile ({{z}}_{{x}}_{{y}}.pbf) \
                     and would be decoded as one; choose another name"
                );
            }
            ReadySignal::Marker(dir.join(name))
        }
    };
    let secs = wait_s.unwrap_or(BUILDINGS_WAIT_DEFAULT_S);
    if !(secs.is_finite() && (0.0..=86_400.0).contains(&secs)) {
        anyhow::bail!("buildings_pbf_wait_s must be a number of seconds from 0 to 86400, got {secs}");
    }
    Ok(Some((signal, std::time::Duration::from_secs_f64(secs))))
}

/// Whether the `buildings_pbf_ready` marker (or `buildings_pbf_list` file)
/// *marker* is there: a regular file, not merely an entry — a directory of
/// that name is no marker (changelog 45; a batch `ingest` looks the same
/// way, changelog 48; the list too, changelog 51).
#[cfg(feature = "native")]
pub(crate) fn buildings_marker_present(marker: &Path) -> bool {
    fs::metadata(marker).is_ok_and(|m| m.is_file())
}

/// Wait until *signal* — the `buildings_pbf_ready` marker (changelog 45) or
/// the `buildings_pbf_list` file (changelog 51) — exists as a file: one look
/// at once, then one every [`BUILDINGS_MARKER_POLL`]. When it is not there
/// at the first look the wait is announced once, `[Buildings] waiting for
/// the building tiles (<path>)`, and its end once, `[Buildings] building
/// tiles ready after <s.s> s`; a file there at once prints nothing. One
/// still missing after *wait* fails the run — the job asked for buildings,
/// and a run without them is never silent. Returns the time waited (zero
/// when the file was there at once).
#[cfg(feature = "native")]
async fn wait_for_buildings_marker(signal: &ReadySignal, wait: std::time::Duration) -> Result<std::time::Duration> {
    let marker = signal.path();
    let t0 = Instant::now();
    let mut announced = false;
    loop {
        // A file, not merely an entry: a directory of that name is no marker.
        if buildings_marker_present(marker) {
            if !announced {
                return Ok(std::time::Duration::ZERO);
            }
            let waited = t0.elapsed();
            eprintln!("[Buildings] building tiles ready after {:.1} s", waited.as_secs_f64());
            return Ok(waited);
        }
        if !announced {
            eprintln!("[Buildings] waiting for the building tiles ({})", marker.display());
            announced = true;
        }
        let waited = t0.elapsed();
        if waited >= wait {
            anyhow::bail!(
                "Building tiles not ready: {} did not appear within {} s (buildings_pbf_wait_s); \
                 the download fails rather than leave terrain without its buildings",
                signal.subject(),
                wait.as_secs_f64()
            );
        }
        tokio::time::sleep(BUILDINGS_MARKER_POLL.min(wait - waited)).await;
    }
}

// -- In-memory download (WASM-compatible, no rayon/sysinfo/File) --------------

/// Same pipeline as `run_download_async` but returns .abt bytes in memory.
/// Does NOT use rayon, sysinfo, or filesystem I/O — suitable for WASM targets.
pub async fn run_download_mem(
    job: &DownloadJob,
    client: &reqwest::Client,
    #[cfg(not(target_arch = "wasm32"))]
    on_progress: Option<&(dyn Fn(usize, usize) + Send + Sync)>,
    #[cfg(target_arch = "wasm32")]
    on_progress: Option<&dyn Fn(usize, usize)>,
    // Raw JS callback for WASM progress: (phase: u32, done: u32, total: u32).
    // Phase 0 = download, 1 = decode, 2 = assembly. Phase 3, once at the end of
    // a job with `sea_pbf_template` that needed any: vector tiles read of those
    // needed (fewer read = some sea still has the source's floor).
    #[cfg(target_arch = "wasm32")]
    js_progress: Option<&js_sys::Function>,
    // Optional JS fetch replacement for every source-tile request:
    // `(url) => Promise<{ok, status, arrayBuffer()}>`. `None` = global `fetch`.
    #[cfg(target_arch = "wasm32")]
    js_fetch: Option<&js_sys::Function>,
) -> Result<std::collections::HashMap<String, Vec<u8>>> {
    let start = Instant::now();
    let conns = job.max_connections.unwrap_or(256);

    let dec: fn(u8, u8, u8) -> f32 = match job.encoding.to_lowercase().as_str() {
        "terrarium" => dec_terrarium,
        "mapbox" => dec_mapbox,
        o => anyhow::bail!("Unknown encoding '{o}'"),
    };

    // 1. Full bbox across all sub-tiles.
    let (mut bb_s, mut bb_n, mut bb_w, mut bb_e) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for t in &job.tiles {
        let pd = t.resolution_m / 111_111.0;
        let sp = t.size_px as f64 * pd;
        bb_s = bb_s.min(t.ul_lat - sp);
        bb_n = bb_n.max(t.ul_lat);
        bb_w = bb_w.min(t.ul_lon);
        bb_e = bb_e.max(t.ul_lon + sp);
    }

    // 2. Tile range.
    let (x0, x1) = (lon2tx(bb_w, job.zoom), lon2tx(bb_e, job.zoom));
    let (y0, y1) = (lat2ty(bb_n, job.zoom), lat2ty(bb_s, job.zoom));
    let nx = (x1 - x0 + 1) as usize;
    let ny = (y1 - y0 + 1) as usize;
    let total = nx * ny;
    let gul_lon = tx2lon(x0, job.zoom);
    let glr_lon = tx2lon(x1 + 1, job.zoom);

    // Optional fetch ROI (additive `fetch_bounds`): only source tiles inside
    // it are fetched and decoded; everything else keeps the void pre-fill.
    // Grid geometry, strip layout and the output tiles are unchanged.
    let fetch_rect = intersect_fetch_rect(x0, x1, y0, y1, job.fetch_bounds.as_ref(), job.zoom);
    let (fx0, fx1, fy0, fy1) = fetch_rect.unwrap_or((1, 0, 1, 0)); // empty inclusive ranges
    let ftotal = fetch_rect.map_or(0usize, |(a, b, c, d)| ((b - a + 1) * (d - c + 1)) as usize);

    eprintln!("[DownloadMem] z={} tiles={}x{}={} connections={}",
        job.zoom, nx, ny, total, conns);
    if job.fetch_bounds.is_some() {
        eprintln!("[DownloadMem] fetch_bounds: fetching {ftotal} of {total} source tiles");
    }

    // 3. Prepare in-memory .abt buffers (header + a body of void).
    //    The body is pre-filled with the `-9999` sentinel so a pixel no tile
    //    ever covered reads as absent; a zeroed body would read as sea level.
    struct MemAbt {
        filename: String,
        buf: Vec<u8>,
        size_px: u32,
        stride: usize,
        ul_lat: f64,
        ul_lon: f64,
        pd: f64,
    }

    let mut abt_bufs: Vec<MemAbt> = Vec::with_capacity(job.tiles.len());
    for spec in &job.tiles {
        let pd = spec.resolution_m / 111_111.0;
        let bpr = spec.size_px as usize * 2;
        let stride = (bpr + 255) & !255;
        let sz = spec.size_px as usize;
        let total_bytes = 44 + stride * sz;
        let mut buf = vec![0u8; total_bytes];
        {
            let row = void_row_bytes(sz, stride);
            for y in 0..sz {
                buf[44 + y * stride..44 + (y + 1) * stride].copy_from_slice(&row);
            }
        }

        // Write 44-byte .abt header (identical to AbtWriter::create).
        {
            let mut cursor = std::io::Cursor::new(&mut buf[..44]);
            cursor.write_all(b"AETH")?;
            cursor.write_u16::<LittleEndian>(1)?;             // version
            cursor.write_u16::<LittleEndian>(spec.size_px as u16)?;
            cursor.write_f64::<LittleEndian>(spec.ul_lat)?;
            cursor.write_f64::<LittleEndian>(spec.ul_lon)?;
            cursor.write_f64::<LittleEndian>(pd)?;             // pixel_deg lat
            cursor.write_f64::<LittleEndian>(pd)?;             // pixel_deg lon
            cursor.write_i16::<LittleEndian>(0)?;              // base_elev
            cursor.write_u16::<LittleEndian>(stride as u16)?;
        }

        abt_bufs.push(MemAbt {
            filename: spec.filename.clone(),
            buf,
            size_px: spec.size_px,
            stride,
            ul_lat: spec.ul_lat,
            ul_lon: spec.ul_lon,
            pd,
        });
    }

    // 4. The x-lookup tables (pixel x → source column span) and the assembly
    //    grid both scale with the XYZ tile edge, which is not known until a
    //    tile has been decoded — see `TileSize`. They are built on the first
    //    strip that decodes anything and rebuilt only if the edge changes,
    //    which it can do at most once (a second change is a fatal mixed-size
    //    source).
    let mut tile_size = TileSize::default();
    let mut ts = 0usize;
    let mut gw = 0usize;
    let mut x_luts: Vec<Vec<(u32, u32)>> = Vec::new();
    let mut mini_grid: Vec<f32> = Vec::new();

    // 5. Build strip ranges.
    let strip_rows: u32 = 32;
    let mut strips: Vec<(u32, u32)> = Vec::new();
    {
        let mut cur = y0;
        while cur <= y1 {
            let end = (cur + strip_rows - 1).min(y1);
            strips.push((cur, end));
            cur = end + 1;
        }
    }

    let zoom = job.zoom;
    let stats = Arc::new(DownloadStats::new());

    // Report 0% immediately
    if let Some(cb) = &on_progress { cb(0, ftotal); }

    // ── WASM: batch-download the fetch rect via browser fetch ───
    // Bypasses reqwest; hands every URL to the browser in one JS call.
    // An empty fetch rect skips the network entirely (all tiles stay void).
    #[cfg(target_arch = "wasm32")]
    let mut tile_cache = if ftotal == 0 {
        std::collections::HashMap::new()
    } else {
        download_all_tiles_web(
            &job.url_template, zoom, fx0, fx1, fy0, fy1,
            conns.min(200),
            &stats, start, js_progress, js_fetch, dec,
        ).await
    };
    #[cfg(target_arch = "wasm32")]
    let _ = client; // browser fetch bypasses reqwest

    #[cfg(not(target_arch = "wasm32"))]
    let progress = Arc::new(AtomicUsize::new(0));
    #[cfg(not(target_arch = "wasm32"))]
    let semaphore = Arc::new(Semaphore::new(conns));

    // 6. Process strips — decode + assemble into .abt buffers.
    //
    // WASM: tiles already downloaded via download_all_tiles_web (browser fetch).
    //       Strip loop only decodes PNGs and assembles.
    // Native: downloads per-strip via reqwest (download_strip_raw), then decodes.

    #[cfg(target_arch = "wasm32")]
    let mut decoded_count: usize = 0;
    #[cfg(target_arch = "wasm32")]
    let mut last_decode_pct5: usize = 0;
    let mut sea = SeaStage::default();

    for (strip_idx, &(sy0, sy1)) in strips.iter().enumerate() {
        let sny = (sy1 - sy0 + 1) as usize;

        // ── Get raw tile data (fetch rect only; the rest stays void) ──
        let fsy0 = sy0.max(fy0);
        let fsy1 = sy1.min(fy1);

        #[cfg(target_arch = "wasm32")]
        let raw_results: Vec<(u32, u32, Result<RawTile>)> = if fsy0 > fsy1 {
            Vec::new()
        } else {
            (fsy0..=fsy1)
                .flat_map(|ty| (fx0..=fx1).map(move |tx| (tx, ty)))
                .map(|(tx, ty)| match tile_cache.remove(&(tx, ty)) {
                    Some(tile) => (tx, ty, Ok(tile)),
                    None => (tx, ty, Err(anyhow::anyhow!("download failed"))),
                })
                .collect()
        };

        #[cfg(not(target_arch = "wasm32"))]
        let raw_results: Vec<(u32, u32, Result<RawTile>)> = if fsy0 > fsy1 {
            Vec::new()
        } else {
            download_strip_raw(
                client, &job.url_template, zoom, fx0, fx1, fsy0, fsy1,
                conns, &progress, ftotal, &stats, start, &semaphore,
                on_progress,
            )
            .await
            .into_iter()
            .map(|(tx, ty, r)| (tx, ty, r.map(RawTile::Bytes)))
            .collect()
        };

        // Phase 2: Decode tiles sequentially, then classify decode errors.
        // A tile the browser path already repaired from a coarser zoom
        // arrives decoded and only needs placing.

        let mut results: Vec<DecodedTile> = Vec::with_capacity(raw_results.len());
        for (tx, ty, raw) in raw_results {
            match raw {
                Ok(RawTile::Decoded(grid, edge)) => {
                    results.push((tx, ty, Ok((grid, edge))));
                    #[cfg(target_arch = "wasm32")]
                    { decoded_count += 1; }
                }
                Ok(RawTile::Bytes(png_bytes)) => {
                    match decode_tile(&png_bytes, dec) {
                        Ok(tile) => {
                            results.push((tx, ty, Ok(tile)));

                            // Report decode progress every 5 % (phase 1).
                            #[cfg(target_arch = "wasm32")]
                            {
                                decoded_count += 1;
                                if let Some(f) = js_progress {
                                    let pct5 = if ftotal > 0 { decoded_count * 20 / ftotal } else { 0 };
                                    if pct5 > last_decode_pct5 || decoded_count == ftotal || decoded_count == 1 {
                                        last_decode_pct5 = pct5;
                                        let _ = f.call3(
                                            &wasm_bindgen::JsValue::NULL,
                                            &wasm_bindgen::JsValue::from(1u32),
                                            &wasm_bindgen::JsValue::from(decoded_count as u32),
                                            &wasm_bindgen::JsValue::from(ftotal as u32),
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            #[cfg(target_arch = "wasm32")]
                            { decoded_count += 1; }

                            let prev = stats.err_decode.fetch_add(1, Ordering::Relaxed);
                            // Undo ok_count credited during download
                            // (HTTP fetch succeeded, but PNG decode failed).
                            stats.ok_count.fetch_sub(1, Ordering::Relaxed);
                            if prev == 0 {
                                eprintln!(
                                    "[Download] first decode error: z={}/x={}/y={} — {:#}",
                                    zoom, tx, ty, e
                                );
                            }
                            results.push((tx, ty, Err(e)));
                        }
                    }
                }
                Err(e) => {
                    // Network error — already classified by download_strip_raw.
                    results.push((tx, ty, Err(e)));
                }
            }
        }

        let strip_ok = results.iter().filter(|(_, _, r)| r.is_ok()).count();
        let strip_total = results.len();
        let strip_err = strip_total - strip_ok;
        if strip_err > 0 {
            // Diagnostic: `AETHER_DIAG_FILE`, else stderr.
            crate::diag::err(&format!("[StripMem {}/{}] {} tiles: {} ok, {} FAILED",
                strip_idx + 1, strips.len(), strip_total, strip_ok, strip_err));
        }

        // The sea at 0 m, on source samples: once averaged into cells, a shore
        // cell would keep its share of the sea floor.
        if let Some(template) = &job.sea_pbf_template {
            let mut ids = sea.wanted(zoom, &results);
            for _ in 0..SEA_TILE_ATTEMPTS {
                if ids.is_empty() {
                    break;
                }
                let urls: Vec<String> = ids
                    .iter()
                    .map(|(z, x, y)| {
                        template
                            .replace("{z}", &z.to_string())
                            .replace("{x}", &x.to_string())
                            .replace("{y}", &y.to_string())
                    })
                    .collect();
                #[cfg(target_arch = "wasm32")]
                let bodies = fetch_bodies_web(&urls, js_fetch).await;
                #[cfg(not(target_arch = "wasm32"))]
                let bodies = fetch_bodies(client, &urls).await;
                ids = sea.read(ids, bodies);
            }
            sea.polys.extend(ids.into_iter().map(|id| (id, None)));
            sea.level(zoom, &mut results);
        }

        // Fix (or re-check) the tile edge, and size the grid to it. A source
        // that mixes tile sizes, or that served a tile this decoder refused on
        // its geometry, stops the run here rather than folding the assembly.
        let strip_ts = tile_size.adopt(&results)?;
        if strip_ts != ts {
            ts = strip_ts;
            gw = nx * ts;
            let gpx = (glr_lon - gul_lon) / gw as f64;
            x_luts = abt_bufs.iter().map(|abt| {
                x_span_table(abt.size_px as usize, abt.ul_lon, abt.pd, gul_lon, gpx, gw)
            }).collect();
            mini_grid = vec![NO_TILE_M; gw * ts];
        }

        // Group tiles by row within the strip.
        let mut tiles_by_row: Vec<Vec<(u32, &[f32])>> = vec![Vec::new(); sny];
        for (tx, ty, r) in &results {
            if let Ok((elev, _)) = r {
                tiles_by_row[(*ty - sy0) as usize].push((*tx, elev.as_slice()));
            }
        }

        // Process one tile-row at a time.
        for tr in 0..sny {
            let ty = sy0 + tr as u32;

            // Clear the mini-grid so failed tiles don't leak stale data from
            // previous tile-rows. The clear value is "no tile", not 0 m.
            mini_grid.fill(NO_TILE_M);

            // Fill mini-grid from downloaded tile data.
            for &(tx, elev) in &tiles_by_row[tr] {
                let col = (tx - x0) as usize * ts;
                for py in 0..ts {
                    let cw = ts.min(gw - col);
                    mini_grid[py * gw + col..py * gw + col + cw]
                        .copy_from_slice(&elev[py * ts..py * ts + cw]);
                }
            }

            let tr_top = ty2lat(ty, zoom);
            let tr_bot = ty2lat(ty + 1, zoom);
            let tr_spy = (tr_top - tr_bot) / ts as f64;

            // Sample output rows from the mini-grid into each abt buffer.
            for (sti, abt) in abt_bufs.iter_mut().enumerate() {
                let sz = abt.size_px as usize;
                let x_lut = &x_luts[sti];

                // Skip sub-tiles that don't overlap this tile-row.
                let spec_bot = abt.ul_lat - sz as f64 * abt.pd;
                if abt.ul_lat <= tr_bot || spec_bot >= tr_top {
                    continue;
                }

                for y in 0..sz {
                    let lat = abt.ul_lat - (y as f64 + 0.5) * abt.pd;
                    if lat > tr_top || lat <= tr_bot { continue; }
                    let (r0, r1) = tile_row_span(
                        (tr_top - (abt.ul_lat - y as f64 * abt.pd)) / tr_spy,
                        (tr_top - (abt.ul_lat - (y + 1) as f64 * abt.pd)) / tr_spy,
                        ts,
                    );

                    let buf_offset = 44 + y * abt.stride;

                    // Write i16 elevation values directly into the buffer.
                    for x in 0..sz {
                        let (c0, c1) = x_lut[x];
                        let val = avg_cell(
                            &mini_grid, gw, c0 as usize, c1 as usize, r0, r1,
                        );
                        let byte_off = buf_offset + x * 2;
                        abt.buf[byte_off..byte_off + 2]
                            .copy_from_slice(&val.to_le_bytes());
                    }
                    // Stride padding is already zeroed by `void_row_bytes`.
                }
            }
        }

        // Report assembly progress per strip (phase 2).
        #[cfg(target_arch = "wasm32")]
        if let Some(f) = js_progress {
            let _ = f.call3(
                &wasm_bindgen::JsValue::NULL,
                &wasm_bindgen::JsValue::from(2u32),
                &wasm_bindgen::JsValue::from((strip_idx + 1) as u32),
                &wasm_bindgen::JsValue::from(strips.len() as u32),
            );
        }
    }

    if !sea.polys.is_empty() {
        let (read, needed) = sea.read_of();
        eprintln!(
            "[DownloadMem] sea: {} sample(s) raised to 0 m, {read} of {needed} vector tile(s) read",
            sea.raised
        );
        #[cfg(target_arch = "wasm32")]
        if let Some(f) = js_progress {
            let _ = f.call3(
                &wasm_bindgen::JsValue::NULL,
                &wasm_bindgen::JsValue::from(3u32),
                &wasm_bindgen::JsValue::from(read as u32),
                &wasm_bindgen::JsValue::from(needed as u32),
            );
        }
    }

    // 7. Build result map.
    let mut result = std::collections::HashMap::with_capacity(abt_bufs.len());
    for abt in abt_bufs {
        result.insert(abt.filename, abt.buf);
    }

    let elapsed = start.elapsed().as_secs_f64();
    // The in-memory path never repairs a failed tile from parents (only the
    // file-based `download_strip` does), so it has no degraded tiles to report.
    #[cfg(not(target_arch = "wasm32"))]
    let retries = Retries::Counted(RAW_MAX_RETRIES);
    #[cfg(target_arch = "wasm32")]
    let retries = Retries::Browser(WEB_MAX_RETRIES);
    stats.log_summary(elapsed, retries, None);
    eprintln!("[DownloadMem] TOTAL: {:.1}s", elapsed);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wall_clock_set_back_during_a_run_counts_as_no_time() {
        assert_eq!(wall_elapsed(1_000.0, 2_500.0), std::time::Duration::from_millis(1_500));
        assert_eq!(wall_elapsed(61_000.0, 1_000.0), std::time::Duration::ZERO);
        assert_eq!(wall_elapsed(f64::NAN, 1_000.0), std::time::Duration::ZERO);
    }

    #[test]
    fn a_missing_output_opened_for_its_write_is_an_error_naming_it() {
        let missing = std::env::temp_dir().join("aether_no_such_dir_xyz/a.abt");
        let rows = vec![(0u32, vec![1i16; 4])];
        let err = with_output(None, &missing, "strip rows", |f| write_rows_at(f, &missing, 4, 256, &rows))
            .unwrap_err();
        assert!(format!("{err:#}").contains("aether_no_such_dir_xyz"), "{err:#}");
    }

    #[test]
    fn write_rows_at_writes_at_row_offset() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.abt");
        let f = File::create(&p).unwrap();
        write_rows_at(&f, &p, 4, 256, &[(2u32, vec![7i16; 4])]).unwrap();
        drop(f);
        let b = fs::read(&p).unwrap();
        assert_eq!(b.len(), 44 + 3 * 256);
        assert_eq!(&b[44 + 512..44 + 512 + 2], &7i16.to_ne_bytes());
        assert!(b[44 + 512 + 8..].iter().all(|&v| v == 0), "the stride's padding is zeros");
    }

    #[test]
    fn a_row_block_is_the_bytes_the_per_row_writes_made() {
        // The writer before changelog 39: seek to the first row, then each
        // row's samples and the stride's padding, through a BufWriter.
        fn per_row(path: &Path, size_px: usize, stride: usize, rows: &[(u32, Vec<i16>)]) {
            const PAD: [u8; 256] = [0u8; 256];
            let f = fs::OpenOptions::new().write(true).open(path).unwrap();
            let mut w = BufWriter::with_capacity(1 << 20, f);
            w.seek(SeekFrom::Start(44 + rows[0].0 as u64 * stride as u64)).unwrap();
            for (_, row) in rows {
                w.write_all(bytemuck::cast_slice(row)).unwrap();
                w.write_all(&PAD[..stride - size_px * 2]).unwrap();
            }
            w.flush().unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        // 5 px rows (10 bytes of 256) and 128 px rows (exactly one stride).
        for (sz, stride) in [(5usize, 256usize), (128, 256)] {
            let block = |y0: u32| -> Vec<(u32, Vec<i16>)> {
                (y0..y0 + 3).map(|y| (y, (0..sz).map(|x| (y as i16) * 1000 - x as i16).collect())).collect()
            };
            let (a, b) = (dir.path().join(format!("old{sz}")), dir.path().join(format!("new{sz}")));
            fs::write(&a, [0xAAu8; 44]).unwrap();
            fs::write(&b, [0xAAu8; 44]).unwrap();
            let f = fs::OpenOptions::new().write(true).open(&b).unwrap();
            for y0 in [3u32, 0, 6] {
                per_row(&a, sz, stride, &block(y0));
                write_rows_at(&f, &b, sz, stride, &block(y0)).unwrap();
            }
            drop(f);
            assert_eq!(fs::read(&a).unwrap(), fs::read(&b).unwrap(), "size_px {sz}");
        }
    }

    #[test]
    fn two_writers_write_rows_of_one_handle_at_once() {
        // Two assemblies may write different rows of one output at the same
        // time through its one handle: positional writes share no cursor.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shared.abt");
        let f = File::create(&p).unwrap();
        let (sz, stride, n) = (100usize, 256usize, 400u32);
        std::thread::scope(|s| {
            for parity in 0..2u32 {
                let (f, p) = (&f, &p);
                s.spawn(move || {
                    for y in (parity..n).step_by(2) {
                        write_rows_at(f, p, sz, stride, &[(y, vec![y as i16; sz])]).unwrap();
                    }
                });
            }
        });
        drop(f);
        let b = fs::read(&p).unwrap();
        assert_eq!(b.len(), 44 + n as usize * stride);
        for y in 0..n as usize {
            let row = &b[44 + y * stride..44 + (y + 1) * stride];
            assert!(row[..sz * 2].chunks_exact(2).all(|v| v == (y as i16).to_ne_bytes()), "row {y}");
            assert!(row[sz * 2..].iter().all(|&v| v == 0), "row {y} padding");
        }
    }

    #[test]
    fn a_strips_bytes_are_shared_over_its_rows_by_tile_count() {
        let shares = row_shares(10 * 4096, &[3, 0, 5, 2]);
        assert_eq!(shares, [3 * 4096, 0, 5 * 4096, 2 * 4096]);
        // Bytes that do not divide by the tile count: the last row takes the
        // remainder, and the shares still sum to exactly the bytes.
        let shares = row_shares(1001, &[1, 1, 1]);
        assert_eq!(shares, [333, 333, 335]);
        assert_eq!(row_shares(7, &[0, 0]), [0, 7], "no tiles: the last row holds it all");
        assert!(row_shares(7, &[]).is_empty());
        assert_eq!(row_shares(usize::MAX, &[2, 1]).iter().sum::<usize>(), usize::MAX, "no overflow");
    }

    #[test]
    fn a_strip_hands_back_exactly_what_it_took_row_by_row_or_when_dropped() {
        let held = Arc::new(AtomicUsize::new(0));
        // Assembled to the end: row by row, nothing left at the drop.
        let mut a = StripHold::new(&held, 1001, &[1, 1, 1]);
        let mut b = StripHold::new(&held, 500, &[2, 3]);
        assert_eq!(held.load(Ordering::Acquire), 1501);
        a.release_row(0);
        assert_eq!(held.load(Ordering::Acquire), 1501 - 333);
        a.release_row(0); // a second release of a row hands back nothing
        a.release_row(1);
        a.release_row(2);
        a.release_row(9); // no such row
        assert_eq!(held.load(Ordering::Acquire), 500);
        drop(a);
        assert_eq!(held.load(Ordering::Acquire), 500);
        // Failed part-way: the rows not reached go back at the drop.
        b.release_row(0);
        assert_eq!(held.load(Ordering::Acquire), 300);
        drop(b);
        assert_eq!(held.load(Ordering::Acquire), 0);
        // Never assembled at all.
        drop(StripHold::new(&held, 4096, &[4]));
        assert_eq!(held.load(Ordering::Acquire), 0);
    }

    #[test]
    fn outputs_are_held_open_only_where_they_fit_beside_the_connections() {
        assert!(hold_outputs_open(256, 100_000, None), "no such limit (Windows)");
        assert!(hold_outputs_open(256, 2169, Some(1 << 20)));
        assert!(hold_outputs_open(256, 416, Some(1024)), "608 + 416 exactly fits");
        assert!(!hold_outputs_open(256, 417, Some(1024)));
        assert!(!hold_outputs_open(2, 255, Some(100)), "the connections keep their descriptors");
        assert!(hold_outputs_open(2, 0, Some(100)));
    }

    // ── fetch_bounds / URL planning ────────────────────────────────────────

    fn job_json(fetch_bounds: Option<&str>) -> String {
        let fb = fetch_bounds.map_or(String::new(), |f| format!(r#""fetch_bounds": {f},"#));
        format!(
            r#"{{
                "url_template": "https://s3.amazonaws.com/elevation-tiles-prod/terrarium/{{z}}/{{x}}/{{y}}.png",
                "encoding": "terrarium",
                "output_dir": "/mem",
                {fb}
                "tiles": [{{
                    "filename": "tile_0_0.abt",
                    "ul_lat": 47.04, "ul_lon": 8.42,
                    "size_px": 2048, "resolution_m": 30.0
                }}],
                "zoom": 12
            }}"#
        )
    }

    #[test]
    fn fetch_bounds_is_optional_and_parses() {
        let plain: DownloadJob = serde_json::from_str(&job_json(None)).unwrap();
        assert!(plain.fetch_bounds.is_none());

        let with: DownloadJob = serde_json::from_str(&job_json(Some(
            r#"{"south": 46.86, "north": 47.04, "west": 8.42, "east": 8.68}"#,
        )))
        .unwrap();
        let fb = with.fetch_bounds.unwrap();
        assert_eq!(fb.north, 47.04);
        assert_eq!(fb.east, 8.68);
    }

    #[test]
    fn fetch_rect_without_bounds_is_the_full_grid_rect() {
        let job: DownloadJob = serde_json::from_str(&job_json(None)).unwrap();
        // Mirror run_download_mem's own bbox derivation for the single tile.
        let pd = 30.0 / 111_111.0;
        let sp = 2048.0 * pd;
        let (x0, x1) = (lon2tx(8.42, 12), lon2tx(8.42 + sp, 12));
        let (y0, y1) = (lat2ty(47.04, 12), lat2ty(47.04 - sp, 12));
        assert_eq!(job_fetch_rect(&job), Some((x0, x1, y0, y1)));
    }

    #[test]
    fn fetch_bounds_clamps_the_rect_and_disjoint_bounds_empty_it() {
        let job: DownloadJob = serde_json::from_str(&job_json(Some(
            r#"{"south": 46.86, "north": 47.04, "west": 8.42, "east": 8.68}"#,
        )))
        .unwrap();
        let (fx0, fx1, fy0, fy1) = job_fetch_rect(&job).unwrap();
        let clamped = ((fx1 - fx0 + 1) * (fy1 - fy0 + 1)) as usize;
        // The bbox needs a handful of z12 tiles; the 2048 px grid tile spans
        // 0.553 deg and would cover 70-80. The clamp must cut most of that.
        assert!(clamped >= 9 && clamped <= 25, "clamped = {clamped}");
        assert!(fx0 >= lon2tx(8.42, 12) && fy0 >= lat2ty(47.04, 12));

        let disjoint: DownloadJob = serde_json::from_str(&job_json(Some(
            r#"{"south": -10.0, "north": -9.0, "west": 100.0, "east": 101.0}"#,
        )))
        .unwrap();
        assert_eq!(job_fetch_rect(&disjoint), None);
    }

    #[test]
    fn planned_urls_are_stable_across_different_rectangles() {
        let tmpl = "https://s3.amazonaws.com/elevation-tiles-prod/terrarium/{z}/{x}/{y}.png";
        // The same tile must get the same URL regardless of which rectangle
        // (i.e. which run) it appears in — this is what lets the HTTP cache
        // and the prefetcher work across runs.
        let a = plan_tile_urls(tmpl, 12, 2143, 2150, 1440, 1449);
        let b = plan_tile_urls(tmpl, 12, 2145, 2146, 1442, 1443);
        for (tx, ty, url_b) in &b {
            let url_a = &a.iter().find(|(ax, ay, _)| ax == tx && ay == ty).unwrap().2;
            assert_eq!(url_a, url_b, "tile {tx}/{ty} changed hosts between runs");
        }
    }

    #[test]
    fn planned_urls_balance_hosts_like_round_robin() {
        let tmpl = "https://s3.amazonaws.com/elevation-tiles-prod/terrarium/{z}/{x}/{y}.png";
        let urls = plan_tile_urls(tmpl, 12, 2143, 2150, 1440, 1449); // 8 x 10 = 80
        assert_eq!(urls.len(), 80);
        let mut per_host = std::collections::HashMap::new();
        for (_, _, u) in &urls {
            let host = u.split('/').nth(2).unwrap().to_string();
            *per_host.entry(host).or_insert(0usize) += 1;
        }
        assert_eq!(per_host.len(), 6, "expected 6 shard hosts");
        // Round-robin ideal is 80/6 = 13.3; (x+y) % 6 stays within one row of it.
        assert!(per_host.values().all(|&n| n <= 22), "per-host: {per_host:?}");
        // Substitution sanity.
        assert!(urls[0].2.contains("/12/") && urls[0].2.ends_with(".png"));
    }

    #[test]
    fn non_s3_templates_stay_single_host() {
        let urls = plan_tile_urls("https://dem.example.org/t/{z}/{x}/{y}.png", 11, 5, 6, 7, 8);
        assert!(urls.iter().all(|(_, _, u)| u.starts_with("https://dem.example.org/")));
    }

    // ── Tile math ──────────────────────────────────────────────────────────

    #[test]
    fn tile_x_and_longitude_are_inverses() {
        assert_eq!(tx2lon(0, 0), -180.0);
        assert_eq!(tx2lon(1, 1), 0.0);
        assert_eq!(lon2tx(-180.0, 0), 0);
        assert_eq!(lon2tx(-180.0, 1), 0);
        assert_eq!(lon2tx(0.0, 1), 1);
        assert_eq!(lon2tx(179.999, 1), 1);

        for z in 0..=14u32 {
            for x in [0u32, 1, 3, (1u32 << z) - 1] {
                // A point just inside the tile must land back on it.
                let lon = tx2lon(x, z) + (tx2lon(x + 1, z) - tx2lon(x, z)) * 0.5;
                assert_eq!(lon2tx(lon, z), x, "z={z} x={x}");
            }
        }
    }

    #[test]
    fn tile_y_and_latitude_are_inverses() {
        // The Web-Mercator cutoff, and the equator at the middle row.
        assert!((ty2lat(0, 0) - 85.051_128_779_806_6).abs() < 1e-9);
        assert!(ty2lat(1, 1).abs() < 1e-12);

        for z in 0..=14u32 {
            for y in [0u32, 1, 3, (1u32 << z) - 1] {
                let lat = (ty2lat(y, z) + ty2lat(y + 1, z)) * 0.5;
                assert_eq!(lat2ty(lat, z), y, "z={z} y={y}");
            }
        }
    }

    #[test]
    fn latitude_decreases_as_tile_y_increases() {
        let z = 5u32;
        let mut prev = f64::MAX;
        for y in 0..(1u32 << z) {
            let lat = ty2lat(y, z);
            assert!(lat < prev, "y={y} is not south of y={}", y.saturating_sub(1));
            prev = lat;
        }
    }

    #[test]
    fn out_of_range_coordinates_clamp_to_zero_rather_than_wrapping() {
        // `.max(0.0) as u32` — a negative index would otherwise wrap to ~4e9.
        assert_eq!(lon2tx(-181.0, 4), 0);
        assert_eq!(lat2ty(89.0, 4), 0);
    }

    // ── Terrain PNG decoding ───────────────────────────────────────────────

    #[test]
    fn the_terrarium_and_mapbox_decoders_match_their_specs() {
        // Terrarium: (r*256 + g + b/256) - 32768.
        assert_eq!(dec_terrarium(128, 0, 0), 0.0);
        assert_eq!(dec_terrarium(0, 0, 0), -32768.0);
        assert_eq!(dec_terrarium(128, 100, 128), 100.5);
        // Mapbox: -10000 + (r*65536 + g*256 + b) * 0.1.
        assert!((dec_mapbox(0, 0, 0) - -10000.0).abs() < 1e-3);
        assert!((dec_mapbox(1, 134, 160) - 0.0).abs() < 1e-2, "100000 * 0.1 - 10000 = 0 m");
        assert!((dec_mapbox(1, 173, 176) - 1000.0).abs() < 1e-2);
    }

    /// A `w`x`h` Terrarium PNG of uniform 100 m terrain (RGB 128,100,0).
    #[cfg(test)]
    fn terrarium_png(w: u32, h: u32, depth: png::BitDepth) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(depth);
            let mut wr = enc.write_header().unwrap();
            let n = (w * h) as usize * 3 * if depth == png::BitDepth::Sixteen { 2 } else { 1 };
            let px: Vec<u8> = if depth == png::BitDepth::Sixteen {
                [0u8, 128, 0, 100, 0, 0].iter().copied().cycle().take(n).collect()
            } else {
                [128u8, 100, 0].iter().copied().cycle().take(n).collect()
            };
            wr.write_image_data(&px).unwrap();
        }
        out
    }

    #[test]
    fn the_decoder_reports_the_tile_edge_it_actually_read() {
        // MapTiler's terrain-rgb serves 512 px (@2x); Terrarium serves 256.
        // Assuming either is how a 512 px tile got folded in half.
        for edge in [256u32, 512] {
            let (grid, ts) =
                decode_tile(&terrarium_png(edge, edge, png::BitDepth::Eight), dec_terrarium)
                    .unwrap();
            assert_eq!(ts, edge as usize);
            assert_eq!(grid.len(), (edge * edge) as usize);
            assert_eq!(grid[0], 100.0);
        }
    }

    /// A `w`x`h` lossless-WebP (`VP8L`) Terrarium tile of uniform 100 m
    /// terrain — the format Mapterhorn serves.
    #[cfg(test)]
    fn terrarium_webp(w: u32, h: u32) -> Vec<u8> {
        let px: Vec<u8> =
            [128u8, 100, 0].iter().copied().cycle().take((w * h * 3) as usize).collect();
        let mut out = Vec::new();
        image_webp::WebPEncoder::new(&mut out)
            .encode(&px, w, h, image_webp::ColorType::Rgb8)
            .unwrap();
        out
    }

    #[test]
    fn a_webp_tile_decodes_exactly_like_a_png_one() {
        // Mapterhorn serves 512 px lossless WebP under the Terrarium encoding.
        // The format is sniffed from the bytes, so the job carries no format
        // field and the same job runs against either source.
        for edge in [256u32, 512] {
            let (grid, ts) = decode_tile(&terrarium_webp(edge, edge), dec_terrarium).unwrap();
            assert_eq!(ts, edge as usize);
            assert_eq!(grid.len(), (edge * edge) as usize);
            assert_eq!(grid[0], 100.0);
            assert_eq!(grid[grid.len() - 1], 100.0);
        }
        // The geometry rule is the same in both arms.
        let e = decode_tile(&terrarium_webp(256, 128), dec_terrarium).unwrap_err().to_string();
        assert!(e.contains("256x128"), "the dimensions must be named; got {e:?}");
        assert!(e.contains(TILE_GEOMETRY_ERR), "must be classed as geometry; got {e:?}");
        // Garbage with a RIFF/WEBP header is a decode error, never a panic.
        let e = decode_tile(b"RIFF\0\0\0\0WEBPjunk", dec_terrarium).unwrap_err().to_string();
        assert!(e.contains("decode"), "must be classed as decode; got {e:?}");
    }

    #[test]
    fn a_tile_the_assembly_cannot_place_is_refused_naming_what_arrived() {
        // No square grid to fold into: refuse rather than guess a stride.
        let e = decode_tile(&terrarium_png(256, 128, png::BitDepth::Eight), dec_terrarium)
            .unwrap_err().to_string();
        assert!(e.contains("256x128"), "the dimensions must be named; got {e:?}");
        assert!(e.contains(TILE_GEOMETRY_ERR), "must be classed as geometry; got {e:?}");

        // 16 bits per channel puts two bytes where this decoder reads one.
        let e = decode_tile(&terrarium_png(256, 256, png::BitDepth::Sixteen), dec_terrarium)
            .unwrap_err().to_string();
        assert!(e.contains("16-bit"), "the depth must be named; got {e:?}");
        assert!(e.contains(TILE_GEOMETRY_ERR), "must be classed as geometry; got {e:?}");
    }

    #[test]
    fn a_child_cut_from_its_ancestor_repeats_the_right_quadrant() {
        // A 4 px ancestor numbered 0..16 row-major; the child one zoom finer
        // at (x=3, y=3) is the south-east quadrant of parent (1, 1) — cols
        // 2..4, rows 2..4 — each sample doubled. Three zooms up, child
        // (x=5, y=0) of ancestor (0, 0) maps to column 2 of row 0, every
        // sample ×8. Voids stay void.
        let anc: Vec<f32> = (0..16).map(|i| i as f32).collect();
        let c = upsample_from_ancestor(&anc, 4, 1, 3, 3);
        assert_eq!(&c[0..4], &[10.0, 10.0, 11.0, 11.0]);
        assert_eq!(&c[12..16], &[14.0, 14.0, 15.0, 15.0]);
        let c = upsample_from_ancestor(&anc, 4, 3, 5, 0);
        assert!(c.iter().all(|&v| v == 2.0), "{c:?}");
        let mut holed = anc.clone();
        holed[10] = -32768.0;
        let c = upsample_from_ancestor(&holed, 4, 1, 3, 3);
        assert_eq!(c[0], NO_TILE_M);
        assert_eq!(c[2], 11.0);
        // An ancestor of the wrong size cannot be addressed: all void.
        assert!(upsample_from_ancestor(&anc[..12], 4, 1, 3, 3).iter().all(|&v| v == NO_TILE_M));
    }

    #[test]
    fn the_run_takes_its_tile_size_from_the_first_tile_and_holds_it() {
        let ok = |edge: usize| (0u32, 0u32, Ok((vec![0.0f32; 1], edge)));

        let mut ts = TileSize::default();
        assert_eq!(ts.adopt(&[]).unwrap(), DEFAULT_TILE_PX, "nothing decoded yet");
        assert_eq!(ts.adopt(&[ok(512)]).unwrap(), 512);
        assert_eq!(ts.adopt(&[]).unwrap(), 512, "the edge holds across strips");

        // One service, one stride: a second size is a server bug, not a grid
        // to guess at, and half the tiles would fold whichever way we guessed.
        let e = ts.adopt(&[ok(256)]).unwrap_err().to_string();
        assert!(e.contains("mix tile sizes"), "got {e:?}");
        assert!(e.contains("256x256") && e.contains("512x512"), "both sizes named; got {e:?}");

        // A geometry refusal condemns the run, not just the tile that carried it.
        let mut ts = TileSize::default();
        let bad = vec![(3u32, 4u32, Err(anyhow::anyhow!(
            "{TILE_GEOMETRY_ERR}: tile is 256x128 px; XYZ tiles must be square")))];
        let e = ts.adopt(&bad).unwrap_err().to_string();
        assert!(e.contains("256x128") && e.contains("x=3") && e.contains("y=4"), "got {e:?}");

        // An ordinary lost tile is not: sparse 404s are normal at coverage edges.
        let mut ts = TileSize::default();
        let lost = vec![(0u32, 0u32, Err(anyhow::anyhow!("HTTP 404")))];
        assert_eq!(ts.adopt(&lost).unwrap(), DEFAULT_TILE_PX);
    }

    #[test]
    fn a_void_row_carries_the_sentinel_and_leaves_the_padding_alone() {
        let row = void_row_bytes(6, 256);
        assert_eq!(row.len(), 256);
        for x in 0..6 {
            assert_eq!(i16::from_le_bytes([row[x * 2], row[x * 2 + 1]]), VOID_ELEV);
        }
        assert!(row[12..].iter().all(|&b| b == 0), "stride slack is not pixel data");
    }

    #[test]
    fn the_tail_no_tile_row_covered_is_void_and_counted_as_such() {
        // A 6-row file whose assembly wrote rows 0..2 (one void sample in
        // each): the fill brings it to full length with void rows and says
        // how many — the rows a `[Tile] … voids=` count takes as all void
        // (changelog 46). A full file is left alone.
        let (sz, stride) = (6usize, 256usize);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.abt");
        let file = AbtWriter::create(&path, sz as u32, 47.0, 8.0, 1e-4).unwrap().into_file().unwrap();
        let rows: Vec<(u32, Vec<i16>)> = (0..2).map(|y| (y, vec![100 + y as i16, VOID_ELEV, 7, 8, 9, 10])).collect();
        write_rows_at(&file, &path, sz, stride, &rows).unwrap();

        assert_eq!(fill_tail_with_void(&file, sz, stride).unwrap(), 4);
        let buf = fs::read(&path).unwrap();
        assert_eq!(buf.len(), 44 + stride * sz);
        let samples: Vec<i16> = (0..sz)
            .flat_map(|y| (0..sz).map(move |x| 44 + y * stride + x * 2))
            .map(|o| i16::from_le_bytes([buf[o], buf[o + 1]]))
            .collect();
        let voids = samples.iter().filter(|&&v| v <= VOID_FLOOR).count() as u64;
        assert_eq!(voids, 2 + 4 * sz as u64, "the file holds what the count says");
        assert!(samples[2 * sz..].iter().all(|&v| v == VOID_ELEV));
        assert_eq!(samples[..2 * sz].iter().filter(|&&v| v <= VOID_FLOOR).count(), 2);
        assert_eq!(fill_tail_with_void(&file, sz, stride).unwrap(), 0, "a full file gets no tail");
        assert_eq!(fs::read(&path).unwrap(), buf);
    }

    #[test]
    fn a_blank_terrarium_tile_decodes_below_the_nodata_floor() {
        // The void backfill keys off this: RGB 0,0,0 is -32768 m, not ground.
        assert!(dec_terrarium(0, 0, 0) <= NODATA_M);
        assert!(dec_terrarium(128, 0, 0) > NODATA_M);
    }

    // ── Assembly resampling ────────────────────────────────────────────────

    #[test]
    fn a_cell_owns_the_samples_whose_centres_fall_inside_it() {
        // Two source samples per output cell.
        assert_eq!(grid_span(0.0, 2.0, 8), (0, 2));
        assert_eq!(grid_span(2.0, 4.0, 8), (2, 4));

        // The ratio the downloader actually produces (a zoom slightly finer
        // than the target) is not an integer. The spans must still tile the
        // source: every sample counted once, none skipped — which is exactly
        // what the nearest-neighbour lookup did not do.
        let mut next = 0;
        for x in 0..7usize {
            let (a, b) = grid_span(x as f64 * 1.14, (x + 1) as f64 * 1.14, 8);
            assert_eq!(a, next, "gap or overlap at cell {x}");
            assert!(b > a, "cell {x} came out empty");
            next = b;
        }
    }

    #[test]
    fn an_output_cell_finer_than_the_source_takes_the_sample_it_sits_in() {
        // Ratio 0.5 — nothing to average, so both cells inside sample 0 take
        // sample 0 rather than dividing by zero.
        assert_eq!(grid_span(0.0, 0.5, 4), (0, 1));
        assert_eq!(grid_span(0.5, 1.0, 4), (0, 1));
        assert_eq!(grid_span(1.0, 1.5, 4), (1, 2));
        // Off the grid entirely: empty, which `avg_cell` writes as the void
        // sentinel — what a tile that failed to download already produces.
        assert_eq!(grid_span(-4.0, -3.5, 4), (0, 0));
        assert_eq!(grid_span(9.0, 9.5, 4), (0, 0));
    }

    #[test]
    fn an_output_row_is_clipped_to_the_tile_row_held_in_memory() {
        // Assembly only ever has one tile-row of the grid, so a footprint
        // reaching past it is clipped — but never to nothing. The tile edge is
        // whatever the source served, so the clip has to follow it: a 512 px
        // `@2x` tile-row holds 512 rows, not 255.
        for ts in [256usize, 512] {
            let e = ts as f64;
            for (lo, hi) in [(0.0, 1.2), (e / 2.0 - 0.6, e / 2.0 + 0.6),
                             (e - 1.5, e + 0.5), (e - 0.4, e + 0.4)] {
                let (a, b) = tile_row_span(lo, hi, ts);
                assert!(a < b && b <= ts, "ts={ts} {lo}..{hi} gave {a}..{b}");
            }
        }
    }

    #[test]
    fn the_column_table_covers_the_grid_without_gaps() {
        // 8 grid samples under 4 output columns of the same total width.
        let spans = x_span_table(4, 0.0, 2.0, 0.0, 1.0, 8);
        assert_eq!(spans, vec![(0, 2), (2, 4), (4, 6), (6, 8)]);
    }

    #[test]
    fn avg_cell_averages_its_footprint_and_leaves_one_sample_alone() {
        let grid = vec![
            100.0f32, 200.0, 0.0, 0.0, //
            300.0, 400.0, 0.0, 0.0, //
            0.0, 0.0, 0.0, 0.0, //
            0.0, 0.0, 0.0, 0.0,
        ];
        // 2x2: mean 250 m = 500 half-metres.
        assert_eq!(avg_cell(&grid, 4, 0, 2, 0, 2), 500);
        // One sample: the value the point sample wrote, unchanged.
        assert_eq!(avg_cell(&grid, 4, 1, 2, 0, 1), 400);
        // A footprint off the grid is a hole, not sea level: 0 m is a valid
        // elevation and would pass fabricated ocean off as surveyed ground.
        assert_eq!(avg_cell(&grid, 4, 0, 0, 0, 1), VOID_ELEV);
    }

    #[test]
    fn a_cell_no_tile_covered_is_void_and_never_drags_a_neighbour_down() {
        // What the assembly grid holds where a tile 404'd.
        let grid = vec![NO_TILE_M; 4];
        assert_eq!(avg_cell(&grid, 2, 0, 2, 0, 2), VOID_ELEV, "averaged");
        assert_eq!(avg_cell(&grid, 2, 0, 1, 0, 1), VOID_ELEV, "single sample");

        // Half a footprint missing: the half that arrived is the answer, and
        // the missing half is excluded rather than averaged in.
        let edge = vec![1000.0f32, NO_TILE_M, 1000.0, NO_TILE_M];
        assert_eq!(avg_cell(&edge, 2, 0, 2, 0, 2), 2000);
    }

    #[test]
    fn a_terrarium_void_is_not_averaged_into_the_terrain_beside_it() {
        // A blank Terrarium pixel the parent backfill could not repair is
        // -32768 m. Averaging it in would put this 1000 m cell at 235 m.
        let grid = vec![1000.0f32, -32768.0, 1000.0, 1000.0];
        assert_eq!(avg_cell(&grid, 2, 0, 2, 0, 2), 2000);

        // Nothing but voids: the cell is a hole. It is not invented ground,
        // and it is not the raw -32768 m pit passed through either — that
        // number is a Terrarium encoding artefact, and `.abt` has one
        // convention for "no terrain here".
        let all_void = vec![-32768.0f32; 4];
        assert_eq!(avg_cell(&all_void, 2, 0, 2, 0, 2), VOID_ELEV);
        assert_eq!(avg_cell(&all_void, 2, 0, 1, 0, 1), VOID_ELEV, "single sample");
    }

    // ── .abt writer ────────────────────────────────────────────────────────

    #[test]
    fn the_abt_writer_emits_the_44_byte_header_from_the_contract() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.abt");
        let (size, ul_lat, ul_lon, pd) = (300u32, 47.25, 8.5, 9.0e-5);

        AbtWriter::create(&path, size, ul_lat, ul_lon, pd).unwrap().finish().unwrap();

        let b = fs::read(&path).unwrap();
        assert_eq!(b.len(), 44, "the header is written up front, rows follow");
        assert_eq!(&b[0..4], b"AETH");
        assert_eq!(u16::from_le_bytes([b[4], b[5]]), 1);
        assert_eq!(u16::from_le_bytes([b[6], b[7]]), size as u16);
        assert_eq!(f64::from_le_bytes(b[8..16].try_into().unwrap()), ul_lat);
        assert_eq!(f64::from_le_bytes(b[16..24].try_into().unwrap()), ul_lon);
        assert_eq!(f64::from_le_bytes(b[24..32].try_into().unwrap()), pd);
        assert_eq!(f64::from_le_bytes(b[32..40].try_into().unwrap()), pd);
        assert_eq!(i16::from_le_bytes([b[40], b[41]]), 0);
        // 300*2 = 600 bytes/row, aligned up to 768.
        assert_eq!(u16::from_le_bytes([b[42], b[43]]), 768);
    }

    #[test]
    fn written_rows_land_where_the_reader_looks_for_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.abt");
        let size = 6u32;
        let mut w = AbtWriter::create(&path, size, 47.0, 8.0, 1e-4).unwrap();
        for y in 0..size {
            let row: Vec<i16> = (0..size).map(|x| (y * 100 + x) as i16).collect();
            w.write_row(y, &row).unwrap();
        }
        w.finish().unwrap();

        // Read it back through the same addressing the engine and the building
        // post-pass use: 44 + row * row_stride + col * 2.
        let mut buf = fs::read(&path).unwrap();
        let stride = u16::from_le_bytes([buf[42], buf[43]]) as usize;
        assert_eq!(stride, 256, "6*2 = 12 bytes, aligned up to 256");
        assert_eq!(buf.len(), 44 + stride * size as usize);
        let mut grid = crate::buildings::AbtGrid { buf: &mut buf, size, stride };
        use crate::buildings::ElevGrid;
        for y in 0..size {
            for x in 0..size {
                assert_eq!(grid.get(x, y), Some((y * 100 + x) as i16), "({x},{y})");
            }
        }
    }

    #[test]
    fn the_abt_size_estimate_matches_what_the_writer_produces() {
        let dir = tempfile::tempdir().unwrap();
        let spec = SubTileSpec {
            filename: "t.abt".into(),
            ul_lat: 47.0,
            ul_lon: 8.0,
            size_px: 100,
            resolution_m: 10.0,
        };
        let path = dir.path().join(&spec.filename);
        let mut w = AbtWriter::create(&path, spec.size_px, spec.ul_lat, spec.ul_lon, 1e-4).unwrap();
        let row = vec![0i16; spec.size_px as usize];
        for y in 0..spec.size_px {
            w.write_row(y, &row).unwrap();
        }
        w.finish().unwrap();

        assert_eq!(
            estimate_abt_bytes(std::slice::from_ref(&spec)),
            fs::metadata(&path).unwrap().len()
        );
    }

    // ── Buildings post-pass ────────────────────────────────────────────────

    #[test]
    fn the_buildings_post_pass_raises_roofs_on_finished_abt_tiles() {
        use crate::buildings::tests::synthetic_building_tile;

        let (z, x, y) = (14u32, 8531u32, 5752u32);
        let dir = tempfile::tempdir().unwrap();
        let pbf_dir = dir.path().join("pbf");
        fs::create_dir(&pbf_dir).unwrap();
        fs::write(pbf_dir.join(format!("{z}_{x}_{y}.pbf")), synthetic_building_tile()).unwrap();

        // One .abt covering exactly that vector tile, on flat 200 m terrain.
        let size = 128u32;
        let (ul_lon, ul_lat) = (tx2lon(x, z), ty2lat(y, z));
        let pd = (tx2lon(x + 1, z) - ul_lon) / size as f64;
        let spec = SubTileSpec {
            filename: "t.abt".into(),
            ul_lat,
            ul_lon,
            size_px: size,
            resolution_m: pd * 111_111.0,
        };
        let path = dir.path().join(&spec.filename);
        let mut w = AbtWriter::create(&path, size, ul_lat, ul_lon, pd).unwrap();
        for row in 0..size {
            w.write_row(row, &vec![400i16; size as usize]).unwrap();
        }
        w.finish().unwrap();

        // No void on that terrain, and the burn makes none.
        let mut voids = [0u64];
        let source = crate::buildings::PbfSource::Dir(pbf_dir.clone());
        apply_buildings_post_pass(&source, &[(spec, path.clone())], &mut voids).unwrap();
        assert_eq!(voids, [0]);

        // 200 m ground + a 12 m render_height = 212 m = 424 half-metres.
        let buf = fs::read(&path).unwrap();
        let stride = u16::from_le_bytes([buf[42], buf[43]]) as usize;
        let mut raised = 0usize;
        for row in 0..size as usize {
            for col in 0..size as usize {
                let o = 44 + row * stride + col * 2;
                match i16::from_le_bytes([buf[o], buf[o + 1]]) {
                    400 => {}
                    424 => raised += 1,
                    v => panic!("unexpected elevation {v} at ({col},{row})"),
                }
            }
        }
        assert!(raised > 0, "the building must have been drawn");
    }

    #[test]
    fn the_buildings_post_pass_refuses_a_mixed_zoom_directory() {
        use crate::buildings::tests::synthetic_building_tile;

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("14_8531_5752.pbf"), synthetic_building_tile()).unwrap();
        fs::write(dir.path().join("15_17062_11504.pbf"), synthetic_building_tile()).unwrap();

        let source = crate::buildings::PbfSource::Dir(dir.path().to_path_buf());
        let err = apply_buildings_post_pass(&source, &[], &mut []).unwrap_err().to_string();
        assert!(err.contains("buildings_pbf_dir mixes zoom levels"), "got {err:?}");
    }

    // ── Download failure threshold ─────────────────────────────────────────

    #[test]
    fn a_near_total_fetch_failure_fails_the_run() {
        // The case this exists for: the network died, the key expired, or the
        // source serves bytes the decoder cannot read — the counts here are
        // fatal_errors(), which 404s never enter.
        assert!(fetch_failure_is_fatal(1369, 1369));
        assert!(fetch_failure_is_fatal(1000, 1369));
        assert!(fetch_failure_is_fatal(1, 1),
                "a one-tile job whose one fetch genuinely failed");
    }

    #[test]
    fn no_data_404s_are_counted_apart_and_never_make_a_run_fatal() {
        // A 30 m run over the local Terrain-RGB fixture's edge: ~90% of the
        // requested tiles are outside the Bern box and answer 404. That is
        // the service saying "no data here", the pixels are written as void
        // (0 m sea level once the consumer fills voids) — and the run must
        // SUCCEED, however large the 404 share is.
        let s = DownloadStats::new();
        s.ok_count.fetch_add(6, Ordering::Relaxed);
        s.err_http_404.fetch_add(43, Ordering::Relaxed);
        assert_eq!(s.no_data_count(), 43);
        assert_eq!(s.fatal_errors(), 0);
        assert_eq!(s.total_tiles(), 49, "404s still count as attempted tiles");
        assert!(!fetch_failure_is_fatal(s.fatal_errors(), s.total_tiles()));

        // Even 100% 404 — a run entirely outside a bounded source — succeeds:
        // the output is all void, the summary says so loudly, and the caller
        // turns it into flat sea plus a warning, not into a network diagnosis.
        let s = DownloadStats::new();
        s.err_http_404.fetch_add(49, Ordering::Relaxed);
        assert_eq!(s.fatal_errors(), 0);
        assert!(!fetch_failure_is_fatal(s.fatal_errors(), s.total_tiles()));

        // But real failures alongside the 404s keep their own majority rule:
        // 43 no-data + 5 timeouts in 54 attempts is fine (5*2 <= 54) …
        let s = DownloadStats::new();
        s.ok_count.fetch_add(6, Ordering::Relaxed);
        s.err_http_404.fetch_add(43, Ordering::Relaxed);
        s.err_timeout.fetch_add(5, Ordering::Relaxed);
        assert_eq!(s.fatal_errors(), 5);
        assert!(!fetch_failure_is_fatal(s.fatal_errors(), s.total_tiles()));

        // … while a majority of 403s (an expired key) stays fatal: that data
        // exists and could not be fetched, and flat sea must not paper it over.
        let s = DownloadStats::new();
        s.ok_count.fetch_add(1, Ordering::Relaxed);
        s.err_http_4xx.fetch_add(3, Ordering::Relaxed);
        assert_eq!(s.fatal_errors(), 3);
        assert!(fetch_failure_is_fatal(s.fatal_errors(), s.total_tiles()));
    }

    #[test]
    fn the_error_breakdown_names_only_the_classes_that_occurred() {
        let s = DownloadStats::new();
        assert_eq!(s.error_breakdown(), "none");

        // The MapTiler Terrain-RGB v2 case: WebP into a PNG decoder. Reported
        // as a decode fault, never as a network one.
        s.err_decode.fetch_add(3, Ordering::Relaxed);
        assert_eq!(s.error_breakdown(), "decode=3");

        s.err_connect.fetch_add(1, Ordering::Relaxed);
        s.err_http_4xx.fetch_add(2, Ordering::Relaxed);
        assert_eq!(s.error_breakdown(), "connect=1, HTTP_4xx=2, decode=3");

        // 404s appear under their own label — they are no-data, not failure,
        // and folding them into HTTP_4xx would make an off-coverage run read
        // like a broken service.
        s.err_http_404.fetch_add(7, Ordering::Relaxed);
        assert_eq!(s.error_breakdown(),
                   "connect=1, HTTP_404_no_data=7, HTTP_4xx=2, decode=3");
    }

    // ── Failed-run cleanup ─────────────────────────────────────────────────

    #[test]
    fn the_cleanup_guard_removes_what_a_failed_run_created() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.abt"), dir.path().join("b.abt"));
        for p in [&a, &b] { fs::write(p, b"AETH").unwrap(); }

        {
            let mut g = AbtCleanup::default();
            g.track(a.clone());
            g.track(b.clone());
        } // dropped without keep(): every exit path, not just the fatal branch

        assert!(!a.exists() && !b.exists(), "a refused run must cache nothing reusable");
    }

    #[test]
    fn the_cleanup_guard_leaves_a_successful_run_alone() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.abt");
        fs::write(&a, b"AETH").unwrap();

        let mut g = AbtCleanup::default();
        g.track(a.clone());
        g.keep();

        assert!(a.exists(), "a run that reached keep() owns its output");
    }

    #[test]
    fn sparse_transport_failures_do_not_fail_the_run() {
        // A few dropped connections under load are normal; the majority rule
        // only condemns a run that mostly failed to fetch data that exists.
        assert!(!fetch_failure_is_fatal(0, 1369));
        assert!(!fetch_failure_is_fatal(1, 1369));
        assert!(!fetch_failure_is_fatal(137, 1369), "10% lost is still terrain");
        assert!(!fetch_failure_is_fatal(684, 1369), "exactly half is not a majority");
        assert!(fetch_failure_is_fatal(685, 1369), "one past half is");
        // Nothing attempted is not a failure — an empty job is caught elsewhere.
        assert!(!fetch_failure_is_fatal(0, 0));
    }

    // ── Degraded tiles, parent-fill deadline, disk lookup (changelog 24) ──

    #[test]
    fn a_fetch_failure_is_classified_once_for_tallies_and_reason() {
        let c = |m: &str| FetchFailure::classify(m);
        assert_eq!(c("HTTP 503"), FetchFailure::Http(503));
        assert_eq!(c("HTTP 404"), FetchFailure::Http(404));
        assert_eq!(c("error sending request: operation timed out"), FetchFailure::Timeout);
        assert_eq!(c("error trying to connect: tcp connect error"), FetchFailure::Connect);
        assert_eq!(c("Invalid PNG signature"), FetchFailure::Decode);
        assert_eq!(c("something else"), FetchFailure::Other);
        assert_eq!(c("HTTP garbage"), FetchFailure::Other);
        assert_eq!(c("HTTP 429").reason(), "http_429");
        assert_eq!(FetchFailure::Timeout.reason(), "timeout");
        assert_eq!(FetchFailure::Connect.reason(), "connect");
        assert_eq!(FetchFailure::Decode.reason(), "decode");
        assert_eq!(FetchFailure::Other.reason(), "other");

        // The tally the classifier feeds is the one the [Stats] ERRORS line prints.
        let s = DownloadStats::new();
        for m in ["HTTP 503", "HTTP 429", "HTTP 403", "HTTP 404", "HTTP 302",
                  "operation timed out", "tcp connect error", "Invalid PNG", "?"] {
            s.record_failure(FetchFailure::classify(m), 14, 1, 2, m);
        }
        assert_eq!(s.error_breakdown(),
            "timeout=1, connect=1, HTTP_429_rate_limited=1, HTTP_404_no_data=1, \
             HTTP_4xx=1, HTTP_5xx=1, decode=1, other=2");
    }

    #[test]
    fn the_degraded_line_has_the_frozen_shape() {
        assert_eq!(
            degraded_line(14, 8646, 5700, FetchFailure::Timeout, 13),
            "[Degraded] z=14 x=8646 y=5700 reason=timeout filled_from=z13"
        );
        assert_eq!(
            degraded_line(14, 1, 2, FetchFailure::Http(503), 11),
            "[Degraded] z=14 x=1 y=2 reason=http_503 filled_from=z11"
        );
    }

    #[test]
    fn degraded_tiles_are_failures_but_never_fatal_and_never_ok() {
        let s = DownloadStats::new();
        s.ok_count.fetch_add(1, Ordering::Relaxed);
        for x in 0..3 {
            s.record_failure(FetchFailure::Timeout, 14, x, 0, "timed out");
            assert!(s.note_degraded(14, x, 0, FetchFailure::Timeout, 13).is_some());
        }
        assert_eq!(s.total_tiles(), 4);
        assert_eq!(s.total_errors(), 3, "tallied in their class");
        assert_eq!(s.fatal_errors(), 0, "a coarse patch is not a lost tile");
        assert!(!fetch_failure_is_fatal(s.fatal_errors(), s.total_tiles()));
        assert_eq!(s.degraded_summary_lines(), vec![
            "[Stats] DEGRADED: 3 of 4 source tile(s) filled from coarser zooms after a \
             failed fetch".to_string(),
        ]);
        assert!(DownloadStats::new().degraded_summary_lines().is_empty(),
                "the line appears only when something degraded");
    }

    #[test]
    fn degraded_lines_stop_at_the_cap_and_the_summary_counts_the_rest() {
        let s = DownloadStats::new();
        s.degraded.store(DEGRADED_LIST_CAP - 1, Ordering::Relaxed);
        assert!(s.note_degraded(14, 0, 0, FetchFailure::Other, 13).is_some(), "the last listed");
        assert!(s.note_degraded(14, 1, 0, FetchFailure::Other, 13).is_none());
        assert!(s.note_degraded(14, 2, 0, FetchFailure::Other, 13).is_none());
        s.ok_count.fetch_add(DEGRADED_LIST_CAP + 2, Ordering::Relaxed);
        let lines = s.degraded_summary_lines();
        assert_eq!(lines[0], "[Degraded] … 2 more not listed");
        assert!(lines[1].starts_with(&format!("[Stats] DEGRADED: {} of ", DEGRADED_LIST_CAP + 2)));
    }

    // ── Transport: retry classification, idle timeout, connection gate ──

    /// What [`transport_server`] does with one request.
    #[derive(Clone)]
    enum Act {
        /// Close the socket without answering (hyper: "connection closed
        /// before message completed").
        Close,
        /// Accept, read the request, answer nothing for this long.
        StallHead(u64),
        /// 200 with `len` bytes, `chunk` bytes every `every_ms`, optionally
        /// pausing `pause_ms` after `pause_after` bytes.
        Body { len: usize, chunk: usize, every_ms: u64, pause_after: usize, pause_ms: u64 },
        /// This status, with an optional `Retry-After` (seconds).
        Status(u16, Option<u64>),
    }

    /// Loopback HTTP/1.1 server; `route(request_no)` picks each answer.
    fn transport_server(route: impl Fn(usize) -> Act + Send + Sync + 'static) -> u16 {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let route = Arc::new(route);
        let n = Arc::new(AtomicUsize::new(0));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (route, n) = (route.clone(), n.clone());
                std::thread::spawn(move || {
                    let mut r = BufReader::new(stream.try_clone().unwrap());
                    let mut req = String::new();
                    if r.read_line(&mut req).unwrap_or(0) == 0 { return; }
                    let mut l = String::new();
                    while r.read_line(&mut l).unwrap_or(0) > 0 && l != "\r\n" { l.clear(); }
                    let sleep = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
                    match route(n.fetch_add(1, Ordering::SeqCst)) {
                        Act::Close => {}
                        Act::StallHead(ms) => sleep(ms),
                        Act::Status(code, ra) => {
                            let ra = ra.map(|s| format!("Retry-After: {s}\r\n")).unwrap_or_default();
                            let _ = write!(stream, "HTTP/1.1 {code} X\r\n{ra}Content-Length: 0\r\n\
                                                    Connection: close\r\n\r\n");
                        }
                        Act::Body { len, chunk, every_ms, pause_after, pause_ms } => {
                            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\
                                                    Connection: close\r\n\r\n");
                            let _ = stream.flush();
                            let mut sent = 0;
                            while sent < len {
                                if pause_ms > 0 && sent >= pause_after && sent < pause_after + chunk {
                                    sleep(pause_ms);
                                }
                                let k = chunk.min(len - sent);
                                if stream.write_all(&vec![7u8; k]).is_err() { return; }
                                let _ = stream.flush();
                                sent += k;
                                if sent < len { sleep(every_ms); }
                            }
                        }
                    }
                });
            }
        });
        port
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    /// One fetch through the production helper with a short idle timeout.
    /// The URL ends in `.png` on purpose: that suffix is what the old
    /// message-substring rule mistook for a decode error.
    fn fetch_once(port: u16, idle_ms: u64) -> (Result<Vec<u8>>, FetchTiming) {
        let client = tile_client_with(
            4, std::time::Duration::from_secs(2), std::time::Duration::from_millis(idle_ms),
        ).unwrap();
        rt().block_on(fetch_tile_body(&client, &format!("http://127.0.0.1:{port}/14/8529/5777.png")))
    }

    #[test]
    fn a_reset_and_a_silent_server_are_retried_whatever_the_url_says() {
        let reset = fetch_once(transport_server(|_| Act::Close), 1000).0.unwrap_err();
        assert!(format!("{reset:#}").contains(".png"), "the message quotes the URL: {reset:#}");
        assert!(is_retryable(&reset), "a reset is transport, not decode: {reset:#}");
        assert_eq!(FetchFailure::of(&reset), FetchFailure::Connect);

        let silent = fetch_once(transport_server(|_| Act::StallHead(3000)), 500).0.unwrap_err();
        assert!(is_retryable(&silent), "{silent:#}");
        assert_eq!(FetchFailure::of(&silent), FetchFailure::Timeout, "{silent:#}");
    }

    #[test]
    fn statuses_retry_only_for_429_and_5xx() {
        for (code, retry) in [(404, false), (403, false), (410, false), (400, false),
                              (429, true), (500, true), (503, true)] {
            let e = fetch_once(transport_server(move |_| Act::Status(code, None)), 1000).0.unwrap_err();
            assert_eq!(is_retryable(&e), retry, "HTTP {code}");
            assert_eq!(FetchFailure::of(&e), FetchFailure::Http(code));
            assert_eq!(format!("{e}"), format!("HTTP {code}"), "the tallied text is unchanged");
        }
        let e = fetch_once(transport_server(|_| Act::Status(429, Some(7))), 1000).0.unwrap_err();
        assert_eq!(e.downcast_ref::<HttpStatus>().unwrap().retry_after,
                   Some(std::time::Duration::from_secs(7)));
    }

    #[test]
    fn decode_and_geometry_errors_are_permanent() {
        let e = decode_tile(b"<html>not a tile</html>", dec_terrarium).unwrap_err();
        assert!(!is_retryable(&e), "{e:#}");
        let e = decode_tile(&terrarium_png(256, 128, png::BitDepth::Eight), dec_terrarium).unwrap_err();
        assert!(format!("{e:#}").contains(TILE_GEOMETRY_ERR));
        assert!(!is_retryable(&e), "{e:#}");
    }

    #[test]
    fn a_slow_but_steady_body_completes_past_the_idle_timeout() {
        // 40 chunks, one every 100 ms: 4 s in total against a 1 s idle limit.
        // The old 30 s TOTAL timeout is what cut such tiles off on slow links.
        let port = transport_server(|_| Act::Body {
            len: 40 * 1024, chunk: 1024, every_ms: 100, pause_after: 0, pause_ms: 0 });
        let t0 = std::time::Instant::now();
        let (body, timing) = fetch_once(port, 1000);
        assert_eq!(body.unwrap().len(), 40 * 1024);
        assert!(t0.elapsed().as_secs_f64() > 3.0, "the body really took longer than the limit");
        assert!(!timing.stalled());
    }

    #[test]
    fn a_body_that_stops_arriving_times_out_and_is_retryable() {
        let port = transport_server(|_| Act::Body {
            len: 8 * 1024, chunk: 1024, every_ms: 10, pause_after: 2048, pause_ms: 3000 });
        let (body, timing) = fetch_once(port, 800);
        let e = body.unwrap_err();
        assert_eq!(FetchFailure::of(&e), FetchFailure::Timeout, "{e:#}");
        assert!(is_retryable(&e));
        assert!(timing.max_gap >= std::time::Duration::from_millis(700), "{timing:?}");
    }

    #[test]
    fn a_stall_is_a_long_first_byte_or_body_gap_not_a_long_tile() {
        let ms = std::time::Duration::from_millis;
        assert!(!FetchTiming { first_byte: ms(4900), max_gap: ms(4900) }.stalled());
        assert!(FetchTiming { first_byte: ms(5100), max_gap: ms(0) }.stalled());
        assert!(FetchTiming { first_byte: ms(100), max_gap: ms(5100) }.stalled());
    }

    #[test]
    fn the_window_is_cut_only_by_throttle_bursts_and_grows_back_by_ten_percent() {
        // Floor: a quarter of the connections, at least 16, never above them.
        assert_eq!(throttle_floor(256), 64);
        assert_eq!(throttle_floor(32), 16);
        assert_eq!(throttle_floor(8), 8);
        // >= 3 throttled answers in a second cut 25 % — once per second.
        assert_eq!(throttle_step(256, 64, 256, 3), 192);
        assert_eq!(throttle_step(256, 64, 256, 500), 192);
        // 1-2 hold.
        assert_eq!(throttle_step(192, 64, 256, 2), 192);
        assert_eq!(throttle_step(192, 64, 256, 1), 192);
        // Never below the floor.
        assert_eq!(throttle_step(70, 64, 256, 9), 64);
        assert_eq!(throttle_step(64, 64, 256, 9), 64);
        // A clean second grows 10 % (at least 1), never above the configured value.
        assert_eq!(throttle_step(64, 64, 256, 0), 70);
        assert_eq!(throttle_step(5, 5, 8, 0), 6);
        assert_eq!(throttle_step(250, 64, 256, 0), 256);
        assert_eq!(throttle_step(256, 64, 256, 0), 256);
    }

    #[test]
    fn only_429_and_503_move_the_gate_never_timeouts_resets_or_other_errors() {
        let gate = ConnGate::new(256);
        for f in [
            FetchFailure::Timeout, FetchFailure::Connect, FetchFailure::Http(500),
            FetchFailure::Http(502), FetchFailure::Http(404), FetchFailure::Decode,
            FetchFailure::Other,
        ] {
            for _ in 0..50 { gate.observe(Some(f), None); }
            gate.tick();
            assert_eq!(gate.window(), 256, "{f:?} must not move the window");
        }
        for _ in 0..3 { gate.observe(Some(FetchFailure::Http(503)), None); }
        gate.tick();
        assert_eq!(gate.window(), 192, "a 503 burst cuts 25 %");
        for _ in 0..3 { gate.observe(Some(FetchFailure::Http(429)), None); }
        gate.tick();
        assert_eq!(gate.window(), 144, "a 429 burst cuts 25 %");
        for _ in 0..20 {
            for _ in 0..3 { gate.observe(Some(FetchFailure::Http(503)), None); }
            gate.tick();
        }
        assert_eq!(gate.window(), 64, "floor = max(256 / 4, 16)");
        let mut seen = Vec::new();
        for _ in 0..20 { gate.tick(); seen.push(gate.window()); }
        assert_eq!(&seen[..4], &[70, 77, 84, 92], "+10 % per clean second");
        assert_eq!(seen[14], 256, "back at the configured value after 15 clean seconds");
        assert_eq!(gate.summary_line(), "[Stats] Connection window: start 256, min 64, final 256 \
                                         (adaptive 64..=256, 5 back-off(s))");
    }

    #[test]
    fn a_cut_applies_to_new_acquisitions_only_and_nothing_is_owed() {
        let ms = std::time::Duration::from_millis;
        rt().block_on(async {
            let gate = ConnGate::new(64);
            assert_eq!(gate.floor, 16);
            // 40 requests in flight when a 503 burst cuts the window to 48.
            let mut held = Vec::new();
            for _ in 0..40 { held.push(gate.acquire().await); }
            for _ in 0..3 { gate.observe(Some(FetchFailure::Http(503)), None); }
            gate.tick();
            assert_eq!(gate.window(), 48);
            // Nothing in flight was withdrawn or owed: 8 more start at once
            // (the old AIMD retired permits here and admitted nobody).
            for _ in 0..8 {
                held.push(tokio::time::timeout(ms(500), gate.acquire()).await
                    .expect("40 < 48: admitted at once"));
            }
            assert_eq!(gate.active(), 48);
            // The window is full: the next one waits ...
            let waiter = gate.acquire();
            tokio::pin!(waiter);
            assert!(tokio::time::timeout(ms(50), &mut waiter).await.is_err(), "48 of 48 active");
            // ... and the first slot handed back admits it — not retired.
            held.pop();
            held.push(tokio::time::timeout(ms(500), &mut waiter).await
                .expect("admitted on the first release"));
            assert_eq!(gate.active(), 48);
            // A cut below what is in flight (48 -> 36) stops no request; the
            // gate admits again as soon as fewer than 36 are active.
            for _ in 0..3 { gate.observe(Some(FetchFailure::Http(429)), None); }
            gate.tick();
            assert_eq!(gate.window(), 36);
            held.truncate(35);
            held.push(tokio::time::timeout(ms(500), gate.acquire()).await.expect("35 < 36"));
            // Growth admits a waiter at once: there is no debt to pay off.
            let waiter = gate.acquire();
            tokio::pin!(waiter);
            assert!(tokio::time::timeout(ms(50), &mut waiter).await.is_err(), "36 of 36 active");
            gate.tick();
            assert_eq!(gate.window(), 39);
            held.push(tokio::time::timeout(ms(500), &mut waiter).await.expect("growth admits"));
            assert_eq!(gate.active(), 37);
        });
    }

    #[test]
    fn retry_after_holds_back_new_requests() {
        let rt = rt();
        rt.block_on(async {
            let gate = ConnGate::new(8);
            gate.observe(Some(FetchFailure::Http(429)), Some(std::time::Duration::from_millis(600)));
            let t0 = std::time::Instant::now();
            let slot = gate.acquire().await;
            assert!(t0.elapsed() >= std::time::Duration::from_millis(550));
            drop(slot);
        });
    }

    #[test]
    fn the_gate_cuts_under_a_live_503_storm_and_recovers() {
        // The first 30 requests answer 503 with no Retry-After (S3 SlowDown);
        // then the server is clean.
        let port = transport_server(|n| if n < 30 { Act::Status(503, None) } else {
            Act::Body { len: 512, chunk: 512, every_ms: 0, pause_after: 0, pause_ms: 0 } });
        let client = tile_client(8).unwrap();
        let url = format!("http://127.0.0.1:{port}/14/1/1.png");
        let rt = rt();
        rt.block_on(async {
            let gate = ConnGate::new(64);
            let mut windows = Vec::new();
            for _second in 0..6 {
                for _ in 0..10 {
                    let slot = gate.acquire().await;
                    let (r, _) = fetch_tile_body(&client, &url).await;
                    gate.observe(r.as_ref().err().map(FetchFailure::of), None);
                    drop(slot);
                }
                gate.tick();
                windows.push(gate.window());
            }
            assert_eq!(windows, vec![48, 36, 27, 29, 31, 34], "-25 % three times, then +10 %");
        });
    }

    #[test]
    fn the_ram_budget_is_a_quarter_of_available_between_256_mib_and_2_gib() {
        const MIB: u64 = 1 << 20;
        assert_eq!(download_ram_budget(4096 * MIB), (1024 * MIB) as usize);
        assert_eq!(download_ram_budget(64 * 1024 * MIB), (2048 * MIB) as usize);
        assert_eq!(download_ram_budget(512 * MIB), (256 * MIB) as usize);
        assert_eq!(download_ram_budget(0), (256 * MIB) as usize);
    }

    #[test]
    fn strip_rows_fit_two_strips_in_the_budget_and_stay_within_1_to_32() {
        const MIB: usize = 1 << 20;
        // 515 tiles of 256 px = 128.75 MiB per tile-row; 2 GiB fits 2 × 7 rows.
        assert_eq!(strip_rows_for(2048 * MIB, 515, 256, None), 7);
        assert_eq!(strip_rows_for(1024 * MIB, 515, 256, None), 3);
        // A row larger than the budget still downloads, one row at a time.
        assert_eq!(strip_rows_for(256 * MIB, 515, 512, None), 1);
        // Narrow areas keep the old 32-row strips.
        assert_eq!(strip_rows_for(2048 * MIB, 2, 256, None), 32);
        // A cap (tests) only ever lowers it.
        assert_eq!(strip_rows_for(2048 * MIB, 2, 256, Some(3)), 3);
        assert_eq!(strip_rows_for(256 * MIB, 515, 512, Some(3)), 1);
    }

    #[test]
    fn the_fetch_set_is_the_tiles_touching_a_spec() {
        let z = 12;
        let (tx, ty) = (lon2tx(8.0, z), lat2ty(47.0, z));
        let spec_in = |x: u32, y: u32| {
            // A 16 px spec a quarter of a tile wide, inset inside tile (x, y).
            let (w, e) = (tx2lon(x, z), tx2lon(x + 1, z));
            let (n, s) = (ty2lat(y, z), ty2lat(y + 1, z));
            let pd = (e - w) * 0.25 / 16.0;
            SubTileSpec {
                filename: format!("{x}_{y}.abt"), ul_lat: n - (n - s) * 0.25,
                ul_lon: w + (e - w) * 0.25, size_px: 16, resolution_m: pd * 111_111.0,
            }
        };
        // Two far corners of a 5 × 4 rectangle.
        let specs = vec![spec_in(tx, ty), spec_in(tx + 4, ty + 3)];
        let rows = tiles_to_fetch(&specs, z, (tx, tx + 4, ty, ty + 3));
        assert_eq!(rows, vec![vec![tx], vec![], vec![], vec![tx + 4]]);
        // A spec spanning a tile edge needs both tiles; touching is strict.
        let w = tx2lon(tx + 1, z);
        let pd = (tx2lon(tx + 2, z) - w) / 64.0;
        let straddle = SubTileSpec {
            filename: "s.abt".into(), ul_lat: ty2lat(ty, z) - pd, ul_lon: w - 8.0 * pd,
            size_px: 16, resolution_m: pd * 111_111.0,
        };
        assert_eq!(tiles_to_fetch(&[straddle], z, (tx, tx + 4, ty, ty + 3))[0], vec![tx, tx + 1]);
        let flush = SubTileSpec {
            filename: "f.abt".into(), ul_lat: ty2lat(ty, z) - pd, ul_lon: w,
            size_px: 16, resolution_m: pd * 111_111.0,
        };
        assert_eq!(tiles_to_fetch(&[flush], z, (tx, tx + 4, ty, ty + 3))[0], vec![tx + 1],
                   "a spec whose west edge IS the tile edge does not touch the tile west of it");
    }

    /// Loopback tile server for `fill_from_parents`: z13 never answers, z12
    /// serves a 256 px 300 m Terrarium tile, everything else 404s.
    fn stalled_parent_server() -> u16 {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let png = {
            let mut out = Vec::new();
            let mut enc = png::Encoder::new(&mut out, 256, 256);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            // 129*256 + 44 - 32768 = 300 m.
            let px: Vec<u8> = [129u8, 44, 0].iter().copied().cycle().take(256 * 256 * 3).collect();
            enc.write_header().unwrap().write_image_data(&px).unwrap();
            out
        };
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let png = png.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(stream.try_clone().unwrap());
                    let mut req = String::new();
                    let _ = r.read_line(&mut req);
                    let mut l = String::new();
                    while r.read_line(&mut l).unwrap_or(0) > 0 && l != "\r\n" { l.clear(); }
                    if req.contains(" /13/") {
                        std::thread::sleep(std::time::Duration::from_secs(600));
                        return;
                    }
                    let (st, body) = if req.contains(" /12/") {
                        ("200 OK", png)
                    } else {
                        ("404 Not Found", b"none".to_vec())
                    };
                    let _ = write!(stream, "HTTP/1.1 {st}\r\nContent-Length: {}\r\n\
                                            Connection: close\r\n\r\n", body.len());
                    let _ = stream.write_all(&body);
                });
            }
        });
        port
    }

    #[test]
    fn the_parent_fill_is_bounded_by_its_deadline_and_uses_what_arrived() {
        // z-1 stalls forever, z-2 answers at once. The fill must give up on
        // z-1 at the deadline (not at the client's own 30 s timeout, and not
        // per level) and still use z-2 — reporting z-2 as the zoom it came from.
        let port = stalled_parent_server();
        let tpl = format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let client = tile_client(16).unwrap();
        let t0 = std::time::Instant::now();
        let fill = rt.block_on(fill_from_parents(
            &client, &tpl, 14, 8646, 5700, dec_terrarium, None,
            std::time::Duration::from_millis(1500),
        ));
        let secs = t0.elapsed().as_secs_f64();
        assert!(secs < 5.0, "the fill ran {secs:.1}s past a 1.5 s deadline");
        let fill = fill.expect("z12 supplied the tile");
        assert_eq!(fill.edge, 256);
        assert_eq!(fill.coarsest_zoom, Some(12));
        assert!(fill.grid.iter().all(|&v| (v - 300.0).abs() < 0.01));
    }

    #[test]
    fn an_ancestor_with_no_terrain_is_no_repair() {
        // Nothing but 404s at every candidate zoom: a hole, not "repaired".
        let port = stalled_parent_server();
        let tpl = format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let client = reqwest::Client::new();
        // z=11: candidates z10..z6, all 404.
        let fill = rt.block_on(fill_from_parents(
            &client, &tpl, 11, 1080, 712, dec_terrarium, None,
            std::time::Duration::from_secs(5),
        ));
        assert!(fill.is_none());
    }

    /// Loopback server: every path answers a 256 px tile whose samples are
    /// `x*1000 + y` metres modulo 9000 for its own (x, y) — or 503 for z13 —
    /// after `delay_ms`; counts requests.
    fn counting_tile_server(delay_ms: u64) -> (u16, Arc<AtomicUsize>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let n = n2.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(stream.try_clone().unwrap());
                    let mut req = String::new();
                    let _ = r.read_line(&mut req);
                    let mut l = String::new();
                    while r.read_line(&mut l).unwrap_or(0) > 0 && l != "\r\n" { l.clear(); }
                    n.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    let zxy: Vec<u32> = req.split_whitespace().nth(1).unwrap_or("/")
                        .trim_start_matches('/').trim_end_matches(".png")
                        .split('/').filter_map(|p| p.parse().ok()).collect();
                    if zxy.len() != 3 || zxy[0] == 13 {
                        let _ = write!(stream, "HTTP/1.1 503 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        return;
                    }
                    let e = ((zxy[1] * 1000 + zxy[2]) % 9000) as i32;
                    let png = {
                        let t = (e + 32768) as u32;
                        let px: Vec<u8> = (0..256 * 256).flat_map(|i| {
                            let v = t + (i % 7) as u32;
                            [(v >> 8) as u8, (v & 255) as u8, 0]
                        }).collect();
                        let mut out = Vec::new();
                        let mut enc = png::Encoder::new(&mut out, 256, 256);
                        enc.set_color(png::ColorType::Rgb);
                        enc.set_depth(png::BitDepth::Eight);
                        enc.write_header().unwrap().write_image_data(&px).unwrap();
                        out
                    };
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
                    let _ = stream.write_all(&png);
                });
            }
        });
        (port, n)
    }

    #[test]
    fn concurrent_siblings_share_one_ancestor_fetch_and_get_the_same_pixels() {
        // 16 z14 siblings (one z12 block) repaired at once through one cache:
        // z13 is dead (503), z12…z6 live. Each distinct ancestor is requested
        // once — 4 dead z13 parents + one each of z12…z6 — and every child's
        // grid equals what a private, unshared fill computes.
        let (port, served) = counting_tile_server(200);
        let tpl = format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let client = tile_client(64).unwrap();
        let (bx, by) = (8644u32 & !3, 5700u32 & !3);
        let kids: Vec<(u32, u32)> = (0..4).flat_map(|dy| (0..4).map(move |dx| (bx + dx, by + dy))).collect();
        let cache = AncestorCache::new(client.clone(), &tpl, dec_terrarium);
        let shared: Vec<Vec<f32>> = rt.block_on(async {
            let futs = kids.iter().map(|&(x, y)| {
                let c = cache.clone();
                async move { fill_from_parents_cached(&c, 14, x, y, None, PARENT_FILL_DEADLINE).await }
            });
            futures::future::join_all(futs).await.into_iter()
                .map(|f| f.expect("z12 supplies every child").grid).collect()
        });
        assert_eq!(cache.started(), 4 + 7, "4 z13 + one each of z12..z6");
        assert_eq!(served.load(Ordering::SeqCst), 11, "the server saw each ancestor once");

        let before = served.load(Ordering::SeqCst);
        let private: Vec<Vec<f32>> = kids.iter().map(|&(x, y)| {
            rt.block_on(fill_from_parents(&client, &tpl, 14, x, y, dec_terrarium, None,
                                          PARENT_FILL_DEADLINE)).unwrap().grid
        }).collect();
        assert_eq!(served.load(Ordering::SeqCst) - before, 16 * 8, "no sharing: 8 levels per child");
        for (a, b) in shared.iter().zip(&private) {
            assert!(a.iter().zip(b).all(|(p, q)| p.to_bits() == q.to_bits()), "same samples");
        }
    }

    #[test]
    fn the_ancestor_cache_drops_the_oldest_decoded_tiles_over_budget() {
        // Budget of two 256 px grids: the third decoded ancestor evicts the
        // first, which is then fetched again; failures are never evicted.
        let (port, served) = counting_tile_server(0);
        let tpl = format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png");
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let cache = AncestorCache::with_budget(
            reqwest::Client::new(), &tpl, dec_terrarium, 2 * 256 * 256 * 4);
        rt.block_on(async {
            for (x, y) in [(1, 1), (2, 2), (3, 3)] {
                assert!(cache.get(12, x, y).await.is_some());
            }
            assert!(cache.get(13, 0, 0).await.is_none(), "z13 is dead");
            assert_eq!(served.load(Ordering::SeqCst), 4);
            assert!(cache.get(12, 3, 3).await.is_some(), "newest still cached");
            assert!(cache.get(13, 0, 0).await.is_none(), "failure still cached");
            assert_eq!(served.load(Ordering::SeqCst), 4);
            assert!(cache.get(12, 1, 1).await.is_some(), "evicted, fetched again");
            assert_eq!(served.load(Ordering::SeqCst), 5);
        });
    }

    #[test]
    fn the_tile_deadline_cuts_an_attempt_and_is_classed_timeout() {
        // A body that keeps arriving (100 ms gaps) for 4 s, a 1 s deadline.
        let port = transport_server(|_| Act::Body {
            len: 40 * 1024, chunk: 1024, every_ms: 100, pause_after: 0, pause_ms: 0 });
        let client = tile_client(4).unwrap();
        let rt = rt();
        let t0 = std::time::Instant::now();
        let (r, timing) = rt.block_on(async {
            let d = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
            fetch_tile_body_until(&client, &format!("http://127.0.0.1:{port}/1/1/1.png"), Some(d)).await
        });
        assert!(t0.elapsed() < std::time::Duration::from_millis(1800));
        let e = r.unwrap_err();
        assert!(e.downcast_ref::<TileDeadlineExpired>().is_some(), "{e:#}");
        assert_eq!(FetchFailure::of(&e), FetchFailure::Timeout);
        assert_eq!(FetchFailure::of(&e).reason(), "timeout");
        assert!(!is_retryable(&e), "the budget is spent; no retry");
        assert!(!timing.stalled());
        assert_eq!(TILE_DEADLINE, std::time::Duration::from_secs(20));
    }

    // ── One task per source tile (changelog 36) ──

    static DECODING: AtomicUsize = AtomicUsize::new(0);
    static DECODING_PEAK: AtomicUsize = AtomicUsize::new(0);
    static DECODE_THREADS: std::sync::Mutex<Vec<std::thread::ThreadId>> =
        std::sync::Mutex::new(Vec::new());

    /// The decode hook: holds its thread for 200 ms, as a CPU-bound decode
    /// does, and records how many tiles were decoding at once, and where.
    fn busy_decode() {
        let now = DECODING.fetch_add(1, Ordering::SeqCst) + 1;
        DECODING_PEAK.fetch_max(now, Ordering::SeqCst);
        DECODE_THREADS.lock().unwrap().push(std::thread::current().id());
        std::thread::sleep(std::time::Duration::from_millis(200));
        DECODING.fetch_sub(1, Ordering::SeqCst);
    }

    #[test]
    fn the_tiles_of_one_strip_decode_in_parallel_on_several_workers() {
        let (port, _) = counting_tile_server(0);
        let tpl = format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4).enable_all().build().unwrap();
        let client = tile_client(32).unwrap();
        let coords: Vec<(u32, u32)> = (0..32u32).map(|i| (8640 + i % 8, 5700 + i / 8)).collect();
        let ctx = |n: usize| FetchCtx {
            client: client.clone(), url_template: tpl.as_str().into(), zoom: 14,
            decoder: TileDecoder::plain(dec_terrarium), concurrency: 32, progress: Arc::new(AtomicUsize::new(0)),
            total: n, stats: Arc::new(DownloadStats::new()), start_time: Instant::now(),
            gate: Arc::new(ConnGate::new(32)), unstarted: None,
            ancestors: AncestorCache::new(client.clone(), &tpl, dec_terrarium),
            tile_deadline: TILE_DEADLINE, cache: None, on_decode: Some(busy_decode),
        };
        let check = |got: &[TileResult], asked: &[(u32, u32)]| {
            let mut seen: Vec<(u32, u32)> = got.iter().map(|(x, y, r)| {
                assert!(r.is_ok(), "tile {x}/{y}: {:?}", r.as_ref().err());
                (*x, *y)
            }).collect();
            let mut want = asked.to_vec();
            seen.sort();
            want.sort();
            assert_eq!(seen, want, "every tile exactly once");
        };
        let reset = || {
            DECODING_PEAK.store(0, Ordering::SeqCst);
            DECODE_THREADS.lock().unwrap().clear();
        };

        // Control — the shape before changelog 36: the strip's tiles as
        // futures of ONE task. A blocking decode stalls every other tile of
        // the strip, so no two ever decode at once, however many workers.
        reset();
        let few = coords[..8].to_vec();
        let (c, todo) = (ctx(few.len()), few.clone());
        let serial = rt.block_on(rt.spawn(async move {
            stream::iter(todo)
                .map(|(x, y)| { let c = c.clone(); async move { fetch_tile(&c, x, y).await } })
                .buffer_unordered(32)
                .collect::<Vec<_>>()
                .await
        })).unwrap();
        check(&serial, &few);
        assert_eq!(DECODING_PEAK.load(Ordering::SeqCst), 1, "one task decodes one tile at a time");

        // `download_tiles`: one task per tile, spread over the workers.
        reset();
        let (c, todo) = (ctx(coords.len()), coords.clone());
        let parallel = rt.block_on(rt.spawn(async move { download_tiles(&c, todo).await })).unwrap();
        check(&parallel, &coords);
        let peak = DECODING_PEAK.load(Ordering::SeqCst);
        let threads: std::collections::HashSet<_> =
            DECODE_THREADS.lock().unwrap().iter().copied().collect();
        assert!(peak >= 2, "the tiles of one call decoded one at a time (peak {peak})");
        assert!(threads.len() >= 2, "all decodes ran on one thread");
    }

    #[test]
    fn the_connections_fit_under_the_open_file_limit_or_are_left_alone() {
        assert_eq!(fds_needed(256), 608);
        assert_eq!(connections_within(256, None), 256, "no such limit (Windows)");
        assert_eq!(connections_within(256, Some(1 << 20)), 256);
        assert_eq!(connections_within(256, Some(608)), 256, "exactly fits");
        assert_eq!(connections_within(256, Some(607)), 255);
        assert_eq!(connections_within(256, Some(256)), 80, "macOS's default soft limit, not raised");
        assert_eq!(connections_within(1024, Some(1024)), 464);
        assert_eq!(connections_within(16, Some(10)), 1, "never below one connection");
    }

    #[test]
    fn the_disk_lookup_finds_a_path_that_does_not_exist_yet() {
        // The output directory is created after the check. A relative path
        // two levels below anything that exists used to resolve to itself and
        // match no mount point, so the check silently never ran.
        let p = Path::new("not_created_yet_8f3a/deeper/out");
        assert!(!p.exists());
        assert!(available_disk_space(p).is_some(), "the cwd's volume is known");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_disk_lookup_never_reports_another_volumes_free_space() {
        // /dev/shm is a small tmpfs sysinfo does not list, so the longest
        // listed prefix is `/` — whose free space is not /dev/shm's. Unknown
        // must be reported as unknown, never as the root disk's figure.
        use std::os::unix::fs::MetadataExt;
        let shm = Path::new("/dev/shm");
        let dev = |p: &Path| fs::metadata(p).unwrap().dev();
        assert!(shm.is_dir() && dev(shm) != dev(Path::new("/")),
                "precondition: /dev/shm is its own filesystem on Linux");
        let listed = Disks::new_with_refreshed_list().iter()
            .any(|d| d.mount_point() == shm);
        let got = available_disk_space(&shm.join("out"));
        if listed {
            assert!(got.is_some());
        } else {
            assert_eq!(got, None, "reported {got:?} B — the root disk's space, not /dev/shm's");
        }
    }

    // -- The seam filter at the decode (changelog 49) ---------------------------

    /// A 256 px Terrarium PNG of `f(px, py)` metres (1/256-m steps).
    fn terrarium_png_of(f: impl Fn(usize, usize) -> f64) -> Vec<u8> {
        let rgb: Vec<u8> = (0..256 * 256).flat_map(|i| enc_terrarium(f(i % 256, i / 256))).collect();
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 256, 256);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&rgb).unwrap();
        }
        out
    }

    /// Terrain at 2,400 m with the 10°E seam in columns 52 (−9,300 m) and
    /// 53 (−500 m), and Terrarium voids in columns 0 … 9.
    fn seam_tile() -> Vec<u8> {
        terrarium_png_of(|px, py| match px {
            0..=9 => -32768.0,
            52 => -9300.0,
            53 => -500.0,
            _ => 2400.0 + px as f64 * 0.5 - py as f64 * 0.25,
        })
    }

    fn job_with(encoding: &str, seam_filter: Option<bool>) -> DownloadJob {
        let mut j = serde_json::json!({
            "url_template": "http://t/{z}/{x}/{y}.png", "encoding": encoding,
            "output_dir": "out", "zoom": 15, "tiles": [],
        });
        if let Some(on) = seam_filter {
            j["seam_filter"] = serde_json::json!(on);
        }
        serde_json::from_value(j).unwrap()
    }

    #[test]
    fn the_seam_filter_is_on_for_terrarium_unless_the_job_turns_it_off() {
        assert!(TileDecoder::of(&job_with("terrarium", None)).unwrap().seam, "absent: on");
        assert!(TileDecoder::of(&job_with("Terrarium", Some(true))).unwrap().seam);
        assert!(!TileDecoder::of(&job_with("terrarium", Some(false))).unwrap().seam);
        // `null` is "absent".
        let j: DownloadJob = serde_json::from_str(r#"{"url_template": "u", "encoding": "terrarium",
            "output_dir": "o", "zoom": 15, "tiles": [], "seam_filter": null}"#).unwrap();
        assert!(TileDecoder::of(&j).unwrap().seam);
        // Mapbox is never filtered, whatever the job says.
        assert!(!TileDecoder::of(&job_with("mapbox", Some(true))).unwrap().seam);
        assert!(TileDecoder::of(&job_with("lerc", None)).is_err());
    }

    #[test]
    fn the_decoder_voids_the_seam_and_with_the_filter_off_decodes_as_before() {
        let body = seam_tile();
        let (plain, edge) = decode_tile(&body, dec_terrarium).unwrap();
        // Off: exactly `decode_tile`, every sample, for a service body and a
        // derived one alike.
        let off = TileDecoder::of(&job_with("terrarium", Some(false))).unwrap();
        for derived in [false, true] {
            let (g, e) = off.decode(&body, 15, derived).unwrap();
            assert_eq!(e, edge);
            assert!(g.iter().zip(&plain).all(|(a, b)| a.to_bits() == b.to_bits()));
        }
        // On: columns 52 and 53 become seam voids — 53 in the second pass —
        // and nothing else changes; the service's own voids stay theirs.
        let on = TileDecoder::of(&job_with("terrarium", None)).unwrap();
        let (g, _) = on.decode(&body, 15, false).unwrap();
        for (i, (a, b)) in g.iter().zip(&plain).enumerate() {
            match i % 256 {
                52 | 53 => assert_eq!(*a, SEAM_VOID_M, "sample {i}"),
                _ => assert_eq!(a.to_bits(), b.to_bits(), "sample {i}"),
            }
        }
        assert_eq!(g.iter().filter(|&&v| v == -32768.0).count(), 10 * 256);
        // Below zoom 11 the decode is `decode_tile`'s.
        let (g, _) = on.decode(&body, 10, false).unwrap();
        assert!(g.iter().zip(&plain).all(|(a, b)| a.to_bits() == b.to_bits()));
    }

    #[test]
    fn a_derived_body_keeps_its_seam_voids_across_runs() {
        // A derived Terrarium body writes a seam void as 0, 0, 1: a void to
        // every decoder (an older converter's too), a seam void again to a
        // filtering run, and a plain void to a run without the filter.
        let marked = dec_terrarium(SEAM_VOID_RGB[0], SEAM_VOID_RGB[1], SEAM_VOID_RGB[2]);
        assert!(marked <= NODATA_M && marked != -32768.0);
        assert_eq!(enc_terrarium(marked as f64), SEAM_VOID_RGB);
        let body = terrarium_png_of(|px, _| if px == 7 { marked as f64 } else { 1000.0 });
        let on = TileDecoder::of(&job_with("terrarium", None)).unwrap();
        let (g, _) = on.decode(&body, 14, true).unwrap();
        assert!((0..256).all(|r| g[r * 256 + 7] == SEAM_VOID_M));
        // The same value in a body the service sent is the service's void.
        let (g, _) = on.decode(&body, 14, false).unwrap();
        assert!((0..256).all(|r| g[r * 256 + 7] == marked));
        let off = TileDecoder::of(&job_with("terrarium", Some(false))).unwrap();
        let (g, _) = off.decode(&body, 14, true).unwrap();
        assert!((0..256).all(|r| g[r * 256 + 7] == marked));
    }

    #[test]
    fn the_backfill_is_counted_and_described_per_tile() {
        // The per-tile line (AETHER_DIAG_FILE only) and the [Stats] line.
        assert_eq!(
            backfill_line(15, 17294, 11552, 512, 512, 0, &[(13, 512)]),
            "[Backfill] z=15 x=17294 y=11552: 512 void px (512 seam), 512 filled (z13 512), 0 left void"
        );
        assert_eq!(
            backfill_line(15, 1, 2, 70, 6, 10, &[(14, 50), (12, 10)]),
            "[Backfill] z=15 x=1 y=2: 70 void px (6 seam), 60 filled (z14 50, z12 10), 10 left void"
        );
        assert_eq!(backfill_line(15, 1, 2, 9, 0, 9, &[]), "[Backfill] z=15 x=1 y=2: 9 void px (0 seam), 0 filled, 9 left void");
        let stats = DownloadStats::new();
        assert_eq!(stats.backfill_summary(), None, "nothing void: no line");
        stats.note_backfill(15, 17293, 11552, 65536, 0, 0, 0, &[(13, 65536)]);
        stats.note_backfill(15, 17294, 11552, 512, 512, 0, 0, &[(13, 512)]);
        assert_eq!(
            stats.backfill_summary().as_deref(),
            Some("[Stats] Backfill: 66048 px in 2 tile(s) filled from coarser zooms (512 px seam samples)")
        );
        // Samples no coarser zoom had: a clause of their own.
        stats.note_backfill(15, 1, 2, 100, 40, 30, 10, &[(14, 70)]);
        stats.note_backfill(15, 1, 3, 8, 0, 8, 0, &[]);
        assert_eq!(
            stats.backfill_summary().as_deref(),
            Some("[Stats] Backfill: 66118 px in 3 tile(s) filled from coarser zooms (542 px seam samples); \
                  38 px in 2 tile(s) left void (10 px seam samples)")
        );
    }

    #[test]
    fn the_peak_rss_line_names_the_budget_of_a_full_run_and_is_omitted_when_unknown() {
        assert_eq!(
            peak_rss_line(Some(4_323_803_136), Some(2048 << 20)).as_deref(),
            Some("[Stats] Peak RSS: 4123.5 MB (RAM budget 2048 MB)")
        );
        // The budget as `[Download] RAM budget:` prints it: whole MB, rounded down.
        assert_eq!(
            peak_rss_line(Some(812 << 20), Some((1024 << 20) + 12345)).as_deref(),
            Some("[Stats] Peak RSS: 812.0 MB (RAM budget 1024 MB)")
        );
        // A repair has no budget.
        assert_eq!(peak_rss_line(Some(4_323_803_136), None).as_deref(), Some("[Stats] Peak RSS: 4123.5 MB"));
        // The OS did not say: no line, never `0`.
        assert_eq!(peak_rss_line(None, Some(2048 << 20)), None);
        assert_eq!(peak_rss_line(None, None), None);
    }

    // ── Hostile tile servers: body cap, redirects, tile edge ──

    /// Loopback server answering 200 to requests whose line contains `only`
    /// (404 to the rest; every request when `only` is `None`): `declared` as
    /// its `Content-Length` (none: the body ends at close), then `prefix`,
    /// then zeros up to `total` bytes, written until the client hangs up.
    fn oversize_server(
        declared: Option<u64>, prefix: Vec<u8>, total: usize, only: Option<&'static str>,
    ) -> u16 {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let prefix = prefix.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(stream.try_clone().unwrap());
                    let mut req = String::new();
                    if r.read_line(&mut req).unwrap_or(0) == 0 { return; }
                    let mut l = String::new();
                    while r.read_line(&mut l).unwrap_or(0) > 0 && l != "\r\n" { l.clear(); }
                    if only.is_some_and(|p| !req.contains(p)) {
                        let _ = write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                                                Connection: close\r\n\r\n");
                        return;
                    }
                    let cl = declared.map(|n| format!("Content-Length: {n}\r\n")).unwrap_or_default();
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\n{cl}Connection: close\r\n\r\n");
                    if stream.write_all(&prefix).is_err() { return; }
                    let zeros = vec![0u8; 1 << 20];
                    let mut sent = prefix.len();
                    while sent < total {
                        let k = zeros.len().min(total - sent);
                        if stream.write_all(&zeros[..k]).is_err() { return; }
                        sent += k;
                    }
                    let _ = stream.flush();
                });
            }
        });
        port
    }

    #[test]
    fn a_declared_length_over_the_cap_is_refused_before_anything_is_reserved() {
        // The old capacity hint reserved what the header claimed: 10^15
        // bytes aborted the whole process ("memory allocation … failed").
        let port = oversize_server(Some(1_000_000_000_000_000), vec![1, 2, 3], 3, None);
        let e = fetch_once(port, 2000).0.unwrap_err();
        let msg = format!("{e:#}");
        assert!(msg.contains("Content-Length 1000000000000000"), "{msg}");
        assert_eq!(FetchFailure::of(&e), FetchFailure::Decode, "{msg}");
        assert!(!is_retryable(&e), "the server's answer, not a transport fault: {msg}");
    }

    #[test]
    fn a_body_that_outgrows_the_cap_is_cut_off_whatever_it_starts_with() {
        // A valid tile followed by junk: the PNG decoder would ignore the
        // tail, so only the cap stands between the server and our memory.
        let png = terrarium_png(256, 256, png::BitDepth::Eight);
        let total = (64 << 20) + 4096;
        for declared in [None, Some(total as u64)] {
            let port = oversize_server(declared, png.clone(), total, None);
            let e = match fetch_once(port, 5000).0 {
                Ok(b) => panic!("a body of {} bytes (over 64 MiB) was accepted", b.len()),
                Err(e) => e,
            };
            let msg = format!("{e:#}");
            assert!(msg.contains("exceeds the 67108864-byte limit"), "{msg}");
            assert_eq!(FetchFailure::of(&e), FetchFailure::Decode, "{msg}");
            assert!(!is_retryable(&e), "{msg}");
        }
        // At the cap exactly, a body is still read whole.
        let port = oversize_server(None, png.clone(), 64 << 20, None);
        let body = fetch_once(port, 5000).0.expect("a body of exactly 64 MiB is accepted");
        assert_eq!(body.len(), 64 << 20);
        assert!(decode_tile(&body, dec_terrarium).is_ok());
    }

    #[test]
    fn the_parent_fill_refuses_an_ancestor_body_over_the_cap() {
        // z=11: candidates z10..z6. z10 answers a valid 256 px tile padded
        // past 64 MiB, everything else 404s: the fill must not use it.
        let png = terrarium_png(256, 256, png::BitDepth::Eight);
        let port = oversize_server(None, png, (64 << 20) + 4096, Some(" /10/"));
        let tpl = format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png");
        let fill = rt().block_on(fill_from_parents(
            &tile_client(4).unwrap(), &tpl, 11, 1080, 712, dec_terrarium, None,
            std::time::Duration::from_secs(20),
        ));
        assert!(fill.is_none(), "an over-size ancestor body was used: {:?}",
                fill.map(|f| f.coarsest_zoom));
    }

    #[test]
    fn the_body_cap_checks_count_bytes_exactly() {
        assert!(check_body_len(MAX_TILE_BODY_BYTES).is_ok());
        assert!(check_body_len(MAX_TILE_BODY_BYTES + 1).is_err());
        assert!(check_declared_body_len(None).is_ok());
        assert!(check_declared_body_len(Some(MAX_TILE_BODY_BYTES as u64)).is_ok());
        assert!(check_declared_body_len(Some(MAX_TILE_BODY_BYTES as u64 + 1)).is_err());
        assert_eq!(MAX_TILE_BODY_BYTES, 64 << 20);
    }

    #[test]
    fn a_declared_length_reserves_at_most_one_mebibyte_up_front() {
        // 256 connections each told "64 MiB follows" must not reserve 16 GiB
        // before a byte of body has arrived.
        assert_eq!(body_capacity_hint(None), 0);
        assert_eq!(body_capacity_hint(Some(0)), 0);
        assert_eq!(body_capacity_hint(Some(70_000)), 70_000);
        assert_eq!(body_capacity_hint(Some(1 << 20)), 1 << 20);
        assert_eq!(body_capacity_hint(Some((1 << 20) + 1)), 1 << 20);
        assert_eq!(body_capacity_hint(Some(MAX_TILE_BODY_BYTES as u64)), 1 << 20);
        assert_eq!(body_capacity_hint(Some(u64::MAX)), 1 << 20);
    }

    #[test]
    fn a_redirect_may_change_host_but_never_leave_https() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        let ok = |from: &str, to: &str| redirect_allowed(Some(&u(from)), &u(to)).is_ok();
        assert!(!ok("https://tiles.example/1/2/3.png", "http://tiles.example/1/2/3.png"));
        assert!(!ok("https://tiles.example/1/2/3.png", "ftp://other.example/x"));
        assert!(ok("https://tiles.example/1/2/3.png", "https://bucket.s3.example/x.png"));
        assert!(ok("http://tiles.example/1/2/3.png", "https://tiles.example/1/2/3.png"));
        assert!(ok("http://tiles.example/1/2/3.png", "http://other.example/1/2/3.png"));
        assert!(redirect_allowed(None, &u("http://a.example/")).is_ok());
        let e = redirect_allowed(Some(&u("https://a.example/")), &u("http://b.example/t.png"))
            .unwrap_err().to_string();
        assert!(e.contains("http://b.example/t.png"), "{e}");
        // The native client carries this policy, not reqwest's default
        // (whose Debug form omits `redirect_policy`).
        let c = format!("{:?}", tile_client(1).unwrap());
        assert!(c.contains("redirect_policy"), "the tile client uses the default policy: {c}");
    }

    /// Loopback server: `/r/<n>/…` redirects to `http://localhost:<port>/r/<n-1>/…`
    /// (another host name than the `127.0.0.1` it was asked as), `/r/0/…`
    /// answers a 256 px Terrarium PNG.
    fn redirect_chain_server() -> u16 {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let png = terrarium_png(256, 256, png::BitDepth::Eight);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let png = png.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(stream.try_clone().unwrap());
                    let mut req = String::new();
                    if r.read_line(&mut req).unwrap_or(0) == 0 { return; }
                    let mut l = String::new();
                    while r.read_line(&mut l).unwrap_or(0) > 0 && l != "\r\n" { l.clear(); }
                    let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                    let n: usize = path.split('/').nth(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                    if n == 0 {
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\
                                                Connection: close\r\n\r\n", png.len());
                        let _ = stream.write_all(&png);
                    } else {
                        let _ = write!(stream, "HTTP/1.1 302 Found\r\n\
                                                Location: http://localhost:{port}/r/{}/1/1/1.png\r\n\
                                                Content-Length: 0\r\nConnection: close\r\n\r\n", n - 1);
                    }
                });
            }
        });
        port
    }

    #[test]
    fn plain_redirects_are_still_followed_across_hosts_up_to_ten() {
        let port = redirect_chain_server();
        let get = |n: usize| fetch_once_url(&format!("http://127.0.0.1:{port}/r/{n}/1/1/1.png"));
        let body = get(10).expect("ten redirects, across a host change, are followed");
        assert!(decode_tile(&body, dec_terrarium).is_ok());
        let e = get(11).expect_err("the eleventh is not");
        let r = e.downcast_ref::<reqwest::Error>().expect("a reqwest redirect error");
        assert!(r.is_redirect(), "{e:#}");
        assert!(!is_retryable(&e));
        assert_eq!(FetchFailure::of(&e), FetchFailure::Other);
    }

    fn fetch_once_url(url: &str) -> Result<Vec<u8>> {
        let client = tile_client_with(
            4, std::time::Duration::from_secs(2), std::time::Duration::from_secs(5),
        ).unwrap();
        rt().block_on(fetch_tile_body(&client, url)).0
    }

    /// The signature and IHDR of a `w`x`h` 8-bit RGB PNG, a two-byte IDAT
    /// and IEND: enough for `read_info`, nothing for a frame.
    fn png_header_only(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().unwrap();
            wr.write_chunk(png::chunk::IDAT, &[0x78, 0x9c]).unwrap();
        }
        out
    }

    /// RIFF/WEBP/VP8L with only the lossless header: `w`x`h`, no image data.
    fn webp_header_only(w: u32, h: u32) -> Vec<u8> {
        let hdr: u32 = (w - 1) | ((h - 1) << 14);
        let mut vp8l = vec![0x2f];
        vp8l.extend_from_slice(&hdr.to_le_bytes());
        vp8l.push(0); // pad to an even chunk size
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(4 + 8 + vp8l.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WEBPVP8L");
        out.extend_from_slice(&5u32.to_le_bytes());
        out.extend_from_slice(&vp8l);
        out
    }

    #[test]
    fn a_tile_edge_over_4096_is_refused_as_geometry_before_decoding() {
        for (what, body) in [
            ("png 4097", png_header_only(4097, 4097)),
            ("png 16000", png_header_only(16000, 16000)),
            ("png wide", png_header_only(20000, 256)),
            ("webp 4097", webp_header_only(4097, 4097)),
            ("webp 16383", webp_header_only(16383, 16383)),
        ] {
            let e = decode_tile(&body, dec_terrarium).unwrap_err().to_string();
            assert!(e.contains(TILE_GEOMETRY_ERR), "{what}: must be classed as geometry; got {e:?}");
            assert!(e.contains("above 4096 px"), "{what}: {e:?}");
        }
        // 4096 itself passes the edge check (and fails later, on the
        // missing pixel data, as a plain decode error).
        for (what, body) in [("png", png_header_only(4096, 4096)), ("webp", webp_header_only(4096, 4096))] {
            let e = decode_tile(&body, dec_terrarium).unwrap_err().to_string();
            assert!(!e.contains(TILE_GEOMETRY_ERR), "{what} 4096 is a legal edge; got {e:?}");
        }
        // Every edge a service serves still decodes.
        for edge in [256u32, 512, 1024] {
            let (_, ts) = decode_tile(&terrarium_png(edge, edge, png::BitDepth::Eight), dec_terrarium).unwrap();
            assert_eq!(ts, edge as usize);
            let (_, ts) = decode_tile(&terrarium_webp(edge, edge), dec_terrarium).unwrap();
            assert_eq!(ts, edge as usize);
        }
    }

    #[cfg(all(feature = "native", any(unix, windows)))]
    #[test]
    fn the_peak_rss_line_of_this_process_is_plausible() {
        let line = peak_rss_line(crate::proc_usage::read().peak_rss, Some(256 << 20))
            .expect("Linux, macOS and Windows report a peak RSS");
        let mb: f64 = line
            .strip_prefix("[Stats] Peak RSS: ")
            .and_then(|v| v.strip_suffix(" MB (RAM budget 256 MB)"))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("not a Peak RSS line: {line:?}"));
        let ram_mb = crate::proc_usage::total_ram() as f64 / (1u64 << 20) as f64;
        assert!(mb > 1.0 && mb < ram_mb, "peak {mb} MB is not between 1 MB and the RAM ({ram_mb} MB): {line}");
    }
}
