use std::fs;
use std::path::Path;

fn watch(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
    if path.is_dir() {
        for entry in fs::read_dir(path).expect("could not read embedded asset directory") {
            watch(&entry.expect("could not read embedded asset entry").path());
        }
    }
}

fn main() {
    watch(Path::new("static"));
}
