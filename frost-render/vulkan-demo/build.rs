use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=midpoint.comp");
    println!("cargo:rerun-if-changed=flow.glsl");
    for (name, flow, confidence, swapped) in [
        ("midpoint", false, false, false),
        ("flow", true, false, false),
        ("midpoint-confidence", false, true, false),
        ("flow-confidence", true, true, false),
        ("midpoint-swapped", false, false, true),
        ("flow-swapped", true, false, true),
        ("midpoint-confidence-swapped", false, true, true),
        ("flow-confidence-swapped", true, true, true),
    ] {
        let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(format!("{name}.spv"));
        let mut compiler = Command::new("glslc");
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
}
