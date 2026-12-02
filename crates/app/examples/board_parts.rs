// throwaway: dump the wizard's view of a board STEP as JSON
fn main() {
    let p = std::env::args().nth(1).unwrap();
    let b = easycad_app::wizard::Board::read(std::path::Path::new(&p)).unwrap();
    let parts: Vec<String> = b.components.iter().map(|c| format!(
        "{{\"name\":{:?},\"min\":[{},{},{}],\"max\":[{},{},{}]}}", c.name, c.min.x, c.min.y, c.min.z, c.max.x, c.max.y, c.max.z)).collect();
    println!("{{\"center\":[{},{}],\"size\":[{},{}],\"bottom_z\":{},\"thickness\":{},\"below\":{},\"parts_top\":{},\"components\":[{}]}}",
        b.center.x, b.center.y, b.size.x, b.size.y, b.bottom_z, b.thickness, b.below, b.parts_top, parts.join(","));
}
