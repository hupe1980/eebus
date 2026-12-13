//! Puts `memory.x` on the linker path and embeds the specification's example datagrams.

use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::copy("memory.x", out.join("memory.x")).unwrap();
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-changed=memory.x");
    // Here rather than in .cargo/config.toml: a RUSTFLAGS in the environment (CI sets one)
    // replaces the config's rustflags, and the image would link without a vector table.
    println!("cargo:rustc-link-arg-bins=-Tlink.x");

    let dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../tests/fixtures/spine")
        .canonicalize()
        .unwrap();
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    names.sort();
    let mut code = String::from("pub static FIXTURES: &[(&str, &[u8])] = &[\n");
    for path in names {
        let name = path.file_name().unwrap().to_str().unwrap();
        code += &format!(
            "    ({name:?}, include_bytes!({:?})),\n",
            path.display().to_string()
        );
    }
    code += "];\n";
    fs::write(out.join("fixtures.rs"), code).unwrap();
}
