//! Open a CAD file as a new document: editable bodies, the whole model centred
//! on X / Y and resting on Z = 0 (on the ground at the origin).

use easycad_model::document::Document;
use easycad_model::meshbody;
use easycad_model::occt::{DVec3, Shape};
use easycad_model::open::document_from_bytes;
use std::io::Write;

fn profile() -> String {
    Document::new("x").data.active_profile
}

fn box_step(origin: DVec3, size: DVec3) -> Vec<u8> {
    Shape::make_box(origin, size).unwrap().to_step_string().unwrap().into_bytes()
}

/// Union of every body's box, and how many bodies (none may be a reference).
fn model_box(doc: &mut Document) -> (DVec3, DVec3, usize) {
    let r = doc.regenerate();
    assert!(r.errors().is_empty(), "{:?}", r.errors());
    let (mut lo, mut hi) = (DVec3::splat(f64::MAX), DVec3::splat(f64::MIN));
    for b in &r.bodies {
        assert!(!b.reference, "{} came in as a locked reference", b.name);
        let bb = b.bbox().unwrap();
        lo = lo.min(bb.min);
        hi = hi.max(bb.max);
    }
    (lo, hi, r.bodies.len())
}

fn assert_on_ground(lo: DVec3, hi: DVec3, size: DVec3) {
    let c = (lo + hi) * 0.5;
    assert!(c.x.abs() < 1e-3 && c.y.abs() < 1e-3, "not centred on X/Y: {c:?}");
    assert!(lo.z.abs() < 1e-3, "bottom not at Z=0: {lo:?}");
    assert!(((hi - lo) - size).length() < 1e-2, "size changed: {:?} vs {size:?}", hi - lo);
}

fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in files {
        w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

#[test]
fn step_lands_on_the_ground_at_the_origin() {
    let size = DVec3::new(40.0, 20.0, 10.0);
    let (mut doc, msg) = document_from_bytes("bracket.step", box_step(DVec3::new(100.0, -50.0, 30.0), size), &profile()).unwrap();
    assert_eq!(doc.data.name, "bracket");
    assert!(msg.contains("1 body"), "{msg}");
    let (lo, hi, n) = model_box(&mut doc);
    assert_eq!(n, 1);
    assert_on_ground(lo, hi, size);
    assert!(!doc.can_undo(), "opening is the starting state");
}

#[test]
fn mesh_lands_on_the_ground_at_the_origin() {
    let blob = meshbody::sample_blob(DVec3::new(-30.0, 12.0, 55.0), 8.0, 3);
    let bb = blob.bbox();
    let (mut doc, _) = document_from_bytes("pebble.stl", meshbody::write_stl_bytes(&blob), &profile()).unwrap();
    let (lo, hi, n) = model_box(&mut doc);
    assert_eq!(n, 1);
    assert_on_ground(lo, hi, bb.max - bb.min);
}

#[test]
fn fusion_assembly_keeps_parts_relative_and_grounds_the_group() {
    // two components side by side, the whole thing floating off the origin
    let a = box_step(DVec3::new(10.0, 10.0, 5.0), DVec3::new(10.0, 10.0, 10.0));
    let b = box_step(DVec3::new(30.0, 10.0, 5.0), DVec3::new(10.0, 10.0, 20.0));
    let fxd = zip(&[("Comp A/a.step", &a), ("Comp B/b.stp", &b), ("Properties.dat", b"x")]);
    let (mut doc, msg) = document_from_bytes("widget.fxd", fxd, &profile()).unwrap();
    assert!(msg.contains("2 bodies"), "{msg}");
    let (lo, hi, n) = model_box(&mut doc);
    assert_eq!(n, 2);
    assert_on_ground(lo, hi, DVec3::new(30.0, 10.0, 20.0));
}

#[test]
fn fusion_part_with_only_native_geometry_says_to_export_step() {
    let f3d = zip(&[("FusionAssetName[Active]/Breps.BlobParts/body.smt", b"ShapeManager 228"), ("Manifest.dat", b"x")]);
    let e = document_from_bytes("knob.f3d", f3d, &profile()).err().expect("should be refused").to_string();
    assert!(e.contains("ShapeManager") && e.contains("Export > STEP"), "{e}");
    let e = document_from_bytes("junk.f3d", b"not a zip".to_vec(), &profile()).err().unwrap().to_string();
    assert!(e.contains("Export > STEP"), "{e}");
}

#[test]
fn unknown_extension_is_refused() {
    let e = document_from_bytes("notes.txt", b"hi".to_vec(), &profile()).err().unwrap().to_string();
    assert!(e.contains(".txt"), "{e}");
}

#[test]
fn iges_and_brep_land_on_the_ground_at_the_origin() {
    let size = DVec3::new(12.0, 8.0, 6.0);
    let shape = Shape::make_box(DVec3::new(-70.0, 40.0, -15.0), size).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, write) in [("part.igs", Shape::write_iges as fn(&Shape, &std::path::Path) -> _), ("part.brep", Shape::write_brep)] {
        let p = dir.path().join(name);
        write(&shape, &p).unwrap();
        let (mut doc, _) = easycad_model::open::document_from_file(&p, &profile()).unwrap();
        let (lo, hi, n) = model_box(&mut doc);
        assert_eq!(n, 1, "{name}");
        assert_on_ground(lo, hi, size);
    }
}

/// A real-world STEP when it is on this machine (EASYCAD_REAL_STEP=path).
#[test]
fn real_step_file() {
    let Some(p) = std::env::var_os("EASYCAD_REAL_STEP") else { return };
    let t = std::time::Instant::now();
    let (mut doc, msg) = easycad_model::open::document_from_file(std::path::Path::new(&p), &profile()).unwrap();
    let (lo, hi, n) = model_box(&mut doc);
    eprintln!("{msg} in {:?}; box {lo:?}..{hi:?}", t.elapsed());
    assert!(n >= 1);
    assert_on_ground(lo, hi, hi - lo);
}
