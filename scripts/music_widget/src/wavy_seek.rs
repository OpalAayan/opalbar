use std::cell::RefCell;
use std::f64::consts::TAU;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cairo::{LineCap, LineJoin};
use gtk4::glib;
use gtk4::prelude::*;

use crate::mpris::format_time_us;

const PAD_X: f64 = 6.0;
const THUMB_GAP: f64 = 6.0;
const LINE_WIDTH: f64 = 3.4;
const MAX_WAVE_AMP: f64 = 3.2;
const WAVELENGTH_PX: f64 = 20.0;
const PHASE_SPEED_RAD_PER_SEC: f64 = 5.2;
const SEEK_SUPPRESS_MS: u64 = 480;

struct SeekState {
    visible: bool,
    playing: bool,
    can_seek: bool,
    length_us: i64,
    base_pos_us: i64,
    base_instant: Instant,
    rate: f64,
    dragging: bool,
    drag_start_x: f64,
    drag_fraction: f64,
    seek_suppress_until: Option<Instant>,
    amplitude: f64,
    phase: f64,
    last_frame_time_us: Option<i64>,
    tick_id: Option<gtk4::TickCallbackId>,
    last_shown_sec: i64,
    elapsed_lbl: gtk4::Label,
    total_lbl: gtk4::Label,
}

impl SeekState {
    fn is_seek_suppressed(&self) -> bool {
        self.seek_suppress_until
            .map(|t| Instant::now() < t)
            .unwrap_or(false)
    }

    fn interpolated_pos_us(&self) -> i64 {
        if self.dragging && self.length_us > 0 {
            return ((self.drag_fraction * self.length_us as f64).round() as i64)
                .clamp(0, self.length_us);
        }
        let pos = if self.playing {
            let dt = self.base_instant.elapsed().as_secs_f64();
            self.base_pos_us
                .saturating_add((dt * 1_000_000.0 * self.rate.max(0.0)) as i64)
        } else {
            self.base_pos_us
        };
        if self.length_us > 0 {
            pos.clamp(0, self.length_us)
        } else {
            pos.max(0)
        }
    }

    fn fraction(&self) -> f64 {
        if self.length_us <= 0 {
            return 0.0;
        }
        if self.dragging {
            return self.drag_fraction.clamp(0.0, 1.0);
        }
        (self.interpolated_pos_us() as f64 / self.length_us as f64).clamp(0.0, 1.0)
    }

    fn update_time_labels(&mut self, force: bool) {
        let pos_us = self.interpolated_pos_us();
        let sec = pos_us / 1_000_000;
        if force || sec != self.last_shown_sec {
            self.last_shown_sec = sec;
            self.elapsed_lbl.set_text(&format_time_us(pos_us));
        }
        if force {
            if self.length_us > 0 {
                self.total_lbl.set_text(&format_time_us(self.length_us));
            } else {
                self.total_lbl.set_text("--:--");
            }
        }
    }

    fn needs_tick(&self) -> bool {
        if !self.visible {
            return false;
        }
        let want_wave = self.playing && self.length_us > 0;
        want_wave || self.amplitude > 0.004 || self.playing
    }
}

/// Material 3 Expressive Wavy Seek Bar rendered with Cairo on a `GtkDrawingArea`.
#[derive(Clone)]
pub struct WavySeekBar {
    pub container: gtk4::Box,
    area: gtk4::DrawingArea,
    state: Rc<RefCell<SeekState>>,
}

impl WavySeekBar {
    pub fn new<F>(on_seek: F) -> Self
    where
        F: Fn(i64) + 'static,
    {
        let container = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        container.set_valign(gtk4::Align::Center);

        let elapsed_lbl = gtk4::Label::new(Some("0:00"));
        elapsed_lbl.add_css_class("music-time");
        elapsed_lbl.set_xalign(0.0);
        container.append(&elapsed_lbl);

        let area = gtk4::DrawingArea::new();
        area.set_content_height(28);
        area.set_hexpand(true);
        area.set_valign(gtk4::Align::Center);
        container.append(&area);

        let total_lbl = gtk4::Label::new(Some("0:00"));
        total_lbl.add_css_class("music-time");
        total_lbl.set_xalign(1.0);
        container.append(&total_lbl);

        let state = Rc::new(RefCell::new(SeekState {
            visible: false,
            playing: false,
            can_seek: false,
            length_us: 0,
            base_pos_us: 0,
            base_instant: Instant::now(),
            rate: 1.0,
            dragging: false,
            drag_start_x: 0.0,
            drag_fraction: 0.0,
            seek_suppress_until: None,
            amplitude: 0.0,
            phase: 0.0,
            last_frame_time_us: None,
            tick_id: None,
            last_shown_sec: -1,
            elapsed_lbl,
            total_lbl,
        }));

        // Cairo draw function
        {
            let st = state.clone();
            area.set_draw_func(move |_area, cr, width, height| {
                let s = st.borrow();
                draw_wavy_bar(cr, f64::from(width), f64::from(height), &s);
            });
        }

        // Unified Click + Drag gesture for seeking
        let drag = gtk4::GestureDrag::new();
        drag.set_button(1);

        {
            let st = state.clone();
            let area_weak = area.downgrade();
            drag.connect_drag_begin(move |_g, start_x, _start_y| {
                let Some(area) = area_weak.upgrade() else {
                    return;
                };
                let mut s = st.borrow_mut();
                if !s.can_seek || s.length_us <= 0 {
                    return;
                }
                s.dragging = true;
                s.drag_start_x = start_x;
                s.drag_fraction = fraction_for_x(start_x, f64::from(area.width()));
                s.update_time_labels(true);
                area.queue_draw();
            });
        }

        {
            let st = state.clone();
            let area_weak = area.downgrade();
            drag.connect_drag_update(move |_g, offset_x, _offset_y| {
                let Some(area) = area_weak.upgrade() else {
                    return;
                };
                let mut s = st.borrow_mut();
                if !s.dragging {
                    return;
                }
                let x = s.drag_start_x + offset_x;
                s.drag_fraction = fraction_for_x(x, f64::from(area.width()));
                s.update_time_labels(true);
                area.queue_draw();
            });
        }

        {
            let st = state.clone();
            let area_weak = area.downgrade();
            let on_seek_rc = Rc::new(on_seek);
            drag.connect_drag_end(move |_g, offset_x, _offset_y| {
                let Some(area) = area_weak.upgrade() else {
                    return;
                };
                let seek_target = {
                    let mut s = st.borrow_mut();
                    if !s.dragging {
                        None
                    } else {
                        let x = s.drag_start_x + offset_x;
                        let frac = fraction_for_x(x, f64::from(area.width()));
                        let pos_us = ((frac * s.length_us as f64).round() as i64)
                            .clamp(0, s.length_us);
                        s.dragging = false;
                        s.base_pos_us = pos_us;
                        s.base_instant = Instant::now();
                        s.seek_suppress_until =
                            Some(Instant::now() + Duration::from_millis(SEEK_SUPPRESS_MS));
                        s.update_time_labels(true);
                        Some(pos_us)
                    }
                };
                area.queue_draw();
                if let Some(pos_us) = seek_target {
                    on_seek_rc(pos_us);
                }
            });
        }

        {
            let st = state.clone();
            let area_weak = area.downgrade();
            drag.connect_cancel(move |_g, _seq| {
                let mut s = st.borrow_mut();
                if s.dragging {
                    s.dragging = false;
                    s.update_time_labels(true);
                    if let Some(area) = area_weak.upgrade() {
                        area.queue_draw();
                    }
                }
            });
        }

        area.add_controller(drag);

        Self {
            container,
            area,
            state,
        }
    }

    pub fn set_popup_visible(&self, visible: bool) {
        {
            let mut s = self.state.borrow_mut();
            let became_visible = !s.visible && visible;
            s.visible = visible;
            if !visible {
                s.dragging = false;
                s.last_frame_time_us = None;
                if let Some(id) = s.tick_id.take() {
                    id.remove();
                }
                return;
            }
            if became_visible {
                s.amplitude = if s.playing && s.length_us > 0 { 1.0 } else { 0.0 };
                s.last_frame_time_us = None;
            }
            s.update_time_labels(true);
        }
        self.area.queue_draw();
        self.sync_tick();
    }

    pub fn clear_seek_suppression(&self) {
        self.state.borrow_mut().seek_suppress_until = None;
    }

    pub fn update_track(
        &self,
        playing: bool,
        can_seek: bool,
        length_us: i64,
        pos_us: i64,
        rate: f64,
    ) {
        {
            let mut s = self.state.borrow_mut();
            let new_len = length_us.max(0);
            let new_pos = pos_us.max(0);
            let interp_now = s.interpolated_pos_us();
            let was_playing = s.playing;
            let prev_len = s.length_us;
            s.playing = playing;
            s.can_seek = can_seek && new_len > 0;
            s.length_us = new_len;
            s.rate = if rate.is_finite() && rate > 0.0 {
                rate
            } else {
                1.0
            };
            if !s.dragging && !s.is_seek_suppressed() {
                let keep_smooth = was_playing
                    && playing
                    && prev_len == new_len
                    && new_len > 0
                    && (new_pos - interp_now).abs() < 450_000;
                if !keep_smooth {
                    s.base_pos_us = new_pos;
                    s.base_instant = Instant::now();
                }
            }
            if !s.visible {
                s.amplitude = if playing && new_len > 0 { 1.0 } else { 0.0 };
            }
            s.update_time_labels(true);
        }
        self.area.set_cursor_from_name(if can_seek && length_us > 0 {
            Some("pointer")
        } else {
            None
        });
        self.area.queue_draw();
        self.sync_tick();
    }

    fn sync_tick(&self) {
        let should_run = self.state.borrow().needs_tick();
        if !should_run {
            let mut s = self.state.borrow_mut();
            s.last_frame_time_us = None;
            if let Some(id) = s.tick_id.take() {
                id.remove();
            }
            return;
        }

        if self.state.borrow().tick_id.is_some() {
            return;
        }

        let st = self.state.clone();
        let id = self.area.add_tick_callback(move |area, clock| {
            let frame_us = clock.frame_time();
            let (keep_going, need_redraw) = {
                let mut s = st.borrow_mut();
                if !s.visible {
                    s.tick_id = None;
                    s.last_frame_time_us = None;
                    return glib::ControlFlow::Break;
                }
                let dt = match s.last_frame_time_us {
                    Some(prev) if frame_us > prev => {
                        ((frame_us - prev) as f64 / 1_000_000.0).min(0.1)
                    }
                    _ => 1.0 / 60.0,
                };
                s.last_frame_time_us = Some(frame_us);

                let target_amp = if s.playing && s.length_us > 0 { 1.0 } else { 0.0 };
                let blend = 1.0 - (-dt * 11.0).exp();
                let prev_amp = s.amplitude;
                s.amplitude += (target_amp - s.amplitude) * blend;
                if (s.amplitude - target_amp).abs() < 0.004 {
                    s.amplitude = target_amp;
                }

                if s.amplitude > 0.001 {
                    s.phase = (s.phase + dt * PHASE_SPEED_RAD_PER_SEC) % TAU;
                }

                if !s.dragging {
                    s.update_time_labels(false);
                }

                let redraw = s.length_us > 0 && (s.amplitude > 0.001 || (prev_amp - s.amplitude).abs() > 0.0001 || s.playing);
                let still_needed = s.needs_tick();
                if !still_needed {
                    s.tick_id = None;
                    s.last_frame_time_us = None;
                }
                (still_needed, redraw)
            };

            if need_redraw {
                area.queue_draw();
            }
            if keep_going {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });

        self.state.borrow_mut().tick_id = Some(id);
    }
}

fn fraction_for_x(x: f64, width: f64) -> f64 {
    let usable = (width - 2.0 * PAD_X).max(1.0);
    ((x - PAD_X) / usable).clamp(0.0, 1.0)
}

fn draw_wavy_bar(cr: &cairo::Context, width: f64, height: f64, s: &SeekState) {
    if width <= 2.0 * PAD_X || height <= 2.0 {
        return;
    }
    let cy = height * 0.5;
    let start_x = PAD_X;
    let end_x = width - PAD_X;
    let track_len = end_x - start_x;

    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(LINE_WIDTH);

    if s.length_us <= 0 {
        cr.set_source_rgba(0.792, 0.769, 0.816, 0.24);
        cr.move_to(start_x, cy);
        cr.line_to(end_x, cy);
        let _ = cr.stroke();
        return;
    }

    let frac = s.fraction();
    let thumb_x = start_x + frac * track_len;

    // 1. Inactive right track
    let right_start = (thumb_x + THUMB_GAP).min(end_x);
    if right_start < end_x - 0.5 {
        cr.set_source_rgba(0.792, 0.769, 0.816, 0.25);
        cr.move_to(right_start, cy);
        cr.line_to(end_x, cy);
        let _ = cr.stroke();
    }

    // 2. Active left track (M3 Expressive sine wave -> flat line interpolation)
    let left_end = (thumb_x - THUMB_GAP).max(start_x);
    if left_end > start_x + 0.5 {
        cr.set_source_rgb(0.816, 0.737, 1.0); // #D0BCFF
        let amp_px = s.amplitude * MAX_WAVE_AMP;
        if amp_px <= 0.04 {
            cr.move_to(start_x, cy);
            cr.line_to(left_end, cy);
            let _ = cr.stroke();
        } else {
            let span = left_end - start_x;
            let step = 1.5;
            let k = TAU / WAVELENGTH_PX;
            let mut x = start_x;
            let mut first = true;
            loop {
                if x > left_end {
                    x = left_end;
                }
                let d_left = (x - start_x).min(8.0) / 8.0;
                let d_right = (left_end - x).min(8.0) / 8.0;
                let env = (d_left.min(d_right) * (span / 10.0).min(1.0)).clamp(0.0, 1.0);
                let smooth = env * env * (3.0 - 2.0 * env);
                let y = cy + amp_px * smooth * ((x - start_x) * k - s.phase).sin();
                if first {
                    cr.move_to(x, y);
                    first = false;
                } else {
                    cr.line_to(x, y);
                }
                if (x - left_end).abs() < 0.001 {
                    break;
                }
                x += step;
            }
            let _ = cr.stroke();
        }
    }

    // 3. Material 3 Expressive vertical pill thumb
    let thumb_w = if s.dragging { 5.2 } else { 4.4 };
    let thumb_h = if s.dragging { 20.0 } else { 17.0 };
    let r = thumb_w * 0.5;
    let tx = thumb_x - r;
    let ty = cy - thumb_h * 0.5;

    if s.dragging {
        cr.set_source_rgb(0.902, 0.867, 1.0);
    } else {
        cr.set_source_rgb(0.816, 0.737, 1.0);
    }
    rounded_pill(cr, tx, ty, thumb_w, thumb_h, r);
    let _ = cr.fill();
}

fn rounded_pill(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let rad = r.min(w * 0.5).min(h * 0.5);
    let pi = std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + w - rad, y + rad, rad, -0.5 * pi, 0.0);
    cr.arc(x + w - rad, y + h - rad, rad, 0.0, 0.5 * pi);
    cr.arc(x + rad, y + h - rad, rad, 0.5 * pi, pi);
    cr.arc(x + rad, y + rad, rad, pi, 1.5 * pi);
    cr.close_path();
}
