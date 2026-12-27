// Two cached types that contain each other: one of the fields needs a version,
// also when neither type is stored.
use sassi::Cacheable;

#[derive(Clone, Cacheable)]
struct Folder {
    id: i64,
    files: Vec<File>,
}

#[derive(Clone, Cacheable)]
struct File {
    id: i64,
    folder: Option<Box<Folder>>,
}

fn main() {
    let _ = sassi::Punnu::<Folder>::builder().build();
}
