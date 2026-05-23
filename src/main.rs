// gdal2tiles-rs — pure-Rust rewrite of gdal2tiles-leaflet.
//
// This is a faithful port of the `raster` profile of gdal2tiles.py
// (Klokan Petr Pridal / Even Rouault, MIT) — the only profile this
// `-leaflet` fork actually targets. The mercator/geodetic profiles need
// GDAL reprojection and are intentionally out of scope: the whole point of
// this rewrite is to drop the GDAL dependency that made the old script
// unrunnable. Plain 2D raster tiling needs no geospatial stack at all.

use clap::Parser;
use image::{imageops::FilterType, ImageBuffer, Rgba, RgbaImage};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const RESAMPLING: &[&str] = &[
    "average",
    "near",
    "bilinear",
    "cubic",
    "cubicspline",
    "lanczos",
    "antialias",
];
const WEBVIEWERS: &[&str] = &["all", "leaflet", "openlayers", "none"];

#[derive(Parser, Debug)]
#[command(
    name = "gdal2tiles",
    version,
    about = "Generate an XYZ/TMS raster tile pyramid for Leaflet (pure Rust, no GDAL)."
)]
struct Cli {
    /// Tile cutting profile. Only `raster` is supported (this is the leaflet fork).
    #[arg(short = 'p', long, default_value = "raster")]
    profile: String,

    /// Resampling method (average,near,bilinear,cubic,cubicspline,lanczos,antialias)
    #[arg(short = 'r', long, default_value = "average")]
    resampling: String,

    /// Zoom levels to render (format: '2-5' or '10').
    #[arg(short = 'z', long)]
    zoom: Option<String>,

    /// Resume mode. Generate only missing files.
    #[arg(short = 'e', long)]
    resume: bool,

    /// Set 0,0 to the top-left (North-West) corner. For use with Leaflet.
    #[arg(short = 'l', long)]
    leaflet: bool,

    /// Print status messages to stdout.
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Web viewer to generate (all,leaflet,openlayers,none) - default 'all'
    #[arg(short = 'w', long, default_value = "all")]
    webviewer: String,

    /// Title of the map (defaults to the input filename).
    #[arg(short = 't', long)]
    title: Option<String>,

    /// Tile size in pixels.
    #[arg(long, default_value_t = 256)]
    tilesize: u32,

    /// Number of worker threads (0 = all cores). Replaces gdal2tiles-multiprocess.
    #[arg(short = 'j', long, default_value_t = 0)]
    processes: usize,

    /// Input raster image (PNG, JPEG, TIFF, BMP, GIF, WebP, ...).
    input: PathBuf,

    /// Output tiles directory (defaults to <input-stem>).
    output: Option<PathBuf>,
}

/// log2 computed exactly as gdal2tiles.py does it (log10(x)/log10(2)),
/// so the pyramid geometry matches the reference tool.
fn log2(x: f64) -> f64 {
    x.log10() / 2.0_f64.log10()
}

struct Pyramid {
    width: i64,
    height: i64,
    tilesize: i64,
    nativezoom: i64,
    tminz: i64,
    tmaxz: i64,
    /// per-zoom (tminx, tminy, tmaxx, tmaxy)
    tminmax: Vec<(i64, i64, i64, i64)>,
    /// per-zoom source-pixel tile size = ceil(2^(nativezoom-z) * tilesize)
    tsize: Vec<i64>,
}

impl Pyramid {
    fn new(width: i64, height: i64, ts: i64, zoom: &Option<String>) -> Result<Self, String> {
        // nativezoom = ceil(max(log2(W/ts), log2(H/ts))).
        // Clamp to >= 0: the original Python crashed (IndexError) on images
        // smaller than one tile; treating that as a single zoom-0 tile is the
        // sane, working behaviour.
        let nz_f = log2(width as f64 / ts as f64)
            .ceil()
            .max(log2(height as f64 / ts as f64).ceil());
        let nativezoom = (nz_f as i64).max(0);

        let (zmin, zmax) = parse_zoom(zoom)?;
        let tminz = zmin.unwrap_or(0).max(0);
        // Mirrors gdal2tiles: a too-low max zoom is bumped up to native zoom.
        let tmaxz = match zmax {
            Some(m) if m >= nativezoom => m,
            Some(_) => nativezoom,
            None => nativezoom,
        };
        if tminz > tmaxz {
            return Err(format!(
                "min zoom ({tminz}) is greater than max zoom ({tmaxz})"
            ));
        }

        let mut tminmax = Vec::with_capacity((tmaxz + 1) as usize);
        let mut tsize = Vec::with_capacity((tmaxz + 1) as usize);
        for tz in 0..=tmaxz {
            let tsf = 2.0_f64.powi((nativezoom - tz) as i32) * ts as f64;
            let tmaxx = (width as f64 / tsf).ceil() as i64 - 1;
            let tmaxy = (height as f64 / tsf).ceil() as i64 - 1;
            tminmax.push((0, 0, tmaxx.max(0), tmaxy.max(0)));
            tsize.push(tsf.ceil() as i64);
        }

        Ok(Pyramid {
            width,
            height,
            tilesize: ts,
            nativezoom,
            tminz,
            tmaxz,
            tminmax,
            tsize,
        })
    }
}

fn parse_zoom(z: &Option<String>) -> Result<(Option<i64>, Option<i64>), String> {
    let Some(z) = z else { return Ok((None, None)) };
    let parse = |s: &str| s.trim().parse::<i64>().map_err(|_| format!("bad zoom '{z}'"));
    match z.split_once('-') {
        Some((a, b)) => Ok((Some(parse(a)?), Some(parse(b)?))),
        None => {
            let v = parse(z)?;
            Ok((Some(v), Some(v)))
        }
    }
}

fn filter_for(resampling: &str) -> FilterType {
    match resampling {
        "near" => FilterType::Nearest,
        "bilinear" => FilterType::Triangle,
        "cubic" | "cubicspline" => FilterType::CatmullRom,
        "lanczos" | "antialias" => FilterType::Lanczos3,
        _ => FilterType::Triangle, // 'average' handled by box_downsample
    }
}

/// Exact 2:1 box average (matches GDAL RegenerateOverview 'average'),
/// used for overview tiles when --resampling=average (the default).
fn box_downsample(src: &RgbaImage, ts: u32) -> RgbaImage {
    let mut out = RgbaImage::new(ts, ts);
    for oy in 0..ts {
        for ox in 0..ts {
            let mut acc = [0u32; 4];
            for dy in 0..2 {
                for dx in 0..2 {
                    let p = src.get_pixel(ox * 2 + dx, oy * 2 + dy).0;
                    for c in 0..4 {
                        acc[c] += p[c] as u32;
                    }
                }
            }
            out.put_pixel(
                ox,
                oy,
                Rgba([
                    (acc[0] / 4) as u8,
                    (acc[1] / 4) as u8,
                    (acc[2] / 4) as u8,
                    (acc[3] / 4) as u8,
                ]),
            );
        }
    }
    out
}

fn tile_path(out: &Path, z: i64, x: i64, y: i64) -> PathBuf {
    out.join(z.to_string())
        .join(x.to_string())
        .join(format!("{y}.png"))
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(&cli) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(cli: &Cli) -> Result<(), String> {
    if cli.profile != "raster" {
        return Err(format!(
            "profile '{}' is not supported. This is the Leaflet fork: only 'raster' \
             is implemented (mercator/geodetic need GDAL reprojection). Use -p raster.",
            cli.profile
        ));
    }
    if !RESAMPLING.contains(&cli.resampling.as_str()) {
        return Err(format!(
            "unknown resampling '{}' (choose from: {})",
            cli.resampling,
            RESAMPLING.join(",")
        ));
    }
    if !WEBVIEWERS.contains(&cli.webviewer.as_str()) {
        return Err(format!(
            "unknown webviewer '{}' (choose from: {})",
            cli.webviewer,
            WEBVIEWERS.join(",")
        ));
    }

    if cli.processes != 0 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(cli.processes)
            .build_global()
            .ok();
    }

    let output = cli.output.clone().unwrap_or_else(|| {
        PathBuf::from(
            cli.input
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "tiles".into()),
        )
    });
    let title = cli.title.clone().unwrap_or_else(|| {
        cli.input
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Map".into())
    });

    println!("Reading input: {}", cli.input.display());
    let src = image::open(&cli.input)
        .map_err(|e| format!("cannot open '{}': {e}", cli.input.display()))?
        .to_rgba8();
    let (w, h) = (src.width() as i64, src.height() as i64);
    if w == 0 || h == 0 {
        return Err("input image has zero size".into());
    }

    let pyr = Pyramid::new(w, h, cli.tilesize as i64, &cli.zoom)?;

    println!(
        "Input: {w}x{h}px  |  native zoom: {}  |  zoom levels: {}-{}  |  mode: {}",
        pyr.nativezoom,
        pyr.tminz,
        pyr.tmaxz,
        if cli.leaflet { "leaflet (NW origin)" } else { "TMS (SW origin)" }
    );
    if cli.verbose {
        for tz in pyr.tminz..=pyr.tmaxz {
            let (x0, y0, x1, y1) = pyr.tminmax[tz as usize];
            println!(
                "  z{tz}: tiles x[{x0}..{x1}] y[{y0}..{y1}] (src tile px = {})",
                pyr.tsize[tz as usize]
            );
        }
    }

    std::fs::create_dir_all(&output).map_err(|e| format!("mkdir {}: {e}", output.display()))?;

    generate_base_tiles(cli, &pyr, &src, &output)?;
    generate_overview_tiles(cli, &pyr, &output)?;
    generate_metadata(cli, &pyr, &output, &title)?;

    println!("\nDone. Tiles written to {}", output.display());
    Ok(())
}

fn generate_base_tiles(
    cli: &Cli,
    pyr: &Pyramid,
    src: &RgbaImage,
    output: &Path,
) -> Result<(), String> {
    let tz = pyr.tmaxz;
    let (tminx, tminy, tmaxx, tmaxy) = pyr.tminmax[tz as usize];
    let ts = pyr.tilesize;
    let tsu = ts as u32;
    let tsz = pyr.tsize[tz as usize];

    let coords: Vec<(i64, i64)> = (tminy..=tmaxy)
        .flat_map(|ty| (tminx..=tmaxx).map(move |tx| (tx, ty)))
        .collect();
    let total = coords.len() as u64;
    println!("Generating base tiles (z{tz}): {total} tiles");
    let done = AtomicU64::new(0);

    coords.par_iter().try_for_each(|&(tx, ty)| -> Result<(), String> {
        let tfile = tile_path(output, tz, tx, ty);
        if cli.resume && tfile.exists() {
            progress(&done, total, cli.verbose);
            return Ok(());
        }

        let rx = tx * tsz;
        let mut rxsize = if tx == tmaxx { pyr.width % tsz } else { 0 };
        if rxsize == 0 {
            rxsize = tsz;
        }
        let mut rysize = if ty == tmaxy { pyr.height % tsz } else { 0 };
        if rysize == 0 {
            rysize = tsz;
        }
        let ry = if cli.leaflet {
            ty * tsz
        } else {
            pyr.height - ty * tsz - rysize
        };

        let wxsize = (rxsize as f64 / tsz as f64 * ts as f64) as i64;
        let wysize = (rysize as f64 / tsz as f64 * ts as f64) as i64;
        let wx = 0i64;
        let wy = if !cli.leaflet && wysize != ts as i64 {
            ts as i64 - wysize
        } else {
            0
        };

        // Clamp the read window to the source (always in-bounds by
        // construction, but guard against rounding at the edges).
        let cw = rxsize.min(pyr.width - rx).max(0) as u32;
        let ch = rysize.min(pyr.height - ry).max(0) as u32;
        if cw == 0 || ch == 0 {
            progress(&done, total, cli.verbose);
            return Ok(());
        }
        let crop = image::imageops::crop_imm(src, rx as u32, ry as u32, cw, ch).to_image();

        // At base zoom GDAL uses the nearest-neighbour "direct" path; for the
        // common native case wxsize == cw so this is an identity copy.
        let piece = if wxsize as u32 == cw && wysize as u32 == ch {
            crop
        } else {
            image::imageops::resize(&crop, wxsize.max(1) as u32, wysize.max(1) as u32, FilterType::Nearest)
        };

        let mut tile: RgbaImage = ImageBuffer::from_pixel(tsu, tsu, Rgba([0, 0, 0, 0]));
        image::imageops::replace(&mut tile, &piece, wx, wy);

        write_tile(&tile, &tfile)?;
        progress(&done, total, cli.verbose);
        Ok(())
    })?;
    Ok(())
}

fn generate_overview_tiles(cli: &Cli, pyr: &Pyramid, output: &Path) -> Result<(), String> {
    if pyr.tmaxz - 1 < pyr.tminz {
        return Ok(());
    }
    let ts = pyr.tilesize;
    let tsu = ts as u32;
    let filter = filter_for(&cli.resampling);
    let use_box = cli.resampling == "average";

    for tz in (pyr.tminz..=pyr.tmaxz - 1).rev() {
        let (tminx, tminy, tmaxx, tmaxy) = pyr.tminmax[tz as usize];
        let (cminx, cminy, cmaxx, cmaxy) = pyr.tminmax[(tz + 1) as usize];
        let coords: Vec<(i64, i64)> = (tminy..=tmaxy)
            .flat_map(|ty| (tminx..=tmaxx).map(move |tx| (tx, ty)))
            .collect();
        let total = coords.len() as u64;
        println!("Generating overview tiles (z{tz}): {total} tiles");
        let done = AtomicU64::new(0);

        coords
            .par_iter()
            .try_for_each(|&(tx, ty)| -> Result<(), String> {
                let tfile = tile_path(output, tz, tx, ty);
                if cli.resume && tfile.exists() {
                    progress(&done, total, cli.verbose);
                    return Ok(());
                }

                let mut query: RgbaImage =
                    ImageBuffer::from_pixel(tsu * 2, tsu * 2, Rgba([0, 0, 0, 0]));
                for y in (2 * ty)..(2 * ty + 2) {
                    for x in (2 * tx)..(2 * tx + 2) {
                        if x < cminx || x > cmaxx || y < cminy || y > cmaxy {
                            continue;
                        }
                        let child = tile_path(output, tz + 1, x, y);
                        let Ok(cimg) = image::open(&child) else { continue };
                        let cimg = cimg.to_rgba8();
                        let posx = (x - 2 * tx) * ts as i64;
                        let posy = if cli.leaflet {
                            (y - 2 * ty) * ts as i64
                        } else {
                            // TMS: bottom child goes to the bottom half.
                            (1 - (y - 2 * ty)) * ts as i64
                        };
                        image::imageops::replace(&mut query, &cimg, posx, posy);
                    }
                }

                let tile = if use_box {
                    box_downsample(&query, tsu)
                } else {
                    image::imageops::resize(&query, tsu, tsu, filter)
                };
                write_tile(&tile, &tfile)?;
                progress(&done, total, cli.verbose);
                Ok(())
            })?;
    }
    Ok(())
}

fn write_tile(tile: &RgbaImage, path: &Path) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }
    tile.save(path)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn progress(done: &AtomicU64, total: u64, verbose: bool) {
    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
    if verbose {
        return;
    }
    let pct = (n as f64 / total as f64 * 100.0) as u32;
    print!("\r  {n}/{total} ({pct}%)   ");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    if n == total {
        println!();
    }
}

fn generate_metadata(
    cli: &Cli,
    pyr: &Pyramid,
    output: &Path,
    title: &str,
) -> Result<(), String> {
    // tilemapresource.xml is written unconditionally, like gdal2tiles.py.
    let tmr = output.join("tilemapresource.xml");
    if !(cli.resume && tmr.exists()) {
        std::fs::write(&tmr, tilemapresource_xml(pyr, title))
            .map_err(|e| format!("write {}: {e}", tmr.display()))?;
    }

    let want_leaflet = matches!(cli.webviewer.as_str(), "all" | "leaflet");
    if want_leaflet {
        let html = output.join("leaflet.html");
        if !(cli.resume && html.exists()) {
            std::fs::write(&html, leaflet_html(cli, pyr, title))
                .map_err(|e| format!("write {}: {e}", html.display()))?;
        }
        println!("Viewer: {}", output.join("leaflet.html").display());
    }
    Ok(())
}

fn tilemapresource_xml(pyr: &Pyramid, title: &str) -> String {
    let mut sets = String::new();
    for tz in pyr.tminz..=pyr.tmaxz {
        let units = 2f64.powi((pyr.nativezoom - tz) as i32);
        sets.push_str(&format!(
            "    <TileSet href=\"{tz}\" units-per-pixel=\"{units}\" order=\"{tz}\"/>\n"
        ));
    }
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<TileMap version="1.0.0" tilemapservice="http://tms.osgeo.org/1.0.0">
  <Title>{title}</Title>
  <Abstract></Abstract>
  <SRS></SRS>
  <BoundingBox minx="0.0" miny="0.0" maxx="{w}" maxy="{h}"/>
  <Origin x="0.0" y="0.0"/>
  <TileFormat width="{ts}" height="{ts}" mime-type="image/png" extension="png"/>
  <TileSets profile="raster">
{sets}  </TileSets>
</TileMap>
"#,
        title = title,
        w = pyr.width,
        h = pyr.height,
        ts = pyr.tilesize,
    )
}

/// Self-contained Leaflet viewer using L.CRS.Simple — the working equivalent
/// of the leaflet-rastercoords setup the old README pointed at.
fn leaflet_html(cli: &Cli, pyr: &Pyramid, title: &str) -> String {
    let tms = if cli.leaflet { "false" } else { "true" };
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<title>{title}</title>
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<link rel="stylesheet" href="https://unpkg.com/leaflet@1.9.4/dist/leaflet.css"/>
<script src="https://unpkg.com/leaflet@1.9.4/dist/leaflet.js"></script>
<style>html,body,#map{{height:100%;margin:0}}</style>
</head>
<body>
<div id="map"></div>
<script>
var img = [{w}, {h}];        // original image size
var tileSize = {ts};
var minZoom = {minz}, maxZoom = {maxz}, nativeZoom = {nz};

var map = L.map('map', {{ crs: L.CRS.Simple, minZoom: minZoom, maxZoom: maxZoom }});

// Map full-resolution image pixels onto Leaflet's CRS.Simple coordinates.
function project(x, y) {{
  return map.unproject([x, y], nativeZoom);
}}
var bounds = L.latLngBounds(project(0, 0), project(img[0], img[1]));

L.tileLayer('{{z}}/{{x}}/{{y}}.png', {{
  tileSize: tileSize,
  minZoom: minZoom,
  maxZoom: maxZoom,
  minNativeZoom: minZoom,
  maxNativeZoom: nativeZoom,
  tms: {tms},
  noWrap: true,
  bounds: bounds,
  attribution: '{title}'
}}).addTo(map);

map.fitBounds(bounds);
</script>
</body>
</html>
"#,
        title = title,
        w = pyr.width,
        h = pyr.height,
        ts = pyr.tilesize,
        minz = pyr.tminz,
        maxz = pyr.tmaxz,
        nz = pyr.nativezoom,
        tms = tms,
    )
}
