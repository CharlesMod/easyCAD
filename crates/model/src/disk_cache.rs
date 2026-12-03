//! Persistent on-disk cache for expensive STEP imports and tessellated meshes.
//!
//! Stored under `$EASYCAD_CACHE_DIR`, `$XDG_CACHE_HOME/easycad`, or
//! `~/.cache/easycad`. Every entry is content-addressed (by blob SHA-256 or
//! deterministic FNV-1a feature hash) and written atomically via temp+rename so
//! stale or partial files are never read.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use occt::{EdgePolyline, Mesh, Shape, StepPart, StyledStep};
use serde::{Deserialize, Serialize};

use crate::regen::MeshQuality;

const MESH_MAGIC: &[u8; 8] = b"ECDMESH1";

/// Stable 64-bit FNV-1a hasher (guaranteed identical across Rust versions).
pub struct StableHasher(u64);

impl Default for StableHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl StableHasher {
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    pub fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }
    pub fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }
    pub fn finish(&self) -> u64 {
        self.0
    }
}

fn cache_root() -> Option<&'static Path> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| {
        if std::env::var_os("EASYCAD_NO_DISK_CACHE").is_some() {
            return None;
        }
        if let Some(p) = std::env::var_os("EASYCAD_CACHE_DIR") {
            let pb = PathBuf::from(p);
            if !pb.as_os_str().is_empty() {
                return Some(pb);
            }
        }
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            let pb = PathBuf::from(xdg);
            if !pb.as_os_str().is_empty() {
                return Some(pb.join("easycad"));
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return Some(PathBuf::from(local).join("easycad").join("cache"));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache").join("easycad"))
    })
    .as_deref()
}

fn sanitize_key(k: &str) -> String {
    k.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

// ---------------------------------------------------------------- STEP XCAF cache

#[derive(Serialize, Deserialize)]
struct StepMeta {
    parts: Vec<(String, Option<[f32; 3]>)>,
    face_colors: Vec<Option<[f32; 3]>>,
}

pub fn load_step_xcaf(blob: &str) -> Option<StyledStep> {
    let root = cache_root()?;
    let dir = root.join("step-xcaf-v1");
    let key = sanitize_key(blob);
    let brep = dir.join(format!("{key}.brep"));
    let meta = dir.join(format!("{key}.meta.json"));
    if !brep.exists() || !meta.exists() {
        return None;
    }
    let meta_str = fs::read_to_string(&meta).ok()?;
    let m: StepMeta = serde_json::from_str(&meta_str).ok()?;
    let shape = Shape::read_brep(&brep).ok()?;
    let parts = m
        .parts
        .into_iter()
        .map(|(name, color)| StepPart { name, color })
        .collect();
    Some(StyledStep { shape, parts, face_colors: m.face_colors })
}

pub fn save_step_xcaf(blob: &str, s: &StyledStep) {
    let Some(root) = cache_root() else { return };
    let dir = root.join("step-xcaf-v1");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let key = sanitize_key(blob);
    let brep = dir.join(format!("{key}.brep"));
    let meta = dir.join(format!("{key}.meta.json"));
    if brep.exists() && meta.exists() {
        return;
    }
    let tmp_brep = dir.join(format!("{key}.brep.tmp.{}", std::process::id()));
    if s.shape.write_brep(&tmp_brep).is_err() {
        let _ = fs::remove_file(&tmp_brep);
        return;
    }
    if fs::rename(&tmp_brep, &brep).is_err() {
        let _ = fs::remove_file(&tmp_brep);
        return;
    }
    let m = StepMeta {
        parts: s.parts.iter().map(|p| (p.name.clone(), p.color)).collect(),
        face_colors: s.face_colors.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec(&m) {
        let _ = atomic_write(&meta, &bytes);
    }
}

pub fn load_step_plain(blob: &str) -> Option<Shape> {
    let root = cache_root()?;
    let brep = root.join("step-plain-v1").join(format!("{}.brep", sanitize_key(blob)));
    if !brep.exists() {
        return None;
    }
    Shape::read_brep(&brep).ok()
}

pub fn save_step_plain(blob: &str, s: &Shape) {
    let Some(root) = cache_root() else { return };
    let dir = root.join("step-plain-v1");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let key = sanitize_key(blob);
    let brep = dir.join(format!("{key}.brep"));
    if brep.exists() {
        return;
    }
    let tmp = dir.join(format!("{key}.brep.tmp.{}", std::process::id()));
    if s.write_brep(&tmp).is_ok() {
        let _ = fs::rename(&tmp, &brep);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------- Binary Mesh cache

fn quality_tag(q: MeshQuality) -> &'static str {
    match q {
        MeshQuality::Preview => "p",
        MeshQuality::Display => "d",
        MeshQuality::Final => "f",
    }
}

fn mesh_path(key: u64, q: MeshQuality) -> Option<PathBuf> {
    let root = cache_root()?;
    Some(root.join("mesh-v1").join(format!("{key:016x}_{}.bin", quality_tag(q))))
}

pub fn load_mesh(key: u64, q: MeshQuality) -> Option<Mesh> {
    let path = mesh_path(key, q)?;
    let bytes = fs::read(path).ok()?;
    decode_mesh(&bytes)
}

pub fn save_mesh(key: u64, q: MeshQuality, m: &Mesh) {
    let Some(path) = mesh_path(key, q) else { return };
    if path.exists() {
        return;
    }
    let bytes = encode_mesh(m);
    let _ = atomic_write(&path, &bytes);
}

fn encode_mesh(m: &Mesh) -> Vec<u8> {
    let edge_pts: usize = m.edges.iter().map(|e| e.points.len()).sum();
    let cap = 8
        + 4 * 5
        + m.positions.len() * 12
        + m.normals.len() * 12
        + m.indices.len() * 12
        + m.tri_face.len() * 4
        + m.edges.len() * 8
        + edge_pts * 12;
    let mut out = Vec::with_capacity(cap);
    out.extend_from_slice(MESH_MAGIC);
    out.extend_from_slice(&(m.positions.len() as u32).to_le_bytes());
    out.extend_from_slice(&(m.normals.len() as u32).to_le_bytes());
    out.extend_from_slice(&(m.indices.len() as u32).to_le_bytes());
    out.extend_from_slice(&(m.tri_face.len() as u32).to_le_bytes());
    out.extend_from_slice(&(m.edges.len() as u32).to_le_bytes());
    for p in &m.positions {
        for c in p {
            out.extend_from_slice(&c.to_le_bytes());
        }
    }
    for n in &m.normals {
        for c in n {
            out.extend_from_slice(&c.to_le_bytes());
        }
    }
    for t in &m.indices {
        for i in t {
            out.extend_from_slice(&i.to_le_bytes());
        }
    }
    for f in &m.tri_face {
        out.extend_from_slice(&f.to_le_bytes());
    }
    for e in &m.edges {
        out.extend_from_slice(&e.edge.to_le_bytes());
        out.extend_from_slice(&(e.points.len() as u32).to_le_bytes());
        for p in &e.points {
            for c in p {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
    }
    out
}

fn decode_mesh(mut data: &[u8]) -> Option<Mesh> {
    if data.len() < 28 || &data[..8] != MESH_MAGIC {
        return None;
    }
    data = &data[8..];
    let read_u32 = |d: &mut &[u8]| -> Option<u32> {
        let mut buf = [0u8; 4];
        d.read_exact(&mut buf).ok()?;
        Some(u32::from_le_bytes(buf))
    };
    let read_f32_3 = |d: &mut &[u8]| -> Option<[f32; 3]> {
        let mut buf = [0u8; 12];
        d.read_exact(&mut buf).ok()?;
        Some([
            f32::from_le_bytes(buf[0..4].try_into().ok()?),
            f32::from_le_bytes(buf[4..8].try_into().ok()?),
            f32::from_le_bytes(buf[8..12].try_into().ok()?),
        ])
    };
    let n_pos = read_u32(&mut data)? as usize;
    let n_nrm = read_u32(&mut data)? as usize;
    let n_idx = read_u32(&mut data)? as usize;
    let n_tf = read_u32(&mut data)? as usize;
    let n_edg = read_u32(&mut data)? as usize;
    let mut positions = Vec::with_capacity(n_pos);
    for _ in 0..n_pos {
        positions.push(read_f32_3(&mut data)?);
    }
    let mut normals = Vec::with_capacity(n_nrm);
    for _ in 0..n_nrm {
        normals.push(read_f32_3(&mut data)?);
    }
    let mut indices = Vec::with_capacity(n_idx);
    for _ in 0..n_idx {
        indices.push([read_u32(&mut data)?, read_u32(&mut data)?, read_u32(&mut data)?]);
    }
    let mut tri_face = Vec::with_capacity(n_tf);
    for _ in 0..n_tf {
        tri_face.push(read_u32(&mut data)?);
    }
    let mut edges = Vec::with_capacity(n_edg);
    for _ in 0..n_edg {
        let edge = read_u32(&mut data)?;
        let n_pts = read_u32(&mut data)? as usize;
        let mut points = Vec::with_capacity(n_pts);
        for _ in 0..n_pts {
            points.push(read_f32_3(&mut data)?);
        }
        edges.push(EdgePolyline { edge, points });
    }
    if !data.is_empty() {
        return None;
    }
    Some(Mesh { positions, normals, indices, tri_face, edges })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_binary_round_trip() {
        let m = Mesh {
            positions: vec![[0.0, 1.0, 2.5], [-3.0, 4.0, 5.0], [6.0, 7.0, 8.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            indices: vec![[0, 1, 2]],
            tri_face: vec![42],
            edges: vec![EdgePolyline { edge: 7, points: vec![[0.0, 1.0, 2.5], [6.0, 7.0, 8.0]] }],
        };
        let bytes = encode_mesh(&m);
        let decoded = decode_mesh(&bytes).unwrap();
        assert_eq!(m, decoded);
    }
}
