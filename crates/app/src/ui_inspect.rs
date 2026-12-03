//! Fusion 360-style 3D Inspect / Measure tool:
//! - Single pick: 3D line length (with offset dimension line, extension lines,
//!   arrowheads and pill), circular edge / cylinder diameter & radius, face
//!   area & perimeter, vertex coordinates.
//! - Two picks: parallel planes (perpendicular distance + min distance),
//!   non-parallel planes (angle + min distance), parallel 3D lines
//!   (perpendicular distance + min distance), skew / intersecting lines
//!   (angle + min distance), line to plane, circle / cylinder center-to-center
//!   & wall clearance, vertices, or any two B-rep sub-shapes across bodies and
//!   assembly occurrences via OCCT `Shape::min_distance`.
//! - Hover preview, Tab cycling through stacked hits, optional XYZ delta guides,
//!   and one-click copy of measured values.

use std::sync::Arc;

use easycad_model::feature::BodyId;
use easycad_model::occt::{CurveKind, EdgeInfo, FaceInfo, Shape, SubShape, SurfaceKind};
use easycad_model::pick::{EdgeTolerance, Hit, HitKind};
use egui::{pos2, vec2, Align2, Color32, Frame, Margin, Pos2, Rect, RichText, Sense, Stroke, Ui};
use glam::{DAffine3, DQuat, DVec3, Vec2, Vec3};

use crate::app::EasyCadApp;
use crate::pickstack::{PickKey, PickKind};
use crate::theme;
use crate::viewport::gpu::FaceHighlight;
use crate::widgets::{self, Icon};
use crate::worker::Output;

pub const HINT: &str = "Inspect: click edges, faces or vertices to measure (Tab cycles, Esc clears / closes)";

const COL_SEL1: Color32 = Color32::from_rgb(76, 175, 255);
const COL_SEL2: Color32 = Color32::from_rgb(72, 214, 152);
const COL_HOVER: Color32 = Color32::from_rgb(240, 145, 70);
const COL_DIM: Color32 = Color32::from_rgb(248, 250, 252);
const COL_DIM_LINE: Color32 = Color32::from_rgb(90, 195, 255);
const COL_PREVIEW_LINE: Color32 = Color32::from_rgb(240, 165, 95);
const COL_X: Color32 = Color32::from_rgb(235, 95, 95);
const COL_Y: Color32 = Color32::from_rgb(95, 215, 120);
const COL_Z: Color32 = Color32::from_rgb(100, 165, 250);

/// What can be picked in Inspect mode.
#[derive(Clone, Debug)]
pub enum InspectTarget {
    Edge(BodyId, u32),
    Face(BodyId, u32),
    /// A snapped 3D point (edge endpoint or circle center) in the view frame.
    Point {
        pos: DVec3,
        body: Option<BodyId>,
        label: &'static str,
    },
}

impl PartialEq for InspectTarget {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (InspectTarget::Edge(b1, e1), InspectTarget::Edge(b2, e2)) => b1 == b2 && e1 == e2,
            (InspectTarget::Face(b1, f1), InspectTarget::Face(b2, f2)) => b1 == b2 && f1 == f2,
            (
                InspectTarget::Point { pos: p1, .. },
                InspectTarget::Point { pos: p2, .. },
            ) => p1.distance_squared(*p2) < 1e-8,
            _ => false,
        }
    }
}

/// 3D callout elements drawn over the viewport.
#[derive(Clone, Debug)]
pub enum Callout3D {
    DimLine {
        a: DVec3,
        b: DVec3,
        ext_a: Option<DVec3>,
        ext_b: Option<DVec3>,
        label: String,
        color: Color32,
        dashed: bool,
    },
    XyzDelta {
        a: DVec3,
        b: DVec3,
    },
    Badge {
        anchor: DVec3,
        label: String,
        color: Color32,
    },
    Point {
        pos: DVec3,
        color: Color32,
    },
}

/// Computed measurement for 1 or 2 targets.
#[derive(Clone, Debug)]
pub struct Measurement {
    pub primary_label: String,
    pub copy_value: String,
    pub kind_label: String,
    pub rows: Vec<(String, String, Option<String>)>,
    pub callouts: Vec<Callout3D>,
    pub delta_pts: Option<(DVec3, DVec3)>,
}

/// State of the Inspect tool while active.
#[derive(Clone, Debug, Default)]
pub struct InspectUi {
    pub sel: Vec<InspectTarget>,
    pub hover: Option<InspectTarget>,
    /// Candidate hits under the cursor (for Tab cycling).
    pub hits: Vec<InspectTarget>,
    pub hit_idx: usize,
    pub last_cursor: Option<Pos2>,
    /// Show dashed R/G/B ΔX/ΔY/ΔZ guide segments between measured points.
    pub show_xyz: bool,
    /// Cached measurement for `sel` (keyed by model pointer + inch flag).
    cache_key: Option<(usize, bool, Vec<InspectTarget>)>,
    cached: Option<Measurement>,
    /// Cached live hover preview measurement.
    hover_cache_key: Option<(usize, bool, Option<InspectTarget>, Option<InspectTarget>)>,
    hover_cached: Option<Measurement>,
}

impl InspectUi {
    pub fn from_selection(sel: &[PickKey]) -> Self {
        let mut ui = InspectUi::default();
        for k in sel.iter().take(2) {
            match k.kind {
                PickKind::Edge(e) => ui.sel.push(InspectTarget::Edge(k.body, e)),
                PickKind::Face(f) => ui.sel.push(InspectTarget::Face(k.body, f)),
                PickKind::Body => {}
            }
        }
        ui
    }

    pub fn clear(&mut self) {
        self.sel.clear();
        self.cache_key = None;
        self.cached = None;
        self.hover_cache_key = None;
        self.hover_cached = None;
    }

    fn invalidate_cache(&mut self) {
        self.cache_key = None;
        self.cached = None;
        self.hover_cache_key = None;
        self.hover_cached = None;
    }

    /// Cached measurement for the locked selection.
    pub fn measurement(&mut self, m: &Arc<Output>) -> Option<&Measurement> {
        let ptr = Arc::as_ptr(m) as usize;
        let inch = crate::units::inch();
        let need = match &self.cache_key {
            Some((p, i, s)) => *p != ptr || *i != inch || *s != self.sel,
            None => true,
        };
        if need {
            self.cached = match self.sel.as_slice() {
                [a] => compute_single(m, a, COL_DIM_LINE),
                [a, b] => compute_pair(m, a, b, COL_DIM_LINE),
                _ => None,
            };
            self.cache_key = Some((ptr, inch, self.sel.clone()));
        }
        self.cached.as_ref()
    }

    /// Cached live hover preview measurement (when hovering an unselected item).
    fn hover_measurement(&mut self, m: &Arc<Output>) -> Option<&Measurement> {
        let h = self.hover.clone()?;
        let first = match self.sel.as_slice() {
            [] => None,
            [a] if *a != h => Some(a.clone()),
            _ => return None,
        };
        let ptr = Arc::as_ptr(m) as usize;
        let inch = crate::units::inch();
        let need = match &self.hover_cache_key {
            Some((p, i, f, hh)) => *p != ptr || *i != inch || *f != first || *hh != Some(h.clone()),
            None => true,
        };
        if need {
            self.hover_cached = match &first {
                None => compute_single(m, &h, COL_PREVIEW_LINE),
                Some(a) => compute_pair(m, a, &h, COL_PREVIEW_LINE),
            };
            self.hover_cache_key = Some((ptr, inch, first, Some(h)));
        }
        self.hover_cached.as_ref()
    }
}

// ---------------------------------------------------------------- formatting

/// Precise length display respecting mm / in mode (keeps 3 decimals for sub-mm values).
pub fn fmt_dist(mm: f64) -> String {
    let v = if mm.abs() < 1e-9 { 0.0 } else { mm };
    if crate::units::inch() {
        format!("{:.4} in", v / 25.4)
    } else {
        let s = format!("{v:.3}");
        let trimmed = if s.ends_with('0') {
            &s[..s.len() - 1]
        } else {
            &s
        };
        format!("{trimmed} mm")
    }
}

pub fn fmt_dist_num(mm: f64) -> String {
    let v = if mm.abs() < 1e-9 { 0.0 } else { mm };
    if crate::units::inch() {
        format!("{:.4}", v / 25.4)
    } else {
        let s = format!("{v:.3}");
        if s.ends_with('0') {
            s[..s.len() - 1].to_string()
        } else {
            s
        }
    }
}

pub fn fmt_area(mm2: f64) -> String {
    if crate::units::inch() {
        format!("{:.4} in²", mm2 / (25.4 * 25.4))
    } else {
        format!("{mm2:.2} mm²")
    }
}

fn fmt_pt(p: DVec3) -> String {
    format!(
        "({}, {}, {})",
        fmt_dist_num(p.x),
        fmt_dist_num(p.y),
        fmt_dist_num(p.z)
    )
}

fn fmt_angle(deg: f64) -> String {
    format!("{deg:.2}°")
}

// ---------------------------------------------------------------- transforms & topology

fn xf_edge(m: &Output, body: BodyId, edge: u32) -> Option<EdgeInfo> {
    let e = m.meshed(body)?.edges.get(edge as usize)?;
    let xf = m.xf(body);
    if xf == DAffine3::IDENTITY {
        return Some(e.clone());
    }
    let mut out = e.clone();
    out.midpoint = xf.transform_point3(e.midpoint);
    out.tangent = xf.transform_vector3(e.tangent).normalize_or_zero();
    out.start = xf.transform_point3(e.start);
    out.end = xf.transform_point3(e.end);
    out.circle = e.circle.map(|(c, ax, r)| {
        (
            xf.transform_point3(c),
            xf.transform_vector3(ax).normalize_or_zero(),
            r,
        )
    });
    Some(out)
}

fn xf_face(m: &Output, body: BodyId, face: u32) -> Option<FaceInfo> {
    let f = m.meshed(body)?.faces.get(face as usize)?;
    let xf = m.xf(body);
    if xf == DAffine3::IDENTITY {
        return Some(f.clone());
    }
    let mut out = f.clone();
    out.centroid = xf.transform_point3(f.centroid);
    out.point = xf.transform_point3(f.point);
    out.normal = xf.transform_vector3(f.normal).normalize_or_zero();
    out.axis = f.axis.map(|(o, d)| {
        (
            xf.transform_point3(o),
            xf.transform_vector3(d).normalize_or_zero(),
        )
    });
    Some(out)
}

fn apply_affine(s: &Shape, xf: DAffine3) -> Option<Shape> {
    if xf == DAffine3::IDENTITY {
        return Some(s.clone());
    }
    let (_, rot, trans) = xf.to_scale_rotation_translation();
    let (axis, angle) = DQuat::from(rot).to_axis_angle();
    let mut out = if angle.abs() > 1e-12 && axis.length_squared() > 0.5 {
        s.rotated(DVec3::ZERO, axis, angle.to_degrees()).ok()?
    } else {
        s.clone()
    };
    if trans.length_squared() > 1e-24 {
        out = out.translated(trans).ok()?;
    }
    Some(out)
}

fn subshape_of(t: &InspectTarget) -> Option<(BodyId, SubShape)> {
    match *t {
        InspectTarget::Edge(b, e) => Some((b, SubShape::Edge(e))),
        InspectTarget::Face(b, f) => Some((b, SubShape::Face(f))),
        InspectTarget::Point { .. } => None,
    }
}

/// Exact minimum distance and closest points `(dist, on_a, on_b)` in the view frame.
pub fn exact_min_distance(
    m: &Output,
    a: &InspectTarget,
    b: &InspectTarget,
) -> Option<(f64, DVec3, DVec3)> {
    match (a, b) {
        (InspectTarget::Point { pos: p1, .. }, InspectTarget::Point { pos: p2, .. }) => {
            Some((p1.distance(*p2), *p1, *p2))
        }
        (InspectTarget::Point { pos: p, .. }, other) => {
            let (d, q) = point_to_target(m, *p, other)?;
            Some((d, *p, q))
        }
        (other, InspectTarget::Point { pos: p, .. }) => {
            let (d, q) = point_to_target(m, *p, other)?;
            Some((d, q, *p))
        }
        _ => {
            let (ba, sa) = subshape_of(a)?;
            let (bb, sb) = subshape_of(b)?;
            let shape_a = m.shape(ba)?;
            let shape_b = m.shape(bb)?;
            if ba == bb {
                let d = shape_a.min_distance(sa, shape_b, sb).ok()?;
                let xf = m.xf(ba);
                return Some((
                    d.distance,
                    xf.transform_point3(d.on_self),
                    xf.transform_point3(d.on_other),
                ));
            }
            let xfa = m.xf(ba);
            let xfb = m.xf(bb);
            let ta = apply_affine(shape_a, xfa)?;
            let tb = apply_affine(shape_b, xfb)?;
            let d = ta.min_distance(sa, &tb, sb).ok()?;
            Some((d.distance, d.on_self, d.on_other))
        }
    }
}

fn point_to_target(m: &Output, p: DVec3, t: &InspectTarget) -> Option<(f64, DVec3)> {
    match *t {
        InspectTarget::Point { pos, .. } => Some((p.distance(pos), pos)),
        InspectTarget::Edge(b, e) => {
            let ei = xf_edge(m, b, e)?;
            if ei.kind == CurveKind::Line {
                let q = closest_point_on_segment(p, ei.start, ei.end);
                return Some((p.distance(q), q));
            }
            // sample polyline for curved edges
            let mesh = m.mesh(b)?;
            let xf = m.xf(b);
            let mut best: Option<(f64, DVec3)> = None;
            for pl in mesh.edges.iter().filter(|pl| pl.edge == e) {
                for w in pl.points.windows(2) {
                    let s0 = xf.transform_point3(Vec3::from_array(w[0]).as_dvec3());
                    let s1 = xf.transform_point3(Vec3::from_array(w[1]).as_dvec3());
                    let q = closest_point_on_segment(p, s0, s1);
                    let d = p.distance(q);
                    if best.is_none_or(|b| d < b.0) {
                        best = Some((d, q));
                    }
                }
            }
            best.or_else(|| Some((p.distance(ei.midpoint), ei.midpoint)))
        }
        InspectTarget::Face(b, f) => {
            let fi = xf_face(m, b, f)?;
            let mesh = m.mesh(b)?;
            let xf = m.xf(b);
            let mut best: Option<(f64, DVec3)> = None;
            for (k, tri) in mesh.indices.iter().enumerate() {
                if mesh.tri_face.get(k) != Some(&f) {
                    continue;
                }
                let t0 = xf.transform_point3(Vec3::from_array(mesh.positions[tri[0] as usize]).as_dvec3());
                let t1 = xf.transform_point3(Vec3::from_array(mesh.positions[tri[1] as usize]).as_dvec3());
                let t2 = xf.transform_point3(Vec3::from_array(mesh.positions[tri[2] as usize]).as_dvec3());
                let q = closest_point_on_tri(p, t0, t1, t2);
                let d = p.distance(q);
                if best.is_none_or(|b| d < b.0) {
                    best = Some((d, q));
                }
            }
            best.or_else(|| {
                if fi.kind == SurfaceKind::Plane {
                    let q = p - fi.normal * (p - fi.point).dot(fi.normal);
                    Some((p.distance(q), q))
                } else {
                    Some((p.distance(fi.centroid), fi.centroid))
                }
            })
        }
    }
}

fn closest_point_on_segment(p: DVec3, a: DVec3, b: DVec3) -> DVec3 {
    let ab = b - a;
    let l2 = ab.length_squared();
    if l2 < 1e-18 {
        return a;
    }
    let t = ((p - a).dot(ab) / l2).clamp(0.0, 1.0);
    a + ab * t
}

fn closest_point_on_tri(p: DVec3, a: DVec3, b: DVec3, c: DVec3) -> DVec3 {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;
    let d1 = ab.dot(ap);
    let d2 = ac.dot(ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = p - b;
    let d3 = ab.dot(bp);
    let d4 = ac.dot(bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return a + ab * v;
    }
    let cp = p - c;
    let d5 = ab.dot(cp);
    let d6 = ac.dot(cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return a + ac * w;
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return b + (c - b) * w;
    }
    let denom = 1.0 / (va + vb + vc);
    let v = vb * denom;
    let w = vc * denom;
    a + ab * v + ac * w
}

// ---------------------------------------------------------------- measurements

/// Compute measurement for a single picked edge, face or point.
pub fn compute_single(m: &Output, target: &InspectTarget, line_col: Color32) -> Option<Measurement> {
    match *target {
        InspectTarget::Point { pos, label, .. } => {
            let txt = fmt_pt(pos);
            Some(Measurement {
                primary_label: txt.clone(),
                copy_value: txt.clone(),
                kind_label: label.to_string(),
                rows: vec![
                    ("X".into(), fmt_dist(pos.x), Some(fmt_dist_num(pos.x))),
                    ("Y".into(), fmt_dist(pos.y), Some(fmt_dist_num(pos.y))),
                    ("Z".into(), fmt_dist(pos.z), Some(fmt_dist_num(pos.z))),
                ],
                callouts: vec![
                    Callout3D::Point { pos, color: line_col },
                    Callout3D::Badge { anchor: pos, label: txt, color: line_col },
                ],
                delta_pts: None,
            })
        }
        InspectTarget::Edge(body, edge) => {
            let e = xf_edge(m, body, edge)?;
            match e.kind {
                CurveKind::Line => {
                    let len = e.length;
                    let delta = e.end - e.start;
                    // Offset the 3D dimension line cleanly outward along the average adjacent face normal
                    let off_dir = edge_offset_dir(m, body, &e);
                    let off_mag = (len * 0.14).clamp(1.5, 10.0);
                    let da = e.start + off_dir * off_mag;
                    let db = e.end + off_dir * off_mag;
                    let primary = fmt_dist(len);
                    Some(Measurement {
                        primary_label: primary.clone(),
                        copy_value: fmt_dist_num(len),
                        kind_label: "Line length".into(),
                        rows: vec![
                            ("Length".into(), primary.clone(), Some(fmt_dist_num(len))),
                            ("ΔX".into(), fmt_dist(delta.x.abs()), Some(fmt_dist_num(delta.x.abs()))),
                            ("ΔY".into(), fmt_dist(delta.y.abs()), Some(fmt_dist_num(delta.y.abs()))),
                            ("ΔZ".into(), fmt_dist(delta.z.abs()), Some(fmt_dist_num(delta.z.abs()))),
                            ("Start".into(), fmt_pt(e.start), None),
                            ("End".into(), fmt_pt(e.end), None),
                        ],
                        callouts: vec![
                            Callout3D::Point { pos: e.start, color: line_col },
                            Callout3D::Point { pos: e.end, color: line_col },
                            Callout3D::DimLine {
                                a: da,
                                b: db,
                                ext_a: Some(e.start),
                                ext_b: Some(e.end),
                                label: primary,
                                color: line_col,
                                dashed: false,
                            },
                        ],
                        delta_pts: Some((e.start, e.end)),
                    })
                }
                CurveKind::Circle => {
                    let (center, axis, r) = e.circle?;
                    let dia = r * 2.0;
                    let (primary, copy, kind) = if e.closed {
                        (format!("⌀ {}", fmt_dist(dia)), fmt_dist_num(dia), "Circular edge")
                    } else {
                        (format!("R {}", fmt_dist(r)), fmt_dist_num(r), "Arc edge")
                    };
                    // Pick a radial vector on the circle plane
                    let rad = (e.midpoint - center).normalize_or_zero();
                    let rad = if rad.length_squared() < 0.5 {
                        let any = if axis.z.abs() < 0.9 { DVec3::Z } else { DVec3::X };
                        axis.cross(any).normalize()
                    } else {
                        rad
                    };
                    let callouts = if e.closed {
                        vec![
                            Callout3D::Point { pos: center, color: line_col },
                            Callout3D::DimLine {
                                a: center - rad * r,
                                b: center + rad * r,
                                ext_a: None,
                                ext_b: None,
                                label: primary.clone(),
                                color: line_col,
                                dashed: false,
                            },
                        ]
                    } else {
                        vec![
                            Callout3D::Point { pos: center, color: line_col },
                            Callout3D::DimLine {
                                a: center,
                                b: center + rad * r,
                                ext_a: None,
                                ext_b: None,
                                label: primary.clone(),
                                color: line_col,
                                dashed: false,
                            },
                        ]
                    };
                    Some(Measurement {
                        primary_label: primary,
                        copy_value: copy,
                        kind_label: kind.into(),
                        rows: vec![
                            ("Diameter".into(), fmt_dist(dia), Some(fmt_dist_num(dia))),
                            ("Radius".into(), fmt_dist(r), Some(fmt_dist_num(r))),
                            ("Length".into(), fmt_dist(e.length), Some(fmt_dist_num(e.length))),
                            ("Center".into(), fmt_pt(center), None),
                        ],
                        callouts,
                        delta_pts: None,
                    })
                }
                _ => {
                    let primary = fmt_dist(e.length);
                    let chord = e.start.distance(e.end);
                    Some(Measurement {
                        primary_label: primary.clone(),
                        copy_value: fmt_dist_num(e.length),
                        kind_label: "Curved edge".into(),
                        rows: vec![
                            ("Length".into(), primary.clone(), Some(fmt_dist_num(e.length))),
                            ("Chord".into(), fmt_dist(chord), Some(fmt_dist_num(chord))),
                            ("Start".into(), fmt_pt(e.start), None),
                            ("End".into(), fmt_pt(e.end), None),
                        ],
                        callouts: vec![
                            Callout3D::Point { pos: e.start, color: line_col },
                            Callout3D::Point { pos: e.end, color: line_col },
                            Callout3D::Badge { anchor: e.midpoint, label: primary, color: line_col },
                        ],
                        delta_pts: Some((e.start, e.end)),
                    })
                }
            }
        }
        InspectTarget::Face(body, face) => {
            let f = xf_face(m, body, face)?;
            let perim: f64 = m
                .meshed(body)
                .map(|mb| {
                    mb.edges
                        .iter()
                        .filter(|e| e.faces.contains(&face))
                        .map(|e| e.length)
                        .sum()
                })
                .unwrap_or(0.0);
            match f.kind {
                SurfaceKind::Plane => {
                    let area_s = fmt_area(f.area);
                    let mut rows = vec![("Area".into(), area_s.clone(), Some(format!("{:.3}", f.area)))];
                    if perim > 1e-6 {
                        rows.push(("Perimeter".into(), fmt_dist(perim), Some(fmt_dist_num(perim))));
                    }
                    rows.push((
                        "Normal".into(),
                        format!("({:.3}, {:.3}, {:.3})", f.normal.x, f.normal.y, f.normal.z),
                        None,
                    ));
                    rows.push(("Center".into(), fmt_pt(f.centroid), None));
                    Some(Measurement {
                        primary_label: area_s.clone(),
                        copy_value: format!("{:.3}", f.area),
                        kind_label: "Planar face".into(),
                        rows,
                        callouts: vec![Callout3D::Badge {
                            anchor: f.centroid,
                            label: area_s,
                            color: line_col,
                        }],
                        delta_pts: None,
                    })
                }
                SurfaceKind::Cylinder => {
                    let dia = f.radius * 2.0;
                    let primary = format!("⌀ {}", fmt_dist(dia));
                    let mut rows = vec![
                        ("Diameter".into(), fmt_dist(dia), Some(fmt_dist_num(dia))),
                        ("Radius".into(), fmt_dist(f.radius), Some(fmt_dist_num(f.radius))),
                        ("Area".into(), fmt_area(f.area), None),
                    ];
                    if let Some((o, d)) = f.axis {
                        rows.push(("Axis origin".into(), fmt_pt(o), None));
                        rows.push(("Axis dir".into(), format!("({:.3}, {:.3}, {:.3})", d.x, d.y, d.z), None));
                    }
                    Some(Measurement {
                        primary_label: primary.clone(),
                        copy_value: fmt_dist_num(dia),
                        kind_label: "Cylindrical face".into(),
                        rows,
                        callouts: vec![Callout3D::Badge {
                            anchor: f.centroid,
                            label: primary,
                            color: line_col,
                        }],
                        delta_pts: None,
                    })
                }
                SurfaceKind::Sphere | SurfaceKind::Torus | SurfaceKind::Cone | SurfaceKind::Other => {
                    let (primary, copy) = if f.radius > 1e-6 {
                        (format!("R {}", fmt_dist(f.radius)), fmt_dist_num(f.radius))
                    } else {
                        (fmt_area(f.area), format!("{:.3}", f.area))
                    };
                    let mut rows = Vec::new();
                    if f.radius > 1e-6 {
                        rows.push(("Radius".into(), fmt_dist(f.radius), Some(fmt_dist_num(f.radius))));
                        rows.push(("Diameter".into(), fmt_dist(f.radius * 2.0), Some(fmt_dist_num(f.radius * 2.0))));
                    }
                    rows.push(("Area".into(), fmt_area(f.area), Some(format!("{:.3}", f.area))));
                    rows.push(("Center".into(), fmt_pt(f.centroid), None));
                    let kind = match f.kind {
                        SurfaceKind::Sphere => "Spherical face",
                        SurfaceKind::Torus => "Toroidal / fillet face",
                        SurfaceKind::Cone => "Conical face",
                        _ => "Surface",
                    };
                    Some(Measurement {
                        primary_label: primary.clone(),
                        copy_value: copy,
                        kind_label: kind.into(),
                        rows,
                        callouts: vec![Callout3D::Badge {
                            anchor: f.centroid,
                            label: primary,
                            color: line_col,
                        }],
                        delta_pts: None,
                    })
                }
            }
        }
    }
}

/// Direction perpendicular to a straight edge, leaning outward along its adjacent face normals.
fn edge_offset_dir(m: &Output, body: BodyId, e: &EdgeInfo) -> DVec3 {
    let u = (e.end - e.start).normalize_or_zero();
    let mut sum = DVec3::ZERO;
    for &fi in &e.faces {
        if let Some(f) = xf_face(m, body, fi) {
            sum += f.normal;
        }
    }
    let perp = sum - u * sum.dot(u);
    if perp.length_squared() > 1e-6 {
        return perp.normalize();
    }
    let fallback = if u.z.abs() < 0.9 { DVec3::Z } else { DVec3::X };
    u.cross(fallback).normalize()
}

/// Compute rich measurement between two picked targets.
pub fn compute_pair(
    m: &Output,
    a: &InspectTarget,
    b: &InspectTarget,
    line_col: Color32,
) -> Option<Measurement> {
    // 1. Two planar faces
    if let (InspectTarget::Face(ba, fa), InspectTarget::Face(bb, fb)) = (a, b) {
        if let (Some(f1), Some(f2)) = (xf_face(m, *ba, *fa), xf_face(m, *bb, *fb)) {
            if f1.kind == SurfaceKind::Plane && f2.kind == SurfaceKind::Plane {
                return Some(measure_two_planes(m, a, b, &f1, &f2, line_col));
            }
            if f1.kind == SurfaceKind::Cylinder && f2.kind == SurfaceKind::Cylinder {
                if let (Some((c1, ax1)), Some((c2, ax2))) = (f1.axis, f2.axis) {
                    return Some(measure_two_circles(
                        m,
                        a,
                        b,
                        (c1, ax1, f1.radius),
                        (c2, ax2, f2.radius),
                        "Cylinders",
                        line_col,
                    ));
                }
            }
        }
    }

    // 2. Two straight 3D lines or two circular edges
    if let (InspectTarget::Edge(ba, ea), InspectTarget::Edge(bb, eb)) = (a, b) {
        if let (Some(e1), Some(e2)) = (xf_edge(m, *ba, *ea), xf_edge(m, *bb, *eb)) {
            if e1.kind == CurveKind::Line && e2.kind == CurveKind::Line {
                return Some(measure_two_lines(m, a, b, &e1, &e2, line_col));
            }
            if let (Some(c1), Some(c2)) = (e1.circle, e2.circle) {
                return Some(measure_two_circles(m, a, b, c1, c2, "Circles", line_col));
            }
        }
    }

    // 3. Straight 3D line + planar face (either order)
    let line_plane = match (a, b) {
        (InspectTarget::Edge(be, ei), InspectTarget::Face(bf, fi)) => {
            xf_edge(m, *be, *ei)
                .filter(|e| e.kind == CurveKind::Line)
                .and_then(|e| {
                    xf_face(m, *bf, *fi)
                        .filter(|f| f.kind == SurfaceKind::Plane)
                        .map(|f| (e, f, false))
                })
        }
        (InspectTarget::Face(bf, fi), InspectTarget::Edge(be, ei)) => {
            xf_edge(m, *be, *ei)
                .filter(|e| e.kind == CurveKind::Line)
                .and_then(|e| {
                    xf_face(m, *bf, *fi)
                        .filter(|f| f.kind == SurfaceKind::Plane)
                        .map(|f| (e, f, true))
                })
        }
        _ => None,
    };
    if let Some((e, f, _swapped)) = line_plane {
        return Some(measure_line_and_plane(m, a, b, &e, &f, line_col));
    }

    // 4. Circle/cylinder + circle/cylinder (mixed edge + face)
    let circ_a = circle_of(m, a);
    let circ_b = circle_of(m, b);
    if let (Some(c1), Some(c2)) = (circ_a, circ_b) {
        return Some(measure_two_circles(m, a, b, c1, c2, "Circle / cylinder", line_col));
    }

    // 5. Circle/cylinder + planar face
    if let (Some(c), Some(f)) = (circ_a, plane_of(m, b)) {
        return Some(measure_circle_and_plane(m, a, b, c, &f, line_col));
    }
    if let (Some(f), Some(c)) = (plane_of(m, a), circ_b) {
        return Some(measure_circle_and_plane(m, a, b, c, &f, line_col));
    }

    // 6. General fallback: exact OCCT / analytical minimum distance + XYZ delta
    let (dist, q1, q2) = exact_min_distance(m, a, b)?;
    let delta = q2 - q1;
    let primary = fmt_dist(dist);
    let mut callouts = vec![
        Callout3D::Point { pos: q1, color: COL_SEL1 },
        Callout3D::Point { pos: q2, color: COL_SEL2 },
    ];
    if dist > 1e-4 {
        callouts.push(Callout3D::DimLine {
            a: q1,
            b: q2,
            ext_a: None,
            ext_b: None,
            label: primary.clone(),
            color: line_col,
            dashed: false,
        });
    } else {
        callouts.push(Callout3D::Badge {
            anchor: q1,
            label: "0.00 mm (touching)".into(),
            color: line_col,
        });
    }
    Some(Measurement {
        primary_label: primary.clone(),
        copy_value: fmt_dist_num(dist),
        kind_label: "Minimum distance".into(),
        rows: vec![
            ("Distance".into(), primary, Some(fmt_dist_num(dist))),
            ("ΔX".into(), fmt_dist(delta.x.abs()), Some(fmt_dist_num(delta.x.abs()))),
            ("ΔY".into(), fmt_dist(delta.y.abs()), Some(fmt_dist_num(delta.y.abs()))),
            ("ΔZ".into(), fmt_dist(delta.z.abs()), Some(fmt_dist_num(delta.z.abs()))),
            ("Point 1".into(), fmt_pt(q1), None),
            ("Point 2".into(), fmt_pt(q2), None),
        ],
        callouts,
        delta_pts: Some((q1, q2)),
    })
}

fn circle_of(m: &Output, t: &InspectTarget) -> Option<(DVec3, DVec3, f64)> {
    match *t {
        InspectTarget::Edge(b, e) => xf_edge(m, b, e)?.circle,
        InspectTarget::Face(b, f) => {
            let fi = xf_face(m, b, f)?;
            if fi.kind == SurfaceKind::Cylinder {
                let (o, d) = fi.axis?;
                Some((o, d, fi.radius))
            } else {
                None
            }
        }
        InspectTarget::Point { .. } => None,
    }
}

fn plane_of(m: &Output, t: &InspectTarget) -> Option<FaceInfo> {
    let InspectTarget::Face(b, f) = *t else { return None };
    let fi = xf_face(m, b, f)?;
    (fi.kind == SurfaceKind::Plane).then_some(fi)
}

fn measure_two_planes(
    m: &Output,
    a: &InspectTarget,
    b: &InspectTarget,
    f1: &FaceInfo,
    f2: &FaceInfo,
    line_col: Color32,
) -> Measurement {
    let n1 = f1.normal.normalize_or_zero();
    let n2 = f2.normal.normalize_or_zero();
    let cos_a = n1.dot(n2).abs().clamp(0.0, 1.0);
    let angle_deg = cos_a.acos().to_degrees();
    let min = exact_min_distance(m, a, b);

    if angle_deg < 0.05 {
        let signed = (f2.point - f1.point).dot(n1);
        let perp = signed.abs();
        let primary = fmt_dist(perp);
        let (q1, q2, min_d) = min.map(|(d, p1, p2)| (p1, p2, d)).unwrap_or_else(|| {
            let p1 = f1.centroid;
            let p2 = f1.centroid + n1 * signed;
            (p1, p2, perp)
        });
        let p_perp_end = q1 + n1 * (q2 - q1).dot(n1);
        let offset_laterally = (min_d - perp).abs() > 1e-2;
        let mut callouts = vec![
            Callout3D::Point { pos: q1, color: COL_SEL1 },
            Callout3D::Point { pos: p_perp_end, color: COL_SEL2 },
        ];
        if perp > 1e-4 {
            callouts.push(Callout3D::DimLine {
                a: q1,
                b: p_perp_end,
                ext_a: None,
                ext_b: offset_laterally.then_some(q2),
                label: primary.clone(),
                color: line_col,
                dashed: false,
            });
        } else {
            callouts.push(Callout3D::Badge {
                anchor: q1,
                label: "Coplanar (0.00 mm)".into(),
                color: line_col,
            });
        }
        let delta = p_perp_end - q1;
        let mut rows = vec![("Perpendicular".into(), primary.clone(), Some(fmt_dist_num(perp)))];
        if offset_laterally {
            rows.push(("Min distance".into(), fmt_dist(min_d), Some(fmt_dist_num(min_d))));
        }
        rows.push(("Angle".into(), "0.00° (parallel)".into(), Some("0".into())));
        rows.push(("ΔX".into(), fmt_dist(delta.x.abs()), Some(fmt_dist_num(delta.x.abs()))));
        rows.push(("ΔY".into(), fmt_dist(delta.y.abs()), Some(fmt_dist_num(delta.y.abs()))));
        rows.push(("ΔZ".into(), fmt_dist(delta.z.abs()), Some(fmt_dist_num(delta.z.abs()))));
        return Measurement {
            primary_label: primary,
            copy_value: fmt_dist_num(perp),
            kind_label: "Parallel surfaces".into(),
            rows,
            callouts,
            delta_pts: Some((q1, p_perp_end)),
        };
    }

    // Non-parallel planes
    let supp = 180.0 - angle_deg;
    let (min_d, q1, q2) = min.unwrap_or((f1.centroid.distance(f2.centroid), f1.centroid, f2.centroid));
    let mut callouts = vec![
        Callout3D::Point { pos: q1, color: COL_SEL1 },
        Callout3D::Point { pos: q2, color: COL_SEL2 },
    ];
    let (primary, copy) = if min_d > 1e-4 {
        let d_str = fmt_dist(min_d);
        callouts.push(Callout3D::DimLine {
            a: q1,
            b: q2,
            ext_a: None,
            ext_b: None,
            label: format!("{d_str} · {}", fmt_angle(angle_deg)),
            color: line_col,
            dashed: false,
        });
        (d_str, fmt_dist_num(min_d))
    } else {
        let a_str = fmt_angle(angle_deg);
        callouts.push(Callout3D::Badge {
            anchor: q1,
            label: a_str.clone(),
            color: line_col,
        });
        (a_str, format!("{angle_deg:.2}"))
    };
    let delta = q2 - q1;
    Measurement {
        primary_label: primary,
        copy_value: copy,
        kind_label: "Angled surfaces".into(),
        rows: vec![
            ("Angle".into(), fmt_angle(angle_deg), Some(format!("{angle_deg:.2}"))),
            ("Supplement".into(), fmt_angle(supp), Some(format!("{supp:.2}"))),
            ("Min distance".into(), fmt_dist(min_d), Some(fmt_dist_num(min_d))),
            ("ΔX".into(), fmt_dist(delta.x.abs()), Some(fmt_dist_num(delta.x.abs()))),
            ("ΔY".into(), fmt_dist(delta.y.abs()), Some(fmt_dist_num(delta.y.abs()))),
            ("ΔZ".into(), fmt_dist(delta.z.abs()), Some(fmt_dist_num(delta.z.abs()))),
        ],
        callouts,
        delta_pts: (min_d > 1e-4).then_some((q1, q2)),
    }
}

fn measure_two_lines(
    m: &Output,
    a: &InspectTarget,
    b: &InspectTarget,
    e1: &EdgeInfo,
    e2: &EdgeInfo,
    line_col: Color32,
) -> Measurement {
    let u1 = (e1.end - e1.start).normalize_or_zero();
    let u2 = (e2.end - e2.start).normalize_or_zero();
    let cos_a = u1.dot(u2).abs().clamp(0.0, 1.0);
    let angle_deg = cos_a.acos().to_degrees();
    let min = exact_min_distance(m, a, b);

    if angle_deg < 0.05 {
        // Exact perpendicular distance between the two infinite parallel lines
        let v = e2.start - e1.start;
        let perp_vec = v - u1 * v.dot(u1);
        let perp = perp_vec.length();
        // Choose the cleanest perpendicular bridge between the two segments
        let s1a = 0.0_f64;
        let s1b = (e1.end - e1.start).dot(u1);
        let (l1_min, l1_max) = (s1a.min(s1b), s1a.max(s1b));
        let s2a = (e2.start - e1.start).dot(u1);
        let s2b = (e2.end - e1.start).dot(u1);
        let (l2_min, l2_max) = (s2a.min(s2b), s2a.max(s2b));
        let ov_min = l1_min.max(l2_min);
        let ov_max = l1_max.min(l2_max);
        let (p1, p2, ext_b) = if ov_min <= ov_max {
            let t = 0.5 * (ov_min + ov_max);
            let p1 = e1.start + u1 * t;
            (p1, p1 + perp_vec, None)
        } else if l1_max < l2_min {
            let p1 = e1.start + u1 * l1_max;
            let p2 = p1 + perp_vec;
            let near2 = e1.start + u1 * l2_min + perp_vec;
            (p1, p2, Some(near2))
        } else {
            let p1 = e1.start + u1 * l1_min;
            let p2 = p1 + perp_vec;
            let near2 = e1.start + u1 * l2_max + perp_vec;
            (p1, p2, Some(near2))
        };
        let primary = fmt_dist(perp);
        let mut callouts = vec![
            Callout3D::Point { pos: p1, color: COL_SEL1 },
            Callout3D::Point { pos: p2, color: COL_SEL2 },
        ];
        if perp > 1e-4 {
            callouts.push(Callout3D::DimLine {
                a: p1,
                b: p2,
                ext_a: None,
                ext_b,
                label: primary.clone(),
                color: line_col,
                dashed: false,
            });
        } else {
            callouts.push(Callout3D::Badge {
                anchor: p1,
                label: "Collinear (0.00 mm)".into(),
                color: line_col,
            });
        }
        let delta = p2 - p1;
        let mut rows = vec![("Perpendicular".into(), primary.clone(), Some(fmt_dist_num(perp)))];
        if let Some((min_d, _, _)) = min {
            if (min_d - perp).abs() > 1e-2 {
                rows.push(("Min distance".into(), fmt_dist(min_d), Some(fmt_dist_num(min_d))));
            }
        }
        rows.push(("Angle".into(), "0.00° (parallel)".into(), Some("0".into())));
        rows.push(("ΔX".into(), fmt_dist(delta.x.abs()), Some(fmt_dist_num(delta.x.abs()))));
        rows.push(("ΔY".into(), fmt_dist(delta.y.abs()), Some(fmt_dist_num(delta.y.abs()))));
        rows.push(("ΔZ".into(), fmt_dist(delta.z.abs()), Some(fmt_dist_num(delta.z.abs()))));
        rows.push(("Line 1 length".into(), fmt_dist(e1.length), Some(fmt_dist_num(e1.length))));
        rows.push(("Line 2 length".into(), fmt_dist(e2.length), Some(fmt_dist_num(e2.length))));
        return Measurement {
            primary_label: primary,
            copy_value: fmt_dist_num(perp),
            kind_label: "Parallel lines".into(),
            rows,
            callouts,
            delta_pts: Some((p1, p2)),
        };
    }

    // Non-parallel lines (intersecting or skew)
    let supp = 180.0 - angle_deg;
    let (min_d, q1, q2) = min.unwrap_or((e1.midpoint.distance(e2.midpoint), e1.midpoint, e2.midpoint));
    let mut callouts = vec![
        Callout3D::Point { pos: q1, color: COL_SEL1 },
        Callout3D::Point { pos: q2, color: COL_SEL2 },
    ];
    let (primary, copy, kind) = if min_d > 1e-4 {
        let d_str = fmt_dist(min_d);
        callouts.push(Callout3D::DimLine {
            a: q1,
            b: q2,
            ext_a: None,
            ext_b: None,
            label: format!("{d_str} · {}", fmt_angle(angle_deg)),
            color: line_col,
            dashed: false,
        });
        (d_str, fmt_dist_num(min_d), "Skew / angled lines")
    } else {
        let a_str = fmt_angle(angle_deg);
        callouts.push(Callout3D::Badge {
            anchor: q1,
            label: a_str.clone(),
            color: line_col,
        });
        (a_str, format!("{angle_deg:.2}"), "Intersecting lines")
    };
    let delta = q2 - q1;
    Measurement {
        primary_label: primary,
        copy_value: copy,
        kind_label: kind.into(),
        rows: vec![
            ("Angle".into(), fmt_angle(angle_deg), Some(format!("{angle_deg:.2}"))),
            ("Supplement".into(), fmt_angle(supp), Some(format!("{supp:.2}"))),
            ("Min distance".into(), fmt_dist(min_d), Some(fmt_dist_num(min_d))),
            ("ΔX".into(), fmt_dist(delta.x.abs()), Some(fmt_dist_num(delta.x.abs()))),
            ("ΔY".into(), fmt_dist(delta.y.abs()), Some(fmt_dist_num(delta.y.abs()))),
            ("ΔZ".into(), fmt_dist(delta.z.abs()), Some(fmt_dist_num(delta.z.abs()))),
            ("Line 1 length".into(), fmt_dist(e1.length), Some(fmt_dist_num(e1.length))),
            ("Line 2 length".into(), fmt_dist(e2.length), Some(fmt_dist_num(e2.length))),
        ],
        callouts,
        delta_pts: (min_d > 1e-4).then_some((q1, q2)),
    }
}

fn measure_line_and_plane(
    m: &Output,
    a: &InspectTarget,
    b: &InspectTarget,
    e: &EdgeInfo,
    f: &FaceInfo,
    line_col: Color32,
) -> Measurement {
    let u = (e.end - e.start).normalize_or_zero();
    let n = f.normal.normalize_or_zero();
    let ang_deg = u.dot(n).abs().clamp(0.0, 1.0).asin().to_degrees();
    let min = exact_min_distance(m, a, b);

    if ang_deg < 0.05 {
        let signed = (e.midpoint - f.point).dot(n);
        let perp = signed.abs();
        let p_line = e.midpoint;
        let p_plane = p_line - n * signed;
        let primary = fmt_dist(perp);
        let mut callouts = vec![
            Callout3D::Point { pos: p_line, color: COL_SEL1 },
            Callout3D::Point { pos: p_plane, color: COL_SEL2 },
        ];
        let ext_b = min.and_then(|(d, _, q2)| ((d - perp).abs() > 1e-2).then_some(q2));
        if perp > 1e-4 {
            callouts.push(Callout3D::DimLine {
                a: p_line,
                b: p_plane,
                ext_a: None,
                ext_b,
                label: primary.clone(),
                color: line_col,
                dashed: false,
            });
        } else {
            callouts.push(Callout3D::Badge {
                anchor: p_line,
                label: "On plane (0.00 mm)".into(),
                color: line_col,
            });
        }
        let delta = p_plane - p_line;
        let mut rows = vec![("Perpendicular".into(), primary.clone(), Some(fmt_dist_num(perp)))];
        if let Some((min_d, _, _)) = min {
            if (min_d - perp).abs() > 1e-2 {
                rows.push(("Min distance".into(), fmt_dist(min_d), Some(fmt_dist_num(min_d))));
            }
        }
        rows.push(("Angle".into(), "0.00° (parallel)".into(), Some("0".into())));
        rows.push(("ΔX".into(), fmt_dist(delta.x.abs()), Some(fmt_dist_num(delta.x.abs()))));
        rows.push(("ΔY".into(), fmt_dist(delta.y.abs()), Some(fmt_dist_num(delta.y.abs()))));
        rows.push(("ΔZ".into(), fmt_dist(delta.z.abs()), Some(fmt_dist_num(delta.z.abs()))));
        return Measurement {
            primary_label: primary,
            copy_value: fmt_dist_num(perp),
            kind_label: "Line parallel to surface".into(),
            rows,
            callouts,
            delta_pts: Some((p_line, p_plane)),
        };
    }

    let (min_d, q1, q2) = min.unwrap_or((e.midpoint.distance(f.centroid), e.midpoint, f.centroid));
    let mut callouts = vec![
        Callout3D::Point { pos: q1, color: COL_SEL1 },
        Callout3D::Point { pos: q2, color: COL_SEL2 },
    ];
    let (primary, copy) = if min_d > 1e-4 {
        let d_str = fmt_dist(min_d);
        callouts.push(Callout3D::DimLine {
            a: q1,
            b: q2,
            ext_a: None,
            ext_b: None,
            label: format!("{d_str} · {}", fmt_angle(ang_deg)),
            color: line_col,
            dashed: false,
        });
        (d_str, fmt_dist_num(min_d))
    } else {
        let a_str = fmt_angle(ang_deg);
        callouts.push(Callout3D::Badge { anchor: q1, label: a_str.clone(), color: line_col });
        (a_str, format!("{ang_deg:.2}"))
    };
    Measurement {
        primary_label: primary,
        copy_value: copy,
        kind_label: "Line to surface".into(),
        rows: vec![
            ("Angle to plane".into(), fmt_angle(ang_deg), Some(format!("{ang_deg:.2}"))),
            ("Min distance".into(), fmt_dist(min_d), Some(fmt_dist_num(min_d))),
            ("Line length".into(), fmt_dist(e.length), Some(fmt_dist_num(e.length))),
        ],
        callouts,
        delta_pts: (min_d > 1e-4).then_some((q1, q2)),
    }
}

fn measure_two_circles(
    m: &Output,
    a: &InspectTarget,
    b: &InspectTarget,
    (c1, ax1, r1): (DVec3, DVec3, f64),
    (c2, ax2, r2): (DVec3, DVec3, f64),
    label: &str,
    line_col: Color32,
) -> Measurement {
    let u1 = ax1.normalize_or_zero();
    let u2 = ax2.normalize_or_zero();
    let angle_deg = u1.dot(u2).abs().clamp(0.0, 1.0).acos().to_degrees();
    let min = exact_min_distance(m, a, b);
    let c_dist = c1.distance(c2);

    if angle_deg < 0.05 {
        let v = c2 - c1;
        let perp_vec = v - u1 * v.dot(u1);
        let axis_dist = perp_vec.length();
        let axial = v.dot(u1).abs();
        let primary_d = if axis_dist > 1e-4 { axis_dist } else { c_dist };
        let primary = fmt_dist(primary_d);
        let (p1, p2) = if axial < 1e-3 {
            (c1, c2)
        } else if axis_dist > 1e-4 {
            (c1, c1 + perp_vec)
        } else {
            (c1, c2)
        };
        let mut callouts = vec![
            Callout3D::Point { pos: c1, color: COL_SEL1 },
            Callout3D::Point { pos: c2, color: COL_SEL2 },
        ];
        if p1.distance(p2) > 1e-4 {
            callouts.push(Callout3D::DimLine {
                a: p1,
                b: p2,
                ext_a: None,
                ext_b: (p2.distance(c2) > 1e-2).then_some(c2),
                label: primary.clone(),
                color: line_col,
                dashed: false,
            });
        } else if let Some((min_d, q1, q2)) = min.filter(|(d, _, _)| *d > 1e-4) {
            callouts.push(Callout3D::DimLine {
                a: q1,
                b: q2,
                ext_a: None,
                ext_b: None,
                label: fmt_dist(min_d),
                color: line_col,
                dashed: false,
            });
        } else {
            callouts.push(Callout3D::Badge {
                anchor: c1,
                label: "Concentric".into(),
                color: line_col,
            });
        }
        let mut rows = vec![("Center / axis dist".into(), fmt_dist(axis_dist), Some(fmt_dist_num(axis_dist)))];
        if axial > 1e-3 {
            rows.push(("Center 3D dist".into(), fmt_dist(c_dist), Some(fmt_dist_num(c_dist))));
            rows.push(("Axial offset".into(), fmt_dist(axial), Some(fmt_dist_num(axial))));
        }
        if let Some((min_d, _, _)) = min {
            rows.push(("Min gap".into(), fmt_dist(min_d), Some(fmt_dist_num(min_d))));
        }
        let max_d = axis_dist + r1 + r2;
        rows.push(("Max (outer-to-outer)".into(), fmt_dist(max_d), Some(fmt_dist_num(max_d))));
        rows.push(("Diameter 1".into(), fmt_dist(r1 * 2.0), Some(fmt_dist_num(r1 * 2.0))));
        rows.push(("Diameter 2".into(), fmt_dist(r2 * 2.0), Some(fmt_dist_num(r2 * 2.0))));
        return Measurement {
            primary_label: if axis_dist < 1e-4 && axial < 1e-4 {
                min.map(|(d, _, _)| fmt_dist(d)).unwrap_or_else(|| "Concentric".into())
            } else {
                primary
            },
            copy_value: if axis_dist < 1e-4 && axial < 1e-4 {
                min.map(|(d, _, _)| fmt_dist_num(d)).unwrap_or_else(|| "0".into())
            } else {
                fmt_dist_num(primary_d)
            },
            kind_label: format!("{label} (parallel axes)"),
            rows,
            callouts,
            delta_pts: (p1.distance(p2) > 1e-4).then_some((p1, p2)),
        };
    }

    let (min_d, q1, q2) = min.unwrap_or((c_dist, c1, c2));
    let primary = fmt_dist(min_d);
    let mut callouts = vec![
        Callout3D::Point { pos: q1, color: COL_SEL1 },
        Callout3D::Point { pos: q2, color: COL_SEL2 },
    ];
    if min_d > 1e-4 {
        callouts.push(Callout3D::DimLine {
            a: q1,
            b: q2,
            ext_a: None,
            ext_b: None,
            label: primary.clone(),
            color: line_col,
            dashed: false,
        });
    }
    Measurement {
        primary_label: primary.clone(),
        copy_value: fmt_dist_num(min_d),
        kind_label: format!("{label} (angled axes)"),
        rows: vec![
            ("Min distance".into(), primary, Some(fmt_dist_num(min_d))),
            ("Axis angle".into(), fmt_angle(angle_deg), Some(format!("{angle_deg:.2}"))),
            ("Center 3D dist".into(), fmt_dist(c_dist), Some(fmt_dist_num(c_dist))),
            ("Diameter 1".into(), fmt_dist(r1 * 2.0), Some(fmt_dist_num(r1 * 2.0))),
            ("Diameter 2".into(), fmt_dist(r2 * 2.0), Some(fmt_dist_num(r2 * 2.0))),
        ],
        callouts,
        delta_pts: (min_d > 1e-4).then_some((q1, q2)),
    }
}

fn measure_circle_and_plane(
    m: &Output,
    a: &InspectTarget,
    b: &InspectTarget,
    (c, ax, r): (DVec3, DVec3, f64),
    f: &FaceInfo,
    line_col: Color32,
) -> Measurement {
    let n = f.normal.normalize_or_zero();
    let u = ax.normalize_or_zero();
    let signed = (c - f.point).dot(n);
    let center_perp = signed.abs();
    let min = exact_min_distance(m, a, b);
    let (min_d, q1, q2) = min.unwrap_or((center_perp, c, c - n * signed));
    let primary = fmt_dist(min_d);
    let mut callouts = vec![
        Callout3D::Point { pos: q1, color: COL_SEL1 },
        Callout3D::Point { pos: q2, color: COL_SEL2 },
    ];
    if min_d > 1e-4 {
        callouts.push(Callout3D::DimLine {
            a: q1,
            b: q2,
            ext_a: None,
            ext_b: None,
            label: primary.clone(),
            color: line_col,
            dashed: false,
        });
    } else if center_perp > 1e-4 {
        callouts.push(Callout3D::DimLine {
            a: c,
            b: c - n * signed,
            ext_a: None,
            ext_b: None,
            label: fmt_dist(center_perp),
            color: line_col,
            dashed: true,
        });
    }
    let mut rows = vec![("Min distance".into(), primary.clone(), Some(fmt_dist_num(min_d)))];
    if u.dot(n).abs() < 0.01 || u.dot(n).abs() > 0.999 {
        rows.push(("Center to plane".into(), fmt_dist(center_perp), Some(fmt_dist_num(center_perp))));
    }
    rows.push(("Diameter".into(), fmt_dist(r * 2.0), Some(fmt_dist_num(r * 2.0))));
    Measurement {
        primary_label: primary,
        copy_value: fmt_dist_num(min_d),
        kind_label: "Circle / cylinder to plane".into(),
        rows,
        callouts,
        delta_pts: (min_d > 1e-4).then_some((q1, q2)),
    }
}

// ---------------------------------------------------------------- picking & interaction

/// Collect inspectable hits under cursor (vertex snap first when right on an endpoint,
/// then edges and faces front-to-back across all visible bodies).
fn hits_at(app: &EasyCadApp, m: &Output, cursor: Pos2, rect: Rect) -> Vec<InspectTarget> {
    let size = Vec2::new(rect.width(), rect.height());
    let local = cursor - rect.min;
    let (o, d) = app.camera.ray(Vec2::new(local.x, local.y), size);
    let tol = if app.camera.ortho {
        EdgeTolerance::ortho(app.camera.world_per_point(size.y) * 6.0)
    } else {
        EdgeTolerance::perspective(6.0, app.camera.fov_y, size.y)
    };
    let raw: Vec<Hit> = m
        .pick_all_any(o, d, tol, &|_| false)
        .into_iter()
        .filter(|h| app.body_visible(h.body))
        .collect();

    let to_screen = |p: DVec3| {
        app.camera
            .project(p.as_vec3(), size)
            .map(|s| pos2(rect.left() + s.x, rect.top() + s.y))
    };

    let mut out: Vec<InspectTarget> = Vec::new();

    // Check if the cursor is right on an endpoint / circle center of the frontmost hit edge(s)
    let mut best_pt: Option<(f32, InspectTarget)> = None;
    for h in raw.iter().take(6) {
        if let HitKind::Edge(e) = h.kind {
            if let Some(ei) = xf_edge(m, h.body, e) {
                let mut candidates = Vec::new();
                if !ei.closed {
                    candidates.push((ei.start, "Vertex"));
                    candidates.push((ei.end, "Vertex"));
                }
                if let Some((c, _, _)) = ei.circle {
                    candidates.push((c, "Circle center"));
                }
                for (pt, label) in candidates {
                    if let Some(sp) = to_screen(pt) {
                        let px = sp.distance(cursor);
                        if px <= 8.0 && best_pt.as_ref().is_none_or(|b| px < b.0) {
                            best_pt = Some((
                                px,
                                InspectTarget::Point {
                                    pos: pt,
                                    body: Some(h.body),
                                    label,
                                },
                            ));
                        }
                    }
                }
            }
        }
    }
    if let Some((_, pt)) = best_pt {
        out.push(pt);
    }

    for h in raw {
        let t = match h.kind {
            HitKind::Edge(e) => InspectTarget::Edge(h.body, e),
            HitKind::Face(f) => InspectTarget::Face(h.body, f),
        };
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// Frame-by-frame viewport interaction while Inspect is active. Returns true when Inspect owns hover/click.
pub fn interact(app: &mut EasyCadApp, ui: &Ui, resp: &egui::Response, rect: Rect) -> bool {
    if app.inspect.is_none() {
        return false;
    }
    let Some(m) = app.model.clone() else {
        return true;
    };
    let hover = resp.hover_pos();
    if let Some(p) = hover {
        let moved = app
            .inspect
            .as_ref()
            .and_then(|i| i.last_cursor)
            .is_none_or(|prev| prev.distance(p) > 2.0);
        if !resp.dragged() {
            let new_hits = hits_at(app, &m, p, rect);
            if let Some(ins) = &mut app.inspect {
                if moved || ins.hits != new_hits {
                    if moved {
                        ins.hit_idx = 0;
                    } else if ins.hit_idx >= new_hits.len() {
                        ins.hit_idx = 0;
                    }
                    ins.hits = new_hits;
                    ins.last_cursor = Some(p);
                }
                ins.hover = ins.hits.get(ins.hit_idx).cloned();
            }
        }
        // Tab / Shift+Tab cycles stacked hits under the cursor
        if !ui.ctx().text_edit_focused() {
            let delta = if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)) {
                -1isize
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)) {
                1isize
            } else {
                0isize
            };
            if delta != 0 {
                if let Some(ins) = &mut app.inspect {
                    let n = ins.hits.len();
                    if n > 1 {
                        ins.hit_idx = (ins.hit_idx as isize + delta).rem_euclid(n as isize) as usize;
                        ins.hover = ins.hits.get(ins.hit_idx).cloned();
                    }
                }
            }
        }
    } else if let Some(ins) = &mut app.inspect {
        ins.hover = None;
        ins.hits.clear();
        ins.hit_idx = 0;
    }

    if resp.clicked_by(egui::PointerButton::Primary) {
        if let Some(ins) = &mut app.inspect {
            match ins.hover.clone() {
                Some(t) => {
                    if ins.sel.len() == 1 && ins.sel[0] == t {
                        ins.sel.clear();
                    } else if ins.sel.len() == 1 {
                        ins.sel.push(t);
                    } else {
                        ins.sel = vec![t];
                    }
                    ins.invalidate_cache();
                }
                None => {
                    ins.clear();
                }
            }
        }
    }
    true
}

// ---------------------------------------------------------------- highlights & 3D painting

/// GPU face highlights for selected and hovered faces in Inspect mode.
pub fn face_highlights(app: &EasyCadApp, m: &Output) -> Vec<FaceHighlight> {
    let Some(ins) = &app.inspect else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push_face = |body: BodyId, face: u32, color: [f32; 4]| {
        if let Some(mesh) = m.mesh(body) {
            let model = match m.ctx_body(body) {
                Some(c) => crate::ui_viewport::to_mat4(
                    app.tween_occurrence(&c.path) * crate::ui_assembly::display_xf(app, c),
                ),
                None => crate::ui_viewport::to_mat4(app.tween_body(body)),
            };
            out.push(FaceHighlight {
                mesh: mesh.clone(),
                face,
                color,
                xray: false,
                model,
            });
        }
    };
    for (i, t) in ins.sel.iter().enumerate() {
        if let InspectTarget::Face(b, f) = *t {
            let col = if i == 0 {
                [0.30, 0.69, 1.0, 0.45]
            } else {
                [0.28, 0.84, 0.60, 0.45]
            };
            push_face(b, f, col);
        }
    }
    if let Some(InspectTarget::Face(b, f)) = &ins.hover {
        if !ins.sel.contains(&InspectTarget::Face(*b, *f)) {
            push_face(*b, *f, crate::ui_viewport::HOVER_COLOR);
        }
    }
    out
}

/// Paint selected/hovered edges and 3D dimension callouts over the viewport.
pub fn paint(app: &mut EasyCadApp, p: &egui::Painter, rect: Rect) {
    if app.inspect.is_none() {
        return;
    }
    let Some(m) = app.model.clone() else {
        return;
    };
    let size = Vec2::new(rect.width(), rect.height());
    let to_screen = |q: DVec3| {
        app.camera
            .project(q.as_vec3(), size)
            .map(|s| pos2(rect.left() + s.x, rect.top() + s.y))
    };

    // Draw selected & hovered edges / points
    let (sel, hover, show_xyz) = {
        let ins = app.inspect.as_ref().unwrap();
        (ins.sel.clone(), ins.hover.clone(), ins.show_xyz)
    };

    for (i, t) in sel.iter().enumerate() {
        let col = if i == 0 { COL_SEL1 } else { COL_SEL2 };
        match *t {
            InspectTarget::Edge(b, e) => draw_edge_overlay(p, app, &m, rect, b, e, col, 3.2),
            InspectTarget::Point { pos, .. } => {
                if let Some(sp) = to_screen(pos) {
                    p.circle_filled(sp, 5.0, col);
                    p.circle_stroke(sp, 5.0, Stroke::new(1.5, Color32::WHITE));
                }
            }
            InspectTarget::Face(_, _) => {}
        }
    }
    if let Some(h) = &hover {
        if !sel.contains(h) {
            match *h {
                InspectTarget::Edge(b, e) => draw_edge_overlay(p, app, &m, rect, b, e, COL_HOVER, 2.6),
                InspectTarget::Point { pos, .. } => {
                    if let Some(sp) = to_screen(pos) {
                        p.circle_stroke(sp, 6.0, Stroke::new(2.0, COL_HOVER));
                        p.circle_filled(sp, 2.5, COL_HOVER);
                    }
                }
                InspectTarget::Face(_, _) => {}
            }
        }
    }

    // Compute (cached) measurement & hover preview
    let (locked_meas, preview_meas) = {
        let ins = app.inspect.as_mut().unwrap();
        let l = ins.measurement(&m).cloned();
        let h = ins.hover_measurement(&m).cloned();
        (l, h)
    };

    if let Some(meas) = &locked_meas {
        if show_xyz {
            if let Some((a, b)) = meas.delta_pts {
                draw_xyz_delta(p, &to_screen, a, b);
            }
        }
        for c in &meas.callouts {
            draw_callout(p, &to_screen, c, false);
        }
    }
    if let Some(prev) = &preview_meas {
        // When nothing is selected, show hover preview cleanly; when 1 is selected,
        // show a dashed preview distance line to the hovered second target
        for c in &prev.callouts {
            draw_callout(p, &to_screen, c, !sel.is_empty());
        }
    }
}

fn draw_edge_overlay(
    p: &egui::Painter,
    app: &EasyCadApp,
    m: &Output,
    rect: Rect,
    body: BodyId,
    e: u32,
    col: Color32,
    width: f32,
) {
    let Some(mesh) = m.mesh(body) else { return };
    let xf = match m.ctx_body(body) {
        Some(c) => crate::ui_assembly::display_xf(app, c),
        None => DAffine3::IDENTITY,
    };
    let size = Vec2::new(rect.width(), rect.height());
    let to_screen = |q: [f32; 3]| {
        let w = xf.transform_point3(Vec3::from_array(q).as_dvec3()).as_vec3();
        app.camera
            .project(w, size)
            .map(|s| pos2(rect.left() + s.x, rect.top() + s.y))
    };
    for pl in mesh.edges.iter().filter(|pl| pl.edge == e) {
        let mut run = Vec::with_capacity(pl.points.len());
        for pt in &pl.points {
            if let Some(s) = to_screen(*pt) {
                run.push(s);
            } else if run.len() >= 2 {
                p.add(egui::Shape::line(std::mem::take(&mut run), Stroke::new(width, col)));
            } else {
                run.clear();
            }
        }
        if run.len() >= 2 {
            p.add(egui::Shape::line(run, Stroke::new(width, col)));
        }
    }
}

fn draw_callout(
    p: &egui::Painter,
    to_screen: &impl Fn(DVec3) -> Option<Pos2>,
    c: &Callout3D,
    force_dashed: bool,
) {
    match c {
        Callout3D::Point { pos, color } => {
            if let Some(sp) = to_screen(*pos) {
                p.circle_filled(sp, 3.5, *color);
                p.circle_stroke(sp, 3.5, Stroke::new(1.0, Color32::from_black_alpha(180)));
            }
        }
        Callout3D::Badge { anchor, label, color } => {
            if let Some(sp) = to_screen(*anchor) {
                let pos = sp + vec2(0.0, -18.0);
                p.line_segment([sp, pos], Stroke::new(1.2, color.gamma_multiply(0.8)));
                draw_pill(p, pos, label, *color);
            }
        }
        Callout3D::DimLine {
            a,
            b,
            ext_a,
            ext_b,
            label,
            color,
            dashed,
        } => {
            let (Some(sa), Some(sb)) = (to_screen(*a), to_screen(*b)) else {
                return;
            };
            let ext_col = color.gamma_multiply(0.6);
            if let Some(ea) = ext_a.and_then(to_screen) {
                draw_dashed_line(p, ea, sa, Stroke::new(1.1, ext_col), 4.0, 3.0);
            }
            if let Some(eb) = ext_b.and_then(to_screen) {
                draw_dashed_line(p, eb, sb, Stroke::new(1.1, ext_col), 4.0, 3.0);
            }
            let st = Stroke::new(2.0, *color);
            if *dashed || force_dashed {
                draw_dashed_line(p, sa, sb, st, 6.0, 4.0);
            } else {
                p.line_segment([sa, sb], st);
            }
            let dv = sb - sa;
            let len_px = dv.length();
            if len_px >= 16.0 {
                let dir = dv / len_px;
                draw_arrowhead(p, sa, dir, *color);
                draw_arrowhead(p, sb, -dir, *color);
            }
            let mid = pos2((sa.x + sb.x) * 0.5, (sa.y + sb.y) * 0.5);
            let pill_pos = if len_px < 48.0 {
                let perp = if len_px > 1.0 {
                    vec2(-dv.y / len_px, dv.x / len_px)
                } else {
                    vec2(0.0, -1.0)
                };
                mid + perp * 20.0
            } else {
                mid
            };
            draw_pill(p, pill_pos, label, *color);
        }
        Callout3D::XyzDelta { a, b } => {
            draw_xyz_delta(p, to_screen, *a, *b);
        }
    }
}

fn draw_xyz_delta(
    p: &egui::Painter,
    to_screen: &impl Fn(DVec3) -> Option<Pos2>,
    a: DVec3,
    b: DVec3,
) {
    let p_x = DVec3::new(b.x, a.y, a.z);
    let p_xy = DVec3::new(b.x, b.y, a.z);
    let segs = [
        (a, p_x, COL_X, "X", (b.x - a.x).abs()),
        (p_x, p_xy, COL_Y, "Y", (b.y - a.y).abs()),
        (p_xy, b, COL_Z, "Z", (b.z - a.z).abs()),
    ];
    for (u, v, col, axis, mag) in segs {
        if mag < 1e-3 {
            continue;
        }
        if let (Some(su), Some(sv)) = (to_screen(u), to_screen(v)) {
            draw_dashed_line(p, su, sv, Stroke::new(1.5, col.gamma_multiply(0.85)), 5.0, 4.0);
            if su.distance(sv) > 28.0 {
                let mid = pos2((su.x + sv.x) * 0.5, (su.y + sv.y) * 0.5);
                p.text(
                    mid + vec2(0.0, -7.0),
                    Align2::CENTER_BOTTOM,
                    format!("{axis} {}", fmt_dist(mag)),
                    theme::mono(10.5),
                    col,
                );
            }
        }
    }
}

fn draw_arrowhead(p: &egui::Painter, tip: Pos2, inward_dir: egui::Vec2, color: Color32) {
    let perp = vec2(-inward_dir.y, inward_dir.x);
    let base = tip + inward_dir * 8.5;
    let pts = vec![tip, base + perp * 3.5, base - perp * 3.5];
    p.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

fn draw_dashed_line(
    p: &egui::Painter,
    a: Pos2,
    b: Pos2,
    stroke: Stroke,
    dash: f32,
    gap: f32,
) {
    let d = b - a;
    let len = d.length();
    if len < 1.0 {
        return;
    }
    let u = d / len;
    let mut t = 0.0;
    while t < len {
        let t1 = (t + dash).min(len);
        p.line_segment([a + u * t, a + u * t1], stroke);
        t += dash + gap;
    }
}

fn draw_pill(p: &egui::Painter, center: Pos2, text: &str, border: Color32) {
    let font = theme::mono(12.0);
    let g = p.layout_no_wrap(text.to_string(), font, COL_DIM);
    let pad = vec2(8.0, 4.0);
    let r = Rect::from_center_size(center, g.size() + pad * 2.0);
    p.rect_filled(r.translate(vec2(0.0, 2.0)), 6.0, Color32::from_black_alpha(95));
    p.rect(
        r,
        6.0,
        theme::CARD.gamma_multiply(0.96),
        Stroke::new(1.3, border),
        egui::StrokeKind::Inside,
    );
    p.galley(r.min + pad, g, COL_DIM);
}

// ---------------------------------------------------------------- floating card

fn target_desc(m: &Output, t: &InspectTarget) -> String {
    match *t {
        InspectTarget::Point { pos, label, .. } => format!("{label} {}", fmt_pt(pos)),
        InspectTarget::Edge(b, e) => {
            let (l, _) = crate::ui_viewport::pick_label(m, &PickKey { body: b, kind: PickKind::Edge(e) });
            let bname = m.body(b).map(|x| x.name.as_str()).unwrap_or("Body");
            format!("{l} · {bname}")
        }
        InspectTarget::Face(b, f) => {
            let (l, _) = crate::ui_viewport::pick_label(m, &PickKey { body: b, kind: PickKind::Face(f) });
            let bname = m.body(b).map(|x| x.name.as_str()).unwrap_or("Body");
            format!("{l} · {bname}")
        }
    }
}

/// Floating Inspect card in the viewport.
pub fn card(app: &mut EasyCadApp, ui: &mut Ui, rect: Rect) {
    if app.inspect.is_none() {
        return;
    }
    let Some(m) = app.model.clone() else {
        return;
    };
    let mut close = false;
    let mut copied: Option<String> = None;

    // Position cleanly under the view cube on the right (or top-right if wide enough)
    let card_w = 296.0;
    let default_pos = pos2(
        (rect.right() - card_w - 16.0).max(rect.left() + 12.0),
        (rect.top() + 195.0).min(rect.bottom() - 220.0).max(rect.top() + 12.0),
    );

    egui::Area::new(egui::Id::unique("inspect_card"))
        .order(egui::Order::Foreground)
        .default_pos(default_pos)
        .movable(true)
        .constrain_to(rect)
        .show(ui.ctx(), |ui| {
            widgets::card_frame()
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(card_w - 24.0);
                    ui.spacing_mut().item_spacing.y = 8.0;

                    // Header
                    ui.horizontal(|ui| {
                        widgets::icon(ui, Icon::Measure, 16.0, theme::ACCENT);
                        ui.label(RichText::new("INSPECT").size(12.0).strong().color(theme::TEXT_STRONG));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if widgets::icon_button(ui, Icon::Cross, 22.0, "Close Inspect (Esc)", true).clicked() {
                                close = true;
                            }
                            let has_sel = app.inspect.as_ref().is_some_and(|i| !i.sel.is_empty());
                            if has_sel && ui.small_button("Clear").clicked() {
                                if let Some(ins) = &mut app.inspect {
                                    ins.clear();
                                }
                            }
                        });
                    });

                    // Selection slots
                    let ins = app.inspect.as_mut().unwrap();
                    let mut remove_idx = None;
                    for slot in 0..2 {
                        ui.horizontal(|ui| {
                            let dot_col = if slot == 0 { COL_SEL1 } else { COL_SEL2 };
                            let (dr, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                            ui.painter().circle_filled(
                                dr.center(),
                                3.5,
                                if slot < ins.sel.len() { dot_col } else { theme::BORDER_CARD },
                            );
                            if let Some(t) = ins.sel.get(slot) {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(target_desc(&m, t)).size(11.5).color(theme::TEXT),
                                    )
                                    .truncate(),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("×").on_hover_text("Remove").clicked() {
                                        remove_idx = Some(slot);
                                    }
                                });
                            } else {
                                let prompt = if slot == 0 {
                                    "Click an edge, face or vertex"
                                } else {
                                    "Click a second item for distance / angle"
                                };
                                ui.label(RichText::new(prompt).size(11.5).color(theme::TEXT_MUTED));
                            }
                        });
                    }
                    if let Some(idx) = remove_idx {
                        ins.sel.remove(idx);
                        ins.invalidate_cache();
                    }

                    // Primary measurement readout & detailed table
                    if let Some(meas) = ins.measurement(&m).cloned() {
                        ui.separator();
                        Frame::new()
                            .fill(theme::PANEL)
                            .stroke(Stroke::new(1.0, theme::BORDER_SOFT))
                            .corner_radius(6.0)
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.label(
                                            RichText::new(&meas.kind_label)
                                                .size(10.5)
                                                .color(theme::TEXT_MUTED),
                                        );
                                        ui.label(
                                            RichText::new(&meas.primary_label)
                                                .font(theme::mono(17.0))
                                                .color(theme::TEXT_STRONG),
                                        );
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if widgets::button(ui, "Copy")
                                            .on_hover_text("Copy value to clipboard")
                                            .clicked()
                                        {
                                            copied = Some(meas.copy_value.clone());
                                        }
                                    });
                                });
                            });

                        egui::Grid::new("inspect_rows")
                            .num_columns(2)
                            .spacing(vec2(10.0, 4.0))
                            .show(ui, |ui| {
                                for (k, v, copy) in &meas.rows {
                                    ui.label(RichText::new(k).size(11.5).color(theme::TEXT_MUTED));
                                    let r = ui.add(
                                        egui::Label::new(
                                            RichText::new(v).font(theme::mono(11.5)).color(theme::TEXT),
                                        )
                                        .sense(if copy.is_some() { Sense::click() } else { Sense::hover() }),
                                    );
                                    if let Some(c) = copy {
                                        if r.on_hover_text("Click to copy").clicked() {
                                            copied = Some(c.clone());
                                        }
                                    }
                                    ui.end_row();
                                }
                            });

                        if meas.delta_pts.is_some() {
                            ui.checkbox(
                                &mut ins.show_xyz,
                                RichText::new("Show XYZ delta guides").size(11.5).color(theme::TEXT_DIM),
                            );
                        }
                    } else {
                        ui.label(
                            RichText::new("Hover any 3D line or surface for a live preview, click to lock. Pick two surfaces, parallel lines, circles or points to measure between them.")
                                .size(11.0)
                                .color(theme::TEXT_MUTED),
                        );
                    }
                });
        });

    if let Some(val) = copied {
        ui.ctx().copy_text(val.clone());
        app.toast(format!("Copied {val}"));
    }
    if close {
        app.inspect = None;
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use easycad_model::document::Document;
    use easycad_model::feature::{BoolOp, FeatureKind, ProfileSel};
    use easycad_model::geom::Plane;
    use easycad_model::sketch::Sketch;
    use crate::worker::{Purpose, Worker};

    fn box_output(w: f64, h: f64, d: f64) -> Arc<Output> {
        let mut doc = Document::new("box");
        let mut sk = Sketch::new("S", Plane::XY);
        sk.rect(glam::DVec2::new(0.0, 0.0), glam::DVec2::new(w, h));
        let sid = doc.add_sketch(sk);
        doc.add_feature(
            "Box",
            FeatureKind::Extrude {
                sketch: sid,
                profiles: ProfileSel::All,
                distance: d.into(),
                symmetric: false,
                reverse: false,
                draft_deg: 0.0.into(),
                op: BoolOp::NewBody,
                target: None,
             ext: None },
        );
        let mut wk = Worker::spawn(|| {});
        wk.submit(Purpose::Model, doc.data.clone(), doc.blobs.clone(), doc.library.clone(), vec![]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            for out in wk.poll() {
                return Arc::new(out);
            }
            assert!(std::time::Instant::now() < deadline, "worker timed out");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn measures_line_parallel_planes_and_parallel_lines() {
        crate::units::set_inch(false);
        let m = box_output(30.0, 20.0, 10.0);
        let b = &m.bodies[0];
        let bid = b.body.id;

        // 1. Single 3D line of length 30
        let x_edges: Vec<u32> = b
            .edges
            .iter()
            .filter(|e| e.kind == CurveKind::Line && (e.length - 30.0).abs() < 1e-4)
            .map(|e| e.index)
            .collect();
        assert_eq!(x_edges.len(), 4);
        let single = compute_single(&m, &InspectTarget::Edge(bid, x_edges[0]), COL_DIM_LINE).unwrap();
        assert_eq!(single.primary_label, "30.00 mm");

        // 2. Parallel planes (top Z=10 and bottom Z=0 -> perpendicular 10.00 mm)
        let top = b.faces.iter().find(|f| f.kind == SurfaceKind::Plane && f.normal.z > 0.99).unwrap().index;
        let bot = b.faces.iter().find(|f| f.kind == SurfaceKind::Plane && f.normal.z < -0.99).unwrap().index;
        let planes = compute_pair(
            &m,
            &InspectTarget::Face(bid, top),
            &InspectTarget::Face(bid, bot),
            COL_DIM_LINE,
        )
        .unwrap();
        assert_eq!(planes.primary_label, "10.00 mm");
        assert_eq!(planes.kind_label, "Parallel surfaces");

        // 3. Two perpendicular planes -> 90.00°
        let right = b.faces.iter().find(|f| f.kind == SurfaceKind::Plane && f.normal.x > 0.99).unwrap().index;
        let ortho = compute_pair(
            &m,
            &InspectTarget::Face(bid, top),
            &InspectTarget::Face(bid, right),
            COL_DIM_LINE,
        )
        .unwrap();
        assert_eq!(ortho.primary_label, "90.00°");

        // 4. Two parallel lines on the same Z=0 face (Y=0 and Y=20 -> 20.00 mm apart)
        let bot_x: Vec<u32> = b
            .edges
            .iter()
            .filter(|e| {
                e.kind == CurveKind::Line
                    && (e.length - 30.0).abs() < 1e-4
                    && e.midpoint.z.abs() < 1e-4
            })
            .map(|e| e.index)
            .collect();
        assert_eq!(bot_x.len(), 2);
        let plines = compute_pair(
            &m,
            &InspectTarget::Edge(bid, bot_x[0]),
            &InspectTarget::Edge(bid, bot_x[1]),
            COL_DIM_LINE,
        )
        .unwrap();
        assert_eq!(plines.primary_label, "20.00 mm");
        assert_eq!(plines.kind_label, "Parallel lines");
    }
}
