//! Real sea at 0 m.
//!
//! AWS Terrarium carries the sea floor: everywhere up to zoom 10, and from
//! zoom 11 on in some seas (Okinawa, the North Sea). Read as ground, that floor
//! hides the sea from every coast: a 491 m summit on Okinawa saw 12 % of the
//! sea within 58 km instead of 66 % (measured 2026-12-22).
//!
//! A height cannot say what is sea. The Dead Sea (−430 m), Death Valley, the
//! Dutch polders and Hachirogata lie below 0 m and must stay there. OpenStreetMap
//! can say it, and the OpenMapTiles vector tiles the building path already reads
//! carry it: layer `water`, class `ocean`, drawn from the mapped coastline.
//!
//! > A source sample below 0 m becomes 0 m when an `ocean` polygon reaches it
//! > and no `lake` polygon does.
//!
//! *Reaches*: the sample's centre lies inside, or the outline runs through it. A
//! shore sample is part sea and the source averages the sea floor into it (of
//! 4,240 such samples in seven coastal tiles 466 lay below 0 m, down to −669 m).
//! The lake half is for the Caspian (−28 m), which OpenStreetMap maps as both
//! ocean and lake. Samples at or above 0 m are never touched.
//!
//! The rule works on **source samples, before they are averaged into cells**:
//! applied to finished cells, every shore cell would keep a share of sea floor.
//! The in-memory downloader does that for a job with `sea_pbf_template`
//! ([`crate::download::DownloadJob::sea_pbf_template`]).
//!
//! The web page applies the same rule to the tiles it draws and reads itself
//! (`AETHER_Web/web/src/lib/utils/sea-level.ts`). **The two rasterisers must stay
//! arithmetic for arithmetic the same**; both test suites pin the same masks of
//! the same tiles.

use anyhow::{anyhow, Result};
use prost::Message;

use crate::canopy::feature_class;
use crate::mvt::{maybe_gunzip, zigzag, GeomType, Tile};

/// `(z, x, y)` of an XYZ tile.
pub type TileId = (u32, u32, u32);

/// Up to this zoom the vector tile of the terrain tile's own zoom is read.
const OWN_ZOOM_MAX: u32 = 6;
/// Above it, one this many zooms coarser: 4 tile units to a 256 px sample, and
/// one download serves 16 terrain tiles.
const ZOOMS_COARSER: u32 = 2;

/// Which vector tile holds the sea of terrain tile `(z, x, y)`.
pub fn sea_tile_for((z, x, y): TileId) -> TileId {
    let vz = z.min(OWN_ZOOM_MAX.max(z.saturating_sub(ZOOMS_COARSER)));
    let dz = z - vz;
    (vz, x >> dz, y >> dz)
}

/// One feature: its rings together, vertices in tile units.
type Rings = Vec<Vec<(f64, f64)>>;

/// The sea of one vector tile.
#[derive(Clone, Debug, Default)]
pub struct SeaPolygons {
    extent: f64,
    ocean: Vec<Rings>,
    lake: Vec<Rings>,
}

/// Decode the ocean and lake polygons of one vector tile (gzip allowed).
pub fn sea_polygons(pbf: &[u8]) -> Result<SeaPolygons> {
    let tile = Tile::decode(&maybe_gunzip(pbf)[..]).map_err(|e| anyhow!("PBF decode error: {e}"))?;
    let mut out = SeaPolygons { extent: 4096.0, ..Default::default() };
    for layer in tile.layers.iter().filter(|l| l.name == "water") {
        if let Some(e) = layer.extent.filter(|&e| e > 0) {
            out.extent = e as f64;
        }
        for f in &layer.features {
            if f.r#type.map(GeomType::from_i32) != Some(GeomType::Polygon) {
                continue;
            }
            let into = match feature_class(f, layer) {
                Some("ocean") => &mut out.ocean,
                Some("lake") => &mut out.lake,
                _ => continue,
            };
            let rings = decode_rings(&f.geometry);
            if !rings.is_empty() {
                into.push(rings);
            }
        }
    }
    Ok(out)
}

/// MVT polygon commands → rings in tile units, those of three or more vertices.
///
/// Not [`crate::mvt::decode_geometry`]: that maps to WGS84, while a vector tile
/// and a terrain tile share one Web-Mercator grid, so tile units convert to
/// samples by a scale and an offset, exactly.
fn decode_rings(cmds: &[u32]) -> Rings {
    let mut rings = Rings::new();
    let mut ring: Vec<(f64, f64)> = Vec::new();
    let (mut x, mut y) = (0i64, 0i64);
    let mut finish = |ring: &mut Vec<(f64, f64)>| {
        if ring.len() >= 3 {
            rings.push(std::mem::take(ring));
        } else {
            ring.clear();
        }
    };
    let mut i = 0;
    while i < cmds.len() {
        let (id, count) = (cmds[i] & 7, (cmds[i] >> 3) as usize);
        i += 1;
        match id {
            1 | 2 => {
                for _ in 0..count {
                    let Some(&[dx, dy]) = cmds.get(i..i + 2).and_then(|s| s.first_chunk()) else { break };
                    if id == 1 {
                        finish(&mut ring);
                    }
                    x += zigzag(dx) as i64;
                    y += zigzag(dy) as i64;
                    ring.push((x as f64, y as f64));
                    i += 2;
                }
            }
            7 => finish(&mut ring),
            _ => break, // not a polygon command: nothing after it can be read
        }
    }
    finish(&mut ring);
    rings
}

/// Set *mask* to *value* at every sample the feature reaches: all its rings
/// together, even-odd, plus the samples an outline runs through.
fn fill(mask: &mut [bool], edge: usize, rings: &Rings, k: f64, ox: f64, oy: f64, value: bool) {
    let e = edge as f64;
    // Off the tile: nothing to set. One vector tile serves 16 terrain tiles and
    // may hold thousands of small lakes.
    let (mut x0, mut x1, mut y0, mut y1) = (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    for &(x, y) in rings.iter().flatten() {
        (x0, x1, y0, y1) = (x0.min(x), x1.max(x), y0.min(y), y1.max(y));
    }
    if x1 * k - ox < 0.0 || x0 * k - ox >= e || y1 * k - oy < 0.0 || y0 * k - oy >= e {
        return;
    }
    // `[a, b)` as clamped columns; an f64 below 0 or NaN saturates to 0
    let cols = |a: f64, b: f64| (a.max(0.0) as usize, b.min(e) as usize);
    let mut rows: Vec<Vec<f64>> = vec![Vec::new(); edge];
    for ring in rings {
        let px = |v: (f64, f64)| (v.0 * k - ox, v.1 * k - oy);
        let mut prev = px(ring[ring.len() - 1]);
        for &v in ring {
            let cur = px(v);
            let ((xl, yl), (xh, yh)) = if prev.1 < cur.1 { (prev, cur) } else { (cur, prev) };
            let slope = if yh > yl { (xh - xl) / (yh - yl) } else { 0.0 };
            // the outline: the samples it runs through, row by row
            let (o0, o1) = (yl.floor().max(0.0), yh.floor().min(e - 1.0));
            let mut r = o0;
            while r <= o1 {
                let (a, b) = if yh > yl {
                    (xl + (yl.max(r) - yl) * slope, xl + (yh.min(r + 1.0) - yl) * slope)
                } else {
                    (xl, xh)
                };
                let (c0, c1) = cols(a.min(b).floor(), a.max(b).floor() + 1.0);
                if c1 > c0 {
                    let at = r as usize * edge;
                    mask[at + c0..at + c1].fill(value);
                }
                r += 1.0;
            }
            // the inside: where it crosses the rows' centre lines
            let (r0, r1) = cols((yl - 0.5).ceil(), (yh - 0.5).ceil());
            for (r, xs) in rows.iter_mut().enumerate().take(r1).skip(r0) {
                xs.push(xl + (r as f64 + 0.5 - yl) * slope);
            }
            prev = cur;
        }
    }
    for (r, xs) in rows.iter_mut().enumerate() {
        xs.sort_unstable_by(f64::total_cmp);
        for pair in xs.chunks_exact(2) {
            let (c0, c1) = cols((pair[0] - 0.5).ceil(), (pair[1] - 0.5).ceil());
            if c1 > c0 {
                mask[r * edge + c0..r * edge + c1].fill(value);
            }
        }
    }
}

/// Where terrain tile *t* has real sea, one flag per sample of its
/// `edge` × `edge` grid, from the vector tile *v* ([`sea_tile_for`]). `None`
/// when it has none.
pub fn sea_mask(p: &SeaPolygons, v: TileId, t: TileId, edge: usize) -> Option<Vec<bool>> {
    if p.ocean.is_empty() || edge == 0 {
        return None;
    }
    let n = (1u64 << (t.0 - v.0)) as f64;
    let e = edge as f64;
    let k = (e * n) / p.extent; // samples per tile unit
    let ox = (t.1 as f64 - v.1 as f64 * n) * e;
    let oy = (t.2 as f64 - v.2 as f64 * n) * e;
    let mut mask = vec![false; edge * edge];
    for rings in &p.ocean {
        fill(&mut mask, edge, rings, k, ox, oy, true);
    }
    if mask.contains(&true) {
        for rings in &p.lake {
            fill(&mut mask, edge, rings, k, ox, oy, false);
        }
    }
    mask.contains(&true).then_some(mask)
}

/// Is any sample below 0 m, i.e. is the tile's vector tile worth a request?
pub fn has_below_zero(grid: &[f32]) -> bool {
    grid.iter().any(|&h| h < 0.0)
}

/// Raise the real sea in *grid* to 0 m; returns how many samples that changed.
/// A void at sea (the source's −32768 m) is sea as well.
pub fn level_sea(grid: &mut [f32], mask: &[bool]) -> usize {
    let mut n = 0;
    for (h, _) in grid.iter_mut().zip(mask).filter(|(h, &sea)| sea && **h < 0.0) {
        *h = 0.0;
        n += 1;
    }
    n
}
