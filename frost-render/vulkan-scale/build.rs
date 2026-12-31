use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    println!("cargo:rerun-if-changed=third_party/fsr1/ffx_a.h");
    println!("cargo:rerun-if-changed=third_party/fsr1/ffx_fsr1.h");
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    prepare_nis(&dir);
    for name in ["scale", "fsr1", "fsr1_packed", "nis"] {
        let shader = format!("{name}.comp");
        println!("cargo:rerun-if-changed={shader}");
        let out = dir.join(format!("{name}.spv"));
        assert!(Command::new("glslc")
            .args(["--target-env=vulkan1.2", "-O", "-I"])
            .arg(&dir)
            .args([&shader, "-o"])
            .arg(&out)
            .status()
            .expect("glslc required")
            .success());
        assert!(Command::new("spirv-val")
            .args(["--target-env", "vulkan1.2"])
            .arg(&out)
            .status()
            .expect("spirv-val required")
            .success());
    }
}

// Adapt ONLY resource access macros of the verbatim MIT NIS source, retaining
// the entire upstream scaler and its copyright notice in generated GLSL.
fn prepare_nis(dir: &Path) {
    let source_path = "third_party/nis/NIS_Scaler.h";
    let config_path = "third_party/nis/NIS_Config.h";
    println!("cargo:rerun-if-changed={source_path}");
    println!("cargo:rerun-if-changed={config_path}");
    let mut source = fs::read_to_string(source_path).expect("vendored MIT NIS shader required");
    for (old, new) in [
        (
            "#define NVTEX_LOAD(x, pos) texelFetch(sampler2D(x, samplerLinearClamp), pos, 0)",
            "#define NVTEX_LOAD(x, pos) frost_coeff(x, pos)",
        ),
        (
            "#define NVTEX_SAMPLE(x, sampler, pos) textureLod(sampler2D(x, sampler), pos, 0)",
            "#define NVTEX_SAMPLE(x, sampler, pos) frost_sample(pos)",
        ),
        (
            "#define NVTEX_STORE(x, pos, v) imageStore(x, NVI2(pos), v)",
            "#define NVTEX_STORE(x, pos, v) frost_store(ivec2(pos), v)",
        ),
    ] {
        assert_eq!(
            source.matches(old).count(),
            1,
            "unexpected pinned NIS shader resource API"
        );
        source = source.replace(old, new);
    }
    fs::write(dir.join("nis_ssbo.h"), source).expect("write generated NIS GLSL");
    let config = fs::read_to_string(config_path).expect("vendored MIT NIS coefficients required");
    // Parse exactly two 64*8 FP32 tables. No approximations or recomputed
    // coefficients: the official decimal literals are parsed as f32.
    let mut values = Vec::with_capacity(1024);
    for name in ["coef_scale", "coef_usm"] {
        let marker = format!("constexpr float {name}[kPhaseCount][kFilterSize] = {{");
        let body = config
            .split_once(&marker)
            .expect("pinned coefficient table")
            .1
            .split_once("};")
            .expect("coefficient table terminator")
            .0;
        let table: Vec<f32> = body
            .split(|c: char| c.is_whitespace() || matches!(c, '{' | '}' | ','))
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.strip_suffix('f')
                    .expect("f32 coefficient")
                    .parse()
                    .expect("coefficient literal")
            })
            .collect();
        assert_eq!(table.len(), 512);
        assert!(table.iter().all(|v| v.is_finite()));
        values.extend(table);
    }
    assert_eq!(values.len(), 1024);
    let code=format!("// Derived verbatim from MIT NVIDIA NIS_Config.h. See third_party/nis/licence.txt.\npub const COEFFICIENTS:[f32;1024]={values:?};\n");
    fs::write(dir.join("nis_coefficients.rs"), code)
        .expect("write exact FP32 NIS coefficient constants");
}
