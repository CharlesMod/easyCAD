//! Start a new document from a CAD file (the Open dialog). The file's geometry
//! comes in as editable bodies (not locked references) and is placed at the
//! origin: centred on X and Y, resting on Z = 0, with its parts keeping their
//! positions relative to each other.
//!
//! - STEP (.step / .stp): solids, one body each.
//! - IGES (.igs / .iges) and OpenCascade BREP (.brep / .brp): read by OCCT and
//!   stored as STEP, so they behave exactly like a STEP import.
//! - Meshes (.stl / .obj / .glb / .gltf): mesh bodies.
//! - Fusion 360 (.f3d part, .fxd assembly, .f3z archive): a ZIP archive. Any
//!   STEP / IGES / mesh file inside it is imported (every component of an
//!   assembly as its own body). The native Fusion geometry (ShapeManager .smt /
//!   .smb) is a closed Autodesk format no open library reads; an archive with
//!   only that is refused with a message saying to export STEP from Fusion.

use crate::document::{DocError, Document};
use crate::feature::{FeatureId, FeatureKind, MeshUp};
use crate::params::Expr;
use glam::DVec3;
use std::io::Read;
use std::path::Path;

pub const STEP_EXTENSIONS: &[&str] = &["step", "stp"];
pub const OCCT_EXTENSIONS: &[&str] = &["igs", "iges", "brep", "brp"];
pub const FUSION_EXTENSIONS: &[&str] = &["f3d", "fxd", "f3z"];

/// Every file extension the Open dialog accepts (besides an `.ecad` folder).
pub fn extensions() -> Vec<&'static str> {
    let mut v: Vec<&str> = Vec::new();
    v.extend(STEP_EXTENSIONS);
    v.extend(OCCT_EXTENSIONS);
    v.extend(crate::meshbody::MESH_EXTENSIONS);
    v.extend(FUSION_EXTENSIONS);
    v
}

/// Whether Open can start a document from a file with this extension.
pub fn is_cad_file(path: &Path) -> bool {
    let ext = ext_of(path.to_string_lossy().as_ref());
    extensions().contains(&ext.as_str())
}

fn ext_of(name: &str) -> String {
    Path::new(name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn stem_of(name: &str) -> String {
    Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Imported".into())
}

/// A new document (named after the file, using `profile`) whose bodies are the
/// file's geometry, placed at the origin. Returns it with a one-line summary.
pub fn document_from_file(path: &Path, profile: &str) -> Result<(Document, String), DocError> {
    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let bytes = std::fs::read(path)?;
    document_from_bytes(&name, bytes, profile)
}

/// [`document_from_file`] for bytes in memory; `name` must keep the file
/// extension, which picks the reader.
pub fn document_from_bytes(name: &str, bytes: Vec<u8>, profile: &str) -> Result<(Document, String), DocError> {
    let mut doc = Document::new_with_profile(&stem_of(name), profile);
    let features = import_any(&mut doc, name, bytes, 0)?;
    if features.is_empty() {
        return Err(DocError::Other(format!("{name} has no geometry easyCAD can read")));
    }
    let n = place_at_origin(&mut doc, &features)?;
    // the import and the move are one starting state, not steps to undo
    doc.clear_history();
    let what = if n == 1 { "1 body".to_string() } else { format!("{n} bodies") };
    Ok((doc, format!("Opened {name}: {what} at the origin")))
}

/// Import one file's geometry as editable features (nothing placed yet).
fn import_any(doc: &mut Document, name: &str, bytes: Vec<u8>, depth: u32) -> Result<Vec<FeatureId>, DocError> {
    let ext = ext_of(name);
    let stem = stem_of(name);
    if STEP_EXTENSIONS.contains(&ext.as_str()) {
        return Ok(vec![doc.import_step(&stem, bytes, false).1]);
    }
    if OCCT_EXTENSIONS.contains(&ext.as_str()) {
        let step = occt_to_step(&ext, &bytes).map_err(|e| DocError::Other(format!("{name}: {e}")))?;
        return Ok(vec![doc.import_step(&stem, step.into_bytes(), false).1]);
    }
    if crate::meshbody::MESH_EXTENSIONS.contains(&ext.as_str()) {
        // glTF is Y-up by convention: stand it up the way its source app shows it
        let up = if ext == "glb" || ext == "gltf" { MeshUp::Y } else { MeshUp::Z };
        let (_, f) = doc.import_mesh(name, bytes, up).map_err(|e| DocError::Other(format!("{name}: {e}")))?;
        return Ok(vec![f]);
    }
    if FUSION_EXTENSIONS.contains(&ext.as_str()) {
        if depth > 2 {
            return Ok(Vec::new());
        }
        return import_fusion(doc, name, bytes, depth);
    }
    Err(DocError::Other(format!("{name}: easyCAD cannot open .{ext} files")))
}

/// IGES / BREP bytes to a STEP string (OCCT reads these formats from a file).
fn occt_to_step(ext: &str, bytes: &[u8]) -> Result<String, String> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("easycad-open-{}-{n}.{ext}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    let shape = if ext == "brep" || ext == "brp" { occt::Shape::read_brep(&tmp) } else { occt::Shape::read_iges(&tmp) };
    let _ = std::fs::remove_file(&tmp);
    shape.and_then(|s| s.to_step_string()).map_err(|e| e.0)
}

/// A Fusion 360 archive: import every geometry file inside it that easyCAD reads.
fn import_fusion(doc: &mut Document, name: &str, bytes: Vec<u8>, depth: u32) -> Result<Vec<FeatureId>, DocError> {
    let export_hint = "In Fusion, use File > Export > STEP (.step) and open that file instead.";
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| {
        DocError::Other(format!("{name} is not a Fusion archive easyCAD can read. {export_hint}"))
    })?;
    let mut found = Vec::new();
    let mut native_only = false;
    for i in 0..zip.len() {
        let Ok(mut entry) = zip.by_index(i) else { continue };
        if entry.is_dir() {
            continue;
        }
        let Ok(inner) = entry.name().map(|s| s.to_string()) else { continue };
        let ext = ext_of(&inner);
        if ext == "smt" || ext == "smb" {
            native_only = true;
            continue;
        }
        let readable = STEP_EXTENSIONS.contains(&ext.as_str())
            || OCCT_EXTENSIONS.contains(&ext.as_str())
            || crate::meshbody::MESH_EXTENSIONS.contains(&ext.as_str())
            || FUSION_EXTENSIONS.contains(&ext.as_str());
        if !readable {
            continue;
        }
        let mut data = Vec::new();
        if entry.read_to_end(&mut data).is_err() {
            continue;
        }
        let file = Path::new(&inner).file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or(inner);
        found.push((file, data));
    }
    let mut features = Vec::new();
    let mut errors = Vec::new();
    for (file, data) in found {
        match import_any(doc, &file, data, depth + 1) {
            Ok(f) => features.extend(f),
            Err(e) => errors.push(e.to_string()),
        }
    }
    if features.is_empty() {
        let why = if !errors.is_empty() {
            format!("its embedded files could not be read ({})", errors.join("; "))
        } else if native_only {
            "it holds only Fusion's own geometry (Autodesk ShapeManager), a closed format no open CAD library reads".into()
        } else {
            "it holds no geometry".into()
        };
        return Err(DocError::Other(format!("Cannot open {name}: {why}. {export_hint}")));
    }
    Ok(features)
}

/// Move the bodies `features` make, as one group, so the group is centred on X
/// and Y and rests on Z = 0. A STEP with no solids (surfaces only) becomes a
/// reference body so it still shows. Returns how many bodies there are.
pub fn place_at_origin(doc: &mut Document, features: &[FeatureId]) -> Result<usize, DocError> {
    let bodies = |doc: &mut Document| {
        let r = doc.regenerate();
        r.bodies.iter().filter(|b| features.contains(&b.id.feature)).filter_map(|b| b.bbox().ok()).collect::<Vec<_>>()
    };
    let mut boxes = bodies(doc);
    // STEP features that made no solid: show them whole as a reference body
    let regen = doc.regenerate().bodies.iter().map(|b| b.id.feature).collect::<Vec<_>>();
    let empty: Vec<FeatureId> = features.iter().copied().filter(|f| !regen.contains(f)).collect();
    if !empty.is_empty() {
        doc.edit("Show surfaces", |d| {
            for f in &empty {
                if let Some(FeatureKind::ImportStep { reference, .. }) = d.feature_mut(*f).map(|f| &mut f.kind) {
                    *reference = true;
                }
            }
            Ok::<_, DocError>(())
        })?;
        boxes = bodies(doc);
    }
    if boxes.is_empty() {
        return Err(DocError::Other("the file has no solid geometry".into()));
    }
    let (mut lo, mut hi) = (DVec3::splat(f64::MAX), DVec3::splat(f64::MIN));
    for b in &boxes {
        lo = lo.min(b.min);
        hi = hi.max(b.max);
    }
    let c = (lo + hi) * 0.5;
    let offset = DVec3::new(-c.x, -c.y, -lo.z);
    if offset.length() > 1e-9 {
        doc.edit("Place at origin", |d| {
            for f in features {
                match d.feature_mut(*f).map(|f| &mut f.kind) {
                    Some(FeatureKind::ImportStep { translate, .. }) => *translate += offset,
                    Some(FeatureKind::ImportMesh { translate, .. }) => {
                        for k in 0..3 {
                            translate[k] = Expr::new(fmt_mm(offset[k]));
                        }
                    }
                    _ => {}
                }
            }
            Ok::<_, DocError>(())
        })?;
    }
    Ok(boxes.len())
}

/// A millimetre value as a short expression ("12.5", "-3", "0").
fn fmt_mm(v: f64) -> String {
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" || s.is_empty() { "0".into() } else { s.into() }
}
