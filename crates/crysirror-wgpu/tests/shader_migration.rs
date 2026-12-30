// SPDX-License-Identifier: MPL-2.0
//! Keep the complete fullscreen post stack valid across backend/compiler upgrades.
#[test]
fn fullscreen_post_shaders_validate_with_current_naga() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../crysirror-shaders/wgsl");
    let fullscreen = std::fs::read_to_string(root.join("fullscreen.wgsl")).unwrap();
    for name in ["ssao", "taa", "ssr", "brdf", "prefilter", "tonemap", "bloom"] {
        let source = format!("{fullscreen}\n{}", std::fs::read_to_string(root.join(format!("{name}.wgsl"))).unwrap());
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(&source)));
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
            .validate(&module)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
    }
}

#[test]
fn destination_reading_rgb_table_shader_validates_without_a_gpu() {
    let source = include_str!("../../crysirror-shaders/wgsl/quad.wgsl");
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("quad: {}", error.emit_to_string(source)));
    naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
        .validate(&module)
        .unwrap_or_else(|error| panic!("quad: {error:?}"));
}

#[test]
fn qlie_2d_wgsl_shaders_validate_and_satisfy_strict_wgsl_rules() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../crysirror-shaders/wgsl");
    for name in [
        "composite.wgsl",
        "wipe.wgsl",
        "quad_v2.wgsl",
        "present.wgsl",
        "mesh.wgsl",
        "ordered_dither.wgsl",
    ] {
        let source = std::fs::read_to_string(root.join(name)).unwrap();
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|error| panic!("{name}: {}", error.emit_to_string(&source)));
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
            .validate(&module)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        if name == "quad_v2.wgsl" {
            // Also validate the WebGL2 texture-LUT filter substitution variant.
            let lib_rs = std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"),
            )
            .unwrap();
            let marker = "const FILTER_LUT_DECL: &str = \"\\\n";
            let start = lib_rs.find(marker).expect("FILTER_LUT_DECL start") + marker.len();
            let end = lib_rs[start..].find("\";").expect("FILTER_LUT_DECL end") + start;
            let lut_decl = &lib_rs[start..end];
            let lut_source = source
                .replace(
                    "@group(1) @binding(0) var<storage, read> filters: array<LayerFilter>;",
                    lut_decl,
                )
                .replace("filters[in.filter_index]", "load_filter(in.filter_index)");
            let lut_module = naga::front::wgsl::parse_str(&lut_source)
                .unwrap_or_else(|error| panic!("quad_v2 (lut): {}", error.emit_to_string(&lut_source)));
            naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
                .validate(&lut_module)
                .unwrap_or_else(|error| panic!("quad_v2 (lut): {error:?}"));
        }
        if name == "wipe.wgsl" {
            // Single-mip wipe textures must use explicit-LOD sampling so Tint
            // WGSL uniformity analysis (§15.3) never rejects non-uniform branches.
            assert!(
                !source.contains("textureSample("),
                "wipe.wgsl must use textureSampleLevel(..., 0.0) instead of textureSample(...)",
            );
        }
        if name == "composite.wgsl" {
            // W3C WGSL §8.19 forbids mixing '*' and '>>'/'<<' without parentheses.
            for (idx, line) in source.lines().enumerate() {
                if line.contains(">>") || line.contains("<<") {
                    assert!(
                        !line.contains("* opa >>")
                            && !line.contains("* alpha >>")
                            && !line.contains("* o >>"),
                        "composite.wgsl:{} mixes '*' and '>>' without parentheses: {}",
                        idx + 1,
                        line.trim(),
                    );
                }
            }
        }
    }
    let comp_filter = std::fs::read_to_string(root.join("composite_filter.wgsl")).unwrap();
    for fmt in ["rgba32float", "rgba16float", "rgba8unorm"] {
        let source = comp_filter.replace("__OUTPUT_FORMAT__", fmt);
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|error| panic!("composite_filter ({fmt}): {}", error.emit_to_string(&source)));
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
            .validate(&module)
            .unwrap_or_else(|error| panic!("composite_filter ({fmt}): {error:?}"));
    }
}
