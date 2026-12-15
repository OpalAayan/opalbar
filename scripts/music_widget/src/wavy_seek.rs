use std::cell::RefCell;
use std::f64::consts::TAU;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::cairo::{self, LineCap, LineJoin};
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
const DRAW_INTERVAL_KNOWN_US: i64 = 15_500; // ~60 FPS
const DRAW_INTERVAL_INDET_US: i64 = 32_000; // ~30 FPS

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
    hover_x: Option<f64>,
    hover_fraction: Option<f64>,
    seek_suppress_until: Option<Instant>,
    amplitude: f64,
    phase: f64,
    last_frame_time_us: Option<i64>,
    last_draw_frame_us: Option<i64>,
    tick_id: Option<gtk4::TickCallbackId>,
    last_shown_sec: i64,
    elapsed_lbl: gtk4::Label,
    total_lbl: gtk4::Label,
    step_back_btn: glib::WeakRef<gtk4::Button>,
    step_fwd_btn: glib::WeakRef<gtk4::Button>,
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
        if !self.dragging
            && let Some(hf) = self.hover_fraction
            && self.length_us > 0
            && self.can_seek
        {
            let preview_us = ((hf * self.length_us as f64).round() as i64).clamp(0, self.length_us);
            self.elapsed_lbl.set_text(&format_time_us(preview_us));
            self.elapsed_lbl.add_css_class("hovering");
            self.last_shown_sec = -1;
            if force {
                self.total_lbl.set_text(&format_time_us(self.length_us));
                self.total_lbl.set_visible(true);
            }
            return;
        }

        self.elapsed_lbl.remove_css_class("hovering");
        let pos_us = self.interpolated_pos_us();
        let sec = pos_us / 1_000_000;
        if force || sec != self.last_shown_sec {
            self.last_shown_sec = sec;
            self.elapsed_lbl.set_text(&format_time_us(pos_us));
        }
        if force {
            if self.length_us > 0 {
                self.total_lbl.set_text(&format_time_us(self.length_us));
                self.total_lbl.set_visible(true);
            } else {
                self.total_lbl.set_visible(false);
            }
        }
    }

    fn needs_tick(&self) -> bool {
        if !self.visible {
            return false;
        }
        self.playing || self.amplitude > 0.004
    }
}

/// Material 3 Expressive Wavy Seek Bar rendered with Cairo on a `GtkDrawingArea`,
/// capped at ~60 FPS (30 FPS for indeterminate streams) with `-10s`/`+10s` quick-seek
/// controls for players like Metrolist that omit `mpris:length`.
#[derive(Clone)]
pub struct WavySeekBar {
    pub container: gtk4::Box,
    area: gtk4::DrawingArea,
    state: Rc<RefCell<SeekState>>,
}

impl WavySeekBar {
    pub fn new<FAbs, FDelta>(on_seek_abs: FAbs, on_seek_delta: FDelta) -> Self
    where
        FAbs: Fn(i64) + 'static,
        FDelta: Fn(i64) + 'static,
    {
        let on_seek_abs = Rc::new(on_seek_abs);
        let on_seek_delta = Rc::new(on_seek_delta);

        let container = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        container.set_valign(gtk4::Align::Center);

        let elapsed_lbl = gtk4::Label::new(Some("0:00"));
        elapsed_lbl.add_css_class("music-time");
        elapsed_lbl.set_xalign(0.0);
        container.append(&elapsed_lbl);

        let step_back_btn = gtk4::Button::with_label("-10s");
        step_back_btn.add_css_class("music-seek-step-btn");
        step_back_btn.set_tooltip_text(Some("Seek back 10s"));
        step_back_btn.set_valign(gtk4::Align::Center);
        step_back_btn.set_visible(false);
        container.append(&step_back_btn);

        let area = gtk4::DrawingArea::new();
        area.set_content_height(28);
        area.set_hexpand(true);
        area.set_valign(gtk4::Align::Center);
        container.append(&area);

        let step_fwd_btn = gtk4::Button::with_label("+10s");
        step_fwd_btn.add_css_class("music-seek-step-btn");
        step_fwd_btn.set_tooltip_text(Some("Seek forward 10s"));
        step_fwd_btn.set_valign(gtk4::Align::Center);
        step_fwd_btn.set_visible(false);
        container.append(&step_fwd_btn);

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
            hover_x: None,
            hover_fraction: None,
            seek_suppress_until: None,
            amplitude: 0.0,
            phase: 0.0,
            last_frame_time_us: None,
            last_draw_frame_us: None,
            tick_id: None,
            last_shown_sec: -1,
            elapsed_lbl,
            total_lbl,
            step_back_btn: step_back_btn.downgrade(),
            step_fwd_btn: step_fwd_btn.downgrade(),
        }));

        // -10s / +10s quick-seek buttons for length_us == 0 streams (weak Rc prevents ref cycle)
        connect_step_button(&step_back_btn, &state, &on_seek_delta, &area, -10_000_000);
        connect_step_button(&step_fwd_btn, &state, &on_seek_delta, &area, 10_000_000);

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
            let on_seek_rc = on_seek_abs.clone();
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
                        let pos_us =
                            ((frac * s.length_us as f64).round() as i64).clamp(0, s.length_us);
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

        // Hover timestamp preview
        {
            let st = state.clone();
            let area_weak = area.downgrade();
            let motion = gtk4::EventControllerMotion::new();
            motion.connect_motion(move |_m, x, _y| {
                let Some(area) = area_weak.upgrade() else {
                    return;
                };
                let mut s = st.borrow_mut();
                if !s.can_seek || s.length_us <= 0 {
                    if s.hover_x.is_some() {
                        s.hover_x = None;
                        s.hover_fraction = None;
                        s.update_time_labels(true);
                        area.queue_draw();
                    }
                    return;
                }
                let w = f64::from(area.width());
                s.hover_x = Some(x.clamp(PAD_X, (w - PAD_X).max(PAD_X)));
                s.hover_fraction = Some(fraction_for_x(x, w));
                s.update_time_labels(false);
                area.queue_draw();
            });

            let st_leave = state.clone();
            let area_weak2 = area.downgrade();
            motion.connect_leave(move |_| {
                let mut s = st_leave.borrow_mut();
                if s.hover_x.is_some() || s.hover_fraction.is_some() {
                    s.hover_x = None;
                    s.hover_fraction = None;
                    s.update_time_labels(true);
                    if let Some(area) = area_weak2.upgrade() {
                        area.queue_draw();
                    }
                }
            });
            area.add_controller(motion);
        }

        // Scroll wheel seeking (+-5s)
        {
            let st = state.clone();
            let cb = on_seek_delta;
            let area_weak = area.downgrade();
            let scroll =
                gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(move |_ctrl, _dx, dy| {
                let delta_us = if dy < 0.0 { 5_000_000 } else { -5_000_000 };
                let (can_seek, abs_target) = {
                    let mut s = st.borrow_mut();
                    if !s.can_seek {
                        return glib::Propagation::Proceed;
                    }
                    let cur = s.interpolated_pos_us();
                    let next = if s.length_us > 0 {
                        cur.saturating_add(delta_us).clamp(0, s.length_us)
                    } else {
                        cur.saturating_add(delta_us).max(0)
                    };
                    s.base_pos_us = next;
                    s.base_instant = Instant::now();
                    s.seek_suppress_until =
                        Some(Instant::now() + Duration::from_millis(SEEK_SUPPRESS_MS));
                    s.update_time_labels(true);
                    (true, if s.length_us > 0 { Some(next) } else { None })
                };
                if can_seek {
                    if let Some(area) = area_weak.upgrade() {
                        area.queue_draw();
                    }
                    if let Some(pos) = abs_target {
                        on_seek_abs(pos);
                    } else {
                        cb(delta_us);
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            area.add_controller(scroll);
        }

        // Map / unmap lifecycle: re-attach tick callback cleanly to the active frame clock
        {
            let st_map = Rc::downgrade(&state);
            area.connect_map(move |area| {
                let Some(st) = st_map.upgrade() else {
                    return;
                };
                let should_draw = {
                    let mut s = st.borrow_mut();
                    s.last_frame_time_us = None;
                    s.last_draw_frame_us = None;
                    if let Some(id) = s.tick_id.take() {
                        id.remove();
                    }
                    if s.visible {
                        if s.playing && s.amplitude < 0.01 {
                            s.amplitude = 1.0;
                        }
                        s.update_time_labels(true);
                        true
                    } else {
                        false
                    }
                };
                if should_draw {
                    area.queue_draw();
                    sync_tick_for_area(area, &st);
                }
            });

            let st_unmap = Rc::downgrade(&state);
            area.connect_unmap(move |_| {
                let Some(st) = st_unmap.upgrade() else {
                    return;
                };
                let mut s = st.borrow_mut();
                s.dragging = false;
                s.hover_x = None;
                s.hover_fraction = None;
                s.last_frame_time_us = None;
                s.last_draw_frame_us = None;
                if let Some(id) = s.tick_id.take() {
                    id.remove();
                }
            });
        }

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
                s.hover_x = None;
                s.hover_fraction = None;
                s.last_frame_time_us = None;
                s.last_draw_frame_us = None;
                if let Some(id) = s.tick_id.take() {
                    id.remove();
                }
                return;
            }
            s.last_frame_time_us = None;
            s.last_draw_frame_us = None;
            if became_visible || (s.playing && !self.area.is_mapped()) {
                s.amplitude = if s.playing { 1.0 } else { 0.0 };
            }
            s.update_time_labels(true);
        }
        self.area.queue_draw();
        self.sync_tick();
    }

    pub fn resync_animation(&self) {
        {
            let mut s = self.state.borrow_mut();
            s.last_frame_time_us = None;
            s.last_draw_frame_us = None;
            s.amplitude = if s.playing { 1.0 } else { 0.0 };
            if let Some(id) = s.tick_id.take() {
                id.remove();
            }
            s.update_time_labels(true);
        }
        self.area.queue_draw();
        self.sync_tick();
    }

    pub fn clear_seek_suppression(&self) {
        self.state.borrow_mut().seek_suppress_until = None;
    }

    /// Syncs track & authoritative clock from `PlayerState` (`base_pos_us` + `base_instant`)
    /// so the seek bar shares a single clock with `mpris.rs`.
    pub fn update_track(
        &self,
        playing: bool,
        can_seek: bool,
        length_us: i64,
        base_pos_us: i64,
        base_instant: Instant,
        rate: f64,
    ) {
        let (step_back_btn, step_fwd_btn) = {
            let mut s = self.state.borrow_mut();
            let new_len = length_us.max(0);
            let new_base = base_pos_us.max(0);
            s.playing = playing;
            s.can_seek = can_seek;
            s.length_us = new_len;
            s.rate = if rate.is_finite() && rate > 0.0 {
                rate
            } else {
                1.0
            };

            if !s.dragging && !s.is_seek_suppressed() {
                s.base_pos_us = new_base;
                s.base_instant = base_instant;
            }
            if !s.visible {
                s.amplitude = if playing { 1.0 } else { 0.0 };
            }

            s.update_time_labels(true);
            (s.step_back_btn.upgrade(), s.step_fwd_btn.upgrade())
        };

        let show_step_btns = length_us <= 0 && can_seek;
        if let Some(btn) = step_back_btn {
            btn.set_visible(show_step_btns);
        }
        if let Some(btn) = step_fwd_btn {
            btn.set_visible(show_step_btns);
        }

        self.area
            .set_cursor_from_name(if can_seek && length_us > 0 {
                Some("pointer")
            } else {
                None
            });
        self.area.queue_draw();
        self.sync_tick();
    }

    fn sync_tick(&self) {
        sync_tick_for_area(&self.area, &self.state);
    }
}

fn sync_tick_for_area(area: &gtk4::DrawingArea, state: &Rc<RefCell<SeekState>>) {
    let should_run = state.borrow().needs_tick() && area.is_mapped();
    if !should_run {
        let mut s = state.borrow_mut();
        s.last_frame_time_us = None;
        s.last_draw_frame_us = None;
        if let Some(id) = s.tick_id.take() {
            id.remove();
        }
        return;
    }

    if state.borrow().tick_id.is_some() {
        return;
    }

    let st_w = Rc::downgrade(state);
    let id = area.add_tick_callback(move |area, clock| {
        let Some(st) = st_w.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let frame_us = clock.frame_time();
        let (keep_going, need_redraw) = {
            let mut s = st.borrow_mut();
            if !s.visible || !area.is_mapped() {
                s.tick_id = None;
                s.last_frame_time_us = None;
                s.last_draw_frame_us = None;
                return glib::ControlFlow::Break;
            }
            let dt = match s.last_frame_time_us {
                Some(prev) if frame_us > prev => ((frame_us - prev) as f64 / 1_000_000.0).min(0.1),
                _ => 1.0 / 60.0,
            };
            s.last_frame_time_us = Some(frame_us);

            let target_amp = if s.playing { 1.0 } else { 0.0 };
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

            let min_interval = if s.length_us > 0 {
                DRAW_INTERVAL_KNOWN_US
            } else {
                DRAW_INTERVAL_INDET_US
            };
            let draw_due = s
                .last_draw_frame_us
                .is_none_or(|last| frame_us < last || frame_us - last >= min_interval);
            let active_anim = s.amplitude > 0.001
                || (prev_amp - s.amplitude).abs() > 0.0001
                || (s.playing && s.length_us > 0);
            let redraw = draw_due && active_anim;
            if redraw {
                s.last_draw_frame_us = Some(frame_us);
            }

            let still_needed = s.needs_tick();
            if !still_needed {
                s.tick_id = None;
                s.last_frame_time_us = None;
                s.last_draw_frame_us = None;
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

    state.borrow_mut().tick_id = Some(id);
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

    // Indeterminate stream mode (e.g. Metrolist or livestream where length_us == 0)
    if s.length_us <= 0 {
        let amp_px = s.amplitude * (MAX_WAVE_AMP * 0.85);
        if amp_px <= 0.04 {
            cr.set_source_rgba(0.792, 0.769, 0.816, 0.28);
            cr.move_to(start_x, cy);
            cr.line_to(end_x, cy);
            let _ = cr.stroke();
        } else {
            cr.set_source_rgba(0.816, 0.737, 1.0, 0.62);
            stroke_sine_wave(
                cr,
                start_x,
                end_x,
                cy,
                amp_px,
                TAU / (WAVELENGTH_PX * 1.25),
                s.phase,
                12.0,
                1.0,
            );
        }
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
            stroke_sine_wave(
                cr,
                start_x,
                left_end,
                cy,
                amp_px,
                TAU / WAVELENGTH_PX,
                s.phase,
                8.0,
                (span / 10.0).min(1.0),
            );
        }
    }

    // 2b. Subtle hover marker when cursor is over seekable bar
    if !s.dragging
        && s.can_seek
        && let Some(hx) = s.hover_x
    {
        cr.set_source_rgba(0.902, 0.867, 1.0, 0.45);
        cr.set_line_width(2.0);
        cr.move_to(hx, cy - 6.0);
        cr.line_to(hx, cy + 6.0);
        let _ = cr.stroke();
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

fn connect_step_button<FDelta: Fn(i64) + 'static>(
    btn: &gtk4::Button,
    state: &Rc<RefCell<SeekState>>,
    on_seek_delta: &Rc<FDelta>,
    area: &gtk4::DrawingArea,
    delta_us: i64,
) {
    let st_w = Rc::downgrade(state);
    let cb = on_seek_delta.clone();
    let area_weak = area.downgrade();
    btn.connect_clicked(move |_| {
        let Some(st) = st_w.upgrade() else {
            return;
        };
        {
            let mut s = st.borrow_mut();
            let next = s.interpolated_pos_us().saturating_add(delta_us).max(0);
            s.base_pos_us = next;
            s.base_instant = Instant::now();
            s.seek_suppress_until = Some(Instant::now() + Duration::from_millis(SEEK_SUPPRESS_MS));
            s.update_time_labels(true);
        }
        if let Some(a) = area_weak.upgrade() {
            a.queue_draw();
        }
        cb(delta_us);
    });
}

#[allow(clippy::too_many_arguments)]
fn stroke_sine_wave(
    cr: &cairo::Context,
    x0: f64,
    x1: f64,
    cy: f64,
    amp_px: f64,
    k: f64,
    phase: f64,
    taper_px: f64,
    span_scale: f64,
) {
    let step = 2.5;
    let mut x = x0;
    let mut first = true;
    loop {
        if x > x1 {
            x = x1;
        }
        let d_left = (x - x0).min(taper_px) / taper_px;
        let d_right = (x1 - x).min(taper_px) / taper_px;
        let env = (d_left.min(d_right) * span_scale).clamp(0.0, 1.0);
        let smooth = env * env * (3.0 - 2.0 * env);
        let y = cy + amp_px * smooth * ((x - x0) * k - phase).sin();
        if first {
            cr.move_to(x, y);
            first = false;
        } else {
            cr.line_to(x, y);
        }
        if (x - x1).abs() < 0.001 {
            break;
        }
        x += step;
    }
    let _ = cr.stroke();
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
