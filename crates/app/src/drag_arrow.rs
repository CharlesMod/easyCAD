//! Drag arrow for the Extrude distance (including Two-Sided second arrow) and
//! the offset-plane distance.
//!
//! Designed for Fusion 360-style direct manipulation:
//! - Grabs immediately on mouse-down (no missed drags or leaked region clicks).
//! - Points outward along the pull direction (flips automatically when negative).
//! - Smoothly falls back to screen-space projection when viewing nearly along the
//!   axis so it never freezes or jumps at steep angles.
//! - Zoom-adaptive snap increments (0.1 / 0.5 / 1 / 5 / 10 mm), with Shift for
//!   coarse, Ctrl/Cmd for fine, Alt for free (0.01 mm), Esc to cancel.
//! - Always-visible distance chip beside the arrow; clicking the arrow or chip
//!   without dragging focuses & selects the numeric input for immediate typing.

use egui::{pos2, vec2, Color32, Pos2, Rect, Stroke, Ui};
use glam::{DVec3, Vec2, Vec3};

use crate::app::EasyCadApp;
use crate::dialogs::{Body, Field};
use crate::theme;

/// Which numeric field an arrow controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleId {
    Primary,
    Side2,
}

/// What one open dialog lets the arrow move.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub handle: HandleId,
    /// Axis point at value 0.
    pub base: DVec3,
    /// Unit direction in which the value grows.
    pub dir: DVec3,
    /// World mm the arrow moves per unit of value (0.5 for a symmetric extrude).
    pub per: f64,
    pub value: f64,
    /// Lowest value the drag may reach.
    pub min: f64,
    /// Auto join/cut: the value may go negative, but never inside `|v| < dead`
    /// (0 = no dead zone).
    pub dead: f64,
}

impl Spec {
    pub fn at(&self, v: f64) -> DVec3 {
        self.base + self.dir * self.per * v
    }
}

#[derive(Clone, Debug)]
pub struct ArrowDrag {
    pub spec: Spec,
    pub start_value: f64,
    pub start_text: String,
    /// Axis parameter (world mm) under the pointer when the drag began (if 3D ray worked).
    pub t0: Option<f64>,
    /// Pointer screen position at mouse-down (for screen-space fallback & click detection).
    pub press_pos: Pos2,
    /// Screen-space unit direction of `+spec.dir` at mouse-down.
    pub screen_dir: egui::Vec2,
    /// World mm per screen point at mouse-down.
    pub world_per_pt: f64,
    /// Whether the pointer moved past the click threshold.
    pub moved: bool,
    pub value: f64,
}

/// Step for the held modifiers: Shift 10 mm, Ctrl 0.1 mm, else 1 mm.
pub fn step_for(shift: bool, ctrl: bool) -> f64 {
    if shift {
        10.0
    } else if ctrl {
        0.1
    } else {
        1.0
    }
}

/// Zoom-adaptive snap increment (Fusion 360 style):
/// - Default: snaps to a clean 0.1 / 0.5 / 1 / 5 / 10 mm step matched to zoom.
/// - Shift: coarse (5×–10× larger).
/// - Ctrl/Cmd: fine (0.1 mm, or 0.05 mm when zoomed in close).
/// - Alt: free (0.01 mm).
pub fn adaptive_step(world_per_pt: f64, shift: bool, ctrl: bool, alt: bool) -> f64 {
    if alt {
        return 0.01;
    }
    let raw = (world_per_pt * 8.0).max(1e-4);
    let base: f64 = if raw < 0.25 {
        0.1
    } else if raw < 0.75 {
        0.5
    } else if raw < 3.0 {
        1.0
    } else if raw < 8.0 {
        5.0
    } else {
        10.0
    };
    if shift {
        (base * 5.0).max(5.0)
    } else if ctrl {
        if base <= 0.5 { 0.05 } else { 0.1 }
    } else {
        base
    }
}

/// `raw` rounded to a multiple of `step`, not below `min`.
pub fn quantise(raw: f64, step: f64, min: f64) -> f64 {
    let v = ((raw / step).round() * step).max(min);
    // clean binary noise (0.30000000000000004)
    (v * 1e6).round() / 1e6
}

/// Parameter `t` of the point on the line `p0 + t*dir` (unit `dir`) closest to the
/// ray `o + s*r`. `None` when the ray runs nearly along the axis.
pub fn axis_param(o: DVec3, r: DVec3, p0: DVec3, dir: DVec3) -> Option<f64> {
    let w = p0 - o;
    let b = dir.dot(r);
    let (d, e) = (dir.dot(w), r.dot(w));
    let c = r.dot(r);
    let den = c - b * b;
    // Reject steep angles (< ~18° from axis) where closest-point explodes.
    if den.abs() < 0.09 * c.max(1e-12) {
        return None;
    }
    Some((b * e - c * d) / den)
}

/// The value after dragging: start + travel along the axis, rounded.
pub fn drag_value(spec: &Spec, start_value: f64, t0: f64, t: f64, step: f64) -> f64 {
    let raw = start_value + (t - t0) / spec.per;
    let v = quantise(raw, step, spec.min);
    if spec.dead > 0.0 && v.abs() < spec.dead {
        // never an empty tool: snap to the nearer side of the dead zone
        return if raw < 0.0 { -spec.dead } else { spec.dead };
    }
    v
}

/// Text for a value in a field: "12", "12.5", or "12.25".
pub fn value_text(v: f64) -> String {
    let v = (v * 100.0).round() / 100.0;
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else if ((v * 10.0) - (v * 10.0).round()).abs() < 1e-9 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

fn profile_center(
    sk: &easycad_model::sketch::Sketch,
    sel: &easycad_model::feature::ProfileSel,
) -> Option<glam::DVec2> {
    use easycad_model::geom::Segment2::*;
    let mut lo = glam::DVec2::splat(f64::MAX);
    let mut hi = glam::DVec2::splat(f64::MIN);
    let mut any = false;
    let mut add_loop = |segs: &[easycad_model::geom::Segment2]| {
        for s in segs {
            let pts: Vec<glam::DVec2> = match *s {
                Line { a, b } => vec![a, b],
                Arc { start, end, .. } => vec![start, end],
                Circle { center, radius } => {
                    vec![center - glam::DVec2::splat(radius), center + glam::DVec2::splat(radius)]
                }
            };
            for p in pts {
                lo = lo.min(p);
                hi = hi.max(p);
                any = true;
            }
        }
    };
    let regions = sk.regions();
    let picked = easycad_model::regions::selected_regions(sel, sk, &regions);
    if !picked.is_empty() {
        for i in picked {
            add_loop(&regions[i].outer);
        }
    } else if !regions.is_empty() {
        for r in &regions {
            add_loop(&r.outer);
        }
    } else {
        for pr in &sk.profiles().profiles {
            add_loop(&pr.outer);
        }
    }
    any.then(|| (lo + hi) * 0.5)
}

/// All drag arrows for the currently open dialog (1 for normal Extrude / Offset Plane,
/// 2 for Two-Sided Extrude).
pub fn specs(app: &EasyCadApp) -> Vec<Spec> {
    let Some(d) = app.dialog.as_ref() else { return Vec::new() };
    let view = app.view();
    let vals = crate::adapters::values(view);
    match &d.body {
        Body::Extrude(e) if e.face.is_some() => {
            let Some(f) = e.face.as_ref() else { return Vec::new() };
            let Ok(value) = crate::widgets::eval(&e.distance.text, &vals) else { return Vec::new() };
            let n = f.normal.normalize_or_zero();
            if n == DVec3::ZERO {
                return Vec::new();
            }
            vec![Spec {
                handle: HandleId::Primary,
                base: f.centroid,
                dir: n,
                per: 1.0,
                value,
                min: f64::MIN,
                dead: crate::dialogs::EXTRUDE_DEAD * 2.0,
            }]
        }
        Body::Extrude(e) => {
            if e.through_all {
                return Vec::new();
            }
            let Some(sk) = e.sketch.and_then(|id| view.sketch(id)) else { return Vec::new() };
            let Ok(value) = crate::widgets::eval(&e.distance.text, &vals) else { return Vec::new() };
            let Some(c) = profile_center(sk, &e.profiles) else { return Vec::new() };
            let n = sk.plane.normal.normalize();
            let dir = if e.reverse { -n } else { n };
            let start_off = crate::widgets::eval(&e.start_offset.text, &vals).unwrap_or(0.0);
            let base = sk.plane.to_world(c) + dir * start_off;
            let signed = (e.auto || !e.symmetric) && !e.two_sided;
            let mut out = vec![Spec {
                handle: HandleId::Primary,
                base,
                dir,
                per: if e.symmetric { 0.5 } else { 1.0 },
                value,
                min: if signed { f64::MIN } else { 0.1 },
                dead: if signed { crate::dialogs::EXTRUDE_DEAD * 2.0 } else { 0.0 },
            }];
            if e.two_sided && !e.symmetric {
                let v2 = crate::widgets::eval(&e.distance2.text, &vals).unwrap_or(0.0).max(0.0);
                out.push(Spec {
                    handle: HandleId::Side2,
                    base,
                    dir: -dir,
                    per: 1.0,
                    value: v2,
                    min: 0.0,
                    dead: 0.0,
                });
            }
            out
        }
        Body::Datum(dd) if dd.kind == crate::datum_ui::DatumKind::PlaneOffset => {
            let Some(first) = dd.fields.first() else { return Vec::new() };
            let Ok(value) = crate::widgets::eval(&first.text, &vals) else { return Vec::new() };
            let fid = d.editing.unwrap_or(easycad_model::feature::FeatureId(app.doc.data.next_id));
            let Some(out) = app.preview.as_deref() else { return Vec::new() };
            let Some(pl) = out.result.datums.iter().find_map(|(f, g)| match (f == &fid, g) {
                (true, easycad_model::datum::DatumGeom::Plane(p)) => Some(*p),
                _ => None,
            }) else {
                return Vec::new();
            };
            let dir = if dd.flip { -pl.normal } else { pl.normal }.normalize();
            let on = dd
                .auto
                .as_ref()
                .and_then(|a| a.picks.first())
                .map(|p| p.p - pl.normal * (p.p - pl.origin).dot(pl.normal))
                .unwrap_or(pl.origin);
            vec![Spec {
                handle: HandleId::Primary,
                base: on - dir * value,
                dir,
                per: 1.0,
                value,
                min: f64::MIN,
                dead: 0.0,
            }]
        }
        _ => Vec::new(),
    }
}

/// Primary drag arrow spec (convenience wrapper).
pub fn spec(app: &EasyCadApp) -> Option<Spec> {
    specs(app).into_iter().next()
}

fn field_mut(app: &mut EasyCadApp, handle: HandleId) -> Option<&mut Field> {
    match (&mut app.dialog.as_mut()?.body, handle) {
        (Body::Extrude(e), HandleId::Primary) => Some(&mut e.distance),
        (Body::Extrude(e), HandleId::Side2) => Some(&mut e.distance2),
        (Body::Datum(dd), HandleId::Primary) => dd.fields.first_mut(),
        _ => None,
    }
}

fn seg_dist(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(1e-6)).clamp(0.0, 1.0);
    (a + ab * t).distance(p)
}

const LEN: f32 = 58.0;

fn arrow_accent(app: &EasyCadApp, handle: HandleId, value: f64) -> (Color32, Option<&'static str>) {
    if let Some(d) = &app.dialog {
        if let Body::Extrude(e) = &d.body {
            if handle == HandleId::Side2 {
                return (theme::ACCENT, Some("Side 2"));
            }
            let op = e.live_op(Some(value));
            return match op {
                crate::dialogs::Op::Cut => (theme::RED, Some("Cut")),
                crate::dialogs::Op::Join => (theme::ACCENT, Some("Join")),
                crate::dialogs::Op::NewBody => (theme::ACCENT, Some("New")),
                crate::dialogs::Op::Intersect => (theme::ORANGE, Some("Intersect")),
            };
        }
    }
    (theme::ACCENT, None)
}

struct HandleGeom {
    spec: Spec,
    tail: Pos2,
    tip: Pos2,
    /// Screen-space unit direction of `+spec.dir` (for drag projection).
    pos_dir: egui::Vec2,
    /// Length of a 40-pt world probe projected on screen (small = steep viewing angle).
    screen_probe_len: f32,
    chip_rect: Rect,
}

fn clamp_rect(r: Rect, bounds: Rect) -> Rect {
    let b = bounds.shrink(8.0);
    let mut min = r.min;
    if min.x + r.width() > b.right() {
        min.x = (b.right() - r.width()).max(b.left());
    }
    if min.x < b.left() {
        min.x = b.left();
    }
    if min.y + r.height() > b.bottom() {
        min.y = (b.bottom() - r.height()).max(b.top());
    }
    if min.y < b.top() {
        min.y = b.top();
    }
    Rect::from_min_size(min, r.size())
}

/// Draw the arrow(s) and run their drag. True while any arrow owns the pointer.
pub fn arrow(app: &mut EasyCadApp, ui: &Ui, rect: Rect, resp: &egui::Response) -> bool {
    let live = app.arrow_drag.clone();
    let all_specs = specs(app);
    if all_specs.is_empty() && live.is_none() {
        app.arrow_drag = None;
        return false;
    }
    let size = Vec2::new(rect.width(), rect.height());
    let cam = app.camera.clone();
    let world_per_pt = cam.world_per_point(size.y).max(1e-4) as f64;
    let proj = |q: DVec3| cam.project(q.as_vec3(), size).map(|s| pos2(rect.left() + s.x, rect.top() + s.y));
    let painter = ui.painter_at(rect);

    // Build screen geometry for each arrow handle.
    let mut handles: Vec<HandleGeom> = Vec::new();
    let iter_specs: Vec<Spec> = if all_specs.is_empty() {
        live.iter().map(|g| g.spec.clone()).collect()
    } else {
        all_specs
    };
    for s in iter_specs {
        let is_live = live.as_ref().is_some_and(|g| g.spec.handle == s.handle);
        let spec = if is_live { live.as_ref().unwrap().spec.clone() } else { s };
        let value = if is_live { live.as_ref().unwrap().value } else { spec.value };
        let tail_w = spec.at(value);
        let Some(tail) = proj(tail_w) else { continue };
        let probe = world_per_pt * 40.0;
        let head_pos = proj(tail_w + spec.dir * probe).unwrap_or(tail);
        let sd_pos = head_pos - tail;
        let screen_probe_len = sd_pos.length();
        let pos_dir = if screen_probe_len < 3.0 { vec2(0.0, -1.0) } else { sd_pos / screen_probe_len };
        // Point outward along the pull direction: flip arrowhead when value < 0.
        let vis_dir = if value < -1e-6 { -pos_dir } else { pos_dir };
        let tip = tail + vis_dir * LEN;
        let (_, op_tag) = arrow_accent(app, spec.handle, value);
        let badge = match op_tag {
            Some(tag) => format!("{} mm · {tag}", value_text(value)),
            None => format!("{} mm", value_text(value)),
        };
        let galley = painter.layout_no_wrap(badge, theme::mono(11.5), theme::TEXT_STRONG);
        let pad = vec2(8.0, 4.0);
        let bpos = tip + vec2(12.0, -galley.size().y * 0.5 - pad.y);
        let chip_rect = clamp_rect(Rect::from_min_size(bpos, galley.size() + pad * 2.0), rect);
        handles.push(HandleGeom {
            spec,
            tail,
            tip,
            pos_dir,
            screen_probe_len,
            chip_rect,
        });
    }
    if handles.is_empty() {
        app.arrow_drag = None;
        return false;
    }

    let pointer = ui.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()));
    let hit_idx = pointer.and_then(|p| {
        if !rect.contains(p) {
            return None;
        }
        handles.iter().enumerate().find_map(|(i, h)| {
            let on_arrow = seg_dist(p, h.tail, h.tip) < 14.0
                || p.distance(h.tip) < 18.0
                || p.distance(h.tail) < 12.0
                || h.chip_rect.expand(3.0).contains(p);
            on_arrow.then_some(i)
        })
    });

    // Immediate grab on mouse-down (no waiting for egui's drag threshold).
    let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
    if primary_pressed && live.is_none() && resp.hovered() {
        if let (Some(idx), Some(p)) = (hit_idx, pointer) {
            let h = &handles[idx];
            let (o, r) = cam.ray(Vec2::new(p.x - rect.left(), p.y - rect.top()), size);
            let t0 = if h.screen_probe_len >= 12.0 {
                axis_param(o.as_dvec3(), r.as_dvec3(), h.spec.base, h.spec.dir)
            } else {
                None
            };
            let text = field_mut(app, h.spec.handle).map(|f| f.text.clone()).unwrap_or_default();
            app.arrow_drag = Some(ArrowDrag {
                spec: h.spec.clone(),
                start_value: h.spec.value,
                start_text: text,
                t0,
                press_pos: p,
                screen_dir: h.pos_dir,
                world_per_pt,
                moved: false,
                value: h.spec.value,
            });
        }
    }

    let mut owns = hit_idx.is_some() && resp.hovered();
    let mut step_hint: Option<f64> = None;

    if let Some(mut g) = app.arrow_drag.clone() {
        owns = true;
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        let (shift, ctrl, alt) = ui.input(|i| (i.modifiers.shift, i.modifiers.ctrl || i.modifiers.command, i.modifiers.alt));
        let esc = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let down = ui.input(|i| i.pointer.primary_down());
        if esc {
            if let Some(f) = field_mut(app, g.spec.handle) {
                f.text = g.start_text.clone();
                f.select = true;
            }
            app.arrow_drag = None;
            app.dragging = false;
            app.request_preview();
            return true;
        }
        let step = adaptive_step(g.world_per_pt, shift, ctrl, alt);
        step_hint = Some(step);
        if let Some(p) = ui.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos())) {
            if p.distance(g.press_pos) > 3.0 {
                g.moved = true;
            }
            if g.moved {
                let (o, r) = cam.ray(Vec2::new(p.x - rect.left(), p.y - rect.top()), size);
                // Prefer exact 3D ray-axis intersection when well-conditioned;
                // smoothly fall back to screen-space projection along `screen_dir`
                // when looking nearly along the axis.
                let delta_t = match (g.t0, axis_param(o.as_dvec3(), r.as_dvec3(), g.spec.base, g.spec.dir)) {
                    (Some(t0), Some(t)) => t - t0,
                    _ => {
                        let d_px = p - g.press_pos;
                        (d_px.dot(g.screen_dir) as f64) * g.world_per_pt
                    }
                };
                let v = drag_value(&g.spec, g.start_value, 0.0, delta_t, step);
                if (v - g.value).abs() > 1e-9 {
                    g.value = v;
                    if let Some(f) = field_mut(app, g.spec.handle) {
                        f.text = value_text(v);
                    }
                    app.dragging = true;
                    app.request_preview();
                }
                app.arrow_drag = Some(g.clone());
            }
        }
        if !down {
            let was_moved = g.moved;
            let handle = g.spec.handle;
            app.arrow_drag = None;
            app.dragging = false;
            if let Some(f) = field_mut(app, handle) {
                f.select = true;
            }
            if was_moved {
                app.request_preview();
            }
        }
    } else if owns {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }

    // Recompute & draw each handle with up-to-date live value.
    let active_drag = app.arrow_drag.clone();
    for (idx, h) in handles.iter().enumerate() {
        let is_dragged = active_drag.as_ref().is_some_and(|g| g.spec.handle == h.spec.handle);
        let hot = is_dragged || (active_drag.is_none() && hit_idx == Some(idx) && resp.hovered());
        let val = if is_dragged { active_drag.as_ref().unwrap().value } else { h.spec.value };
        let tail_w = h.spec.at(val);
        let Some(tail) = proj(tail_w) else { continue };
        let vis_dir = if val < -1e-6 { -h.pos_dir } else { h.pos_dir };
        let tip = tail + vis_dir * LEN;
        let (base_col, op_tag) = arrow_accent(app, h.spec.handle, val);
        let col = if hot { base_col } else { base_col.gamma_multiply(0.88) };

        // Guide stem + origin anchor tick from base (0) to arrow tail.
        if let Some(base_s) = proj(h.spec.base) {
            if base_s.distance(tail) > 3.0 {
                let stem_alpha = if is_dragged { 0.65 } else { 0.35 };
                painter.line_segment([base_s, tail], Stroke::new(if is_dragged { 2.0 } else { 1.4 }, col.gamma_multiply(stem_alpha)));
                let tick_p = vec2(-vis_dir.y, vis_dir.x) * 4.5;
                painter.line_segment([base_s - tick_p, base_s + tick_p], Stroke::new(1.5, col.gamma_multiply(0.65)));
            }
        }

        // Sculpted Fusion-style arrow with crisp dark outline for contrast over any surface
        let perp = vec2(-vis_dir.y, vis_dir.x);
        let head_len = if hot { 18.0 } else { 15.0 };
        let head_half = if hot { 7.5 } else { 6.0 };
        let barb = tip - vis_dir * head_len;
        let notch = tip - vis_dir * (head_len * 0.78);
        let outline = Color32::from_rgba_unmultiplied(12, 14, 18, if hot { 210 } else { 155 });
        let highlight = Color32::from_rgba_unmultiplied(255, 255, 255, if hot { 110 } else { 65 });

        if hot {
            // Soft outer glow on hover/drag
            painter.line_segment([tail, notch], Stroke::new(10.0, col.gamma_multiply(0.20)));
        }
        // Dark contrast halo behind shaft & grip ring
        painter.line_segment([tail, notch], Stroke::new(if hot { 6.0 } else { 4.8 }, outline));
        painter.circle_filled(tail, if hot { 6.6 } else { 5.4 }, outline);

        // Main shaft
        painter.line_segment([tail, notch], Stroke::new(if hot { 3.4 } else { 2.6 }, col));

        // Sculpted barbed arrowhead (dark outline + solid fill + subtle 3D specular edge)
        let poly = vec![
            tip,
            barb + perp * head_half,
            notch,
            barb - perp * head_half,
        ];
        painter.add(egui::Shape::convex_polygon(
            vec![tip, barb + perp * (head_half + 1.4), notch - vis_dir * 1.0, barb - perp * (head_half + 1.4)],
            outline,
            Stroke::NONE,
        ));
        painter.add(egui::Shape::convex_polygon(
            vec![poly[0], poly[1], poly[2]],
            col,
            Stroke::NONE,
        ));
        painter.add(egui::Shape::convex_polygon(
            vec![poly[0], poly[2], poly[3]],
            col.gamma_multiply(0.84),
            Stroke::NONE,
        ));
        painter.line_segment([tip, barb + perp * head_half], Stroke::new(1.0, highlight));

        // Tail grip ring
        painter.circle(tail, if hot { 5.0 } else { 4.0 }, theme::CARD, Stroke::new(2.0, col));

        // Always-visible compact distance chip beside the tip (clamped inside viewport).
        let chip_hover = !is_dragged && pointer.is_some_and(|p| h.chip_rect.expand(2.0).contains(p));
        let badge = match op_tag {
            Some(tag) => format!("{} mm · {tag}", value_text(val)),
            None => format!("{} mm", value_text(val)),
        };
        let galley = painter.layout_no_wrap(
            badge,
            theme::mono(if hot { 12.0 } else { 11.0 }),
            if hot { theme::TEXT_STRONG } else { theme::TEXT },
        );
        let pad = vec2(8.0, 4.0);
        let bpos = tip + vec2(12.0, -galley.size().y * 0.5 - pad.y);
        let brect = clamp_rect(Rect::from_min_size(bpos, galley.size() + pad * 2.0), rect);
        let bg = if hot || chip_hover {
            theme::CARD.gamma_multiply(0.98)
        } else {
            theme::CARD.gamma_multiply(0.86)
        };
        let border = if hot || chip_hover {
            Stroke::new(1.3, col)
        } else {
            Stroke::new(1.0, col.gamma_multiply(0.5))
        };
        painter.rect_filled(brect.translate(vec2(0.0, 1.5)), 6.0, Color32::from_rgba_unmultiplied(0, 0, 0, 90));
        painter.rect(brect, 6.0, bg, border, egui::StrokeKind::Outside);
        painter.galley(brect.min + pad, galley, if hot { theme::TEXT_STRONG } else { theme::TEXT });

        if is_dragged {
            if let Some(st) = step_hint {
                let hint_pos = pos2(
                    brect.left().min(rect.right() - 280.0).max(rect.left() + 8.0),
                    (brect.bottom() + 4.0).min(rect.bottom() - 18.0),
                );
                painter.text(
                    hint_pos,
                    egui::Align2::LEFT_TOP,
                    format!("Step {} mm · Shift coarse · Ctrl fine · Alt free · Esc cancel", value_text(st)),
                    theme::prop(10.5),
                    theme::TEXT_DIM,
                );
            }
        }
    }
    let _ = (Vec3::ZERO, Rect::NOTHING);
    owns
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(per: f64) -> Spec {
        Spec { handle: HandleId::Primary, base: DVec3::ZERO, dir: DVec3::Z, per, value: 5.0, min: 0.1, dead: 0.0 }
    }

    #[test]
    fn steps_follow_modifiers() {
        assert_eq!(step_for(false, false), 1.0);
        assert_eq!(step_for(true, false), 10.0);
        assert_eq!(step_for(false, true), 0.1);
        assert_eq!(step_for(true, true), 10.0);
    }

    #[test]
    fn adaptive_step_follows_zoom_and_modifiers() {
        assert_eq!(adaptive_step(0.01, false, false, false), 0.1);
        assert_eq!(adaptive_step(0.05, false, false, false), 0.5);
        assert_eq!(adaptive_step(0.2, false, false, false), 1.0);
        assert_eq!(adaptive_step(0.5, false, false, false), 5.0);
        assert_eq!(adaptive_step(2.0, false, false, false), 10.0);
        assert_eq!(adaptive_step(0.2, false, false, true), 0.01);
        assert_eq!(adaptive_step(0.2, false, true, false), 0.1);
        assert_eq!(adaptive_step(0.2, true, false, false), 5.0);
    }

    #[test]
    fn quantises_to_steps() {
        assert_eq!(quantise(7.4, 1.0, 0.0), 7.0);
        assert_eq!(quantise(7.6, 1.0, 0.0), 8.0);
        assert_eq!(quantise(14.0, 10.0, 0.0), 10.0);
        assert_eq!(quantise(16.0, 10.0, 0.0), 20.0);
        assert_eq!(quantise(0.34, 0.1, 0.0), 0.3);
        assert_eq!(quantise(-3.0, 1.0, 0.1), 0.1);
    }

    #[test]
    fn closest_point_on_axis() {
        // ray along X at height z=7, passing the Z axis at (0,0,7)
        let t = axis_param(DVec3::new(-10.0, 0.0, 7.0), DVec3::X, DVec3::ZERO, DVec3::Z).unwrap();
        assert!((t - 7.0).abs() < 1e-9);
        // a ray parallel (or nearly parallel) to the axis returns None for screen-space fallback
        assert!(axis_param(DVec3::new(1.0, 0.0, 0.0), DVec3::Z, DVec3::ZERO, DVec3::Z).is_none());
    }

    #[test]
    fn drag_value_and_modifier_switch() {
        let s = spec(1.0);
        assert_eq!(drag_value(&s, 5.0, 0.0, 3.4, 1.0), 8.0);
        assert_eq!(drag_value(&s, 5.0, 0.0, 3.4, 10.0), 10.0);
        assert_eq!(drag_value(&s, 5.0, 0.0, 3.46, 0.1), 8.5);
        assert_eq!(drag_value(&spec(0.5), 5.0, 0.0, 3.0, 1.0), 11.0);
        assert_eq!(drag_value(&s, 5.0, 0.0, -20.0, 1.0), 0.1);
        let a = Spec { min: f64::MIN, dead: 0.1, ..s.clone() };
        assert_eq!(drag_value(&a, 5.0, 0.0, -8.0, 1.0), -3.0);
        assert_eq!(drag_value(&a, 5.0, 0.0, -5.0, 1.0), 0.1);
        assert_eq!(drag_value(&a, 5.0, 0.0, -5.1, 1.0), -0.1);
        assert_eq!(drag_value(&a, 5.0, 0.0, -4.9, 1.0), 0.1);
        assert_eq!(drag_value(&a, 5.0, 0.0, -5.4, 1.0), -0.1);
    }

    #[test]
    fn text_is_short() {
        assert_eq!(value_text(8.0), "8");
        assert_eq!(value_text(8.5), "8.5");
        assert_eq!(value_text(0.25), "0.25");
        assert_eq!(value_text(0.30000000000000004), "0.3");
    }
}
