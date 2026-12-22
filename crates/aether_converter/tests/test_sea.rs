//! Real sea at 0 m (`sea.rs`, download job field `sea_pbf_template`, CONTRACT
//! §9b, changelog 54).
//!
//! AWS Terrarium carries the sea floor, and a run that takes it for ground sees
//! no sea. Land below sea level looks the same in the heights, so what decides
//! is the map: an `ocean` polygon and no `lake`. These tests pin
//!
//! * the masks of two real vector tiles, the same numbers
//!   `AETHER_Web/web/src/lib/utils/sea-level.test.ts` pins for the page's twin
//!   of the rasteriser: a change of one side alone fails there or here;
//! * the rule: a polder beside the sea, a shore sample, a void at sea, a lake
//!   mapped inside the ocean (the Caspian);
//! * the in-memory downloader: sea levelled on source samples, before they are
//!   averaged into cells; no request for a tile without anything below 0 m; the
//!   source's heights kept when the vector tile cannot be read.
//!
//! The tile source is a loopback HTTP server, so these tests are hermetic.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex};
use std::thread;

use aether_converter::download::{run_download, run_download_mem, tx2lon, ty2lat, DownloadJob};
use aether_converter::mvt::{Feature, GeomType, Layer, Tile, Value};
use aether_converter::sea::{has_below_zero, level_sea, sea_mask, sea_polygons, sea_tile_for};
use prost::Message;

const OKINAWA: &[u8] = include_bytes!("data/ofm_z8_219_108_water.pbf");
const CASPIAN: &[u8] = include_bytes!("data/ofm_z7_81_48_water.pbf");

/// FNV-1a over one byte per sample (1 = sea), as the page's test computes it.
fn digest(mask: &[bool]) -> u32 {
    mask.iter().fold(0x811c_9dc5, |h, &m| (h ^ m as u32).wrapping_mul(0x0100_0193))
}

fn count(mask: &[bool]) -> usize {
    mask.iter().filter(|&&m| m).count()
}

// ── Vector tiles ──────────────────────────────────────────────────────────

/// A vector tile whose layer `water` holds rectangles `(class, [x0, y0, x1, y1])`
/// in tile units (extent 4096).
fn water_tile(rects: &[(&str, [i32; 4])]) -> Vec<u8> {
    let zz = |d: i32| ((d << 1) ^ (d >> 31)) as u32;
    let mut values: Vec<&str> = Vec::new();
    let features = rects
        .iter()
        .map(|&(class, [x0, y0, x1, y1])| {
            let v = values.iter().position(|&c| c == class).unwrap_or_else(|| {
                values.push(class);
                values.len() - 1
            });
            Feature {
                id: None,
                tags: vec![0, v as u32],
                r#type: Some(GeomType::Polygon as i32),
                // MoveTo ×1, LineTo ×3 (east, south, west), ClosePath
                geometry: vec![
                    9, zz(x0), zz(y0), 26, zz(x1 - x0), 0, 0, zz(y1 - y0), zz(x0 - x1), 0, 15,
                ],
            }
        })
        .collect();
    let layer = Layer {
        name: "water".into(),
        features,
        keys: vec!["class".into()],
        values: values
            .iter()
            .map(|c| Value { string_val: Some(c.to_string()), ..Default::default() })
            .collect(),
        extent: Some(4096),
        version: Some(2),
    };
    Tile { layers: vec![layer] }.encode_to_vec()
}

#[test]
fn a_terrain_tile_reads_its_sea_two_zooms_coarser() {
    assert_eq!(sea_tile_for((15, 28022, 13903)), (13, 7005, 3475));
    assert_eq!(sea_tile_for((10, 876, 433)), (8, 219, 108));
    // … but never coarser than z6, and its own zoom up to there
    assert_eq!(sea_tile_for((7, 109, 54)), (6, 54, 27));
    assert_eq!(sea_tile_for((6, 53, 27)), (6, 53, 27));
    assert_eq!(sea_tile_for((3, 6, 3)), (3, 6, 3));
}

#[test]
fn the_masks_of_real_tiles_are_the_ones_the_page_draws() {
    // Okinawa's east coast: 42,742 of 65,536 samples of an AWS tile.
    let p = sea_polygons(OKINAWA).unwrap();
    let m = sea_mask(&p, (8, 219, 108), (10, 876, 433), 256).unwrap();
    assert_eq!((count(&m), digest(&m)), (42_742, 0xbaec_6bbb));
    let m = sea_mask(&p, (8, 219, 108), (10, 876, 433), 512).unwrap();
    assert_eq!((count(&m), digest(&m)), (169_500, 0x98b6_4a8b));

    // Off Baku the ocean polygon covers 58,077 samples and the lake polygon
    // every one of them: the Caspian is no sea.
    let p = sea_polygons(CASPIAN).unwrap();
    assert!(sea_mask(&p, (7, 81, 48), (9, 327, 193), 256).is_none());
}

#[test]
fn a_sample_the_coastline_runs_through_is_sea_and_its_neighbour_is_not() {
    // One terrain tile = one vector tile: 16 units to a sample. The ocean ends
    // at x = 1604: sample 100 (1600 … 1616) is cut by it, its centre is land.
    let p = sea_polygons(&water_tile(&[("ocean", [-64, -64, 1604, 4160])])).unwrap();
    let m = sea_mask(&p, (6, 53, 27), (6, 53, 27), 256).unwrap();
    for row in [0, 128, 255] {
        assert!(m[row * 256] && m[row * 256 + 99] && m[row * 256 + 100], "row {row}");
        assert!(!m[row * 256 + 101] && !m[row * 256 + 255], "row {row}");
    }
}

#[test]
fn only_what_lies_below_zero_in_the_ocean_is_raised() {
    let p = sea_polygons(&water_tile(&[
        ("ocean", [-64, -64, 2048, 4160]),
        ("lake", [512, 512, 1024, 1024]), // mapped inside the ocean, as the Caspian is
        ("river", [1536, 512, 1792, 1024]), // an estuary: tidal water, no lake
        ("lake", [3072, 512, 3584, 1024]), // the Dead Sea: a lake on land
    ]))
    .unwrap();
    let mask = sea_mask(&p, (6, 1, 1), (6, 1, 1), 256).unwrap();
    let at = |x: usize, y: usize| y * 256 + x;
    let mut h = vec![-4.0f32; 256 * 256]; // a polder everywhere the sea is not
    h[at(10, 10)] = -5000.0; // the sea floor
    h[at(11, 10)] = -32768.0; // a void of the source
    h[at(12, 10)] = 3.0; // a pier
    h[at(48, 48)] = -28.0; // the lake inside the ocean
    h[at(104, 48)] = -7.0; // the estuary
    h[at(208, 48)] = -430.0; // the lake on land
    assert!(has_below_zero(&h));
    let raised = level_sea(&mut h, &mask);
    assert_eq!([h[at(10, 10)], h[at(11, 10)], h[at(12, 10)]], [0.0, 0.0, 3.0]);
    assert_eq!([h[at(48, 48)], h[at(104, 48)], h[at(208, 48)]], [-28.0, 0.0, -430.0]);
    assert_eq!((h[at(127, 200)], h[at(130, 200)]), (0.0, -4.0));
    // The ocean fills columns 0 … 128 (its outline runs along the left edge of
    // 128), the lake takes 33 × 33 of them back, the pier was above 0 m already.
    assert_eq!(raised, 129 * 256 - 33 * 33 - 1);
}

#[test]
fn a_tile_without_ocean_has_no_mask_and_a_broken_one_is_an_error() {
    let p = sea_polygons(&water_tile(&[("lake", [0, 0, 4096, 4096])])).unwrap();
    assert!(sea_mask(&p, (6, 1, 1), (6, 1, 1), 256).is_none());
    assert!(sea_polygons(b"<html>not a tile</html>").is_err());
    assert!(sea_mask(&sea_polygons(&[]).unwrap(), (6, 1, 1), (6, 1, 1), 256).is_none());
}

// ── The in-memory downloader ──────────────────────────────────────────────

/// Serve `route(path)`: the body of a 200, or `None` for a 500. Returns the port
/// and the paths asked for.
fn serve(route: impl Fn(&str) -> Option<Vec<u8>> + Send + Sync + 'static) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (log, route) = (asked.clone(), Arc::new(route));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (log, route) = (log.clone(), route.clone());
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let mut path = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    if path.is_empty() {
                        path = line.split(' ').nth(1).unwrap_or("").to_string();
                    }
                    line.clear();
                }
                log.lock().unwrap().push(path.clone());
                let (status, body) = match route(&path) {
                    Some(b) => ("200 OK", b),
                    None => ("500 Internal Server Error", Vec::new()),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            });
        }
    });
    (port, asked)
}

/// A 256 px Terrarium tile whose height depends on the column.
fn terrarium(height: impl Fn(usize) -> f64) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(256 * 256 * 3);
    for _ in 0..256 {
        for x in 0..256 {
            let k = ((height(x) + 32768.0) * 256.0) as u32;
            rgb.extend_from_slice(&[(k >> 16) as u8, (k >> 8) as u8, k as u8]);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, 256, 256);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&rgb).unwrap();
    out
}

/// One 32 × 32 output tile of 400 m cells (three source samples each way), its
/// middle on the middle of terrain tile 10/876/433.
fn job(port: u16) -> DownloadJob {
    let (lon, lat) = ((tx2lon(876, 10) + tx2lon(877, 10)) / 2.0, (ty2lat(433, 10) + ty2lat(434, 10)) / 2.0);
    let half = 16.0 * 400.0 / 111_111.0;
    let json = serde_json::json!({
        "url_template": format!("http://127.0.0.1:{port}/dem/{{z}}/{{x}}/{{y}}.png"),
        "encoding": "terrarium",
        "output_dir": "/mem",
        "zoom": 10,
        "sea_pbf_template": format!("http://127.0.0.1:{port}/map/{{z}}/{{x}}/{{y}}.pbf"),
        "tiles": [{"filename": "t.abt", "ul_lat": lat + half, "ul_lon": lon - half, "size_px": 32, "resolution_m": 400.0}],
    });
    serde_json::from_value(json).unwrap()
}

/// Run *job* in memory; the heights of its middle row, in metres.
fn middle_row(job: &DownloadJob) -> Vec<f32> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let client = reqwest::Client::new();
    let abt = &rt.block_on(run_download_mem(job, &client, None)).unwrap()["t.abt"];
    let stride = u16::from_le_bytes([abt[42], abt[43]]) as usize;
    let at = 44 + 16 * stride;
    abt[at..at + 64].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 2.0).collect()
}

fn asked_for(asked: &Mutex<Vec<String>>, what: &str) -> Vec<String> {
    asked.lock().unwrap().iter().filter(|p| p.starts_with(what)).cloned().collect()
}

/// West of the coast a sea floor at −500 m, east of it a polder at −4 m. In the
/// vector tile 8/219/108 the terrain tile is the 1024 units of column 0, row 1;
/// the coast runs at x = 513, a quarter of the way through sample 128.
fn coast_dem(x: usize) -> f64 {
    if x <= 128 { -500.0 } else { -4.0 }
}
const COAST: [i32; 4] = [-64, -64, 513, 4160];

#[test]
fn the_sea_is_levelled_on_source_samples_and_the_polder_stays() {
    let (port, asked) = serve(|path| {
        Some(if path.starts_with("/dem/") { terrarium(coast_dem) } else { water_tile(&[("ocean", COAST)]) })
    });
    let row = middle_row(&job(port));
    assert_eq!((row[0], row[14], row[17], row[31]), (0.0, 0.0, -4.0, -4.0), "{row:?}");
    // The shore cell averages sea and polder. Levelled after the averaging it
    // would hold a share of the −500 m floor, or be cut to 0 m with its land.
    assert!(row.iter().all(|h| (-4.0..=0.0).contains(h)), "{row:?}");
    assert_eq!(asked_for(&asked, "/map/"), ["/map/8/219/108.pbf"]);
}

#[test]
fn a_job_without_the_field_reads_the_source_as_before() {
    let (port, asked) = serve(|path| path.starts_with("/dem/").then(|| terrarium(coast_dem)));
    let mut j = job(port);
    j.sea_pbf_template = None;
    let row = middle_row(&j);
    assert_eq!((row[0], row[31]), (-500.0, -4.0), "{row:?}");
    assert!(asked_for(&asked, "/map/").is_empty());
}

#[test]
fn a_tile_with_nothing_below_zero_costs_no_request() {
    let (port, asked) = serve(|path| path.starts_with("/dem/").then(|| terrarium(|x| x as f64)));
    let row = middle_row(&job(port));
    assert!(row.iter().all(|&h| h > 0.0), "{row:?}");
    assert!(asked_for(&asked, "/map/").is_empty());
}

#[test]
fn a_vector_tile_that_cannot_be_read_leaves_the_source_as_it_is() {
    let (port, asked) = serve(|path| path.starts_with("/dem/").then(|| terrarium(coast_dem)));
    let row = middle_row(&job(port));
    assert_eq!((row[0], row[31]), (-500.0, -4.0), "{row:?}");
    assert_eq!(asked_for(&asked, "/map/").len(), 3, "asked three times, then left");
}

#[test]
fn the_file_based_download_refuses_the_field() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("job.json");
    let json = serde_json::json!({
        "url_template": "http://127.0.0.1:9/{z}/{x}/{y}.png", "encoding": "terrarium", "output_dir": dir.path(),
        "zoom": 10, "tiles": [], "sea_pbf_template": "http://127.0.0.1:9/{z}/{x}/{y}.pbf",
    });
    std::fs::write(&file, json.to_string()).unwrap();
    let e = run_download(&file).unwrap_err().to_string();
    assert!(e.contains("sea_pbf_template is not supported by the file-based download path"), "{e}");
}
