//! Generates the Rust side of the IPC protocol from the FlatBuffers schemas that the C#
//! plugin also compiles (with FlatSharp). The schemas are the single source of truth.
//!
//! The schemas are upstream Browsingway's, unchanged apart from additions, so two things planus
//! does not support are adapted in a staged copy first (line numbers are preserved, so planus
//! error messages still point at the right lines):
//! - FlatSharp's user attributes (`attribute "fs_serializer";` and the `(fs_serializer)` table
//!   metadata) are blanked out;
//! - `bit_flags` enums become their underlying integer type in fields: planus cannot decode a
//!   combination of flags as an enum value. The wire format is the same.

use std::collections::HashMap;
use std::path::PathBuf;
use std::{env, fs};

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let schema_dir = manifest_dir.join("../../Browsingway.Common/FlatBuffers");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let staged_dir = out_dir.join("fbs");
    fs::create_dir_all(&staged_dir).expect("create staging dir");

    println!("cargo:rerun-if-changed={}", schema_dir.display());
    let schemas: Vec<(PathBuf, String)> = fs::read_dir(&schema_dir)
        .expect("Browsingway.Common/FlatBuffers not found")
        .map(|entry| entry.expect("read schema dir").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "fbs"))
        .map(|path| {
            println!("cargo:rerun-if-changed={}", path.display());
            let text = fs::read_to_string(&path).expect("read schema");
            (path, text)
        })
        .collect();
    let flags: HashMap<String, String> = schemas.iter().flat_map(|(_, text)| bit_flags_enums(text)).collect();
    for (path, text) in &schemas {
        let staged: Vec<String> = text.lines().map(|line| retype_flags(&strip_flatsharp_metadata(line), &flags)).collect();
        fs::write(staged_dir.join(path.file_name().unwrap()), staged.join("\n")).expect("stage schema");
    }

    let roots = [staged_dir.join("Rpc.fbs"), staged_dir.join("RenderParams.fbs")];
    let declarations = planus_translation::translate_files(&roots)
        .expect("invalid FlatBuffers schema (planus printed the errors above)");
    let code = planus_codegen::generate_rust(&declarations, false).expect("planus codegen");
    fs::write(out_dir.join("ipc_generated.rs"), code).expect("write generated code");
}

fn strip_flatsharp_metadata(line: &str) -> String {
    if line.trim_start().starts_with("attribute \"fs_") {
        return String::new();
    }
    line.replace(" (fs_serializer)", "").replace("(fs_serializer)", "")
}

/// `enum Name : type (bit_flags)` declarations: name -> underlying integer type.
fn bit_flags_enums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("enum ")?.strip_suffix("(bit_flags)")?.split_once(':'))
        .map(|(name, int)| (name.trim().to_owned(), int.trim().to_owned()))
        .collect()
}

/// Drops `(bit_flags)` and gives fields of such enums their integer type.
fn retype_flags(line: &str, flags: &HashMap<String, String>) -> String {
    let line = line.replace(" (bit_flags)", "");
    if line.trim_start().starts_with("//") || line.trim_start().starts_with("enum ") {
        return line;
    }
    let Some((field, rest)) = line.split_once(':') else { return line };
    let type_end = rest.find([';', '=', '(']).unwrap_or(rest.len());
    match flags.get(rest[..type_end].trim()) {
        Some(int) => format!("{field}: {int}{}", &rest[type_end..]),
        None => line,
    }
}
