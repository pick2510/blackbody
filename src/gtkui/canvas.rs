//! The thermogram canvas: threaded rendering, the image draw function
//! (including measurement overlays), zoom, display modes (thermal, visible,
//! overlay), the temperature range scales, and the per-pixel temperature
//! tooltip.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gettextrs::gettext;
use gio::SimpleAction;
use glib::MainContext;
use glib::object::SendWeakRef;
use gtk4::prelude::*;
use gtk4::{EventControllerMotion, EventControllerScroll, EventControllerScrollFlags, Tooltip};
use imgref::ImgVec;
use rgb::RGB8;
use uom::si::f32::ThermodynamicTemperature;

use super::app_window::AppState;
use crate::domain::align::Adjust;
use crate::domain::edges;
use crate::domain::units::TempUnit;
use libblackbody::{Measurement, Thermogram, ThermogramTrait};

impl AppState {
    pub(super) fn connect_canvas(this: &Rc<Self>) {
        Self::connect_pixel_tooltip(this);
        Self::connect_mode_toggles(this);
        Self::connect_draw(this);
        Self::connect_range_scales(this);
        Self::connect_zoom(this);
        Self::connect_zoom_actions(this);
        Self::connect_pan(this);
        Self::connect_spot_hover(this);
        Self::connect_add_spot_click(this);
    }

    /// The latest rendered frame as a cairo surface. Drains the cross-thread
    /// slot at most once per frame; the returned clone is a refcount bump,
    /// not a pixel copy.
    pub(super) fn current_surface(&self) -> Option<cairo::ImageSurface> {
        if let Some((bgra, w, h)) = self.image_bgra.lock().unwrap().take() {
            let stride = w * 4;
            if let Ok(surface) =
                cairo::ImageSurface::create_for_data(bgra, cairo::Format::Rgb24, w, h, stride)
            {
                *self.image_surface.borrow_mut() = Some(surface);
            }
        }
        self.image_surface.borrow().clone()
    }

    pub(super) fn is_thermal_mode(&self) -> bool {
        self.ui.header.mode_group.active_name().as_deref() == Some("thermal")
    }

    pub(super) fn is_overlay_mode(&self) -> bool {
        self.ui.header.mode_group.active_name().as_deref() == Some("overlay")
    }

    /// Drop the displayed frame. Bumping the generation orphans any in-flight
    /// render thread, so a slow render of the previous file can't republish
    /// its frame afterwards.
    pub(super) fn clear_canvas(&self) {
        self.render_generation.fetch_add(1, Ordering::Relaxed);
        *self.image_bgra.lock().unwrap() = None;
        *self.image_surface.borrow_mut() = None;
        self.ui.canvas.image.queue_draw();
    }

    /// Render the current mode's image on a worker thread and publish the
    /// result to `image_bgra`. Render threads finish in arbitrary order (a
    /// slider drag spawns many); only the thread matching the latest
    /// generation may publish, otherwise a slow older render would overwrite
    /// a newer one.
    pub(super) fn draw_render_threaded(&self) {
        let Some(job) = self.render_job() else { return };
        let img_ref = SendWeakRef::from(self.ui.canvas.image.downgrade());
        let surface_arc = self.image_bgra.clone();
        let generation = self.render_generation.clone();
        let my_gen = generation.fetch_add(1, Ordering::Relaxed) + 1;

        std::thread::spawn(move || {
            if generation.load(Ordering::Relaxed) != my_gen {
                return; // superseded while queued; skip the expensive render
            }
            let image = job.run();
            let (w, h) = (image.width() as i32, image.height() as i32);
            let bgra = rgb_to_bgra(image);
            MainContext::default().invoke(move || {
                if generation.load(Ordering::Relaxed) != my_gen {
                    return; // a newer render already published
                }
                *surface_arc.lock().unwrap() = Some((bgra, w, h));
                if let Some(img) = img_ref.upgrade() {
                    img.queue_draw();
                }
            });
        });
    }

    /// Everything needed to render what the canvas shows, detached from the
    /// UI so it can run on a worker thread or be saved to a file.
    pub(super) fn render_job(&self) -> Option<RenderJob> {
        Some(RenderJob {
            thermogram: self.thermogram.borrow().clone()?,
            min: self.min_temp.get(),
            max: self.max_temp.get(),
            palette: self.active_palette.borrow().clone(),
            mode: RenderMode {
                thermal: self.is_thermal_mode(),
                pip: self.is_overlay_mode(),
                edge_opacity: self.edge_opacity.get(),
                adjust: self.effective_adjust(),
            },
        })
    }

    fn connect_pixel_tooltip(this: &Rc<Self>) {
        let that = this.clone();
        this.ui.canvas.image.set_has_tooltip(true);
        this.ui
            .canvas
            .image
            .connect_query_tooltip(move |_, x, y, _, tooltip| that.query_tooltip(x, y, tooltip));
    }

    fn query_tooltip(&self, x: i32, y: i32, tooltip: &Tooltip) -> bool {
        // Temperature readout only makes sense on the thermal render: the
        // visual and PiP images have different dimensions and geometry.
        if !self.is_thermal_mode() {
            return false;
        }
        let thermogram = self.thermogram.borrow();
        let Some(thermogram) = thermogram.as_ref() else { return false };

        let shape = thermogram.thermal_shape(); // [height, width]
        let image = &self.ui.canvas.image;
        let Some((ix, iy)) = widget_to_image(
            x as f64,
            y as f64,
            shape[1],
            shape[0],
            image.width() as f64,
            image.height() as f64,
        ) else {
            return false;
        };

        let temp = thermogram.thermal()[(ix, iy)];
        tooltip.set_text(Some(&self.temp_unit.get().format(temp)));
        true
    }

    fn connect_mode_toggles(this: &Rc<Self>) {
        let that = this.clone();
        this.ui.header.mode_group.connect_active_notify(move |_| {
            that.apply_mode();
            that.ensure_auto_alignment();
        });
    }

    /// Called when the active display mode changes.
    fn apply_mode(&self) {
        // The overlay renders thermal data too, so palette and range still apply.
        let uses_palette = self.is_thermal_mode() || self.is_overlay_mode();
        self.ui.palette.color_bar.set_sensitive(uses_palette);
        self.ui.osd.range_bar.set_visible(uses_palette);
        self.ui.header.palette_button.set_sensitive(uses_palette);

        // Re-render with the appropriate image
        self.draw_render_threaded();
        if uses_palette {
            self.ui.palette.color_bar.queue_draw();
        }
    }

    fn connect_draw(this: &Rc<Self>) {
        let that = this.clone();
        this.ui.canvas.image.set_draw_func(move |_, ctx, width, height| {
            that.draw_canvas(ctx, width, height);
        });
    }

    /// Scales the rendered image to fill the DrawingArea. In fit mode the
    /// area fills the viewport (hexpand/vexpand=true), so the image is scaled
    /// to fit. In zoom mode size_request sets the area to exactly the desired
    /// pixel size, so the image fills it 1:1.
    fn draw_canvas(&self, ctx: &cairo::Context, width: i32, height: i32) {
        let Some(surface) = self.current_surface() else { return };
        let (img_w, img_h) = (surface.width() as f64, surface.height() as f64);
        let (scale, off_x, off_y) = fit_transform(img_w, img_h, width as f64, height as f64);
        let _ = ctx.save();
        ctx.translate(off_x, off_y);
        ctx.scale(scale, scale);
        let _ = ctx.set_source_surface(&surface, 0.0, 0.0);
        let _ = ctx.paint();
        let _ = ctx.restore();

        // ponytail: measurement coords are thermal pixels, which map onto the
        // thermal render only; add the PiP transform if overlays are wanted there.
        if !self.spots_interactive() {
            return;
        }
        let thermogram = self.thermogram.borrow();
        let Some(thermogram) = thermogram.as_ref() else { return };
        // The render may be upscaled (edge overlay), so map from thermal
        // pixels rather than from the surface's own pixels.
        let shape = thermogram.thermal_shape();
        let (scale, off_x, off_y) =
            fit_transform(shape[1] as f64, shape[0] as f64, width as f64, height as f64);
        let measurements = self.measurements.borrow();
        draw_measurement_overlay(ctx, &measurements, scale, off_x, off_y);
        let size = (width as f64, height as f64);
        let transform = (scale, off_x, off_y);
        draw_spot_labels(ctx, thermogram, &measurements, self.temp_unit.get(), transform, size);
    }

    /// Measurements are drawn, and spots can be dragged, only on the thermal
    /// render with the overlay switched on.
    fn spots_interactive(&self) -> bool {
        self.draw_measurements.get() && self.is_thermal_mode()
    }

    /// Index of the spot whose crosshair is under the image-widget position
    /// (x, y), preferring the nearest when several overlap.
    fn spot_at(&self, x: f64, y: f64) -> Option<usize> {
        if !self.spots_interactive() {
            return None;
        }
        let thermogram = self.thermogram.borrow();
        let shape = thermogram.as_ref()?.thermal_shape(); // [height, width]
        let image = &self.ui.canvas.image;
        let (scale, off_x, off_y) = fit_transform(
            shape[1] as f64,
            shape[0] as f64,
            image.width() as f64,
            image.height() as f64,
        );
        let radius = spot_arm(scale) + 4.0;
        self.measurements
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(i, m)| match m {
                Measurement::Spot { x: sx, y: sy, .. } => {
                    let cx = off_x + (*sx as f64 + 0.5) * scale;
                    let cy = off_y + (*sy as f64 + 0.5) * scale;
                    Some((i, (cx - x).hypot(cy - y)))
                }
                _ => None,
            })
            .filter(|&(_, d)| d <= radius)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    /// Move spot `idx` to the thermal pixel under the image-widget position
    /// (x, y), clamped to the image so a drag past the edge pins it there.
    fn move_spot(&self, idx: usize, x: f64, y: f64) {
        let shape = {
            let thermogram = self.thermogram.borrow();
            let Some(t) = thermogram.as_ref() else { return };
            t.thermal_shape()
        };
        let image = &self.ui.canvas.image;
        let (nx, ny) = widget_to_image_clamped(
            x,
            y,
            shape[1],
            shape[0],
            image.width() as f64,
            image.height() as f64,
        );
        {
            let mut ms = self.measurements.borrow_mut();
            let Some(Measurement::Spot { x: sx, y: sy, .. }) = ms.get_mut(idx) else { return };
            if (*sx, *sy) == (nx as u32, ny as u32) {
                return;
            }
            (*sx, *sy) = (nx as u32, ny as u32);
        }
        self.update_measurement_row(idx);
        image.queue_draw();
    }

    /// A point in scrolled-window coordinates, in image-widget coordinates.
    fn sw_to_image(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let canvas = &self.ui.canvas;
        let p = canvas
            .scrolled_window
            .compute_point(&canvas.image, &gtk4::graphene::Point::new(x as f32, y as f32))?;
        Some((p.x() as f64, p.y() as f64))
    }

    fn connect_range_scales(this: &Rc<Self>) {
        let slider = &this.ui.osd.range_slider;
        slider.attach_bubble(&this.ui.canvas.overlay);
        let that = this.clone();
        slider.connect_changed(move |min, max| {
            that.min_temp.set(min);
            that.max_temp.set(max);
            that.draw_render_threaded();
            that.ui.palette.color_bar.queue_draw();
        });
    }

    /// Ctrl+scroll → zoom; plain scroll → pan (handled by ScrolledWindow)
    fn connect_zoom(this: &Rc<Self>) {
        let that = this.clone();
        let ctrl = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
        ctrl.connect_scroll(move |_, _dx, dy| {
            that.zoom_step(dy);
            glib::Propagation::Stop
        });
        this.ui.canvas.scrolled_window.add_controller(ctrl);

        // Track the pointer for cursor-anchored zooming.
        let that = this.clone();
        let motion = EventControllerMotion::new();
        motion.connect_motion(move |_, x, y| {
            that.mouse_pos.set((x, y));
        });
        this.ui.canvas.scrolled_window.add_controller(motion);
    }

    /// Drag a spot to move it; drag anywhere else to pan, as an alternative
    /// to the scrollbars. The adjustments clamp to their bounds, so in fit
    /// mode (or when the image is smaller than the viewport) panning is a
    /// harmless no-op.
    fn connect_pan(this: &Rc<Self>) {
        let drag = gtk4::GestureDrag::new();
        // Pan: scroll position at drag start. Spot drag: pointer position at
        // drag start, in scrolled-window coordinates, so it stays valid if
        // the view scrolls mid-drag.
        let start = Rc::new(Cell::new((0.0, 0.0)));
        // Whether this gesture began on a spot. Kept apart from
        // `dragged_spot`, which a file load or removal may clear mid-drag:
        // the rest of such a gesture must then do nothing, not pan.
        let spot_drag = Rc::new(Cell::new(false));

        let that = this.clone();
        let start_pos = start.clone();
        let is_spot_drag = spot_drag.clone();
        drag.connect_drag_begin(move |_, x, y| {
            let spot = that.sw_to_image(x, y).and_then(|(ix, iy)| that.spot_at(ix, iy));
            is_spot_drag.set(spot.is_some());
            if let Some(idx) = spot {
                that.dragged_spot.set(Some(idx));
                start_pos.set((x, y));
                that.apply_cursor();
                return;
            }
            let sw = &that.ui.canvas.scrolled_window;
            start_pos.set((sw.hadjustment().value(), sw.vadjustment().value()));
        });

        let that = this.clone();
        let is_spot_drag = spot_drag.clone();
        drag.connect_drag_update(move |_, dx, dy| {
            let (x0, y0) = start.get();
            if is_spot_drag.get() {
                if let (Some(idx), Some((ix, iy))) =
                    (that.dragged_spot.get(), that.sw_to_image(x0 + dx, y0 + dy))
                {
                    that.move_spot(idx, ix, iy);
                }
                return;
            }
            let sw = &that.ui.canvas.scrolled_window;
            sw.hadjustment().set_value(x0 - dx);
            sw.vadjustment().set_value(y0 - dy);
        });

        let that = this.clone();
        drag.connect_drag_end(move |_, _, _| {
            spot_drag.set(false);
            if that.dragged_spot.take().is_some() {
                that.apply_cursor();
            }
        });

        // Show the open hand whenever the image can be dragged. The bounds
        // of the adjustments change on zoom, image load and window resize,
        // all of which emit "changed" after the layout pass — unlike calling
        // this directly from apply_zoom, which would read stale bounds.
        let sw = &this.ui.canvas.scrolled_window;
        for adj in [sw.hadjustment(), sw.vadjustment()] {
            let that = this.clone();
            adj.connect_changed(move |_| that.apply_cursor());
        }

        sw.add_controller(drag);
    }

    /// Track whether the pointer is over a spot, to show the move cursor.
    fn connect_spot_hover(this: &Rc<Self>) {
        let motion = EventControllerMotion::new();
        let that = this.clone();
        motion.connect_motion(move |_, x, y| {
            if that.dragged_spot.get().is_some() {
                return; // keep the move cursor for the whole drag
            }
            let hover = that.spot_at(x, y).is_some();
            if hover != that.hover_spot.replace(hover) {
                that.apply_cursor();
            }
        });
        let that = this.clone();
        motion.connect_leave(move |_| {
            if that.hover_spot.replace(false) {
                that.apply_cursor();
            }
        });
        this.ui.canvas.image.add_controller(motion);
    }

    /// Double-clicking the thermal image adds a spot under the pointer.
    fn connect_add_spot_click(this: &Rc<Self>) {
        let click = gtk4::GestureClick::new();
        let that = this.clone();
        click.connect_pressed(move |_, n_press, x, y| {
            if n_press != 2 || !that.is_thermal_mode() || that.spot_at(x, y).is_some() {
                return;
            }
            let shape = {
                let thermogram = that.thermogram.borrow();
                let Some(t) = thermogram.as_ref() else { return };
                t.thermal_shape()
            };
            let image = &that.ui.canvas.image;
            let (w, h) = (image.width() as f64, image.height() as f64);
            if let Some((ix, iy)) = widget_to_image(x, y, shape[1], shape[0], w, h) {
                that.add_spot(ix as u32, iy as u32);
                that.hover_spot.set(true);
                that.apply_cursor();
            }
        });
        this.ui.canvas.image.add_controller(click);
    }

    /// The move cursor over (or while dragging) a spot, else the open hand
    /// when panning is possible, else the default. Set on the drawing area as
    /// well as the viewport: during a drag the implicit pointer grab resolves
    /// the cursor from the widget that took the press (the drawing area), so
    /// it must live there too or it reverts to the arrow mid-drag.
    fn apply_cursor(&self) {
        let on_spot = self.hover_spot.get() || self.dragged_spot.get().is_some();
        let cursor = if on_spot {
            move_cursor()
        } else if self.can_pan() {
            grab_cursor()
        } else {
            None
        };
        self.ui.canvas.scrolled_window.set_cursor(cursor.as_ref());
        self.ui.canvas.image.set_cursor(cursor.as_ref());
    }

    /// Whether the image overflows the viewport in either direction.
    fn can_pan(&self) -> bool {
        let sw = &self.ui.canvas.scrolled_window;
        let overflows = |adj: gtk4::Adjustment| adj.upper() - adj.lower() > adj.page_size() + 0.5;
        overflows(sw.hadjustment()) || overflows(sw.vadjustment())
    }

    /// One scroll notch: 5% zoom per unit, keeping the image point under the
    /// cursor stationary.
    fn zoom_step(&self, dy: f64) {
        let old_factor = self.effective_zoom_factor();
        let new_factor = (old_factor * 1.05_f64.powf(-dy)).clamp(0.1, 10.0);
        self.zoom_fit.set(false);
        self.zoom_factor.set(new_factor);
        self.keep_cursor_anchored(old_factor, new_factor);
        self.apply_zoom();
    }

    /// Effective zoom factor before a zoom step; fit mode needs its ratio computed.
    fn effective_zoom_factor(&self) -> f64 {
        if !self.zoom_fit.get() {
            return self.zoom_factor.get();
        }
        self.logical_image_size()
            .map(|(w, h)| {
                let vw = self.ui.canvas.scrolled_window.width() as f64;
                let vh = self.ui.canvas.scrolled_window.height() as f64;
                (vw / w).min(vh / h)
            })
            .unwrap_or(1.0)
    }

    /// The size zoom percentages refer to: the thermal resolution in thermal
    /// mode (whose render the edge overlay may upscale), else the frame's own.
    fn logical_image_size(&self) -> Option<(f64, f64)> {
        if self.is_thermal_mode()
            && let Some(t) = self.thermogram.borrow().as_ref()
        {
            let shape = t.thermal_shape();
            return Some((shape[1] as f64, shape[0] as f64));
        }
        self.current_surface().map(|s| (s.width() as f64, s.height() as f64))
    }

    /// Adjust the scroll position so the image point under the cursor stays
    /// under the cursor across the zoom change.
    fn keep_cursor_anchored(&self, old_factor: f64, new_factor: f64) {
        let (mx, my) = self.mouse_pos.get();
        let hadj = self.ui.canvas.scrolled_window.hadjustment();
        let vadj = self.ui.canvas.scrolled_window.vadjustment();
        // Image-space point under the cursor before zoom.
        let img_x = hadj.value() + mx;
        let img_y = vadj.value() + my;
        let ratio = new_factor / old_factor;

        // Pre-expand the adjustment bounds to the new image size so that
        // set_value below is not clamped to the old (smaller) upper.
        // The layout pass will confirm the same values from set_size_request.
        if let Some((w, h)) = self.logical_image_size() {
            hadj.set_upper((w * new_factor).ceil());
            vadj.set_upper((h * new_factor).ceil());
        }
        hadj.set_value(img_x * ratio - mx);
        vadj.set_value(img_y * ratio - my);
    }

    fn apply_zoom(&self) {
        let image = &self.ui.canvas.image;
        if self.zoom_fit.get() {
            image.set_halign(gtk4::Align::Fill);
            image.set_valign(gtk4::Align::Fill);
            image.set_size_request(-1, -1);
            self.ui.osd.zoom_label.set_text(&gettext("Fit"));
        } else {
            let factor = self.zoom_factor.get();
            if let Some((w, h)) = self.logical_image_size() {
                let (w, h) = ((w * factor) as i32, (h * factor) as i32);
                // Center within the viewport so the image doesn't stretch to fill it.
                // The viewport always allocates max(natural, viewport_size); halign=center
                // keeps the DrawingArea at its natural (= size_request) size within that.
                image.set_halign(gtk4::Align::Center);
                image.set_valign(gtk4::Align::Center);
                image.set_size_request(w, h);
            }
            self.ui.osd.zoom_label.set_text(&format!("{}%", (factor * 100.0).round() as u32));
        }
    }

    fn connect_zoom_actions(this: &Rc<Self>) {
        let that = this.clone();
        let set_zoom = SimpleAction::new("set-zoom", Some(glib::VariantTy::new("i").unwrap()));
        set_zoom.connect_activate(move |_, param| {
            let pct = param.and_then(|v| v.get::<i32>()).unwrap_or(100);
            that.zoom_fit.set(false);
            that.zoom_factor.set(pct as f64 / 100.0);
            that.apply_zoom();
        });
        this.ui.window.add_action(&set_zoom);

        let that = this.clone();
        let zoom_fit = SimpleAction::new("zoom-fit", None);
        zoom_fit.connect_activate(move |_, _| {
            that.zoom_fit.set(true);
            that.apply_zoom();
        });
        this.ui.window.add_action(&zoom_fit);
    }
}

/// The open-hand cursor, falling back to the legacy X11 name "openhand" for
/// themes that don't ship the CSS name. `set_cursor_from_name` alone would
/// fall back to the arrow, which reads as "dragging is not possible".
fn grab_cursor() -> Option<gtk4::gdk::Cursor> {
    use gtk4::gdk::Cursor;
    let fallback = Cursor::from_name("openhand", None);
    Cursor::from_name("grab", fallback.as_ref()).or(fallback)
}

/// The four-way move cursor, with the legacy X11 name as fallback.
fn move_cursor() -> Option<gtk4::gdk::Cursor> {
    use gtk4::gdk::Cursor;
    let fallback = Cursor::from_name("fleur", None);
    Cursor::from_name("move", fallback.as_ref()).or(fallback)
}

/// A render of the current view: see `AppState::render_job`.
pub(super) struct RenderJob {
    thermogram: Arc<Thermogram>,
    min: ThermodynamicTemperature,
    max: ThermodynamicTemperature,
    palette: Vec<[f32; 3]>,
    mode: RenderMode,
}

impl RenderJob {
    pub(super) fn run(&self) -> ImgVec<RGB8> {
        render_for_mode(&self.thermogram, self.min, self.max, &self.palette, self.mode)
    }
}

/// What `render_for_mode` should produce.
#[derive(Clone, Copy)]
struct RenderMode {
    thermal: bool,
    pip: bool,
    /// Edge overlay strength, 0 (off) to 1.
    edge_opacity: f32,
    /// Correction to the file's stored photo alignment.
    adjust: Adjust,
}

/// The pixels for the given display mode, falling back to the thermal render
/// when the file lacks the visual/PiP data. The photo is placed with the
/// file's stored geometry corrected by `mode.adjust`. With a nonzero edge
/// opacity, the thermal and overlay renders get outlines from the photo.
fn render_for_mode(
    thermogram: &Thermogram,
    min: ThermodynamicTemperature,
    max: ThermodynamicTemperature,
    palette: &[[f32; 3]],
    mode: RenderMode,
) -> ImgVec<RGB8> {
    let geometry = || Some(mode.adjust.apply(&thermogram.pip_geometry()?));
    let edge_source = || {
        if mode.edge_opacity <= 0.0 {
            return None;
        }
        Some((geometry()?, thermogram.visual()?))
    };
    if mode.pip {
        let render = thermogram.render(min, max, palette);
        let (Some(geometry), Some(visual)) = (geometry(), thermogram.visual()) else {
            return render;
        };
        let Some(composite) = libblackbody::pip::composite(&visual, &render, &geometry) else {
            return render;
        };
        if mode.edge_opacity <= 0.0 {
            return composite;
        }
        edges::overlay_with_edges(&composite, &visual, &geometry, mode.edge_opacity)
            .unwrap_or(composite)
    } else if !mode.thermal {
        thermogram.visual().unwrap_or_else(|| thermogram.render(min, max, palette))
    } else {
        let render = thermogram.render(min, max, palette);
        match edge_source() {
            Some((geometry, visual)) => {
                edges::thermal_with_edges(&render, &visual, &geometry, mode.edge_opacity)
                    .unwrap_or(render)
            }
            None => render,
        }
    }
}

/// Convert an RGB image to Cairo Rgb24 pixels (4 bytes/pixel: BGRX on little-endian).
/// Iterating pixels (not the raw buffer) keeps this correct for non-contiguous images.
fn rgb_to_bgra(image: ImgVec<RGB8>) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(image.width() * image.height() * 4);
    bgra.extend(image.pixels().flat_map(|p| [p.b, p.g, p.r, 0]));
    bgra
}

/// Trace all measurement shapes into one path, then stroke it twice: a dark
/// casing under a white core keeps markers visible on any palette.
fn draw_measurement_overlay(
    ctx: &cairo::Context,
    measurements: &[Measurement],
    scale: f64,
    off_x: f64,
    off_y: f64,
) {
    for m in measurements {
        trace_measurement(ctx, m, scale, off_x, off_y);
    }
    ctx.set_source_rgba(0.0, 0.0, 0.0, 0.8);
    ctx.set_line_width(3.0);
    let _ = ctx.stroke_preserve();
    ctx.set_source_rgb(1.0, 1.0, 1.0);
    ctx.set_line_width(1.5);
    let _ = ctx.stroke();
}

/// Add one measurement's outline to the current path. Coordinates are thermal
/// pixels; `scale`/`off_*` map them into widget space, targeting pixel centres.
fn trace_measurement(ctx: &cairo::Context, m: &Measurement, scale: f64, off_x: f64, off_y: f64) {
    let px = |v: u32| off_x + (v as f64 + 0.5) * scale;
    let py = |v: u32| off_y + (v as f64 + 0.5) * scale;
    let arm = spot_arm(scale);
    match m {
        Measurement::Spot { x, y, .. } | Measurement::Endpoint { x, y, .. } => {
            let (cx, cy) = (px(*x), py(*y));
            ctx.move_to(cx - arm, cy);
            ctx.line_to(cx + arm, cy);
            ctx.move_to(cx, cy - arm);
            ctx.line_to(cx, cy + arm);
        }
        // Area params are x, y, width, height (flyr 0.7 misnames w/h as x2/y2)
        Measurement::Area { x: x1, y: y1, width: w, height: h, .. } => {
            ctx.rectangle(px(*x1), py(*y1), *w as f64 * scale, *h as f64 * scale);
        }
        Measurement::Line { x1, y1, x2, y2, .. } => {
            ctx.move_to(px(*x1), py(*y1));
            ctx.line_to(px(*x2), py(*y2));
        }
        // Ellipse params: centre, then the two semi-axis endpoints
        Measurement::Ellipse { params, .. } if params.len() >= 6 => {
            let (xc, yc) = (params[0] as f64, params[1] as f64);
            let (ux, uy) = (params[2] as f64 - xc, params[3] as f64 - yc);
            let (vx, vy) = (params[4] as f64 - xc, params[5] as f64 - yc);
            let (ru, rv) = (ux.hypot(uy), vx.hypot(vy));
            if ru > 0.0 && rv > 0.0 {
                // Build the path under a warped CTM, restore before stroking
                // so the line width stays uniform.
                let _ = ctx.save();
                ctx.translate(px(params[0]), py(params[1]));
                ctx.rotate(uy.atan2(ux));
                ctx.scale(ru * scale, rv * scale);
                ctx.arc(0.0, 0.0, 1.0, 0.0, std::f64::consts::TAU);
                let _ = ctx.restore();
            }
        }
        Measurement::Ellipse { .. }
        | Measurement::Alarm { .. }
        | Measurement::Difference { .. } => {}
    }
}

/// Half-length of a spot's crosshair arms in widget pixels.
fn spot_arm(scale: f64) -> f64 {
    6.0f64.max(0.5 * scale)
}

/// Write each spot's label and temperature beside its crosshair, with the
/// same dark casing as the markers so it reads on any palette. `transform`
/// is (scale, off_x, off_y) from `fit_transform`; `size` is the drawing
/// area's, used to keep labels inside it.
fn draw_spot_labels(
    ctx: &cairo::Context,
    thermogram: &Thermogram,
    measurements: &[Measurement],
    unit: TempUnit,
    transform: (f64, f64, f64),
    size: (f64, f64),
) {
    let (scale, off_x, off_y) = transform;
    ctx.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    ctx.set_font_size(12.0);
    let arm = spot_arm(scale);
    for m in measurements {
        let Measurement::Spot { label, x, y } = m else { continue };
        let Some(stats) = m.measurement_stats(thermogram.thermal()) else { continue };
        let text = match label.as_str() {
            "" => unit.format(stats.avg),
            l => format!("{l}  {}", unit.format(stats.avg)),
        };
        let cx = off_x + (*x as f64 + 0.5) * scale;
        let cy = off_y + (*y as f64 + 0.5) * scale;
        let (text_w, text_h) =
            ctx.text_extents(&text).map(|e| (e.x_advance(), e.height())).unwrap_or((0.0, 0.0));
        let (tx, ty) = label_origin(cx, cy, arm + 3.0, text_w, text_h, size);
        ctx.move_to(tx, ty);
        ctx.text_path(&text);
    }
    ctx.set_source_rgba(0.0, 0.0, 0.0, 0.8);
    ctx.set_line_width(3.0);
    let _ = ctx.stroke_preserve();
    ctx.set_source_rgb(1.0, 1.0, 1.0);
    let _ = ctx.fill();
}

/// Baseline origin for a text_w×text_h label beside a crosshair at (cx, cy):
/// above-right by default, flipped left or below where it would leave the
/// drawing area, and finally clamped into it.
fn label_origin(
    cx: f64,
    cy: f64,
    gap: f64,
    text_w: f64,
    text_h: f64,
    (width, height): (f64, f64),
) -> (f64, f64) {
    let mut tx = cx + gap;
    if tx + text_w > width {
        tx = cx - gap - text_w;
    }
    let mut ty = cy - gap;
    if ty - text_h < 0.0 {
        ty = cy + gap + text_h;
    }
    (tx.clamp(0.0, (width - text_w).max(0.0)), ty.clamp(text_h.min(height), height))
}

/// Scale and top-left offset of an img_w×img_h image fitted into a widget
/// (content-fit = contain: centred, scaled to fit, aspect ratio kept).
fn fit_transform(img_w: f64, img_h: f64, widget_w: f64, widget_h: f64) -> (f64, f64, f64) {
    let scale = (widget_w / img_w).min(widget_h / img_h);
    let off_x = (widget_w - img_w * scale) / 2.0;
    let off_y = (widget_h - img_h * scale) / 2.0;
    (scale, off_x, off_y)
}

/// Map a widget-space position to image pixel coordinates, or `None` when the
/// position falls in the letterbox margins around the painted image.
fn widget_to_image(
    x: f64,
    y: f64,
    img_w: usize,
    img_h: usize,
    widget_w: f64,
    widget_h: f64,
) -> Option<(usize, usize)> {
    let (scale, off_x, off_y) = fit_transform(img_w as f64, img_h as f64, widget_w, widget_h);
    let ix = (x - off_x) / scale;
    let iy = (y - off_y) / scale;
    // The < 0 check must happen in floating point: a negative value cast to
    // usize saturates to 0, silently mapping margins onto row/column 0.
    if ix < 0.0 || iy < 0.0 {
        return None;
    }
    let (ix, iy) = (ix as usize, iy as usize);
    (ix < img_w && iy < img_h).then_some((ix, iy))
}

/// Like `widget_to_image`, but positions outside the painted image clamp to
/// the nearest edge pixel instead of being rejected.
fn widget_to_image_clamped(
    x: f64,
    y: f64,
    img_w: usize,
    img_h: usize,
    widget_w: f64,
    widget_h: f64,
) -> (usize, usize) {
    let (scale, off_x, off_y) = fit_transform(img_w as f64, img_h as f64, widget_w, widget_h);
    let clamp = |v: f64, n: usize| (v.max(0.0) as usize).min(n.saturating_sub(1));
    (clamp((x - off_x) / scale, img_w), clamp((y - off_y) / scale, img_h))
}

#[cfg(test)]
mod tests {
    use super::{RenderJob, RenderMode, label_origin, widget_to_image, widget_to_image_clamped};
    use crate::domain::align::Adjust;
    use libblackbody::{Thermogram, ThermogramTrait};
    use std::sync::Arc;

    fn e5_job(thermal: bool, pip: bool) -> (Arc<Thermogram>, RenderJob) {
        let path =
            concat!(env!("CARGO_MANIFEST_DIR"), "/libblackbody/thermograms/flir_e5_2-pip.jpg");
        let t = Arc::new(Thermogram::from_file(std::path::Path::new(path)).unwrap());
        let job = RenderJob {
            thermogram: t.clone(),
            min: t.min_temp(),
            max: t.max_temp(),
            palette: libblackbody::palettes::TURBO.to_vec(),
            mode: RenderMode { thermal, pip, edge_opacity: 0.0, adjust: Adjust::default() },
        };
        (t, job)
    }

    /// Without edges or an alignment correction, the view (and so a saved
    /// render) is exactly what libblackbody renders.
    #[test]
    fn plain_views_match_libblackbody() {
        let (t, job) = e5_job(true, false);
        assert_eq!(job.run(), t.render(job.min, job.max, &job.palette));
        let (t, job) = e5_job(false, true);
        assert_eq!(Some(job.run()), t.picture_in_picture(job.min, job.max, &job.palette));
    }

    #[test]
    fn edges_change_the_view() {
        let (t, mut job) = e5_job(true, false);
        job.mode.edge_opacity = 0.5;
        let with_edges = job.run();
        let plain = t.render(job.min, job.max, &job.palette);
        // Upscaled for the edges, by the factor the geometry calls for.
        let k = crate::domain::edges::upscale_factor(&t.pip_geometry().unwrap()) as usize;
        assert_eq!(
            [with_edges.width(), with_edges.height()],
            [plain.width() * k, plain.height() * k]
        );
    }

    #[test]
    fn labels_flip_to_stay_inside() {
        let size = (640.0, 480.0);
        // Room above-right: default placement.
        assert_eq!(label_origin(100.0, 100.0, 9.0, 80.0, 10.0, size), (109.0, 91.0));
        // At the right edge: flips to the left of the crosshair.
        assert_eq!(label_origin(639.0, 100.0, 9.0, 80.0, 10.0, size), (550.0, 91.0));
        // At the top edge: flips below the crosshair.
        assert_eq!(label_origin(100.0, 2.0, 9.0, 80.0, 10.0, size), (109.0, 21.0));
    }

    #[test]
    fn clamped_mapping_pins_to_edges() {
        // 100×50 image in a 200×200 widget: scale 2, y-offset 50.
        assert_eq!(widget_to_image_clamped(20.0, 60.0, 100, 50, 200.0, 200.0), (10, 5));
        assert_eq!(widget_to_image_clamped(-30.0, 0.0, 100, 50, 200.0, 200.0), (0, 0));
        assert_eq!(widget_to_image_clamped(500.0, 500.0, 100, 50, 200.0, 200.0), (99, 49));
    }

    #[test]
    fn maps_painted_area_and_rejects_margins() {
        // 100×50 image in a 200×200 widget: scale 2, painted 200×100, y-offset 50.
        assert_eq!(widget_to_image(0.0, 50.0, 100, 50, 200.0, 200.0), Some((0, 0)));
        assert_eq!(widget_to_image(0.0, 100.0, 100, 50, 200.0, 200.0), Some((0, 25)));
        assert_eq!(widget_to_image(199.0, 149.0, 100, 50, 200.0, 200.0), Some((99, 49)));

        // Letterbox margins above/below the image previously saturated the
        // negative offset to 0 and reported row 0 temperatures.
        assert_eq!(widget_to_image(10.0, 40.0, 100, 50, 200.0, 200.0), None);
        assert_eq!(widget_to_image(10.0, 151.0, 100, 50, 200.0, 200.0), None);

        // 50×100 image in the same widget: x margins instead.
        assert_eq!(widget_to_image(40.0, 10.0, 50, 100, 200.0, 200.0), None);
        assert_eq!(widget_to_image(160.0, 10.0, 50, 100, 200.0, 200.0), None);
    }
}
