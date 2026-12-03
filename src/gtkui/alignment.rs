//! Alignment of the visual photo with the thermal image, used by the edge
//! overlay and the overlay (picture-in-picture) mode: the automatic parallax
//! fit, run in the background per file, and the manual X/Y nudge controls.

use std::rc::Rc;
use std::sync::Arc;

use gettextrs::gettext;
use gtk4::prelude::*;
use gtk4::{Button, CheckButton, Label, Orientation, Scale};
use uom::si::thermodynamic_temperature::kelvin;

use super::app_window::AppState;
use super::dialogs::tr;
use crate::domain::align::{self, Adjust};
use libblackbody::{Thermogram, ThermogramTrait};

/// Manual shift range, as a fraction of the thermal image's width.
const MANUAL_RANGE: f64 = 0.15;

/// Widgets of the "Alignment" section in the palette popover.
pub(super) struct AlignmentUi {
    pub(super) section: gtk4::Box,
    auto_check: CheckButton,
    x_scale: Scale,
    y_scale: Scale,
    status: Label,
}

impl AlignmentUi {
    pub(super) fn new() -> AlignmentUi {
        let heading = Label::builder().label(gettext("Alignment")).xalign(0.0).build();
        heading.add_css_class("heading");
        let auto_check = CheckButton::builder()
            .label(gettext("Correct parallax automatically"))
            .active(true)
            .build();
        let status = Label::builder().xalign(0.0).wrap(true).build();
        status.add_css_class("caption");
        status.add_css_class("dim-label");

        let slider = |name: String| {
            let scale = Scale::with_range(Orientation::Horizontal, -1.0, 1.0, 0.5);
            scale.set_hexpand(true);
            scale.set_digits(1);
            scale.set_draw_value(true);
            scale.set_value_pos(gtk4::PositionType::Right);
            scale.add_mark(0.0, gtk4::PositionType::Bottom, None);
            let label = Label::builder().label(name).width_chars(2).xalign(0.0).build();
            let row = gtk4::Box::new(Orientation::Horizontal, 6);
            row.append(&label);
            row.append(&scale);
            (scale, row)
        };
        // Translators: horizontal / vertical shift of the photo
        let (x_scale, x_row) = slider(gettext("X"));
        let (y_scale, y_row) = slider(gettext("Y"));
        x_scale.set_tooltip_text(Some(&gettext("Move the photo left or right, in thermal pixels")));
        y_scale.set_tooltip_text(Some(&gettext("Move the photo up or down, in thermal pixels")));

        let section = gtk4::Box::new(Orientation::Vertical, 4);
        section.set_margin_top(8);
        for w in
            [heading.upcast_ref::<gtk4::Widget>(), auto_check.upcast_ref(), status.upcast_ref()]
        {
            section.append(w);
        }
        section.append(&x_row);
        section.append(&y_row);
        AlignmentUi { section, auto_check, x_scale, y_scale, status }
    }
}

impl AppState {
    pub(super) fn connect_alignment(this: &Rc<Self>) {
        let ui = &this.ui.palette.alignment;

        let that = this.clone();
        ui.auto_check.connect_toggled(move |c| {
            that.align_auto.set(c.is_active());
            that.update_alignment_status();
            that.draw_render_threaded();
        });

        for (scale, is_x) in [(&ui.x_scale, true), (&ui.y_scale, false)] {
            let that = this.clone();
            scale.connect_value_changed(move |s| {
                let (x, y) = that.manual_shift.get();
                that.manual_shift.set(if is_x { (s.value(), y) } else { (x, s.value()) });
                that.draw_render_threaded();
            });
        }

        let reset = Button::builder()
            .label(gettext("Reset"))
            .halign(gtk4::Align::End)
            .tooltip_text(gettext("Undo the manual shift"))
            .build();
        let that = this.clone();
        reset.connect_clicked(move |_| {
            let ui = &that.ui.palette.alignment;
            ui.x_scale.set_value(0.0);
            ui.y_scale.set_value(0.0);
        });
        ui.section.append(&reset);
    }

    /// The correction to apply to the file's stored geometry: the automatic
    /// fit (if enabled and convincing) plus the user's manual shift.
    pub(super) fn effective_adjust(&self) -> Adjust {
        let auto = if self.align_auto.get() { self.auto_adjust.get() } else { None };
        let (x, y) = self.manual_shift.get();
        auto.unwrap_or_default().shifted(x, y)
    }

    pub(super) fn set_alignment_available(&self, available: bool) {
        self.ui.palette.alignment.section.set_sensitive(available);
    }

    /// New file: forget the previous file's fit and manual shift, size the
    /// sliders to this file, and start the automatic fit in the background.
    pub(super) fn reset_alignment(self: &Rc<Self>, thermogram: &Arc<Thermogram>) {
        self.auto_adjust.set(None);
        self.aligning.set(false);
        let ui = &self.ui.palette.alignment;
        let range = (thermogram.thermal_shape()[1] as f64 * MANUAL_RANGE).round().max(2.0);
        for scale in [&ui.x_scale, &ui.y_scale] {
            scale.set_range(-range, range);
            scale.set_value(0.0);
        }
        self.manual_shift.set((0.0, 0.0));
        if thermogram.has_pip() {
            self.start_auto_alignment(thermogram.clone());
        }
        self.update_alignment_status();
    }

    /// Fit the alignment on a worker thread; apply it if the same file is
    /// still open when it finishes.
    fn start_auto_alignment(self: &Rc<Self>, thermogram: Arc<Thermogram>) {
        self.aligning.set(true);
        let that = self.clone();
        glib::MainContext::default().spawn_local(async move {
            let worker = thermogram.clone();
            let fit = gio::spawn_blocking(move || {
                let geometry = worker.pip_geometry()?;
                let thermal = worker.thermal();
                let k: Vec<f32> = thermal.pixels().map(|v| v.get::<kelvin>()).collect();
                let reference = align::thermal_reference(&k, thermal.width(), &geometry)?;
                align::fit(&reference, &align::photo_luma(&worker.visual()?), &geometry)
            })
            .await
            .ok()
            .flatten();

            let current = that.thermogram.borrow().clone();
            if !current.is_some_and(|c| Arc::ptr_eq(&c, &thermogram)) {
                return; // another file was opened meanwhile
            }
            that.aligning.set(false);
            that.auto_adjust.set(fit.filter(|f| f.is_convincing()).map(|f| f.adjust));
            that.update_alignment_status();
            if that.auto_adjust.get().is_some() && that.align_auto.get() {
                that.draw_render_threaded();
            }
        });
    }

    /// The caption under the checkbox: what the automatic fit decided.
    fn update_alignment_status(&self) {
        let status = &self.ui.palette.alignment.status;
        let text = if !self.align_auto.get() {
            gettext("Using the camera's alignment.")
        } else if self.aligning.get() {
            gettext("Checking alignment…")
        } else {
            match self.auto_adjust.get() {
                Some(a) => tr(
                    "Corrected by {} px, {} px (scale {}).",
                    &[
                        &format!("{:+.1}", a.dx),
                        &format!("{:+.1}", a.dy),
                        &format!("{:.2}", a.scale),
                    ],
                ),
                None => gettext("Camera's alignment fits; no correction needed."),
            }
        };
        status.set_label(&text);
    }
}
