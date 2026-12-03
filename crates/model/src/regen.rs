//! Regeneration: replay the feature list into bodies, caching the model state after
//! every feature under a chained hash of everything that feature depends on. Undo,
//! redo and re-applying an earlier edit therefore hit the cache for every unchanged
//! prefix and only recompute from the first changed feature.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, OnceLock};

use glam::{DVec2, DVec3};
use occt::{dressup, DressUpReport, Edge, Frame, Mesh, Shape, SurfaceKind};
use serde::Serialize;

use crate::document::{BlobStore, DocData};
use crate::dxf::DxfDrawing;
use crate::feature::*;
use crate::geom::{Plane, Profile, Segment2};
use crate::meshbody::{self, MeshSolid};
use crate::library::{local_mate, place, HoleChoice, Library, PartInfo, PartInstance};
use crate::params::{Expr, Values};
use crate::process::{Fit, FitClass, ProcessProfile, TeardropStyle};
use crate::select::{resolve_edges, resolve_faces, FaceSelector, SelectError, Selector};
use crate::sketch::{segment_point, Sketch, SolveReport};

/// Geometry of a body plus its lazily computed display mesh and cached topology.
pub struct BodyGeom {
    pub shape: Shape,
    meshes: [OnceLock<Result<Arc<Mesh>, String>>; 3],
    faces: OnceLock<Arc<Vec<occt::FaceInfo>>>,
    edges: OnceLock<Arc<Vec<occt::EdgeInfo>>>,
    bbox_scale: OnceLock<f64>,
    mesh_cache_key: OnceLock<u64>,
    /// Names/colours of sub-parts (imported STEP assemblies).
    pub appearance: Option<Appearance>,
    /// Mesh bodies: the closed triangle mesh that *is* the body (`shape` is then an
    /// empty compound). See [`crate::meshbody`].
    pub solid_mesh: Option<Arc<MeshSolid>>,
}

/// A named, optionally coloured sub-part of a body (e.g. one component of a PCB).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SubPart {
    pub name: String,
    /// sRGB 0..1.
    pub color: Option<[f32; 3]>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Appearance {
    pub parts: Vec<SubPart>,
    /// Owning part per face (face index of the body's shape).
    pub face_part: Vec<u32>,
    /// A face's own colour (STEP face style), overriding its part's; empty when no
    /// face has one.
    pub face_color: Vec<Option<[f32; 3]>>,
}

/// Colour used for faces without one.
pub const DEFAULT_COLOR: [f32; 3] = [0.72, 0.74, 0.78];

impl BodyGeom {
    pub fn new(shape: Shape) -> Arc<Self> {
        Arc::new(BodyGeom {
            shape,
            meshes: Default::default(),
            faces: OnceLock::new(),
            edges: OnceLock::new(),
            bbox_scale: OnceLock::new(),
            mesh_cache_key: OnceLock::new(),
            appearance: None,
            solid_mesh: None,
        })
    }
    /// A mesh body's geometry.
    pub fn from_mesh(m: MeshSolid) -> Arc<Self> {
        let shape = Shape::compound(&[]).expect("empty compound");
        Arc::new(BodyGeom {
            shape,
            meshes: Default::default(),
            faces: OnceLock::new(),
            edges: OnceLock::new(),
            bbox_scale: OnceLock::new(),
            mesh_cache_key: OnceLock::new(),
            appearance: None,
            solid_mesh: Some(Arc::new(m)),
        })
    }
    pub fn with_appearance(shape: Shape, appearance: Appearance) -> Arc<Self> {
        Arc::new(BodyGeom {
            shape,
            meshes: Default::default(),
            faces: OnceLock::new(),
            edges: OnceLock::new(),
            bbox_scale: OnceLock::new(),
            mesh_cache_key: OnceLock::new(),
            appearance: Some(appearance),
            solid_mesh: None,
        })
    }
    /// Attach a stable content-addressed key for persistent mesh caching.
    pub fn set_mesh_cache_key(&self, key: u64) {
        let _ = self.mesh_cache_key.set(key);
    }
}

/// A mesh moved rigidly (positions, normals, edge polylines).
fn move_mesh(m: &Mesh, xf: &glam::DAffine3) -> Mesh {
    let p = |v: &[f32; 3]| {
        let q = xf.transform_point3(DVec3::new(v[0] as f64, v[1] as f64, v[2] as f64));
        [q.x as f32, q.y as f32, q.z as f32]
    };
    let n = |v: &[f32; 3]| {
        let q = xf.matrix3 * DVec3::new(v[0] as f64, v[1] as f64, v[2] as f64);
        [q.x as f32, q.y as f32, q.z as f32]
    };
    Mesh {
        positions: m.positions.iter().map(p).collect(),
        normals: m.normals.iter().map(n).collect(),
        indices: m.indices.clone(),
        tri_face: m.tri_face.clone(),
        edges: m.edges.iter().map(|e| occt::EdgePolyline { edge: e.edge, points: e.points.iter().map(p).collect() }).collect(),
    }
}

/// Tessellation levels. `Preview` is for interactive dragging, `Display` the
/// default viewport mesh, `Final` print/export quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum MeshQuality {
    Preview,
    Display,
    Final,
}

impl MeshQuality {
    /// (linear deflection mm, angular deflection deg).
    pub fn deflection(self) -> (f64, f64) {
        match self {
            MeshQuality::Preview => (0.25, 25.0),
            MeshQuality::Display => (MESH_LIN_DEFL, MESH_ANG_DEFL_DEG),
            MeshQuality::Final => (0.02, 8.0),
        }
    }
    fn slot(self) -> usize {
        self as usize
    }
}

/// A library part placed by an `InsertPart` feature.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PartUse {
    pub feature: FeatureId,
    pub part: PartRef,
}

#[derive(Clone)]
pub struct Body {
    pub id: BodyId,
    pub name: String,
    /// Reference bodies (PCBs, library parts) are never booleaned or printed.
    pub reference: bool,
    pub part: Option<PartUse>,
    pub geom: Arc<BodyGeom>,
}

impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Body").field("id", &self.id).field("name", &self.name).field("reference", &self.reference).finish()
    }
}

/// Default display tessellation.
pub const MESH_LIN_DEFL: f64 = 0.05;
pub const MESH_ANG_DEFL_DEG: f64 = 12.0;

impl Body {
    /// The kernel shape. Empty for mesh bodies (see [`Body::mesh_solid`]).
    pub fn shape(&self) -> &Shape {
        &self.geom.shape
    }

    /// Cached face topology of this body (computed once per `BodyGeom`).
    pub fn faces_cached(&self) -> Arc<Vec<occt::FaceInfo>> {
        self.geom
            .faces
            .get_or_init(|| Arc::new(self.geom.shape.faces().unwrap_or_default()))
            .clone()
    }

    /// Cached edge topology of this body (computed once per `BodyGeom`).
    pub fn edges_cached(&self) -> Arc<Vec<occt::EdgeInfo>> {
        self.geom
            .edges
            .get_or_init(|| Arc::new(self.geom.shape.edges().unwrap_or_default()))
            .clone()
    }

    /// Cached diagonal scale of this body's bounding box (`>= 1.0`).
    pub fn bbox_scale(&self) -> f64 {
        *self
            .geom
            .bbox_scale
            .get_or_init(|| self.geom.shape.bbox().map(|b| b.size().length().max(1.0)).unwrap_or(1.0))
    }
    /// The triangle mesh of a mesh body.
    pub fn mesh_solid(&self) -> Option<&MeshSolid> {
        self.geom.solid_mesh.as_deref()
    }
    pub fn is_mesh(&self) -> bool {
        self.geom.solid_mesh.is_some()
    }
    /// Bounding box of a solid or mesh body.
    pub fn bbox(&self) -> Result<occt::BBox, String> {
        match self.mesh_solid() {
            Some(m) => Ok(m.bbox()),
            None => self.shape().bbox().map_err(|e| e.0),
        }
    }
    /// Volume (mm³) of a solid or mesh body.
    pub fn volume(&self) -> Result<f64, String> {
        match self.mesh_solid() {
            Some(m) => Ok(m.volume()),
            None => self.shape().volume().map_err(|e| e.0),
        }
    }
    /// This body moved rigidly: rotated by `angle_deg` about `axis` through the
    /// origin, then translated by `v`.
    pub fn moved(&self, axis: DVec3, angle_deg: f64, v: DVec3) -> Result<Body, String> {
        let geom = match self.mesh_solid() {
            Some(m) => {
                let r = if angle_deg.abs() > 1e-12 { glam::DMat3::from_axis_angle(axis.normalize(), angle_deg.to_radians()) } else { glam::DMat3::IDENTITY };
                BodyGeom::from_mesh(m.transformed(&glam::DAffine3 { matrix3: r, translation: v }))
            }
            None => {
                let mut s = self.shape().clone();
                if angle_deg.abs() > 1e-12 {
                    s = s.rotated(DVec3::ZERO, axis, angle_deg).map_err(|e| e.0)?;
                }
                if v != DVec3::ZERO {
                    s = s.translated(v).map_err(|e| e.0)?;
                }
                // the moved shape tessellates the same: move the meshes already made
                let r = if angle_deg.abs() > 1e-12 { glam::DMat3::from_axis_angle(axis.normalize(), angle_deg.to_radians()) } else { glam::DMat3::IDENTITY };
                let xf = glam::DAffine3 { matrix3: r, translation: v };
                let g = BodyGeom {
                    shape: s,
                    meshes: Default::default(),
                    faces: OnceLock::new(),
                    edges: OnceLock::new(),
                    bbox_scale: OnceLock::new(),
                    mesh_cache_key: OnceLock::new(),
                    appearance: self.geom.appearance.clone(),
                    solid_mesh: None,
                };
                for (k, slot) in self.geom.meshes.iter().enumerate() {
                    if let Some(Ok(m)) = slot.get() {
                        let _ = g.meshes[k].set(Ok(Arc::new(move_mesh(m, &xf))));
                    }
                }
                Arc::new(g)
            }
        };
        Ok(Body { geom, ..self.clone() })
    }
    /// Display mesh (computed once per shape, shared by every cached state).
    pub fn mesh(&self) -> Result<Arc<Mesh>, String> {
        self.mesh_quality(MeshQuality::Display)
    }
    /// Sub-part names and colours (imported assemblies), if any.
    pub fn appearance(&self) -> Option<&Appearance> {
        self.geom.appearance.as_ref()
    }
    /// Colour per face index, if the body has an appearance.
    pub fn face_colors(&self) -> Option<Vec<[f32; 3]>> {
        let a = self.appearance()?;
        Some(
            a.face_part
                .iter()
                .enumerate()
                .map(|(f, p)| a.face_color.get(f).copied().flatten().or_else(|| a.parts.get(*p as usize).and_then(|x| x.color)).unwrap_or(DEFAULT_COLOR))
                .collect(),
        )
    }
    /// Per-vertex colours for a mesh of this body (`DEFAULT_COLOR` where unknown).
    pub fn mesh_colors(&self, q: MeshQuality) -> Result<Vec<[f32; 3]>, String> {
        let m = self.mesh_quality(q)?;
        let mut out = vec![DEFAULT_COLOR; m.positions.len()];
        if let Some(fc) = self.face_colors() {
            for (t, f) in m.indices.iter().zip(&m.tri_face) {
                let c = fc.get(*f as usize).copied().unwrap_or(DEFAULT_COLOR);
                for v in t {
                    out[*v as usize] = c;
                }
            }
        }
        Ok(out)
    }

    /// Mesh at a quality level (computed once per shape and level, shared by every
    /// cached state that holds this geometry).
    pub fn mesh_quality(&self, q: MeshQuality) -> Result<Arc<Mesh>, String> {
        if let Some(m) = &self.geom.solid_mesh {
            // one display mesh for every quality: the triangles are the body
            return self.geom.meshes[0].get_or_init(|| Ok(Arc::new(m.display_mesh()))).clone();
        }
        // When a drag preview asks for Preview quality on a body that is already
        // tessellated at Display or Fine quality (e.g. an unchanged PCB STEP),
        // reuse the existing mesh instead of re-tessellating the shape.
        if q == MeshQuality::Preview {
            for fallback in [MeshQuality::Display, MeshQuality::Final] {
                if let Some(Ok(m)) = self.geom.meshes[fallback.slot()].get() {
                    return Ok(m.clone());
                }
            }
        }
        let (l, a) = q.deflection();
        self.geom.meshes[q.slot()]
            .get_or_init(|| {
                if let Some(&ck) = self.geom.mesh_cache_key.get() {
                    if let Some(cached) = crate::disk_cache::load_mesh(ck, q) {
                        return Ok(Arc::new(cached));
                    }
                    let m = self.geom.shape.tessellate(l, a).map_err(|e| e.0)?;
                    crate::disk_cache::save_mesh(ck, q, &m);
                    return Ok(Arc::new(m));
                }
                self.geom.shape.tessellate(l, a).map(Arc::new).map_err(|e| e.0)
            })
            .clone()
    }
}

/// A body cut open by a plane, for display ("Section view", "Slice body at sketch
/// plane"). GUI_NEEDS #9.
#[derive(Clone)]
pub struct SectionView {
    /// What stays on the back side of the plane (against its normal), as a body
    /// with the original id and name; the whole body when the plane misses it on
    /// the front, `None` when nothing is behind the plane.
    pub kept: Option<Body>,
    /// The cut faces (planar regions in the plane); `None` when the plane misses
    /// the body.
    pub cap: Option<Shape>,
    /// Triangles of `cap` (normals face the viewer, i.e. along the plane normal).
    pub cap_mesh: Option<Arc<Mesh>>,
    /// Boundary polylines of the cap (from the cap mesh's edges).
    pub outline: Vec<Vec<DVec3>>,
}

impl Body {
    /// Cut this body by the plane through `origin` with normal `normal` (body
    /// frame); see [`SectionView`]. `q` sets the cap's mesh density.
    pub fn section_view(&self, origin: DVec3, normal: DVec3, q: MeshQuality) -> Result<SectionView, String> {
        let n = normal.normalize_or_zero();
        if n == DVec3::ZERO {
            return Err("section: the plane normal is zero".into());
        }
        if let Some(m) = self.mesh_solid() {
            let (below, above) = m.split(origin, n).map_err(|e| e.to_string())?;
            let kept = match (below, above) {
                (Some(b), _) => Some(Body { geom: BodyGeom::from_mesh(b), ..self.clone() }),
                (None, None) => Some(self.clone()),
                (None, Some(_)) => None,
            };
            return Ok(SectionView { kept, cap: None, cap_mesh: None, outline: Vec::new() });
        }
        let shape = self.shape();
        if let Ok(bb) = shape.bbox() {
            let mut min_d = f64::INFINITY;
            let mut max_d = f64::NEG_INFINITY;
            for i in 0..8 {
                let p = DVec3::new(
                    if i & 1 == 0 { bb.min.x } else { bb.max.x },
                    if i & 2 == 0 { bb.min.y } else { bb.max.y },
                    if i & 4 == 0 { bb.min.z } else { bb.max.z },
                );
                let d = (p - origin).dot(n);
                min_d = min_d.min(d);
                max_d = max_d.max(d);
            }
            if max_d <= 1e-6 {
                return Ok(SectionView { kept: Some(self.clone()), cap: None, cap_mesh: None, outline: Vec::new() });
            }
            if min_d >= -1e-6 {
                return Ok(SectionView { kept: None, cap: None, cap_mesh: None, outline: Vec::new() });
            }
        }
        let (below, above) = shape.split(origin, n).map_err(|e| e.0)?;
        let kept = match (below, above) {
            (Some(b), _) => Some(Body { geom: BodyGeom::new(b), ..self.clone() }),
            (None, None) => Some(self.clone()),
            (None, Some(_)) => None,
        };
        let cap = shape.section(origin, n).ok().filter(|c| c.area().unwrap_or(0.0) > 1e-9);
        let (cap_mesh, outline) = match &cap {
            Some(c) => {
                let (l, a) = q.deflection();
                let mut m = c.tessellate(l, a).map_err(|e| e.0)?;
                // face the viewer: flip triangles whose normal points away
                let p3 = |i: u32| {
                    let v = m.positions[i as usize];
                    DVec3::new(v[0] as f64, v[1] as f64, v[2] as f64)
                };
                let flip = m.indices.first().map(|t| (p3(t[1]) - p3(t[0])).cross(p3(t[2]) - p3(t[0])).dot(n) < 0.0).unwrap_or(false);
                if flip {
                    for t in m.indices.iter_mut() {
                        t.swap(1, 2);
                    }
                }
                let nf = [n.x as f32, n.y as f32, n.z as f32];
                for v in m.normals.iter_mut() {
                    *v = nf;
                }
                let outline = m.edges.iter().map(|e| e.points.iter().map(|p| DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64)).collect()).collect();
                (Some(Arc::new(m)), outline)
            }
            None => (None, Vec::new()),
        };
        Ok(SectionView { kept, cap, cap_mesh, outline })
    }
}

#[derive(Clone)]
struct ToolOp {
    target: BodyId,
    op: BoolOp,
}

#[derive(Clone, Default)]
struct ModelState {
    bodies: Vec<Body>,
    /// Face provenance per body geometry.
    faces: crate::provenance::FaceTables,
    tools: BTreeMap<FeatureId, Vec<ToolOp>>,
    /// Construction geometry resolved so far (live features, history order).
    datums: Vec<(FeatureId, crate::datum::DatumGeom)>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum FeatureStatus {
    Ok,
    Suppressed,
    /// Applied, with caveats (e.g. some fillet edges skipped).
    Warning(String),
    /// Not applied; the model continues from the previous state.
    Error(String),
    /// Not applied: a stored face/edge reference no longer matches confidently.
    /// `best_candidate` can be accepted with `Document::accept_candidate`.
    Unresolved(Box<Unresolved>),
}

/// A stored reference that no longer matches confidently.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Unresolved {
    pub selector: Selector,
    pub best_candidate: Option<Selector>,
    /// Mismatch of the best candidate (≤ 1 would have been accepted).
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FeatureReport {
    pub feature: FeatureId,
    pub status: FeatureStatus,
    /// Fillet/chamfer details (edges applied / reduced / failed).
    #[serde(skip)]
    pub dressup: Option<DressUpReport>,
    pub sketch: Option<SolveReport>,
    /// Parting-joint details (checks, warnings, O-ring / snap-fit numbers).
    pub joint: Option<crate::joint::JointReport>,
    /// Served from the regeneration cache.
    pub cached: bool,
    /// Time spent computing this feature (0 when cached).
    #[serde(default)]
    pub elapsed_ms: f64,
    /// Fillet/chamfer: for each `dressup.outcomes[k].request`, the edge set
    /// (index into `FeatureKind::edge_sets()`) and the selector within that set
    /// that produced the edge.
    #[serde(default)]
    pub edge_requests: Vec<EdgeRequest>,
    /// Fillet/chamfer: input-shape edges left out because they match the
    /// feature's `skipped` list.
    #[serde(default)]
    pub skipped_edges: Vec<u32>,
    /// The feature is after the document's rollback marker (not computed).
    #[serde(default)]
    pub rolled_back: bool,
    /// Sketches whose projections were re-linked while computing this feature
    /// (the relinked sketch, before solving). `DocData::apply_relinked` writes them
    /// back so the stored sketch, the editor and regen agree.
    #[serde(skip)]
    pub relinked: Vec<(SketchId, Sketch)>,
    /// How the feature was built, when a fallback was needed (e.g. "shell:
    /// complete-intersection offset (the default offset failed)"). Not a warning:
    /// the result is right.
    #[serde(default)]
    pub note: Option<String>,
}

/// Where a fillet/chamfer request edge came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct EdgeRequest {
    /// Index into `FeatureKind::edge_sets()`.
    pub set: usize,
    /// Index into that set's `edges`.
    pub selector: usize,
}

impl FeatureReport {
    pub fn new(feature: FeatureId, status: FeatureStatus) -> Self {
        FeatureReport {
            feature,
            status,
            dressup: None,
            sketch: None,
            joint: None,
            cached: false,
            elapsed_ms: 0.0,
            edge_requests: Vec::new(),
            skipped_edges: Vec::new(),
            rolled_back: false,
            relinked: Vec::new(),
            note: None,
        }
    }
}

#[derive(Clone)]
pub struct RegenResult {
    pub bodies: Vec<Body>,
    pub reports: Vec<FeatureReport>,
    pub recomputed: usize,
    pub reused: usize,
    /// What the final process stage (active profile) did.
    pub process: ProcessReport,
    /// Per body: the feature and role that made each face (see [`RegenResult::face_origin`]).
    pub face_origins: crate::provenance::FaceOrigins,
    /// Construction planes/axes/points that resolved (live features, history order).
    pub datums: Vec<(FeatureId, crate::datum::DatumGeom)>,
}

/// A cylindrical hole considered by the teardrop stage.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HoleRef {
    pub body: BodyId,
    /// Face index on the body *before* the process stage.
    pub face: u32,
    pub center: DVec3,
    pub axis: DVec3,
    pub diameter: f64,
    pub length: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProcessReport {
    pub profile: String,
    pub teardropped: Vec<HoleRef>,
    pub skipped: Vec<(HoleRef, String)>,
    pub warnings: Vec<String>,
}

impl RegenResult {
    /// Which feature made face `face` of `body`, and in what role (GUI_NEEDS #8).
    /// Computed on first use (lazily, then cached in the result).
    pub fn face_origin(&self, body: BodyId, face: u32) -> Option<crate::provenance::FaceOrigin> {
        self.face_origins.face(body, face)
    }
    pub fn body(&self, name: &str) -> Option<&Body> {
        self.bodies.iter().find(|b| b.name == name)
    }
    pub fn body_by_id(&self, id: BodyId) -> Option<&Body> {
        self.bodies.iter().find(|b| b.id == id)
    }
    pub fn solids(&self) -> impl Iterator<Item = &Body> {
        self.bodies.iter().filter(|b| !b.reference)
    }
    pub fn report(&self, f: FeatureId) -> Option<&FeatureReport> {
        self.reports.iter().find(|r| r.feature == f)
    }
    pub fn errors(&self) -> Vec<(FeatureId, String)> {
        self.reports
            .iter()
            .filter_map(|r| match &r.status {
                FeatureStatus::Error(e) => Some((r.feature, e.clone())),
                _ => None,
            })
            .collect()
    }
}

type Step = Arc<(ModelState, FeatureReport)>;

/// Holds the per-prefix cache. Keep one per open document.
pub struct Regenerator {
    cache: HashMap<u64, Step>,
    lru: VecDeque<u64>,
    pub capacity: usize,
    imports: HashMap<String, Arc<Shape>>,
    dxfs: HashMap<String, Arc<DxfDrawing>>,
    parts: HashMap<String, Arc<PartInstance>>,
    stages: HashMap<u64, (Vec<Body>, ProcessReport, crate::provenance::FaceOrigins)>,
    xcaf: HashMap<String, Arc<occt::StyledStep>>,
    /// Imported meshes (read and repaired) by blob hash.
    mesh_imports: HashMap<String, Arc<(MeshSolid, meshbody::RepairReport)>>,
    /// In-context bodies per source occurrence path, already in this component's
    /// frame (set by the assembly regeneration before `regenerate`).
    pub(crate) context: HashMap<Vec<crate::assembly::OccurrenceId>, Arc<Vec<ContextBody>>>,
    /// Identity of each context entry (source result + relative placement).
    pub(crate) context_keys: HashMap<Vec<crate::assembly::OccurrenceId>, u64>,
    /// Why a context entry is unavailable (e.g. a dependency cycle).
    pub(crate) context_errors: HashMap<Vec<crate::assembly::OccurrenceId>, String>,
}

/// A body of another occurrence seen from the component being regenerated.
#[derive(Clone)]
pub(crate) struct ContextBody {
    pub name: String,
    pub reference: bool,
    pub shape: Shape,
}

impl Default for Regenerator {
    fn default() -> Self {
        Regenerator {
            cache: HashMap::new(),
            lru: VecDeque::new(),
            capacity: 512,
            imports: HashMap::new(),
            dxfs: HashMap::new(),
            parts: HashMap::new(),
            stages: HashMap::new(),
            xcaf: HashMap::new(),
            mesh_imports: HashMap::new(),
            context: HashMap::new(),
            context_keys: HashMap::new(),
            context_errors: HashMap::new(),
        }
    }
}

#[derive(Debug)]
struct Fail {
    msg: String,
    unresolved: Option<Box<Unresolved>>,
}

impl Fail {
    fn msg(m: impl Into<String>) -> Self {
        Fail { msg: m.into(), unresolved: None }
    }
}

macro_rules! fail_from {
    ($($t:ty),*) => {$(
        impl From<$t> for Fail {
            fn from(e: $t) -> Self {
                Fail::msg(e.to_string())
            }
        }
    )*};
}
fail_from!(occt::Error, crate::meshbody::MeshError, crate::sketch::SketchError, crate::library::LibraryError, crate::dxf::DxfError, crate::params::ExprError);

impl From<crate::datum::DatumError> for Fail {
    fn from(e: crate::datum::DatumError) -> Self {
        match e {
            crate::datum::DatumError::Select(s) => s.into(),
            crate::datum::DatumError::Msg(m) => Fail::msg(m),
        }
    }
}

impl From<SelectError> for Fail {
    fn from(e: SelectError) -> Self {
        let msg = e.to_string();
        match e {
            SelectError::Unresolved { selector, best, score, .. } => {
                Fail { msg, unresolved: Some(Box::new(Unresolved { selector: *selector, best_candidate: best.map(|b| *b), score })) }
            }
            SelectError::Kernel(_) => Fail::msg(msg),
        }
    }
}

type R<T> = Result<T, Fail>;

fn fail<T>(m: impl Into<String>) -> R<T> {
    Err(Fail::msg(m))
}

fn collect_idents(v: &serde_json::Value, out: &mut BTreeSet<String>) {
    match v {
        serde_json::Value::String(s) => {
            let mut cur = String::new();
            for ch in s.chars().chain(std::iter::once(' ')) {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    cur.push(ch);
                } else {
                    if cur.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
                        out.insert(std::mem::take(&mut cur));
                    }
                    cur.clear();
                }
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_idents(x, out)),
        serde_json::Value::Object(o) => o.values().for_each(|x| collect_idents(x, out)),
        _ => {}
    }
}

/// Everything a feature's result depends on besides the previous state.
fn fingerprint(f: &Feature, doc: &DocData, vals: &Values) -> u64 {
    let mut h = crate::disk_cache::StableHasher::default();
    let mut deps = vec![serde_json::to_value(f).unwrap_or_default()];
    let sketch = match &f.kind {
        FeatureKind::Extrude { sketch, .. }
        | FeatureKind::Revolve { sketch, .. }
        | FeatureKind::Sweep { profile_sketch: sketch, .. }
        | FeatureKind::Hole { sketch, .. }
        | FeatureKind::Rib { sketch, .. } => Some(*sketch),
        FeatureKind::Loft { sketches, .. } => sketches.first().copied(),
        _ => None,
    };
    if let Some(s) = sketch.and_then(|s| doc.sketch(s)) {
        // the cached plane of a datum-following sketch is overridden at regen: keep
        // it out of the key so refreshing the cache does not recompute the history
        let mut s = s.clone();
        if s.plane_src.is_some() {
            s.plane = Plane::XY;
        }
        deps.push(serde_json::to_value(&s).unwrap_or_default());
    }
    let import = match &f.kind {
        FeatureKind::ImportStep { import, .. } | FeatureKind::ImportMesh { import, .. } => Some(*import),
        FeatureKind::StandoffsFromPcb { source: PcbSource::Dxf { import, .. } | PcbSource::Step { import, .. }, .. } => {
            Some(*import)
        }
        _ => None,
    };
    if let Some(i) = import.and_then(|i| doc.import(i)) {
        deps.push(serde_json::to_value(i).unwrap_or_default());
    }
    let mut idents = BTreeSet::new();
    for d in &deps {
        h.write_str(&d.to_string());
        collect_idents(d, &mut idents);
    }
    for id in idents {
        if let Some(v) = vals.get(&id) {
            h.write_str(&id);
            h.write_u64(v.to_bits());
        }
    }
    h.finish()
}

impl Regenerator {
    pub fn clear(&mut self) {
        self.cache.clear();
        self.lru.clear();
    }

    pub fn cached_states(&self) -> usize {
        self.cache.len()
    }

    pub fn regenerate(&mut self, doc: &DocData, blobs: &BlobStore, lib: &Library) -> RegenResult {
        let profile = doc.profile();
        let mut seed = Values::new();
        profile.inject(&mut seed);
        let (vals, param_err) = match doc.params.evaluate_seeded(seed.clone()) {
            Ok(v) => (v, None),
            Err(e) => (seed, Some(e.to_string())),
        };
        // Fit resolution depends on the profile's numbers: key every state on them.
        let mut key = {
            let mut h = crate::disk_cache::StableHasher::default();
            h.write_u64(0x6361_7365_776f_726bu64); // "easycad"
            h.write_str(&serde_json::to_string(&(&profile.fits, &profile.hole_comp, profile.xy_comp)).unwrap_or_default());
            h.finish()
        };
        let mut state: Arc<ModelState> = Arc::new(ModelState::default());
        let mut reports = Vec::new();
        let (mut recomputed, mut reused) = (0, 0);
        let live = doc.rollback.map_or(doc.features.len(), |r| r.min(doc.features.len()));
        let prof = std::env::var("CW_PROF").is_ok();
        let (mut t_key, mut t_prov) = (0.0, 0.0);
        for f in &doc.features[..live] {
            let tk = std::time::Instant::now();
            let mut h = crate::disk_cache::StableHasher::default();
            h.write_u64(key);
            h.write_u64(fingerprint(f, doc, &vals));
            t_key += tk.elapsed().as_secs_f64() * 1000.0;
            if let Some(pe) = &param_err {
                h.write_str(pe);
            }
            if let FeatureKind::ContextRef { source, root, .. } = &f.kind {
                let k = crate::assembly::ctx_key(*root, source);
                if let Some(&ck) = self.context_keys.get(&k) {
                    h.write_u64(ck);
                }
                if let Some(ce) = self.context_errors.get(&k) {
                    h.write_str(ce);
                }
            }
            key = h.finish();
            if let Some(hit) = self.cache.get(&key).cloned() {
                state = Arc::new(hit.0.clone());
                let mut r = hit.1.clone();
                r.cached = true;
                reports.push(r);
                reused += 1;
                continue;
            }
            recomputed += 1;
            let t0 = std::time::Instant::now();
            let (next, report) = if f.suppressed {
                ((*state).clone(), FeatureReport::new(f.id, FeatureStatus::Suppressed))
            } else {
                let mut ctx = Ctx {
                    doc,
                    vals: &vals,
                    profile: &profile,
                    blobs,
                    lib,
                    regen: self,
                    report: None,
                    sketch_report: None,
                    warning: None,
                    relinked: Vec::new(),
                    note: None,
                    joint: None,
                    xf: Vec::new(),
                    target_default: None,
                    edge_requests: Vec::new(),
                    skipped_edges: Vec::new(),
                    cur_datums: Vec::new(),
                };
                let res = ctx.exec(f, &state).map(|mut s| {
                    let tp = std::time::Instant::now();
                    s.faces = crate::provenance::update(&state.faces, &s.bodies, Some(f), doc, &state.datums);
                    t_prov += tp.elapsed().as_secs_f64() * 1000.0;
                    s
                });
                let (dressup, sketch, warning, joint, note) =
                    (ctx.report.take(), ctx.sketch_report.take(), ctx.warning.take(), ctx.joint.take(), ctx.note.take());
                let (edge_requests, skipped_edges) = (std::mem::take(&mut ctx.edge_requests), std::mem::take(&mut ctx.skipped_edges));
                let relinked = std::mem::take(&mut ctx.relinked);
                match res {
                    Ok(s) => (
                        s,
                        FeatureReport {
                            dressup,
                            sketch,
                            joint,
                            edge_requests,
                            skipped_edges,
                            relinked,
                            note,
                            ..FeatureReport::new(f.id, warning.map(FeatureStatus::Warning).unwrap_or(FeatureStatus::Ok))
                        },
                    ),
                    Err(Fail { msg, unresolved }) => {
                        let status = match unresolved {
                            Some(u) => FeatureStatus::Unresolved(u),
                            None => FeatureStatus::Error(match &param_err {
                                Some(pe) => format!("{msg} (parameters: {pe})"),
                                None => msg,
                            }),
                        };
                        ((*state).clone(), FeatureReport { dressup, sketch, joint, edge_requests, skipped_edges, relinked, ..FeatureReport::new(f.id, status) })
                    }
                }
            };
            for b in &next.bodies {
                let mut bh = crate::disk_cache::StableHasher::default();
                bh.write_u64(key);
                bh.write_u64(b.id.feature.0 as u64);
                bh.write_u64(b.id.index as u64);
                b.geom.set_mesh_cache_key(bh.finish());
            }
            let mut report = report;
            report.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let step: Step = Arc::new((next, report));
            self.insert(key, step.clone());
            state = Arc::new(step.0.clone());
            reports.push(step.1.clone());
        }
        for f in &doc.features[live..] {
            reports.push(FeatureReport { rolled_back: true, ..FeatureReport::new(f.id, FeatureStatus::Suppressed) });
        }
        // Final process stage (teardrops), cached on the final model key plus the
        // profile's process settings, orientations and overrides.
        let stage_key = {
            let mut h = DefaultHasher::new();
            key.hash(&mut h);
            serde_json::to_string(&(&profile.teardrop, &doc.build_orientation, &doc.body_orientations, &doc.teardrop_overrides))
                .unwrap_or_default()
                .hash(&mut h);
            h.finish()
        };
        let ts = std::time::Instant::now();
        let (bodies, process, face_origins) = match self.stages.get(&stage_key) {
            Some(hit) => hit.clone(),
            None => {
                let (b, p) = process_stage(&state.bodies, &profile, doc);
                let fo = crate::provenance::FaceOrigins(crate::provenance::update(&state.faces, &b, None, doc, &[]));
                let r = (b, p, fo);
                if self.stages.len() > self.capacity {
                    self.stages.clear();
                }
                self.stages.insert(stage_key, r.clone());
                r
            }
        };
        if prof {
            eprintln!("  regen keys {t_key:.1} ms · provenance {t_prov:.1} ms · process stage {:.1} ms", ts.elapsed().as_secs_f64() * 1000.0);
        }
        RegenResult { bodies, reports, recomputed, reused, process, face_origins, datums: state.datums.clone() }
    }

    fn insert(&mut self, key: u64, s: Step) {
        if self.cache.insert(key, s).is_none() {
            self.lru.push_back(key);
        }
        while self.lru.len() > self.capacity {
            if let Some(k) = self.lru.pop_front() {
                self.cache.remove(&k);
            }
        }
    }
}

struct Ctx<'a> {
    doc: &'a DocData,
    vals: &'a Values,
    profile: &'a ProcessProfile,
    blobs: &'a BlobStore,
    lib: &'a Library,
    regen: &'a mut Regenerator,
    report: Option<DressUpReport>,
    sketch_report: Option<SolveReport>,
    warning: Option<String>,
    relinked: Vec<(SketchId, Sketch)>,
    /// How the feature was built when that is worth knowing (a fallback strategy).
    note: Option<String>,
    joint: Option<crate::joint::JointReport>,
    /// Pattern transform stack (applied innermost first).
    xf: Vec<Xf>,
    /// Target used when a re-executed feature has `None` as its target.
    target_default: Option<BodyId>,
    edge_requests: Vec<EdgeRequest>,
    skipped_edges: Vec<u32>,
    /// Datums available to sketches (the state before the feature being run).
    cur_datums: Vec<(FeatureId, crate::datum::DatumGeom)>,
}

fn frame(p: &Plane) -> Frame {
    Frame { origin: p.origin, x_dir: p.x_dir, normal: p.normal }
}

fn seg3(p: &Plane, s: &Segment2) -> Edge {
    match *s {
        Segment2::Line { a, b } => Edge::Line(p.to_world(a), p.to_world(b)),
        Segment2::Arc { start, end, .. } => Edge::Arc3(p.to_world(start), p.to_world(segment_point(s, 0.5)), p.to_world(end)),
        Segment2::Circle { center, radius } => Edge::Circle { center: p.to_world(center), normal: p.normal, radius },
    }
}

/// Planar face for a profile placed on a plane.
pub fn profile_face(plane: &Plane, pr: &Profile) -> Result<Shape, occt::Error> {
    let outer: Vec<Edge> = pr.outer.iter().map(|s| seg3(plane, s)).collect();
    let holes: Vec<Vec<Edge>> = pr.holes.iter().map(|h| h.iter().map(|s| seg3(plane, s)).collect()).collect();
    Shape::face(&frame(plane), &outer, &holes)
}

#[derive(Clone, Copy)]
enum Xf {
    Translate(DVec3),
    Rotate(DVec3, DVec3, f64),
    Mirror(DVec3, DVec3),
}

impl Xf {
    fn point(&self, p: DVec3) -> DVec3 {
        match *self {
            Xf::Translate(v) => p + v,
            Xf::Rotate(o, d, a) => o + glam::DQuat::from_axis_angle(d.normalize(), a.to_radians()) * (p - o),
            Xf::Mirror(o, n) => {
                let n = n.normalize();
                p - n * 2.0 * (p - o).dot(n)
            }
        }
    }
    fn dir(&self, v: DVec3) -> DVec3 {
        match *self {
            Xf::Translate(_) => v,
            Xf::Rotate(_, d, a) => glam::DQuat::from_axis_angle(d.normalize(), a.to_radians()) * v,
            Xf::Mirror(_, n) => {
                let n = n.normalize();
                v - n * 2.0 * v.dot(n)
            }
        }
    }
    fn apply(&self, s: &Shape) -> Result<Shape, occt::Error> {
        match *self {
            Xf::Translate(v) => s.translated(v),
            Xf::Rotate(o, d, a) => s.rotated(o, d, a),
            Xf::Mirror(o, n) => s.mirrored(o, n),
        }
    }
}

fn fuse_many(shapes: &[Shape]) -> R<Shape> {
    match shapes.len() {
        0 => fail("nothing to combine"),
        1 => Ok(shapes[0].clone()),
        _ => Ok(Shape::fuse_all(&shapes.iter().collect::<Vec<_>>())?),
    }
}

fn tidy(s: Shape) -> Shape {
    match s.unify() {
        Ok(u) if u.is_valid() => u,
        _ => s,
    }
}

impl Ctx<'_> {
    /// A failed shell's message, its blockers named by feature and role ("Lower
    /// body · end face") with a selector for each face.
    /// `thickness` is the feature's expression: when it is a plain parameter
    /// (`wall`), the message says which parameter to lower.
    #[allow(clippy::too_many_arguments)]
    fn shell_error(&self, st: &ModelState, body: usize, shape: &Shape, open: &[u32], t: f64, thickness: &Expr, e: occt::Error) -> String {
        let blockers = shape.shell_blockers(open, t).unwrap_or_default();
        let msg = e.to_string();
        // the kernel's own list names bare indices; replace it
        let mut head = msg.split("; likely blockers:").next().unwrap_or(&msg).trim_start_matches("kernel: ").to_string();
        let name = thickness.0.trim();
        let is_param = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') && name.parse::<f64>().is_err();
        if let (true, Some(max)) = (is_param, head.split("largest workable thickness: ").nth(1).and_then(|r| r.split(" mm").next())) {
            head += &format!(" (set `{name}` to at most {max} mm, or remove the blockers below)");
        }
        if blockers.is_empty() {
            return format!("{head} (no narrow face or shallow crease found; try a thinner wall)");
        }
        let infos = shape.faces().unwrap_or_default();
        let origins = crate::provenance::FaceOrigins(st.faces.clone());
        let id = st.bodies[body].id;
        let name = |i: u32| {
            let info = infos.get(i as usize);
            let label = origins.face(id, i).map(|o| o.label(self.doc, info)).unwrap_or_else(|| format!("face {i}"));
            match info {
                Some(f) => {
                    let r = |v: DVec3| DVec3::new((v.x * 1e3).round() / 1e3, (v.y * 1e3).round() / 1e3, (v.z * 1e3).round() / 1e3);
                    let sel = FaceSelector::Hint { centroid: r(f.centroid), normal: r(f.normal), kind: Some(f.kind.into()) };
                    format!("\"{label}\" {}", serde_json::to_string(&sel).unwrap_or_default())
                }
                None => format!("\"{label}\""),
            }
        };
        format!("{head}{}", occt::ShellBlocker::summarize(&blockers, t.abs(), name))
    }

    fn ev(&self, e: &Expr) -> R<f64> {
        e.eval(self.vals).map_err(|err| Fail::msg(format!("`{}`: {err}", e.0)))
    }

    /// Apply the pattern transform stack to a tool shape.
    fn tx(&self, s: Shape) -> R<Shape> {
        let mut s = s;
        for x in self.xf.iter().rev() {
            s = x.apply(&s)?;
        }
        Ok(s)
    }
    fn tx_point(&self, p: DVec3) -> DVec3 {
        self.xf.iter().rev().fold(p, |p, x| x.point(p))
    }
    fn tx_dir(&self, v: DVec3) -> DVec3 {
        self.xf.iter().rev().fold(v, |v, x| x.dir(v))
    }

    /// Evaluate with a default fit role unless the expression carries its own.
    fn ev_fit(&self, e: &Expr, default: Fit) -> R<f64> {
        e.eval_or(self.vals, default).map_err(|err| Fail::msg(format!("`{}`: {err}", e.0)))
    }

    fn target(&self, st: &ModelState, id: Option<BodyId>) -> R<usize> {
        match id {
            Some(id) => st.bodies.iter().position(|b| b.id == id).ok_or_else(|| Fail::msg(format!("body {id:?} does not exist"))),
            None => match self.target_default {
                Some(id) => st.bodies.iter().position(|b| b.id == id).ok_or_else(|| Fail::msg(format!("body {id:?} does not exist"))),
                // mesh bodies are only used when named
                None => st.bodies.iter().rposition(|b| !b.reference && !b.is_mesh()).ok_or_else(|| Fail::msg("there is no solid body yet")),
            },
        }
    }

    fn sketch(&mut self, id: SketchId, st: &ModelState) -> R<Sketch> {
        let mut sk = self.doc.sketch(id).cloned().ok_or_else(|| Fail::msg(format!("sketch {id:?} does not exist")))?;
        if let Some(src) = sk.plane_src {
            match self.cur_datums.iter().find(|(f, _)| *f == src) {
                Some((_, crate::datum::DatumGeom::Plane(p))) => sk.plane = *p,
                _ => {
                    self.warning.get_or_insert_with(|| {
                        format!("sketch `{}` follows a construction plane that is not available here; using its stored plane", sk.name)
                    });
                }
            }
        }
        let before = sk.clone();
        self.relink_projections(&mut sk, st);
        if sk != before {
            self.relinked.push((id, sk.clone()));
        }
        if !sk.constraints.is_empty() {
            let rep = sk.solve(self.vals)?;
            let ok = rep.converged;
            self.sketch_report = Some(rep);
            if !ok {
                return fail(format!("sketch `{}` does not solve (conflicting constraints)", sk.name));
            }
        }
        Ok(sk)
    }

    /// Re-project the sketch's associative projections from the model state just
    /// before the consuming feature. A projection whose edge cannot be found keeps
    /// its last good geometry and puts a warning on the feature.
    fn relink_projections(&mut self, sk: &mut Sketch, st: &ModelState) {
        let mut lost: Vec<String> = Vec::new();
        for i in 0..sk.proj_srcs.len() {
            if let Err(why) = relink_one(sk, i, st) {
                lost.push(format!("{} ({why})", sk.proj_srcs[i].body.feature.0));
            }
        }
        if !lost.is_empty() {
            let msg = format!(
                "sketch `{}`: lost {} projected model edge(s) from feature id {}; keeping their last geometry",
                sk.name,
                lost.len(),
                lost.join(", ")
            );
            self.warning = Some(match self.warning.take() {
                Some(w) => format!("{w}; {msg}"),
                None => msg,
            });
        }
    }

    fn profiles(&mut self, id: SketchId, sel: &ProfileSel, st: &ModelState) -> R<(Plane, Vec<Profile>)> {
        let sk = self.sketch(id, st)?;
        if let ProfileSel::Containing(pts) = sel {
            let regions = sk.regions();
            if regions.is_empty() {
                return fail(format!("sketch `{}` has no closed profile", sk.name));
            }
            let mut ids: Vec<usize> = Vec::new();
            for p in pts {
                let i = crate::regions::region_at(&regions, *p).ok_or_else(|| Fail::msg(format!("no region contains {p:?}")))?;
                if !ids.contains(&i) {
                    ids.push(i);
                }
            }
            // union in 2D (shared edges cancel), so the extruded solid has no internal seams
            let picked: Vec<&crate::regions::Region> = ids.iter().map(|&i| &regions[i]).collect();
            let v = crate::regions::union_profiles(&picked).unwrap_or_else(|| picked.iter().map(|r| r.profile()).collect());
            return Ok((sk.plane, v));
        }
        let all = sk.profiles().profiles;
        if all.is_empty() {
            return fail(format!("sketch `{}` has no closed profile", sk.name));
        }
        let picked = match sel {
            ProfileSel::All => all,
            ProfileSel::Indices(ix) => ix.iter().map(|i| all.get(*i).cloned().ok_or_else(|| Fail::msg(format!("profile {i} does not exist")))).collect::<R<_>>()?,
            ProfileSel::Containing(_) => unreachable!(),
        };
        Ok((sk.plane, picked))
    }

    fn apply_op(&self, st: &mut ModelState, fid: FeatureId, name: &str, op: BoolOp, target: Option<BodyId>, tool: Shape) -> R<()> {
        let tool = Arc::new(tool);
        let tid = match op {
            BoolOp::NewBody => {
                let id = BodyId { feature: fid, index: st.bodies.iter().filter(|b| b.id.feature == fid).count() as u32 };
                st.bodies.push(Body { id, name: name.to_string(), reference: false, part: None, geom: BodyGeom::new((*tool).clone()) });
                id
            }
            _ => {
                let i = self.target(st, target)?;
                if let Some(m) = st.bodies[i].mesh_solid() {
                    // a sketch feature cutting / joining a mesh body: tessellate the tool
                    let t = MeshSolid::from_shape(&tool)?;
                    let r = meshbody::boolean(m, &[t], op)?;
                    st.bodies[i].geom = BodyGeom::from_mesh(r);
                    let id = st.bodies[i].id;
                    st.tools.entry(fid).or_default().push(ToolOp { target: id, op });
                    return Ok(());
                }
                let cur = st.bodies[i].shape();
                let r = match op {
                    BoolOp::Join => tidy(cur.fuse(&tool)?),
                    BoolOp::Cut => tidy(cur.cut(&tool)?),
                    BoolOp::Intersect => tidy(cur.common(&tool)?),
                    BoolOp::NewBody => unreachable!(),
                };
                if r.count(occt::ShapeKind::Solid) == 0 {
                    return fail("the operation removed the whole body");
                }
                st.bodies[i].geom = BodyGeom::new(r);
                st.bodies[i].id
            }
        };
        st.tools.entry(fid).or_default().push(ToolOp { target: tid, op });
        Ok(())
    }

    fn exec(&mut self, f: &Feature, prev: &ModelState) -> R<ModelState> {
        let mut st = prev.clone();
        self.cur_datums = prev.datums.clone();
        self.exec_kind(&f.kind, &f.name, f.id, &mut st)?;
        Ok(st)
    }

    /// Execute a feature recipe into `st`. Patterns call this again for their source
    /// features with a transform pushed on `self.xf`.
    fn exec_kind(&mut self, kind: &FeatureKind, name: &str, fid: FeatureId, st: &mut ModelState) -> R<()> {
        // dress-ups and drafts under a pattern transform act on the placed copy's
        // edges and faces
        let placed;
        let kind = match kind {
            FeatureKind::Fillet { .. } | FeatureKind::Chamfer { .. } | FeatureKind::Draft { .. } | FeatureKind::DeleteFace { .. } if !self.xf.is_empty() => {
                placed = self.placed_selectors(kind, name)?;
                &placed
            }
            _ => kind,
        };
        let brep_body = match kind {
            FeatureKind::Fillet { body, .. }
            | FeatureKind::Chamfer { body, .. }
            | FeatureKind::Shell { body, .. }
            | FeatureKind::Draft { body, .. }
            | FeatureKind::Rib { body, .. }
            | FeatureKind::ScrewBoss { body, .. }
            | FeatureKind::StandoffsFromPcb { body, .. }
            | FeatureKind::PartingJoint { body, .. } => Some(*body),
            FeatureKind::Pattern { source: PatternSource::Body(b), .. } | FeatureKind::Mirror { source: PatternSource::Body(b), .. } => Some(Some(*b)),
            _ => None,
        };
        if let Some(body) = brep_body {
            if let Ok(i) = self.target(st, body) {
                if st.bodies[i].is_mesh() {
                    return fail(format!(
                        "{} works on solid bodies; `{}` is a mesh body (use Combine, Split or Move/Copy body on it)",
                        kind.label(),
                        st.bodies[i].name
                    ));
                }
            }
        }
        match kind {
            FeatureKind::ImportMesh { import, scale, up, rotate_deg, translate, reference } => {
                let imp = self.doc.import(*import).ok_or_else(|| Fail::msg(format!("import {import:?} missing")))?.clone();
                let src = self.mesh_import(&imp.blob, &imp.name)?;
                let s = self.ev(scale)?;
                if s <= 0.0 {
                    return fail("scale must be positive");
                }
                let up = match up {
                    MeshUp::Z => glam::DMat3::IDENTITY,
                    MeshUp::Y => glam::DMat3::from_rotation_x(std::f64::consts::FRAC_PI_2),
                };
                let lin = meshbody::euler_deg(*rotate_deg) * glam::DMat3::from_diagonal(DVec3::splat(s)) * up;
                let aff = glam::DAffine3 { matrix3: lin, translation: self.ev3(translate)? };
                if let Some(w) = src.1.summary() {
                    self.warning = Some(w);
                }
                st.bodies.push(Body { id: BodyId::of(fid), name: name.to_string(), reference: *reference, part: None, geom: BodyGeom::from_mesh(src.0.transformed(&aff)) });
            }
            FeatureKind::TransformBody { body, translate, rotate_deg, pivot, scale, copy, new_name } => {
                let i = self.target(st, Some(*body))?;
                let t = self.ev3(translate)?;
                let s = self.ev(scale)?;
                if s <= 0.0 {
                    return fail("scale must be positive");
                }
                let b = st.bodies[i].clone();
                let geom = match b.mesh_solid() {
                    Some(m) => {
                        let lin = meshbody::euler_deg(*rotate_deg) * glam::DMat3::from_diagonal(DVec3::splat(s));
                        let aff = glam::DAffine3::from_translation(t + *pivot) * glam::DAffine3::from_mat3(lin) * glam::DAffine3::from_translation(-*pivot);
                        BodyGeom::from_mesh(m.transformed(&aff))
                    }
                    None => {
                        if (s - 1.0).abs() > 1e-12 {
                            return fail("scale works on mesh bodies only");
                        }
                        let mut sh = b.shape().clone();
                        for (axis, a) in [(DVec3::X, rotate_deg.x), (DVec3::Y, rotate_deg.y), (DVec3::Z, rotate_deg.z)] {
                            if a.abs() > 1e-12 {
                                sh = sh.rotated(*pivot, axis, a)?;
                            }
                        }
                        if t != DVec3::ZERO {
                            sh = sh.translated(t)?;
                        }
                        BodyGeom::new(sh)
                    }
                };
                if *copy {
                    let name = if new_name.trim().is_empty() { format!("{} copy", b.name) } else { new_name.clone() };
                    st.bodies.push(Body { id: BodyId::of(fid), name, reference: b.reference, part: None, geom });
                } else {
                    st.bodies[i].geom = geom;
                }
            }
            FeatureKind::MeshBoolean { target, tools, op, clearance, positions, keep_tools } => {
                self.mesh_boolean(st, fid, *target, tools, *op, clearance, positions, *keep_tools)?;
            }
            FeatureKind::Extrude { sketch, profiles, distance, symmetric, reverse, draft_deg, op, target, ext } => {
                let (mut plane, prs) = self.profiles(*sketch, profiles, st)?;
                let mut d = self.ev(distance)?;
                let draft = self.ev(draft_deg)?;
                let dir = if *reverse { -plane.normal } else { plane.normal };
                let ext = ext.as_ref();
                if let Some(off_expr) = ext.and_then(|e| e.start_offset.as_ref()) {
                    let off = self.ev(off_expr)?;
                    if off.abs() > 1e-9 {
                        plane.origin += dir * off;
                    }
                }
                if ext.is_some_and(|e| e.through_all) {
                    // Size to clear the entire target body (or all active solids) along dir
                    let bb_opt = self
                        .target(st, *target)
                        .ok()
                        .and_then(|ti| st.bodies[ti].shape().bbox().ok())
                        .or_else(|| {
                            let mut acc: Option<occt::BBox> = None;
                            for b in st.bodies.iter().filter(|b| !b.reference) {
                                if let Ok(bb) = b.shape().bbox() {
                                    acc = Some(match acc {
                                        None => bb,
                                        Some(a) => occt::BBox { min: a.min.min(bb.min), max: a.max.max(bb.max) },
                                    });
                                }
                            }
                            acc
                        });
                    if let Some(bb) = bb_opt {
                        let diag = bb.size().length().max(10.0);
                        let mut max_proj = 0.0_f64;
                        for i in 0..8 {
                            let corner = DVec3::new(
                                if i & 1 == 0 { bb.min.x } else { bb.max.x },
                                if i & 2 == 0 { bb.min.y } else { bb.max.y },
                                if i & 4 == 0 { bb.min.z } else { bb.max.z },
                            );
                            max_proj = max_proj.max((corner - plane.origin).dot(dir));
                        }
                        d = (max_proj + diag * 0.25 + 5.0).max(1.0);
                    } else {
                        d = d.abs().max(100.0);
                    }
                }
                let d2 = if !*symmetric && !ext.is_some_and(|e| e.through_all) {
                    match ext.and_then(|e| e.distance2.as_ref()) {
                        Some(expr2) => {
                            let v = self.ev(expr2)?;
                            (v > 1e-6).then_some(v)
                        }
                        None => None,
                    }
                } else {
                    None
                };
                let mut tools = Vec::new();
                for pr in &prs {
                    let f = profile_face(&plane, pr)?;
                    let solid = if let Some(d2) = d2 {
                        let s1 = f.extrude_ext(&frame(&plane), dir, d, false, draft)?;
                        let s2 = f.extrude_ext(&frame(&plane), -dir, d2, false, draft)?;
                        s1.fuse(&s2)?
                    } else {
                        f.extrude_ext(&frame(&plane), dir, d, *symmetric, draft)?
                    };
                    tools.push(solid);
                }
                let tool = self.tx(fuse_many(&tools)?)?;
                self.apply_op(st, fid, name, *op, *target, tool)?;
            }
            FeatureKind::ExtrudeFace { face, distance, op, target } => {
                let d = self.ev(distance)?;
                let ti = self.target(st, *target)?;
                let body = st.bodies[ti].shape();
                let idx = *resolve_faces(body, std::slice::from_ref(face))?.first().ok_or_else(|| Fail::msg("the face no longer exists"))?;
                let info = body.faces()?.into_iter().find(|f| f.index == idx).ok_or_else(|| Fail::msg("the face no longer exists"))?;
                if info.kind != SurfaceKind::Plane {
                    return fail("extrude face: the picked face is not planar");
                }
                let n = info.normal.normalize_or_zero();
                let x = if n.dot(DVec3::Z).abs() < 0.9 { DVec3::Z.cross(n) } else { DVec3::X.cross(n) }.normalize_or_zero();
                let fr = Frame { origin: info.point, x_dir: x, normal: n };
                let tool = body.face_shape(idx)?.extrude_ext(&fr, n, d, false, 0.0)?;
                let tool = self.tx(tool)?;
                // A cut must act on the body the face belongs to, even when it is not the last solid.
                self.apply_op(st, fid, name, *op, Some(st.bodies[ti].id), tool)?;
            }
            FeatureKind::Revolve { sketch, profiles, axis, angle_deg, op, target } => {
                let (plane, prs) = self.profiles(*sketch, profiles, st)?;
                let a = self.ev(angle_deg)?;
                let mut tools = Vec::new();
                for pr in &prs {
                    tools.push(profile_face(&plane, pr)?.revolve(axis.origin, axis.dir, a)?);
                }
                let tool = self.tx(fuse_many(&tools)?)?;
                self.apply_op(st, fid, name, *op, *target, tool)?;
            }
            FeatureKind::Sweep { profile_sketch, profiles, path_sketch, op, target } => {
                let (plane, prs) = self.profiles(*profile_sketch, profiles, st)?;
                let path_sk = self.sketch(*path_sketch, st)?;
                let path_segs = path_sk.segments();
                if path_segs.is_empty() {
                    return fail(format!("sweep path sketch `{}` has no geometry", path_sk.name));
                }
                let path_edges: Vec<Edge> = path_segs.iter().map(|s| seg3(&path_sk.plane, s)).collect();
                let spine = Shape::wire_from_edges(&path_edges)?;
                let mut tools = Vec::new();
                for pr in &prs {
                    let f = profile_face(&plane, pr)?;
                    tools.push(f.sweep(&spine)?);
                }
                let tool = self.tx(fuse_many(&tools)?)?;
                self.apply_op(st, fid, name, *op, *target, tool)?;
            }
            FeatureKind::Loft { sketches, ruled, op, target } => {
                if sketches.len() < 2 {
                    return fail("loft requires at least two sketches");
                }
                let mut wires = Vec::with_capacity(sketches.len());
                for &sid in sketches {
                    let (plane, prs) = self.profiles(sid, &ProfileSel::All, st)?;
                    let pr = prs.first().ok_or_else(|| Fail::msg("loft sketch has no closed profile"))?;
                    let edges: Vec<Edge> = pr.outer.iter().map(|s| seg3(&plane, s)).collect();
                    wires.push(Shape::wire_from_edges(&edges)?);
                }
                let refs: Vec<&Shape> = wires.iter().collect();
                let tool = self.tx(Shape::loft(&refs, *ruled)?)?;
                self.apply_op(st, fid, name, *op, *target, tool)?;
            }
            FeatureKind::Hole {
                sketch,
                diameter,
                depth,
                through_all,
                reverse,
                cbore_dia,
                cbore_depth,
                csink_dia,
                csink_angle_deg,
                target,
            } => {
                let sk = self.sketch(*sketch, st)?;
                let dia = self.ev(diameter)?;
                if dia <= 1e-4 {
                    return fail("hole diameter must be positive");
                }
                let r = dia * 0.5;
                let dir = if *reverse { sk.plane.normal } else { -sk.plane.normal }.normalize();
                let mut d = self.ev(depth)?;
                if *through_all {
                    let ti = self.target(st, *target)?;
                    if let Ok(bb) = st.bodies[ti].shape().bbox() {
                        let diag = bb.size().length().max(10.0);
                        d = diag + 10.0;
                    } else {
                        d = d.abs().max(100.0);
                    }
                }
                if d <= 1e-4 {
                    return fail("hole depth must be positive");
                }
                // Locate hole centers from circle centers + standalone (unreferenced) sketch points
                let mut used_pts = std::collections::HashSet::new();
                let mut centers: Vec<DVec2> = Vec::new();
                for e in &sk.entities {
                    for pid in e.geom.points() {
                        used_pts.insert(pid);
                    }
                    if let crate::sketch::Geom::Circle { center, .. } = e.geom {
                        if let Some(&p) = sk.points.get(center.0 as usize) {
                            centers.push(p);
                        }
                    }
                }
                for (i, &p) in sk.points.iter().enumerate() {
                    if !used_pts.contains(&crate::sketch::PointId(i as u32)) {
                        centers.push(p);
                    }
                }
                if centers.is_empty() {
                    centers.extend(sk.points.iter().copied());
                }
                if centers.is_empty() {
                    return fail(format!("hole sketch `{}` has no points or circles", sk.name));
                }
                let cb_d = match (cbore_dia, cbore_depth) {
                    (Some(cd), Some(ch)) => {
                        let (a, b) = (self.ev(cd)?, self.ev(ch)?);
                        (a > dia && b > 1e-4).then_some((a, b))
                    }
                    _ => None,
                };
                let cs_d = match (csink_dia, csink_angle_deg) {
                    (Some(cd), Some(ang)) => {
                        let (a, b) = (self.ev(cd)?, self.ev(ang)?);
                        (a > dia && b > 1.0 && b < 179.0).then_some((a, b))
                    }
                    _ => None,
                };
                let mut tools = Vec::new();
                for c2 in centers {
                    let p0 = sk.plane.to_world(c2) - dir * 0.2;
                    let mut htool = Shape::cylinder(p0, dir, r, d + 0.2)?;
                    if let Some((cd, ch)) = cb_d {
                        let cb = Shape::cylinder(p0, dir, cd * 0.5, ch + 0.2)?;
                        htool = htool.fuse(&cb)?;
                    }
                    if let Some((cd, ang)) = cs_d {
                        let half = (ang * 0.5).to_radians();
                        let ch = ((cd - dia) * 0.5) / half.tan();
                        if ch > 1e-4 {
                            let top_r = cd * 0.5 + 0.2 * half.tan();
                            let cs = Shape::cone(p0, dir, top_r, r, ch + 0.2)?;
                            htool = htool.fuse(&cs)?;
                        }
                    }
                    tools.push(htool);
                }
                let tool = self.tx(fuse_many(&tools)?)?;
                self.apply_op(st, fid, name, BoolOp::Cut, *target, tool)?;
            }
            FeatureKind::ScaleBody { body, factor, y, z, about_center } => {
                let i = self.target(st, *body)?;
                let fx = self.ev(factor)?;
                let fy = match y { Some(e) => self.ev(e)?, None => fx };
                let fz = match z { Some(e) => self.ev(e)?, None => fx };
                if fx <= 1e-6 || fy <= 1e-6 || fz <= 1e-6 {
                    return fail("scale factor must be positive");
                }
                if let Some(m) = st.bodies[i].mesh_solid() {
                    let bb = m.bbox();
                    let c = if *about_center { bb.center() } else { DVec3::ZERO };
                    let aff = glam::DAffine3::from_translation(c)
                        * glam::DAffine3::from_scale(DVec3::new(fx, fy, fz))
                        * glam::DAffine3::from_translation(-c);
                    st.bodies[i].geom = BodyGeom::from_mesh(m.transformed(&aff));
                } else {
                    let c = if *about_center {
                        st.bodies[i].shape().bbox().map(|b| b.center()).unwrap_or(DVec3::ZERO)
                    } else {
                        DVec3::ZERO
                    };
                    let scaled = st.bodies[i].shape().scaled(c, DVec3::new(fx, fy, fz))?;
                    st.bodies[i].geom = BodyGeom::new(scaled);
                }
            }
            FeatureKind::Fillet { body, skipped, .. } | FeatureKind::Chamfer { body, skipped, .. } => {
                let is_fillet = matches!(kind, FeatureKind::Fillet { .. });
                let i = self.target(st, *body)?;
                let shape = st.bodies[i].shape().clone();
                // skipped edges that no longer exist need no skipping
                let mut skip: Vec<u32> = skipped.iter().filter_map(|sel| sel.resolve(&shape).ok()).flatten().collect();
                skip.sort_unstable();
                skip.dedup();
                let mut req: Vec<(u32, f64, bool)> = Vec::new();
                let mut map: Vec<EdgeRequest> = Vec::new();
                let mut skipped_hit: Vec<u32> = Vec::new();
                for (si, set) in kind.edge_sets().iter().enumerate() {
                    let r = self.ev(&set.size)?;
                    for (ki, sel) in set.edges.iter().enumerate() {
                        for e in resolve_edges(&shape, std::slice::from_ref(sel))? {
                            if skip.contains(&e) {
                                if !skipped_hit.contains(&e) {
                                    skipped_hit.push(e);
                                }
                                continue;
                            }
                            // an edge in two sets: the later set wins
                            match req.iter().position(|q| q.0 == e) {
                                Some(k) => {
                                    req[k] = (e, r, set.auto_reduce);
                                    map[k] = EdgeRequest { set: si, selector: ki };
                                }
                                None => {
                                    req.push((e, r, set.auto_reduce));
                                    map.push(EdgeRequest { set: si, selector: ki });
                                }
                            }
                        }
                    }
                }
                self.skipped_edges = skipped_hit.clone();
                if req.is_empty() {
                    return fail(if skipped_hit.is_empty() { "no edges to dress" } else { "every edge is in the skipped list" });
                }
                let opts = dressup::DressUpOptions::default();
                let dk = if is_fillet { dressup::DressUpKind::Fillet } else { dressup::DressUpKind::Chamfer };
                let (out, rep) = dressup::dress(dk, &shape, &req, &opts)?;
                let applied = rep.applied_count();
                let mut summary = rep.summary();
                if !skipped_hit.is_empty() {
                    summary += &format!(" · {} skipped", skipped_hit.len());
                }
                let all = rep.all_applied();
                self.report = Some(rep);
                self.edge_requests = map;
                if applied == 0 {
                    return fail(summary);
                }
                let mut warn = Vec::new();
                if !all {
                    warn.push(summary);
                }
                if !warn.is_empty() {
                    self.warning = Some(warn.join("; "));
                }
                st.bodies[i].geom = BodyGeom::new(out);
            }
            FeatureKind::Shell { body, open_faces, thickness, outward } => {
                let i = self.target(st, *body)?;
                let t = self.ev(thickness)?;
                let shape = st.bodies[i].shape().clone();
                let faces = resolve_faces(&shape, open_faces)?;
                match shape.shell_report(&faces, t, *outward) {
                    Ok((out, how)) => {
                        if how.is_fallback() {
                            self.note = Some(format!("shell: {}", how.describe()));
                        }
                        st.bodies[i].geom = BodyGeom::new(out);
                    }
                    Err(e) => return fail(self.shell_error(st, i, &shape, &faces, t, thickness, e)),
                }
            }
            FeatureKind::DeleteFace { body, faces } => {
                let i = self.target(st, *body)?;
                let shape = st.bodies[i].shape().clone();
                let ids = resolve_faces(&shape, faces)?;
                st.bodies[i].geom = BodyGeom::new(shape.remove_faces(&ids)?);
            }
            FeatureKind::Draft { body, faces, neutral, pull, angle_deg, offset } => {
                let i = self.target(st, *body)?;
                let a = self.ev(angle_deg)?;
                let neutral = &neutral.offset(self.ev(offset)?);
                let shape = st.bodies[i].shape().clone();
                let ids = resolve_faces(&shape, faces)?;
                st.bodies[i].geom = BodyGeom::new(shape.draft(&ids, *pull, a, &frame(neutral))?);
            }
            FeatureKind::Rib { sketch, thickness, height, draft_deg, flip, body, extent } => {
                let sk = self.sketch(*sketch, st)?;
                let (t, dr) = (self.ev(thickness)?, self.ev(draft_deg)?);
                let chains = sk.profiles().open;
                if chains.is_empty() {
                    return fail("rib sketch has no open chain");
                }
                let dir = if *flip { -sk.plane.normal } else { sk.plane.normal };
                let tool = match extent {
                    RibExtent::Height => self.tx(rib_tool(&sk.plane, &chains, t, self.ev(height)?, dr, dir)?)?,
                    RibExtent::ToBody => {
                        // grow far, then keep only the part between the sketch plane
                        // and the first body surface along the direction
                        let i = self.target(st, *body)?;
                        let bshape = st.bodies[i].shape().clone();
                        let bb = bshape.bbox()?;
                        let tall = bb.size().length() * 2.0 + 10.0;
                        let long = self.tx(rib_tool(&sk.plane, &chains, t, tall, 0.0, dir)?)?;
                        let d = self.tx_dir(dir).normalize();
                        let start = self.tx_point(sk.plane.origin).dot(d);
                        let span = |s: &Shape| -> R<(f64, f64)> {
                            let b = s.bbox()?;
                            let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
                            for k in 0..8 {
                                let p = DVec3::new(
                                    if k & 1 == 0 { b.min.x } else { b.max.x },
                                    if k & 2 == 0 { b.min.y } else { b.max.y },
                                    if k & 4 == 0 { b.min.z } else { b.max.z },
                                );
                                lo = lo.min(p.dot(d));
                                hi = hi.max(p.dot(d));
                            }
                            Ok((lo, hi))
                        };
                        let pieces = long.cut(&bshape)?;
                        let mut keep = Vec::new();
                        for sol in pieces.solids()? {
                            let (lo, hi) = span(&sol)?;
                            if (lo - start).abs() < 1e-3 {
                                if hi > start + tall - 1e-3 {
                                    return fail("the rib never meets the body along its direction (flip it?)");
                                }
                                keep.push(sol);
                            }
                        }
                        if keep.is_empty() {
                            return fail("the rib starts inside the body; move the sketch plane into free space");
                        }
                        if dr.abs() < 1e-9 {
                            fuse_many(&keep)?
                        } else {
                            // drafted: rebuild only as tall as needed (plus overshoot), trim again
                            let reach = keep.iter().map(|k| span(k).map(|(_, hi)| hi - start)).collect::<R<Vec<_>>>()?.into_iter().fold(0.0, f64::max);
                            let h2 = reach + (0.05 * reach).max(1.0);
                            let drafted = self.tx(rib_tool(&sk.plane, &chains, t, h2, dr, dir)?)?;
                            let pieces = drafted.cut(&bshape)?;
                            let mut keep2 = Vec::new();
                            for sol in pieces.solids()? {
                                if (span(&sol)?.0 - start).abs() < 1e-3 {
                                    keep2.push(sol);
                                }
                            }
                            if keep2.is_empty() {
                                return fail("the drafted rib vanished before reaching the body (reduce the draft)");
                            }
                            fuse_many(&keep2)?
                        }
                    }
                };
                self.apply_op(st, fid, name, BoolOp::Join, *body, tool)?;
            }
            FeatureKind::ScrewBoss { body, plane, points, od, hole_dia, height, hole_depth, base_fillet, draft_deg, offset } => {
                let plane = &plane.offset(self.ev(offset)?);
                let spec = BossSpec {
                    gussets: None,
                    lid: None,
                    od: self.ev(od)?,
                    hole: self.ev_fit(hole_dia, Fit::hole(FitClass::Snug))?,
                    height: self.ev(height)?,
                    hole_depth: hole_depth.as_ref().map(|e| self.ev(e)).transpose()?,
                    fillet: self.ev(base_fillet)?,
                    draft: self.ev(draft_deg)?,
                };
                self.bosses(st, fid, *body, plane, points, &spec)?;
            }
            FeatureKind::StandoffsFromPcb { body, source, plane, od, hole_dia, height, base_fillet, draft_deg, offset, exclude, gussets, lid_holes } => {
                let plane = &plane.offset(self.ev(offset)?);
                let tp = std::time::Instant::now();
                let mut pts = self.pcb_points(st, source, plane)?;
                if std::env::var("CW_PROF").is_ok() {
                    eprintln!("  standoffs pcb points: {:.1} ms", tp.elapsed().as_secs_f64() * 1000.0);
                }
                if pts.is_empty() {
                    return fail("no mounting holes found in the PCB within the diameter range");
                }
                pts.retain(|p| !exclude.iter().any(|x| x.distance(*p) < 0.5));
                if pts.is_empty() {
                    return fail("every mounting hole is excluded");
                }
                let h = self.ev(height)?;
                let spec = BossSpec {
                    gussets: match gussets {
                        Some(g) => Some((self.ev(&g.thickness)?, g.height.as_ref().map(|e| self.ev(e)).transpose()?.unwrap_or(0.6 * h), self.ev(&g.max_length)?)),
                        None => None,
                    },
                    lid: match lid_holes {
                        Some(l) => Some((
                            l.body,
                            self.ev_fit(&l.hole_dia, Fit::hole(FitClass::Snug))?,
                            self.ev_fit(&l.cbore_dia, Fit::hole(FitClass::Snug))?,
                            self.ev(&l.cbore_depth)?,
                        )),
                        None => None,
                    },
                    od: self.ev(od)?,
                    hole: self.ev_fit(hole_dia, Fit::hole(FitClass::Snug))?,
                    height: self.ev(height)?,
                    hole_depth: None,
                    fillet: self.ev(base_fillet)?,
                    draft: self.ev(draft_deg)?,
                };
                self.bosses(st, fid, *body, plane, &pts, &spec)?;
            }
            FeatureKind::DatumPlane { .. } | FeatureKind::DatumAxis { .. } | FeatureKind::DatumPoint { .. } => {
                let ctx = crate::datum::RefCtx { doc: self.doc, bodies: &st.bodies, datums: &st.datums, vals: self.vals };
                let g = crate::datum::eval_datum(kind, &ctx)?;
                st.datums.retain(|(f, _)| *f != fid);
                st.datums.push((fid, g));
            }
            FeatureKind::Pattern { source, kind } => {
                let xfs: Vec<Xf> = match kind {
                    PatternKind::Linear { dir, spacing, count } => {
                        let (s, n) = (self.ev(spacing)?, self.ev(count)?.round() as i64);
                        let d = dir.normalize_or_zero();
                        (1..n.max(1)).map(|i| Xf::Translate(d * s * i as f64)).collect()
                    }
                    PatternKind::Circular { axis, count, total_deg } => {
                        let (n, tot) = (self.ev(count)?.round() as u32, self.ev(total_deg)?);
                        let step = occt::circular_step(n, tot);
                        (1..n.max(1)).map(|i| Xf::Rotate(axis.origin, axis.dir, step * i as f64)).collect()
                    }
                };
                self.replicate(st, fid, name, source, &xfs)?;
            }
            FeatureKind::Mirror { source, plane } => {
                self.replicate(st, fid, name, source, &[Xf::Mirror(plane.origin, plane.normal)])?;
            }
            FeatureKind::Split { body, plane, new_name, offset, keep } => {
                let i = self.target(st, *body)?;
                let plane = &plane.offset(self.ev(offset)?);
                let (below, above) = match st.bodies[i].mesh_solid() {
                    Some(m) => {
                        let (b, a) = m.split(plane.origin, plane.normal)?;
                        (b.map(BodyGeom::from_mesh), a.map(BodyGeom::from_mesh))
                    }
                    None => {
                        let (b, a) = st.bodies[i].shape().split(plane.origin, plane.normal)?;
                        (b.map(BodyGeom::new), a.map(BodyGeom::new))
                    }
                };
                match (keep, below, above) {
                    (SplitKeep::Both, Some(below), Some(above)) => {
                        st.bodies[i].geom = below;
                        st.bodies.push(Body { id: BodyId::of(fid), name: new_name.clone(), reference: false, part: None, geom: above });
                    }
                    (SplitKeep::Below, Some(below), Some(_)) => st.bodies[i].geom = below,
                    (SplitKeep::Above, Some(_), Some(above)) => st.bodies[i].geom = above,
                    _ => return fail("the split plane does not cut the body"),
                }
            }
            FeatureKind::PartingJoint { body, plane, offset, kind, rim, upper_name, class, closing_radius } => {
                let i = self.target(st, *body)?;
                let pl = plane.offset(self.ev(offset)?);
                let rim = match rim {
                    Some(r) => Some((self.ev(&r.width)?, self.ev(&r.height)?)),
                    None => None,
                };
                let shape = st.bodies[i].shape().clone();
                let closing = match closing_radius {
                    Some(e) => self.ev(e)?,
                    None => 12.0,
                };
                let inp = crate::joint::JointInput { body: &shape, plane: pl, kind, rim, class: *class, closing, profile: self.profile, vals: self.vals };
                let (lo, up, rep) = crate::joint::build(&inp).map_err(Fail::msg)?;
                if !rep.warnings.is_empty() {
                    self.warning = Some(rep.warnings.join("; "));
                }
                self.joint = Some(rep);
                st.bodies[i].geom = BodyGeom::new(lo);
                st.bodies.push(Body { id: BodyId::of(fid), name: upper_name.clone(), reference: false, part: None, geom: BodyGeom::new(up) });
            }
            FeatureKind::ImportStep { import, reference, translate, excluded_parts } => {
                let imp = self.doc.import(*import).ok_or_else(|| Fail::msg(format!("import {import:?} missing")))?;
                let xc = self.step_xcaf(&imp.blob)?;
                let (mut s, parts) = (xc.shape.clone(), xc.parts.clone());
                let styled = xc.face_colors.iter().any(|c| c.is_some());
                if *translate != DVec3::ZERO {
                    s = s.translated(*translate)?;
                }
                let sub: Vec<SubPart> = parts.iter().map(|p| SubPart { name: p.name.clone(), color: p.color }).collect();
                if *reference {
                    if excluded_parts.is_empty() {
                        // the whole assembly is one locked reference body with named,
                        // coloured sub-parts
                        let face_part = s.face_owners()?;
                        let face_color = if styled { xc.face_colors.clone() } else { Vec::new() };
                        let app = Appearance { parts: sub, face_part, face_color };
                        st.bodies.push(Body { id: BodyId::of(fid), name: imp.name.clone(), reference: true, part: None, geom: BodyGeom::with_appearance(s, app) });
                    } else {
                        let owners = if styled { s.face_owners()? } else { Vec::new() };
                        let mut kept_shapes: Vec<Shape> = Vec::new();
                        let mut face_part: Vec<u32> = Vec::new();
                        let mut face_color: Vec<Option<[f32; 3]>> = Vec::new();
                        for (k, solid) in s.solids()?.into_iter().enumerate() {
                            if excluded_parts.contains(&(k as u32)) {
                                continue;
                            }
                            let nf = solid.count(occt::ShapeKind::Face) as usize;
                            face_part.extend(std::iter::repeat_n(k as u32, nf));
                            if styled {
                                let mut fc: Vec<Option<[f32; 3]>> = owners
                                    .iter()
                                    .zip(&xc.face_colors)
                                    .filter(|(o, _)| **o as usize == k)
                                    .map(|(_, c)| *c)
                                    .collect();
                                if fc.len() != nf {
                                    fc = vec![None; nf];
                                }
                                face_color.extend(fc);
                            }
                            kept_shapes.push(solid);
                        }
                        if !kept_shapes.is_empty() {
                            let refs: Vec<&Shape> = kept_shapes.iter().collect();
                            let comp = Shape::compound(&refs)?;
                            let app = Appearance { parts: sub, face_part, face_color };
                            st.bodies.push(Body { id: BodyId::of(fid), name: imp.name.clone(), reference: true, part: None, geom: BodyGeom::with_appearance(comp, app) });
                        }
                    }
                } else {
                    // a solid's faces are, in order, the compound faces it owns
                    let owners = if styled { s.face_owners()? } else { Vec::new() };
                    for (k, solid) in s.solids()?.into_iter().enumerate() {
                        if excluded_parts.contains(&(k as u32)) {
                            continue;
                        }
                        let sp = sub.get(k).cloned().unwrap_or(SubPart { name: format!("{} {}", imp.name, k + 1), color: None });
                        let nf = solid.count(occt::ShapeKind::Face) as usize;
                        let mut face_color: Vec<Option<[f32; 3]>> =
                            owners.iter().zip(&xc.face_colors).filter(|(o, _)| **o as usize == k).map(|(_, c)| *c).collect();
                        if face_color.len() != nf || face_color.iter().all(|c| c.is_none()) {
                            face_color.clear();
                        }
                        st.bodies.push(Body {
                            id: BodyId { feature: fid, index: k as u32 },
                            name: sp.name.clone(),
                            reference: false,
                            part: None,
                            geom: BodyGeom::with_appearance(solid, Appearance { parts: vec![sp], face_part: vec![0; nf], face_color }),
                        });
                    }
                }
            }
            FeatureKind::InsertPart { part, placements, flip, offset, auto_hole, target, threads } => {
                let modeled = *threads == Threads::Modeled;
                let inst = self.part(part, modeled)?;
                let thread = if modeled { inst.modeled_thread() } else { None };
                if modeled && thread.is_none() {
                    self.warning = Some(format!("{} has no ISO or UN thread to model; its thread stays cosmetic", part.name));
                }
                let off = self.ev(offset)?;
                let ti = self.target(st, *target).ok();
                let mut holes = Vec::new();
                let hole_spec = match auto_hole {
                    Some(ah) => {
                        let mut spec = inst.hole(ah.choice)?;
                        if let Some(d) = &ah.depth {
                            spec.depth = Some(self.ev(d)?);
                        }
                        let fit = ah.fit.unwrap_or(Fit::hole(FitClass::Snug));
                        spec.diameter = self.profile.resolve(spec.diameter, fit);
                        if let Some((d, h)) = spec.counterbore {
                            spec.counterbore = Some((self.profile.resolve(d, fit), h));
                        }
                        if let Some((d, a)) = spec.countersink {
                            spec.countersink = Some((self.profile.resolve(d, fit), a));
                        }
                        // a modelled tapped hole: the thread itself, opened up by the
                        // fit's clearance at the minor diameter
                        let tap = match (thread, ah.choice) {
                            (Some(t), HoleChoice::Tap) => Some((t, (self.profile.resolve(t.minor(), fit) - t.minor()) / 2.0)),
                            _ => None,
                        };
                        Some((spec, tap))
                    }
                    None => None,
                };
                for (k, pl) in placements.iter().enumerate() {
                    let (origin, axis) = self.placement(st, ti, pl)?;
                    let (origin, mut axis) = (self.tx_point(origin), self.tx_dir(axis));
                    if *flip {
                        axis = -axis;
                    }
                    let placed = place(&inst.shape, origin + axis * off, axis, 0.0)?;
                    let index = st.bodies.iter().filter(|b| b.id.feature == fid).count() as u32;
                    let _ = k;
                    st.bodies.push(Body {
                        id: BodyId { feature: fid, index },
                        name: format!("{} {} #{}", part.name, part.size, index + 1),
                        reference: true,
                        part: Some(PartUse { feature: fid, part: part.clone() }),
                        geom: BodyGeom::new(placed),
                    });
                    if let Some((spec, tap)) = &hole_spec {
                        let through = match ti {
                            Some(i) => st.bodies[i].shape().bbox()?.size().length() * 2.0 + 10.0,
                            None => 1000.0,
                        };
                        let tool = match tap {
                            // threads only as deep as the body is big
                            Some((t, clearance)) => crate::library::tap_tool(t, spec.depth.unwrap_or(through / 2.0), *clearance)?,
                            None => spec.tool(through)?,
                        };
                        holes.push(place(&tool, origin, axis, 0.0)?);
                    }
                }
                if !holes.is_empty() {
                    let Some(i) = ti else { return fail("auto-hole needs a target body") };
                    let tid = st.bodies[i].id;
                    self.apply_op(st, fid, name, BoolOp::Cut, Some(tid), fuse_many(&holes)?)?;
                }
            }
            FeatureKind::ContextRef { source, body, op, target, offset, reference, root } => {
                let key = crate::assembly::ctx_key(*root, source);
                let Some(bodies) = self.regen.context.get(&key).cloned() else {
                    return fail(self.regen.context_errors.get(&key).cloned().unwrap_or_else(|| {
                        format!("in-context source {source:?} is not available (regenerate the assembly)")
                    }));
                };
                let cb = match body {
                    Some(n) => bodies.iter().find(|b| &b.name == n),
                    None => bodies.iter().find(|b| !b.reference),
                }
                .ok_or_else(|| Fail::msg(format!("in-context source has no body {}", body.as_deref().unwrap_or("(solid)"))))?;
                let d = self.ev(offset)?;
                let shape = if d.abs() > 1e-9 { cb.shape.offset_solid(d)? } else { cb.shape.clone() };
                let tool = self.tx(shape)?;
                if *op == BoolOp::NewBody && *reference {
                    let index = st.bodies.iter().filter(|b| b.id.feature == fid).count() as u32;
                    st.bodies.push(Body { id: BodyId { feature: fid, index }, name: name.to_string(), reference: true, part: None, geom: BodyGeom::new(tool) });
                } else {
                    self.apply_op(st, fid, name, *op, *target, tool)?;
                }
            }
        }
        Ok(())
    }

    fn ev3(&self, v: &[Expr; 3]) -> R<DVec3> {
        Ok(DVec3::new(self.ev(&v[0])?, self.ev(&v[1])?, self.ev(&v[2])?))
    }

    fn mesh_import(&mut self, blob: &str, name: &str) -> R<Arc<(MeshSolid, meshbody::RepairReport)>> {
        if let Some(m) = self.regen.mesh_imports.get(blob) {
            return Ok(m.clone());
        }
        let data = self.blobs.get(blob).ok_or_else(|| Fail::msg(format!("blob {blob} is missing")))?;
        let ext = std::path::Path::new(name).extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_else(|| "stl".into());
        let raw = meshbody::read_mesh(&data, &ext)?;
        let m = Arc::new(MeshSolid::repair(&raw)?);
        self.regen.mesh_imports.insert(blob.to_string(), m.clone());
        Ok(m)
    }

    /// `FeatureKind::MeshBoolean`.
    #[allow(clippy::too_many_arguments)]
    fn mesh_boolean(
        &mut self,
        st: &mut ModelState,
        fid: FeatureId,
        target: Option<BodyId>,
        tools: &[BodyId],
        op: BoolOp,
        clearance: &Expr,
        positions: &[[Expr; 3]],
        keep_tools: bool,
    ) -> R<()> {
        if op == BoolOp::NewBody {
            return fail("Combine needs Join, Cut or Intersect");
        }
        if tools.is_empty() {
            return fail("Combine needs at least one tool body");
        }
        let ti = match target {
            Some(_) => self.target(st, target)?,
            None => st.bodies.iter().rposition(|b| !b.reference).ok_or_else(|| Fail::msg("there is no body to combine into"))?,
        };
        if st.bodies[ti].reference {
            return fail(format!("`{}` is a reference body and cannot be changed", st.bodies[ti].name));
        }
        let c = self.ev(clearance)?;
        if c < 0.0 {
            return fail("clearance must not be negative");
        }
        if c > 0.0 && op == BoolOp::Join {
            return fail("clearance applies to Cut and Intersect only");
        }
        let offs: Vec<DVec3> = if positions.is_empty() { vec![DVec3::ZERO] } else { positions.iter().map(|p| self.ev3(p)).collect::<R<_>>()? };
        let mut tix = Vec::new();
        for t in tools {
            let i = self.target(st, Some(*t))?;
            if i == ti {
                return fail(format!("`{}` is both the target and a tool", st.bodies[i].name));
            }
            tix.push(i);
        }
        // a tool grows by the clearance for Cut and shrinks for Intersect
        let signed = if op == BoolOp::Intersect { -c } else { c };
        let all_solid = !st.bodies[ti].is_mesh() && tix.iter().all(|i| !st.bodies[*i].is_mesh());
        let geom = if all_solid {
            let mut ts = Vec::new();
            for &i in &tix {
                let s = st.bodies[i].shape();
                ts.push(if c > 0.0 { s.offset_solid(signed)? } else { s.clone() });
            }
            let tool = fuse_many(&ts)?;
            let mut cur = st.bodies[ti].shape().clone();
            for o in &offs {
                let t = if *o == DVec3::ZERO { tool.clone() } else { tool.translated(-*o)? };
                cur = match op {
                    BoolOp::Join => tidy(cur.fuse(&t)?),
                    BoolOp::Cut => tidy(cur.cut(&t)?),
                    _ => tidy(cur.common(&t)?),
                };
            }
            if cur.count(occt::ShapeKind::Solid) == 0 {
                return fail("the operation removed the whole body");
            }
            BodyGeom::new(cur)
        } else {
            let mut ms = Vec::new();
            for &i in &tix {
                let b = &st.bodies[i];
                ms.push(match b.mesh_solid() {
                    Some(m) => m.offset(signed)?,
                    None if c > 0.0 => match b.shape().offset_solid(signed) {
                        Ok(s) => MeshSolid::from_shape(&s)?,
                        // the kernel's offset can fail on complex solids: offset the mesh
                        Err(_) => MeshSolid::from_shape(b.shape())?.offset(signed)?,
                    },
                    None => MeshSolid::from_shape(b.shape())?,
                });
            }
            let tool = if ms.len() == 1 { ms.pop().unwrap() } else { meshbody::boolean(&ms[0], &ms[1..], BoolOp::Join)? };
            let cur = match st.bodies[ti].mesh_solid() {
                Some(m) => m.clone(),
                None => MeshSolid::from_shape(st.bodies[ti].shape())?,
            };
            let copies: Vec<MeshSolid> = offs.iter().map(|o| tool.translated(-*o)).collect();
            let r = meshbody::boolean(&cur, &copies, op).map_err(|e| match e {
                meshbody::MeshError::EmptyResult => Fail::msg("the operation removed the whole body"),
                e => e.into(),
            })?;
            BodyGeom::from_mesh(r)
        };
        st.bodies[ti].geom = geom;
        let tid = st.bodies[ti].id;
        st.tools.entry(fid).or_default().push(ToolOp { target: tid, op });
        if !keep_tools {
            let gone: Vec<BodyId> = tix.iter().map(|i| st.bodies[*i].id).collect();
            st.bodies.retain(|b| !gone.contains(&b.id));
        }
        Ok(())
    }

    fn step_shape(&mut self, blob: &str) -> R<Arc<Shape>> {
        if let Some(s) = self.regen.imports.get(blob) {
            return Ok(s.clone());
        }
        if let Some(cached) = crate::disk_cache::load_step_plain(blob) {
            let s = Arc::new(cached);
            self.regen.imports.insert(blob.to_string(), s.clone());
            return Ok(s);
        }
        let data = self.blobs.get(blob).ok_or_else(|| Fail::msg(format!("blob {blob} is missing")))?;
        let shape = Shape::read_step_str(&String::from_utf8_lossy(&data))?;
        crate::disk_cache::save_step_plain(blob, &shape);
        let s = Arc::new(shape);
        self.regen.imports.insert(blob.to_string(), s.clone());
        Ok(s)
    }

    fn step_xcaf(&mut self, blob: &str) -> R<Arc<occt::StyledStep>> {
        if let Some(s) = self.regen.xcaf.get(blob) {
            return Ok(s.clone());
        }
        if let Some(cached) = crate::disk_cache::load_step_xcaf(blob) {
            let s = Arc::new(cached);
            self.regen.xcaf.insert(blob.to_string(), s.clone());
            return Ok(s);
        }
        let data = self.blobs.get(blob).ok_or_else(|| Fail::msg(format!("blob {blob} is missing")))?;
        let styled = Shape::read_step_styled(&String::from_utf8_lossy(&data))?;
        crate::disk_cache::save_step_xcaf(blob, &styled);
        let s = Arc::new(styled);
        self.regen.xcaf.insert(blob.to_string(), s.clone());
        Ok(s)
    }

    fn dxf(&mut self, blob: &str) -> R<Arc<DxfDrawing>> {
        if let Some(d) = self.regen.dxfs.get(blob) {
            return Ok(d.clone());
        }
        let data = self.blobs.get(blob).ok_or_else(|| Fail::msg(format!("blob {blob} is missing")))?;
        let d = Arc::new(DxfDrawing::parse(&String::from_utf8_lossy(&data))?);
        self.regen.dxfs.insert(blob.to_string(), d.clone());
        Ok(d)
    }

    fn part(&mut self, r: &PartRef, modeled: bool) -> R<Arc<PartInstance>> {
        let key = format!("{}\u{1}{}\u{1}{}\u{1}{}\u{1}{modeled}", r.source, r.id, r.size, r.blob.clone().unwrap_or_default());
        if let Some(p) = self.regen.parts.get(&key) {
            return Ok(p.clone());
        }
        let inst = if let Some(blob) = &r.blob {
            let shape = (*self.step_shape(blob)?).clone();
            let entry = crate::library::LocalEntry {
                id: r.id.clone(),
                file: String::new(),
                name: r.name.clone(),
                vendor: r.vendor.clone(),
                part_number: r.part_number.clone(),
                tags: Vec::new(),
                url: None,
                category: crate::library::Category::Other,
                thread: r.thread.clone(),
                head: None,
                depth_below: 0.0,
            };
            PartInstance {
                info: PartInfo {
                    source: r.source.clone(),
                    id: r.id.clone(),
                    name: r.name.clone(),
                    category: crate::library::Category::Other,
                    standard: None,
                    system: None,
                    tags: Vec::new(),
                    vendor: r.vendor.clone(),
                    part_number: r.part_number.clone(),
                    url: None,
                    notes: Vec::new(),
                },
                size: r.size.clone(),
                shape,
                mate: local_mate(&entry),
            }
        } else if modeled {
            self.lib.build_threaded(&r.source, &r.id, &r.size)?
        } else {
            self.lib.build(&r.source, &r.id, &r.size)?
        };
        let inst = Arc::new(inst);
        self.regen.parts.insert(key, inst.clone());
        Ok(inst)
    }

    fn placement(&self, st: &ModelState, target: Option<usize>, pl: &PlacementRef) -> R<(DVec3, DVec3)> {
        let shape = || -> R<&Shape> {
            target.map(|i| st.bodies[i].shape()).ok_or_else(|| Fail::msg("placement needs a target body"))
        };
        Ok(match pl {
            PlacementRef::Explicit { origin, axis } => (*origin, axis.normalize_or_zero()),
            PlacementRef::CircularEdge { edge } => {
                let s = shape()?;
                let ids = edge.resolve(s)?;
                let edges = s.edges()?;
                let e = &edges[ids[0] as usize];
                let Some((c, ax, _)) = e.circle else { return fail("placement edge is not circular") };
                let faces = s.faces()?;
                let n = e
                    .faces
                    .iter()
                    .map(|fi| &faces[*fi as usize])
                    .find(|f| f.kind == SurfaceKind::Plane && f.normal.dot(ax).abs() > 0.999)
                    .map(|f| f.normal)
                    .unwrap_or(ax);
                (c, n.normalize())
            }
            PlacementRef::PointOnFace { face, point } => {
                let s = shape()?;
                let fi = face.resolve(s)?[0];
                let f = &s.faces()?[fi as usize];
                let n = f.normal.normalize();
                let o = if f.kind == SurfaceKind::Plane { *point - n * (*point - f.centroid).dot(n) } else { *point };
                (o, n)
            }
        })
    }

    fn pcb_points(&mut self, st: &ModelState, source: &PcbSource, plane: &Plane) -> R<Vec<DVec2>> {
        match source {
            PcbSource::Dxf { import, layers, min_dia, max_dia, offset } => {
                let imp = self.doc.import(*import).ok_or_else(|| Fail::msg("DXF import missing"))?;
                let d = self.dxf(&imp.blob.clone())?;
                let ls: Vec<&str> = layers.iter().map(|s| s.as_str()).collect();
                Ok(d.circles(&ls)
                    .into_iter()
                    .filter(|(_, r)| 2.0 * r >= *min_dia - 1e-9 && 2.0 * r <= *max_dia + 1e-9)
                    .map(|(c, _)| c + *offset)
                    .collect())
            }
            PcbSource::Step { import, min_dia, max_dia } => {
                // Prefer the placed reference body of this import, else the raw import.
                let placed = st.bodies.iter().find(|b| {
                    self.doc.features.iter().any(|f| f.id == b.id.feature && matches!(f.kind, FeatureKind::ImportStep { import: i, .. } if i == *import))
                });
                let shape = match placed {
                    Some(b) => b.shape().clone(),
                    None => {
                        let imp = self.doc.import(*import).ok_or_else(|| Fail::msg("STEP import missing"))?;
                        (*self.step_shape(&imp.blob.clone())?).clone()
                    }
                };
                let faces = shape.faces()?;
                let n = plane.normal.normalize();
                let board = faces
                    .iter()
                    .filter(|f| f.kind == SurfaceKind::Plane && f.normal.dot(n).abs() > 0.999)
                    .max_by(|a, b| a.area.total_cmp(&b.area))
                    .ok_or_else(|| Fail::msg("no board face parallel to the boss plane"))?;
                let edges = shape.edges()?;
                let mut pts: Vec<DVec2> = Vec::new();
                for ei in shape.face_edges(board.index)? {
                    if let Some((c, ax, r)) = edges[ei as usize].circle {
                        if ax.dot(n).abs() > 0.999 && 2.0 * r >= *min_dia - 1e-9 && 2.0 * r <= *max_dia + 1e-9 {
                            let p = plane.to_local(c);
                            if !pts.iter().any(|q| q.distance(p) < 1e-3) {
                                pts.push(p);
                            }
                        }
                    }
                }
                Ok(pts)
            }
        }
    }

    fn bosses(&mut self, st: &mut ModelState, fid: FeatureId, body: Option<BodyId>, plane: &Plane, points: &[DVec2], b: &BossSpec) -> R<()> {
        if points.is_empty() {
            return fail("no boss points");
        }
        if b.hole >= b.od {
            return fail("hole diameter must be smaller than the boss diameter");
        }
        let n = self.tx_dir(plane.normal).normalize();
        let bases: Vec<DVec3> = points.iter().map(|p| self.tx_point(plane.to_world(*p))).collect();
        let r_top = b.od / 2.0 - b.height * b.draft.to_radians().tan();
        if r_top <= b.hole / 2.0 {
            return fail("draft makes the boss top narrower than the hole");
        }
        let pre = self.target(st, body).map(|i| st.bodies[i].shape().clone());
        let mut bosses = Vec::new();
        let mut holes = Vec::new();
        let mut notes = Vec::new();
        if let (Some((t, hg, reach)), Ok(pre)) = (b.gussets, &pre) {
            let u = self.tx_dir(plane.x_dir).normalize();
            let v = n.cross(u);
            let r = b.od / 2.0;
            let hg = hg.clamp(0.1, b.height);
            let mut missing = 0;
            for &base in &bases {
                // probe the four in-plane directions for the nearest wall
                let mut best: Option<(f64, DVec3)> = None;
                for dir in [u, -u, v, -v] {
                    if reach <= r + 0.2 {
                        break;
                    }
                    let probe = oriented_box(base, dir, n, (r, reach), t / 2.0, (0.1 * hg, 0.9 * hg))?;
                    let Ok(hit) = pre.common(&probe) else { continue };
                    let d = hit.edges().unwrap_or_default().iter().flat_map(|e| [e.start, e.end]).map(|p| (p - base).dot(dir)).fold(f64::INFINITY, f64::min);
                    if d.is_finite() && d > r + 0.2 && best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, dir));
                    }
                }
                match best {
                    Some((d, dir)) => bosses.push(oriented_box(base, dir, n, (0.0, d + 0.3), t / 2.0, (0.0, hg))?),
                    None => missing += 1,
                }
            }
            if missing > 0 {
                notes.push(format!("gussets: no wall within {reach:.1} mm of {missing} standoff(s)"));
            }
        }
        for &base in &bases {
            bosses.push(if b.draft.abs() > 1e-9 {
                Shape::cone(base, n, b.od / 2.0, r_top, b.height)?
            } else {
                Shape::cylinder(base, n, b.od / 2.0, b.height)?
            });
            let depth = b.hole_depth.unwrap_or(b.height);
            holes.push(Shape::cylinder(base + n * (b.height - depth), n, b.hole / 2.0, depth + 1.0)?);
        }
        let prof = std::env::var("CW_PROF").is_ok();
        let t0 = std::time::Instant::now();
        let lap = |w: &str| {
            if prof {
                eprintln!("  bosses {w}: {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
            }
        };
        let i = self.target(st, body)?;
        let tid = st.bodies[i].id;
        // the join is not unified or checked: the hole cut below does both
        let joined = st.bodies[i].shape().fuse(&fuse_many(&bosses)?)?;
        st.bodies[i].geom = BodyGeom::new(joined);
        st.tools.entry(fid).or_default().push(ToolOp { target: tid, op: BoolOp::Join });
        lap("join");
        if b.fillet > 0.0 {
            let i = self.target(st, Some(tid))?;
            let shape = st.bodies[i].shape().clone();
            let edges = shape.edges()?;
            let req: Vec<(u32, f64)> = edges
                .iter()
                .filter(|e| match e.circle {
                    Some((c, _, r)) => (r - b.od / 2.0).abs() < 1e-3 && bases.iter().any(|p| p.distance(c) < 1e-3),
                    None => false,
                })
                .map(|e| (e.index, b.fillet))
                .collect();
            if !req.is_empty() {
                let (out, rep) = dressup::fillet(&shape, &req, &Default::default())?;
                if !rep.all_applied() {
                    self.warning = Some(format!("base fillet: {}", rep.summary()));
                }
                self.report = Some(rep);
                st.bodies[i].geom = BodyGeom::new(out);
            } else {
                self.warning = Some("base fillet: no boss base edges found".into());
            }
        }
        lap("fillet");
        self.apply_op(st, fid, "", BoolOp::Cut, Some(tid), fuse_many(&holes)?)?;
        lap("holes");
        if let Some((lid, hole, cbd, cbh)) = b.lid {
            let li = self.target(st, lid.or(Some(tid)))?;
            let lid_shape = st.bodies[li].shape().clone();
            let reach = lid_shape.bbox()?.size().length() + 10.0;
            let start = b.height + 0.3;
            let mut cuts = Vec::new();
            let mut missing = 0;
            for &base in &bases {
                let probe = Shape::cylinder(base + n * start, n, hole / 2.0, reach)?;
                let top = lid_shape.common(&probe).ok().and_then(|h| h.edges().ok()).unwrap_or_default().iter().flat_map(|e| [e.start, e.end]).map(|p| (p - base).dot(n)).fold(f64::NEG_INFINITY, f64::max);
                if !top.is_finite() || top <= start {
                    missing += 1;
                    continue;
                }
                cuts.push(Shape::cylinder(base + n * start, n, hole / 2.0, top - start + 1.0)?);
                if cbd > hole && cbh > 0.0 {
                    cuts.push(Shape::cylinder(base + n * (top - cbh), n, cbd / 2.0, cbh + 1.0)?);
                }
            }
            if !cuts.is_empty() {
                let lid_id = st.bodies[li].id;
                self.apply_op(st, fid, "", BoolOp::Cut, Some(lid_id), fuse_many(&cuts)?)?;
            }
            if missing > 0 {
                notes.push(format!("lid holes: no material above {missing} standoff(s)"));
            }
        }
        if !notes.is_empty() {
            let w = notes.join("; ");
            self.warning = Some(match self.warning.take() {
                Some(x) => format!("{x}; {w}"),
                None => w,
            });
        }
        Ok(())
    }

    fn replicate(&mut self, st: &mut ModelState, fid: FeatureId, name: &str, source: &PatternSource, xfs: &[Xf]) -> R<()> {
        if xfs.is_empty() {
            return fail("pattern needs at least two instances");
        }
        match source {
            PatternSource::Body(b) => {
                let i = self.target(st, Some(*b))?;
                let orig = st.bodies[i].shape().clone();
                let mut all = vec![orig.clone()];
                for x in xfs {
                    all.push(x.apply(&orig)?);
                }
                let fused = tidy(fuse_many(&all)?);
                st.bodies[i].geom = BodyGeom::new(fused);
                st.tools.entry(fid).or_default().push(ToolOp { target: *b, op: BoolOp::Join });
            }
            PatternSource::Features(fs) => {
                // Re-run each source feature's recipe at every transformed placement,
                // so bosses keep their fillets, parts are copied, fits and process
                // stages apply as for the original.
                // Fillets, chamfers and drafts re-resolve their selectors on each
                // placed copy (see `placed_selectors`).
                for f in fs {
                    let src = self.doc.feature(*f).cloned().ok_or_else(|| Fail::msg(format!("feature {f:?} does not exist")))?;
                    let why = match src.kind {
                        FeatureKind::Shell { .. } => Some("hollows the whole body, so a copy would shell it a second time"),
                        FeatureKind::Split { .. } | FeatureKind::PartingJoint { .. } => Some("cuts the whole body in two, so a copy would cut it again"),
                        FeatureKind::ImportStep { .. } | FeatureKind::ContextRef { .. } | FeatureKind::ImportMesh { .. } => {
                            Some("brings in a body that has no recipe to repeat")
                        }
                        FeatureKind::DatumPlane { .. } | FeatureKind::DatumAxis { .. } | FeatureKind::DatumPoint { .. } => Some("is construction geometry, which has nothing to repeat"),
                        FeatureKind::TransformBody { .. } | FeatureKind::MeshBoolean { .. } => Some("acts on whole bodies, not on a recipe that can be placed again"),
                        _ => None,
                    };
                    if let Some(why) = why {
                        return fail(format!(
                            "`{}` ({}) cannot be patterned: it {why}. Pattern the features before it, or pattern the body",
                            src.name,
                            src.kind.label()
                        ));
                    }
                    if src.suppressed {
                        continue;
                    }
                    let target = st.tools.get(f).and_then(|ops| ops.iter().find(|o| o.op != BoolOp::NewBody)).map(|o| o.target);
                    for x in xfs {
                        let saved = self.target_default;
                        self.target_default = target.or(saved);
                        self.xf.push(*x);
                        let r = self.exec_kind(&src.kind, name, fid, st);
                        self.xf.pop();
                        self.target_default = saved;
                        r.map_err(|e| Fail::msg(format!("pattern instance of `{}`: {}", src.name, e.msg)))?;
                    }
                }
                // edge requests index the source feature's edge sets, not the pattern's
                self.edge_requests.clear();
                self.skipped_edges.clear();
            }
        }
        Ok(())
    }

    /// A fillet, chamfer or draft with its selectors (and draft plane and pull)
    /// moved by the pattern transform stack, so a pattern instance dresses the
    /// copy's edges. Selectors that pick over the whole body have no copy.
    fn placed_selectors(&self, kind: &FeatureKind, name: &str) -> R<FeatureKind> {
        let (point, dir) = (|p| self.tx_point(p), |v| self.tx_dir(v));
        let pl = crate::select::Placement { point: &point, dir: &dir };
        let global = |what: &str| {
            Fail::msg(format!(
                "`{name}` selects {what} over the whole body, so its pattern copy would select the same edges; pick the edges or faces instead, or pattern the body"
            ))
        };
        let edges = |v: &[crate::select::EdgeSelector]| v.iter().map(|s| s.placed(&pl).map_err(global)).collect::<R<Vec<_>>>();
        let sets = |v: &[EdgeSet]| v.iter().map(|s| Ok(EdgeSet { edges: edges(&s.edges)?, ..s.clone() })).collect::<R<Vec<_>>>();
        let mut k = kind.clone();
        match &mut k {
            FeatureKind::Fillet { edges: e, sets: s, skipped, .. } | FeatureKind::Chamfer { edges: e, sets: s, skipped, .. } => {
                *e = edges(e)?;
                *s = sets(s)?;
                *skipped = edges(skipped)?;
            }
            FeatureKind::DeleteFace { faces, .. } => {
                *faces = faces.iter().map(|s| s.placed(&pl).map_err(global)).collect::<R<_>>()?;
            }
            FeatureKind::Draft { faces, neutral, pull, .. } => {
                *faces = faces.iter().map(|s| s.placed(&pl).map_err(global)).collect::<R<_>>()?;
                *neutral = Plane { origin: point(neutral.origin), x_dir: dir(neutral.x_dir), normal: dir(neutral.normal) };
                *pull = dir(*pull);
            }
            _ => {}
        }
        Ok(k)
    }
}

/// A box in the frame (x = `dir`, z = `n`): x in `xs`, y in ±`half_y`, z in `zs`.
fn oriented_box(base: DVec3, dir: DVec3, n: DVec3, xs: (f64, f64), half_y: f64, zs: (f64, f64)) -> R<Shape> {
    let b = Shape::make_box(DVec3::new(xs.0, -half_y, zs.0), DVec3::new(xs.1 - xs.0, 2.0 * half_y, zs.1 - zs.0))?;
    let q = glam::DQuat::from_mat3(&glam::DMat3::from_cols(dir, n.cross(dir), n));
    Ok(crate::assembly::Transform::new(q, base).apply(&b)?)
}

struct BossSpec {
    /// (thickness, height, max length) of gussets to the nearest wall.
    gussets: Option<(f64, f64, f64)>,
    /// (lid body, hole, counterbore diameter, counterbore depth).
    lid: Option<(Option<BodyId>, f64, f64, f64)>,
    od: f64,
    hole: f64,
    height: f64,
    hole_depth: Option<f64>,
    fillet: f64,
    draft: f64,
}

/// Thicken open chains into a rib solid: one slab per segment plus round joints.
fn rib_tool(plane: &Plane, chains: &[Vec<Segment2>], t: f64, h: f64, draft: f64, dir: DVec3) -> R<Shape> {
    let fr = frame(plane);
    let mut pieces = Vec::new();
    let half = t / 2.0;
    for chain in chains {
        for (k, s) in chain.iter().enumerate() {
            let pr = match *s {
                Segment2::Line { a, b } => {
                    let n = (b - a).normalize_or_zero().perp() * half;
                    Profile {
                        outer: vec![
                            Segment2::Line { a: a - n, b: b - n },
                            Segment2::Line { a: b - n, b: b + n },
                            Segment2::Line { a: b + n, b: a + n },
                            Segment2::Line { a: a + n, b: a - n },
                        ],
                        holes: vec![],
                    }
                }
                Segment2::Arc { center, start, end, ccw } => {
                    let r = (start - center).length();
                    if r <= half {
                        return fail("rib arc radius must exceed half the thickness");
                    }
                    let (u0, u1) = ((start - center).normalize(), (end - center).normalize());
                    let (o0, o1, i0, i1) = (center + u0 * (r + half), center + u1 * (r + half), center + u0 * (r - half), center + u1 * (r - half));
                    Profile {
                        outer: vec![
                            Segment2::Arc { center, start: o0, end: o1, ccw },
                            Segment2::Line { a: o1, b: i1 },
                            Segment2::Arc { center, start: i1, end: i0, ccw: !ccw },
                            Segment2::Line { a: i0, b: o0 },
                        ],
                        holes: vec![],
                    }
                }
                Segment2::Circle { .. } => continue,
            };
            pieces.push(profile_face(plane, &pr)?.extrude_ext(&fr, dir, h, false, draft)?);
            // round joint at the start of every segment after the first
            if k > 0 {
                let p = crate::sketch::segment_point(s, 0.0);
                let disk = Profile { outer: vec![Segment2::Circle { center: p, radius: half }], holes: vec![] };
                pieces.push(profile_face(plane, &disk)?.extrude_ext(&fr, dir, h, false, draft)?);
            }
        }
    }
    fuse_many(&pieces)
}

// ---------------------------------------------------------------------------
// Process stage

fn process_stage(bodies: &[Body], profile: &ProcessProfile, doc: &DocData) -> (Vec<Body>, ProcessReport) {
    let mut rep = ProcessReport { profile: profile.name.clone(), ..Default::default() };
    let td = profile.teardrop;
    let any_override = doc.teardrop_overrides.iter().any(|o| o.enabled);
    if !td.enabled && !any_override {
        return (bodies.to_vec(), rep);
    }
    // bodies are independent (each scan reads every face): one thread per body
    let per: Vec<(Body, ProcessReport)> = std::thread::scope(|sc| {
        let jobs: Vec<_> = bodies
            .iter()
            .map(|b| {
                sc.spawn(move || {
                    let mut rep = ProcessReport::default();
                    if b.reference || b.is_mesh() {
                        return (b.clone(), rep);
                    }
                    let body = match teardrop_body(b, profile, doc, &mut rep) {
                        Ok(Some(s)) => {
                            let mut nb = b.clone();
                            nb.geom = BodyGeom::new(s);
                            nb
                        }
                        Ok(None) => b.clone(),
                        Err(e) => {
                            rep.warnings.push(format!("{}: teardrop stage failed ({e}); body left unchanged", b.name));
                            b.clone()
                        }
                    };
                    (body, rep)
                })
            })
            .collect();
        jobs.into_iter().zip(bodies).map(|(j, b)| j.join().unwrap_or_else(|_| (b.clone(), ProcessReport { warnings: vec![format!("{}: teardrop stage panicked; body left unchanged", b.name)], ..Default::default() }))).collect()
    });
    let mut out = Vec::with_capacity(bodies.len());
    for (b, r) in per {
        out.push(b);
        rep.teardropped.extend(r.teardropped);
        rep.skipped.extend(r.skipped);
        rep.warnings.extend(r.warnings);
    }
    (out, rep)
}

fn teardrop_body(b: &Body, profile: &ProcessProfile, doc: &DocData, rep: &mut ProcessReport) -> Result<Option<Shape>, occt::Error> {
    let td = profile.teardrop;
    let shape = b.shape();
    let up = doc.orientation_of(b.id).up_in_model().normalize();
    let faces = shape.faces()?;
    let edges = shape.edges()?;
    // per-hole overrides for this body
    let mut overrides: HashMap<u32, bool> = HashMap::new();
    for o in doc.teardrop_overrides.iter().filter(|o| o.body == b.id) {
        if let Ok(ix) = o.face.resolve(shape) {
            for i in ix {
                overrides.insert(i, o.enabled);
            }
        }
    }
    let mut cutters = Vec::new();
    for f in faces.iter().filter(|f| f.kind == occt::SurfaceKind::Cylinder) {
        let Some((o, a)) = f.axis else { continue };
        let a = a.normalize();
        let r = f.radius;
        let radial = f.point - (o + a * (f.point - o).dot(a));
        if f.normal.dot(radial) >= 0.0 {
            continue; // convex: a boss or pin, not a hole
        }
        // axial extent from the face's boundary edges
        let (mut t0, mut t1) = (f64::INFINITY, f64::NEG_INFINITY);
        for ei in shape.face_edges(f.index)? {
            let e = &edges[ei as usize];
            for p in [e.start, e.end, e.midpoint] {
                let t = (p - o).dot(a);
                t0 = t0.min(t);
                t1 = t1.max(t);
            }
        }
        let len = t1 - t0;
        let hole = HoleRef { body: b.id, face: f.index, center: o + a * (t0 + t1) / 2.0, axis: a, diameter: 2.0 * r, length: len };
        let forced = overrides.get(&f.index).copied();
        if forced == Some(false) {
            rep.skipped.push((hole, "disabled by override".into()));
            continue;
        }
        if forced.is_none() && !td.enabled {
            continue;
        }
        if len.is_nan() || len <= 1e-6 {
            rep.skipped.push((hole, "zero-length hole".into()));
            continue;
        }
        if forced.is_none() && 2.0 * r < td.min_diameter {
            rep.skipped.push((hole, format!("diameter {:.2} below the {:.2} mm minimum", 2.0 * r, td.min_diameter)));
            continue;
        }
        let from_horizontal = a.dot(up).abs().clamp(0.0, 1.0).asin().to_degrees();
        if forced.is_none() && from_horizontal > td.angle_threshold_deg {
            rep.skipped.push((hole, format!("axis {from_horizontal:.0}° from horizontal (threshold {:.0}°)", td.angle_threshold_deg)));
            continue;
        }
        let full = 2.0 * std::f64::consts::PI * r * len;
        if (f.area - full).abs() > 0.03 * full {
            rep.skipped.push((hole, "not a full round hole (partial cylinder)".into()));
            continue;
        }
        let u = (up - a * up.dot(a)).normalize_or_zero();
        if u == DVec3::ZERO {
            rep.skipped.push((hole, "axis parallel to build direction".into()));
            continue;
        }
        let s = a.cross(u);
        let c0 = o + a * t0;
        let p2 = |x: f64, y: f64| c0 + s * x + u * y;
        let k = r * std::f64::consts::FRAC_1_SQRT_2;
        let apex = r * std::f64::consts::SQRT_2;
        let mut pts = vec![p2(0.0, 0.0), p2(k, k)];
        match td.style {
            TeardropStyle::Pointed45 => pts.push(p2(0.0, apex)),
            TeardropStyle::Flat(fr) => {
                let h = fr.clamp(std::f64::consts::FRAC_1_SQRT_2, std::f64::consts::SQRT_2) * r;
                let half = apex - h;
                if half <= 1e-9 {
                    pts.push(p2(0.0, apex));
                } else if h <= k + 1e-9 {
                    rep.skipped.push((hole, "flat height at or below the tangent points (no cap)".into()));
                    continue;
                } else {
                    pts.push(p2(half, h));
                    pts.push(p2(-half, h));
                }
            }
        }
        pts.push(p2(-k, k));
        let edges3: Vec<Edge> = (0..pts.len()).map(|i| Edge::Line(pts[i], pts[(i + 1) % pts.len()])).collect();
        let face = Shape::face(&Frame { origin: c0, x_dir: s, normal: a }, &edges3, &[])?;
        cutters.push(face.extrude(a * len)?);
        rep.teardropped.push(hole);
    }
    if cutters.is_empty() {
        return Ok(None);
    }
    let refs: Vec<&Shape> = cutters.iter().collect();
    let tool = if refs.len() == 1 { cutters[0].clone() } else { Shape::fuse_all(&refs)? };
    let r = tidy(shape.cut(&tool)?);
    if !r.is_valid() {
        return Err(occt::Error("teardrop cut produced an invalid solid".into()));
    }
    Ok(Some(r))
}

/// Re-resolve projection `i` of `sk` against `st` and re-project it. The stored
/// hint is tried first (as for fillets); when the edge has moved too far for it,
/// the one edge with the same kind, size and axis is taken instead.
fn relink_one(sk: &mut Sketch, i: usize, st: &ModelState) -> Result<(), String> {
    let src = sk.proj_srcs[i].clone();
    let body = st.bodies.iter().find(|b| b.id == src.body).ok_or("its body no longer exists")?;
    let shape = body.shape();
    let edges = body.edges_cached();
    let scale = body.bbox_scale();
    let idx = match src.edge.resolve_with_edges(shape, &edges, scale) {
        Ok(v) if !v.is_empty() => v[0],
        Ok(_) | Err(crate::select::SelectError::Unresolved { .. }) => {
            src.sig.and_then(|s| s.find_like(&edges, sk.plane.normal)).ok_or("no matching edge")?
        }
        Err(e) => return Err(e.to_string()),
    };
    let info = edges.iter().find(|e| e.index == idx).ok_or("edge missing")?;
    sk.relink_projection(i, info)
}
