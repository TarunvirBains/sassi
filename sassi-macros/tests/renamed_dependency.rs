//! Verifies that public macros work when adopters rename the `sassi`
//! dependency in `Cargo.toml`.

use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn macros_resolve_renamed_sassi_dependency() {
    // Holds the fixture and its build output, about 200 MB, and removes both
    // when the test ends, also when it fails.
    let crate_dir = tempfile::Builder::new()
        .prefix("sassi-renamed-dependency-")
        .tempdir()
        .expect("create temp crate root");
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("sassi-macros should live below the workspace root")
        .to_path_buf();
    let sassi_path = repo_root.join("sassi");
    let src_dir = crate_dir.path().join("src");
    let target_dir = crate_dir.path().join("target");
    let manifest_path = crate_dir.path().join("Cargo.toml");

    fs::create_dir_all(&src_dir).expect("create temp crate src");
    fs::write(
        &manifest_path,
        format!(
            r#"[package]
name = "sassi-renamed-dependency-fixture"
version = "0.0.0"
edition = "2024"
rust-version = "1.95"

[workspace]

[dependencies]
cache = {{ package = "sassi", path = "{}" }}
"#,
            sassi_path.display()
        ),
    )
    .expect("write temp crate manifest");

    fs::write(
        src_dir.join("main.rs"),
        r#"
use cache::{Cacheable, Sassi};
use std::any::Any;
use std::sync::Arc;

#[derive(Clone, Debug, Cacheable)]
#[cacheable(type_name = "fixture.User")]
struct User {
    id: i64,
    name: String,
}

trait Nameable: Send + Sync + Any {
    fn name(&self) -> &str;
}

#[cache::trait_impl]
impl Nameable for User {
    fn name(&self) -> &str {
        &self.name
    }
}

fn main() {
    let _fields = User::fields();
    let _registered: Vec<Arc<dyn Nameable>> = Sassi::new().all_impl::<dyn Nameable>();
}
"#,
    )
    .expect("write temp crate source");

    let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .arg("check")
        .arg("--manifest-path")
        .arg(&manifest_path)
        .arg("--target-dir")
        .arg(&target_dir)
        .output()
        .expect("run cargo check for renamed dependency fixture");

    assert!(
        output.status.success(),
        "renamed dependency fixture failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // Dropping the directory ignores errors; closing it reports them.
    crate_dir.close().expect("remove temp crate");
}
