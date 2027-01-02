/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust WebGL 1 (ESSL 100) and WebGL 2 (ESSL 300 es) GLSL validator and
//! translator powered by `naga` (`glsl-in` + `glsl-out`).
//!
//! `naga::front::glsl` targets Vulkan-style GLSL 440/450/460 core with explicit
//! `layout(location = ...)` / `layout(set = ..., binding = ...)` qualifiers and
//! separate `texture*` + `sampler` objects. This module bridges WebGL shaders to
//! Naga in three steps:
//!
//! 1. **Preprocess** WebGL 1 / WebGL 2 source into Vulkan-style GLSL 450 core:
//!    - Validates `#version` (`100` / implicit for WebGL 1, `100` / `300 es` for WebGL 2)
//!      and WebGL `#extension` directives (`GL_OES_standard_derivatives`,
//!      `GL_EXT_shader_texture_lod`, `GL_EXT_frag_depth`, `GL_EXT_draw_buffers`).
//!    - Rewrites ESSL 100 `attribute` / `varying`, `gl_FragColor` / `gl_FragData`,
//!      `gl_FragDepthEXT`, `texture2D*` / `textureCube*`, and WebGL 2
//!      `gl_VertexID` / `gl_InstanceID` built-ins.
//!    - Assigns non-colliding `layout(location = N)` to interface `in`/`out`
//!      declarations and `layout(set = 0, binding = B)` to uniforms/UBOs,
//!      splitting combined `sampler*` uniforms into `texture*` + `sampler`.
//! 2. **Parse, validate, and emit** via `naga::front::glsl::Frontend`,
//!    `naga::valid::Validator`, and `naga::back::glsl::Writer` targeting the
//!    context's desktop OpenGL Core (3.30 / 4.10 / ...) or OpenGL ES (3.00+)
//!    GLSL version, with `WriterFlags::empty()` (preserving OpenGL NDC) and
//!    restricted index/buffer bounds checking.
//! 3. **Postprocess** Naga's emitted GLSL to unwrap synthetic default-block UBOs
//!    back into plain `uniform` declarations and restore `_u`-prefixed symbol
//!    names matching `components/webgl/webgl_thread.rs`'s ANGLE naming contract.

use std::borrow::Cow;
use std::fmt::Write as _;

use naga::back::glsl as glsl_back;
use naga::front::glsl as glsl_front;
use naga::proc::{BoundsCheckPolicies, BoundsCheckPolicy};
use naga::valid::{Capabilities, ValidationFlags, Validator};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_canvas_traits::webgl::{GlType, WebGLSLVersion, WebGLVersion};

/// Prefix expected by `components/webgl/webgl_thread.rs` (`ANGLE_NAME_PREFIX`)
/// when looking up uniforms, attributes, struct fields, uniform blocks, and
/// fragment outputs in compiled GLSL.
const SERVO_GLSL_NAME_PREFIX: &str = "_u";

/// Maximum explicit `layout(location = N)` or interface array length accepted
/// from untrusted WebGL shaders before Naga runs, preventing OOM / integer overflow.
const MAX_INTERFACE_LOCATION: u32 = 256;
const MAX_INTERFACE_ARRAY_LEN: u32 = 256;
const MAX_BINDING_SLOT: u32 = 1024;
const MAX_PP_CONDITION_DEPTH: usize = 64;
const MAX_PP_EXPANSION_DEPTH: usize = 64;
const MAX_PP_TOKEN_BUDGET: usize = 2_000_000;

/// Synthetic struct/uniform names used to bridge WebGL's built-in `gl_DepthRange`
/// through Naga's Vulkan GLSL frontend before restoring `gl_DepthRange` in output.
const DEPTH_RANGE_STRUCT_NAME: &str = "_timpim_DepthRangeParameters";
const DEPTH_RANGE_UNIFORM_NAME: &str = "_timpim_gl_DepthRange";

/// Internal uniform emitted by Naga's GLSL backend when `BuiltIn::InstanceIndex`
/// is lowered without `WriterFlags::DRAW_PARAMETERS`. WebGL 2's `gl_InstanceID`
/// is always 0-based, so postprocessing substitutes `0u` and drops this uniform.
const NAGA_FIRST_INSTANCE_UNIFORM: &str = "naga_vs_first_instance";

/// GLSL 450 polyfill helper names injected when targeting desktop OpenGL Core
/// versions that lack native `packHalf2x16`/`unpackHalf2x16`/`packSnorm2x16` (< 4.20)
/// or `packUnorm2x16` (< 4.00), such as macOS OpenGL 4.1 Core.
const POLYFILL_PACK_HALF_2X16: &str = "_naga_polyfill_packHalf2x16";
const POLYFILL_UNPACK_HALF_2X16: &str = "_naga_polyfill_unpackHalf2x16";
const POLYFILL_PACK_SNORM_2X16: &str = "_naga_polyfill_packSnorm2x16";
const POLYFILL_PACK_UNORM_2X16: &str = "_naga_polyfill_packUnorm2x16";

/// WebGL extension enablement and resource limits relevant to shader validation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct WebGLExtensionFlags {
    pub(crate) oes_standard_derivatives: bool,
    pub(crate) ext_shader_texture_lod: bool,
    pub(crate) ext_frag_depth: bool,
    pub(crate) max_draw_buffers: u32,
}

/// Successful shader validation and translation output.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TranslationOutput {
    pub(crate) translated_source: String,
    pub(crate) info_log: String,
}

/// Selects the target `naga::back::glsl::Version` for the active GL context.
pub(crate) fn select_target_version(
    api_type: GlType,
    glsl_version: WebGLSLVersion,
) -> glsl_back::Version {
    match api_type {
        GlType::Gles => {
            let es_version = match (glsl_version.major, glsl_version.minor) {
                (3, 20) | (3, 2) => 320,
                (3, 10) | (3, 1) => 310,
                _ => 300,
            };
            glsl_back::Version::Embedded {
                version: es_version,
                is_webgl: false,
            }
        },
        GlType::Gl => {
            let desktop_version = match (glsl_version.major, glsl_version.minor) {
                // GLSL `core` profile starts at 1.50; never emit invalid `#version 140 core`.
                (1, 30) | (1, 40) | (1, 50) => 150,
                (3, 30) => 330,
                (4, 0) => 400,
                (4, 10) => 410,
                (4, 20) => 420,
                (4, 30) => 430,
                (4, 40) => 440,
                (4, 50) => 450,
                (4, minor) if minor >= 60 => 460,
                (major, _) if major > 4 => 460,
                (3, _) => 330,
                // Fallback when context GLSL version is uninitialized (e.g. 0.0 in unit tests).
                _ => 330,
            };
            glsl_back::Version::Desktop(desktop_version)
        },
    }
}

#[cold]
#[inline(never)]
fn format_unsupported_shader_type(other: u32) -> String {
    format!("ERROR: Unsupported WebGL shader type: 0x{other:X}\n")
}

#[cold]
#[inline(never)]
fn format_parse_error(errors: glsl_front::ParseErrors, source: &str) -> String {
    format!(
        "ERROR: GLSL parse failed:\n{}",
        errors.emit_to_string(source)
    )
}

#[cold]
#[inline(never)]
fn format_validation_error(
    error: naga::WithSpan<naga::valid::ValidationError>,
    source: &str,
) -> String {
    format!(
        "ERROR: GLSL validation failed:\n{}",
        error.emit_to_string_with_path(source, "glsl")
    )
}

#[cold]
#[inline(never)]
fn format_writer_error(label: &str, error: glsl_back::Error) -> String {
    format!("ERROR: {label}: {error}\n")
}

/// Validates and translates a WebGL 1 or WebGL 2 GLSL shader into target desktop
/// OpenGL Core or OpenGL ES GLSL using `naga`.
///
/// Returns `Ok(TranslationOutput)` on success, or `Err(info_log)` containing a
/// human-readable diagnostic log suitable for `glGetShaderInfoLog`.
pub(crate) fn translate_shader(
    source: &str,
    shader_type: u32,
    api_type: GlType,
    webgl_version: WebGLVersion,
    glsl_version: WebGLSLVersion,
    extensions: WebGLExtensionFlags,
) -> Result<TranslationOutput, String> {
    let stage = match shader_type {
        glow::VERTEX_SHADER => naga::ShaderStage::Vertex,
        glow::FRAGMENT_SHADER => naga::ShaderStage::Fragment,
        other => return Err(format_unsupported_shader_type(other)),
    };

    let target_version = select_target_version(api_type, glsl_version);
    let preprocessed =
        preprocess_webgl_glsl(source, stage, webgl_version, extensions, target_version)?;

    let mut frontend = glsl_front::Frontend::default();
    let parse_options = glsl_front::Options::from(stage);
    let mut module = frontend
        .parse(&parse_options, &preprocessed.source)
        .map_err(|errors| format_parse_error(errors, &preprocessed.source))?;

    // WebGL (GLSL ES 1.00 / 3.00) permits derivatives and texture sampling inside
    // non-uniform control flow and allows scalar/vec2 default-block uniform arrays
    // without std140 16-byte stride padding, so we omit CONTROL_FLOW_UNIFORMITY
    // and STRUCT_LAYOUTS while retaining full type, expression, block, constant,
    // stage, and binding validation.
    let validation_flags = ValidationFlags::EXPRESSIONS
        | ValidationFlags::BLOCKS
        | ValidationFlags::CONSTANTS
        | ValidationFlags::BINDINGS;
    let mut validator = Validator::new(validation_flags, Capabilities::empty());
    let module_info = validator
        .validate(&module)
        .map_err(|error| format_validation_error(*error, &preprocessed.source))?;

    // Replace user struct / UBO member names with collision-free sentinels so
    // Naga's `Namer` preserves them verbatim (even for digit-ending names like
    // `light0` or desktop GLSL keywords) and postprocessing restores exact
    // `_u<member>` names expected by `webgl_thread.rs::to_name_in_compiled_shader`.
    let struct_member_info =
        prefix_user_struct_members(&mut module, &preprocessed.source, &preprocessed.symbols);

    let writer_options = glsl_back::Options {
        version: target_version,
        // Both WebGL and desktop OpenGL use OpenGL NDC (Y-up, Z in [-1, 1]);
        // do NOT set ADJUST_COORDINATE_SPACE (which is for Vulkan/WGSL NDC).
        writer_flags: glsl_back::WriterFlags::empty(),
        binding_map: Default::default(),
        zero_initialize_workgroup_memory: true,
    };
    let pipeline_options = glsl_back::PipelineOptions {
        shader_stage: stage,
        entry_point: String::from("main"),
        multiview: None,
    };
    let bounds_check_policies = BoundsCheckPolicies {
        index: BoundsCheckPolicy::Restrict,
        buffer: BoundsCheckPolicy::Restrict,
        // Image load bounds checks query `textureQueryLevels`/`textureSamples`,
        // which emit `#extension GL_ARB_texture_query_levels : require` on desktop
        // GL < 4.30 (unsupported on macOS OpenGL 4.1 Core) and are unavailable on ES.
        image_load: match target_version {
            glsl_back::Version::Desktop(v) if v >= 430 => BoundsCheckPolicy::Restrict,
            _ => BoundsCheckPolicy::Unchecked,
        },
        binding_array: BoundsCheckPolicy::Unchecked,
    };

    let mut raw_glsl = String::with_capacity(preprocessed.source.len());
    {
        let mut writer = glsl_back::Writer::new(
            &mut raw_glsl,
            &module,
            &module_info,
            &writer_options,
            &pipeline_options,
            bounds_check_policies,
        )
        .map_err(|error| format_writer_error("GLSL writer setup failed", error))?;
        writer
            .write()
            .map_err(|error| format_writer_error("GLSL code generation failed", error))?;
    }

    let translated_source =
        postprocess_naga_glsl(&raw_glsl, stage, &preprocessed.symbols, &struct_member_info);

    Ok(TranslationOutput {
        translated_source,
        info_log: String::new(),
    })
}

#[derive(Clone, Debug)]
struct RestoredBoolMember {
    spec: BoolUniformSpec,
    is_array: bool,
    target_name: String,
}

#[derive(Default)]
struct StructMemberPrefixInfo {
    renames: FxHashMap<String, String>,
    restored_bool_members: FxHashMap<String, RestoredBoolMember>,
}

/// Picks a per-shader prefix that appears nowhere in `source` or `module.types`,
/// guaranteeing sentinels can never collide with hostile user identifiers.
fn choose_unique_prefix_for_module(source: &str, module: &naga::Module, base: &str) -> String {
    let mut salt = 0u64;
    loop {
        let candidate = if salt == 0 {
            base.to_string()
        } else {
            format!("{base}{salt}_")
        };
        let in_source = source.contains(&candidate);
        let in_module = !in_source
            && module.types.iter().any(|(_, ty)| {
                ty.name.as_deref().is_some_and(|n| n.contains(&candidate))
                    || match &ty.inner {
                        naga::TypeInner::Struct { members, .. } => members
                            .iter()
                            .any(|m| m.name.as_deref().is_some_and(|n| n.contains(&candidate))),
                        _ => false,
                    }
            });
        if !in_source && !in_module {
            return candidate;
        }
        salt = salt.wrapping_add(1);
    }
}

/// Replaces member names of user-defined `struct` types (including anonymous
/// structs and WebGL 2 UBO block types) in `module.types` with unique,
/// non-colliding sentinels that Naga's `Namer` preserves verbatim, returning
/// sentinel -> `_u<orig_member_name>` mappings and restored bool field metadata.
fn prefix_user_struct_members(
    module: &mut naga::Module,
    source: &str,
    symbols: &SymbolTable,
) -> StructMemberPrefixInfo {
    let predeclared: FxHashSet<naga::Handle<naga::Type>> = module
        .special_types
        .predeclared_types
        .values()
        .copied()
        .collect();
    let sentinel_prefix = choose_unique_prefix_for_module(source, module, "_naga_sm_");
    let mut info = StructMemberPrefixInfo::default();

    let target_handles: Vec<naga::Handle<naga::Type>> = module
        .types
        .iter()
        .filter_map(|(handle, ty)| {
            if predeclared.contains(&handle) {
                return None;
            }
            if ty.name.as_deref() == Some(DEPTH_RANGE_STRUCT_NAME) {
                return None;
            }
            let naga::TypeInner::Struct { ref members, .. } = ty.inner else {
                return None;
            };
            // Skip synthetic entry-point I/O structs whose members carry bindings.
            if members.iter().any(|m| m.binding.is_some()) {
                return None;
            }
            Some(handle)
        })
        .collect();

    for handle in target_handles {
        let (ty_name, orig_members, span) = {
            let ty = &module.types[handle];
            let naga::TypeInner::Struct { ref members, span } = ty.inner else {
                continue;
            };
            (ty.name.clone(), members.clone(), span)
        };
        let struct_bool_fields = ty_name
            .as_deref()
            .and_then(|n| symbols.restore_bool_structs.get(n));

        for retry in 0u32..64 {
            let mut updated_members = Vec::with_capacity(orig_members.len());
            let mut pending_renames = Vec::new();
            let mut pending_bools = Vec::new();
            let mut changed = false;

            for (member_idx, member) in orig_members.iter().enumerate() {
                let mut next = member.clone();
                if let Some(raw_member_name) = member.name.as_deref() {
                    let sentinel = if retry == 0 {
                        format!("{sentinel_prefix}{}_{member_idx}_m", handle.index())
                    } else {
                        format!(
                            "{sentinel_prefix}{}_{member_idx}_r{retry}_m",
                            handle.index()
                        )
                    };
                    let unmangled = unmangle_keyword(raw_member_name, &symbols.kw_mangle_prefix);
                    let target_name = format!("{SERVO_GLSL_NAME_PREFIX}{unmangled}");
                    pending_renames.push((sentinel.clone(), target_name.clone()));
                    if let Some(bool_entry) = struct_bool_fields
                        .and_then(|map| map.get(raw_member_name).or_else(|| map.get(unmangled)))
                    {
                        pending_bools.push((
                            sentinel.clone(),
                            RestoredBoolMember {
                                spec: bool_entry.spec,
                                is_array: bool_entry.is_array,
                                target_name,
                            },
                        ));
                    }
                    next.name = Some(sentinel);
                    changed = true;
                }
                updated_members.push(next);
            }

            if !changed {
                break;
            }

            let updated_ty = naga::Type {
                name: ty_name.clone(),
                inner: naga::TypeInner::Struct {
                    members: updated_members,
                    span,
                },
            };
            // Never panic `UniqueArena::replace` if an identical type already exists.
            if module.types.get(&updated_ty).is_none() {
                module.types.replace(handle, updated_ty);
                for (sentinel, target) in pending_renames {
                    info.renames.insert(sentinel, target);
                }
                for (sentinel, restored) in pending_bools {
                    info.restored_bool_members.insert(sentinel, restored);
                }
                break;
            }
        }
    }

    info
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShaderDialect {
    Essl100,
    Essl300Es,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    Whitespace,
    Comment,
    Directive,
    Ident,
    Number,
    Punct,
}

#[derive(Clone, Copy, Debug)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
}

impl Token {
    #[inline(always)]
    fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.start..self.end]
    }

    #[inline(always)]
    fn is_trivia(&self) -> bool {
        matches!(self.kind, TokenKind::Whitespace | TokenKind::Comment)
    }
}

#[derive(Clone, Copy, Debug)]
struct SamplerSpec {
    texture_type: &'static str,
    sampler_type: &'static str,
    constructor: &'static str,
}

fn sampler_spec(type_name: &str) -> Option<SamplerSpec> {
    let spec = match type_name {
        "sampler2D" => SamplerSpec {
            texture_type: "texture2D",
            sampler_type: "sampler",
            constructor: "sampler2D",
        },
        "samplerCube" => SamplerSpec {
            texture_type: "textureCube",
            sampler_type: "sampler",
            constructor: "samplerCube",
        },
        "sampler3D" => SamplerSpec {
            texture_type: "texture3D",
            sampler_type: "sampler",
            constructor: "sampler3D",
        },
        "sampler2DArray" => SamplerSpec {
            texture_type: "texture2DArray",
            sampler_type: "sampler",
            constructor: "sampler2DArray",
        },
        "isampler2D" => SamplerSpec {
            texture_type: "itexture2D",
            sampler_type: "sampler",
            constructor: "isampler2D",
        },
        "usampler2D" => SamplerSpec {
            texture_type: "utexture2D",
            sampler_type: "sampler",
            constructor: "usampler2D",
        },
        "isampler3D" => SamplerSpec {
            texture_type: "itexture3D",
            sampler_type: "sampler",
            constructor: "isampler3D",
        },
        "usampler3D" => SamplerSpec {
            texture_type: "utexture3D",
            sampler_type: "sampler",
            constructor: "usampler3D",
        },
        "isamplerCube" => SamplerSpec {
            texture_type: "itextureCube",
            sampler_type: "sampler",
            constructor: "isamplerCube",
        },
        "usamplerCube" => SamplerSpec {
            texture_type: "utextureCube",
            sampler_type: "sampler",
            constructor: "usamplerCube",
        },
        "isampler2DArray" => SamplerSpec {
            texture_type: "itexture2DArray",
            sampler_type: "sampler",
            constructor: "isampler2DArray",
        },
        "usampler2DArray" => SamplerSpec {
            texture_type: "utexture2DArray",
            sampler_type: "sampler",
            constructor: "usampler2DArray",
        },
        "sampler2DShadow" => SamplerSpec {
            texture_type: "texture2D",
            sampler_type: "samplerShadow",
            constructor: "sampler2DShadow",
        },
        "samplerCubeShadow" => SamplerSpec {
            texture_type: "textureCube",
            sampler_type: "samplerShadow",
            constructor: "samplerCubeShadow",
        },
        "sampler2DArrayShadow" => SamplerSpec {
            texture_type: "texture2DArray",
            sampler_type: "samplerShadow",
            constructor: "sampler2DArrayShadow",
        },
        _ => return None,
    };
    Some(spec)
}

#[derive(Clone, Copy, Debug)]
struct BoolUniformSpec {
    bool_type: &'static str,
    int_type: &'static str,
    zero_vec_type: Option<&'static str>,
}

fn bool_uniform_spec(type_name: &str) -> Option<BoolUniformSpec> {
    match type_name {
        "bool" => Some(BoolUniformSpec {
            bool_type: "bool",
            int_type: "int",
            zero_vec_type: None,
        }),
        "bvec2" => Some(BoolUniformSpec {
            bool_type: "bvec2",
            int_type: "ivec2",
            zero_vec_type: Some("ivec2"),
        }),
        "bvec3" => Some(BoolUniformSpec {
            bool_type: "bvec3",
            int_type: "ivec3",
            zero_vec_type: Some("ivec3"),
        }),
        "bvec4" => Some(BoolUniformSpec {
            bool_type: "bvec4",
            int_type: "ivec4",
            zero_vec_type: Some("ivec4"),
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct BoolUniformEntry {
    spec: BoolUniformSpec,
    is_array: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct ShaderEnabledExtensions {
    oes_standard_derivatives: bool,
    ext_shader_texture_lod: bool,
    ext_frag_depth: bool,
    ext_draw_buffers: bool,
}

#[derive(Clone, Debug)]
struct StructFieldInfo {
    name: String,
    type_name: String,
    bool_entry: Option<BoolUniformEntry>,
}

#[derive(Clone, Debug, Default)]
struct StructDefInfo {
    fields: Vec<StructFieldInfo>,
}

#[derive(Clone, Copy, Debug)]
struct MatrixIoSpec {
    cols: u32,
    col_vec_type: &'static str,
    mat_type: &'static str,
}

fn matrix_io_spec(type_name: &str) -> Option<MatrixIoSpec> {
    match type_name {
        "mat2" | "mat2x2" => Some(MatrixIoSpec {
            cols: 2,
            col_vec_type: "vec2",
            mat_type: "mat2",
        }),
        "mat2x3" => Some(MatrixIoSpec {
            cols: 2,
            col_vec_type: "vec3",
            mat_type: "mat2x3",
        }),
        "mat2x4" => Some(MatrixIoSpec {
            cols: 2,
            col_vec_type: "vec4",
            mat_type: "mat2x4",
        }),
        "mat3x2" => Some(MatrixIoSpec {
            cols: 3,
            col_vec_type: "vec2",
            mat_type: "mat3x2",
        }),
        "mat3" | "mat3x3" => Some(MatrixIoSpec {
            cols: 3,
            col_vec_type: "vec3",
            mat_type: "mat3",
        }),
        "mat3x4" => Some(MatrixIoSpec {
            cols: 3,
            col_vec_type: "vec4",
            mat_type: "mat3x4",
        }),
        "mat4x2" => Some(MatrixIoSpec {
            cols: 4,
            col_vec_type: "vec2",
            mat_type: "mat4x2",
        }),
        "mat4x3" => Some(MatrixIoSpec {
            cols: 4,
            col_vec_type: "vec3",
            mat_type: "mat4x3",
        }),
        "mat4" | "mat4x4" => Some(MatrixIoSpec {
            cols: 4,
            col_vec_type: "vec4",
            mat_type: "mat4",
        }),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct SamplerRef {
    tex: String,
    smp: String,
    ctor: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HelperSamplerSig {
    orig_param_count: usize,
    sampler_param_indices: Vec<usize>,
}

#[derive(Debug)]
struct MatrixIoVar {
    orig_name: String,
    mat_type: &'static str,
    cols: u32,
}

#[derive(Debug)]
struct LocationBinding {
    location: u32,
    orig_name: String,
    explicit_location: bool,
    array_len: u32,
    is_builtin_frag_output: bool,
}

#[derive(Debug)]
struct MatrixLocationBinding {
    base_location: u32,
    cols: u32,
    orig_name: String,
    mat_type: &'static str,
    explicit_location: bool,
}

#[derive(Debug)]
struct DefaultUniformBinding {
    set: u32,
    binding: u32,
    orig_name: String,
    bool_entry: Option<BoolUniformEntry>,
}

#[derive(Debug)]
struct SamplerBinding {
    tex_binding: u32,
    orig_name: String,
}

#[derive(Debug)]
struct UboBlockBinding {
    set: u32,
    binding: u32,
    block_name: String,
    instance_name: Option<String>,
    array_suffix: String,
    layout_prefix: String,
    member_matrix_layouts: FxHashMap<String, String>,
}

#[derive(Debug, Default)]
struct SymbolTable {
    inputs: Vec<LocationBinding>,
    outputs: Vec<LocationBinding>,
    matrix_inputs: Vec<MatrixLocationBinding>,
    matrix_outputs: Vec<MatrixLocationBinding>,
    default_uniforms: Vec<DefaultUniformBinding>,
    samplers: Vec<SamplerBinding>,
    ubo_blocks: Vec<UboBlockBinding>,
    depth_range_binding: Option<u32>,
    kw_mangle_prefix: String,
    restore_bool_structs: FxHashMap<String, FxHashMap<String, BoolUniformEntry>>,
}

struct PreprocessedShader {
    source: String,
    symbols: SymbolTable,
}

/// GLSL 450 keywords that are legal user identifiers in WebGL 1 (ESSL 100)
/// and WebGL 2 (ESSL 300 es) but rejected by Naga's GLSL 450 lexer.
fn is_glsl450_only_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "sample" | "buffer" | "shared" | "noperspective" | "restrict" | "readonly" | "writeonly"
    )
}

fn choose_unique_prefix_for_source(source: &str, base: &str) -> String {
    let mut salt = 0u64;
    loop {
        let candidate = if salt == 0 {
            base.to_string()
        } else {
            format!("{base}{salt}_")
        };
        if !source.contains(&candidate) {
            return candidate;
        }
        salt = salt.wrapping_add(1);
    }
}

fn unmangle_keyword<'a>(ident: &'a str, kw_prefix: &str) -> &'a str {
    if !kw_prefix.is_empty() {
        if let Some(rest) = ident.strip_prefix(kw_prefix) {
            if is_glsl450_only_keyword(rest) {
                return rest;
            }
        }
    }
    ident
}

/// Mangles GLSL 450-only keywords (`sample`, `buffer`, `shared`, `noperspective`,
/// `restrict`, `readonly`, `writeonly`) when used as identifiers in ESSL 100/300 es,
/// leaving `layout(...)` arguments (such as `layout(shared)`) untouched.
/// Returns `(normalized_source, prefix, tokens)` so callers reuse the token stream
/// without a second tokenization pass when no keywords needed mangling.
fn mangle_glsl450_only_keywords(source: &str) -> (Cow<'_, str>, String, Vec<Token>) {
    let tokens = tokenize(source);
    let has_any = tokens
        .iter()
        .any(|t| t.kind == TokenKind::Ident && is_glsl450_only_keyword(t.text(source)));
    if !has_any {
        return (Cow::Borrowed(source), String::new(), tokens);
    }

    let prefix = choose_unique_prefix_for_source(source, "_naga_kw_");
    let mut out = String::with_capacity(source.len() + 64);
    let mut idx = 0usize;
    let mut layout_paren_depth = 0usize;
    let mut expect_layout_lparen = false;

    while idx < tokens.len() {
        let tok = tokens[idx];
        let text = tok.text(source);
        if tok.is_trivia() || tok.kind == TokenKind::Directive {
            out.push_str(text);
            idx += 1;
            continue;
        }
        if expect_layout_lparen {
            expect_layout_lparen = false;
            if tok.kind == TokenKind::Punct && text == "(" {
                layout_paren_depth = 1;
                out.push_str(text);
                idx += 1;
                continue;
            }
        }
        if layout_paren_depth > 0 {
            if tok.kind == TokenKind::Punct {
                if text == "(" {
                    layout_paren_depth += 1;
                } else if text == ")" {
                    layout_paren_depth -= 1;
                }
            }
            out.push_str(text);
            idx += 1;
            continue;
        }
        if tok.kind == TokenKind::Ident {
            if text == "layout" {
                expect_layout_lparen = true;
                out.push_str(text);
                idx += 1;
                continue;
            }
            if is_glsl450_only_keyword(text) {
                out.push_str(&prefix);
                out.push_str(text);
                idx += 1;
                continue;
            }
        }
        out.push_str(text);
        idx += 1;
    }

    let mangled_tokens = tokenize(&out);
    (Cow::Owned(out), prefix, mangled_tokens)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PpToken<'src> {
    Ident(Cow<'src, str>),
    Number(Cow<'src, str>),
    Punct(Cow<'src, str>),
    Space,
    Newline,
}

#[derive(Clone, Debug)]
struct MacroDef<'src> {
    params: Option<Vec<&'src str>>,
    body: Vec<PpToken<'src>>,
}

struct CondFrame {
    parent_active: bool,
    branch_taken: bool,
    currently_active: bool,
    seen_else: bool,
}

/// Normalizes line endings, splices `\\\n` continuations, and strips `//` and
/// `/* ... */` comments while preserving directive line boundaries.
fn strip_comments_and_splice_lines(raw: &str) -> Cow<'_, str> {
    let lf: Cow<'_, str> = if raw.as_bytes().contains(&b'\r') {
        Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(raw)
    };
    // Translation phase 2: splice backslash-newline continuations only when present.
    let spliced: Cow<'_, str> = if lf.contains("\\\n") {
        let lf_bytes = lf.as_bytes();
        let mut s = String::with_capacity(lf.len());
        let mut i = 0usize;
        while i < lf_bytes.len() {
            if lf_bytes[i] == b'\\' && i + 1 < lf_bytes.len() && lf_bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            let ch_len = lf[i..].chars().next().map_or(1, char::len_utf8);
            s.push_str(&lf[i..i + ch_len]);
            i += ch_len;
        }
        Cow::Owned(s)
    } else {
        lf
    };

    if !spliced.contains("//") && !spliced.contains("/*") {
        return match spliced {
            Cow::Borrowed(s) => Cow::Borrowed(s),
            Cow::Owned(s) => Cow::Owned(s),
        };
    }

    // Translation phase 3: replace comments with spaces while keeping directives
    // at line starts and avoiding splitting a directive line on multi-line `/* */`.
    let bytes = spliced.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut idx = 0usize;
    let mut at_line_start = true;
    let mut in_directive_line = false;

    while idx < len {
        let b = bytes[idx];
        if b == b'/' && idx + 1 < len && bytes[idx + 1] == b'/' {
            idx += 2;
            while idx < len && bytes[idx] != b'\n' {
                idx += 1;
            }
            continue;
        }
        if b == b'/' && idx + 1 < len && bytes[idx + 1] == b'*' {
            idx += 2;
            let mut saw_newline = false;
            while idx < len {
                if bytes[idx] == b'\n' {
                    saw_newline = true;
                }
                if bytes[idx] == b'*' && idx + 1 < len && bytes[idx + 1] == b'/' {
                    idx += 2;
                    break;
                }
                idx += 1;
            }
            if saw_newline && !in_directive_line {
                out.push('\n');
                at_line_start = true;
            } else {
                out.push(' ');
            }
            continue;
        }
        if b == b'\n' {
            out.push('\n');
            at_line_start = true;
            in_directive_line = false;
            idx += 1;
            continue;
        }
        if at_line_start && (b == b' ' || b == b'\t' || b == b'\x0b' || b == b'\x0c') {
            out.push(b as char);
            idx += 1;
            continue;
        }
        if at_line_start && b == b'#' {
            in_directive_line = true;
            at_line_start = false;
            out.push('#');
            idx += 1;
            continue;
        }
        at_line_start = false;
        let ch_len = spliced[idx..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&spliced[idx..idx + ch_len]);
        idx += ch_len;
    }

    Cow::Owned(out)
}

/// Validates and strips the leading `#version` directive (if present) before
/// running conditional / macro preprocessing.
fn extract_version_directive<'a>(
    cleaned: &'a str,
    webgl_version: WebGLVersion,
) -> Result<(ShaderDialect, Cow<'a, str>), String> {
    let mut dialect = ShaderDialect::Essl100;
    let mut seen_non_empty = false;
    let mut version_line_range: Option<(usize, usize)> = None;
    let mut offset = 0usize;

    for raw_line in cleaned.split('\n') {
        let line_start = offset;
        let line_end = offset + raw_line.len();
        offset = line_end + 1;

        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(after_hash) = trimmed.strip_prefix('#') {
            let after_hash = after_hash.trim_start();
            let mut parts = after_hash.splitn(2, char::is_whitespace);
            let keyword = parts.next().unwrap_or("");
            let rest = parts.next().unwrap_or("").trim();
            if keyword == "version" {
                if seen_non_empty {
                    return Err(String::from(
                        "ERROR: #version directive must occur before any other tokens\n",
                    ));
                }
                let mut ver_parts = rest.split_whitespace();
                match (ver_parts.next(), ver_parts.next(), ver_parts.next()) {
                    (Some("100"), None, None) => {
                        dialect = ShaderDialect::Essl100;
                    },
                    (Some("300"), Some("es"), None) => {
                        if webgl_version == WebGLVersion::WebGL1 {
                            return Err(String::from(
                                "ERROR: #version 300 es is not supported in WebGL 1\n",
                            ));
                        }
                        dialect = ShaderDialect::Essl300Es;
                    },
                    _ => {
                        return Err(format!(
                            "ERROR: Unsupported WebGL GLSL version directive: {trimmed}\n"
                        ));
                    },
                }
                seen_non_empty = true;
                version_line_range = Some((line_start, line_end));
                continue;
            }
        }
        seen_non_empty = true;
    }

    let out = match version_line_range {
        None => Cow::Borrowed(cleaned),
        Some((start, end)) => {
            let mut stripped = String::with_capacity(cleaned.len() - (end - start));
            stripped.push_str(&cleaned[..start]);
            stripped.push_str(&cleaned[end..]);
            Cow::Owned(stripped)
        },
    };
    Ok((dialect, out))
}

fn lex_pp_tokens<'src>(text: &'src str) -> Vec<PpToken<'src>> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            tokens.push(PpToken::Newline);
            i += 1;
            continue;
        }
        if b == b' ' || b == b'\t' || b == b'\x0b' || b == b'\x0c' {
            while i < len && matches!(bytes[i], b' ' | b'\t' | b'\x0b' | b'\x0c') {
                i += 1;
            }
            tokens.push(PpToken::Space);
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(PpToken::Ident(Cow::Borrowed(&text[start..i])));
            continue;
        }
        if b.is_ascii_digit() || (b == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            i += 1;
            while i < len {
                let cur = bytes[i];
                if cur.is_ascii_alphanumeric() || cur == b'_' || cur == b'.' {
                    i += 1;
                } else if (cur == b'+' || cur == b'-')
                    && i > start
                    && matches!(bytes[i - 1], b'e' | b'E')
                {
                    i += 1;
                } else {
                    break;
                }
            }
            tokens.push(PpToken::Number(Cow::Borrowed(&text[start..i])));
            continue;
        }
        if i + 2 < len {
            let three = &text[i..i + 3];
            if matches!(three, "<<=" | ">>=") {
                tokens.push(PpToken::Punct(Cow::Borrowed(three)));
                i += 3;
                continue;
            }
        }
        if i + 1 < len && bytes[i].is_ascii() && bytes[i + 1].is_ascii() {
            let two = &text[i..i + 2];
            if matches!(
                two,
                "##" | "=="
                    | "!="
                    | "<="
                    | ">="
                    | "&&"
                    | "||"
                    | "^^"
                    | "<<"
                    | ">>"
                    | "++"
                    | "--"
                    | "+="
                    | "-="
                    | "*="
                    | "/="
                    | "%="
                    | "&="
                    | "|="
                    | "^="
            ) {
                tokens.push(PpToken::Punct(Cow::Borrowed(two)));
                i += 2;
                continue;
            }
        }
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        tokens.push(PpToken::Punct(Cow::Borrowed(&text[i..i + ch_len])));
        i += ch_len;
    }

    tokens
}

fn parse_macro_call_args<'src>(
    tokens: &[PpToken<'src>],
    lparen_idx: usize,
) -> Result<(Vec<Vec<PpToken<'src>>>, usize), String> {
    let mut args: Vec<Vec<PpToken<'src>>> = vec![Vec::new()];
    let mut depth = 1usize;
    let mut idx = lparen_idx + 1;

    while idx < tokens.len() {
        match &tokens[idx] {
            PpToken::Punct(p) if p.as_ref() == "(" => {
                depth += 1;
                if let Some(cur) = args.last_mut() {
                    cur.push(tokens[idx].clone());
                }
            },
            PpToken::Punct(p) if p.as_ref() == ")" => {
                depth -= 1;
                if depth == 0 {
                    return Ok((args, idx + 1));
                }
                if let Some(cur) = args.last_mut() {
                    cur.push(tokens[idx].clone());
                }
            },
            PpToken::Punct(p) if p.as_ref() == "," && depth == 1 => {
                args.push(Vec::new());
            },
            PpToken::Newline => {
                if let Some(cur) = args.last_mut() {
                    cur.push(PpToken::Space);
                }
            },
            other => {
                if let Some(cur) = args.last_mut() {
                    cur.push(other.clone());
                }
            },
        }
        idx += 1;
    }

    Err(String::from(
        "ERROR: Unterminated function-like macro invocation\n",
    ))
}

fn expand_function_like_macro<'src>(
    name: &'src str,
    params: &[&'src str],
    body: &[PpToken<'src>],
    raw_args: Vec<Vec<PpToken<'src>>>,
    macros: &FxHashMap<&'src str, MacroDef<'src>>,
    expanding: &mut FxHashSet<&'src str>,
    line_no: usize,
    depth: usize,
    budget: &mut usize,
) -> Result<Vec<PpToken<'src>>, String> {
    let effective_args: Vec<Vec<PpToken<'src>>> = if params.is_empty()
        && raw_args.len() == 1
        && raw_args[0]
            .iter()
            .all(|t| matches!(t, PpToken::Space | PpToken::Newline))
    {
        Vec::new()
    } else {
        raw_args
    };
    if effective_args.len() != params.len() {
        return Err(format!(
            "ERROR: Macro '{name}' expects {} argument(s), got {}\n",
            params.len(),
            effective_args.len()
        ));
    }

    let mut expanded_args: Vec<Vec<PpToken<'src>>> = Vec::with_capacity(effective_args.len());
    for arg in &effective_args {
        expanded_args.push(expand_pp_tokens(
            arg,
            macros,
            expanding,
            line_no,
            depth + 1,
            budget,
        )?);
    }

    let mut substituted = Vec::with_capacity(body.len());
    for tok in body {
        if let PpToken::Ident(id) = tok {
            if let Some(pos) = params.iter().position(|&p| p == id.as_ref()) {
                substituted.extend(expanded_args[pos].iter().cloned());
                continue;
            }
        }
        substituted.push(tok.clone());
    }

    expanding.insert(name);
    let expanded = expand_pp_tokens(&substituted, macros, expanding, line_no, depth + 1, budget);
    expanding.remove(name);
    expanded
}

fn expand_pp_tokens<'src>(
    input: &[PpToken<'src>],
    macros: &FxHashMap<&'src str, MacroDef<'src>>,
    expanding: &mut FxHashSet<&'src str>,
    line_no: usize,
    depth: usize,
    budget: &mut usize,
) -> Result<Vec<PpToken<'src>>, String> {
    if depth > MAX_PP_EXPANSION_DEPTH {
        return Err(String::from(
            "ERROR: Preprocessor macro recursion depth exceeded\n",
        ));
    }
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        if *budget == 0 {
            return Err(String::from(
                "ERROR: Preprocessor macro expansion limit exceeded\n",
            ));
        }
        match &input[i] {
            PpToken::Ident(name) => {
                if name.as_ref() == "__LINE__" {
                    *budget -= 1;
                    out.push(PpToken::Number(Cow::Owned(line_no.to_string())));
                    i += 1;
                    continue;
                }
                if name.as_ref() == "__FILE__" {
                    *budget -= 1;
                    out.push(PpToken::Number(Cow::Borrowed("0")));
                    i += 1;
                    continue;
                }
                if !expanding.contains(name.as_ref()) {
                    if let Some((&macro_key, def)) = macros.get_key_value(name.as_ref()) {
                        match &def.params {
                            None => {
                                expanding.insert(macro_key);
                                let mut expanded = expand_pp_tokens(
                                    &def.body,
                                    macros,
                                    expanding,
                                    line_no,
                                    depth + 1,
                                    budget,
                                )?;
                                expanding.remove(macro_key);

                                // Handle object-like macro expanding to a function-like
                                // macro name immediately followed by `(` in caller input.
                                let last_non_ws = expanded
                                    .iter()
                                    .rposition(|t| !matches!(t, PpToken::Space | PpToken::Newline));
                                if let Some(last_idx) = last_non_ws {
                                    if let PpToken::Ident(callee) = &expanded[last_idx] {
                                        if !expanding.contains(callee.as_ref()) {
                                            if let Some((
                                                &callee_key,
                                                MacroDef {
                                                    params: Some(callee_params),
                                                    body: callee_body,
                                                },
                                            )) = macros.get_key_value(callee.as_ref())
                                            {
                                                let mut lp = i + 1;
                                                while lp < input.len()
                                                    && matches!(
                                                        input[lp],
                                                        PpToken::Space | PpToken::Newline
                                                    )
                                                {
                                                    lp += 1;
                                                }
                                                if lp < input.len()
                                                    && matches!(
                                                        &input[lp],
                                                        PpToken::Punct(p) if p.as_ref() == "("
                                                    )
                                                {
                                                    let (raw_args, after_rparen) =
                                                        parse_macro_call_args(input, lp)?;
                                                    expanded.truncate(last_idx);
                                                    out.extend(expanded);
                                                    let call_expanded = expand_function_like_macro(
                                                        callee_key,
                                                        callee_params,
                                                        callee_body,
                                                        raw_args,
                                                        macros,
                                                        expanding,
                                                        line_no,
                                                        depth + 1,
                                                        budget,
                                                    )?;
                                                    out.extend(call_expanded);
                                                    i = after_rparen;
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }

                                out.extend(expanded);
                                i += 1;
                                continue;
                            },
                            Some(params) => {
                                let mut lp = i + 1;
                                while lp < input.len()
                                    && matches!(input[lp], PpToken::Space | PpToken::Newline)
                                {
                                    lp += 1;
                                }
                                if lp < input.len()
                                    && matches!(&input[lp], PpToken::Punct(p) if p.as_ref() == "(")
                                {
                                    let (raw_args, after_rparen) =
                                        parse_macro_call_args(input, lp)?;
                                    let expanded = expand_function_like_macro(
                                        macro_key,
                                        params,
                                        &def.body,
                                        raw_args,
                                        macros,
                                        expanding,
                                        line_no,
                                        depth + 1,
                                        budget,
                                    )?;
                                    out.extend(expanded);
                                    i = after_rparen;
                                    continue;
                                }
                            },
                        }
                    }
                }
                *budget -= 1;
                out.push(input[i].clone());
                i += 1;
            },
            _ => {
                *budget -= 1;
                out.push(input[i].clone());
                i += 1;
            },
        }
    }

    Ok(out)
}

fn needs_separator_space(prev: &str, next: &str) -> bool {
    let (Some(a), Some(b)) = (
        prev.as_bytes().last().copied(),
        next.as_bytes().first().copied(),
    ) else {
        return false;
    };
    let a_word = a.is_ascii_alphanumeric() || a == b'_';
    let b_word = b.is_ascii_alphanumeric() || b == b'_';
    if a_word && b_word {
        return true;
    }
    matches!(
        (a, b),
        (b'+', b'+' | b'=')
            | (b'-', b'-' | b'=')
            | (b'/', b'/' | b'*' | b'=')
            | (b'&', b'&' | b'=')
            | (b'|', b'|' | b'=')
            | (b'^', b'^' | b'=')
            | (b'<', b'<' | b'=')
            | (b'>', b'>' | b'=')
            | (b'=', b'=')
            | (b'!', b'=')
            | (b'*', b'=')
            | (b'%', b'=')
    )
}

fn serialize_pp_tokens(tokens: &[PpToken<'_>], out: &mut String) {
    let mut last_non_ws: Option<&str> = None;
    let mut separated = true;

    for tok in tokens {
        match tok {
            PpToken::Space => {
                if !separated {
                    out.push(' ');
                    separated = true;
                }
            },
            PpToken::Newline => {
                out.push('\n');
                separated = true;
                last_non_ws = None;
            },
            PpToken::Ident(s) | PpToken::Number(s) | PpToken::Punct(s) => {
                if !separated {
                    if let Some(prev) = last_non_ws {
                        if needs_separator_space(prev, s.as_ref()) {
                            out.push(' ');
                        }
                    }
                }
                out.push_str(s.as_ref());
                last_non_ws = Some(s.as_ref());
                separated = false;
            },
        }
    }
}

#[cold]
#[inline(never)]
fn parse_glsl_int_literal(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim_end_matches(['u', 'U']);
    if trimmed.is_empty() {
        return Err(format!("ERROR: Invalid integer literal '{raw}'\n"));
    }
    let val = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
            .map_err(|_| format!("ERROR: Invalid hex integer literal '{raw}'\n"))?
    } else if trimmed.starts_with('0') && trimmed.len() > 1 {
        u64::from_str_radix(&trimmed[1..], 8)
            .map_err(|_| format!("ERROR: Invalid octal integer literal '{raw}'\n"))?
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|_| format!("ERROR: Invalid decimal integer literal '{raw}'\n"))?
    };
    i64::try_from(val).map_err(|_| format!("ERROR: Integer literal '{raw}' out of range\n"))
}

struct ConstIntParser<'a, 'src> {
    tokens: &'a [PpToken<'src>],
    pos: usize,
}

impl<'a, 'src> ConstIntParser<'a, 'src> {
    fn new(tokens: &'a [PpToken<'src>]) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> Option<&'a PpToken<'src>> {
        self.tokens.get(self.pos)
    }

    fn eat_punct(&mut self, expected: &str) -> bool {
        if matches!(self.peek(), Some(PpToken::Punct(p)) if p.as_ref() == expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_expr(&mut self) -> Result<i64, String> {
        self.parse_ternary(true)
    }

    fn parse_ternary(&mut self, eval: bool) -> Result<i64, String> {
        let cond = self.parse_logical_or(eval)?;
        if self.eat_punct("?") {
            let then_val = self.parse_ternary(eval && cond != 0)?;
            if !self.eat_punct(":") {
                return Err(String::from(
                    "ERROR: Expected ':' in ternary constant expression\n",
                ));
            }
            let else_val = self.parse_ternary(eval && cond == 0)?;
            Ok(if cond != 0 { then_val } else { else_val })
        } else {
            Ok(cond)
        }
    }

    fn parse_logical_or(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_logical_and(eval)?;
        while self.eat_punct("||") {
            let rhs = self.parse_logical_and(eval && lhs == 0)?;
            lhs = i64::from(lhs != 0 || rhs != 0);
        }
        Ok(lhs)
    }

    fn parse_logical_and(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_bit_or(eval)?;
        while self.eat_punct("&&") {
            let rhs = self.parse_bit_or(eval && lhs != 0)?;
            lhs = i64::from(lhs != 0 && rhs != 0);
        }
        Ok(lhs)
    }

    fn parse_bit_or(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_bit_xor(eval)?;
        while self.eat_punct("|") {
            let rhs = self.parse_bit_xor(eval)?;
            lhs |= rhs;
        }
        Ok(lhs)
    }

    fn parse_bit_xor(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_bit_and(eval)?;
        while self.eat_punct("^") {
            let rhs = self.parse_bit_and(eval)?;
            lhs ^= rhs;
        }
        Ok(lhs)
    }

    fn parse_bit_and(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_equality(eval)?;
        while self.eat_punct("&") {
            let rhs = self.parse_equality(eval)?;
            lhs &= rhs;
        }
        Ok(lhs)
    }

    fn parse_equality(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_relational(eval)?;
        loop {
            if self.eat_punct("==") {
                let rhs = self.parse_relational(eval)?;
                lhs = i64::from(lhs == rhs);
            } else if self.eat_punct("!=") {
                let rhs = self.parse_relational(eval)?;
                lhs = i64::from(lhs != rhs);
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_relational(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_shift(eval)?;
        loop {
            if self.eat_punct("<=") {
                let rhs = self.parse_shift(eval)?;
                lhs = i64::from(lhs <= rhs);
            } else if self.eat_punct(">=") {
                let rhs = self.parse_shift(eval)?;
                lhs = i64::from(lhs >= rhs);
            } else if self.eat_punct("<") {
                let rhs = self.parse_shift(eval)?;
                lhs = i64::from(lhs < rhs);
            } else if self.eat_punct(">") {
                let rhs = self.parse_shift(eval)?;
                lhs = i64::from(lhs > rhs);
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_shift(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_additive(eval)?;
        loop {
            if self.eat_punct("<<") {
                let rhs = self.parse_additive(eval)?;
                if eval {
                    let shift = u32::try_from(rhs).unwrap_or(64);
                    lhs = if shift >= 64 {
                        0
                    } else {
                        lhs.wrapping_shl(shift)
                    };
                }
            } else if self.eat_punct(">>") {
                let rhs = self.parse_additive(eval)?;
                if eval {
                    let shift = u32::try_from(rhs).unwrap_or(64);
                    lhs = if shift >= 64 {
                        if lhs < 0 { -1 } else { 0 }
                    } else {
                        lhs.wrapping_shr(shift)
                    };
                }
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_additive(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_multiplicative(eval)?;
        loop {
            if self.eat_punct("+") {
                let rhs = self.parse_multiplicative(eval)?;
                if eval {
                    lhs = lhs.checked_add(rhs).ok_or_else(|| {
                        String::from("ERROR: Integer overflow in constant expression\n")
                    })?;
                }
            } else if self.eat_punct("-") {
                let rhs = self.parse_multiplicative(eval)?;
                if eval {
                    lhs = lhs.checked_sub(rhs).ok_or_else(|| {
                        String::from("ERROR: Integer overflow in constant expression\n")
                    })?;
                }
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_multiplicative(&mut self, eval: bool) -> Result<i64, String> {
        let mut lhs = self.parse_unary(eval)?;
        loop {
            if self.eat_punct("*") {
                let rhs = self.parse_unary(eval)?;
                if eval {
                    lhs = lhs.checked_mul(rhs).ok_or_else(|| {
                        String::from("ERROR: Integer overflow in constant expression\n")
                    })?;
                }
            } else if self.eat_punct("/") {
                let rhs = self.parse_unary(eval)?;
                if eval {
                    if rhs == 0 {
                        return Err(String::from(
                            "ERROR: Division by zero in constant expression\n",
                        ));
                    }
                    lhs = lhs.checked_div(rhs).ok_or_else(|| {
                        String::from("ERROR: Integer overflow in constant expression\n")
                    })?;
                }
            } else if self.eat_punct("%") {
                let rhs = self.parse_unary(eval)?;
                if eval {
                    if rhs == 0 {
                        return Err(String::from(
                            "ERROR: Modulo by zero in constant expression\n",
                        ));
                    }
                    lhs = lhs.checked_rem(rhs).ok_or_else(|| {
                        String::from("ERROR: Integer overflow in constant expression\n")
                    })?;
                }
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self, eval: bool) -> Result<i64, String> {
        if self.eat_punct("+") {
            return self.parse_unary(eval);
        }
        if self.eat_punct("-") {
            let v = self.parse_unary(eval)?;
            return if eval {
                v.checked_neg()
                    .ok_or_else(|| String::from("ERROR: Integer overflow in constant expression\n"))
            } else {
                Ok(0)
            };
        }
        if self.eat_punct("!") {
            let v = self.parse_unary(eval)?;
            return Ok(i64::from(v == 0));
        }
        if self.eat_punct("~") {
            let v = self.parse_unary(eval)?;
            return Ok(!v);
        }
        self.parse_primary(eval)
    }

    fn parse_primary(&mut self, eval: bool) -> Result<i64, String> {
        if self.eat_punct("(") {
            let v = self.parse_ternary(eval)?;
            if !self.eat_punct(")") {
                return Err(String::from(
                    "ERROR: Missing ')' in constant integer expression\n",
                ));
            }
            return Ok(v);
        }
        match self.peek() {
            Some(PpToken::Number(raw)) => {
                self.pos += 1;
                if eval {
                    parse_glsl_int_literal(raw)
                } else {
                    Ok(0)
                }
            },
            _ => Err(String::from("ERROR: Invalid constant integer expression\n")),
        }
    }
}

fn eval_pp_if_expr<'src>(
    raw_expr: &'src str,
    macros: &FxHashMap<&'src str, MacroDef<'src>>,
    expanding: &mut FxHashSet<&'src str>,
    line_no: usize,
    budget: &mut usize,
) -> Result<i64, String> {
    let raw_tokens = lex_pp_tokens(raw_expr);
    // Resolve `defined NAME` and `defined(NAME)` BEFORE macro expansion so
    // `#define FOO 0` still makes `defined(FOO)` evaluate to 1.
    let mut resolved = Vec::with_capacity(raw_tokens.len());
    let mut i = 0usize;
    while i < raw_tokens.len() {
        if matches!(&raw_tokens[i], PpToken::Ident(id) if id.as_ref() == "defined") {
            let mut cur = i + 1;
            while cur < raw_tokens.len()
                && matches!(raw_tokens[cur], PpToken::Space | PpToken::Newline)
            {
                cur += 1;
            }
            let (name, next_i) = if cur < raw_tokens.len()
                && matches!(&raw_tokens[cur], PpToken::Punct(p) if p.as_ref() == "(")
            {
                cur += 1;
                while cur < raw_tokens.len()
                    && matches!(raw_tokens[cur], PpToken::Space | PpToken::Newline)
                {
                    cur += 1;
                }
                let Some(PpToken::Ident(id)) = raw_tokens.get(cur) else {
                    return Err(String::from(
                        "ERROR: Expected identifier inside defined(...) in #if directive\n",
                    ));
                };
                cur += 1;
                while cur < raw_tokens.len()
                    && matches!(raw_tokens[cur], PpToken::Space | PpToken::Newline)
                {
                    cur += 1;
                }
                if !matches!(raw_tokens.get(cur), Some(PpToken::Punct(p)) if p.as_ref() == ")") {
                    return Err(String::from(
                        "ERROR: Expected ')' after defined(identifier) in #if directive\n",
                    ));
                }
                (id.as_ref(), cur + 1)
            } else if let Some(PpToken::Ident(id)) = raw_tokens.get(cur) {
                (id.as_ref(), cur + 1)
            } else {
                return Err(String::from(
                    "ERROR: Expected identifier after 'defined' in #if directive\n",
                ));
            };
            resolved.push(PpToken::Number(Cow::Borrowed(
                if macros.contains_key(name) { "1" } else { "0" },
            )));
            i = next_i;
            continue;
        }
        resolved.push(raw_tokens[i].clone());
        i += 1;
    }

    expanding.clear();
    let expanded = expand_pp_tokens(&resolved, macros, expanding, line_no, 0, budget)?;
    let mut eval_tokens = Vec::with_capacity(expanded.len());
    for tok in expanded {
        match tok {
            PpToken::Space | PpToken::Newline => {},
            // Undefined identifiers in GLSL `#if` expressions evaluate to 0.
            PpToken::Ident(_) => eval_tokens.push(PpToken::Number(Cow::Borrowed("0"))),
            other => eval_tokens.push(other),
        }
    }
    if eval_tokens.is_empty() {
        return Err(String::from("ERROR: Empty #if/#elif constant expression\n"));
    }
    let mut parser = ConstIntParser::new(&eval_tokens);
    let val = parser.parse_expr()?;
    if parser.pos != eval_tokens.len() {
        return Err(String::from(
            "ERROR: Trailing tokens in #if/#elif constant expression\n",
        ));
    }
    Ok(val)
}

/// Evaluates a GLSL constant integer expression (e.g. `2 * 4`, `NUM_LIGHTS + 1`)
/// using known top-level `const int`/`const uint` values.
/// Returns `Ok(Some(v))` when foldable, `Ok(None)` when non-constant / unknown ident,
/// or `Err(msg)` on literal/arithmetic overflow or division by zero.
fn eval_const_int_expr(
    tokens: &[Token],
    source: &str,
    const_ints: &FxHashMap<String, i64>,
) -> Result<Option<i64>, String> {
    let mut single_tok = None;
    let mut multiple = false;
    for &tok in tokens {
        if !tok.is_trivia() {
            if single_tok.is_some() {
                multiple = true;
                break;
            }
            single_tok = Some(tok);
        }
    }
    let Some(first_tok) = single_tok else {
        return Ok(None);
    };
    if !multiple {
        return match first_tok.kind {
            TokenKind::Number => {
                let raw = first_tok.text(source);
                if raw.contains('.')
                    || (!raw.starts_with("0x")
                        && !raw.starts_with("0X")
                        && (raw.contains('e') || raw.contains('E')))
                {
                    return Ok(None);
                }
                parse_glsl_int_literal(raw).map(Some)
            },
            TokenKind::Ident => Ok(const_ints.get(first_tok.text(source)).copied()),
            _ => Ok(None),
        };
    }

    let mut slice_str = String::with_capacity(tokens.len() * 4);
    for tok in tokens {
        if !tok.is_trivia() {
            slice_str.push_str(tok.text(source));
            slice_str.push(' ');
        }
    }
    // Re-lex slice using `lex_pp_tokens` so multi-char operators (`<<`, `>=`, etc.)
    // stay intact even though `tokenize` splits single punct characters.
    let pp_tokens = lex_pp_tokens(&slice_str);
    let mut eval_tokens = Vec::with_capacity(pp_tokens.len());
    for tok in pp_tokens {
        match tok {
            PpToken::Space | PpToken::Newline => {},
            PpToken::Ident(name) => {
                if let Some(&val) = const_ints.get(name.as_ref()) {
                    if val < 0 {
                        eval_tokens.push(PpToken::Punct(Cow::Borrowed("(")));
                        eval_tokens.push(PpToken::Punct(Cow::Borrowed("-")));
                        eval_tokens
                            .push(PpToken::Number(Cow::Owned(val.unsigned_abs().to_string())));
                        eval_tokens.push(PpToken::Punct(Cow::Borrowed(")")));
                    } else {
                        eval_tokens.push(PpToken::Number(Cow::Owned(val.to_string())));
                    }
                } else {
                    return Ok(None);
                }
            },
            PpToken::Number(raw) => {
                // Float literals cannot be integer constant expressions.
                if raw.contains('.')
                    || (!raw.starts_with("0x")
                        && !raw.starts_with("0X")
                        && (raw.contains('e') || raw.contains('E')))
                {
                    return Ok(None);
                }
                eval_tokens.push(PpToken::Number(raw));
            },
            PpToken::Punct(p) => eval_tokens.push(PpToken::Punct(p)),
        }
    }
    if eval_tokens.is_empty() {
        return Ok(None);
    }
    let mut parser = ConstIntParser::new(&eval_tokens);
    let val = parser.parse_expr()?;
    if parser.pos != eval_tokens.len() {
        return Ok(None);
    }
    Ok(Some(val))
}

fn parse_define_directive<'src>(rest: &'src str) -> Result<(&'src str, MacroDef<'src>), String> {
    let trimmed = rest.trim_start();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(format!(
            "ERROR: Invalid macro name in #define directive: {rest}\n"
        ));
    }
    let mut i = 1usize;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    let name = &trimmed[..i];

    // Function-like macro ONLY when '(' immediately follows name with no whitespace.
    let (params, body_str) = if i < bytes.len() && bytes[i] == b'(' {
        i += 1;
        let param_start = i;
        while i < bytes.len() && bytes[i] != b')' {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(format!(
                "ERROR: Unterminated parameter list in #define {name}\n"
            ));
        }
        let param_list = trimmed[param_start..i].trim();
        let mut params = Vec::new();
        if !param_list.is_empty() {
            for raw_p in param_list.split(',') {
                let p = raw_p.trim();
                if p.is_empty()
                    || !p
                        .bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                    || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(format!(
                        "ERROR: Invalid macro parameter '{p}' in #define {name}\n"
                    ));
                }
                params.push(p);
            }
        }
        (Some(params), trimmed[i + 1..].trim())
    } else {
        (None, trimmed[i..].trim())
    };

    let body = lex_pp_tokens(body_str);
    Ok((name, MacroDef { params, body }))
}

struct GlslPreprocessResult {
    dialect: ShaderDialect,
    source: String,
    shader_exts: ShaderEnabledExtensions,
}

fn flush_pending_pp<'src>(
    pending: &mut Vec<PpToken<'src>>,
    macros: &FxHashMap<&'src str, MacroDef<'src>>,
    expanding: &mut FxHashSet<&'src str>,
    line_no: usize,
    budget: &mut usize,
    out: &mut String,
) -> Result<(), String> {
    if pending.is_empty() {
        return Ok(());
    }
    expanding.clear();
    let expanded = expand_pp_tokens(pending, macros, expanding, line_no, 0, budget)?;
    serialize_pp_tokens(&expanded, out);
    pending.clear();
    Ok(())
}

/// Runs a full GLSL ES 1.00 / 3.00 preprocessor pass (`#version`, `#extension`,
/// `#if`/`#ifdef`/`#ifndef`/`#elif`/`#else`/`#endif`, `#define`, `#undef`, `#error`)
/// BEFORE Phase 1/2 so dead conditional branches are completely stripped and all
/// object-like and function-like macros are expanded cleanly.
fn run_glsl_preprocessor(
    raw_source: &str,
    webgl_version: WebGLVersion,
    extensions: WebGLExtensionFlags,
) -> Result<GlslPreprocessResult, String> {
    let cleaned = strip_comments_and_splice_lines(raw_source);
    if cleaned.trim().is_empty() {
        return Err(String::from("ERROR: Shader source is empty\n"));
    }

    let (dialect, after_version) = extract_version_directive(&cleaned, webgl_version)?;

    let mut macros: FxHashMap<&str, MacroDef<'_>> = FxHashMap::default();
    let define_int =
        |map: &mut FxHashMap<&str, MacroDef<'_>>, name: &'static str, val: &'static str| {
            map.insert(
                name,
                MacroDef {
                    params: None,
                    body: vec![PpToken::Number(Cow::Borrowed(val))],
                },
            );
        };
    define_int(&mut macros, "GL_ES", "1");
    define_int(&mut macros, "GL_FRAGMENT_PRECISION_HIGH", "1");
    define_int(
        &mut macros,
        "__VERSION__",
        match dialect {
            ShaderDialect::Essl100 => "100",
            ShaderDialect::Essl300Es => "300",
        },
    );
    if dialect == ShaderDialect::Essl100 {
        if extensions.oes_standard_derivatives {
            define_int(&mut macros, "GL_OES_standard_derivatives", "1");
        }
        if extensions.ext_shader_texture_lod {
            define_int(&mut macros, "GL_EXT_shader_texture_lod", "1");
        }
        if extensions.ext_frag_depth {
            define_int(&mut macros, "GL_EXT_frag_depth", "1");
        }
        if extensions.max_draw_buffers > 1 {
            define_int(&mut macros, "GL_EXT_draw_buffers", "1");
        }
    }

    let mut cond_stack: Vec<CondFrame> = Vec::new();
    let mut shader_exts = ShaderEnabledExtensions::default();
    let mut pending_tokens: Vec<PpToken<'_>> = Vec::new();
    let mut expanding: FxHashSet<&str> = FxHashSet::default();
    let mut output = String::with_capacity(after_version.len() + 64);
    let mut budget = MAX_PP_TOKEN_BUDGET;

    let mut line_count = 0usize;
    for (line_idx, line) in after_version.split('\n').enumerate() {
        line_count = line_idx + 1;
        let line_no = line_count;
        let is_active = cond_stack.last().is_none_or(|f| f.currently_active);
        let trimmed = line.trim();

        if let Some(after_hash) = trimmed.strip_prefix('#') {
            let after_hash = after_hash.trim_start();
            let mut parts = after_hash.splitn(2, char::is_whitespace);
            let keyword = parts.next().unwrap_or("");
            let rest = parts.next().unwrap_or("").trim();

            match keyword {
                "ifdef" | "ifndef" => {
                    if cond_stack.len() >= MAX_PP_CONDITION_DEPTH {
                        return Err(String::from(
                            "ERROR: Preprocessor conditional nesting depth exceeded\n",
                        ));
                    }
                    let cond = if is_active {
                        let name = rest.split_whitespace().next().unwrap_or("");
                        if name.is_empty() {
                            return Err(format!("ERROR: Missing macro name in #{keyword}\n"));
                        }
                        let defined = macros.contains_key(name);
                        if keyword == "ifdef" {
                            defined
                        } else {
                            !defined
                        }
                    } else {
                        false
                    };
                    cond_stack.push(CondFrame {
                        parent_active: is_active,
                        branch_taken: cond,
                        currently_active: cond,
                        seen_else: false,
                    });
                    if is_active {
                        pending_tokens.push(PpToken::Newline);
                    }
                },
                "if" => {
                    if cond_stack.len() >= MAX_PP_CONDITION_DEPTH {
                        return Err(String::from(
                            "ERROR: Preprocessor conditional nesting depth exceeded\n",
                        ));
                    }
                    let cond = if is_active {
                        eval_pp_if_expr(rest, &macros, &mut expanding, line_no, &mut budget)? != 0
                    } else {
                        false
                    };
                    cond_stack.push(CondFrame {
                        parent_active: is_active,
                        branch_taken: cond,
                        currently_active: cond,
                        seen_else: false,
                    });
                    if is_active {
                        pending_tokens.push(PpToken::Newline);
                    }
                },
                "elif" => {
                    let Some(frame) = cond_stack.last_mut() else {
                        return Err(String::from(
                            "ERROR: Unexpected #elif without matching #if\n",
                        ));
                    };
                    if frame.seen_else {
                        return Err(String::from("ERROR: #elif after #else is not permitted\n"));
                    }
                    if !frame.parent_active || frame.branch_taken {
                        frame.currently_active = false;
                    } else {
                        let cond =
                            eval_pp_if_expr(rest, &macros, &mut expanding, line_no, &mut budget)?
                                != 0;
                        frame.currently_active = cond;
                        if cond {
                            frame.branch_taken = true;
                        }
                    }
                },
                "else" => {
                    let Some(frame) = cond_stack.last_mut() else {
                        return Err(String::from(
                            "ERROR: Unexpected #else without matching #if\n",
                        ));
                    };
                    if frame.seen_else {
                        return Err(String::from("ERROR: Duplicate #else directive\n"));
                    }
                    frame.seen_else = true;
                    frame.currently_active = frame.parent_active && !frame.branch_taken;
                    if frame.currently_active {
                        frame.branch_taken = true;
                    }
                },
                "endif" => {
                    if cond_stack.pop().is_none() {
                        return Err(String::from(
                            "ERROR: Unexpected #endif without matching #if\n",
                        ));
                    }
                },
                "define" => {
                    if is_active {
                        flush_pending_pp(
                            &mut pending_tokens,
                            &macros,
                            &mut expanding,
                            line_no,
                            &mut budget,
                            &mut output,
                        )?;
                        let (name, def) = parse_define_directive(rest)?;
                        macros.insert(name, def);
                        output.push('\n');
                    }
                },
                "undef" => {
                    if is_active {
                        flush_pending_pp(
                            &mut pending_tokens,
                            &macros,
                            &mut expanding,
                            line_no,
                            &mut budget,
                            &mut output,
                        )?;
                        let name = rest.split_whitespace().next().unwrap_or("");
                        if !name.is_empty() {
                            macros.remove(name);
                        }
                        output.push('\n');
                    }
                },
                "extension" => {
                    if is_active {
                        flush_pending_pp(
                            &mut pending_tokens,
                            &macros,
                            &mut expanding,
                            line_no,
                            &mut budget,
                            &mut output,
                        )?;
                        let Some((raw_name, raw_behavior)) = rest.split_once(':') else {
                            return Err(format!(
                                "ERROR: Malformed #extension directive: {trimmed}\n"
                            ));
                        };
                        let ext_name = raw_name.trim();
                        let behavior = raw_behavior.trim();
                        if !matches!(behavior, "require" | "enable" | "warn" | "disable") {
                            return Err(format!(
                                "ERROR: Invalid #extension behavior '{behavior}' for '{ext_name}'\n"
                            ));
                        }
                        match ext_name {
                            "all" => {
                                if matches!(behavior, "require" | "enable") {
                                    return Err(format!(
                                        "ERROR: #extension all : {behavior} is not permitted\n"
                                    ));
                                }
                                if behavior == "disable" {
                                    shader_exts = ShaderEnabledExtensions::default();
                                }
                            },
                            "GL_OES_standard_derivatives" => {
                                if dialect == ShaderDialect::Essl100 {
                                    if behavior == "require" && !extensions.oes_standard_derivatives
                                    {
                                        return Err(String::from(
                                            "ERROR: Extension GL_OES_standard_derivatives is not enabled\n",
                                        ));
                                    }
                                    if behavior == "disable" {
                                        shader_exts.oes_standard_derivatives = false;
                                    } else if extensions.oes_standard_derivatives {
                                        shader_exts.oes_standard_derivatives = true;
                                    }
                                }
                            },
                            "GL_EXT_shader_texture_lod" => {
                                if dialect == ShaderDialect::Essl100 {
                                    if behavior == "require" && !extensions.ext_shader_texture_lod {
                                        return Err(String::from(
                                            "ERROR: Extension GL_EXT_shader_texture_lod is not enabled\n",
                                        ));
                                    }
                                    if behavior == "disable" {
                                        shader_exts.ext_shader_texture_lod = false;
                                    } else if extensions.ext_shader_texture_lod {
                                        shader_exts.ext_shader_texture_lod = true;
                                    }
                                }
                            },
                            "GL_EXT_frag_depth" => {
                                if dialect == ShaderDialect::Essl100 {
                                    if behavior == "require" && !extensions.ext_frag_depth {
                                        return Err(String::from(
                                            "ERROR: Extension GL_EXT_frag_depth is not enabled\n",
                                        ));
                                    }
                                    if behavior == "disable" {
                                        shader_exts.ext_frag_depth = false;
                                    } else if extensions.ext_frag_depth {
                                        shader_exts.ext_frag_depth = true;
                                    }
                                }
                            },
                            "GL_EXT_draw_buffers" => {
                                if dialect == ShaderDialect::Essl100 {
                                    if behavior == "require" && extensions.max_draw_buffers <= 1 {
                                        return Err(String::from(
                                            "ERROR: Extension GL_EXT_draw_buffers is not enabled\n",
                                        ));
                                    }
                                    if behavior == "disable" {
                                        shader_exts.ext_draw_buffers = false;
                                    } else if extensions.max_draw_buffers > 1 {
                                        shader_exts.ext_draw_buffers = true;
                                    }
                                }
                            },
                            other => {
                                if behavior == "require" {
                                    return Err(format!(
                                        "ERROR: Extension {other} is not supported\n"
                                    ));
                                }
                            },
                        }
                        output.push_str("// stripped webgl extension\n");
                    }
                },
                "error" => {
                    if is_active {
                        return Err(format!("ERROR: #error {rest}\n"));
                    }
                },
                "pragma" | "line" | "" => {
                    if is_active {
                        pending_tokens.push(PpToken::Newline);
                    }
                },
                _ => {
                    if is_active {
                        return Err(format!(
                            "ERROR: Unknown preprocessor directive #{keyword}\n"
                        ));
                    }
                },
            }
            continue;
        }

        if is_active {
            if !line.is_empty() {
                pending_tokens.extend(lex_pp_tokens(line));
            }
            pending_tokens.push(PpToken::Newline);
        }
    }

    if !cond_stack.is_empty() {
        return Err(String::from(
            "ERROR: Unterminated #if/#ifdef/#ifndef directive\n",
        ));
    }

    flush_pending_pp(
        &mut pending_tokens,
        &macros,
        &mut expanding,
        line_count + 1,
        &mut budget,
        &mut output,
    )?;

    Ok(GlslPreprocessResult {
        dialect,
        source: output,
        shader_exts,
    })
}

/// Comment- and directive-aware lexical scanner for GLSL source.
///
/// Guarantees strict forward progress on arbitrary UTF-8 input without panics.
fn tokenize(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut at_line_start = true;

    while i < len {
        let b = bytes[i];

        if b.is_ascii_whitespace() {
            let start = i;
            let mut saw_newline = false;
            while i < len && bytes[i].is_ascii_whitespace() {
                if bytes[i] == b'\n' {
                    saw_newline = true;
                }
                i += 1;
            }
            if saw_newline {
                at_line_start = true;
            }
            tokens.push(Token {
                kind: TokenKind::Whitespace,
                start,
                end: i,
            });
            continue;
        }

        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Comment,
                start,
                end: i,
            });
            continue;
        }

        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            let mut saw_newline = false;
            while i < len {
                if bytes[i] == b'\n' {
                    saw_newline = true;
                }
                if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            if saw_newline {
                at_line_start = true;
            }
            tokens.push(Token {
                kind: TokenKind::Comment,
                start,
                end: i,
            });
            continue;
        }

        if b == b'#' && at_line_start {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\n' {
                    let prev_backslash = i > start && bytes[i - 1] == b'\\';
                    i += 1;
                    if !prev_backslash {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            at_line_start = true;
            tokens.push(Token {
                kind: TokenKind::Directive,
                start,
                end: i,
            });
            continue;
        }

        at_line_start = false;

        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident,
                start,
                end: i,
            });
            continue;
        }

        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Number,
                start,
                end: i,
            });
            continue;
        }

        let start = i;
        let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
        tokens.push(Token {
            kind: TokenKind::Punct,
            start,
            end: i,
        });
    }

    tokens
}

#[inline(always)]
fn next_non_trivia(tokens: &[Token], mut idx: usize) -> Option<usize> {
    while idx < tokens.len() {
        if !tokens[idx].is_trivia() {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageKind {
    Attribute,
    Varying,
    In,
    Out,
    Uniform,
}

#[derive(Debug, Default)]
struct ParsedLayout {
    location: Option<u32>,
    binding: Option<u32>,
    set: Option<u32>,
    other_items: Vec<String>,
}

#[derive(Debug)]
struct ParsedQualifiers {
    layout: Option<ParsedLayout>,
    storage: Option<StorageKind>,
    interpolation: Option<String>,
    sampling: Option<String>,
    precision: Option<String>,
    has_invariant: bool,
    next_idx: usize,
}

fn parse_layout_parens(
    tokens: &[Token],
    source: &str,
    open_paren_idx: usize,
    const_ints: &FxHashMap<String, i64>,
) -> Result<Option<(ParsedLayout, usize)>, String> {
    let Some(open_tok) = tokens.get(open_paren_idx) else {
        return Ok(None);
    };
    if open_tok.text(source) != "(" {
        return Ok(None);
    }
    let mut depth = 1usize;
    let mut idx = open_paren_idx + 1;
    let mut items_tokens: Vec<Vec<Token>> = vec![Vec::new()];

    while idx < tokens.len() {
        let tok = tokens[idx];
        let text = tok.text(source);
        if tok.kind == TokenKind::Punct {
            if text == "(" {
                depth += 1;
            } else if text == ")" {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            } else if text == "," && depth == 1 {
                items_tokens.push(Vec::new());
                idx += 1;
                continue;
            }
        }
        if !tok.is_trivia() {
            if let Some(current) = items_tokens.last_mut() {
                current.push(tok);
            }
        }
        idx += 1;
    }

    if depth != 0 {
        return Ok(None);
    }

    let mut parsed = ParsedLayout::default();
    for item in items_tokens {
        if item.is_empty() {
            continue;
        }
        if item.len() >= 3 && item[0].kind == TokenKind::Ident && item[1].text(source) == "=" {
            let key = item[0].text(source);
            if matches!(key, "location" | "binding" | "set") {
                let raw_val =
                    eval_const_int_expr(&item[2..], source, const_ints)?.ok_or_else(|| {
                        format!("ERROR: layout({key} = ...) requires an integer constant\n")
                    })?;
                let val = u32::try_from(raw_val).map_err(|_| {
                    format!("ERROR: layout({key} = {raw_val}) is out of valid range\n")
                })?;
                match key {
                    "location" => {
                        if val > MAX_INTERFACE_LOCATION {
                            return Err(format!(
                                "ERROR: layout(location = {val}) exceeds maximum supported location ({MAX_INTERFACE_LOCATION})\n"
                            ));
                        }
                        parsed.location = Some(val);
                        continue;
                    },
                    "binding" => {
                        if val > MAX_BINDING_SLOT {
                            return Err(format!(
                                "ERROR: layout(binding = {val}) exceeds maximum supported binding ({MAX_BINDING_SLOT})\n"
                            ));
                        }
                        parsed.binding = Some(val);
                        continue;
                    },
                    "set" => {
                        if val > MAX_BINDING_SLOT {
                            return Err(format!(
                                "ERROR: layout(set = {val}) exceeds maximum supported set ({MAX_BINDING_SLOT})\n"
                            ));
                        }
                        parsed.set = Some(val);
                        continue;
                    },
                    _ => {},
                }
            }
        }
        let mut rendered = String::new();
        for (i, tok) in item.iter().enumerate() {
            if i > 0 {
                rendered.push(' ');
            }
            rendered.push_str(tok.text(source));
        }
        parsed.other_items.push(rendered);
    }

    Ok(Some((parsed, idx + 1)))
}

fn parse_top_level_qualifiers(
    tokens: &[Token],
    source: &str,
    start: usize,
    const_ints: &FxHashMap<String, i64>,
) -> Result<ParsedQualifiers, String> {
    let mut layout: Option<ParsedLayout> = None;
    let mut storage: Option<StorageKind> = None;
    let mut interpolation: Option<String> = None;
    let mut sampling: Option<String> = None;
    let mut precision: Option<String> = None;
    let mut has_invariant = false;

    let mut idx = start;
    while let Some(cur) = next_non_trivia(tokens, idx) {
        let tok = tokens[cur];
        if tok.kind != TokenKind::Ident {
            break;
        }
        match tok.text(source) {
            "layout" => {
                if let Some(paren_idx) = next_non_trivia(tokens, cur + 1) {
                    if let Some((parsed, after_paren)) =
                        parse_layout_parens(tokens, source, paren_idx, const_ints)?
                    {
                        let merged = layout.get_or_insert_with(ParsedLayout::default);
                        if parsed.location.is_some() {
                            merged.location = parsed.location;
                        }
                        if parsed.binding.is_some() {
                            merged.binding = parsed.binding;
                        }
                        if parsed.set.is_some() {
                            merged.set = parsed.set;
                        }
                        merged.other_items.extend(parsed.other_items);
                        idx = after_paren;
                        continue;
                    }
                }
                break;
            },
            "invariant" => {
                has_invariant = true;
                idx = cur + 1;
            },
            // Only ESSL 100/300 es interpolation/sampling qualifiers (never desktop `noperspective`/`sample`).
            "flat" | "smooth" => {
                interpolation = Some(tok.text(source).to_string());
                idx = cur + 1;
            },
            "centroid" => {
                sampling = Some(tok.text(source).to_string());
                idx = cur + 1;
            },
            "lowp" | "mediump" | "highp" => {
                precision = Some(tok.text(source).to_string());
                idx = cur + 1;
            },
            "attribute" => {
                storage = Some(StorageKind::Attribute);
                idx = cur + 1;
            },
            "varying" => {
                storage = Some(StorageKind::Varying);
                idx = cur + 1;
            },
            "in" => {
                storage = Some(StorageKind::In);
                idx = cur + 1;
            },
            "out" => {
                storage = Some(StorageKind::Out);
                idx = cur + 1;
            },
            "uniform" => {
                storage = Some(StorageKind::Uniform);
                idx = cur + 1;
            },
            _ => break,
        }
    }

    Ok(ParsedQualifiers {
        layout,
        storage,
        interpolation,
        sampling,
        precision,
        has_invariant,
        next_idx: idx,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedArrayLen {
    Scalar,
    Const(u32),
    Overflow,
    NonConst,
}

impl ParsedArrayLen {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Overflow, _) | (_, Self::Overflow) => Self::Overflow,
            (Self::NonConst, _) | (_, Self::NonConst) => Self::NonConst,
            (Self::Scalar, x) | (x, Self::Scalar) => x,
            (Self::Const(a), Self::Const(b)) => {
                a.checked_mul(b).map_or(Self::Overflow, Self::Const)
            },
        }
    }

    fn resolve_interface_len(self) -> Result<u32, String> {
        match self {
            Self::Scalar => Ok(1),
            Self::Const(n) if n >= 1 && n <= MAX_INTERFACE_ARRAY_LEN => Ok(n),
            Self::Const(n) => Err(format!(
                "ERROR: Interface array length {n} is outside supported range 1..={MAX_INTERFACE_ARRAY_LEN}\n"
            )),
            Self::Overflow => Err(format!(
                "ERROR: Interface array length overflows or exceeds maximum supported limit ({MAX_INTERFACE_ARRAY_LEN})\n"
            )),
            Self::NonConst => Ok(1),
        }
    }
}

/// Parses optional bracketed array suffixes (`[N]` or `[EXPR]`), returning
/// `(raw_suffix, evaluated_element_count, next_token_idx)`.
fn parse_array_suffix(
    tokens: &[Token],
    source: &str,
    start: usize,
    const_ints: &FxHashMap<String, i64>,
) -> (String, ParsedArrayLen, usize) {
    let mut suffix = String::new();
    let mut total_len = ParsedArrayLen::Scalar;
    let mut idx = start;

    while let Some(open) = next_non_trivia(tokens, idx) {
        if tokens[open].kind != TokenKind::Punct || tokens[open].text(source) != "[" {
            break;
        }
        let mut depth = 1usize;
        let mut cur = open + 1;
        let mut inner_tokens = Vec::new();
        while cur < tokens.len() && depth > 0 {
            let t = tokens[cur];
            if t.kind == TokenKind::Punct {
                if t.text(source) == "[" {
                    depth += 1;
                } else if t.text(source) == "]" {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            if !t.is_trivia() {
                inner_tokens.push(t);
            }
            cur += 1;
        }
        if depth != 0 {
            break;
        }
        suffix.push_str(&source[tokens[open].start..tokens[cur].end]);
        let dim_len = if inner_tokens.is_empty() {
            ParsedArrayLen::NonConst
        } else {
            match eval_const_int_expr(&inner_tokens, source, const_ints) {
                Ok(Some(v)) if v >= 1 => {
                    u32::try_from(v).map_or(ParsedArrayLen::Overflow, ParsedArrayLen::Const)
                },
                Ok(Some(_)) => ParsedArrayLen::Overflow,
                Ok(None) => ParsedArrayLen::NonConst,
                Err(_) => ParsedArrayLen::Overflow,
            }
        };
        total_len = total_len.combine(dim_len);
        idx = cur + 1;
    }

    (suffix, total_len, idx)
}

#[derive(Debug)]
enum ParsedType {
    Named(String),
    InlineStruct {
        name: Option<String>,
        raw_members: String,
        struct_tok_idx: usize,
    },
}

#[derive(Debug)]
struct ParsedDeclarator {
    name: String,
    array_suffix: String,
    array_len: ParsedArrayLen,
}

/// Parses a type (`ident` or inline `struct [Name] { ... }`) plus optional array suffix
/// and a comma-separated declarator list terminated by `;`.
fn parse_typed_declarators(
    tokens: &[Token],
    source: &str,
    start: usize,
    const_ints: &FxHashMap<String, i64>,
) -> Option<(ParsedType, Vec<ParsedDeclarator>, usize)> {
    let ty_idx = next_non_trivia(tokens, start)?;
    let (parsed_type, type_arr_suffix, type_arr_len, mut cur) =
        if tokens[ty_idx].kind == TokenKind::Ident && tokens[ty_idx].text(source) == "struct" {
            let after_kw = next_non_trivia(tokens, ty_idx + 1)?;
            let (struct_name, open_brace_idx) = if tokens[after_kw].kind == TokenKind::Ident {
                let ob = next_non_trivia(tokens, after_kw + 1)?;
                (Some(tokens[after_kw].text(source).to_string()), ob)
            } else {
                (None, after_kw)
            };
            if tokens[open_brace_idx].kind != TokenKind::Punct
                || tokens[open_brace_idx].text(source) != "{"
            {
                return None;
            }
            let close_brace_idx = find_matching_delim(tokens, source, open_brace_idx, "{", "}")?;
            let raw_members =
                source[tokens[open_brace_idx].end..tokens[close_brace_idx].start].to_string();
            let (arr_s, arr_n, after_arr) =
                parse_array_suffix(tokens, source, close_brace_idx + 1, const_ints);
            (
                ParsedType::InlineStruct {
                    name: struct_name,
                    raw_members,
                    struct_tok_idx: ty_idx,
                },
                arr_s,
                arr_n,
                after_arr,
            )
        } else if tokens[ty_idx].kind == TokenKind::Ident {
            let raw = tokens[ty_idx].text(source).to_string();
            let (arr_s, arr_n, after_arr) =
                parse_array_suffix(tokens, source, ty_idx + 1, const_ints);
            (ParsedType::Named(raw), arr_s, arr_n, after_arr)
        } else {
            return None;
        };

    let mut declarators = Vec::new();
    loop {
        let name_idx = next_non_trivia(tokens, cur)?;
        if tokens[name_idx].kind != TokenKind::Ident {
            return None;
        }
        let name = tokens[name_idx].text(source).to_string();
        let (var_arr_suffix, var_arr_len, after_arr) =
            parse_array_suffix(tokens, source, name_idx + 1, const_ints);

        let mut combined_arr = type_arr_suffix.clone();
        combined_arr.push_str(&var_arr_suffix);
        let combined_len = type_arr_len.combine(var_arr_len);

        declarators.push(ParsedDeclarator {
            name,
            array_suffix: combined_arr,
            array_len: combined_len,
        });

        let sep_idx = next_non_trivia(tokens, after_arr)?;
        let sep_text = tokens[sep_idx].text(source);
        if tokens[sep_idx].kind == TokenKind::Punct && sep_text == ";" {
            return Some((parsed_type, declarators, sep_idx + 1));
        }
        if tokens[sep_idx].kind == TokenKind::Punct && sep_text == "," {
            cur = sep_idx + 1;
            continue;
        }
        return None;
    }
}

/// Finds the end of a top-level `struct [Name] { ... } [declarators];` definition.
/// Returns `(optional_name, open_brace_idx, close_brace_idx, end_idx_after_semi)`.
fn find_struct_def_end(
    tokens: &[Token],
    source: &str,
    start: usize,
) -> Option<(Option<String>, usize, usize, usize)> {
    let first_idx = next_non_trivia(tokens, start)?;
    let (name, open_brace_idx) = if tokens[first_idx].kind == TokenKind::Ident {
        let ob = next_non_trivia(tokens, first_idx + 1)?;
        (Some(tokens[first_idx].text(source).to_string()), ob)
    } else {
        (None, first_idx)
    };
    if tokens[open_brace_idx].kind != TokenKind::Punct || tokens[open_brace_idx].text(source) != "{"
    {
        return None;
    }

    let close_brace_idx = find_matching_delim(tokens, source, open_brace_idx, "{", "}")?;
    let mut scan = close_brace_idx + 1;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while let Some(tok_idx) = next_non_trivia(tokens, scan) {
        if tokens[tok_idx].kind == TokenKind::Punct {
            match tokens[tok_idx].text(source) {
                "(" => paren_depth += 1,
                ")" => paren_depth = paren_depth.saturating_sub(1),
                "[" => bracket_depth += 1,
                "]" => bracket_depth = bracket_depth.saturating_sub(1),
                ";" if paren_depth == 0 && bracket_depth == 0 => {
                    return Some((name, open_brace_idx, close_brace_idx, tok_idx + 1));
                },
                _ => {},
            }
        }
        scan = tok_idx + 1;
    }
    None
}

/// Checks if a top-level `uniform` starts a WebGL 2 Uniform Interface Block:
/// `[layout(...)] uniform BlockName { ... } [instance_name[N]];`
fn find_ubo_block_end(
    tokens: &[Token],
    source: &str,
    start: usize,
) -> Option<(usize, usize, usize)> {
    let name_idx = next_non_trivia(tokens, start)?;
    if tokens[name_idx].kind != TokenKind::Ident || tokens[name_idx].text(source) == "struct" {
        return None;
    }
    let open_brace_idx = next_non_trivia(tokens, name_idx + 1)?;
    if tokens[open_brace_idx].kind != TokenKind::Punct || tokens[open_brace_idx].text(source) != "{"
    {
        return None;
    }

    let close_brace_idx = find_matching_delim(tokens, source, open_brace_idx, "{", "}")?;
    let mut scan = close_brace_idx + 1;
    while let Some(tok_idx) = next_non_trivia(tokens, scan) {
        if tokens[tok_idx].kind == TokenKind::Punct && tokens[tok_idx].text(source) == ";" {
            return Some((open_brace_idx, close_brace_idx, tok_idx + 1));
        }
        scan = tok_idx + 1;
    }
    None
}

fn reserve_explicit_slots(
    used: &mut FxHashSet<u32>,
    base: u32,
    count: u32,
    max_slot: u32,
) -> Result<(), String> {
    let span = count.max(1);
    let end = base
        .checked_add(span)
        .ok_or_else(|| String::from("ERROR: Shader interface location overflow\n"))?;
    if end - 1 > max_slot {
        return Err(format!(
            "ERROR: Explicit location range {base}..{end} exceeds maximum supported limit ({max_slot})\n"
        ));
    }
    for slot in base..end {
        used.insert(slot);
    }
    Ok(())
}

fn alloc_free_slots(
    used: &mut FxHashSet<u32>,
    next_cursor: &mut u32,
    count: u32,
    max_slot: u32,
) -> Result<u32, String> {
    let span = count.max(1);
    if span > max_slot.saturating_add(1) {
        return Err(format!(
            "ERROR: Requested slot span ({span}) exceeds maximum supported limit ({max_slot})\n"
        ));
    }
    loop {
        let candidate = *next_cursor;
        let end = candidate
            .checked_add(span)
            .ok_or_else(|| String::from("ERROR: Shader slot allocation space exhausted\n"))?;
        if end - 1 > max_slot {
            return Err(format!(
                "ERROR: Shader slot allocation exceeded maximum supported limit ({max_slot})\n"
            ));
        }
        if (candidate..end).all(|slot| !used.contains(&slot)) {
            for slot in candidate..end {
                used.insert(slot);
            }
            *next_cursor = end;
            return Ok(candidate);
        }
        *next_cursor = candidate
            .checked_add(1)
            .ok_or_else(|| String::from("ERROR: Shader slot allocation space exhausted\n"))?;
    }
}

fn is_essl100_texture_lod_ext_fn(ident: &str) -> bool {
    matches!(
        ident,
        "texture2DLodEXT"
            | "textureCubeLodEXT"
            | "texture2DProjLodEXT"
            | "texture2DGradEXT"
            | "textureCubeGradEXT"
            | "texture2DProjGradEXT"
    )
}

/// Maps legacy ESSL 100 texture sampling function names to GLSL 450 equivalents.
fn rewrite_essl100_texture_fn(
    ident: &str,
    shader_exts: ShaderEnabledExtensions,
) -> Option<&'static str> {
    match ident {
        "texture2D" | "textureCube" => Some("texture"),
        "texture2DProj" => Some("textureProj"),
        "texture2DLodEXT" | "textureCubeLodEXT" if shader_exts.ext_shader_texture_lod => {
            Some("textureLod")
        },
        "texture2DProjLodEXT" if shader_exts.ext_shader_texture_lod => Some("textureProjLod"),
        "texture2DGradEXT" | "textureCubeGradEXT" if shader_exts.ext_shader_texture_lod => {
            Some("textureGrad")
        },
        "texture2DProjGradEXT" if shader_exts.ext_shader_texture_lod => Some("textureProjGrad"),
        _ => None,
    }
}

fn is_non_type_leading_keyword(word: &str) -> bool {
    matches!(
        word,
        "struct"
            | "uniform"
            | "attribute"
            | "varying"
            | "in"
            | "out"
            | "inout"
            | "layout"
            | "precision"
            | "invariant"
            | "const"
            | "flat"
            | "smooth"
            | "centroid"
            | "if"
            | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "default"
            | "return"
            | "discard"
            | "break"
            | "continue"
    )
}

fn is_glsl_builtin_type_keyword(word: &str) -> bool {
    matches!(
        word,
        "bool"
            | "int"
            | "uint"
            | "float"
            | "double"
            | "vec2"
            | "vec3"
            | "vec4"
            | "ivec2"
            | "ivec3"
            | "ivec4"
            | "uvec2"
            | "uvec3"
            | "uvec4"
            | "bvec2"
            | "bvec3"
            | "bvec4"
            | "mat2"
            | "mat3"
            | "mat4"
            | "mat2x2"
            | "mat2x3"
            | "mat2x4"
            | "mat3x2"
            | "mat3x3"
            | "mat3x4"
            | "mat4x2"
            | "mat4x3"
            | "mat4x4"
    )
}

fn find_matching_delim(
    tokens: &[Token],
    source: &str,
    open_idx: usize,
    open: &str,
    close: &str,
) -> Option<usize> {
    if tokens.get(open_idx)?.kind != TokenKind::Punct || tokens[open_idx].text(source) != open {
        return None;
    }
    let mut depth = 1usize;
    let mut cur = open_idx + 1;
    while cur < tokens.len() {
        if tokens[cur].kind == TokenKind::Punct {
            let text = tokens[cur].text(source);
            if text == open {
                depth += 1;
            } else if text == close {
                depth -= 1;
                if depth == 0 {
                    return Some(cur);
                }
            }
        }
        cur += 1;
    }
    None
}

fn split_top_level_commas<'a>(tokens: &'a [Token], source: &str) -> Vec<&'a [Token]> {
    if !tokens.iter().any(|t| !t.is_trivia()) {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind == TokenKind::Punct {
            match tok.text(source) {
                "(" => paren_depth += 1,
                ")" => paren_depth = paren_depth.saturating_sub(1),
                "[" => bracket_depth += 1,
                "]" => bracket_depth = bracket_depth.saturating_sub(1),
                "{" => brace_depth += 1,
                "}" => brace_depth = brace_depth.saturating_sub(1),
                "," if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                    parts.push(&tokens[start..idx]);
                    start = idx + 1;
                },
                _ => {},
            }
        }
    }
    parts.push(&tokens[start..]);
    parts
}

fn extract_single_ident<'a>(tokens: &[Token], source: &'a str) -> Option<&'a str> {
    let mut start = 0usize;
    let mut end = tokens.len();
    loop {
        while start < end && tokens[start].is_trivia() {
            start += 1;
        }
        while end > start && tokens[end - 1].is_trivia() {
            end -= 1;
        }
        if end - start >= 2
            && tokens[start].kind == TokenKind::Punct
            && tokens[start].text(source) == "("
            && tokens[end - 1].kind == TokenKind::Punct
            && tokens[end - 1].text(source) == ")"
        {
            // Only strip outer parens if the opening '(' matches the final ')'.
            let mut depth = 0usize;
            let mut wraps_whole = true;
            for (offset, tok) in tokens[start..end].iter().enumerate() {
                if tok.is_trivia() {
                    continue;
                }
                if tok.kind == TokenKind::Punct {
                    let t = tok.text(source);
                    if t == "(" {
                        depth += 1;
                    } else if t == ")" {
                        depth = depth.saturating_sub(1);
                        if depth == 0 && start + offset + 1 < end {
                            wraps_whole = false;
                            break;
                        }
                    }
                }
            }
            if !wraps_whole {
                break;
            }
            start += 1;
            end -= 1;
            continue;
        }
        break;
    }
    if end - start == 1 && tokens[start].kind == TokenKind::Ident {
        Some(tokens[start].text(source))
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct ParsedFunctionParam {
    qualifier: Option<&'static str>,
    ty: String,
    type_array_suffix: String,
    name: Option<String>,
    name_array_suffix: String,
    sampler: Option<SamplerSpec>,
}

#[derive(Debug, Clone)]
struct ParsedFunctionHeader {
    return_type: String,
    return_array_suffix: String,
    name: String,
    params: Vec<ParsedFunctionParam>,
    body_or_semi_idx: usize,
    is_definition: bool,
}

/// Parses a top-level GLSL function prototype (`;`) or definition (`{`),
/// normalizing parameter qualifiers (stripping precision and collapsing
/// `const in` -> `const`) and detecting sampler parameters.
fn parse_top_level_function_header(
    tokens: &[Token],
    source: &str,
    start: usize,
    const_ints: &FxHashMap<String, i64>,
) -> Option<ParsedFunctionHeader> {
    let mut cur = next_non_trivia(tokens, start)?;
    if tokens[cur].kind != TokenKind::Ident {
        return None;
    }
    if matches!(tokens[cur].text(source), "lowp" | "mediump" | "highp") {
        cur = next_non_trivia(tokens, cur + 1)?;
        if tokens[cur].kind != TokenKind::Ident {
            return None;
        }
    }

    let return_type = tokens[cur].text(source);
    if is_non_type_leading_keyword(return_type) {
        return None;
    }
    let (return_array_suffix, _, after_ret_arr) =
        parse_array_suffix(tokens, source, cur + 1, const_ints);

    let name_idx = next_non_trivia(tokens, after_ret_arr)?;
    if tokens[name_idx].kind != TokenKind::Ident {
        return None;
    }
    let name = tokens[name_idx].text(source);
    if is_non_type_leading_keyword(name) {
        return None;
    }

    let lparen_idx = next_non_trivia(tokens, name_idx + 1)?;
    if tokens[lparen_idx].kind != TokenKind::Punct || tokens[lparen_idx].text(source) != "(" {
        return None;
    }
    let rparen_idx = find_matching_delim(tokens, source, lparen_idx, "(", ")")?;
    let body_or_semi_idx = next_non_trivia(tokens, rparen_idx + 1)?;
    if tokens[body_or_semi_idx].kind != TokenKind::Punct {
        return None;
    }
    let is_definition = match tokens[body_or_semi_idx].text(source) {
        "{" => true,
        ";" => false,
        _ => return None,
    };

    let raw_params = split_top_level_commas(&tokens[lparen_idx + 1..rparen_idx], source);
    let mut params = Vec::new();
    if raw_params.len() == 1 {
        let non_trivia: Vec<Token> = raw_params[0]
            .iter()
            .copied()
            .filter(|t| !t.is_trivia())
            .collect();
        if non_trivia.len() == 1
            && non_trivia[0].kind == TokenKind::Ident
            && non_trivia[0].text(source) == "void"
        {
            return Some(ParsedFunctionHeader {
                return_type: return_type.to_string(),
                return_array_suffix,
                name: name.to_string(),
                params,
                body_or_semi_idx,
                is_definition,
            });
        }
    }

    for param_slice in raw_params {
        let mut p_idx = 0usize;
        let mut has_const = false;
        let mut dir: Option<&'static str> = None;

        while let Some(tok_i) = next_non_trivia(param_slice, p_idx) {
            if param_slice[tok_i].kind != TokenKind::Ident {
                break;
            }
            match param_slice[tok_i].text(source) {
                "lowp" | "mediump" | "highp" => {
                    p_idx = tok_i + 1;
                },
                "const" => {
                    has_const = true;
                    p_idx = tok_i + 1;
                },
                "in" => {
                    dir = Some("in");
                    p_idx = tok_i + 1;
                },
                "out" => {
                    dir = Some("out");
                    p_idx = tok_i + 1;
                },
                "inout" => {
                    dir = Some("inout");
                    p_idx = tok_i + 1;
                },
                _ => break,
            }
        }

        let ty_idx = next_non_trivia(param_slice, p_idx)?;
        if param_slice[ty_idx].kind != TokenKind::Ident {
            return None;
        }
        let ty_text = param_slice[ty_idx].text(source);
        if ty_text == "void" || is_non_type_leading_keyword(ty_text) {
            return None;
        }
        let (type_array_suffix, _, after_ty_arr) =
            parse_array_suffix(param_slice, source, ty_idx + 1, const_ints);

        let (param_name, name_array_suffix, after_name) =
            if let Some(n_idx) = next_non_trivia(param_slice, after_ty_arr) {
                if param_slice[n_idx].kind != TokenKind::Ident {
                    return None;
                }
                let n_text = param_slice[n_idx].text(source).to_string();
                let (n_arr, _, after_n_arr) =
                    parse_array_suffix(param_slice, source, n_idx + 1, const_ints);
                (Some(n_text), n_arr, after_n_arr)
            } else {
                (None, String::new(), after_ty_arr)
            };

        if next_non_trivia(param_slice, after_name).is_some() {
            return None;
        }

        let qualifier = if has_const { Some("const") } else { dir };
        params.push(ParsedFunctionParam {
            qualifier,
            ty: ty_text.to_string(),
            type_array_suffix,
            name: param_name,
            name_array_suffix,
            sampler: sampler_spec(ty_text),
        });
    }

    Some(ParsedFunctionHeader {
        return_type: return_type.to_string(),
        return_array_suffix,
        name: name.to_string(),
        params,
        body_or_semi_idx,
        is_definition,
    })
}

fn parse_ubo_instance_tail(
    tokens: &[Token],
    source: &str,
    close_brace: usize,
    end_idx: usize,
    const_ints: &FxHashMap<String, i64>,
) -> (Option<String>, String) {
    let semi_idx = end_idx.saturating_sub(1);
    let Some(inst_idx) = next_non_trivia(tokens, close_brace + 1) else {
        return (None, String::new());
    };
    if inst_idx >= semi_idx || tokens[inst_idx].kind != TokenKind::Ident {
        return (None, String::new());
    }
    let inst_name = tokens[inst_idx].text(source).to_string();
    let (arr_suffix, _, _) = parse_array_suffix(tokens, source, inst_idx + 1, const_ints);
    (Some(inst_name), arr_suffix)
}

struct RewrittenUboMembers {
    source: String,
    bool_members: Vec<(String, BoolUniformEntry)>,
    struct_members: Vec<(String, String)>,
    matrix_layouts: FxHashMap<String, String>,
}

/// Strips member qualifiers (`lowp`/`mediump`/`highp`/`row_major`/`column_major`/
/// member `layout(...)`) for Naga, preserves per-member `row_major`/`column_major`
/// for postprocessing, records struct-typed members, and rewrites `bool`/`bvecN`
/// members inside UBO blocks to `int`/`ivecN`.
fn rewrite_ubo_members(
    raw: &str,
    const_ints: &FxHashMap<String, i64>,
    kw_prefix: &str,
) -> Result<RewrittenUboMembers, String> {
    let tokens = tokenize(raw);
    let mut out = String::with_capacity(raw.len());
    let mut bool_members = Vec::new();
    let mut struct_members = Vec::new();
    let mut matrix_layouts = FxHashMap::default();
    let mut idx = 0usize;
    let mut pending_matrix_order: Option<String> = None;

    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok.is_trivia() || tok.kind == TokenKind::Directive {
            out.push_str(tok.text(raw));
            idx += 1;
            continue;
        }
        if tok.kind == TokenKind::Ident {
            let text = tok.text(raw);
            if matches!(text, "lowp" | "mediump" | "highp") {
                idx += 1;
                continue;
            }
            if matches!(text, "row_major" | "column_major") {
                pending_matrix_order = Some(text.to_string());
                idx += 1;
                continue;
            }
            if text == "layout" {
                if let Some(paren_idx) = next_non_trivia(&tokens, idx + 1) {
                    if let Some((parsed, after_paren)) =
                        parse_layout_parens(&tokens, raw, paren_idx, const_ints)?
                    {
                        for item in &parsed.other_items {
                            if matches!(item.as_str(), "row_major" | "column_major") {
                                pending_matrix_order = Some(item.clone());
                            }
                        }
                        idx = after_paren;
                        continue;
                    }
                }
            }
            if let Some((parsed_ty, decls, next_idx)) =
                parse_typed_declarators(&tokens, raw, idx, const_ints)
            {
                let order_for_stmt = pending_matrix_order.take();
                match parsed_ty {
                    ParsedType::Named(ty_name) => {
                        if let Some(spec) = bool_uniform_spec(&ty_name) {
                            out.push_str(spec.int_type);
                            out.push(' ');
                            for (decl_i, decl) in decls.into_iter().enumerate() {
                                if decl_i > 0 {
                                    out.push_str(", ");
                                }
                                out.push_str(&decl.name);
                                out.push_str(&decl.array_suffix);
                                bool_members.push((
                                    decl.name,
                                    BoolUniformEntry {
                                        spec,
                                        is_array: !decl.array_suffix.is_empty(),
                                    },
                                ));
                            }
                            out.push(';');
                        } else {
                            let is_builtin = is_glsl_builtin_type_keyword(&ty_name);
                            out.push_str(&ty_name);
                            out.push(' ');
                            for (decl_i, decl) in decls.into_iter().enumerate() {
                                if decl_i > 0 {
                                    out.push_str(", ");
                                }
                                out.push_str(&decl.name);
                                out.push_str(&decl.array_suffix);
                                if let Some(ref order) = order_for_stmt {
                                    let unmangled =
                                        unmangle_keyword(&decl.name, kw_prefix).to_string();
                                    matrix_layouts.insert(unmangled, order.clone());
                                }
                                if !is_builtin {
                                    struct_members.push((decl.name, ty_name.clone()));
                                }
                            }
                            out.push(';');
                        }
                        idx = next_idx;
                        continue;
                    },
                    ParsedType::InlineStruct { .. } => {
                        pending_matrix_order = order_for_stmt;
                    },
                }
            }
        }
        if tok.kind == TokenKind::Punct && tok.text(raw) == ";" {
            pending_matrix_order = None;
        }
        out.push_str(tok.text(raw));
        idx += 1;
    }

    Ok(RewrittenUboMembers {
        source: out,
        bool_members,
        struct_members,
        matrix_layouts,
    })
}

/// Parses members of a `struct` body for field type & bool-member metadata.
fn parse_struct_members(raw: &str, const_ints: &FxHashMap<String, i64>) -> StructDefInfo {
    let tokens = tokenize(raw);
    let mut fields = Vec::new();
    let mut idx = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok.is_trivia() || tok.kind == TokenKind::Directive {
            idx += 1;
            continue;
        }
        if tok.kind == TokenKind::Ident {
            let text = tok.text(raw);
            if matches!(text, "lowp" | "mediump" | "highp") {
                idx += 1;
                continue;
            }
            if let Some((ParsedType::Named(ty_name), decls, next_idx)) =
                parse_typed_declarators(&tokens, raw, idx, const_ints)
            {
                let bool_spec = bool_uniform_spec(&ty_name);
                for decl in decls {
                    fields.push(StructFieldInfo {
                        name: decl.name,
                        type_name: ty_name.clone(),
                        bool_entry: bool_spec.map(|spec| BoolUniformEntry {
                            spec,
                            is_array: !decl.array_suffix.is_empty(),
                        }),
                    });
                }
                idx = next_idx;
                continue;
            }
        }
        idx += 1;
    }

    StructDefInfo { fields }
}

/// Strips `lowp`/`mediump`/`highp` inside struct definitions (Naga's
/// `parse_struct_declaration_list` does not accept member qualifiers yet), and
/// when `lower_bools` is true rewrites `bool`/`bvecN` fields to `int`/`ivecN`
/// so Naga accepts uniform structs under `HOST_SHAREABLE` validation.
fn rewrite_struct_members(
    raw: &str,
    lower_bools: bool,
    const_ints: &FxHashMap<String, i64>,
) -> String {
    let tokens = tokenize(raw);
    let mut out = String::with_capacity(raw.len());
    let mut idx = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok.is_trivia() || tok.kind == TokenKind::Directive {
            out.push_str(tok.text(raw));
            idx += 1;
            continue;
        }
        if tok.kind == TokenKind::Ident {
            let text = tok.text(raw);
            if matches!(text, "lowp" | "mediump" | "highp") {
                idx += 1;
                continue;
            }
            if lower_bools {
                if let Some(spec) = bool_uniform_spec(text) {
                    if let Some((_, decls, next_idx)) =
                        parse_typed_declarators(&tokens, raw, idx, const_ints)
                    {
                        out.push_str(spec.int_type);
                        out.push(' ');
                        for (decl_i, decl) in decls.into_iter().enumerate() {
                            if decl_i > 0 {
                                out.push_str(", ");
                            }
                            out.push_str(&decl.name);
                            out.push_str(&decl.array_suffix);
                        }
                        out.push(';');
                        idx = next_idx;
                        continue;
                    }
                }
            }
        }
        out.push_str(tok.text(raw));
        idx += 1;
    }
    out
}

struct BodyRewriteCtx<'a> {
    dialect: ShaderDialect,
    stage: naga::ShaderStage,
    shader_exts: ShaderEnabledExtensions,
    target_version: glsl_back::Version,
    samplers: &'a FxHashMap<String, SamplerRef>,
    bool_uniforms: &'a FxHashMap<String, BoolUniformEntry>,
    ubo_instances: &'a FxHashSet<String>,
    ubo_bool_members: &'a FxHashMap<(String, String), BoolUniformEntry>,
    ubo_struct_members: &'a FxHashMap<(String, String), String>,
    struct_defs: &'a FxHashMap<String, StructDefInfo>,
    lowered_bool_structs: &'a FxHashSet<String>,
    global_struct_vars: &'a FxHashMap<String, String>,
    user_types: &'a FxHashSet<String>,
    user_functions: &'a FxHashSet<String>,
    helper_sampler_sigs: &'a FxHashMap<String, Vec<HelperSamplerSig>>,
    initial_shadowed: &'a FxHashSet<String>,
    initial_local_struct_vars: &'a FxHashMap<String, String>,
}

#[derive(Default)]
struct BodyRewriteState {
    uses_frag_color: bool,
    uses_frag_data: bool,
    uses_depth_range: bool,
    uses_pack_half_2x16: bool,
    uses_unpack_half_2x16: bool,
    uses_pack_snorm_2x16: bool,
    uses_pack_unorm_2x16: bool,
    error: Option<String>,
}

impl BodyRewriteState {
    #[cold]
    #[inline(never)]
    fn set_error(&mut self, msg: String) {
        if self.error.is_none() {
            self.error = Some(msg);
        }
    }
}

struct ScopeStack<'src, 'ctx> {
    initial_shadowed: &'ctx FxHashSet<String>,
    initial_struct_vars: &'ctx FxHashMap<String, String>,
    shadowed: Vec<&'src str>,
    struct_vars: Vec<(&'src str, Option<&'src str>)>,
    checkpoints: Vec<(usize, usize)>,
}

impl<'src, 'ctx> ScopeStack<'src, 'ctx> {
    #[inline]
    fn new(
        initial_shadowed: &'ctx FxHashSet<String>,
        initial_struct_vars: &'ctx FxHashMap<String, String>,
    ) -> Self {
        Self {
            initial_shadowed,
            initial_struct_vars,
            shadowed: Vec::new(),
            struct_vars: Vec::new(),
            checkpoints: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self) {
        self.checkpoints
            .push((self.shadowed.len(), self.struct_vars.len()));
    }

    #[inline]
    fn pop(&mut self) {
        if let Some((shadow_len, struct_len)) = self.checkpoints.pop() {
            self.shadowed.truncate(shadow_len);
            self.struct_vars.truncate(struct_len);
        }
    }

    #[inline]
    fn declare(&mut self, name: &'src str, struct_ty: Option<&'src str>) {
        self.shadowed.push(name);
        if struct_ty.is_some()
            || self.struct_vars.iter().any(|&(k, _)| k == name)
            || self.initial_struct_vars.contains_key(name)
        {
            self.struct_vars.push((name, struct_ty));
        }
    }
}

#[inline(always)]
fn is_scope_shadowed(scopes: &ScopeStack<'_, '_>, name: &str) -> bool {
    scopes.initial_shadowed.contains(name) || scopes.shadowed.contains(&name)
}

#[inline]
fn lookup_struct_var_type<'a>(
    scopes: &'a ScopeStack<'a, 'a>,
    global_struct_vars: &'a FxHashMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    for &(var_name, ty) in scopes.struct_vars.iter().rev() {
        if var_name == name {
            return ty;
        }
    }
    if let Some(ty) = scopes.initial_struct_vars.get(name) {
        return Some(ty.as_str());
    }
    if scopes.initial_shadowed.contains(name) || scopes.shadowed.contains(&name) {
        return None;
    }
    global_struct_vars.get(name).map(String::as_str)
}

#[inline]
fn emit_bool_expr(spec: BoolUniformSpec, expr: &str, out: &mut String) {
    if let Some(ivec_ty) = spec.zero_vec_type {
        let _ = write!(out, "notEqual({expr}, {ivec_ty}(0))");
    } else {
        out.push('(');
        out.push_str(expr);
        out.push_str(" != 0)");
    }
}

#[inline(always)]
fn is_single_assign_op(tokens: &[Token], source: &str, idx: usize) -> bool {
    if tokens
        .get(idx)
        .is_none_or(|t| t.kind != TokenKind::Punct || t.text(source) != "=")
    {
        return false;
    }
    // Distinguish `=` from `==`.
    if tokens
        .get(idx + 1)
        .is_some_and(|t| t.kind == TokenKind::Punct && t.text(source) == "=")
    {
        return false;
    }
    true
}

/// Finds the exclusive end index of an initializer/assignment expression up to
/// a top-level `,`, `;`, or `)`.
fn find_expr_end(tokens: &[Token], source: &str, start: usize, stop_at_comma: bool) -> usize {
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut cur = start;

    while cur < tokens.len() {
        if tokens[cur].kind == TokenKind::Punct {
            match tokens[cur].text(source) {
                "(" => paren_depth += 1,
                ")" => {
                    if paren_depth == 0 {
                        return cur;
                    }
                    paren_depth -= 1;
                },
                "[" => bracket_depth += 1,
                "]" => bracket_depth = bracket_depth.saturating_sub(1),
                "{" => brace_depth += 1,
                "}" => {
                    if brace_depth == 0 {
                        return cur;
                    }
                    brace_depth -= 1;
                },
                "," if stop_at_comma
                    && paren_depth == 0
                    && bracket_depth == 0
                    && brace_depth == 0 =>
                {
                    return cur;
                },
                ";" if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                    return cur;
                },
                _ => {},
            }
        }
        cur += 1;
    }
    cur
}

/// Checks if `tokens[start..]` starts a local variable declaration such as:
/// `[const|lowp|mediump|highp]* <Type>[arr] <var1>[arr] [= init], <var2>...;`
/// and emits it while recording newly declared variable names in the active
/// lexical scope. Returns `Some(next_idx)` if matched and emitted.
fn try_rewrite_local_var_decl<'src, 'ctx>(
    tokens: &[Token],
    source: &'src str,
    start: usize,
    ctx: &BodyRewriteCtx<'ctx>,
    scopes: &mut ScopeStack<'src, 'ctx>,
    state: &mut BodyRewriteState,
    out: &mut String,
) -> Option<usize> {
    let mut cur = start;
    let mut qual_indices: Vec<usize> = Vec::new();

    while let Some(nt) = next_non_trivia(tokens, cur) {
        if tokens[nt].kind == TokenKind::Ident
            && matches!(
                tokens[nt].text(source),
                "const" | "lowp" | "mediump" | "highp"
            )
        {
            qual_indices.push(nt);
            cur = nt + 1;
        } else {
            break;
        }
    }

    let ty_idx = next_non_trivia(tokens, cur)?;
    if tokens[ty_idx].kind != TokenKind::Ident {
        return None;
    }
    let ty_text = tokens[ty_idx].text(source);
    let is_valid_type = is_glsl_builtin_type_keyword(ty_text)
        || ty_text == "gl_DepthRangeParameters"
        || (ctx.user_types.contains(ty_text) && !is_scope_shadowed(scopes, ty_text));
    if !is_valid_type {
        return None;
    }

    // Skip optional type-level array brackets (`float[2] arr = ...`).
    let mut scan = ty_idx + 1;
    let mut type_brackets: Vec<(usize, usize)> = Vec::new();
    while let Some(nt) = next_non_trivia(tokens, scan) {
        if tokens[nt].kind == TokenKind::Punct && tokens[nt].text(source) == "[" {
            let rb = find_matching_delim(tokens, source, nt, "[", "]")?;
            type_brackets.push((nt, rb));
            scan = rb + 1;
        } else {
            break;
        }
    }

    let first_var_idx = next_non_trivia(tokens, scan)?;
    if tokens[first_var_idx].kind != TokenKind::Ident {
        return None;
    }
    let first_var_name = tokens[first_var_idx].text(source);
    if is_non_type_leading_keyword(first_var_name) {
        return None;
    }
    // Reject function-call-like lookalikes (declarations never have `(` right after var name).
    if next_non_trivia(tokens, first_var_idx + 1)
        .is_some_and(|n| tokens[n].kind == TokenKind::Punct && tokens[n].text(source) == "(")
    {
        return None;
    }

    // Confirmed local variable declaration! Emit qualifiers, type, and declarators.
    for q_idx in qual_indices {
        out.push_str(tokens[q_idx].text(source));
        out.push(' ');
    }
    if ty_text == "gl_DepthRangeParameters" {
        state.uses_depth_range = true;
        out.push_str(DEPTH_RANGE_STRUCT_NAME);
    } else {
        out.push_str(ty_text);
    }
    for (lb, rb) in type_brackets {
        out.push('[');
        rewrite_body_tokens_with_scopes(&tokens[lb + 1..rb], source, ctx, scopes, state, out);
        out.push(']');
    }
    out.push(' ');

    let is_user_struct = ctx.user_types.contains(ty_text);
    let mut decl_cur = first_var_idx;
    loop {
        let Some(var_idx) = next_non_trivia(tokens, decl_cur) else {
            return Some(decl_cur);
        };
        if tokens[var_idx].kind != TokenKind::Ident {
            return Some(var_idx);
        }
        let var_name = tokens[var_idx].text(source);
        out.push_str(var_name);

        let mut after_var = var_idx + 1;
        while let Some(nt) = next_non_trivia(tokens, after_var) {
            if tokens[nt].kind == TokenKind::Punct && tokens[nt].text(source) == "[" {
                if let Some(rb) = find_matching_delim(tokens, source, nt, "[", "]") {
                    out.push('[');
                    rewrite_body_tokens_with_scopes(
                        &tokens[nt + 1..rb],
                        source,
                        ctx,
                        scopes,
                        state,
                        out,
                    );
                    out.push(']');
                    after_var = rb + 1;
                    continue;
                }
            }
            break;
        }

        // Rewrite optional initializer BEFORE adding `var_name` to scope so
        // `bool flag = flag;` resolves the RHS against the outer binding.
        if let Some(eq_idx) = next_non_trivia(tokens, after_var) {
            if is_single_assign_op(tokens, source, eq_idx) {
                out.push_str(" = ");
                let expr_end = find_expr_end(tokens, source, eq_idx + 1, true);
                rewrite_body_tokens_with_scopes(
                    &tokens[eq_idx + 1..expr_end],
                    source,
                    ctx,
                    scopes,
                    state,
                    out,
                );
                after_var = expr_end;
            }
        }

        scopes.declare(var_name, is_user_struct.then_some(ty_text));

        let Some(sep_idx) = next_non_trivia(tokens, after_var) else {
            return Some(after_var);
        };
        if tokens[sep_idx].kind == TokenKind::Punct {
            match tokens[sep_idx].text(source) {
                "," => {
                    out.push_str(", ");
                    decl_cur = sep_idx + 1;
                    continue;
                },
                ";" => {
                    out.push(';');
                    return Some(sep_idx + 1);
                },
                ")" => {
                    // `if (bool flag = u_flag)` terminates before `)`.
                    return Some(sep_idx);
                },
                _ => return Some(sep_idx),
            }
        }
        return Some(sep_idx);
    }
}

/// Walks a `.field[idx]...` chain starting from an expression of struct type
/// `start_struct_ty`. If the chain terminates at a lowered `bool`/`bvecN` field
/// on a uniform struct, emits the rewritten bool expression (or assignment) and
/// returns `Some((last_consumed_token_idx, next_token_idx))`.
fn try_rewrite_struct_bool_chain<'src, 'ctx>(
    tokens: &[Token],
    source: &'src str,
    mut base_expr: String,
    mut cur_struct_ty: String,
    mut cur_idx: usize,
    ctx: &BodyRewriteCtx<'ctx>,
    scopes: &mut ScopeStack<'src, 'ctx>,
    state: &mut BodyRewriteState,
    out: &mut String,
) -> Option<(usize, usize)> {
    loop {
        let dot_idx = next_non_trivia(tokens, cur_idx)?;
        if tokens[dot_idx].kind != TokenKind::Punct || tokens[dot_idx].text(source) != "." {
            return None;
        }
        let field_idx = next_non_trivia(tokens, dot_idx + 1)?;
        if tokens[field_idx].kind != TokenKind::Ident {
            return None;
        }
        let field_name = tokens[field_idx].text(source);
        let def = ctx.struct_defs.get(&cur_struct_ty)?;
        let field = def.fields.iter().find(|f| f.name == field_name)?;

        base_expr.push('.');
        base_expr.push_str(field_name);
        let mut last_idx = field_idx;
        let mut after_field = field_idx + 1;

        if let Some(bool_entry) = field.bool_entry {
            if !ctx.lowered_bool_structs.contains(&cur_struct_ty) {
                return None;
            }
            if bool_entry.is_array {
                let lb = next_non_trivia(tokens, after_field)?;
                let rb = find_matching_delim(tokens, source, lb, "[", "]")?;
                let mut idx_expr = String::new();
                rewrite_body_tokens_with_scopes(
                    &tokens[lb + 1..rb],
                    source,
                    ctx,
                    scopes,
                    state,
                    &mut idx_expr,
                );
                base_expr.push('[');
                base_expr.push_str(&idx_expr);
                base_expr.push(']');
                last_idx = rb;
                after_field = rb + 1;
            }
            if let Some(eq_idx) = next_non_trivia(tokens, after_field) {
                if is_single_assign_op(tokens, source, eq_idx) {
                    let rhs_end = find_expr_end(tokens, source, eq_idx + 1, true);
                    let mut rhs_out = String::new();
                    rewrite_body_tokens_with_scopes(
                        &tokens[eq_idx + 1..rhs_end],
                        source,
                        ctx,
                        scopes,
                        state,
                        &mut rhs_out,
                    );
                    let _ = write!(out, "{base_expr} = {}({rhs_out})", bool_entry.spec.int_type);
                    return Some((rhs_end.saturating_sub(1), rhs_end));
                }
            }
            emit_bool_expr(bool_entry.spec, &base_expr, out);
            return Some((last_idx, after_field));
        }

        if ctx.struct_defs.contains_key(&field.type_name) {
            if let Some(lb) = next_non_trivia(tokens, after_field) {
                if tokens[lb].kind == TokenKind::Punct && tokens[lb].text(source) == "[" {
                    if let Some(rb) = find_matching_delim(tokens, source, lb, "[", "]") {
                        let mut idx_expr = String::new();
                        rewrite_body_tokens_with_scopes(
                            &tokens[lb + 1..rb],
                            source,
                            ctx,
                            scopes,
                            state,
                            &mut idx_expr,
                        );
                        base_expr.push('[');
                        base_expr.push_str(&idx_expr);
                        base_expr.push(']');
                        after_field = rb + 1;
                    }
                }
            }
            cur_struct_ty = field.type_name.clone();
            cur_idx = after_field;
            continue;
        }

        return None;
    }
}

/// Rewrites identifier references, local declarations, UBO array bool accesses,
/// uniform struct bool accesses, extension gates, and helper calls inside shader
/// bodies and top-level statements.
fn rewrite_body_tokens<'src, 'ctx>(
    tokens: &[Token],
    source: &'src str,
    ctx: &BodyRewriteCtx<'ctx>,
    state: &mut BodyRewriteState,
    out: &mut String,
) {
    let mut scopes = ScopeStack::new(ctx.initial_shadowed, ctx.initial_local_struct_vars);
    rewrite_body_tokens_with_scopes(tokens, source, ctx, &mut scopes, state, out);
}

fn rewrite_body_tokens_with_scopes<'src, 'ctx>(
    tokens: &[Token],
    source: &'src str,
    ctx: &BodyRewriteCtx<'ctx>,
    scopes: &mut ScopeStack<'src, 'ctx>,
    state: &mut BodyRewriteState,
    out: &mut String,
) {
    let mut prev_non_trivia: Option<usize> = None;
    let mut idx = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx];
        let text = tok.text(source);

        if tok.is_trivia() || tok.kind == TokenKind::Directive {
            out.push_str(text);
            idx += 1;
            continue;
        }

        if tok.kind == TokenKind::Punct {
            if text == "{" {
                scopes.push();
            } else if text == "}" {
                scopes.pop();
            }
            out.push_str(text);
            prev_non_trivia = Some(idx);
            idx += 1;
            continue;
        }

        if tok.kind == TokenKind::Ident {
            let preceded_by_dot = prev_non_trivia.is_some_and(|p| {
                tokens[p].kind == TokenKind::Punct && tokens[p].text(source) == "."
            });
            let next_nt = next_non_trivia(tokens, idx + 1);
            let followed_by_lparen = next_nt.is_some_and(|n| {
                tokens[n].kind == TokenKind::Punct && tokens[n].text(source) == "("
            });

            if !preceded_by_dot {
                // 0a. Scope `for (...) <body>` loop-init declarations properly.
                if text == "for" && followed_by_lparen {
                    if let Some(lparen_idx) = next_nt {
                        if let Some(rparen_idx) =
                            find_matching_delim(tokens, source, lparen_idx, "(", ")")
                        {
                            out.push_str("for (");
                            scopes.push();
                            rewrite_body_tokens_with_scopes(
                                &tokens[lparen_idx + 1..rparen_idx],
                                source,
                                ctx,
                                scopes,
                                state,
                                out,
                            );
                            out.push(')');
                            if let Some(body_start) = next_non_trivia(tokens, rparen_idx + 1) {
                                out.push_str(
                                    &source[tokens[rparen_idx].end..tokens[body_start].start],
                                );
                                if tokens[body_start].kind == TokenKind::Punct
                                    && tokens[body_start].text(source) == "{"
                                {
                                    if let Some(body_end) =
                                        find_matching_delim(tokens, source, body_start, "{", "}")
                                    {
                                        rewrite_body_tokens_with_scopes(
                                            &tokens[body_start..=body_end],
                                            source,
                                            ctx,
                                            scopes,
                                            state,
                                            out,
                                        );
                                        scopes.pop();
                                        prev_non_trivia = Some(body_end);
                                        idx = body_end + 1;
                                        continue;
                                    }
                                } else {
                                    let stmt_end = find_expr_end(tokens, source, body_start, false);
                                    let end_incl = if stmt_end < tokens.len()
                                        && tokens[stmt_end].kind == TokenKind::Punct
                                        && tokens[stmt_end].text(source) == ";"
                                    {
                                        stmt_end + 1
                                    } else {
                                        stmt_end
                                    };
                                    rewrite_body_tokens_with_scopes(
                                        &tokens[body_start..end_incl],
                                        source,
                                        ctx,
                                        scopes,
                                        state,
                                        out,
                                    );
                                    scopes.pop();
                                    prev_non_trivia = Some(end_incl.saturating_sub(1));
                                    idx = end_incl;
                                    continue;
                                }
                            }
                            scopes.pop();
                            prev_non_trivia = Some(rparen_idx);
                            idx = rparen_idx + 1;
                            continue;
                        }
                    }
                }

                // 0b. Local variable declarations (builtin or user struct types,
                //     including multi-declarators): emit without corrupting var
                //     names and add them to the current lexical scope.
                if let Some(next_idx) =
                    try_rewrite_local_var_decl(tokens, source, idx, ctx, scopes, state, out)
                {
                    prev_non_trivia = Some(next_idx.saturating_sub(1));
                    idx = next_idx;
                    continue;
                }

                let shadowed_now = is_scope_shadowed(scopes, text);

                // 0c. Struct constructor for a struct with lowered `bool`/`bvecN` fields:
                //     `Light(true, vec3(1.0))` -> `Light(int(true), vec3(1.0))`.
                if followed_by_lparen && !shadowed_now && ctx.lowered_bool_structs.contains(text) {
                    if let Some(def) = ctx.struct_defs.get(text) {
                        if let Some(lparen_idx) = next_nt {
                            if let Some(rparen_idx) =
                                find_matching_delim(tokens, source, lparen_idx, "(", ")")
                            {
                                let raw_args = split_top_level_commas(
                                    &tokens[lparen_idx + 1..rparen_idx],
                                    source,
                                );
                                if raw_args.len() == def.fields.len() {
                                    out.push_str(text);
                                    out.push('(');
                                    for (arg_i, arg_slice) in raw_args.iter().enumerate() {
                                        if arg_i > 0 {
                                            out.push_str(", ");
                                        }
                                        let mut arg_out = String::new();
                                        rewrite_body_tokens_with_scopes(
                                            arg_slice,
                                            source,
                                            ctx,
                                            scopes,
                                            state,
                                            &mut arg_out,
                                        );
                                        if let Some(bool_entry) = def.fields[arg_i].bool_entry {
                                            if !bool_entry.is_array {
                                                let _ = write!(
                                                    out,
                                                    "{}({arg_out})",
                                                    bool_entry.spec.int_type
                                                );
                                                continue;
                                            }
                                        }
                                        out.push_str(&arg_out);
                                    }
                                    out.push(')');
                                    prev_non_trivia = Some(rparen_idx);
                                    idx = rparen_idx + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }

                // 1. Call to a helper function taking one or more sampler parameters:
                //    `sampleTile(u_img, uv)` -> `sampleTile(_naga_tex_u_img, _naga_smp_u_img, uv)`.
                if followed_by_lparen {
                    if let Some(sigs) = ctx.helper_sampler_sigs.get(text) {
                        if let Some(lparen_idx) = next_nt {
                            if let Some(rparen_idx) =
                                find_matching_delim(tokens, source, lparen_idx, "(", ")")
                            {
                                let raw_args = split_top_level_commas(
                                    &tokens[lparen_idx + 1..rparen_idx],
                                    source,
                                );
                                let matched_sig = sigs.iter().find(|sig| {
                                    sig.orig_param_count == raw_args.len()
                                        && sig.sampler_param_indices.iter().all(|&param_idx| {
                                            extract_single_ident(raw_args[param_idx], source)
                                                .is_some_and(|ident| {
                                                    !is_scope_shadowed(scopes, ident)
                                                        && ctx.samplers.contains_key(ident)
                                                })
                                        })
                                });
                                if let Some(sig) = matched_sig {
                                    out.push_str(text);
                                    out.push('(');
                                    for (arg_i, arg_slice) in raw_args.iter().enumerate() {
                                        if arg_i > 0 {
                                            out.push_str(", ");
                                        }
                                        if sig.sampler_param_indices.contains(&arg_i) {
                                            if let Some(ident) =
                                                extract_single_ident(arg_slice, source)
                                            {
                                                if let Some(binding) = ctx.samplers.get(ident) {
                                                    out.push_str(&binding.tex);
                                                    out.push_str(", ");
                                                    out.push_str(&binding.smp);
                                                    continue;
                                                }
                                            }
                                        }
                                        rewrite_body_tokens_with_scopes(
                                            arg_slice, source, ctx, scopes, state, out,
                                        );
                                    }
                                    out.push(')');
                                    prev_non_trivia = Some(rparen_idx);
                                    idx = rparen_idx + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }

                // 2. Legacy ESSL 100 texture lookup functions & per-shader extension enforcement.
                if ctx.dialect == ShaderDialect::Essl100
                    && followed_by_lparen
                    && !shadowed_now
                    && !ctx.user_functions.contains(text)
                {
                    if matches!(text, "dFdx" | "dFdy" | "fwidth")
                        && !ctx.shader_exts.oes_standard_derivatives
                    {
                        state.set_error(format!(
                            "ERROR: '{text}' requires #extension GL_OES_standard_derivatives : enable in WebGL 1\n"
                        ));
                    }
                    if is_essl100_texture_lod_ext_fn(text)
                        && !ctx.shader_exts.ext_shader_texture_lod
                    {
                        state.set_error(format!(
                            "ERROR: '{text}' requires #extension GL_EXT_shader_texture_lod : enable in WebGL 1\n"
                        ));
                    }
                    if let Some(mapped) = rewrite_essl100_texture_fn(text, ctx.shader_exts) {
                        out.push_str(mapped);
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                }

                // 2b. Desktop OpenGL Core (< 4.20 / < 4.00) polyfills for WebGL 2 pack/unpack built-ins.
                if ctx.dialect == ShaderDialect::Essl300Es
                    && followed_by_lparen
                    && !shadowed_now
                    && !ctx.user_functions.contains(text)
                {
                    let needs_half_snorm =
                        matches!(ctx.target_version, glsl_back::Version::Desktop(v) if v < 420);
                    let needs_unorm =
                        matches!(ctx.target_version, glsl_back::Version::Desktop(v) if v < 400);
                    let polyfill = match text {
                        "packHalf2x16" if needs_half_snorm => {
                            state.uses_pack_half_2x16 = true;
                            Some(POLYFILL_PACK_HALF_2X16)
                        },
                        "unpackHalf2x16" if needs_half_snorm => {
                            state.uses_unpack_half_2x16 = true;
                            Some(POLYFILL_UNPACK_HALF_2X16)
                        },
                        "packSnorm2x16" if needs_half_snorm => {
                            state.uses_pack_snorm_2x16 = true;
                            Some(POLYFILL_PACK_SNORM_2X16)
                        },
                        "packUnorm2x16" if needs_unorm => {
                            state.uses_pack_unorm_2x16 = true;
                            Some(POLYFILL_PACK_UNORM_2X16)
                        },
                        _ => None,
                    };
                    if let Some(helper_name) = polyfill {
                        out.push_str(helper_name);
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                }

                // 3. Direct reference to a sampler uniform or helper sampler parameter.
                if !shadowed_now {
                    if let Some(binding) = ctx.samplers.get(text) {
                        out.push_str(binding.ctor);
                        out.push('(');
                        out.push_str(&binding.tex);
                        out.push_str(", ");
                        out.push_str(&binding.smp);
                        out.push(')');
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                }

                // 4a. Named-instance UBO `bool`/`bvecN` or nested struct member access,
                //     including UBO array instances (`u_blocks[0].flag`, `u_blocks[i].flags[j]`).
                if !shadowed_now && ctx.ubo_instances.contains(text) {
                    let mut ubo_base = text.to_string();
                    let mut after_inst = idx + 1;
                    if let Some(lb) = next_nt {
                        if tokens[lb].kind == TokenKind::Punct && tokens[lb].text(source) == "[" {
                            if let Some(rb) = find_matching_delim(tokens, source, lb, "[", "]") {
                                let mut inst_idx_expr = String::new();
                                rewrite_body_tokens_with_scopes(
                                    &tokens[lb + 1..rb],
                                    source,
                                    ctx,
                                    scopes,
                                    state,
                                    &mut inst_idx_expr,
                                );
                                ubo_base = format!("{text}[{inst_idx_expr}]");
                                after_inst = rb + 1;
                            }
                        }
                    }
                    if let Some(dot_idx) = next_non_trivia(tokens, after_inst) {
                        if tokens[dot_idx].kind == TokenKind::Punct
                            && tokens[dot_idx].text(source) == "."
                        {
                            if let Some(mem_idx) = next_non_trivia(tokens, dot_idx + 1) {
                                if tokens[mem_idx].kind == TokenKind::Ident {
                                    let mem_name = tokens[mem_idx].text(source);
                                    if let Some(entry) = ctx
                                        .ubo_bool_members
                                        .get(&(text.to_string(), mem_name.to_string()))
                                    {
                                        if !entry.is_array {
                                            let full = format!("{ubo_base}.{mem_name}");
                                            emit_bool_expr(entry.spec, &full, out);
                                            prev_non_trivia = Some(mem_idx);
                                            idx = mem_idx + 1;
                                            continue;
                                        }
                                        if let Some(lb) = next_non_trivia(tokens, mem_idx + 1) {
                                            if let Some(rb) =
                                                find_matching_delim(tokens, source, lb, "[", "]")
                                            {
                                                let mut idx_expr = String::new();
                                                rewrite_body_tokens_with_scopes(
                                                    &tokens[lb + 1..rb],
                                                    source,
                                                    ctx,
                                                    scopes,
                                                    state,
                                                    &mut idx_expr,
                                                );
                                                let full =
                                                    format!("{ubo_base}.{mem_name}[{idx_expr}]");
                                                emit_bool_expr(entry.spec, &full, out);
                                                prev_non_trivia = Some(rb);
                                                idx = rb + 1;
                                                continue;
                                            }
                                        }
                                    } else if let Some(mem_struct_ty) = ctx
                                        .ubo_struct_members
                                        .get(&(text.to_string(), mem_name.to_string()))
                                    {
                                        let mut chain_base = format!("{ubo_base}.{mem_name}");
                                        let mut chain_after = mem_idx + 1;
                                        if let Some(lb) = next_non_trivia(tokens, chain_after) {
                                            if tokens[lb].kind == TokenKind::Punct
                                                && tokens[lb].text(source) == "["
                                            {
                                                if let Some(rb) = find_matching_delim(
                                                    tokens, source, lb, "[", "]",
                                                ) {
                                                    let mut idx_expr = String::new();
                                                    rewrite_body_tokens_with_scopes(
                                                        &tokens[lb + 1..rb],
                                                        source,
                                                        ctx,
                                                        scopes,
                                                        state,
                                                        &mut idx_expr,
                                                    );
                                                    chain_base.push('[');
                                                    chain_base.push_str(&idx_expr);
                                                    chain_base.push(']');
                                                    chain_after = rb + 1;
                                                }
                                            }
                                        }
                                        if let Some((last_i, next_i)) =
                                            try_rewrite_struct_bool_chain(
                                                tokens,
                                                source,
                                                chain_base,
                                                mem_struct_ty.clone(),
                                                chain_after,
                                                ctx,
                                                scopes,
                                                state,
                                                out,
                                            )
                                        {
                                            prev_non_trivia = Some(last_i);
                                            idx = next_i;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // 4b. Struct variable (default-block uniform, anonymous UBO struct member,
                //     function param, or local) accessing a lowered `bool`/`bvecN` field.
                if !ctx.lowered_bool_structs.is_empty() {
                    if let Some(struct_ty) =
                        lookup_struct_var_type(scopes, ctx.global_struct_vars, text)
                            .map(str::to_string)
                    {
                        let mut var_base = text.to_string();
                        let mut after_var = idx + 1;
                        if let Some(lb) = next_nt {
                            if tokens[lb].kind == TokenKind::Punct && tokens[lb].text(source) == "["
                            {
                                if let Some(rb) = find_matching_delim(tokens, source, lb, "[", "]")
                                {
                                    let mut idx_expr = String::new();
                                    rewrite_body_tokens_with_scopes(
                                        &tokens[lb + 1..rb],
                                        source,
                                        ctx,
                                        scopes,
                                        state,
                                        &mut idx_expr,
                                    );
                                    var_base = format!("{text}[{idx_expr}]");
                                    after_var = rb + 1;
                                }
                            }
                        }
                        if let Some((last_i, next_i)) = try_rewrite_struct_bool_chain(
                            tokens, source, var_base, struct_ty, after_var, ctx, scopes, state, out,
                        ) {
                            prev_non_trivia = Some(last_i);
                            idx = next_i;
                            continue;
                        }
                    }
                }

                // 5. Top-level `uniform bool`/`bvecN` (and anonymous UBO `bool`/`bvecN` members).
                if !shadowed_now {
                    if let Some(entry) = ctx.bool_uniforms.get(text) {
                        if !entry.is_array {
                            emit_bool_expr(entry.spec, text, out);
                            prev_non_trivia = Some(idx);
                            idx += 1;
                            continue;
                        }
                        if let Some(lbracket) = next_nt {
                            if let Some(rbracket) =
                                find_matching_delim(tokens, source, lbracket, "[", "]")
                            {
                                let mut idx_expr = String::new();
                                rewrite_body_tokens_with_scopes(
                                    &tokens[lbracket + 1..rbracket],
                                    source,
                                    ctx,
                                    scopes,
                                    state,
                                    &mut idx_expr,
                                );
                                let full = format!("{text}[{idx_expr}]");
                                emit_bool_expr(entry.spec, &full, out);
                                prev_non_trivia = Some(rbracket);
                                idx = rbracket + 1;
                                continue;
                            }
                        }
                    }
                }

                // 6. Built-in `gl_DepthRange` uniform (available in WebGL 1 & 2 VS/FS).
                if !shadowed_now && text == "gl_DepthRange" {
                    state.uses_depth_range = true;
                    out.push_str(DEPTH_RANGE_UNIFORM_NAME);
                    prev_non_trivia = Some(idx);
                    idx += 1;
                    continue;
                }
                if !shadowed_now && text == "gl_DepthRangeParameters" {
                    state.uses_depth_range = true;
                    out.push_str(DEPTH_RANGE_STRUCT_NAME);
                    prev_non_trivia = Some(idx);
                    idx += 1;
                    continue;
                }

                // 7. Legacy ESSL 100 fragment outputs & depth extension enforcement.
                if ctx.dialect == ShaderDialect::Essl100
                    && ctx.stage == naga::ShaderStage::Fragment
                    && !shadowed_now
                {
                    if text == "gl_FragColor" {
                        state.uses_frag_color = true;
                        out.push_str("_naga_gl_FragColor");
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                    if text == "gl_FragData" {
                        state.uses_frag_data = true;
                        out.push_str("_naga_gl_FragData");
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                    if text == "gl_FragDepth" {
                        state.set_error(String::from(
                            "ERROR: gl_FragDepth is not available in WebGL 1; use gl_FragDepthEXT with #extension GL_EXT_frag_depth : enable\n",
                        ));
                    }
                    if text == "gl_FragDepthEXT" {
                        if ctx.shader_exts.ext_frag_depth {
                            out.push_str("gl_FragDepth");
                            prev_non_trivia = Some(idx);
                            idx += 1;
                            continue;
                        }
                        state.set_error(String::from(
                            "ERROR: gl_FragDepthEXT requires #extension GL_EXT_frag_depth : enable in WebGL 1\n",
                        ));
                    }
                }

                // 8. WebGL 2 vertex built-ins mapped to Vulkan GLSL 450 equivalents.
                if ctx.dialect == ShaderDialect::Essl300Es
                    && ctx.stage == naga::ShaderStage::Vertex
                    && !shadowed_now
                {
                    if text == "gl_VertexID" {
                        out.push_str("int(gl_VertexIndex)");
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                    if text == "gl_InstanceID" {
                        out.push_str("int(gl_InstanceIndex)");
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                }
            }
        }

        out.push_str(text);
        prev_non_trivia = Some(idx);
        idx += 1;
    }
}

fn emit_pack_unpack_polyfills(state: &BodyRewriteState, out: &mut String) {
    if state.uses_pack_half_2x16 {
        let _ = write!(
            out,
            "uint _naga_polyfill_f32_to_f16(float val) {{\n\
             \x20   uint bits = floatBitsToUint(val);\n\
             \x20   uint s_bit = (bits >> 16u) & 0x8000u;\n\
             \x20   uint e_bits = (bits >> 23u) & 0xFFu;\n\
             \x20   uint m_bits = bits & 0x7FFFFFu;\n\
             \x20   if (e_bits == 0xFFu) {{\n\
             \x20       uint nan_bit = (m_bits != 0u) ? 0x0200u : 0u;\n\
             \x20       return s_bit | 0x7C00u | nan_bit | (m_bits >> 13u);\n\
             \x20   }}\n\
             \x20   if (e_bits > 142u) {{\n\
             \x20       return s_bit | 0x7C00u;\n\
             \x20   }}\n\
             \x20   if (e_bits < 113u) {{\n\
             \x20       if (e_bits < 103u) {{\n\
             \x20           return s_bit;\n\
             \x20       }}\n\
             \x20       uint shift = 113u - e_bits;\n\
             \x20       uint sub = (0x800000u | m_bits) >> (shift + 13u);\n\
             \x20       return s_bit | sub;\n\
             \x20   }}\n\
             \x20   uint h_exp = (e_bits - 112u) << 10u;\n\
             \x20   uint h_mant = (m_bits + 0x1000u) >> 13u;\n\
             \x20   return s_bit | (h_exp + h_mant);\n\
             }}\n\
             uint {POLYFILL_PACK_HALF_2X16}(vec2 v) {{\n\
             \x20   uint lo = _naga_polyfill_f32_to_f16(v.x);\n\
             \x20   uint hi = _naga_polyfill_f32_to_f16(v.y);\n\
             \x20   return lo | (hi << 16u);\n\
             }}\n"
        );
    }
    if state.uses_unpack_half_2x16 {
        let _ = write!(
            out,
            "float _naga_polyfill_f16_to_f32(uint h) {{\n\
             \x20   uint s_bit = (h & 0x8000u) << 16u;\n\
             \x20   uint e_bits = (h >> 10u) & 0x1Fu;\n\
             \x20   uint m_bits = h & 0x03FFu;\n\
             \x20   if (e_bits == 0u) {{\n\
             \x20       if (m_bits == 0u) {{\n\
             \x20           return uintBitsToFloat(s_bit);\n\
             \x20       }}\n\
             \x20       float val = float(m_bits) * 5.960464477539063e-8;\n\
             \x20       return (s_bit != 0u) ? -val : val;\n\
             \x20   }}\n\
             \x20   if (e_bits == 0x1Fu) {{\n\
             \x20       uint f_mant = m_bits << 13u;\n\
             \x20       return uintBitsToFloat(s_bit | 0x7F800000u | f_mant);\n\
             \x20   }}\n\
             \x20   uint f_exp = (e_bits + 112u) << 23u;\n\
             \x20   uint f_mant = m_bits << 13u;\n\
             \x20   return uintBitsToFloat(s_bit | f_exp | f_mant);\n\
             }}\n\
             vec2 {POLYFILL_UNPACK_HALF_2X16}(uint v) {{\n\
             \x20   return vec2(_naga_polyfill_f16_to_f32(v & 0xFFFFu), _naga_polyfill_f16_to_f32(v >> 16u));\n\
             }}\n"
        );
    }
    if state.uses_pack_snorm_2x16 {
        let _ = write!(
            out,
            "uint {POLYFILL_PACK_SNORM_2X16}(vec2 v) {{\n\
             \x20   ivec2 iv = ivec2(round(clamp(v, vec2(-1.0), vec2(1.0)) * 32767.0));\n\
             \x20   uint lo = uint(iv.x) & 0xFFFFu;\n\
             \x20   uint hi = (uint(iv.y) & 0xFFFFu) << 16u;\n\
             \x20   return lo | hi;\n\
             }}\n"
        );
    }
    if state.uses_pack_unorm_2x16 {
        let _ = write!(
            out,
            "uint {POLYFILL_PACK_UNORM_2X16}(vec2 v) {{\n\
             \x20   uvec2 uv = uvec2(round(clamp(v, vec2(0.0), vec2(1.0)) * 65535.0));\n\
             \x20   uint lo = uv.x & 0xFFFFu;\n\
             \x20   uint hi = (uv.y & 0xFFFFu) << 16u;\n\
             \x20   return lo | hi;\n\
             }}\n"
        );
    }
}

fn collect_reachable_structs(
    roots: &FxHashSet<String>,
    struct_defs: &FxHashMap<String, StructDefInfo>,
) -> FxHashSet<String> {
    let mut visited = FxHashSet::default();
    let mut worklist: Vec<String> = roots.iter().cloned().collect();
    while let Some(name) = worklist.pop() {
        if !visited.insert(name.clone()) {
            continue;
        }
        if let Some(def) = struct_defs.get(&name) {
            for field in &def.fields {
                if struct_defs.contains_key(&field.type_name) && !visited.contains(&field.type_name)
                {
                    worklist.push(field.type_name.clone());
                }
            }
        }
    }
    visited
}

/// Scans a complete top-level statement starting at `start`, returning the
/// exclusive end token index (consuming the terminating `;` or matching `}`).
fn find_top_level_stmt_end(tokens: &[Token], source: &str, start: usize) -> usize {
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut cur = start;

    while cur < tokens.len() {
        if tokens[cur].kind == TokenKind::Punct {
            match tokens[cur].text(source) {
                "{" => brace_depth += 1,
                "}" => {
                    if brace_depth > 0 {
                        brace_depth -= 1;
                        if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                            return cur + 1;
                        }
                    } else {
                        return cur + 1;
                    }
                },
                "(" => paren_depth += 1,
                ")" => paren_depth = paren_depth.saturating_sub(1),
                "[" => bracket_depth += 1,
                "]" => bracket_depth = bracket_depth.saturating_sub(1),
                ";" if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                    return cur + 1;
                },
                _ => {},
            }
        }
        cur += 1;
    }
    cur
}

/// Attempts to parse top-level `const [lowp|mediump|highp] (int|uint) NAME = <const-expr>, ...;`
/// declarations and record foldable constant integer values into `const_ints`.
fn try_collect_top_level_const_ints(
    tokens: &[Token],
    source: &str,
    start: usize,
    const_ints: &mut FxHashMap<String, i64>,
) -> Option<usize> {
    let mut cur = start;
    let mut has_const = false;
    while let Some(nt) = next_non_trivia(tokens, cur) {
        if tokens[nt].kind != TokenKind::Ident {
            break;
        }
        match tokens[nt].text(source) {
            "const" => {
                has_const = true;
                cur = nt + 1;
            },
            "lowp" | "mediump" | "highp" => {
                cur = nt + 1;
            },
            _ => break,
        }
    }
    if !has_const {
        return None;
    }
    let ty_idx = next_non_trivia(tokens, cur)?;
    if tokens[ty_idx].kind != TokenKind::Ident
        || !matches!(tokens[ty_idx].text(source), "int" | "uint")
    {
        return None;
    }

    let mut scan = ty_idx + 1;
    loop {
        let name_idx = next_non_trivia(tokens, scan)?;
        if tokens[name_idx].kind != TokenKind::Ident {
            return None;
        }
        let name = tokens[name_idx].text(source).to_string();
        let eq_idx = next_non_trivia(tokens, name_idx + 1)?;
        if !is_single_assign_op(tokens, source, eq_idx) {
            return None;
        }
        let expr_end = find_expr_end(tokens, source, eq_idx + 1, true);
        if let Ok(Some(val)) =
            eval_const_int_expr(&tokens[eq_idx + 1..expr_end], source, const_ints)
        {
            const_ints.insert(name, val);
        }
        let sep_idx = next_non_trivia(tokens, expr_end)?;
        if tokens[sep_idx].kind == TokenKind::Punct {
            match tokens[sep_idx].text(source) {
                "," => {
                    scan = sep_idx + 1;
                    continue;
                },
                ";" => return Some(sep_idx + 1),
                _ => return None,
            }
        }
        return None;
    }
}

fn preprocess_webgl_glsl(
    raw_source: &str,
    stage: naga::ShaderStage,
    webgl_version: WebGLVersion,
    extensions: WebGLExtensionFlags,
    target_version: glsl_back::Version,
) -> Result<PreprocessedShader, String> {
    // Phase 0: Run full GLSL conditional / macro preprocessor (`#version`, `#extension`,
    // `#if`/`#ifdef`/`#ifndef`/`#elif`/`#else`/`#endif`, `#define`, `#undef`, `#error`)
    // before Phase 1/2 so dead branches are stripped and macros expand accurately.
    let pp = run_glsl_preprocessor(raw_source, webgl_version, extensions)?;
    let dialect = pp.dialect;
    let shader_exts = pp.shader_exts;

    // Mangle GLSL 450-only keywords (`sample`, `buffer`, `shared`, `noperspective`, ...)
    // that are valid user identifiers in ESSL 100/300 es, leaving `layout(...)` intact.
    let (normalized, kw_mangle_prefix, tokens) = mangle_glsl450_only_keywords(&pp.source);

    // Phase 1: Pre-scan top-level declarations for constant ints, structs (named,
    // inline, and anonymous), explicit locations/bindings, sampler uniforms,
    // boolean uniforms, UBO blocks, and helper functions taking sampler parameters.
    let mut const_ints: FxHashMap<String, i64> = FxHashMap::default();
    let mut struct_defs: FxHashMap<String, StructDefInfo> = FxHashMap::default();
    let mut user_types: FxHashSet<String> = FxHashSet::default();
    let mut user_functions: FxHashSet<String> = FxHashSet::default();
    let mut anon_struct_names: FxHashMap<usize, String> = FxHashMap::default();
    let anon_struct_prefix = choose_unique_prefix_for_source(&normalized, "_naga_anon_struct_");
    let mut next_anon_struct_id = 0usize;

    let mut default_uniform_root_structs: FxHashSet<String> = FxHashSet::default();
    let mut ubo_root_structs: FxHashSet<String> = FxHashSet::default();
    let mut global_struct_vars: FxHashMap<String, String> = FxHashMap::default();

    let mut used_in_locations: FxHashSet<u32> = FxHashSet::default();
    let mut used_out_locations: FxHashSet<u32> = FxHashSet::default();
    let mut used_bindings: FxHashSet<u32> = FxHashSet::default();
    let mut global_samplers: FxHashMap<String, SamplerRef> = FxHashMap::default();
    let mut bool_uniforms: FxHashMap<String, BoolUniformEntry> = FxHashMap::default();
    let mut ubo_instances: FxHashSet<String> = FxHashSet::default();
    let mut ubo_bool_members: FxHashMap<(String, String), BoolUniformEntry> = FxHashMap::default();
    let mut ubo_struct_members: FxHashMap<(String, String), String> = FxHashMap::default();
    let mut helper_sampler_sigs: FxHashMap<String, Vec<HelperSamplerSig>> = FxHashMap::default();

    {
        let mut idx = 0usize;
        let mut brace_depth = 0usize;
        let mut paren_depth = 0usize;
        while idx < tokens.len() {
            let tok = tokens[idx];
            if tok.is_trivia() || tok.kind == TokenKind::Directive {
                idx += 1;
                continue;
            }
            if tok.kind == TokenKind::Punct {
                match tok.text(&normalized) {
                    "{" => brace_depth += 1,
                    "}" => brace_depth = brace_depth.saturating_sub(1),
                    "(" => paren_depth += 1,
                    ")" => paren_depth = paren_depth.saturating_sub(1),
                    _ => {},
                }
                idx += 1;
                continue;
            }

            if brace_depth == 0 && paren_depth == 0 && tok.kind == TokenKind::Ident {
                let text = tok.text(&normalized);

                // Collect top-level `const int` / `const uint` values for const-expr array sizes.
                if matches!(text, "const" | "lowp" | "mediump" | "highp") {
                    if let Some(after_const) =
                        try_collect_top_level_const_ints(&tokens, &normalized, idx, &mut const_ints)
                    {
                        idx = after_const;
                        continue;
                    }
                }

                // Collect top-level `struct [Name] { ... } [vars];` definitions.
                if text == "struct" {
                    if let Some((opt_name, open_brace, close_brace, end_idx)) =
                        find_struct_def_end(&tokens, &normalized, idx + 1)
                    {
                        let struct_name = match opt_name {
                            Some(n) => n,
                            None => {
                                let synth = format!("{anon_struct_prefix}{next_anon_struct_id}");
                                next_anon_struct_id += 1;
                                anon_struct_names.insert(idx, synth.clone());
                                synth
                            },
                        };
                        let raw_members =
                            &normalized[tokens[open_brace].end..tokens[close_brace].start];
                        let def = parse_struct_members(raw_members, &const_ints);
                        struct_defs.insert(struct_name.clone(), def);
                        user_types.insert(struct_name.clone());

                        // Record any trailing top-level variables declared right after `}`.
                        let mut tail_scan = close_brace + 1;
                        while let Some(nt) = next_non_trivia(&tokens, tail_scan) {
                            if tokens[nt].kind == TokenKind::Punct
                                && tokens[nt].text(&normalized) == ";"
                            {
                                break;
                            }
                            if tokens[nt].kind == TokenKind::Ident {
                                let var_name = tokens[nt].text(&normalized).to_string();
                                global_struct_vars.insert(var_name, struct_name.clone());
                                let (_, _, after_arr) =
                                    parse_array_suffix(&tokens, &normalized, nt + 1, &const_ints);
                                tail_scan = find_expr_end(&tokens, &normalized, after_arr, true);
                                if let Some(sep) = next_non_trivia(&tokens, tail_scan) {
                                    if tokens[sep].kind == TokenKind::Punct
                                        && tokens[sep].text(&normalized) == ","
                                    {
                                        tail_scan = sep + 1;
                                        continue;
                                    }
                                }
                                break;
                            }
                            tail_scan = nt + 1;
                        }
                        idx = end_idx;
                        continue;
                    }
                }

                let quals = parse_top_level_qualifiers(&tokens, &normalized, idx, &const_ints)?;
                if let Some(storage) = quals.storage {
                    if let Some(binding) = quals.layout.as_ref().and_then(|l| l.binding) {
                        used_bindings.insert(binding);
                    }
                    if storage == StorageKind::Uniform {
                        if let Some((open_brace, close_brace, end_idx)) =
                            find_ubo_block_end(&tokens, &normalized, quals.next_idx)
                        {
                            let raw_members =
                                &normalized[tokens[open_brace].end..tokens[close_brace].start];
                            let ubo_info =
                                rewrite_ubo_members(raw_members, &const_ints, &kw_mangle_prefix)?;
                            let (inst_name, _) = parse_ubo_instance_tail(
                                &tokens,
                                &normalized,
                                close_brace,
                                end_idx,
                                &const_ints,
                            );
                            if let Some(ref inst) = inst_name {
                                ubo_instances.insert(inst.clone());
                            }
                            for (mem_name, entry) in ubo_info.bool_members {
                                if let Some(ref inst) = inst_name {
                                    ubo_bool_members.insert((inst.clone(), mem_name), entry);
                                } else {
                                    bool_uniforms.insert(mem_name, entry);
                                }
                            }
                            for (mem_name, mem_ty) in ubo_info.struct_members {
                                ubo_root_structs.insert(mem_ty.clone());
                                if let Some(ref inst) = inst_name {
                                    ubo_struct_members.insert((inst.clone(), mem_name), mem_ty);
                                } else {
                                    global_struct_vars.insert(mem_name, mem_ty);
                                }
                            }
                            idx = end_idx;
                            continue;
                        }
                        if let Some((parsed_ty, decls, end_idx)) = parse_typed_declarators(
                            &tokens,
                            &normalized,
                            quals.next_idx,
                            &const_ints,
                        ) {
                            let ty_name = match parsed_ty {
                                ParsedType::Named(name) => name,
                                ParsedType::InlineStruct {
                                    name,
                                    raw_members,
                                    struct_tok_idx,
                                } => {
                                    let synth_name = match name {
                                        Some(n) => n,
                                        None => {
                                            let synth = format!(
                                                "{anon_struct_prefix}{next_anon_struct_id}"
                                            );
                                            next_anon_struct_id += 1;
                                            anon_struct_names.insert(struct_tok_idx, synth.clone());
                                            synth
                                        },
                                    };
                                    let def = parse_struct_members(&raw_members, &const_ints);
                                    struct_defs.insert(synth_name.clone(), def);
                                    user_types.insert(synth_name.clone());
                                    synth_name
                                },
                            };
                            if let Some(spec) = sampler_spec(&ty_name) {
                                for decl in decls {
                                    global_samplers.insert(
                                        decl.name.clone(),
                                        SamplerRef {
                                            tex: format!("_naga_tex_{}", decl.name),
                                            smp: format!("_naga_smp_{}", decl.name),
                                            ctor: spec.constructor,
                                        },
                                    );
                                }
                            } else if let Some(spec) = bool_uniform_spec(&ty_name) {
                                for decl in decls {
                                    bool_uniforms.insert(
                                        decl.name,
                                        BoolUniformEntry {
                                            spec,
                                            is_array: !decl.array_suffix.is_empty(),
                                        },
                                    );
                                }
                            } else if !is_glsl_builtin_type_keyword(&ty_name) {
                                default_uniform_root_structs.insert(ty_name.clone());
                                for decl in decls {
                                    global_struct_vars.insert(decl.name, ty_name.clone());
                                }
                            }
                            idx = end_idx;
                            continue;
                        }
                    } else if let Some((ParsedType::Named(ty), decls, end_idx)) =
                        parse_typed_declarators(&tokens, &normalized, quals.next_idx, &const_ints)
                    {
                        for decl in &decls {
                            let _ = decl.array_len.resolve_interface_len()?;
                        }
                        if let Some(loc) = quals.layout.as_ref().and_then(|l| l.location) {
                            let first_span = if let Some(decl) = decls.first() {
                                let elem_count = decl.array_len.resolve_interface_len()?;
                                if let Some(mspec) = matrix_io_spec(&ty) {
                                    elem_count.checked_mul(mspec.cols).ok_or_else(|| {
                                        String::from(
                                            "ERROR: Interface matrix slot count overflow\n",
                                        )
                                    })?
                                } else {
                                    elem_count
                                }
                            } else {
                                1
                            };
                            let target_set = match storage {
                                StorageKind::Attribute | StorageKind::In => &mut used_in_locations,
                                StorageKind::Out => &mut used_out_locations,
                                StorageKind::Varying => {
                                    if stage == naga::ShaderStage::Vertex {
                                        &mut used_out_locations
                                    } else {
                                        &mut used_in_locations
                                    }
                                },
                                StorageKind::Uniform => unreachable!(),
                            };
                            reserve_explicit_slots(
                                target_set,
                                loc,
                                first_span,
                                MAX_INTERFACE_LOCATION,
                            )?;
                        }
                        idx = end_idx;
                        continue;
                    }
                } else if let Some(header) =
                    parse_top_level_function_header(&tokens, &normalized, idx, &const_ints)
                {
                    user_functions.insert(header.name.clone());
                    let sampler_param_indices: Vec<usize> = header
                        .params
                        .iter()
                        .enumerate()
                        .filter_map(|(i, p)| p.sampler.map(|_| i))
                        .collect();
                    if !sampler_param_indices.is_empty() {
                        let sig = HelperSamplerSig {
                            orig_param_count: header.params.len(),
                            sampler_param_indices,
                        };
                        let entry = helper_sampler_sigs.entry(header.name.clone()).or_default();
                        if !entry.contains(&sig) {
                            entry.push(sig);
                        }
                    }
                    if header.is_definition {
                        if let Some(close_brace) = find_matching_delim(
                            &tokens,
                            &normalized,
                            header.body_or_semi_idx,
                            "{",
                            "}",
                        ) {
                            idx = close_brace + 1;
                            continue;
                        }
                    } else {
                        idx = header.body_or_semi_idx + 1;
                        continue;
                    }
                } else if user_types.contains(text) {
                    // Record top-level non-uniform struct variables (`MyStruct g;` or `MyStruct g = ...;`).
                    let (_, _, after_ty_arr) =
                        parse_array_suffix(&tokens, &normalized, idx + 1, &const_ints);
                    if let Some(first_var) = next_non_trivia(&tokens, after_ty_arr) {
                        if tokens[first_var].kind == TokenKind::Ident
                            && !is_non_type_leading_keyword(tokens[first_var].text(&normalized))
                        {
                            let mut decl_scan = first_var;
                            while let Some(var_idx) = next_non_trivia(&tokens, decl_scan) {
                                if tokens[var_idx].kind != TokenKind::Ident {
                                    break;
                                }
                                let var_name = tokens[var_idx].text(&normalized).to_string();
                                global_struct_vars.insert(var_name, text.to_string());
                                let (_, _, after_arr) = parse_array_suffix(
                                    &tokens,
                                    &normalized,
                                    var_idx + 1,
                                    &const_ints,
                                );
                                let next_sep = find_expr_end(&tokens, &normalized, after_arr, true);
                                if let Some(sep) = next_non_trivia(&tokens, next_sep) {
                                    if tokens[sep].kind == TokenKind::Punct {
                                        if tokens[sep].text(&normalized) == "," {
                                            decl_scan = sep + 1;
                                            continue;
                                        }
                                        if tokens[sep].text(&normalized) == ";" {
                                            idx = sep + 1;
                                            break;
                                        }
                                    }
                                }
                                break;
                            }
                            continue;
                        }
                    }
                }
            }
            idx += 1;
        }
    }

    // Determine which user structs are transitively used by default-block uniforms
    // or UBOs and contain `bool`/`bvecN` fields needing lowering through Naga.
    let default_uniform_structs =
        collect_reachable_structs(&default_uniform_root_structs, &struct_defs);
    let ubo_structs = collect_reachable_structs(&ubo_root_structs, &struct_defs);
    let mut lowered_bool_structs: FxHashSet<String> = FxHashSet::default();
    let mut restore_bool_structs: FxHashMap<String, FxHashMap<String, BoolUniformEntry>> =
        FxHashMap::default();
    for (struct_name, def) in &struct_defs {
        let in_default_uniform = default_uniform_structs.contains(struct_name);
        let in_ubo = ubo_structs.contains(struct_name);
        if !in_default_uniform && !in_ubo {
            continue;
        }
        let bool_fields: FxHashMap<String, BoolUniformEntry> = def
            .fields
            .iter()
            .filter_map(|f| f.bool_entry.map(|entry| (f.name.clone(), entry)))
            .collect();
        if !bool_fields.is_empty() {
            lowered_bool_structs.insert(struct_name.clone());
            if in_default_uniform {
                restore_bool_structs.insert(struct_name.clone(), bool_fields);
            }
        }
    }

    // Phase 2: Emit rewritten GLSL 450 core body + build `SymbolTable`.
    let mut symbols = SymbolTable {
        kw_mangle_prefix: kw_mangle_prefix.clone(),
        restore_bool_structs,
        ..Default::default()
    };
    let mut next_in_location = 0u32;
    let mut next_out_location = 0u32;
    let mut next_binding = 0u32;
    let mut rewrite_state = BodyRewriteState::default();
    let mut matrix_inputs: Vec<MatrixIoVar> = Vec::new();
    let mut matrix_outputs: Vec<MatrixIoVar> = Vec::new();
    let empty_shadowed: FxHashSet<String> = FxHashSet::default();
    let empty_local_structs: FxHashMap<String, String> = FxHashMap::default();
    let mut default_ubo_packing = String::from("std140");
    let mut default_ubo_matrix_order: Option<String> = None;

    let mut body = String::with_capacity(normalized.len() + 256);
    let mut idx = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx];

        if tok.is_trivia() || tok.kind == TokenKind::Directive {
            body.push_str(tok.text(&normalized));
            idx += 1;
            continue;
        }

        if brace_depth == 0 && paren_depth == 0 && tok.kind == TokenKind::Ident {
            // Handle top-level `struct [Name] { ... } [vars];` definitions: strip member
            // precision qualifiers (unsupported by Naga's struct parser), give anonymous
            // structs a synthetic name so Naga accepts them, and lower `bool`/`bvecN`
            // fields on uniform structs.
            if tok.text(&normalized) == "struct" {
                if let Some((opt_name, open_brace, close_brace, end_idx)) =
                    find_struct_def_end(&tokens, &normalized, idx + 1)
                {
                    let struct_name = opt_name
                        .or_else(|| anon_struct_names.get(&idx).cloned())
                        .unwrap_or_else(|| format!("{anon_struct_prefix}{idx}"));
                    let raw_members =
                        &normalized[tokens[open_brace].end..tokens[close_brace].start];
                    let lower_bools = lowered_bool_structs.contains(&struct_name);
                    let clean_members =
                        rewrite_struct_members(raw_members, lower_bools, &const_ints);
                    let tail = &normalized[tokens[close_brace].end..tokens[end_idx - 1].end];
                    let _ = write!(body, "struct {struct_name} {{{clean_members}}}{tail}");
                    idx = end_idx;
                    continue;
                }
            }

            // Handle `precision <qual> <type>;` statements.
            if tok.text(&normalized) == "precision" {
                if let Some(p_idx) = next_non_trivia(&tokens, idx + 1) {
                    if let Some(t_idx) = next_non_trivia(&tokens, p_idx + 1) {
                        if let Some(semi_idx) = next_non_trivia(&tokens, t_idx + 1) {
                            if tokens[p_idx].kind == TokenKind::Ident
                                && matches!(
                                    tokens[p_idx].text(&normalized),
                                    "lowp" | "mediump" | "highp"
                                )
                                && tokens[t_idx].kind == TokenKind::Ident
                                && tokens[semi_idx].kind == TokenKind::Punct
                                && tokens[semi_idx].text(&normalized) == ";"
                            {
                                let prec_ty = tokens[t_idx].text(&normalized);
                                if prec_ty != "float"
                                    && prec_ty != "int"
                                    && (sampler_spec(prec_ty).is_some()
                                        || prec_ty.starts_with("image")
                                        || prec_ty == "atomic_uint")
                                {
                                    body.push_str("/* stripped sampler precision */");
                                    idx = semi_idx + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }

            let quals = parse_top_level_qualifiers(&tokens, &normalized, idx, &const_ints)?;
            if let Some(storage) = quals.storage {
                // Handle standalone `layout(std140, row_major) uniform;` or `layout(...) in/out;`.
                if let Some(next_tok_idx) = next_non_trivia(&tokens, quals.next_idx) {
                    if tokens[next_tok_idx].kind == TokenKind::Punct
                        && tokens[next_tok_idx].text(&normalized) == ";"
                    {
                        if storage == StorageKind::Uniform {
                            if let Some(ref layout) = quals.layout {
                                for item in &layout.other_items {
                                    match item.as_str() {
                                        "std140" | "shared" | "packed" => {
                                            default_ubo_packing = item.clone();
                                        },
                                        "row_major" | "column_major" => {
                                            default_ubo_matrix_order = Some(item.clone());
                                        },
                                        _ => {},
                                    }
                                }
                            }
                            body.push_str("/* stripped default uniform layout */");
                        } else {
                            body.push_str(&normalized[tok.start..tokens[next_tok_idx].end]);
                        }
                        idx = next_tok_idx + 1;
                        continue;
                    }
                }

                // Enforce WebGL dialect/stage rules for ESSL 100 keywords.
                match storage {
                    StorageKind::Attribute => {
                        if dialect != ShaderDialect::Essl100 || stage != naga::ShaderStage::Vertex {
                            return Err(String::from(
                                "ERROR: 'attribute' is only valid in WebGL 1 (ESSL 100) vertex shaders\n",
                            ));
                        }
                    },
                    StorageKind::Varying => {
                        if dialect != ShaderDialect::Essl100 {
                            return Err(String::from(
                                "ERROR: 'varying' is not valid in GLSL ES 3.00\n",
                            ));
                        }
                    },
                    _ => {},
                }

                match storage {
                    StorageKind::Uniform => {
                        // Sub-case 1: Uniform Interface Block (WebGL 2 UBO).
                        if let Some((open_brace, close_brace, end_idx)) =
                            find_ubo_block_end(&tokens, &normalized, quals.next_idx)
                        {
                            let binding = match quals.layout.as_ref().and_then(|l| l.binding) {
                                Some(b) => b,
                                None => alloc_free_slots(
                                    &mut used_bindings,
                                    &mut next_binding,
                                    1,
                                    MAX_BINDING_SLOT,
                                )?,
                            };
                            let set = quals.layout.as_ref().and_then(|l| l.set).unwrap_or(0);
                            let mut out_layout_items: Vec<String> = quals
                                .layout
                                .as_ref()
                                .map(|l| {
                                    l.other_items
                                        .iter()
                                        .filter(|item| item.as_str() != "std430")
                                        .cloned()
                                        .collect()
                                })
                                .unwrap_or_default();
                            if !out_layout_items
                                .iter()
                                .any(|item| matches!(item.as_str(), "std140" | "shared" | "packed"))
                            {
                                out_layout_items.insert(0, default_ubo_packing.clone());
                            }
                            if !out_layout_items
                                .iter()
                                .any(|item| matches!(item.as_str(), "row_major" | "column_major"))
                            {
                                if let Some(ref def_order) = default_ubo_matrix_order {
                                    out_layout_items.push(def_order.clone());
                                }
                            }
                            let layout_prefix = out_layout_items.join(", ");

                            let block_header_start =
                                next_non_trivia(&tokens, quals.next_idx).unwrap_or(quals.next_idx);
                            let block_name = normalized
                                [tokens[block_header_start].start..tokens[open_brace].start]
                                .trim();
                            let raw_members =
                                &normalized[tokens[open_brace].end..tokens[close_brace].start];
                            let ubo_info =
                                rewrite_ubo_members(raw_members, &const_ints, &kw_mangle_prefix)?;
                            let (instance_name, array_suffix) = parse_ubo_instance_tail(
                                &tokens,
                                &normalized,
                                close_brace,
                                end_idx,
                                &const_ints,
                            );
                            let tail =
                                &normalized[tokens[close_brace].end..tokens[end_idx - 1].end];

                            // Feed `std430` to Naga's GLSL parser so 2-row matrices
                            // (`mat2`, `mat2x2`, `mat3x2`, `mat4x2`) inside WebGL 2 UBOs
                            // bypass Naga's `UnsupportedMatrixWithTwoRowsInStd140` error;
                            // Naga's GLSL backend and our postprocessor emit valid
                            // `layout(std140[, row_major])` (or user packing) for the target driver.
                            let _ = write!(
                                body,
                                "layout(std430, set = {set}, binding = {binding}) uniform {block_name} {{{}}}{tail}",
                                ubo_info.source
                            );
                            symbols.ubo_blocks.push(UboBlockBinding {
                                set,
                                binding,
                                block_name: unmangle_keyword(block_name, &kw_mangle_prefix)
                                    .to_string(),
                                instance_name: instance_name.map(|inst| {
                                    unmangle_keyword(&inst, &kw_mangle_prefix).to_string()
                                }),
                                array_suffix,
                                layout_prefix,
                                member_matrix_layouts: ubo_info.matrix_layouts,
                            });
                            idx = end_idx;
                            continue;
                        }

                        // Sub-case 2 & 3: Sampler uniform or default-block uniform (including
                        // inline named/anonymous `uniform struct [S] { ... } a, b;`).
                        if let Some((parsed_ty, decls, end_idx)) = parse_typed_declarators(
                            &tokens,
                            &normalized,
                            quals.next_idx,
                            &const_ints,
                        ) {
                            let ty_name = match parsed_ty {
                                ParsedType::Named(name) => name,
                                ParsedType::InlineStruct {
                                    name,
                                    raw_members,
                                    struct_tok_idx,
                                } => {
                                    let hoisted_name = name
                                        .or_else(|| anon_struct_names.get(&struct_tok_idx).cloned())
                                        .unwrap_or_else(|| {
                                            format!("{anon_struct_prefix}{struct_tok_idx}")
                                        });
                                    let lower_bools = lowered_bool_structs.contains(&hoisted_name);
                                    let clean_members = rewrite_struct_members(
                                        &raw_members,
                                        lower_bools,
                                        &const_ints,
                                    );
                                    // Hoist the inline struct ONCE before all declarators.
                                    let _ = writeln!(
                                        body,
                                        "struct {hoisted_name} {{{clean_members}}};"
                                    );
                                    hoisted_name
                                },
                            };

                            if let Some(spec) = sampler_spec(&ty_name) {
                                for decl in decls {
                                    if !decl.array_suffix.is_empty() {
                                        return Err(format!(
                                            "ERROR: Sampler array '{}' is not supported by the naga GLSL backend\n",
                                            unmangle_keyword(&decl.name, &kw_mangle_prefix)
                                        ));
                                    }
                                    let tex_binding = alloc_free_slots(
                                        &mut used_bindings,
                                        &mut next_binding,
                                        1,
                                        MAX_BINDING_SLOT,
                                    )?;
                                    let smp_binding = alloc_free_slots(
                                        &mut used_bindings,
                                        &mut next_binding,
                                        1,
                                        MAX_BINDING_SLOT,
                                    )?;
                                    let _ = write!(
                                        body,
                                        "layout(set = 0, binding = {tex_binding}) uniform {} _naga_tex_{};\n\
                                         layout(set = 0, binding = {smp_binding}) uniform {} _naga_smp_{};",
                                        spec.texture_type, decl.name, spec.sampler_type, decl.name,
                                    );
                                    symbols.samplers.push(SamplerBinding {
                                        tex_binding,
                                        orig_name: unmangle_keyword(&decl.name, &kw_mangle_prefix)
                                            .to_string(),
                                    });
                                }
                                idx = end_idx;
                                continue;
                            }

                            let bool_spec = bool_uniform_spec(&ty_name);
                            let emitted_ty = bool_spec
                                .map(|spec| spec.int_type)
                                .unwrap_or(ty_name.as_str());
                            let prec_prefix = quals
                                .precision
                                .as_ref()
                                .map(|p| format!("{p} "))
                                .unwrap_or_default();
                            for (decl_i, decl) in decls.into_iter().enumerate() {
                                let binding = if decl_i == 0 {
                                    match quals.layout.as_ref().and_then(|l| l.binding) {
                                        Some(b) => b,
                                        None => alloc_free_slots(
                                            &mut used_bindings,
                                            &mut next_binding,
                                            1,
                                            MAX_BINDING_SLOT,
                                        )?,
                                    }
                                } else {
                                    alloc_free_slots(
                                        &mut used_bindings,
                                        &mut next_binding,
                                        1,
                                        MAX_BINDING_SLOT,
                                    )?
                                };
                                let set = quals.layout.as_ref().and_then(|l| l.set).unwrap_or(0);
                                if decl_i > 0 {
                                    body.push('\n');
                                }
                                let _ = write!(
                                    body,
                                    "layout(set = {set}, binding = {binding}) uniform {prec_prefix}{emitted_ty} {}{};",
                                    decl.name, decl.array_suffix
                                );
                                symbols.default_uniforms.push(DefaultUniformBinding {
                                    set,
                                    binding,
                                    orig_name: unmangle_keyword(&decl.name, &kw_mangle_prefix)
                                        .to_string(),
                                    bool_entry: bool_spec.map(|spec| BoolUniformEntry {
                                        spec,
                                        is_array: !decl.array_suffix.is_empty(),
                                    }),
                                });
                            }
                            idx = end_idx;
                            continue;
                        }
                    },
                    StorageKind::Attribute
                    | StorageKind::Varying
                    | StorageKind::In
                    | StorageKind::Out => {
                        if let Some((ParsedType::Named(ty), decls, end_idx)) =
                            parse_typed_declarators(
                                &tokens,
                                &normalized,
                                quals.next_idx,
                                &const_ints,
                            )
                        {
                            let is_input = match storage {
                                StorageKind::Attribute | StorageKind::In => true,
                                StorageKind::Out => false,
                                StorageKind::Varying => stage == naga::ShaderStage::Fragment,
                                StorageKind::Uniform => unreachable!(),
                            };
                            let dir_kw = if is_input { "in" } else { "out" };
                            let interp_prefix = quals
                                .interpolation
                                .as_ref()
                                .map(|q| format!("{q} "))
                                .unwrap_or_default();
                            let sampling_prefix = quals
                                .sampling
                                .as_ref()
                                .map(|q| format!("{q} "))
                                .unwrap_or_default();
                            let prec_prefix = quals
                                .precision
                                .as_ref()
                                .map(|p| format!("{p} "))
                                .unwrap_or_default();
                            // Intentionally omit `invariant` on interface declarations:
                            // naga's GLSL frontend only consumes `invariant` on standalone
                            // `invariant gl_Position;` statements and flags it as an unused
                            // qualifier on `out` variable declarations.
                            let _ = quals.has_invariant;

                            for (decl_i, decl) in decls.into_iter().enumerate() {
                                let explicit_loc = if decl_i == 0 {
                                    quals.layout.as_ref().and_then(|l| l.location)
                                } else {
                                    None
                                };
                                let elem_count = decl.array_len.resolve_interface_len()?;

                                // Lower matrix vertex attributes / varyings (`mat2`, `mat3`,
                                // `mat4`, etc.) into 2/3/4 consecutive `vecN` location slots
                                // because Naga IR only marks scalars/vectors `IO_SHAREABLE`.
                                if decl.array_suffix.is_empty() {
                                    if let Some(mspec) = matrix_io_spec(&ty) {
                                        let (base_location, is_explicit) = match explicit_loc {
                                            Some(loc) => {
                                                let set = if is_input {
                                                    &mut used_in_locations
                                                } else {
                                                    &mut used_out_locations
                                                };
                                                reserve_explicit_slots(
                                                    set,
                                                    loc,
                                                    mspec.cols,
                                                    MAX_INTERFACE_LOCATION,
                                                )?;
                                                (loc, true)
                                            },
                                            None => {
                                                let loc = if is_input {
                                                    alloc_free_slots(
                                                        &mut used_in_locations,
                                                        &mut next_in_location,
                                                        mspec.cols,
                                                        MAX_INTERFACE_LOCATION,
                                                    )?
                                                } else {
                                                    alloc_free_slots(
                                                        &mut used_out_locations,
                                                        &mut next_out_location,
                                                        mspec.cols,
                                                        MAX_INTERFACE_LOCATION,
                                                    )?
                                                };
                                                (loc, false)
                                            },
                                        };
                                        if decl_i > 0 {
                                            body.push('\n');
                                        }
                                        for col in 0..mspec.cols {
                                            let slot = base_location.checked_add(col).ok_or_else(
                                                || {
                                                    String::from(
                                                        "ERROR: Matrix location slot overflow\n",
                                                    )
                                                },
                                            )?;
                                            let _ = writeln!(
                                                body,
                                                "layout(location = {slot}) {interp_prefix}{sampling_prefix}{dir_kw} {prec_prefix}{} {}_col{col};",
                                                mspec.col_vec_type, decl.name,
                                            );
                                        }
                                        let _ = write!(
                                            body,
                                            "{prec_prefix}{} {};",
                                            mspec.mat_type, decl.name
                                        );

                                        let mat_var = MatrixIoVar {
                                            orig_name: decl.name.clone(),
                                            mat_type: mspec.mat_type,
                                            cols: mspec.cols,
                                        };
                                        let mat_binding = MatrixLocationBinding {
                                            base_location,
                                            cols: mspec.cols,
                                            orig_name: unmangle_keyword(
                                                &decl.name,
                                                &kw_mangle_prefix,
                                            )
                                            .to_string(),
                                            mat_type: mspec.mat_type,
                                            explicit_location: is_explicit,
                                        };
                                        if is_input {
                                            matrix_inputs.push(mat_var);
                                            symbols.matrix_inputs.push(mat_binding);
                                        } else {
                                            matrix_outputs.push(mat_var);
                                            symbols.matrix_outputs.push(mat_binding);
                                        }
                                        continue;
                                    }
                                }

                                let slot_span = if let Some(mspec) = matrix_io_spec(&ty) {
                                    elem_count.checked_mul(mspec.cols).ok_or_else(|| {
                                        String::from("ERROR: Interface array slot count overflow\n")
                                    })?
                                } else {
                                    elem_count
                                };
                                if slot_span > MAX_INTERFACE_ARRAY_LEN {
                                    return Err(format!(
                                        "ERROR: Interface slot span {slot_span} exceeds maximum supported limit ({MAX_INTERFACE_ARRAY_LEN})\n"
                                    ));
                                }

                                let (location, is_explicit) = match explicit_loc {
                                    Some(loc) => {
                                        let set = if is_input {
                                            &mut used_in_locations
                                        } else {
                                            &mut used_out_locations
                                        };
                                        reserve_explicit_slots(
                                            set,
                                            loc,
                                            slot_span,
                                            MAX_INTERFACE_LOCATION,
                                        )?;
                                        (loc, true)
                                    },
                                    None => {
                                        let loc = if is_input {
                                            alloc_free_slots(
                                                &mut used_in_locations,
                                                &mut next_in_location,
                                                slot_span,
                                                MAX_INTERFACE_LOCATION,
                                            )?
                                        } else {
                                            alloc_free_slots(
                                                &mut used_out_locations,
                                                &mut next_out_location,
                                                slot_span,
                                                MAX_INTERFACE_LOCATION,
                                            )?
                                        };
                                        (loc, false)
                                    },
                                };

                                if decl_i > 0 {
                                    body.push('\n');
                                }
                                let _ = write!(
                                    body,
                                    "layout(location = {location}) {interp_prefix}{sampling_prefix}{dir_kw} {prec_prefix}{ty} {}{};",
                                    decl.name, decl.array_suffix
                                );

                                let entry = LocationBinding {
                                    location,
                                    orig_name: unmangle_keyword(&decl.name, &kw_mangle_prefix)
                                        .to_string(),
                                    explicit_location: is_explicit,
                                    array_len: elem_count,
                                    is_builtin_frag_output: false,
                                };
                                if is_input {
                                    symbols.inputs.push(entry);
                                } else {
                                    symbols.outputs.push(entry);
                                }
                            }
                            idx = end_idx;
                            continue;
                        }
                    },
                }
            } else if let Some(header) =
                parse_top_level_function_header(&tokens, &normalized, idx, &const_ints)
            {
                let param_names: FxHashSet<&str> = header
                    .params
                    .iter()
                    .filter_map(|p| p.name.as_deref())
                    .collect();

                let mut emitted_params: Vec<String> = Vec::new();
                let mut local_samplers = global_samplers.clone();
                let mut local_shadowed: FxHashSet<String> = FxHashSet::default();
                let mut local_struct_vars: FxHashMap<String, String> = FxHashMap::default();

                for param in &header.params {
                    if let Some(spec) = param.sampler {
                        if let Some(ref pname) = param.name {
                            let tex_name = if param_names.contains(format!("{pname}_tex").as_str())
                            {
                                format!("_naga_tex_{pname}")
                            } else {
                                format!("{pname}_tex")
                            };
                            let smp_name = if param_names.contains(format!("{pname}_smp").as_str())
                            {
                                format!("_naga_smp_{pname}")
                            } else {
                                format!("{pname}_smp")
                            };
                            emitted_params.push(format!(
                                "{} {tex_name}, {} {smp_name}",
                                spec.texture_type, spec.sampler_type
                            ));
                            local_samplers.insert(
                                pname.clone(),
                                SamplerRef {
                                    tex: tex_name,
                                    smp: smp_name,
                                    ctor: spec.constructor,
                                },
                            );
                        } else {
                            emitted_params
                                .push(format!("{}, {}", spec.texture_type, spec.sampler_type));
                        }
                    } else {
                        let qual_prefix =
                            param.qualifier.map(|q| format!("{q} ")).unwrap_or_default();
                        let ty_str = if param.ty == "gl_DepthRangeParameters" {
                            rewrite_state.uses_depth_range = true;
                            DEPTH_RANGE_STRUCT_NAME
                        } else {
                            param.ty.as_str()
                        };
                        let name_part = match param.name.as_deref() {
                            Some(pname) => {
                                local_samplers.remove(pname);
                                local_shadowed.insert(pname.to_string());
                                if user_types.contains(&param.ty) {
                                    local_struct_vars.insert(pname.to_string(), param.ty.clone());
                                }
                                format!(" {pname}{}", param.name_array_suffix)
                            },
                            None => String::new(),
                        };
                        emitted_params.push(format!(
                            "{qual_prefix}{ty_str}{}{name_part}",
                            param.type_array_suffix
                        ));
                    }
                }

                let ret_ty = if header.return_type == "gl_DepthRangeParameters" {
                    rewrite_state.uses_depth_range = true;
                    DEPTH_RANGE_STRUCT_NAME
                } else {
                    header.return_type.as_str()
                };

                if !header.is_definition {
                    let _ = write!(
                        body,
                        "{ret_ty}{} {}({});",
                        header.return_array_suffix,
                        header.name,
                        emitted_params.join(", ")
                    );
                    idx = header.body_or_semi_idx + 1;
                    continue;
                }

                if let Some(close_brace) =
                    find_matching_delim(&tokens, &normalized, header.body_or_semi_idx, "{", "}")
                {
                    let fn_ctx = BodyRewriteCtx {
                        dialect,
                        stage,
                        shader_exts,
                        target_version,
                        samplers: &local_samplers,
                        bool_uniforms: &bool_uniforms,
                        ubo_instances: &ubo_instances,
                        ubo_bool_members: &ubo_bool_members,
                        ubo_struct_members: &ubo_struct_members,
                        struct_defs: &struct_defs,
                        lowered_bool_structs: &lowered_bool_structs,
                        global_struct_vars: &global_struct_vars,
                        user_types: &user_types,
                        user_functions: &user_functions,
                        helper_sampler_sigs: &helper_sampler_sigs,
                        initial_shadowed: &local_shadowed,
                        initial_local_struct_vars: &local_struct_vars,
                    };

                    if header.name == "main"
                        && header.params.is_empty()
                        && (!matrix_inputs.is_empty() || !matrix_outputs.is_empty())
                    {
                        let mut rewritten_inner = String::new();
                        rewrite_body_tokens(
                            &tokens[header.body_or_semi_idx + 1..close_brace],
                            &normalized,
                            &fn_ctx,
                            &mut rewrite_state,
                            &mut rewritten_inner,
                        );

                        let mut reconstruct_stmts = String::new();
                        for mat in &matrix_inputs {
                            let _ = write!(
                                reconstruct_stmts,
                                "    {} = {}(",
                                mat.orig_name, mat.mat_type
                            );
                            for c in 0..mat.cols {
                                if c > 0 {
                                    reconstruct_stmts.push_str(", ");
                                }
                                let _ = write!(reconstruct_stmts, "{}_col{c}", mat.orig_name);
                            }
                            reconstruct_stmts.push_str(");\n");
                        }

                        if matrix_outputs.is_empty() {
                            body.push_str("void main() {\n");
                            body.push_str(&reconstruct_stmts);
                            body.push_str(&rewritten_inner);
                            body.push('}');
                        } else {
                            body.push_str("void _naga_webgl_main() {");
                            body.push_str(&rewritten_inner);
                            body.push_str("}\nvoid main() {\n");
                            body.push_str(&reconstruct_stmts);
                            body.push_str("    _naga_webgl_main();\n");
                            for mat in &matrix_outputs {
                                for col in 0..mat.cols {
                                    let _ = writeln!(
                                        body,
                                        "    {}_col{col} = {}[{col}];",
                                        mat.orig_name, mat.orig_name
                                    );
                                }
                            }
                            body.push('}');
                        }
                    } else {
                        let _ = write!(
                            body,
                            "{ret_ty}{} {}({}) ",
                            header.return_array_suffix,
                            header.name,
                            emitted_params.join(", ")
                        );
                        rewrite_body_tokens(
                            &tokens[header.body_or_semi_idx..=close_brace],
                            &normalized,
                            &fn_ctx,
                            &mut rewrite_state,
                            &mut body,
                        );
                    }
                    idx = close_brace + 1;
                    continue;
                }
            }
        }

        // Complete top-level statement (consts, global initializers, `invariant gl_Position;`,
        // fallback blocks) — NEVER pass single-token slices so member accesses like
        // `vec4 g = u_mat.color;` and UBO/array/call initializers keep full token context.
        let global_ctx = BodyRewriteCtx {
            dialect,
            stage,
            shader_exts,
            target_version,
            samplers: &global_samplers,
            bool_uniforms: &bool_uniforms,
            ubo_instances: &ubo_instances,
            ubo_bool_members: &ubo_bool_members,
            ubo_struct_members: &ubo_struct_members,
            struct_defs: &struct_defs,
            lowered_bool_structs: &lowered_bool_structs,
            global_struct_vars: &global_struct_vars,
            user_types: &user_types,
            user_functions: &user_functions,
            helper_sampler_sigs: &helper_sampler_sigs,
            initial_shadowed: &empty_shadowed,
            initial_local_struct_vars: &empty_local_structs,
        };
        if tok.kind == TokenKind::Punct {
            match tok.text(&normalized) {
                "{" => {
                    let block_end = find_top_level_stmt_end(&tokens, &normalized, idx);
                    rewrite_body_tokens(
                        &tokens[idx..block_end],
                        &normalized,
                        &global_ctx,
                        &mut rewrite_state,
                        &mut body,
                    );
                    idx = block_end;
                    continue;
                },
                "}" => brace_depth = brace_depth.saturating_sub(1),
                "(" => paren_depth += 1,
                ")" => paren_depth = paren_depth.saturating_sub(1),
                _ => {},
            }
            body.push_str(tok.text(&normalized));
            idx += 1;
            continue;
        }

        let stmt_end = find_top_level_stmt_end(&tokens, &normalized, idx);
        rewrite_body_tokens(
            &tokens[idx..stmt_end],
            &normalized,
            &global_ctx,
            &mut rewrite_state,
            &mut body,
        );
        idx = stmt_end;
    }

    if let Some(err) = rewrite_state.error {
        return Err(err);
    }

    if rewrite_state.uses_frag_color && rewrite_state.uses_frag_data {
        return Err(String::from(
            "ERROR: Shader cannot statically reference both gl_FragColor and gl_FragData\n",
        ));
    }

    let mut final_source = String::with_capacity(body.len() + 256);
    final_source.push_str("#version 450 core\n");
    if rewrite_state.uses_depth_range {
        let depth_binding =
            alloc_free_slots(&mut used_bindings, &mut next_binding, 1, MAX_BINDING_SLOT)?;
        symbols.depth_range_binding = Some(depth_binding);
        let _ = writeln!(
            final_source,
            "struct {DEPTH_RANGE_STRUCT_NAME} {{\n    float near;\n    float far;\n    float diff;\n}};\n\
             layout(set = 0, binding = {depth_binding}) uniform {DEPTH_RANGE_STRUCT_NAME} {DEPTH_RANGE_UNIFORM_NAME};"
        );
    }
    if rewrite_state.uses_frag_color {
        final_source.push_str("layout(location = 0) out vec4 _naga_gl_FragColor;\n");
        symbols.outputs.push(LocationBinding {
            location: 0,
            orig_name: String::from("webgl_FragColor"),
            explicit_location: true,
            array_len: 1,
            is_builtin_frag_output: true,
        });
    } else if rewrite_state.uses_frag_data {
        let draw_buffers = extensions
            .max_draw_buffers
            .clamp(1, MAX_INTERFACE_ARRAY_LEN);
        let _ = writeln!(
            final_source,
            "layout(location = 0) out vec4 _naga_gl_FragData[{draw_buffers}];"
        );
        symbols.outputs.push(LocationBinding {
            location: 0,
            orig_name: String::from("webgl_FragData"),
            explicit_location: true,
            array_len: draw_buffers,
            is_builtin_frag_output: true,
        });
    }
    emit_pack_unpack_polyfills(&rewrite_state, &mut final_source);
    final_source.push_str(&body);

    Ok(PreprocessedShader {
        source: final_source,
        symbols,
    })
}

/// Replaces whole-identifier matches using a lookup table so prefixes like
/// `_p2vs_location1` never match `_p2vs_location10`.
fn replace_identifiers<'a>(
    source: &'a str,
    replacements: &FxHashMap<String, String>,
) -> Cow<'a, str> {
    if replacements.is_empty() {
        return Cow::Borrowed(source);
    }
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out: Option<String> = None;
    let mut copied_until = 0usize;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &source[start..i];
            if let Some(replacement) = replacements.get(ident) {
                let buf = out.get_or_insert_with(|| String::with_capacity(source.len()));
                buf.push_str(&source[copied_until..start]);
                buf.push_str(replacement);
                copied_until = i;
            }
        } else {
            let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&source[copied_until..]);
            Cow::Owned(buf)
        },
        None => Cow::Borrowed(source),
    }
}

struct NagaStructBlock {
    name: String,
    start_line: usize,
    end_line: usize,
    body_lines: String,
}

fn parse_naga_struct_blocks(lines: &[&str]) -> Vec<NagaStructBlock> {
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if let Some(rest) = trimmed.strip_prefix("struct ") {
            if let Some(raw_name) = rest.strip_suffix(" {") {
                let name = raw_name.trim();
                if !name.is_empty() && !name.contains(char::is_whitespace) {
                    let start_line = i;
                    let mut body_lines = String::new();
                    i += 1;
                    while i < lines.len() {
                        if lines[i].trim() == "};" {
                            blocks.push(NagaStructBlock {
                                name: name.to_string(),
                                start_line,
                                end_line: i,
                                body_lines,
                            });
                            break;
                        }
                        body_lines.push_str(lines[i]);
                        i += 1;
                    }
                }
            }
        }
        i += 1;
    }
    blocks
}

enum MatrixDeclAction {
    Keep,
    Drop,
    Replace(String),
}

fn split_io_decl_words<'a>(
    after_layout: &'a str,
    words_buf: &mut [&'a str; 8],
) -> Option<(usize, usize)> {
    let mut word_count = 0usize;
    let mut dir_idx = None;
    for word in after_layout.split_whitespace() {
        if word_count == words_buf.len() {
            return None;
        }
        if dir_idx.is_none() && (word == "in" || word == "out") {
            dir_idx = Some(word_count);
        }
        words_buf[word_count] = word;
        word_count += 1;
    }
    let dir_idx = dir_idx?;
    if word_count != dir_idx + 3 {
        return None;
    }
    Some((dir_idx, word_count))
}

fn rewrite_matrix_io_decl_line(
    trimmed: &str,
    col0_map: &FxHashMap<String, &MatrixLocationBinding>,
    drop_cols: &FxHashSet<String>,
) -> MatrixDeclAction {
    if col0_map.is_empty() && drop_cols.is_empty() {
        return MatrixDeclAction::Keep;
    }
    let Some(no_semi) = trimmed.strip_suffix(';') else {
        return MatrixDeclAction::Keep;
    };
    let (had_layout, after_layout) = if let Some(rest) = no_semi.strip_prefix("layout(") {
        let Some(close_idx) = rest.find(") ") else {
            return MatrixDeclAction::Keep;
        };
        (true, &rest[close_idx + 2..])
    } else {
        (false, no_semi)
    };
    let mut words_buf = [""; 8];
    let Some((dir_idx, word_count)) = split_io_decl_words(after_layout, &mut words_buf) else {
        return MatrixDeclAction::Keep;
    };
    let words = &words_buf[..word_count];
    let var_name = words[dir_idx + 2];
    if drop_cols.contains(var_name) {
        return MatrixDeclAction::Drop;
    }
    let Some(mat) = col0_map.get(var_name) else {
        return MatrixDeclAction::Keep;
    };
    let mut rebuilt = String::with_capacity(trimmed.len() + 16);
    if had_layout && mat.explicit_location {
        let _ = write!(rebuilt, "layout(location = {}) ", mat.base_location);
    }
    for &qual in &words[..dir_idx] {
        rebuilt.push_str(qual);
        rebuilt.push(' ');
    }
    rebuilt.push_str(words[dir_idx]);
    rebuilt.push(' ');
    rebuilt.push_str(mat.mat_type);
    rebuilt.push(' ');
    rebuilt.push_str(SERVO_GLSL_NAME_PREFIX);
    rebuilt.push_str(&mat.orig_name);
    rebuilt.push(';');
    MatrixDeclAction::Replace(rebuilt)
}

struct ArrayIoCollapse {
    base_location: u32,
    array_len: u32,
    target_base: String,
    keep_layout: bool,
}

fn rewrite_array_io_decl_line(
    trimmed: &str,
    elem0_map: &FxHashMap<String, ArrayIoCollapse>,
    drop_elems: &FxHashSet<String>,
) -> MatrixDeclAction {
    if elem0_map.is_empty() && drop_elems.is_empty() {
        return MatrixDeclAction::Keep;
    }
    let Some(no_semi) = trimmed.strip_suffix(';') else {
        return MatrixDeclAction::Keep;
    };
    let (had_layout, after_layout) = if let Some(rest) = no_semi.strip_prefix("layout(") {
        let Some(close_idx) = rest.find(") ") else {
            return MatrixDeclAction::Keep;
        };
        (true, &rest[close_idx + 2..])
    } else {
        (false, no_semi)
    };
    let mut words_buf = [""; 8];
    let Some((dir_idx, word_count)) = split_io_decl_words(after_layout, &mut words_buf) else {
        return MatrixDeclAction::Keep;
    };
    let words = &words_buf[..word_count];
    let var_name = words[dir_idx + 2];
    if drop_elems.contains(var_name) {
        return MatrixDeclAction::Drop;
    }
    let Some(arr) = elem0_map.get(var_name) else {
        return MatrixDeclAction::Keep;
    };
    let mut rebuilt = String::with_capacity(trimmed.len() + 16);
    if had_layout && arr.keep_layout {
        let _ = write!(rebuilt, "layout(location = {}) ", arr.base_location);
    }
    for &qual in &words[..dir_idx] {
        rebuilt.push_str(qual);
        rebuilt.push(' ');
    }
    rebuilt.push_str(words[dir_idx]);
    rebuilt.push(' ');
    rebuilt.push_str(words[dir_idx + 1]);
    rebuilt.push(' ');
    rebuilt.push_str(&arr.target_base);
    let _ = write!(rebuilt, "[{}];", arr.array_len);
    MatrixDeclAction::Replace(rebuilt)
}

/// Extracts `(leading_indent, type_word, member_ident, array_suffix, trailing_newline)`
/// from a Naga-emitted struct member line (`    int _naga_sm_3_0_m[2];\n`).
fn parse_naga_struct_member_line(line: &str) -> Option<(&str, &str, &str, &str, &str)> {
    let newline = if line.ends_with('\n') { "\n" } else { "" };
    let without_nl = line.strip_suffix('\n').unwrap_or(line);
    let trimmed_start = without_nl.trim_start();
    let indent_len = without_nl.len() - trimmed_start.len();
    let indent = &without_nl[..indent_len];
    let no_semi = trimmed_start.trim_end().strip_suffix(';')?;
    let mut parts = no_semi.split_whitespace();
    let ty_word = parts.next()?;
    let decl_word = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (ident, arr_suffix) = match decl_word.find('[') {
        Some(pos) => (&decl_word[..pos], &decl_word[pos..]),
        None => (decl_word, ""),
    };
    Some((indent, ty_word, ident, arr_suffix, newline))
}

/// Injects per-member `layout(row_major)` / `layout(column_major)` qualifiers
/// onto matching UBO block members emitted by Naga.
fn apply_ubo_member_matrix_layouts<'a>(
    body_lines: &'a str,
    member_layouts: &FxHashMap<String, String>,
    member_renames: &FxHashMap<String, String>,
) -> Cow<'a, str> {
    if member_layouts.is_empty() {
        return Cow::Borrowed(body_lines);
    }
    let mut out = String::with_capacity(body_lines.len() + 64);
    for line in body_lines.split_inclusive('\n') {
        if let Some((indent, ty_word, ident, arr_suffix, newline)) =
            parse_naga_struct_member_line(line)
        {
            if let Some(target_name) = member_renames.get(ident) {
                let orig_name = target_name
                    .strip_prefix(SERVO_GLSL_NAME_PREFIX)
                    .unwrap_or(target_name.as_str());
                if let Some(order) = member_layouts.get(orig_name) {
                    let _ = write!(
                        out,
                        "{indent}layout({order}) {ty_word} {ident}{arr_suffix};{newline}"
                    );
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    Cow::Owned(out)
}

/// Wraps indexed accesses to default-block `uniform bool[]`/`bvecN[]` arrays:
/// `_group_0_binding_1_fs[idx]` -> `int(_uu_flags[idx])`.
fn wrap_indexed_bool_uniform_arrays<'a>(
    source: &'a str,
    bool_arrays: &FxHashMap<String, (&'static str, String)>,
) -> Cow<'a, str> {
    if bool_arrays.is_empty() {
        return Cow::Borrowed(source);
    }
    let tokens = tokenize(source);
    let mut out = String::with_capacity(source.len() + 64);
    wrap_indexed_bool_uniform_arrays_slice(&tokens, source, bool_arrays, &mut out);
    Cow::Owned(out)
}

fn wrap_indexed_bool_uniform_arrays_slice(
    tokens: &[Token],
    source: &str,
    bool_arrays: &FxHashMap<String, (&'static str, String)>,
    out: &mut String,
) {
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok.kind == TokenKind::Ident {
            let text = tok.text(source);
            if let Some((int_ty, target_name)) = bool_arrays.get(text) {
                if let Some(lb) = next_non_trivia(tokens, idx + 1) {
                    if tokens[lb].kind == TokenKind::Punct && tokens[lb].text(source) == "[" {
                        if let Some(rb) = find_matching_delim(tokens, source, lb, "[", "]") {
                            let _ = write!(out, "{int_ty}({target_name}[");
                            wrap_indexed_bool_uniform_arrays_slice(
                                &tokens[lb + 1..rb],
                                source,
                                bool_arrays,
                                out,
                            );
                            out.push_str("])");
                            idx = rb + 1;
                            continue;
                        }
                    }
                }
            }
        }
        out.push_str(tok.text(source));
        idx += 1;
    }
}

fn find_emitted_postfix_start(emitted: &[(TokenKind, Cow<'_, str>)]) -> Option<usize> {
    let mut pos = emitted.len();
    while pos > 0
        && matches!(
            emitted[pos - 1].0,
            TokenKind::Whitespace | TokenKind::Comment
        )
    {
        pos -= 1;
    }
    if pos == 0 {
        return None;
    }
    let mut expr_start = pos;
    loop {
        while pos > 0
            && matches!(
                emitted[pos - 1].0,
                TokenKind::Whitespace | TokenKind::Comment
            )
        {
            pos -= 1;
        }
        if pos == 0 {
            break;
        }
        let (kind, ref text) = emitted[pos - 1];
        if kind == TokenKind::Ident {
            expr_start = pos - 1;
            pos -= 1;
        } else if kind == TokenKind::Punct && (text == "]" || text == ")") {
            let (close_ch, open_ch) = if text == "]" { ("]", "[") } else { (")", "(") };
            let mut depth = 1usize;
            let mut scan = pos - 1;
            while scan > 0 && depth > 0 {
                scan -= 1;
                if emitted[scan].0 == TokenKind::Punct {
                    if emitted[scan].1 == close_ch {
                        depth += 1;
                    } else if emitted[scan].1 == open_ch {
                        depth -= 1;
                    }
                }
            }
            if depth != 0 {
                break;
            }
            expr_start = scan;
            pos = scan;
            if text == ")" {
                // Only continue backwards into a callee identifier if the preceding
                // non-trivia token is NOT a control-flow keyword like `return` / `if`.
                let mut prev_tok = pos;
                while prev_tok > 0
                    && matches!(
                        emitted[prev_tok - 1].0,
                        TokenKind::Whitespace | TokenKind::Comment
                    )
                {
                    prev_tok -= 1;
                }
                if prev_tok > 0
                    && emitted[prev_tok - 1].0 == TokenKind::Ident
                    && is_non_type_leading_keyword(&emitted[prev_tok - 1].1)
                {
                    break;
                }
            }
            continue;
        } else {
            break;
        }
        let mut prev = pos;
        while prev > 0
            && matches!(
                emitted[prev - 1].0,
                TokenKind::Whitespace | TokenKind::Comment
            )
        {
            prev -= 1;
        }
        if prev > 0 && emitted[prev - 1].0 == TokenKind::Punct && emitted[prev - 1].1 == "." {
            pos = prev - 1;
            continue;
        }
        break;
    }
    Some(expr_start)
}

fn rewrite_int_array_ctor_to_bool(arg_str: &str, spec: BoolUniformSpec) -> String {
    let trimmed = arg_str.trim();
    let Some(after_ty) = trimmed.strip_prefix(spec.int_type) else {
        return arg_str.to_string();
    };
    let tokens = tokenize(after_ty);
    let Some(lb) = next_non_trivia(&tokens, 0) else {
        return arg_str.to_string();
    };
    if tokens[lb].kind != TokenKind::Punct || tokens[lb].text(after_ty) != "[" {
        return arg_str.to_string();
    }
    let Some(rb) = find_matching_delim(&tokens, after_ty, lb, "[", "]") else {
        return arg_str.to_string();
    };
    let Some(lp) = next_non_trivia(&tokens, rb + 1) else {
        return arg_str.to_string();
    };
    if tokens[lp].kind != TokenKind::Punct || tokens[lp].text(after_ty) != "(" {
        return arg_str.to_string();
    }
    let Some(rp) = find_matching_delim(&tokens, after_ty, lp, "(", ")") else {
        return arg_str.to_string();
    };
    let dim_slice = &after_ty[tokens[lb].start..tokens[rb].end];
    let elems = split_top_level_commas(&tokens[lp + 1..rp], after_ty);
    let mut out = format!("{}{dim_slice}(", spec.bool_type);
    for (i, elem) in elems.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let elem_str: String = elem.iter().map(|t| t.text(after_ty)).collect();
        let _ = write!(out, "{}({})", spec.bool_type, elem_str.trim());
    }
    out.push(')');
    out
}

/// Rewrites uses of restored `bool`/`bvecN` fields on default-block uniform structs
/// in Naga's output bodies:
/// - Reads `<expr>.<sentinel>` (or `[idx]`) -> `int(<expr>._u<field>[idx])`
/// - Writes `<expr>.<sentinel> = <rhs>` -> `<expr>._u<field> = bool(<rhs>)`
/// - Struct constructors `S(0, ...)` -> `S(bool(0), ...)`
fn rewrite_restored_bool_struct_uses<'a>(
    source: &'a str,
    restored_bool_members: &FxHashMap<String, RestoredBoolMember>,
    restored_struct_ctors: &FxHashMap<String, Vec<Option<RestoredBoolMember>>>,
) -> Cow<'a, str> {
    if restored_bool_members.is_empty() && restored_struct_ctors.is_empty() {
        return Cow::Borrowed(source);
    }
    let tokens = tokenize(source);
    let emitted = rewrite_restored_bool_struct_slice(
        &tokens,
        source,
        restored_bool_members,
        restored_struct_ctors,
    );
    let mut out = String::with_capacity(source.len() + 64);
    for (_, text) in emitted {
        out.push_str(text.as_ref());
    }
    Cow::Owned(out)
}

fn rewrite_restored_bool_struct_slice<'src>(
    tokens: &[Token],
    source: &'src str,
    restored_bool_members: &FxHashMap<String, RestoredBoolMember>,
    restored_struct_ctors: &FxHashMap<String, Vec<Option<RestoredBoolMember>>>,
) -> Vec<(TokenKind, Cow<'src, str>)> {
    let mut emitted: Vec<(TokenKind, Cow<'src, str>)> = Vec::with_capacity(tokens.len());
    let mut idx = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx];
        let text = tok.text(source);

        // 1. Member access `.<sentinel>` on a restored bool struct field.
        if tok.kind == TokenKind::Punct && text == "." {
            if let Some(mem_idx) = next_non_trivia(tokens, idx + 1) {
                if tokens[mem_idx].kind == TokenKind::Ident {
                    let mem_name = tokens[mem_idx].text(source);
                    if let Some(info) = restored_bool_members.get(mem_name) {
                        if let Some(expr_start) = find_emitted_postfix_start(&emitted) {
                            let mut base_expr = String::new();
                            for (_, piece) in emitted.drain(expr_start..) {
                                base_expr.push_str(piece.as_ref());
                            }
                            let trimmed_base = base_expr.trim_end();
                            let mut full_expr = format!("{trimmed_base}.{}", info.target_name);
                            let mut next_i = mem_idx + 1;

                            if info.is_array {
                                if let Some(lb) = next_non_trivia(tokens, next_i) {
                                    if tokens[lb].kind == TokenKind::Punct
                                        && tokens[lb].text(source) == "["
                                    {
                                        if let Some(rb) =
                                            find_matching_delim(tokens, source, lb, "[", "]")
                                        {
                                            let inner_emitted = rewrite_restored_bool_struct_slice(
                                                &tokens[lb + 1..rb],
                                                source,
                                                restored_bool_members,
                                                restored_struct_ctors,
                                            );
                                            full_expr.push('[');
                                            for (_, p) in inner_emitted {
                                                full_expr.push_str(p.as_ref());
                                            }
                                            full_expr.push(']');
                                            next_i = rb + 1;
                                        }
                                    }
                                }
                            }

                            if let Some(eq_idx) = next_non_trivia(tokens, next_i) {
                                if is_single_assign_op(tokens, source, eq_idx) {
                                    let rhs_end = find_expr_end(tokens, source, eq_idx + 1, false);
                                    let rhs_emitted = rewrite_restored_bool_struct_slice(
                                        &tokens[eq_idx + 1..rhs_end],
                                        source,
                                        restored_bool_members,
                                        restored_struct_ctors,
                                    );
                                    let mut rhs_str = String::new();
                                    for (_, p) in rhs_emitted {
                                        rhs_str.push_str(p.as_ref());
                                    }
                                    let assign_str = format!(
                                        "{full_expr} = {}({})",
                                        info.spec.bool_type,
                                        rhs_str.trim()
                                    );
                                    emitted.push((TokenKind::Ident, Cow::Owned(assign_str)));
                                    idx = rhs_end;
                                    continue;
                                }
                            }

                            let wrapped = format!("{}({full_expr})", info.spec.int_type);
                            emitted.push((TokenKind::Ident, Cow::Owned(wrapped)));
                            idx = next_i;
                            continue;
                        }
                    }
                }
            }
        }

        // 2. Constructor call `StructName(a0, a1, ...)` for a restored bool struct.
        if tok.kind == TokenKind::Ident {
            if let Some(field_specs) = restored_struct_ctors.get(text) {
                if let Some(lp) = next_non_trivia(tokens, idx + 1) {
                    if tokens[lp].kind == TokenKind::Punct && tokens[lp].text(source) == "(" {
                        if let Some(rp) = find_matching_delim(tokens, source, lp, "(", ")") {
                            let raw_args = split_top_level_commas(&tokens[lp + 1..rp], source);
                            if raw_args.len() == field_specs.len() {
                                let mut ctor_str = format!("{text}(");
                                for (arg_i, arg_slice) in raw_args.iter().enumerate() {
                                    if arg_i > 0 {
                                        ctor_str.push_str(", ");
                                    }
                                    let arg_emitted = rewrite_restored_bool_struct_slice(
                                        arg_slice,
                                        source,
                                        restored_bool_members,
                                        restored_struct_ctors,
                                    );
                                    let mut arg_str = String::new();
                                    for (_, p) in arg_emitted {
                                        arg_str.push_str(p.as_ref());
                                    }
                                    if let Some(info) = &field_specs[arg_i] {
                                        if info.is_array {
                                            ctor_str.push_str(&rewrite_int_array_ctor_to_bool(
                                                &arg_str, info.spec,
                                            ));
                                        } else {
                                            let _ = write!(
                                                ctor_str,
                                                "{}({})",
                                                info.spec.bool_type,
                                                arg_str.trim()
                                            );
                                        }
                                    } else {
                                        ctor_str.push_str(arg_str.trim());
                                    }
                                }
                                ctor_str.push(')');
                                emitted.push((TokenKind::Ident, Cow::Owned(ctor_str)));
                                idx = rp + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        emitted.push((tok.kind, Cow::Borrowed(text)));
        idx += 1;
    }

    emitted
}

fn is_naga_baked_ident(ident: &str) -> bool {
    let Some(digits) = ident.strip_prefix("_e") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a Naga baked SSA struct-load statement inside a function body:
/// `    <StructType> _e12 = <rhs>;`
fn parse_baked_struct_load_line(trimmed: &str) -> Option<(&str, &str, &str)> {
    let no_semi = trimmed.strip_suffix(';')?;
    let (lhs, rhs) = no_semi.split_once(" = ")?;
    let mut lhs_parts = lhs.split_whitespace();
    let ty_name = lhs_parts.next()?;
    let var_name = lhs_parts.next()?;
    if lhs_parts.next().is_some() || !is_naga_baked_ident(var_name) {
        return None;
    }
    Some((ty_name, var_name, rhs.trim()))
}

fn leading_ident(expr: &str) -> Option<&str> {
    let trimmed = expr.trim_start();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return None;
    }
    let mut i = 1usize;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    Some(&trimmed[..i])
}

/// Strips whole-identifier `<naga_var>.` prefixes used when Naga accesses
/// members of an anonymous WebGL 2 UBO block (`layout(std140) uniform Block { ... };`).
fn strip_anonymous_ubo_prefixes<'a>(source: &'a str, prefixes: &FxHashSet<String>) -> Cow<'a, str> {
    if prefixes.is_empty() {
        return Cow::Borrowed(source);
    }
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &source[start..i];
            if prefixes.contains(ident) && i < len && bytes[i] == b'.' {
                i += 1;
                continue;
            }
            out.push_str(ident);
        } else {
            let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&source[i..i + ch_len]);
            i += ch_len;
        }
    }
    Cow::Owned(out)
}

/// Postprocesses Naga's emitted GLSL to restore Servo's WebGL runtime contract:
///
/// 1. Unwraps Naga's synthetic `layout(std140) uniform <T>_block_NStage { <T> _group_0_binding_B_st; };`
///    back into plain default-block `uniform <T> _u<name>;` declarations (restoring
///    native `bool`/`bvecN` uniform types and struct-bool fields for WebGL reflection).
/// 2. Unwraps user WebGL 2 Uniform Interface Blocks (`layout(std140[, row_major]) uniform _uBlock { ... } [_uinst];`)
///    with preserved per-member `row_major`/`column_major` layout qualifiers.
/// 3. Collapses lowered matrix and array I/O declarations back into GLSL matrix/array
///    declarations (`in mat4 _ua_instance;`, `out vec4 _ucolors[2];`), restores
///    built-in `gl_DepthRange`, and restores `_u`-prefixed struct field names while
///    stripping synthetic `naga_vs_first_instance` and implicit `layout(location = N)`.
fn postprocess_naga_glsl(
    raw_glsl: &str,
    stage: naga::ShaderStage,
    symbols: &SymbolTable,
    struct_member_info: &StructMemberPrefixInfo,
) -> String {
    let stage_suffix = match stage {
        naga::ShaderStage::Vertex => "vs",
        naga::ShaderStage::Fragment => "fs",
        _ => "cs",
    };

    let mut ident_map: FxHashMap<String, String> = struct_member_info.renames.clone();
    let mut default_uniform_naga_names: FxHashSet<String> = FxHashSet::default();
    let mut bool_default_uniforms: FxHashMap<String, (&DefaultUniformBinding, BoolUniformEntry)> =
        FxHashMap::default();
    let mut bool_array_uniforms: FxHashMap<String, (&'static str, String)> = FxHashMap::default();
    let mut ubo_by_naga_var: FxHashMap<String, &UboBlockBinding> = FxHashMap::default();
    let mut anonymous_ubo_naga_vars: FxHashSet<String> = FxHashSet::default();
    let mut strip_location_for_naga_names: FxHashSet<String> = FxHashSet::default();

    for uniform in &symbols.default_uniforms {
        let naga_name = format!(
            "_group_{}_binding_{}_{stage_suffix}",
            uniform.set, uniform.binding
        );
        let target_name = format!("{SERVO_GLSL_NAME_PREFIX}{}", uniform.orig_name);
        default_uniform_naga_names.insert(naga_name.clone());
        if let Some(bool_entry) = uniform.bool_entry {
            bool_default_uniforms.insert(naga_name.clone(), (uniform, bool_entry));
            if bool_entry.is_array {
                bool_array_uniforms.insert(
                    naga_name.clone(),
                    (bool_entry.spec.int_type, target_name.clone()),
                );
                // Fallback for non-indexed uses such as `.length()`.
                ident_map.insert(naga_name, target_name);
            } else {
                ident_map.insert(
                    naga_name,
                    format!("{}({target_name})", bool_entry.spec.int_type),
                );
            }
        } else {
            ident_map.insert(naga_name, target_name);
        }
    }

    for sampler in &symbols.samplers {
        let naga_name = format!("_group_0_binding_{}_{stage_suffix}", sampler.tex_binding);
        let target_name = format!("{SERVO_GLSL_NAME_PREFIX}{}", sampler.orig_name);
        ident_map.insert(naga_name, target_name);
    }

    for ubo in &symbols.ubo_blocks {
        let naga_name = format!("_group_{}_binding_{}_{stage_suffix}", ubo.set, ubo.binding);
        ubo_by_naga_var.insert(naga_name.clone(), ubo);
        if let Some(ref inst) = ubo.instance_name {
            ident_map.insert(naga_name, format!("{SERVO_GLSL_NAME_PREFIX}{inst}"));
        } else {
            anonymous_ubo_naga_vars.insert(naga_name);
        }
    }

    let depth_range_naga_name = symbols.depth_range_binding.map(|binding| {
        let naga_name = format!("_group_0_binding_{binding}_{stage_suffix}");
        ident_map.insert(naga_name.clone(), String::from("gl_DepthRange"));
        ident_map.insert(
            DEPTH_RANGE_STRUCT_NAME.to_string(),
            String::from("gl_DepthRangeParameters"),
        );
        naga_name
    });

    let mut array_elem0_map: FxHashMap<String, ArrayIoCollapse> = FxHashMap::default();
    let mut array_drop_elems: FxHashSet<String> = FxHashSet::default();

    let in_prefix = match stage {
        naga::ShaderStage::Vertex => "_p2vs_location",
        naga::ShaderStage::Fragment => "_vs2fs_location",
        _ => "_in_location",
    };
    for input in &symbols.inputs {
        let count = input.array_len.clamp(1, MAX_INTERFACE_ARRAY_LEN);
        let target_base = format!("{SERVO_GLSL_NAME_PREFIX}{}", input.orig_name);
        if count == 1 {
            let naga_name = format!("{in_prefix}{}", input.location);
            if !input.explicit_location {
                strip_location_for_naga_names.insert(naga_name.clone());
            }
            ident_map.insert(naga_name, target_base);
        } else {
            for offset in 0..count {
                let Some(loc) = input.location.checked_add(offset) else {
                    break;
                };
                let naga_name = format!("{in_prefix}{loc}");
                if offset == 0 {
                    array_elem0_map.insert(
                        naga_name.clone(),
                        ArrayIoCollapse {
                            base_location: input.location,
                            array_len: count,
                            target_base: target_base.clone(),
                            keep_layout: input.explicit_location,
                        },
                    );
                } else {
                    array_drop_elems.insert(naga_name.clone());
                }
                ident_map.insert(naga_name, format!("{target_base}[{offset}]"));
            }
        }
    }

    let out_prefix = match stage {
        naga::ShaderStage::Vertex => "_vs2fs_location",
        naga::ShaderStage::Fragment => "_fs2p_location",
        _ => "_out_location",
    };
    for output in &symbols.outputs {
        let count = output.array_len.clamp(1, MAX_INTERFACE_ARRAY_LEN);
        let target_base = if output.is_builtin_frag_output {
            output.orig_name.clone()
        } else {
            format!("{SERVO_GLSL_NAME_PREFIX}{}", output.orig_name)
        };
        if count == 1 {
            let naga_name = format!("{out_prefix}{}", output.location);
            if !output.explicit_location && stage == naga::ShaderStage::Vertex {
                strip_location_for_naga_names.insert(naga_name.clone());
            }
            ident_map.insert(naga_name, target_base);
        } else {
            let keep_layout = output.explicit_location || stage == naga::ShaderStage::Fragment;
            for offset in 0..count {
                let Some(loc) = output.location.checked_add(offset) else {
                    break;
                };
                let naga_name = format!("{out_prefix}{loc}");
                if offset == 0 {
                    array_elem0_map.insert(
                        naga_name.clone(),
                        ArrayIoCollapse {
                            base_location: output.location,
                            array_len: count,
                            target_base: target_base.clone(),
                            keep_layout,
                        },
                    );
                } else {
                    array_drop_elems.insert(naga_name.clone());
                }
                ident_map.insert(naga_name, format!("{target_base}[{offset}]"));
            }
        }
    }

    let mut matrix_col0_map: FxHashMap<String, &MatrixLocationBinding> = FxHashMap::default();
    let mut matrix_drop_cols: FxHashSet<String> = FxHashSet::default();
    for mat_in in &symbols.matrix_inputs {
        for col in 0..mat_in.cols {
            let Some(loc) = mat_in.base_location.checked_add(col) else {
                break;
            };
            let naga_name = format!("{in_prefix}{loc}");
            if col == 0 {
                matrix_col0_map.insert(naga_name.clone(), mat_in);
            } else {
                matrix_drop_cols.insert(naga_name.clone());
            }
            ident_map.insert(
                naga_name,
                format!("{SERVO_GLSL_NAME_PREFIX}{}[{col}]", mat_in.orig_name),
            );
        }
    }
    for mat_out in &symbols.matrix_outputs {
        for col in 0..mat_out.cols {
            let Some(loc) = mat_out.base_location.checked_add(col) else {
                break;
            };
            let naga_name = format!("{out_prefix}{loc}");
            if col == 0 {
                matrix_col0_map.insert(naga_name.clone(), mat_out);
            } else {
                matrix_drop_cols.insert(naga_name.clone());
            }
            ident_map.insert(
                naga_name,
                format!("{SERVO_GLSL_NAME_PREFIX}{}[{col}]", mat_out.orig_name),
            );
        }
    }

    let lines: Vec<&str> = raw_glsl.split_inclusive('\n').collect();
    let struct_blocks = parse_naga_struct_blocks(&lines);
    let struct_by_name: FxHashMap<&str, &NagaStructBlock> =
        struct_blocks.iter().map(|b| (b.name.as_str(), b)).collect();
    let mut struct_start_to_idx: FxHashMap<usize, usize> = FxHashMap::default();
    let mut inside_struct_line: FxHashSet<usize> = FxHashSet::default();
    for (block_idx, block) in struct_blocks.iter().enumerate() {
        struct_start_to_idx.insert(block.start_line, block_idx);
        for line_i in block.start_line..=block.end_line {
            inside_struct_line.insert(line_i);
        }
    }

    // Rewrite `struct` blocks that contain restored `bool`/`bvecN` fields back to
    // native `bool`/`bvecN` member declarations and record constructor field specs.
    let mut restored_struct_bodies: FxHashMap<String, String> = FxHashMap::default();
    let mut restored_struct_ctors: FxHashMap<String, Vec<Option<RestoredBoolMember>>> =
        FxHashMap::default();
    if !struct_member_info.restored_bool_members.is_empty() {
        for block in &struct_blocks {
            let mut field_specs: Vec<Option<RestoredBoolMember>> = Vec::new();
            let mut any_restored = false;
            let mut rebuilt_body = String::with_capacity(block.body_lines.len());
            for mline in block.body_lines.split_inclusive('\n') {
                if let Some((indent, _ty_word, ident, arr_suffix, newline)) =
                    parse_naga_struct_member_line(mline)
                {
                    if let Some(restored) = struct_member_info.restored_bool_members.get(ident) {
                        let _ = write!(
                            rebuilt_body,
                            "{indent}{} {}{arr_suffix};{newline}",
                            restored.spec.bool_type, restored.target_name
                        );
                        field_specs.push(Some(restored.clone()));
                        any_restored = true;
                        continue;
                    }
                    field_specs.push(None);
                }
                rebuilt_body.push_str(mline);
            }
            if any_restored {
                restored_struct_bodies.insert(block.name.clone(), rebuilt_body);
                restored_struct_ctors.insert(block.name.clone(), field_specs);
            }
        }
    }

    let mut force_drop_structs: FxHashSet<String> = FxHashSet::default();
    let mut candidate_drop_structs: FxHashSet<String> = FxHashSet::default();
    if symbols.depth_range_binding.is_some() {
        force_drop_structs.insert(DEPTH_RANGE_STRUCT_NAME.to_string());
    }

    let mut uniform_root_naga_names: FxHashSet<String> = default_uniform_naga_names.clone();
    uniform_root_naga_names.extend(ubo_by_naga_var.keys().cloned());
    if let Some(ref dr) = depth_range_naga_name {
        uniform_root_naga_names.insert(dr.clone());
    }

    let first_instance_decl = format!("uniform uint {NAGA_FIRST_INSTANCE_UNIFORM};");
    let mut rewritten_non_struct: Vec<Option<Cow<'_, str>>> = vec![None; lines.len()];
    let mut func_brace_depth = 0usize;
    let mut inlined_loads: FxHashMap<String, String> = FxHashMap::default();

    for (line_idx, &line) in lines.iter().enumerate() {
        if inside_struct_line.contains(&line_idx) {
            continue;
        }
        let trimmed = line.trim();
        let newline = if line.ends_with('\n') { "\n" } else { "" };

        // Inside function bodies, inline Naga's baked whole-struct uniform/UBO loads
        // (e.g. `SceneUbo _e1 = _group_0_binding_0_vs;` or
        // `_timpim_DepthRangeParameters _e5 = _group_0_binding_1_vs;`) so UBO
        // interface block instances are never illegally assigned to struct locals,
        // `gl_DepthRange.<field>` is accessed directly, and struct uniform member
        // accesses stay direct (`_uu_extra_light._upos0`, `_usun._upos0`).
        if func_brace_depth > 0 {
            if !inlined_loads.is_empty() || !struct_by_name.is_empty() {
                if let Some((ty_name, var_name, rhs)) = parse_baked_struct_load_line(trimmed) {
                    if struct_by_name.contains_key(ty_name) {
                        let resolved_rhs = replace_identifiers(rhs, &inlined_loads);
                        if leading_ident(resolved_rhs.as_ref())
                            .is_some_and(|root| uniform_root_naga_names.contains(root))
                        {
                            let is_immutable_path = !resolved_rhs.contains('[');
                            let is_ubo_block_ty = candidate_drop_structs.contains(ty_name);
                            if is_immutable_path || is_ubo_block_ty {
                                inlined_loads
                                    .insert(var_name.to_string(), resolved_rhs.into_owned());
                                continue;
                            }
                        }
                    }
                }
            }
            let updated_line = replace_identifiers(line, &inlined_loads);
            for b in line.bytes() {
                if b == b'{' {
                    func_brace_depth += 1;
                } else if b == b'}' {
                    func_brace_depth = func_brace_depth.saturating_sub(1);
                }
            }
            if func_brace_depth == 0 {
                inlined_loads.clear();
            }
            rewritten_non_struct[line_idx] = Some(updated_line);
            continue;
        }

        // Strip Naga's synthetic `naga_vs_first_instance` uniform (WebGL 2 `gl_InstanceID`
        // is always 0-based).
        if trimmed == first_instance_decl {
            ident_map.insert(NAGA_FIRST_INSTANCE_UNIFORM.to_string(), String::from("0u"));
            continue;
        }

        // Unwrap synthetic default-block uniforms, synthetic `gl_DepthRange` UBO,
        // and user WebGL 2 UBO blocks.
        if trimmed.starts_with("layout(std140) uniform ") && trimmed.ends_with(" };") {
            if let Some(brace_pos) = trimmed.find(" { ") {
                let inner = &trimmed[brace_pos + 3..trimmed.len() - 3];

                if depth_range_naga_name
                    .as_ref()
                    .is_some_and(|sym| contains_identifier(inner, sym))
                {
                    continue;
                }

                if let Some(ubo) =
                    find_matching_ident(inner, |ident| ubo_by_naga_var.get(ident).copied())
                {
                    let struct_type_name = inner.split_whitespace().next().unwrap_or("");
                    if let Some(block_def) = struct_by_name.get(struct_type_name) {
                        candidate_drop_structs.insert(struct_type_name.to_string());
                        let ubo_body = apply_ubo_member_matrix_layouts(
                            &block_def.body_lines,
                            &ubo.member_matrix_layouts,
                            &struct_member_info.renames,
                        );
                        let unwrapped = if let Some(ref inst) = ubo.instance_name {
                            format!(
                                "layout({}) uniform {SERVO_GLSL_NAME_PREFIX}{} {{\n{}}} {SERVO_GLSL_NAME_PREFIX}{}{};{newline}",
                                ubo.layout_prefix, ubo.block_name, ubo_body, inst, ubo.array_suffix,
                            )
                        } else {
                            format!(
                                "layout({}) uniform {SERVO_GLSL_NAME_PREFIX}{} {{\n{}}};{newline}",
                                ubo.layout_prefix, ubo.block_name, ubo_body,
                            )
                        };
                        rewritten_non_struct[line_idx] = Some(Cow::Owned(unwrapped));
                        continue;
                    }
                }

                if let Some((naga_sym, uniform, bool_entry)) = find_matching_ident(inner, |ident| {
                    bool_default_uniforms
                        .get_key_value(ident)
                        .map(|(k, &(u, b))| (k.as_str(), u, b))
                }) {
                    let after_sym = inner
                        .find(naga_sym)
                        .map(|pos| &inner[pos + naga_sym.len()..])
                        .unwrap_or(";");
                    rewritten_non_struct[line_idx] = Some(Cow::Owned(format!(
                        "uniform {} {SERVO_GLSL_NAME_PREFIX}{}{after_sym}{newline}",
                        bool_entry.spec.bool_type, uniform.orig_name
                    )));
                    continue;
                }

                let inner_has_default_uniform = find_matching_ident(inner, |ident| {
                    default_uniform_naga_names.contains(ident).then_some(())
                })
                .is_some();
                if inner_has_default_uniform {
                    rewritten_non_struct[line_idx] =
                        Some(Cow::Owned(format!("uniform {inner}{newline}")));
                    continue;
                }
            }
        }

        // Collapse lowered matrix vertex attributes / varyings back into `in/out matN _u<name>;`.
        match rewrite_matrix_io_decl_line(trimmed, &matrix_col0_map, &matrix_drop_cols) {
            MatrixDeclAction::Drop => continue,
            MatrixDeclAction::Replace(mut rebuilt) => {
                rebuilt.push_str(newline);
                rewritten_non_struct[line_idx] = Some(Cow::Owned(rebuilt));
                continue;
            },
            MatrixDeclAction::Keep => {},
        }

        // Collapse split array I/O declarations back into GLSL array declarations
        // (`out vec4 _ucolors[2];`, `out vec4 _uv_arr[2];`, `in vec4 _uv_arr[2];`).
        match rewrite_array_io_decl_line(trimmed, &array_elem0_map, &array_drop_elems) {
            MatrixDeclAction::Drop => continue,
            MatrixDeclAction::Replace(mut rebuilt) => {
                rebuilt.push_str(newline);
                rewritten_non_struct[line_idx] = Some(Cow::Owned(rebuilt));
                continue;
            },
            MatrixDeclAction::Keep => {},
        }

        // Strip synthetic `layout(location = N) ` from implicit-location inputs/varyings.
        if let Some(rest) = trimmed.strip_prefix("layout(location = ") {
            if let Some(close_idx) = rest.find(") ") {
                let after_layout = &rest[close_idx + 2..];
                let should_strip = find_matching_ident(after_layout, |ident| {
                    strip_location_for_naga_names.contains(ident).then_some(())
                })
                .is_some();
                if should_strip {
                    rewritten_non_struct[line_idx] =
                        Some(Cow::Owned(format!("{after_layout}{newline}")));
                    continue;
                }
            }
        }

        for b in line.bytes() {
            if b == b'{' {
                func_brace_depth += 1;
            } else if b == b'}' {
                func_brace_depth = func_brace_depth.saturating_sub(1);
            }
        }
        rewritten_non_struct[line_idx] = Some(Cow::Borrowed(line));
    }

    let mut dropped_structs: FxHashSet<String> = force_drop_structs;
    if !candidate_drop_structs.is_empty() {
        let mut remaining_candidates = candidate_drop_structs;
        for entry in rewritten_non_struct.iter().flatten() {
            if remaining_candidates.is_empty() {
                break;
            }
            let _ = find_matching_ident(entry.as_ref(), |ident| {
                remaining_candidates.remove(ident);
                Option::<()>::None
            });
        }
        for candidate in remaining_candidates {
            let used_in_other_struct = struct_blocks.iter().any(|b| {
                b.name != candidate
                    && !dropped_structs.contains(&b.name)
                    && contains_identifier(&b.body_lines, &candidate)
            });
            if !used_in_other_struct {
                dropped_structs.insert(candidate);
            }
        }
    }

    let mut assembled = String::with_capacity(raw_glsl.len());
    let mut line_idx = 0usize;
    while line_idx < lines.len() {
        if let Some(&block_idx) = struct_start_to_idx.get(&line_idx) {
            let block = &struct_blocks[block_idx];
            if !dropped_structs.contains(&block.name) {
                if let Some(restored_body) = restored_struct_bodies.get(&block.name) {
                    assembled.push_str(lines[block.start_line]);
                    assembled.push_str(restored_body);
                    assembled.push_str(lines[block.end_line]);
                } else {
                    for l in &lines[block.start_line..=block.end_line] {
                        assembled.push_str(l);
                    }
                }
            }
            line_idx = block.end_line + 1;
            continue;
        }
        if let Some(ref text) = rewritten_non_struct[line_idx] {
            assembled.push_str(text.as_ref());
        }
        line_idx += 1;
    }

    let stripped = strip_anonymous_ubo_prefixes(&assembled, &anonymous_ubo_naga_vars);
    let after_struct_bools = rewrite_restored_bool_struct_uses(
        stripped.as_ref(),
        &struct_member_info.restored_bool_members,
        &restored_struct_ctors,
    );
    let after_bool_arrays =
        wrap_indexed_bool_uniform_arrays(after_struct_bools.as_ref(), &bool_array_uniforms);
    replace_identifiers(after_bool_arrays.as_ref(), &ident_map).into_owned()
}

#[inline]
fn find_matching_ident<'a, R>(
    haystack: &'a str,
    mut f: impl FnMut(&'a str) -> Option<R>,
) -> Option<R> {
    let bytes = haystack.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if let Some(res) = f(&haystack[start..i]) {
                return Some(res);
            }
        } else {
            let ch_len = haystack[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
    }
    None
}

#[inline(always)]
fn contains_identifier(haystack: &str, needle: &str) -> bool {
    find_matching_ident(haystack, |ident| (ident == needle).then_some(())).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop_410() -> WebGLSLVersion {
        WebGLSLVersion {
            major: 4,
            minor: 10,
        }
    }

    fn desktop_330() -> WebGLSLVersion {
        WebGLSLVersion {
            major: 3,
            minor: 30,
        }
    }

    #[test]
    fn select_target_version_maps_desktop_and_gles() {
        assert_eq!(
            select_target_version(GlType::Gl, desktop_410()),
            glsl_back::Version::Desktop(410)
        );
        assert_eq!(
            select_target_version(GlType::Gl, desktop_330()),
            glsl_back::Version::Desktop(330)
        );
        assert_eq!(
            select_target_version(
                GlType::Gl,
                WebGLSLVersion {
                    major: 1,
                    minor: 40
                }
            ),
            glsl_back::Version::Desktop(150)
        );
        assert_eq!(
            select_target_version(GlType::Gl, WebGLSLVersion { major: 0, minor: 0 }),
            glsl_back::Version::Desktop(330)
        );
        assert_eq!(
            select_target_version(GlType::Gles, WebGLSLVersion { major: 3, minor: 0 }),
            glsl_back::Version::Embedded {
                version: 300,
                is_webgl: false,
            }
        );
        assert_eq!(
            select_target_version(
                GlType::Gles,
                WebGLSLVersion {
                    major: 3,
                    minor: 10
                }
            ),
            glsl_back::Version::Embedded {
                version: 310,
                is_webgl: false,
            }
        );
    }

    #[test]
    fn valid_webgl1_vertex_shader() {
        let source = r#"
            attribute vec3 a_pos;
            attribute vec2 a_uv;
            uniform mat4 u_mvp;
            varying vec2 v_uv;
            void main() {
                v_uv = a_uv;
                gl_Position = u_mvp * vec4(a_pos, 1.0);
            }
        "#;

        let out = translate_shader(
            source,
            glow::VERTEX_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect("WebGL 1 vertex shader should translate");

        assert!(out.translated_source.starts_with("#version 410 core"));
        assert!(out.translated_source.contains("uniform mat4x4 _uu_mvp;"));
        assert!(out.translated_source.contains("in vec3 _ua_pos;"));
        assert!(out.translated_source.contains("in vec2 _ua_uv;"));
        assert!(out.translated_source.contains("out vec2 _uv_uv;"));
        assert!(!out.translated_source.contains("layout(location = 0) in"));
        assert!(!out.translated_source.contains("-gl_Position.y"));
        assert!(out.info_log.is_empty());
    }

    #[test]
    fn valid_webgl1_fragment_shader_with_sampler_and_derivatives() {
        let source = r#"
            #extension GL_OES_standard_derivatives : enable
            precision mediump float;
            uniform sampler2D u_tex;
            uniform vec4 u_tint;
            varying vec2 v_uv;
            void main() {
                vec2 dx = dFdx(v_uv);
                gl_FragColor = texture2D(u_tex, v_uv + dx) * u_tint;
            }
        "#;

        let out = translate_shader(
            source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_330(),
            WebGLExtensionFlags {
                oes_standard_derivatives: true,
                ..Default::default()
            },
        )
        .expect(
            "WebGL 1 fragment shader with sampler2D and OES_standard_derivatives should translate",
        );

        assert!(out.translated_source.starts_with("#version 330 core"));
        assert!(out.translated_source.contains("uniform sampler2D _uu_tex;"));
        assert!(out.translated_source.contains("uniform vec4 _uu_tint;"));
        assert!(out.translated_source.contains("in vec2 _uv_uv;"));
        assert!(out.translated_source.contains("webgl_FragColor"));
        assert!(out.translated_source.contains("texture(_uu_tex"));
        assert!(out.translated_source.contains("dFdx("));
    }

    #[test]
    fn valid_webgl1_cube_sampler_and_frag_depth() {
        let source = r#"
            #version 100
            #extension GL_EXT_frag_depth : require
            precision highp float;
            uniform samplerCube u_env;
            varying vec3 v_dir;
            void main() {
                gl_FragColor = textureCube(u_env, v_dir);
                gl_FragDepthEXT = 0.5;
            }
        "#;

        let out = translate_shader(
            source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags {
                ext_frag_depth: true,
                ..Default::default()
            },
        )
        .expect("WebGL 1 cube sampler + EXT_frag_depth shader should translate");

        assert!(
            out.translated_source
                .contains("uniform samplerCube _uu_env;")
        );
        assert!(out.translated_source.contains("gl_FragDepth"));
    }

    #[test]
    fn valid_webgl2_vertex_and_fragment_shaders() {
        let vs_source = r#"#version 300 es
            layout(location = 0) in vec3 a_position;
            in vec2 a_texcoord;
            uniform mat4 u_matrix;
            out vec2 v_texcoord;
            void main() {
                v_texcoord = a_texcoord + vec2(float(gl_VertexID));
                gl_Position = u_matrix * vec4(a_position, 1.0);
            }
        "#;

        let vs_out = translate_shader(
            vs_source,
            glow::VERTEX_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL2,
            desktop_410(),
            WebGLExtensionFlags {
                max_draw_buffers: 4,
                ..Default::default()
            },
        )
        .expect("WebGL 2 vertex shader should translate");

        assert!(vs_out.translated_source.starts_with("#version 410 core"));
        assert!(
            vs_out
                .translated_source
                .contains("layout(location = 0) in vec3 _ua_position;")
        );
        assert!(vs_out.translated_source.contains("in vec2 _ua_texcoord;"));
        assert!(
            vs_out
                .translated_source
                .contains("uniform mat4x4 _uu_matrix;")
        );
        assert!(vs_out.translated_source.contains("out vec2 _uv_texcoord;"));

        let fs_source = r#"#version 300 es
            precision highp float;
            precision highp sampler2D;
            in vec2 v_texcoord;
            uniform sampler2D u_diffuse;
            out vec4 fragColor;
            void main() {
                fragColor = texture(u_diffuse, v_texcoord);
            }
        "#;

        let fs_out = translate_shader(
            fs_source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL2,
            desktop_410(),
            WebGLExtensionFlags {
                max_draw_buffers: 4,
                ..Default::default()
            },
        )
        .expect("WebGL 2 fragment shader should translate");

        assert!(fs_out.translated_source.starts_with("#version 410 core"));
        assert!(
            fs_out
                .translated_source
                .contains("uniform sampler2D _uu_diffuse;")
        );
        assert!(fs_out.translated_source.contains("in vec2 _uv_texcoord;"));
        assert!(fs_out.translated_source.contains("out vec4 _ufragColor;"));
    }

    #[test]
    fn preprocessor_preserves_comments_and_rewrites_macros() {
        let source = r#"
            // attribute vec3 not_real;
            /* varying vec2 also_commented; */
            #define SAMPLE_DIFFUSE(uv) texture2D(u_tex, uv)
            precision mediump float;
            uniform sampler2D u_tex;
            varying vec2 v_uv;
            void main() {
                gl_FragColor = SAMPLE_DIFFUSE(v_uv);
            }
        "#;

        let out = translate_shader(
            source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect("Shader with comments and texture macro should translate");

        assert!(out.translated_source.contains("uniform sampler2D _uu_tex;"));
        assert!(out.translated_source.contains("texture(_uu_tex"));
    }

    #[test]
    fn rejects_webgl2_version_in_webgl1() {
        let source = "#version 300 es\nvoid main() { gl_Position = vec4(0.0); }\n";
        let err = translate_shader(
            source,
            glow::VERTEX_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect_err("WebGL 1 must reject #version 300 es");
        assert!(err.contains("300 es"));
    }

    #[test]
    fn rejects_disabled_required_extension() {
        let source = r#"
            #extension GL_OES_standard_derivatives : require
            precision mediump float;
            void main() { gl_FragColor = vec4(1.0); }
        "#;
        let err = translate_shader(
            source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags {
                oes_standard_derivatives: false,
                ..Default::default()
            },
        )
        .expect_err("Disabled required extension must fail");
        assert!(err.contains("GL_OES_standard_derivatives"));
    }

    #[test]
    fn rejects_attribute_in_fragment_shader() {
        let source = "attribute vec3 a_pos;\nvoid main() { gl_FragColor = vec4(1.0); }\n";
        let err = translate_shader(
            source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect_err("attribute in fragment shader must fail");
        assert!(err.contains("attribute"));
    }

    #[test]
    fn rejects_invalid_syntax() {
        let source = "void main() { gl_Position = ; }\n";
        let err = translate_shader(
            source,
            glow::VERTEX_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect_err("Invalid GLSL syntax must fail");
        assert!(!err.is_empty());
    }

    #[test]
    fn rejects_type_mismatch() {
        let source = r#"
            precision mediump float;
            void main() {
                vec4 bad = vec2(1.0, 2.0);
                gl_FragColor = bad;
            }
        "#;
        let err = translate_shader(
            source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect_err("Type mismatch must fail validation");
        assert!(!err.is_empty());
    }

    #[test]
    fn rejects_invalid_stage_operation() {
        let source = "void main() { discard; gl_Position = vec4(0.0); }\n";
        let err = translate_shader(
            source,
            glow::VERTEX_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect_err("discard in vertex shader must fail stage validation");
        assert!(!err.is_empty());
    }

    fn gles_300() -> WebGLSLVersion {
        WebGLSLVersion { major: 3, minor: 0 }
    }

    #[test]
    fn maplibre_vertex_and_fragment_with_sampler_helper_bool_ifdef_and_derivatives() {
        let vs_source = r#"
            #define USE_OFFSET 1
            attribute vec2 a_pos;
            attribute vec2 a_uv;
            uniform mat4 u_matrix;
            uniform bool u_extrude;
            uniform vec2 u_offset;
            varying vec2 v_uv;

            void main() {
                vec2 pos = a_pos;
                #ifdef USE_OFFSET
                if (u_extrude) {
                    pos += u_offset;
                }
                #endif
                v_uv = a_uv;
                gl_Position = u_matrix * vec4(pos, 0.0, 1.0);
            }
        "#;

        for (api, ver, expected_header) in [
            (GlType::Gl, desktop_410(), "#version 410 core"),
            (GlType::Gles, gles_300(), "#version 300 es"),
        ] {
            let vs_out = translate_shader(
                vs_source,
                glow::VERTEX_SHADER,
                api,
                WebGLVersion::WebGL1,
                ver,
                WebGLExtensionFlags::default(),
            )
            .expect("MapLibre-style WebGL 1 vertex shader should translate");

            assert!(vs_out.translated_source.starts_with(expected_header));
            assert!(
                vs_out
                    .translated_source
                    .contains("uniform bool _uu_extrude;")
            );
            assert!(vs_out.translated_source.contains("!= 0"));
            assert!(
                vs_out
                    .translated_source
                    .contains("uniform mat4x4 _uu_matrix;")
            );
            assert!(vs_out.translated_source.contains("in vec2 _ua_pos;"));
            assert!(vs_out.translated_source.contains("out vec2 _uv_uv;"));
            assert!(!vs_out.translated_source.contains("_group_0_binding_"));
        }

        let fs_source = r#"
            #extension GL_OES_standard_derivatives : enable
            precision highp float;
            uniform sampler2D u_image;
            uniform bool u_use_tint;
            uniform vec4 u_tint;
            varying vec2 v_uv;

            vec4 sampleTile(highp sampler2D s, vec2 uv);

            vec4 sampleTile(highp sampler2D s, vec2 uv) {
                return texture2D(s, uv);
            }

            vec4 sampleFiltered(sampler2D img, vec2 uv) {
                return sampleTile(img, uv);
            }

            void main() {
                #ifdef GL_OES_standard_derivatives
                vec2 dx = dFdx(v_uv);
                float fw = fwidth(v_uv.x);
                #else
                vec2 dx = vec2(0.0);
                float fw = 0.0;
                #endif
                vec4 c = sampleFiltered(u_image, v_uv + dx);
                gl_FragColor = u_use_tint ? (c * u_tint + vec4(fw)) : c;
            }
        "#;

        let ext = WebGLExtensionFlags {
            oes_standard_derivatives: true,
            ..Default::default()
        };

        for (api, ver, expected_header) in [
            (GlType::Gl, desktop_410(), "#version 410 core"),
            (GlType::Gles, gles_300(), "#version 300 es"),
        ] {
            let fs_out = translate_shader(
                fs_source,
                glow::FRAGMENT_SHADER,
                api,
                WebGLVersion::WebGL1,
                ver,
                ext,
            )
            .expect("MapLibre-style WebGL 1 fragment shader with sampler helper should translate");

            assert!(fs_out.translated_source.starts_with(expected_header));
            assert!(fs_out.translated_source.contains("sampler2D _uu_image;"));
            assert!(
                fs_out
                    .translated_source
                    .contains("uniform bool _uu_use_tint;")
            );
            assert!(fs_out.translated_source.contains("!= 0"));
            assert!(fs_out.translated_source.contains("dFdx("));
            assert!(fs_out.translated_source.contains("fwidth("));
            assert!(fs_out.translated_source.contains("sampleTile("));
            assert!(fs_out.translated_source.contains("sampleFiltered("));
            assert!(!fs_out.translated_source.contains("texture2D "));
            assert!(!fs_out.translated_source.contains("_naga_tex_"));
            assert!(!fs_out.translated_source.contains("_naga_smp_"));
            assert!(!fs_out.translated_source.contains("_group_0_binding_"));
        }
    }

    #[test]
    fn webgl2_helper_with_sampler_cube_3d_array_texel_fetch_and_texture_size() {
        let fs_source = r#"#version 300 es
            precision highp float;
            precision highp sampler3D;
            precision highp sampler2DArray;

            uniform sampler2D u_tex2d;
            uniform samplerCube u_cube;
            uniform sampler3D u_vol;
            uniform sampler2DArray u_arr;

            in vec3 v_uvw;
            out vec4 fragColor;

            vec4 fetchPixel(sampler2D s, ivec2 p) {
                ivec2 sz = textureSize(s, 0);
                return texelFetch(s, clamp(p, ivec2(0), sz - ivec2(1)), 0);
            }

            vec4 sampleEnv(samplerCube env, vec3 d) {
                return texture(env, d);
            }

            vec4 sampleVol(sampler3D vol, vec3 p) {
                return texture(vol, p);
            }

            vec4 sampleLayer(sampler2DArray arr, vec3 p) {
                return texture(arr, p);
            }

            void main() {
                vec4 a = fetchPixel(u_tex2d, ivec2(v_uvw.xy * 16.0));
                vec4 b = sampleEnv(u_cube, normalize(v_uvw));
                vec4 c = sampleVol(u_vol, v_uvw);
                vec4 d = sampleLayer(u_arr, v_uvw);
                fragColor = (a + b + c + d) * 0.25;
            }
        "#;

        for (api, ver, expected_header) in [
            (GlType::Gl, desktop_410(), "#version 410 core"),
            (GlType::Gles, gles_300(), "#version 300 es"),
        ] {
            let out = translate_shader(
                fs_source,
                glow::FRAGMENT_SHADER,
                api,
                WebGLVersion::WebGL2,
                ver,
                WebGLExtensionFlags {
                    max_draw_buffers: 4,
                    ..Default::default()
                },
            )
            .expect("WebGL 2 multi-sampler helper shader should translate");

            assert!(out.translated_source.starts_with(expected_header));
            assert!(
                !out.translated_source
                    .contains("GL_ARB_texture_query_levels")
            );
            assert!(out.translated_source.contains("sampler2D _uu_tex2d;"));
            assert!(out.translated_source.contains("samplerCube _uu_cube;"));
            assert!(out.translated_source.contains("sampler3D _uu_vol;"));
            assert!(out.translated_source.contains("sampler2DArray _uu_arr;"));
            assert!(out.translated_source.contains("textureSize("));
            assert!(out.translated_source.contains("texelFetch("));
            assert!(!out.translated_source.contains("_group_0_binding_"));
        }
    }

    #[test]
    fn vertex_matrix_attributes_mat2_mat3_mat4_and_explicit_location() {
        let vs_source = r#"#version 300 es
            in vec3 a_pos;
            in mat4 a_instance;
            layout(location = 6) in mat3 a_normal_mat;
            in mat2 a_uv_rot;
            out vec3 v_normal;
            out vec2 v_rot;

            void main() {
                v_normal = a_normal_mat * a_pos;
                v_rot = a_uv_rot * a_pos.xy;
                gl_Position = a_instance * vec4(a_pos, 1.0);
            }
        "#;

        let preprocessed = preprocess_webgl_glsl(
            vs_source,
            naga::ShaderStage::Vertex,
            WebGLVersion::WebGL2,
            WebGLExtensionFlags::default(),
            naga::back::glsl::Version::Desktop(410),
        )
        .expect("Matrix attribute shader should preprocess");
        assert!(preprocessed.source.contains("a_instance_col0"));
        assert!(preprocessed.source.contains("a_instance_col3"));
        assert!(preprocessed.source.contains(
            "a_instance = mat4(a_instance_col0, a_instance_col1, a_instance_col2, a_instance_col3);"
        ));
        assert!(
            preprocessed
                .source
                .contains("layout(location = 6) in vec3 a_normal_mat_col0;")
        );
        assert!(
            preprocessed
                .source
                .contains("layout(location = 8) in vec3 a_normal_mat_col2;")
        );
        assert!(preprocessed.source.contains("a_uv_rot_col0"));
        assert!(preprocessed.source.contains("a_uv_rot_col1"));

        for (api, ver, expected_header) in [
            (GlType::Gl, desktop_410(), "#version 410 core"),
            (GlType::Gl, desktop_330(), "#version 330 core"),
            (GlType::Gles, gles_300(), "#version 300 es"),
        ] {
            let out = translate_shader(
                vs_source,
                glow::VERTEX_SHADER,
                api,
                WebGLVersion::WebGL2,
                ver,
                WebGLExtensionFlags::default(),
            )
            .expect("Vertex shader with mat2/mat3/mat4 attributes should translate");

            assert!(out.translated_source.starts_with(expected_header));
            assert!(out.translated_source.contains("in vec3 _ua_pos;"));
            assert!(out.translated_source.contains("in mat4 _ua_instance;"));
            assert!(
                out.translated_source
                    .contains("layout(location = 6) in mat3 _ua_normal_mat;")
            );
            assert!(out.translated_source.contains("in mat2 _ua_uv_rot;"));
            assert!(out.translated_source.contains("_ua_instance[0]"));
            assert!(out.translated_source.contains("_ua_instance[3]"));
            assert!(!out.translated_source.contains("_p2vs_location"));
        }

        let webgl1_mat_vs = r#"
            attribute vec3 a_pos;
            attribute mat4 a_model;
            void main() {
                gl_Position = a_model * vec4(a_pos, 1.0);
            }
        "#;
        let out_v1 = translate_shader(
            webgl1_mat_vs,
            glow::VERTEX_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect("WebGL 1 attribute mat4 should translate");
        assert!(out_v1.translated_source.contains("in mat4 _ua_model;"));
        assert!(!out_v1.translated_source.contains("_p2vs_location"));
    }

    #[test]
    fn webgl2_ubo_block_std140_mat2_depth_range_and_invariant_out() {
        let vs_source = r#"#version 300 es
            layout(std140) uniform SceneUbo {
                highp mat4 viewProj;
                mat2 rot2;
                mat3x2 affine;
                mat4x2 proj2;
                vec4 tint0;
                bool useTint;
            } u_scene;

            in vec4 a_pos;
            invariant out vec4 v_color;
            invariant gl_Position;

            void main() {
                vec2 r = u_scene.rot2 * a_pos.xy;
                vec2 a = u_scene.affine * a_pos.xyz;
                vec2 p = u_scene.proj2 * a_pos;
                float depthScale = (gl_DepthRange.far - gl_DepthRange.near) + gl_DepthRange.diff;
                vec4 baseColor = vec4(r + a + p, depthScale, float(gl_InstanceID));
                v_color = u_scene.useTint ? (baseColor * u_scene.tint0) : baseColor;
                gl_Position = u_scene.viewProj * a_pos;
            }
        "#;

        for (api, ver, expected_header) in [
            (GlType::Gl, desktop_410(), "#version 410 core"),
            (GlType::Gl, desktop_330(), "#version 330 core"),
            (GlType::Gles, gles_300(), "#version 300 es"),
        ] {
            let out = translate_shader(
                vs_source,
                glow::VERTEX_SHADER,
                api,
                WebGLVersion::WebGL2,
                ver,
                WebGLExtensionFlags {
                    max_draw_buffers: 4,
                    ..Default::default()
                },
            )
            .expect(
                "WebGL 2 UBO + std140 mat2/3x2/4x2 + gl_DepthRange + invariant should translate",
            );

            assert!(out.translated_source.starts_with(expected_header));
            assert!(
                out.translated_source
                    .contains("layout(std140) uniform _uSceneUbo")
            );
            assert!(out.translated_source.contains("} _uu_scene;"));
            assert!(out.translated_source.contains("mat4x4 _uviewProj;"));
            assert!(out.translated_source.contains("mat2x2 _urot2;"));
            assert!(out.translated_source.contains("mat3x2 _uaffine;"));
            assert!(out.translated_source.contains("mat4x2 _uproj2;"));
            assert!(out.translated_source.contains("vec4 _utint0;"));
            assert!(out.translated_source.contains("int _uuseTint;"));
            assert!(out.translated_source.contains("out vec4 _uv_color;"));
            assert!(!out.translated_source.contains("invariant out"));
            assert!(out.translated_source.contains("invariant gl_Position;"));
            assert!(out.translated_source.contains("gl_DepthRange.near"));
            assert!(out.translated_source.contains("gl_DepthRange.far"));
            assert!(out.translated_source.contains("gl_DepthRange.diff"));
            assert!(
                !out.translated_source
                    .contains("_timpim_DepthRangeParameters")
            );
            assert!(!out.translated_source.contains("_timpim_gl_DepthRange"));
            assert!(!out.translated_source.contains("naga_vs_first_instance"));
            assert!(!out.translated_source.contains("_naga_sm_"));
            assert!(!out.translated_source.contains("_group_0_binding_"));
            assert!(!out.translated_source.contains("_block_"));
        }
    }

    #[test]
    fn webgl2_anonymous_ubo_and_default_struct_uniform_naming() {
        let fs_source = r#"#version 300 es
            precision highp float;

            struct Light {
                highp vec3 pos0;
                vec4 color;
            };

            layout(std140) uniform Globals {
                vec4 ambient0;
                Light sun;
                bool enabled;
            };

            uniform Light u_extra_light;

            in vec3 v_pos;
            out vec4 fragColor;

            void main() {
                float d = dot(v_pos, sun.pos0) + dot(v_pos, u_extra_light.pos0);
                vec4 lit = ambient0 + sun.color * d + u_extra_light.color;
                fragColor = enabled ? lit : vec4(0.0);
            }
        "#;

        for (api, ver, expected_header) in [
            (GlType::Gl, desktop_410(), "#version 410 core"),
            (GlType::Gles, gles_300(), "#version 300 es"),
        ] {
            let out = translate_shader(
                fs_source,
                glow::FRAGMENT_SHADER,
                api,
                WebGLVersion::WebGL2,
                ver,
                WebGLExtensionFlags {
                    max_draw_buffers: 4,
                    ..Default::default()
                },
            )
            .expect("WebGL 2 anonymous UBO + struct uniform should translate");

            assert!(out.translated_source.starts_with(expected_header));
            assert!(out.translated_source.contains("struct Light {"));
            assert!(out.translated_source.contains("vec3 _upos0;"));
            assert!(out.translated_source.contains("vec4 _ucolor;"));
            assert!(
                out.translated_source
                    .contains("layout(std140) uniform _uGlobals {")
            );
            assert!(out.translated_source.contains("vec4 _uambient0;"));
            assert!(out.translated_source.contains("Light _usun;"));
            assert!(out.translated_source.contains("int _uenabled;"));
            assert!(
                out.translated_source
                    .contains("uniform Light _uu_extra_light;")
            );
            assert!(out.translated_source.contains("_uu_extra_light._upos0"));
            assert!(out.translated_source.contains("_usun._upos0"));
            assert!(!out.translated_source.contains("_group_0_binding_"));
            assert!(!out.translated_source.contains("_naga_sm_"));
            assert!(!out.translated_source.contains("_block_"));
        }
    }

    #[test]
    fn uniform_bool_array_bvec_and_helper_shadowing() {
        let fs_source = r#"#version 300 es
            precision highp float;

            uniform bool u_flag;
            uniform bool u_flags[2];
            uniform bvec2 u_mask;

            out vec4 fragColor;

            float pick(bool u_flag, float a, float b) {
                return u_flag ? a : b;
            }

            void main() {
                float r = pick(u_flag, 1.0, 0.25);
                float g = u_flags[0] ? 1.0 : 0.0;
                float b = (u_flags[1] && any(u_mask)) ? 1.0 : 0.0;
                float a = u_mask.x ? 1.0 : 0.5;
                fragColor = vec4(r, g, b, a);
            }
        "#;

        let out = translate_shader(
            fs_source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL2,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect("Bool array, bvec2, and shadowed bool helper should translate");

        assert!(out.translated_source.contains("uniform bool _uu_flag;"));
        assert!(out.translated_source.contains("uniform bool _uu_flags[2];"));
        assert!(out.translated_source.contains("uniform bvec2 _uu_mask;"));
        assert!(out.translated_source.contains("float pick(bool "));
        assert!(!out.translated_source.contains("_group_0_binding_"));
    }

    #[test]
    fn rejects_hostile_array_length_and_overflow_location_without_oom() {
        let huge_array = r#"
            #version 300 es
            in vec4 a[999999999];
            void main() { gl_Position = a[0]; }
        "#;
        assert!(
            translate_shader(
                huge_array,
                glow::VERTEX_SHADER,
                GlType::Gl,
                WebGLVersion::WebGL2,
                desktop_410(),
                WebGLExtensionFlags::default(),
            )
            .is_err()
        );

        let overflow_loc = r#"
            #version 300 es
            layout(location = 4294967295) in mat4 a_m;
            void main() { gl_Position = a_m * vec4(1.0); }
        "#;
        assert!(
            translate_shader(
                overflow_loc,
                glow::VERTEX_SHADER,
                GlType::Gl,
                WebGLVersion::WebGL2,
                desktop_410(),
                WebGLExtensionFlags::default(),
            )
            .is_err()
        );
    }

    #[test]
    fn handles_colliding_sentinel_names_and_ifdef_ubershaders() {
        let colliding = r#"
            #version 300 es
            precision highp float;
            struct S { float _naga_sm_3_0_m; float _naga_sm_0_0_m; };
            uniform S u_s;
            out vec4 fragColor;
            void main() { fragColor = vec4(u_s._naga_sm_3_0_m, u_s._naga_sm_0_0_m, 0.0, 1.0); }
        "#;
        let out = translate_shader(
            colliding,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL2,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect("Colliding struct member names must not panic UniqueArena::replace");
        assert!(out.translated_source.contains("_u_naga_sm_3_0_m"));

        let ubershader = r#"
            #define NUM_LIGHTS 4
            attribute vec3 a_pos;
            #ifdef USE_INSTANCING
            attribute mat4 instanceMatrix;
            #endif
            varying vec4 v_shadow[NUM_LIGHTS];
            void main() {
                v_shadow[0] = vec4(a_pos, 1.0);
                v_shadow[1] = vec4(a_pos, 1.0);
                v_shadow[2] = vec4(a_pos, 1.0);
                v_shadow[3] = vec4(a_pos, 1.0);
                #ifdef USE_INSTANCING
                gl_Position = instanceMatrix * vec4(a_pos, 1.0);
                #else
                gl_Position = vec4(a_pos, 1.0);
                #endif
            }
        "#;
        let out = translate_shader(
            ubershader,
            glow::VERTEX_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL1,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect("Three.js-style #ifdef ubershader with macro array length should translate");
        assert!(!out.translated_source.contains("instanceMatrix"));
        assert!(out.translated_source.contains("out vec4 _uv_shadow[4];"));
    }

    #[test]
    fn supports_mrt_array_row_major_ubo_sample_ident_and_macos_gl41_pack_half() {
        let fs_source = r#"
            #version 300 es
            precision highp float;
            layout(std140, row_major) uniform;
            uniform Camera {
                mat4 viewProj;
            } u_cam;
            uniform struct InlineLight { lowp vec3 color; } u_l0, u_l1;
            out vec4 colors[2];
            vec4 sample(vec2 p) {
                uint packed = packHalf2x16(p);
                vec2 unpacked = unpackHalf2x16(packed);
                return vec4(unpacked, 0.0, 1.0);
            }
            void main() {
                vec4 base = sample(u_l0.color.xy) + vec4(u_l1.color, 1.0);
                colors[0] = u_cam.viewProj * base;
                colors[1] = base;
            }
        "#;
        let out = translate_shader(
            fs_source,
            glow::FRAGMENT_SHADER,
            GlType::Gl,
            WebGLVersion::WebGL2,
            desktop_410(),
            WebGLExtensionFlags::default(),
        )
        .expect("MRT array, row_major UBO, sample ident, inline struct, and packHalf2x16 on GL 4.1 should translate");
        assert!(out.translated_source.contains("#version 410 core"));
        assert!(out.translated_source.contains("row_major"));
        assert!(out.translated_source.contains("out vec4 _ucolors[2];"));
    }
}
