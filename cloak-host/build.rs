//! Bakes a signed cloak module into the binary when release packaging points
//! `ASALE_CLOAK_BUNDLE_DIR` at one (`manifest.json` + `cloak.wasm`). Without
//! it the files are empty and the client fetches a module at run time.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=ASALE_CLOAK_BUNDLE_DIR");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let (mut manifest, mut wasm) = (Vec::new(), Vec::new());
    if let Some(dir) = env::var_os("ASALE_CLOAK_BUNDLE_DIR").map(PathBuf::from).filter(|d| !d.as_os_str().is_empty()) {
        let (m, w) = (dir.join("manifest.json"), dir.join("cloak.wasm"));
        println!("cargo:rerun-if-changed={}", m.display());
        println!("cargo:rerun-if-changed={}", w.display());
        manifest = fs::read(&m).unwrap_or_else(|e| panic!("ASALE_CLOAK_BUNDLE_DIR: {}: {e}", m.display()));
        wasm = fs::read(&w).unwrap_or_else(|e| panic!("ASALE_CLOAK_BUNDLE_DIR: {}: {e}", w.display()));
    }
    fs::write(out.join("bundled-manifest.json"), manifest).unwrap();
    fs::write(out.join("bundled-cloak.wasm"), wasm).unwrap();
}
