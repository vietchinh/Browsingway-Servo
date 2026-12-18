//! Generates the Rust side of the IPC protocol from the FlatBuffers schemas that the C#
//! plugin also compiles (with FlatSharp). The schemas are the single source of truth.
//!
//! planus rejects FlatSharp's user attributes (`attribute "fs_serializer";` and the
//! `(fs_serializer)` table metadata), so they are blanked out in a staged copy first.
//! Line numbers are preserved so planus error messages still point at the right lines.

use std::path::{Path, PathBuf};
use std::{env, fs};

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let schema_dir = manifest_dir.join("../../Browsingway.Common/FlatBuffers");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let staged_dir = out_dir.join("fbs");
    fs::create_dir_all(&staged_dir).expect("create staging dir");

    println!("cargo:rerun-if-changed={}", schema_dir.display());
    for entry in fs::read_dir(&schema_dir).expect("Browsingway.Common/FlatBuffers not found") {
        let path = entry.expect("read schema dir").path();
        if path.extension().is_some_and(|ext| ext == "fbs") {
            println!("cargo:rerun-if-changed={}", path.display());
            stage_schema(&path, &staged_dir);
        }
    }

    let roots = [staged_dir.join("Rpc.fbs"), staged_dir.join("RenderParams.fbs")];
    let declarations = planus_translation::translate_files(&roots)
        .expect("invalid FlatBuffers schema (planus printed the errors above)");
    let code = planus_codegen::generate_rust(&declarations, false).expect("planus codegen");
    fs::write(out_dir.join("ipc_generated.rs"), code).expect("write generated code");
}

fn stage_schema(path: &Path, staged_dir: &Path) {
    let text = fs::read_to_string(path).expect("read schema");
    let cleaned: Vec<String> = text.lines().map(strip_flatsharp_metadata).collect();
    fs::write(staged_dir.join(path.file_name().unwrap()), cleaned.join("\n")).expect("stage schema");
}

fn strip_flatsharp_metadata(line: &str) -> String {
    if line.trim_start().starts_with("attribute \"fs_") {
        return String::new();
    }
    line.replace(" (fs_serializer)", "").replace("(fs_serializer)", "")
}
