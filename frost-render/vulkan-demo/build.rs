use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=midpoint.comp");
    println!("cargo:rerun-if-changed=flow.glsl");
    for (name, flow, confidence, swapped, static_tile_skip) in [
        ("midpoint", false, false, false, false),
        ("flow", true, false, false, false),
        ("midpoint-confidence", false, true, false, false),
        ("flow-confidence", true, true, false, false),
        ("midpoint-swapped", false, false, true, false),
        ("flow-swapped", true, false, true, false),
        ("midpoint-confidence-swapped", false, true, true, false),
        ("flow-confidence-swapped", true, true, true, false),
        // Compile/validate only; no runtime pipeline selects these SPIR-Vs.
        ("midpoint-static-tile", false, false, false, true),
        ("midpoint-static-tile-confidence", false, true, false, true),
        ("midpoint-static-tile-swapped", false, false, true, true),
        ("midpoint-static-tile-confidence-swapped", false, true, true, true),
    ] {
        let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(format!("{name}.spv"));
        let mut compiler = Command::new("glslc");
        if static_tile_skip {
            compiler.arg("-DSTATIC_TILE_SKIP");
        }
        if flow {
            compiler.arg("-DFLOW");
        }
        if confidence {
            compiler.arg("-DCONFIDENCE");
        }
        if swapped {
            compiler.arg("-DSWAP_SOURCES");
        }
        assert!(compiler
            .args(["--target-env=vulkan1.1", "midpoint.comp", "-o"])
            .arg(&out)
            .status()
            .expect("glslc")
            .success());
        assert!(Command::new("spirv-val")
            .args(["--target-env", "vulkan1.1"])
            .arg(out)
            .status()
            .expect("spirv-val")
            .success());
    }
    if env::var_os("CARGO_FEATURE_NATIVE_PAIR_EXPERIMENTAL").is_some() {
        println!("cargo:rerun-if-changed=native-warp.comp");
        for (name, source, define) in [
            ("native-field", "midpoint.comp", Some("-DNATIVE_FIELD")),
            ("native-warp", "native-warp.comp", None),
        ] {
            let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(format!("{name}.spv"));
            let mut compiler = Command::new("glslc");
            if let Some(define) = define { compiler.arg(define); }
            assert!(compiler.args(["--target-env=vulkan1.1", source, "-o"])
                .arg(&out).status().expect("glslc native pair").success());
            assert!(Command::new("spirv-val").args(["--target-env", "vulkan1.1"])
                .arg(out).status().expect("spirv-val native pair").success());
        }
    }
}
