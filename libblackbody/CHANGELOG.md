# Unreleased

* FLIR `pip_geometry`: the stored crop end (`PiPX2`, `PiPY2`) is the last
  column/row included, not one past it. The crop was one pixel too small in
  each direction (e.g. 479 instead of 480 wide on a full-frame crop).

# 0.7.0 (2026-08-13)

* Decode from memory with `Thermogram::from_bytes`; every format struct also
  gained a `from_bytes` constructor and a `matches_magic` check.
* Picture-in-picture composites for Fluke zip-style is2 files (Ti400, Ti401P,
  TiS75+): `has_pip` and `picture_in_picture` now work on `FlukeThermogram`
* PiP is now a single shared compositor (`pip::composite`); formats implement
  only `pip_geometry`.
* Support for FLIR files that store their data in the opposite byte order,
  as written by cameras built on the FLIR Tau core (DJI Zenmuse XT, XTR, and
  some XT2 files). These previously failed to open.
* HTI / ToolTop files now open, including the visible light image and 
  measurements and metadata.
* IRG files now open, including metadata and the visible light image.

# 0.6.0 (2026-08-13)

Breaking changes:
* Temperatures are typed `uom::ThermodynamicTemperature` values instead of bare f32s
* `optical()` is renamed to `visual()`
* Image data is exposed as `imgref::Img` buffers

New:
* Fluke is2 support via the `serendip` crate, both older binary and newer zip-style files
* Decode 16-bit grayscale PNGs as thermograms (centikelvin)
* Export thermal data to 16-bit centikelvin PNG with `export_thermal_png`
* Access camera metadata and embedded measurements/markers, with per-measurement statistics
* Fluke thermograms use their embedded palette, if present
* `render_defaults` uses the embedded render range for FLIR and Fluke files, if present
* Optional `ndarray` feature for ndarray conversions

# 0.5.0 and earlier
* Added support for reading thermal FLIR data
* Added support for reading thermal TIFFs (single-banded ones)
* Added method to render thermal data to several palettes
