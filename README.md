# gdal2tiles-rs

A pure-Rust rewrite of [`gdal2tiles-leaflet`](../gdal2tiles-leaflet) — generates
an XYZ/TMS raster tile pyramid from a plain image, for use with
[Leaflet](https://leafletjs.com).

## Why a rewrite

The original `gdal2tiles.py` is Python 2-era code that needs the `osgeo`
(GDAL/OSR) Python bindings. Those bindings are painful to install and the
script no longer runs on a modern system (GDAL isn't even installed here).

This fork only ever cared about the **`raster` profile** — treating an image as
a flat 2D map for Leaflet. That needs *no* geospatial stack at all, just image
resampling and tiling. So this rewrite is **GDAL-free**: a single static binary,
`cargo build --release`, done.

> Mercator/geodetic profiles are intentionally **not** ported — they require
> GDAL warping/CRS support. Run with `-p raster` (the default here).

## Benchmark

Same image, same flags (`-l -p raster -z 0-5 -w none`), same 1022-tile output
(z0–z5) — pixel-identical to the Python reference within resampling rounding
(≤3/255 per channel, mean abs diff 0.04; see [Faithfulness](#faithfulness)) — on
an **Apple M5 (10 cores)**. The Rust binary runs
natively; the Python reference (`gdal2tiles.py` and
`gdal2tiles-multiprocess.py`, which need the GDAL bindings) runs in the official
`ghcr.io/osgeo/gdal:ubuntu-full-latest` container on the same machine. Median of
3 runs, container startup amortized:

| Tool | Threads | Median | vs. Python |
|------|---------|--------|------------|
| **gdal2tiles-rs** | all cores | **0.30 s** | **≈22× faster** |
| gdal2tiles-rs | 1 (`-j 1`) | 1.02 s | ≈6× faster |
| gdal2tiles.py | 1 | 6.50 s | 1× (baseline) |
| gdal2tiles-multiprocess.py | 10 | 6.37 s | ≈1× |

Input: `gdal2tiles-leaflet/test/karta.jpg`, 3831×3101 (~12 MP). Even pinned to a
single thread the Rust port is ~6× faster than the Python script; ~22× with all
cores. The old `gdal2tiles-multiprocess.py` shows no speedup over the
single-process script on this workload — `gdal2tiles-rs` parallelizes by default
via `rayon`.

Reproduce:

```sh
# Rust (host)
gdal2tiles -l -p raster -z 0-5 -w none karta.jpg out/

# Python reference (in Docker — no local GDAL needed)
docker run --rm -v "$PWD":/data -w /data ghcr.io/osgeo/gdal:ubuntu-full-latest \
  python3 gdal2tiles.py -l -p raster -z 0-5 -w none karta.jpg /data/out
```

## Install

Prebuilt binaries for Linux, macOS, and Windows are attached to every
[GitHub release](https://github.com/Suro4ek/gdal2tiles-rs/releases).

### Linux

Pick the archive matching your CPU — `x86_64` for most machines, `aarch64` for
ARM servers / Raspberry Pi — then drop the binary into your `PATH`:

```sh
# x86_64 (amd64)
VERSION=v0.3.0
curl -L https://github.com/Suro4ek/gdal2tiles-rs/releases/download/$VERSION/gdal2tiles-$VERSION-x86_64-unknown-linux-gnu.tar.gz \
  | tar xz
sudo install gdal2tiles-$VERSION-x86_64-unknown-linux-gnu/gdal2tiles /usr/local/bin/
```

For ARM64, swap the target:

```sh
# aarch64 (arm64)
VERSION=v0.3.0
curl -L https://github.com/Suro4ek/gdal2tiles-rs/releases/download/$VERSION/gdal2tiles-$VERSION-aarch64-unknown-linux-gnu.tar.gz \
  | tar xz
sudo install gdal2tiles-$VERSION-aarch64-unknown-linux-gnu/gdal2tiles /usr/local/bin/
```

Then verify:

```sh
gdal2tiles --help
```

## Build

Or build from source (needs a [Rust toolchain](https://rustup.rs)):

```sh
cargo build --release
# binary: target/release/gdal2tiles
```

## Usage

Drop-in compatible with the documented gdal2tiles-leaflet invocation:

```sh
gdal2tiles -l -p raster -z 0-5 -w none <image> <tilesdir>
```

| Flag | Meaning |
|------|---------|
| `-l, --leaflet` | 0,0 at the top-left (NW) corner — for Leaflet. Without it: TMS (SW origin). |
| `-p, --profile` | Only `raster` (default). |
| `-z, --zoom` | `2-5` or `10`. A max below native zoom is bumped up, like the original. |
| `-r, --resampling` | `average` (default), `near`, `bilinear`, `cubic`, `cubicspline`, `lanczos`, `antialias`. |
| `-w, --webviewer` | `all` (default), `leaflet`, `openlayers`, `none`. |
| `-t, --title` | Map title (defaults to input filename). |
| `-e, --resume` | Generate only missing tiles. |
| `-j, --processes` | Worker threads (0 = all cores). Replaces `gdal2tiles-multiprocess.py`. |
| `-v, --verbose` | Verbose output. |
| `--tilesize` | Tile size in px (default 256). |

Input: any format the `image` crate decodes (PNG, JPEG, TIFF, BMP, GIF, WebP).
Output: `{out}/{z}/{x}/{y}.png`, plus `tilemapresource.xml` and a self-contained
`leaflet.html` viewer (uses `L.CRS.Simple`, the working equivalent of the
`leaflet-rastercoords` setup the old README pointed at).

## Faithfulness

The pyramid geometry (`nativezoom`, per-zoom tile grid, source crop windows,
partial-edge placement, leaflet vs. TMS y-origin, 4-child overview assembly)
is a line-for-line port of the `raster` branch of `gdal2tiles.py`, so output
matches the reference tool. Verified empirically: tiling `karta.jpg`
(3831×3101) at z0–5 and comparing all 1022 tiles to the Python reference
(decoded and diffed per channel via GDAL), every tile matches to within
**3/255** (mean absolute difference **0.04**) — pure resampling rounding, and
visually indistinguishable. Differences, all improvements:

- Images smaller than one tile no longer crash (the old script raised
  `IndexError`); they become a single zoom-0 tile.
- `--resampling average` uses an exact 2×2 box average (matches GDAL
  `RegenerateOverview('average')`).
- Parallel by default via `rayon` (no separate multiprocess script).

MIT licensed. Original algorithm © 2008 Klokan Petr Pridal, © 2010-2013 Even Rouault.
