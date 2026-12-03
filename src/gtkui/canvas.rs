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
use libblackbody::pip::PipGeometry;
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
        if let Some((bgra, w, h, placement)) = self.image_bgra.lock().unwrap().take() {
            let stride = w * 4;
            if let Ok(surface) =
                cairo::ImageSurface::create_for_data(bgra, cairo::Format::Rgb24, w, h, stride)
            {
                *self.image_surface.borrow_mut() = Some(surface);
                self.surface_placement.set(placement);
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
        self.surface_placement.set(None);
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
            let (image, placement) = job.run_placed();
            let (w, h) = (image.width() as i32, image.height() as i32);
            let bgra = rgb_to_bgra(image);
            MainContext::default().invoke(move || {
                if generation.load(Ordering::Relaxed) != my_gen {
                    return; // a newer render already published
                }
                *surface_arc.lock().unwrap() = Some((bgra, w, h, placement));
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
        // Temperatures exist only where thermal data is shown: the thermal
        // render, or the thermal part of the composite.
        if !self.shows_thermal() {
            return false;
        }
        let Some((ix, iy)) = self.view_map().and_then(|map| map.pixel_at(x as f64, y as f64))
        else {
            return false;
        };
        let thermogram = self.thermogram.borrow();
        let Some(thermogram) = thermogram.as_ref() else { return false };

        let temp = thermogram.thermal()[(ix as usize, iy as usize)];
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

        if !self.spots_interactive() {
            return;
        }
        let Some(map) = self.view_map() else { return };
        let thermogram = self.thermogram.borrow();
        let Some(thermogram) = thermogram.as_ref() else { return };
        let measurements = self.measurements.borrow();
        draw_measurement_overlay(ctx, &measurements, &map);
        let size = (width as f64, height as f64);
        draw_spot_labels(ctx, thermogram, &measurements, self.temp_unit.get(), &map, size);
    }

    /// Whether the current mode shows thermal data that spots can sit on:
    /// the thermal render or the photo composite.
    fn shows_thermal(&self) -> bool {
        self.is_thermal_mode() || self.is_overlay_mode()
    }

    /// Measurements are drawn, and spots can be dragged, on the thermal
    /// render and the composite, with the overlay switched on.
    fn spots_interactive(&self) -> bool {
        self.draw_measurements.get() && self.shows_thermal()
    }

    /// Thermal pixels ↔ drawing-area positions for the frame on screen;
    /// `None` without a frame or when it holds no thermal data.
    fn view_map(&self) -> Option<ViewMap> {
        let surface = self.current_surface()?;
        let placement = self.surface_placement.get()?;
        let image = &self.ui.canvas.image;
        let frame = (surface.width() as f64, surface.height() as f64);
        let widget = (image.width() as f64, image.height() as f64);
        Some(ViewMap::new(placement, frame, widget))
    }

    /// Index of the spot whose crosshair is under the image-widget position
    /// (x, y), preferring the nearest when several overlap.
    fn spot_at(&self, x: f64, y: f64) -> Option<usize> {
        if !self.spots_interactive() {
            return None;
        }
        let map = self.view_map()?;
        let radius = spot_arm(map.scale()) + 4.0;
        self.measurements
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(i, m)| match m {
                // Spots outside the shown thermal area aren't drawn, so
                // they can't be grabbed either.
                Measurement::Spot { x: sx, y: sy, .. } if map.contains(*sx, *sy) => {
                    let (cx, cy) = map.centre(*sx, *sy);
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
        let Some((nx, ny)) = self.view_map().and_then(|map| map.pixel_at_clamped(x, y)) else {
            return;
        };
        {
            let mut ms = self.measurements.borrow_mut();
            let Some(Measurement::Spot { x: sx, y: sy, .. }) = ms.get_mut(idx) else { return };
            if (*sx, *sy) == (nx, ny) {
                return;
            }
            (*sx, *sy) = (nx, ny);
        }
        self.update_measurement_row(idx);
        self.ui.canvas.image.queue_draw();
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

    /// Double-clicking the thermal image (or its part of the composite)
    /// adds a spot under the pointer.
    fn connect_add_spot_click(this: &Rc<Self>) {
        let click = gtk4::GestureClick::new();
        let that = this.clone();
        click.connect_pressed(move |_, n_press, x, y| {
            if n_press != 2 || !that.shows_thermal() || that.spot_at(x, y).is_some() {
                return;
            }
            if let Some((ix, iy)) = that.view_map().and_then(|map| map.pixel_at(x, y)) {
                that.add_spot(ix, iy);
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
        self.run_placed().0
    }

    /// The frame, plus where the thermal image lies in it (`None` when the
    /// frame is the photo alone).
    pub(super) fn run_placed(&self) -> (ImgVec<RGB8>, Option<Placement>) {
        render_for_mode(&self.thermogram, self.min, self.max, &self.palette, self.mode)
    }
}

/// Where the thermal image lies in a rendered frame: thermal coordinate x
/// lands at frame x = `ox + x * sx`, likewise for y.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Placement {
    ox: f64,
    oy: f64,
    sx: f64,
    sy: f64,
    /// The part of the thermal image the frame actually shows, in thermal
    /// coordinates: [left, top, right, bottom].
    visible: [f64; 4],
}

impl Placement {
    /// The whole thermal image stretched over a `width`×`height` frame (the
    /// thermal render, possibly upscaled for the edge overlay).
    fn stretched(thermal_shape: [usize; 2], width: usize, height: usize) -> Placement {
        let (tw, th) = (thermal_shape[1] as f64, thermal_shape[0] as f64);
        Placement {
            ox: 0.0,
            oy: 0.0,
            sx: width as f64 / tw,
            sy: height as f64 / th,
            visible: [0.0, 0.0, tw, th],
        }
    }

    /// The thermal image as `pip::composite` places it on a `width`×`height`
    /// photo: the source rectangle scaled onto the destination. Only the
    /// source is shown, and only where the destination lies on the photo.
    fn of_geometry(geometry: &PipGeometry, width: usize, height: usize) -> Placement {
        let (src, dst) = (geometry.source, geometry.destination);
        let sx = f64::from(dst.width) / f64::from(src.width);
        let sy = f64::from(dst.height) / f64::from(src.height);
        let ox = dst.x as f64 - src.x as f64 * sx;
        let oy = dst.y as f64 - src.y as f64 * sy;
        let visible = [
            (src.x as f64).max(-ox / sx),
            (src.y as f64).max(-oy / sy),
            (src.x as f64 + f64::from(src.width)).min((width as f64 - ox) / sx),
            (src.y as f64 + f64::from(src.height)).min((height as f64 - oy) / sy),
        ];
        Placement { ox, oy, sx, sy, visible }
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
) -> (ImgVec<RGB8>, Option<Placement>) {
    let shape = thermogram.thermal_shape();
    let stretched = |image: ImgVec<RGB8>| {
        let placement = Placement::stretched(shape, image.width(), image.height());
        (image, Some(placement))
    };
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
            return stretched(render);
        };
        let Some(composite) = libblackbody::pip::composite(&visual, &render, &geometry) else {
            return stretched(render);
        };
        let placement =
            Some(Placement::of_geometry(&geometry, composite.width(), composite.height()));
        if mode.edge_opacity <= 0.0 {
            return (composite, placement);
        }
        let image = edges::overlay_with_edges(&composite, &visual, &geometry, mode.edge_opacity)
            .unwrap_or(composite);
        (image, placement)
    } else if !mode.thermal {
        match thermogram.visual() {
            Some(visual) => (visual, None),
            None => stretched(thermogram.render(min, max, palette)),
        }
    } else {
        let render = thermogram.render(min, max, palette);
        stretched(match edge_source() {
            Some((geometry, visual)) => {
                edges::thermal_with_edges(&render, &visual, &geometry, mode.edge_opacity)
                    .unwrap_or(render)
            }
            None => render,
        })
    }
}

/// Convert an RGB image to Cairo Rgb24 pixels (4 bytes/pixel: BGRX on little-endian).
/// Iterating pixels (not the raw buffer) keeps this correct for non-contiguous images.
fn rgb_to_bgra(image: ImgVec<RGB8>) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(image.width() * image.height() * 4);
    bgra.extend(image.pixels().flat_map(|p| [p.b, p.g, p.r, 0]));
    bgra
}

/// Thermal pixel coordinates ↔ drawing-area positions for the frame on
/// screen, whichever mode drew it: thermal x lands at `ox + x * sx`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ViewMap {
    ox: f64,
    oy: f64,
    sx: f64,
    sy: f64,
    /// The thermal area the frame shows, [left, top, right, bottom].
    visible: [f64; 4],
}

impl ViewMap {
    /// For a frame of size `frame` fitted into a widget of size `widget`,
    /// with the thermal image at `placement` in the frame.
    fn new(placement: Placement, frame: (f64, f64), widget: (f64, f64)) -> ViewMap {
        let (scale, off_x, off_y) = fit_transform(frame.0, frame.1, widget.0, widget.1);
        ViewMap {
            ox: off_x + placement.ox * scale,
            oy: off_y + placement.oy * scale,
            sx: placement.sx * scale,
            sy: placement.sy * scale,
            visible: placement.visible,
        }
    }

    /// Drawing-area position of a thermal coordinate.
    fn point(&self, x: f64, y: f64) -> (f64, f64) {
        (self.ox + x * self.sx, self.oy + y * self.sy)
    }

    /// Drawing-area position of a thermal pixel's centre.
    fn centre(&self, x: u32, y: u32) -> (f64, f64) {
        self.point(f64::from(x) + 0.5, f64::from(y) + 0.5)
    }

    /// Drawing-area pixels per thermal pixel, for marker sizes.
    fn scale(&self) -> f64 {
        (self.sx + self.sy) / 2.0
    }

    /// Thermal coordinate under a drawing-area position (unbounded).
    fn thermal(&self, x: f64, y: f64) -> (f64, f64) {
        ((x - self.ox) / self.sx, (y - self.oy) / self.sy)
    }

    /// The whole thermal pixels shown: [first column, first row, end
    /// column, end row] (ends exclusive).
    fn pixel_bounds(&self) -> [f64; 4] {
        let [l, t, r, b] = self.visible;
        [l.ceil(), t.ceil(), r.floor(), b.floor()]
    }

    /// Whether thermal pixel (x, y) is shown.
    fn contains(&self, x: u32, y: u32) -> bool {
        let [l, t, r, b] = self.pixel_bounds();
        let (x, y) = (f64::from(x), f64::from(y));
        x >= l && y >= t && x < r && y < b
    }

    /// The thermal pixel under a drawing-area position, or `None` where no
    /// thermal data is shown (letterbox margins, the photo around the
    /// composite's inset).
    fn pixel_at(&self, x: f64, y: f64) -> Option<(u32, u32)> {
        let (tx, ty) = self.thermal(x, y);
        // Compare as floats: a negative value cast to an integer saturates
        // to 0 and would map the margins onto row/column 0.
        let [l, t, r, b] = self.pixel_bounds();
        let inside = tx >= l && ty >= t && tx < r && ty < b;
        inside.then_some((tx as u32, ty as u32))
    }

    /// Like `pixel_at`, but positions outside clamp to the nearest shown
    /// pixel, so a drag past the edge pins the spot there. `None` only if
    /// no whole pixel is shown.
    fn pixel_at_clamped(&self, x: f64, y: f64) -> Option<(u32, u32)> {
        let [l, t, r, b] = self.pixel_bounds();
        if r <= l || b <= t {
            return None;
        }
        let (tx, ty) = self.thermal(x, y);
        // NaN (zero-size widget) clamps to NaN; fall back to the first pixel.
        let clamp = |v: f64, lo: f64, hi: f64| {
            let v = v.floor().clamp(lo, hi - 1.0);
            if v.is_nan() { lo as u32 } else { v as u32 }
        };
        Some((clamp(tx, l, r), clamp(ty, t, b)))
    }
}

/// Stroke the current path with a dark casing under a white core, which
/// keeps markers visible on any palette.
fn stroke_cased(ctx: &cairo::Context) {
    ctx.set_source_rgba(0.0, 0.0, 0.0, 0.8);
    ctx.set_line_width(3.0);
    let _ = ctx.stroke_preserve();
    ctx.set_source_rgb(1.0, 1.0, 1.0);
    ctx.set_line_width(1.5);
    let _ = ctx.stroke();
}

/// Draw the measurements where the frame shows thermal data: shapes are
/// clipped to that area, and spots outside it are left out entirely.
fn draw_measurement_overlay(ctx: &cairo::Context, measurements: &[Measurement], map: &ViewMap) {
    let is_point =
        |m: &Measurement| matches!(m, Measurement::Spot { .. } | Measurement::Endpoint { .. });
    let _ = ctx.save();
    let [l, t, r, b] = map.visible;
    let ((x0, y0), (x1, y1)) = (map.point(l, t), map.point(r, b));
    ctx.rectangle(x0, y0, x1 - x0, y1 - y0);
    ctx.clip();
    for m in measurements.iter().filter(|m| !is_point(m)) {
        trace_measurement(ctx, m, map);
    }
    stroke_cased(ctx);
    let _ = ctx.restore();

    // Crosshairs unclipped, so a spot at the edge keeps its full arms.
    for m in measurements.iter().filter(|m| is_point(m)) {
        if let Measurement::Spot { x, y, .. } | Measurement::Endpoint { x, y, .. } = m
            && map.contains(*x, *y)
        {
            trace_measurement(ctx, m, map);
        }
    }
    stroke_cased(ctx);
}

/// Add one measurement's outline to the current path. Coordinates are
/// thermal pixels; `map` places them in the drawing area.
fn trace_measurement(ctx: &cairo::Context, m: &Measurement, map: &ViewMap) {
    let arm = spot_arm(map.scale());
    match m {
        Measurement::Spot { x, y, .. } | Measurement::Endpoint { x, y, .. } => {
            let (cx, cy) = map.centre(*x, *y);
            ctx.move_to(cx - arm, cy);
            ctx.line_to(cx + arm, cy);
            ctx.move_to(cx, cy - arm);
            ctx.line_to(cx, cy + arm);
        }
        // Area params are x, y, width, height (flyr 0.7 misnames w/h as x2/y2)
        Measurement::Area { x: x1, y: y1, width: w, height: h, .. } => {
            let (left, top) = map.centre(*x1, *y1);
            ctx.rectangle(left, top, f64::from(*w) * map.sx, f64::from(*h) * map.sy);
        }
        Measurement::Line { x1, y1, x2, y2, .. } => {
            let (ax, ay) = map.centre(*x1, *y1);
            let (bx, by) = map.centre(*x2, *y2);
            ctx.move_to(ax, ay);
            ctx.line_to(bx, by);
        }
        // Ellipse params: centre, then the two semi-axis endpoints
        Measurement::Ellipse { params, .. } if params.len() >= 6 => {
            let (xc, yc) = (params[0] as f64, params[1] as f64);
            let (ux, uy) = (params[2] as f64 - xc, params[3] as f64 - yc);
            let (vx, vy) = (params[4] as f64 - xc, params[5] as f64 - yc);
            let (ru, rv) = (ux.hypot(uy), vx.hypot(vy));
            if ru > 0.0 && rv > 0.0 {
                // Build the path under a warped CTM (thermal → drawing area,
                // then the ellipse's own rotation and radii), restore before
                // stroking so the line width stays uniform.
                let _ = ctx.save();
                let (cx, cy) = map.point(xc + 0.5, yc + 0.5);
                ctx.translate(cx, cy);
                ctx.scale(map.sx, map.sy);
                ctx.rotate(uy.atan2(ux));
                ctx.scale(ru, rv);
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

/// Direction of a spot's label from its crosshair: right, 22.5° below
/// the horizontal, so it sits clear of the horizontal arm.
const LABEL_ANGLE: f64 = std::f64::consts::PI / 8.0;

/// Write each spot's name with its temperature on the line below, beside
/// the crosshair, with the same dark casing as the markers so it reads on
/// any palette. `size` is the drawing area's, used to keep labels inside it.
fn draw_spot_labels(
    ctx: &cairo::Context,
    thermogram: &Thermogram,
    measurements: &[Measurement],
    unit: TempUnit,
    map: &ViewMap,
    size: (f64, f64),
) {
    ctx.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    ctx.set_font_size(12.0);
    let (ascent, line_h) =
        ctx.font_extents().map(|e| (e.ascent(), e.height())).unwrap_or((11.0, 14.0));
    let gap = spot_arm(map.scale()) + 4.0;
    for m in measurements {
        let Measurement::Spot { label, x, y } = m else { continue };
        if !map.contains(*x, *y) {
            continue;
        }
        let Some(stats) = m.measurement_stats(thermogram.thermal()) else { continue };
        let value = unit.format(stats.avg);
        let lines: Vec<&str> =
            if label.is_empty() { vec![&value] } else { vec![label.as_str(), &value] };
        let block_w = lines
            .iter()
            .map(|l| ctx.text_extents(l).map(|e| e.x_advance()).unwrap_or(0.0))
            .fold(0.0, f64::max);
        let block_h = line_h * lines.len() as f64;
        let (cx, cy) = map.centre(*x, *y);
        let (left, top) = label_origin(cx, cy, gap, block_w, block_h, size);
        for (i, line) in lines.iter().enumerate() {
            ctx.move_to(left, top + ascent + i as f64 * line_h);
            ctx.text_path(line);
        }
    }
    ctx.set_source_rgba(0.0, 0.0, 0.0, 0.8);
    ctx.set_line_width(3.0);
    let _ = ctx.stroke_preserve();
    ctx.set_source_rgb(1.0, 1.0, 1.0);
    let _ = ctx.fill();
}

/// Top-left corner for a text_w×text_h label block beside a crosshair at
/// (cx, cy): `gap` away at `LABEL_ANGLE` below the right; mirrored to the
/// left or above where it would leave the drawing area, then clamped.
fn label_origin(
    cx: f64,
    cy: f64,
    gap: f64,
    text_w: f64,
    text_h: f64,
    (width, height): (f64, f64),
) -> (f64, f64) {
    let (dx, dy) = (gap * LABEL_ANGLE.cos(), gap * LABEL_ANGLE.sin());
    let mut left = cx + dx;
    if left + text_w > width {
        left = cx - dx - text_w;
    }
    let mut top = cy + dy;
    if top + text_h > height {
        top = cy - dy - text_h;
    }
    (left.clamp(0.0, (width - text_w).max(0.0)), top.clamp(0.0, (height - text_h).max(0.0)))
}

/// Scale and top-left offset of an img_w×img_h image fitted into a widget
/// (content-fit = contain: centred, scaled to fit, aspect ratio kept).
fn fit_transform(img_w: f64, img_h: f64, widget_w: f64, widget_h: f64) -> (f64, f64, f64) {
    let scale = (widget_w / img_w).min(widget_h / img_h);
    let off_x = (widget_w - img_w * scale) / 2.0;
    let off_y = (widget_h - img_h * scale) / 2.0;
    (scale, off_x, off_y)
}

#[cfg(test)]
mod tests {
    use super::{Placement, RenderJob, RenderMode, ViewMap, label_origin};
    use crate::domain::align::Adjust;
    use libblackbody::pip::{PipGeometry, PipRect};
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

    fn close(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6
    }

    #[test]
    fn labels_sit_below_right_and_flip_to_stay_inside() {
        let size = (640.0, 480.0);
        let (dx, dy) = (10.0 * super::LABEL_ANGLE.cos(), 10.0 * super::LABEL_ANGLE.sin());
        // Room below-right: 22.5° below the horizontal.
        assert!(close(
            label_origin(100.0, 100.0, 10.0, 80.0, 30.0, size),
            (100.0 + dx, 100.0 + dy)
        ));
        // At the right edge: mirrored to the left of the crosshair.
        assert!(close(
            label_origin(639.0, 100.0, 10.0, 80.0, 30.0, size),
            (639.0 - dx - 80.0, 100.0 + dy)
        ));
        // At the bottom edge: mirrored above it.
        assert!(close(
            label_origin(100.0, 470.0, 10.0, 80.0, 30.0, size),
            (100.0 + dx, 470.0 - dy - 30.0)
        ));
    }

    /// Thermal render: a 100×50 thermal image in a 200×200 widget, scale 2,
    /// painted 200×100 at y-offset 50.
    fn thermal_map() -> ViewMap {
        let placement = Placement::stretched([50, 100], 100, 50);
        ViewMap::new(placement, (100.0, 50.0), (200.0, 200.0))
    }

    #[test]
    fn maps_painted_area_and_rejects_margins() {
        let map = thermal_map();
        assert_eq!(map.pixel_at(0.0, 50.0), Some((0, 0)));
        assert_eq!(map.pixel_at(0.0, 100.0), Some((0, 25)));
        assert_eq!(map.pixel_at(199.0, 149.0), Some((99, 49)));
        // Letterbox margins must not map onto row 0 or the last row.
        assert_eq!(map.pixel_at(10.0, 40.0), None);
        assert_eq!(map.pixel_at(10.0, 151.0), None);
        assert_eq!(map.centre(0, 0), (1.0, 51.0));
    }

    #[test]
    fn clamped_mapping_pins_to_edges() {
        let map = thermal_map();
        assert_eq!(map.pixel_at_clamped(20.0, 60.0), Some((10, 5)));
        assert_eq!(map.pixel_at_clamped(-30.0, 0.0), Some((0, 0)));
        assert_eq!(map.pixel_at_clamped(500.0, 500.0), Some((99, 49)));
        assert_eq!(map.pixel_at_clamped(f64::NAN, f64::NAN), Some((0, 0)));
    }

    /// An edge-overlay render upscaled 4× maps exactly like the plain one.
    #[test]
    fn upscaled_render_maps_like_plain() {
        let upscaled = Placement::stretched([50, 100], 400, 200);
        let map = ViewMap::new(upscaled, (400.0, 200.0), (200.0, 200.0));
        assert_eq!(map, thermal_map());
    }

    /// Composite: thermal crop (10, 5) 40×20 drawn at (100, 50) 160×80 on a
    /// 400×200 photo, shown 1:1.
    fn composite_map(dst_x: i64) -> ViewMap {
        let geometry = PipGeometry {
            source: PipRect { x: 10, y: 5, width: 40, height: 20 },
            destination: PipRect { x: dst_x, y: 50, width: 160, height: 80 },
        };
        let placement = Placement::of_geometry(&geometry, 400, 200);
        ViewMap::new(placement, (400.0, 200.0), (400.0, 200.0))
    }

    #[test]
    fn composite_maps_through_the_geometry() {
        let map = composite_map(100);
        assert_eq!(map.point(10.0, 5.0), (100.0, 50.0));
        assert_eq!(map.pixel_at(101.0, 51.0), Some((10, 5)));
        assert_eq!(map.pixel_at(259.0, 129.0), Some((49, 24)));
    }

    /// Thermal pixels the composite crops away are not shown: no tooltip,
    /// no new spot, no marker there, and drags stop at the inset's edge.
    #[test]
    fn composite_only_covers_the_inset() {
        let map = composite_map(100);
        assert_eq!(map.pixel_at(98.0, 51.0), None); // thermal x 9, cropped
        assert_eq!(map.pixel_at(261.0, 51.0), None); // thermal x 50, cropped
        assert!(map.contains(10, 5) && !map.contains(9, 5) && !map.contains(10, 25));
        assert_eq!(map.pixel_at_clamped(0.0, 0.0), Some((10, 5)));
        assert_eq!(map.pixel_at_clamped(399.0, 199.0), Some((49, 24)));
    }

    /// An inset hanging off the photo's left edge is shown only up to it.
    #[test]
    fn composite_clips_to_the_photo() {
        // Destination starts at x = -20: thermal x 10..15 lie off the photo.
        let map = composite_map(-20);
        assert_eq!(map.pixel_at(1.0, 51.0), Some((15, 5)));
        assert!(!map.contains(14, 5));
        assert_eq!(map.pixel_at_clamped(-50.0, 51.0), Some((15, 5)));
    }

    /// Spots follow the same placement as the rendered composite.
    #[test]
    fn composite_render_reports_its_placement() {
        let (t, job) = e5_job(false, true);
        let (frame, placement) = job.run_placed();
        let geometry = t.pip_geometry().unwrap();
        let expected = Placement::of_geometry(&geometry, frame.width(), frame.height());
        assert_eq!(placement, Some(expected));
        let (_, placement) = e5_job(false, false).1.run_placed();
        assert_eq!(placement, None);
    }
}
