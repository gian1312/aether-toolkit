//! What a `download` run says when it refuses, what it writes where no tile
//! arrived, and what geometry it accepts from a tile source.
//!
//! All contract surface (`docs/CONTRACT.md` §1.2 `download`, §6, §9b):
//!
//! * the fatal message names the error class — MapTiler's Terrain-RGB v2 serves
//!   WebP, and a bare "could not be fetched" reads as a network fault to anyone
//!   reading the process output for a decode-shaped problem;
//! * the run removes the `.abt` files it created. They are created with a valid
//!   header before the first fetch, so a refusal used to leave a complete,
//!   plausible-looking tile behind — and consumers pool tiles by filename, so
//!   the next run took it as a cache hit and built a coverage over it;
//! * a tile that never arrived is written as the `-9999` void sentinel, never
//!   as 0 m. 0 m is sea level, a perfectly valid elevation, so the old fill
//!   presented terrain that was never downloaded as surveyed ground;
//! * the XYZ tile edge comes from the PNG. MapTiler's terrain-rgb serves 512 px
//!   (`@2x`) tiles where Terrarium serves 256, and assuming 256 folded every
//!   512 px tile in half — west half onto the even output rows, east half onto
//!   the odd ones — for terrain that looked plausible and was ~555 m out.
//!
//! The tile source is a loopback HTTP server, so these tests are hermetic.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::thread;

use aether_converter::download::{lat2ty, lon2tx, run_download, tx2lon, ty2lat};

// ── A loopback tile source ────────────────────────────────────────────────

/// Answers every request with the same canned response and returns the port.
///
/// One request per connection: `Connection: close` keeps reqwest from pooling
/// a socket this server has already dropped, which would surface as a spurious
/// connection error instead of the class under test.
fn serve(status: &'static str, content_type: &'static str, body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            thread::spawn(move || {
                // Drain the request head; the response does not depend on it.
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    line.clear();
                }
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            });
        }
    });
    port
}

/// Answers each tile request from `route`, which sees the requested `(z, x, y)`
/// and returns the PNG to serve or `None` for a 404. Returns the port.
///
/// Same one-request-per-connection discipline as [`serve`]; the difference is
/// that the response depends on *which* tile was asked for, which is what a
/// partially-covered run and a per-size comparison both need.
fn serve_tiles<F>(route: F) -> u16
where
    F: Fn(u32, u32, u32) -> Option<Vec<u8>> + Send + Sync + 'static,
{
    serve_replies(move |z, x, y| match route(z, x, y) {
        Some(png) => Reply::Png(png),
        None => Reply::Status("404 Not Found"),
    })
}

/// What [`serve_replies`] does with one tile request.
enum Reply {
    /// `200 OK` with this PNG.
    Png(Vec<u8>),
    /// This status line (e.g. `"403 Forbidden"`) and a short text body.
    Status(&'static str),
    /// Read the request and never answer — a stalled upstream.
    Stall,
}

/// Like [`serve_tiles`], but the route picks any [`Reply`] per `(z, x, y)`.
fn serve_replies<F>(route: F) -> u16
where
    F: Fn(u32, u32, u32) -> Reply + Send + Sync + 'static,
{
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let route = std::sync::Arc::new(route);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let route = route.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                if reader.read_line(&mut request).unwrap_or(0) == 0 {
                    return;
                }
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    line.clear();
                }
                // "GET /12/2134/1424.png HTTP/1.1"
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let zxy: Vec<u32> = path
                    .trim_start_matches('/')
                    .trim_end_matches(".png")
                    .split('/')
                    .filter_map(|p| p.parse().ok())
                    .collect();
                let served = if zxy.len() == 3 {
                    route(zxy[0], zxy[1], zxy[2])
                } else {
                    Reply::Status("404 Not Found")
                };
                let (status, body) = match served {
                    Reply::Png(png) => ("200 OK", png),
                    Reply::Status(status) => (status, b"no tile here".to_vec()),
                    Reply::Stall => {
                        // Hold the socket open, unanswered, far past any timeout.
                        thread::sleep(std::time::Duration::from_secs(600));
                        return;
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: image/png\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            });
        }
    });
    port
}

/// An 8-bit RGB PNG of the given size from raw `w*h*3` bytes.
fn rgb_png(w: u32, h: u32, px: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(px).unwrap();
    }
    out
}

/// A square Terrarium tile of `edge` px whose pixel `(px, py)` holds
/// `elev(px, py)` metres, encoded as `(r*256 + g + b/256) - 32768`.
fn terrarium_tile<F: Fn(usize, usize) -> f64>(edge: usize, elev: F) -> Vec<u8> {
    let mut px = Vec::with_capacity(edge * edge * 3);
    for y in 0..edge {
        for x in 0..edge {
            let t = (elev(x, y) + 32768.0).clamp(0.0, 65535.996);
            let r = (t / 256.0).floor();
            let g = (t - r * 256.0).floor();
            let b = ((t - r * 256.0 - g) * 256.0).round().clamp(0.0, 255.0);
            px.extend_from_slice(&[r as u8, g as u8, b as u8]);
        }
    }
    rgb_png(edge as u32, edge as u32, &px)
}

/// A WebP file header — what MapTiler Terrain-RGB v2 actually returns. Enough
/// bytes to be a plausible image and not a PNG.
fn webp_body() -> Vec<u8> {
    let mut b = Vec::from(*b"RIFF");
    b.extend_from_slice(&64u32.to_le_bytes());
    b.extend_from_slice(b"WEBPVP8 ");
    b.resize(72, 0);
    b
}

/// A 256×256 Terrarium PNG of uniform terrain. RGB 128,100,0 decodes as
/// `128*256 + 100 - 32768` = **100 m**, which is above the NODATA floor, so
/// the parent-tile backfill never fires and the job is exactly one fetch.
fn terrarium_png_100m() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, 256, 256);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        let px: Vec<u8> = [128u8, 100, 0].iter().copied().cycle().take(256 * 256 * 3).collect();
        w.write_image_data(&px).unwrap();
    }
    out
}

// ── The job ───────────────────────────────────────────────────────────────

/// Writes a job with `n` `.abt` outputs that all sit inside a **single** z12
/// XYZ tile (64 px × 10 m = 0.0058°, against a 0.088°-wide tile), so the run
/// is exactly one fetch and the tallies below are exact.
fn write_job(dir: &Path, port: u16, n: usize) -> (PathBuf, Vec<PathBuf>) {
    const Z: u32 = 12;
    let (tx, ty) = (lon2tx(8.5, Z), lat2ty(47.0, Z));
    let (w, h) = (tx2lon(tx + 1, Z) - tx2lon(tx, Z), ty2lat(ty, Z) - ty2lat(ty + 1, Z));

    let out_dir = dir.join("out");
    let names: Vec<String> = (0..n).map(|i| format!("tile_{i}.abt")).collect();
    let tiles: Vec<serde_json::Value> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let f = 0.2 + 0.25 * i as f64; // still inside the XYZ tile for n <= 3
            serde_json::json!({
                "filename": name,
                "ul_lat": ty2lat(ty, Z) - h * f,
                "ul_lon": tx2lon(tx, Z) + w * f,
                "size_px": 64,
                "resolution_m": 10.0,
            })
        })
        .collect();

    let job = serde_json::json!({
        "url_template": format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png"),
        "encoding": "terrarium",
        "output_dir": out_dir,
        "zoom": Z,
        "max_connections": 4,
        "tiles": tiles,
    });
    let job_path = dir.join("job.json");
    std::fs::write(&job_path, serde_json::to_vec_pretty(&job).unwrap()).unwrap();

    (job_path, names.iter().map(|n| out_dir.join(n)).collect())
}

/// One `.abt` of `size_px` at `pd` degrees per pixel, NW corner given, in its
/// own `out/` under `dir`. Unlike [`write_job`] the extent is the caller's, so
/// it can be placed to straddle two XYZ tiles or to sit well inside one.
fn write_job_at(
    dir: &Path, port: u16, ul_lat: f64, ul_lon: f64, size_px: u32, pd: f64,
) -> (PathBuf, PathBuf) {
    let out_dir = dir.join("out");
    let job = serde_json::json!({
        "url_template": format!("http://127.0.0.1:{port}/{{z}}/{{x}}/{{y}}.png"),
        "encoding": "terrarium",
        "output_dir": out_dir,
        "zoom": 12,
        "max_connections": 4,
        "tiles": [{
            "filename": "tile.abt",
            "ul_lat": ul_lat,
            "ul_lon": ul_lon,
            "size_px": size_px,
            "resolution_m": pd * 111_111.0,
        }],
    });
    let job_path = dir.join("job.json");
    std::fs::write(&job_path, serde_json::to_vec_pretty(&job).unwrap()).unwrap();
    (job_path, out_dir.join("tile.abt"))
}

/// The `size`×`size` half-metre grid of a finished `.abt`, row-major.
fn read_abt(path: &Path, size: usize) -> Vec<i16> {
    let buf = std::fs::read(path).unwrap();
    assert_eq!(&buf[0..4], b"AETH");
    let stride = u16::from_le_bytes([buf[42], buf[43]]) as usize;
    assert_eq!(buf.len(), 44 + stride * size, "full-size tile: {path:?}");
    let mut g = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let o = 44 + y * stride + x * 2;
            g.push(i16::from_le_bytes([buf[o], buf[o + 1]]));
        }
    }
    g
}

fn abt_files(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".abt"))
        .collect();
    names.sort();
    names
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[test]
fn a_source_that_serves_webp_fails_naming_the_decode_class() {
    let port = serve("200 OK", "image/webp", webp_body());
    let dir = tempfile::tempdir().unwrap();
    let (job, abts) = write_job(dir.path(), port, 2);

    let msg = format!("{:#}", run_download(&job).unwrap_err());

    assert!(msg.starts_with("Tile download failed:"), "frozen prefix; got: {msg}");
    assert!(msg.contains("1 of 1 terrain tiles (100%)"), "one fetch expected; got: {msg}");
    assert!(msg.contains("decode=1"), "the failure class must be named; got: {msg}");
    assert!(!msg.contains("connect="), "nothing network-shaped happened; got: {msg}");

    // …and the refusal cached nothing reusable.
    for abt in &abts {
        assert!(!abt.exists(), "a refused run left {abt:?} for the next run to pool");
    }
    assert_eq!(abt_files(&dir.path().join("out")), Vec::<String>::new());
}

#[test]
fn a_source_that_403s_fails_naming_the_http_class() {
    // Same refusal, different class: the message must distinguish a key the
    // source rejects from a source that serves the wrong image format. 403 is
    // "the data is there and you may not have it" — unlike 404, it stays a
    // failure, because filling an expired-key run with sea would be the exact
    // silent flat-terrain failure the majority guard exists for.
    let port = serve("403 Forbidden", "text/plain", b"bad key".to_vec());
    let dir = tempfile::tempdir().unwrap();
    let (job, abts) = write_job(dir.path(), port, 1);

    let msg = format!("{:#}", run_download(&job).unwrap_err());

    assert!(msg.starts_with("Tile download failed:"), "frozen prefix; got: {msg}");
    assert!(msg.contains("HTTP_4xx=1"), "the failure class must be named; got: {msg}");
    assert!(!msg.contains("decode="), "the body was never decoded; got: {msg}");
    assert!(!abts[0].exists(), "a refused run left {:?} behind", abts[0]);
}

#[test]
fn a_source_that_404s_everything_succeeds_as_all_void() {
    // The no-data contract (decided 2026-08-31): HTTP 404 is the service
    // answering "no tile here", and however many arrive — all of them
    // included — the run SUCCEEDS. A bounded source (the torture set's
    // Bern-box fixture, a regional DEM service) 404s the whole world outside
    // its coverage, and a run outside that coverage is a legitimate run whose
    // output is entirely void; consumers that fill voids (Waveshed Site
    // Analysis, `void_fill_m: 0.0`) read it as 0 m sea level, and the
    // `[Stats] NO-DATA` line is the loud part. The old contract aborted here
    // blaming zoom and network — which made the checklist's own "run 1.3b
    // over the reference AOI at 30 m" step impossible.
    let port = serve("404 Not Found", "text/plain", b"no tile here".to_vec());
    let dir = tempfile::tempdir().unwrap();
    let (job, abts) = write_job(dir.path(), port, 1);

    run_download(&job).unwrap();

    // The tile is kept, full-size, and every sample is the void sentinel —
    // never 0 m, which is a real elevation only the consumer may fill in.
    let g = read_abt(&abts[0], 64);
    assert!(g.iter().all(|&v| v == -9999),
            "no data means void everywhere, nothing invented");
}

#[test]
fn a_majority_of_404s_keeps_the_minority_of_terrain() {
    // The 1.3b-over-the-box shape: one `.abt` whose ground reaches well past
    // a bounded source, so ~85% of the XYZ fetches answer 404 and only the
    // north-west corner has data. Under the old majority rule the whole run
    // aborted and the drop guard deleted the corner that WAS terrain.
    const Z: u32 = 12;
    let (tx, ty) = (lon2tx(8.5, Z), lat2ty(47.0, Z));
    let w = tx2lon(tx + 1, Z) - tx2lon(tx, Z);
    let h = ty2lat(ty, Z) - ty2lat(ty + 1, Z);

    let port = serve_tiles(move |_z, x, y| {
        (x == tx && y == ty).then(|| terrarium_tile(256, |_, _| 100.0))
    });

    let dir = tempfile::tempdir().unwrap();
    let size = 64usize;
    let pd = 2.0 * w / size as f64; // two XYZ tiles wide, ~three tall
    let (job, abt) = write_job_at(
        dir.path(), port, ty2lat(ty, Z), tx2lon(tx, Z), size as u32, pd,
    );

    run_download(&job).unwrap();
    let g = read_abt(&abt, size);

    // Rows covered by the served tile: its lat span over the output's pixel
    // height. Stay a pixel inside each boundary — the boundary cell averages
    // whatever mix of served and missing samples falls into it.
    let served_rows = (h / pd) as usize;
    for y in 0..size {
        for x in 0..size {
            let v = g[y * size + x];
            if x < size / 2 - 1 && y + 1 < served_rows {
                assert_eq!(v, 200, "({x},{y}) is under the one tile that exists");
            } else if x > size / 2 && y > served_rows {
                assert_eq!(v, -9999, "({x},{y}) is outside the source: void");
            }
        }
    }
    let voids = g.iter().filter(|&&v| v == -9999).count();
    assert!(voids * 2 > g.len(), "the majority of this ground has no data");
    assert!(!g.contains(&0), "0 m is an elevation, never a marker for absence");
}

#[test]
fn a_successful_run_keeps_its_abt_files() {
    let port = serve("200 OK", "image/png", terrarium_png_100m());
    let dir = tempfile::tempdir().unwrap();
    let (job, abts) = write_job(dir.path(), port, 2);

    run_download(&job).unwrap();

    assert_eq!(abt_files(&dir.path().join("out")), vec!["tile_0.abt", "tile_1.abt"]);
    for abt in &abts {
        let buf = std::fs::read(abt).unwrap();
        assert_eq!(&buf[0..4], b"AETH");
        let stride = u16::from_le_bytes([buf[42], buf[43]]) as usize;
        assert_eq!(buf.len(), 44 + stride * 64, "full-size tile: {abt:?}");
        // 100 m of real terrain in half-metres — not the 0 m a lost tile writes.
        let centre = 44 + 32 * stride + 32 * 2;
        assert_eq!(
            i16::from_le_bytes([buf[centre], buf[centre + 1]]),
            200,
            "{abt:?} holds the fetched elevation"
        );
    }
}

#[test]
fn the_half_no_tile_covered_is_void_and_the_half_that_arrived_is_terrain() {
    // One `.abt` straddling two XYZ tiles: the west one serves 100 m terrain,
    // the east one 404s. Losing half the tiles is not a majority, so the run
    // succeeds — and the output must say *where* the terrain is, rather than
    // reporting the missing half as a plain of sea-level ground.
    const Z: u32 = 12;
    let (tx, ty) = (lon2tx(8.5, Z), lat2ty(47.0, Z));
    let w = tx2lon(tx + 1, Z) - tx2lon(tx, Z);

    let port = serve_tiles(move |_z, x, _y| {
        (x == tx).then(|| terrarium_tile(256, |_, _| 100.0))
    });

    let dir = tempfile::tempdir().unwrap();
    let size = 64usize;
    let pd = w / size as f64; // one XYZ tile wide…
    let (job, abt) = write_job_at(
        dir.path(), port, ty2lat(ty, Z), tx2lon(tx, Z) + w * 0.5, size as u32, pd,
    ); // …starting at the middle of tile `tx`, so columns 32.. are tile `tx+1`.

    run_download(&job).unwrap();
    let g = read_abt(&abt, size);

    for y in 0..size {
        for x in 0..size {
            let v = g[y * size + x];
            if x < size / 2 {
                assert_eq!(v, 200, "({x},{y}) is under the tile that arrived: 100 m");
            } else {
                assert_eq!(v, -9999, "({x},{y}) had no tile: void, not sea level");
            }
        }
    }
    assert!(!g.contains(&0), "0 m is an elevation, never a marker for absence");
}

#[test]
fn a_missing_tile_with_a_live_parent_is_repaired_not_voided() {
    // Same straddle as above, but the 404'd east tile's z-1 ancestor IS on
    // the server, carrying 300 m. The wholly-missing tile must be repaired
    // from it — upsampled parent terrain, not a void hole — and the tile
    // then counts as fetched, so the run succeeds with a complete output.
    const Z: u32 = 12;
    let (tx, ty) = (lon2tx(8.5, Z), lat2ty(47.0, Z));
    let w = tx2lon(tx + 1, Z) - tx2lon(tx, Z);
    let parent_x = (tx + 1) >> 1;
    let parent_y = ty >> 1;

    let port = serve_tiles(move |z, x, y| match (z, x, y) {
        (Z, x, _) if x == tx => Some(terrarium_tile(256, |_, _| 100.0)),
        (z, x, y) if z == Z - 1 && x == parent_x && y == parent_y => {
            Some(terrarium_tile(256, |_, _| 300.0))
        }
        _ => None,
    });

    let dir = tempfile::tempdir().unwrap();
    let size = 64usize;
    let pd = w / size as f64;
    let (job, abt) = write_job_at(
        dir.path(), port, ty2lat(ty, Z), tx2lon(tx, Z) + w * 0.5, size as u32, pd,
    );

    run_download(&job).unwrap();
    let g = read_abt(&abt, size);

    for y in 0..size {
        for x in 0..size {
            let v = g[y * size + x];
            if x < size / 2 {
                assert_eq!(v, 200, "({x},{y}) is under the tile that arrived: 100 m");
            } else {
                assert_eq!(v, 600, "({x},{y}) lost its tile but has a z-1 \
                                    parent: 300 m upsampled, not a void");
            }
        }
    }
    assert!(!g.contains(&-9999), "a repairable loss must leave no hole");
}

#[test]
fn a_512_px_source_lands_on_the_same_ground_as_a_256_px_one() {
    // MapTiler's terrain-rgb serves 512 px (@2x) tiles; Terrarium serves 256.
    // Both are the same ground at the same zoom — the larger tile just carries
    // finer samples — so the same terrain field served at either size must
    // assemble to the same `.abt`. Reading a 512 px tile with a 256 px row
    // stride instead folded it in half and moved pixels by hundreds of metres.
    const Z: u32 = 12;
    let (tx, ty) = (lon2tx(8.5, Z), lat2ty(47.0, Z));
    let w = tx2lon(tx + 1, Z) - tx2lon(tx, Z);
    let h = ty2lat(ty, Z) - ty2lat(ty + 1, Z);

    // A plane in tile space: sampling it at either density and area-averaging
    // over the same footprint gives the same answer, so any disagreement
    // between the two runs is the assembly placing samples differently.
    let (fx, fy) = (tx as f64, ty as f64);
    let field = move |ux: f64, uy: f64| 100.0 + 40.0 * (ux - fx) + 30.0 * (uy - fy);
    let source = move |edge: usize| {
        move |_z: u32, x: u32, y: u32| {
            Some(terrarium_tile(edge, move |px, py| {
                field(
                    x as f64 + (px as f64 + 0.5) / edge as f64,
                    y as f64 + (py as f64 + 0.5) / edge as f64,
                )
            }))
        }
    };

    // Well inside one XYZ tile, ~2 source samples per output cell at 256 px.
    let size = 48usize;
    let pd = 0.5 * h / size as f64;
    let (ul_lat, ul_lon) = (ty2lat(ty, Z) - 0.25 * h, tx2lon(tx, Z) + 0.25 * w);

    let dir256 = tempfile::tempdir().unwrap();
    let (job, abt) = write_job_at(
        dir256.path(), serve_tiles(source(256)), ul_lat, ul_lon, size as u32, pd,
    );
    run_download(&job).unwrap();
    let small = read_abt(&abt, size);

    let dir512 = tempfile::tempdir().unwrap();
    let (job, abt) = write_job_at(
        dir512.path(), serve_tiles(source(512)), ul_lat, ul_lon, size as u32, pd,
    );
    run_download(&job).unwrap();
    let large = read_abt(&abt, size);

    // The test would pass on any two constant tiles, so check the ramp is
    // there — and that both runs found real ground everywhere.
    let (lo, hi) = (*small.iter().min().unwrap(), *small.iter().max().unwrap());
    assert!(hi - lo > 20, "the terrain must actually vary: {lo}..{hi}");
    assert!(lo > 0, "no voids in a fully-covered extent: {lo}");

    let worst = small.iter().zip(&large)
        .map(|(a, b)| (*a as i32 - *b as i32).abs())
        .max().unwrap();
    assert!(worst <= 2, "512 px and 256 px disagree by {worst} half-metres");

    // The fold's fingerprint: it put the tile's west half on the even output
    // rows and its east half on the odd ones, so adjacent rows disagreed by
    // roughly the tile's whole east-west relief.
    let row_delta: i32 = (0..size - 1)
        .map(|y| (large[y * size] as i32 - large[(y + 1) * size] as i32).abs())
        .max().unwrap();
    assert!(row_delta <= 4, "adjacent rows differ by {row_delta} — the tile is folded");
}

#[test]
fn a_non_square_tile_is_refused_naming_its_dimensions() {
    // Tile geometry is a property of the service: a source answering with a
    // non-square tile answers every request that way, so this is not one lost
    // tile to average around — there is no stride to assemble it with at all.
    let px = vec![0u8; 256 * 128 * 3];
    let port = serve_tiles(move |_z, _x, _y| Some(rgb_png(256, 128, &px)));
    let dir = tempfile::tempdir().unwrap();
    let (job, abts) = write_job(dir.path(), port, 1);

    let msg = format!("{:#}", run_download(&job).unwrap_err());

    assert!(msg.contains("256x128"), "the dimensions must be named; got: {msg}");
    assert!(msg.contains("must be square"), "and the rule; got: {msg}");
    assert!(!abts[0].exists(), "a refused run left {:?} behind", abts[0]);
    assert_eq!(abt_files(&dir.path().join("out")), Vec::<String>::new());
}

// ── Degraded tiles: a failed fetch filled from a coarser zoom ───────────────
//
// CONTRACT changelog 24. A tile whose fetch FAILED (anything but 404) and was
// then filled from an ancestor is coarser terrain standing in for data that
// exists at the requested zoom. It used to count as OK, so `[Stats] Tiles:
// 760/760 OK (100.0% success)` was printed over 2 m near-field terrain that
// was silently z14-or-coarser, and the Waveshed plugin cached it as complete.

/// Runs the real `aether_converter download` binary on `job`, returning
/// (exit success, stderr). The `[Degraded]`/`[Stats]` lines are a parsed
/// stderr surface, so they are tested where the consumer reads them.
fn run_cli(job: &Path) -> (bool, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_aether_converter"))
        .args(["download", "--job-file"])
        .arg(job)
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// One `.abt` half an XYZ tile wide starting three quarters into tile `tx`,
/// so columns 32.. are tile `tx+1`, and short enough (half a tile's width,
/// under its height) to stay in tile row `ty`: exactly two fetches. Returns
/// `(tx, ty, job, abt)`; the caller's `route` decides what each tile does.
fn straddle_job<F>(dir: &Path, route: F) -> (u32, u32, PathBuf, PathBuf)
where
    F: Fn(u32, u32, u32, u32, u32) -> Reply + Send + Sync + 'static,
{
    const Z: u32 = 12;
    let (tx, ty) = (lon2tx(8.5, Z), lat2ty(47.0, Z));
    let w = tx2lon(tx + 1, Z) - tx2lon(tx, Z);
    let port = serve_replies(move |z, x, y| route(tx, ty, z, x, y));
    let (job, abt) = write_job_at(
        dir, port, ty2lat(ty, Z), tx2lon(tx, Z) + w * 0.75, 64, w / 128.0,
    );
    assert!(w / 2.0 < ty2lat(ty, Z) - ty2lat(ty + 1, Z), "must stay in one tile row");
    (tx, ty, job, abt)
}

#[test]
fn a_failed_tile_filled_from_a_parent_is_degraded_not_ok() {
    // East tile answers 403 (non-retryable, so the test is fast); its z11
    // parent serves 300 m. The fill still happens — a coarse patch beats a
    // hole — but the tile is DEGRADED: named on its own line, out of the OK
    // count, tallied in its error class.
    let dir = tempfile::tempdir().unwrap();
    let (tx, ty, job, abt) = straddle_job(dir.path(), |tx, ty, z, x, y| match (z, x, y) {
        (12, x, _) if x == tx => Reply::Png(terrarium_tile(256, |_, _| 100.0)),
        (12, _, _) => Reply::Status("403 Forbidden"),
        (11, x, y) if x == (tx + 1) >> 1 && y == ty >> 1 => {
            Reply::Png(terrarium_tile(256, |_, _| 300.0))
        }
        _ => Reply::Status("404 Not Found"),
    });

    let (ok, err) = run_cli(&job);
    assert!(ok, "a degraded tile is not fatal; stderr:\n{err}");

    let line = format!("[Degraded] z=12 x={} y={ty} reason=http_403 filled_from=z11", tx + 1);
    assert_eq!(err.lines().filter(|l| *l == line).count(), 1, "want `{line}` once; stderr:\n{err}");
    assert_eq!(err.lines().filter(|l| l.starts_with("[Degraded]")).count(), 1, "{err}");
    assert!(err.lines().any(|l| l == "[Stats] Tiles: 1/2 OK (50.0% success)"),
            "the degraded tile is not OK; stderr:\n{err}");
    assert!(err.lines().any(|l| l == "[Stats] DEGRADED: 1 of 2 source tile(s) filled from \
                                       coarser zooms after a failed fetch"), "{err}");
    assert!(err.lines().any(|l| l.starts_with("[Stats] ERRORS (1): HTTP_4xx=1")),
            "classified in its error class; stderr:\n{err}");
    assert!(err.lines().any(|l| l == "[Stats] Retries: 0 (up to 5 per failed tile)"),
            "the CLI path retries 5 times and must say so; stderr:\n{err}");

    // The pixels are still the parent's — degraded, not voided.
    let g = read_abt(&abt, 64);
    for y in 0..64 {
        assert_eq!(g[y * 64 + 10], 200, "west tile arrived: 100 m");
        assert_eq!(g[y * 64 + 50], 600, "east tile filled from z11: 300 m");
    }
}

#[test]
fn a_404_filled_from_a_parent_stays_ok_and_is_not_degraded() {
    // "No tile at this zoom" + a parent that has one is the service's data,
    // not a failure: unchanged semantics (changelog 16).
    let dir = tempfile::tempdir().unwrap();
    let (_tx, _ty, job, abt) = straddle_job(dir.path(), |tx, ty, z, x, y| match (z, x, y) {
        (12, x, _) if x == tx => Reply::Png(terrarium_tile(256, |_, _| 100.0)),
        (11, x, y) if x == (tx + 1) >> 1 && y == ty >> 1 => {
            Reply::Png(terrarium_tile(256, |_, _| 300.0))
        }
        _ => Reply::Status("404 Not Found"),
    });

    let (ok, err) = run_cli(&job);
    assert!(ok, "{err}");
    assert!(err.lines().any(|l| l == "[Stats] Tiles: 2/2 OK (100.0% success)"), "{err}");
    assert!(!err.contains("[Degraded]") && !err.contains("DEGRADED"), "{err}");
    assert!(err.lines().any(|l| l.starts_with("[Stats] Repaired from coarser parent tiles: 1")),
            "{err}");
    assert_eq!(read_abt(&abt, 64)[50], 600, "repaired from z11");
}

#[test]
fn a_degraded_fill_names_the_coarsest_zoom_it_used() {
    // The z11 parent is a checkerboard of voids, so every pixel it cannot
    // supply comes from z10: two levels contributed, the line names z10.
    let dir = tempfile::tempdir().unwrap();
    let (tx, ty, job, abt) = straddle_job(dir.path(), |tx, ty, z, x, y| match (z, x, y) {
        (12, x, _) if x == tx => Reply::Png(terrarium_tile(256, |_, _| 100.0)),
        (12, _, _) => Reply::Status("410 Gone"),
        (11, x, y) if x == (tx + 1) >> 1 && y == ty >> 1 => Reply::Png(terrarium_tile(
            256,
            |px, py| if (px + py) % 2 == 0 { -32768.0 } else { 300.0 },
        )),
        (10, x, y) if x == (tx + 1) >> 2 && y == ty >> 2 => {
            Reply::Png(terrarium_tile(256, |_, _| 500.0))
        }
        _ => Reply::Status("404 Not Found"),
    });

    let (ok, err) = run_cli(&job);
    assert!(ok, "{err}");
    let line = format!("[Degraded] z=12 x={} y={ty} reason=http_410 filled_from=z10", tx + 1);
    assert!(err.lines().any(|l| l == line), "want `{line}`; stderr:\n{err}");
    let east: Vec<i16> = read_abt(&abt, 64).iter().enumerate()
        .filter(|(i, _)| i % 64 >= 34).map(|(_, v)| *v).collect();
    assert!(east.iter().all(|&v| (600..=1000).contains(&v)),
            "east half is z11/z10 terrain, no voids");
}

#[test]
fn a_stalled_upstream_cannot_hold_a_tile_past_one_repair_deadline() {
    // The east tile 403s and every ancestor accepts the connection and never
    // answers. Fetched one level at a time with the client's 30 s timeout,
    // that held the tile for (12 - 6) × 30 s = 180 s (240 s at z14 — the
    // observed 299 s max tile latency). All levels now go out at once under
    // one 30 s deadline, so the whole run ends well inside a minute.
    let dir = tempfile::tempdir().unwrap();
    let (tx, _ty, job, abt) = straddle_job(dir.path(), |tx, _ty, z, x, _y| match (z, x) {
        (12, x) if x == tx => Reply::Png(terrarium_tile(256, |_, _| 100.0)),
        (12, _) => Reply::Status("403 Forbidden"),
        _ => Reply::Stall,
    });

    let t0 = std::time::Instant::now();
    let (ok, err) = run_cli(&job);
    let secs = t0.elapsed().as_secs_f64();
    assert!(secs < 60.0, "the repair took {secs:.0}s; one deadline is 30 s. stderr:\n{err}");

    // Nothing could be filled: an ordinary unrepaired failure, void, not degraded.
    assert!(ok, "1 of 2 lost is not a majority; stderr:\n{err}");
    assert!(!err.contains("[Degraded]"), "{err}");
    assert!(err.lines().any(|l| l == "[Stats] Tiles: 1/2 OK (50.0% success)"), "{err}");
    assert_eq!(read_abt(&abt, 64)[50], -9999, "unrepaired: void");
}

/// `job` with `tiles[0].filename` replaced by `name` (and, with `repair`, a
/// `repair_source_tiles` list naming the tile the job covers).
fn with_filename(job: &Path, name: &str, repair: bool) {
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(job).unwrap()).unwrap();
    v["tiles"][0]["filename"] = serde_json::json!(name);
    if repair {
        v["repair_source_tiles"] = serde_json::json!([[12, lon2tx(8.5, 12), lat2ty(47.0, 12)]]);
    }
    std::fs::write(job, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

#[test]
fn an_output_filename_that_is_not_a_plain_name_refuses_the_job() {
    // The name is joined onto output_dir: `../x.abt` wrote (and on a failed
    // run deleted) a file outside it, an absolute name anywhere at all.
    let port = serve("200 OK", "image/png", terrarium_png_100m());
    for repair in [false, true] {
        let abs_dir = tempfile::tempdir().unwrap();
        let abs = abs_dir.path().join("escape.abt").to_string_lossy().into_owned();
        for name in ["../escape.abt", "..", ".", "", "sub/x.abt", "..\\escape.abt", "a\\b.abt",
                     &abs, "C:escape.abt", "C:\\escape.abt", "tile.abt:stream", "x/../y.abt"] {
            let dir = tempfile::tempdir().unwrap();
            let (job, _) = write_job(dir.path(), port, 1);
            with_filename(&job, name, repair);

            let msg = format!("{:#}", run_download(&job).expect_err(name));
            assert!(msg.contains(&format!("tiles[0].filename {name:?} is not a plain file name")),
                    "{name:?} (repair {repair}): {msg}");
            assert!(!dir.path().join("escape.abt").exists(), "{name:?} escaped output_dir");
            assert_eq!(abt_files(&dir.path().join("out")), Vec::<String>::new(), "{name:?}");
        }
        assert!(!Path::new(&abs).exists(), "an absolute name was written");
    }
}

#[test]
fn the_consumers_tile_names_are_plain_file_names() {
    // The plugin's names (`aether-plan/1`: tile_N{lat:.2}E{lon:.2}_{res}m.abt),
    // negative coordinates and dots included, run as before.
    let port = serve("200 OK", "image/png", terrarium_png_100m());
    for name in ["tile_N47.50E8.00_10m.abt", "tile_N-33.25E-70.50_30m.abt", "t.abt", "tile 1.abt"] {
        let dir = tempfile::tempdir().unwrap();
        let (job, _) = write_job(dir.path(), port, 1);
        with_filename(&job, name, false);
        run_download(&job).unwrap_or_else(|e| panic!("{name:?}: {e:#}"));
        assert_eq!(abt_files(&dir.path().join("out")), vec![name.to_string()]);
    }
}
