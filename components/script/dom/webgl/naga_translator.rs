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

use std::collections::{HashMap, HashSet};

use naga::back::glsl as glsl_back;
use naga::front::glsl as glsl_front;
use naga::proc::{BoundsCheckPolicies, BoundsCheckPolicy};
use naga::valid::{Capabilities, ValidationFlags, Validator};
use servo_canvas_traits::webgl::{GlType, WebGLSLVersion, WebGLVersion};

/// Prefix expected by `components/webgl/webgl_thread.rs` (`ANGLE_NAME_PREFIX`)
/// when looking up uniforms, attributes, struct fields, uniform blocks, and
/// fragment outputs in compiled GLSL.
const SERVO_GLSL_NAME_PREFIX: &str = "_u";

/// Synthetic struct/uniform names used to bridge WebGL's built-in `gl_DepthRange`
/// through Naga's Vulkan GLSL frontend before restoring `gl_DepthRange` in output.
const DEPTH_RANGE_STRUCT_NAME: &str = "_timpim_DepthRangeParameters";
const DEPTH_RANGE_UNIFORM_NAME: &str = "_timpim_gl_DepthRange";

/// Internal uniform emitted by Naga's GLSL backend when `BuiltIn::InstanceIndex`
/// is lowered without `WriterFlags::DRAW_PARAMETERS`. WebGL 2's `gl_InstanceID`
/// is always 0-based, so postprocessing substitutes `0u` and drops this uniform.
const NAGA_FIRST_INSTANCE_UNIFORM: &str = "naga_vs_first_instance";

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
                (1, 30) | (1, 40) => 140,
                (1, 50) => 150,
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
        other => {
            return Err(format!(
                "ERROR: Unsupported WebGL shader type: 0x{other:X}\n"
            ));
        },
    };

    let preprocessed = preprocess_webgl_glsl(source, stage, webgl_version, extensions)?;

    let mut frontend = glsl_front::Frontend::default();
    let parse_options = glsl_front::Options::from(stage);
    let mut module = frontend
        .parse(&parse_options, &preprocessed.source)
        .map_err(|errors| {
            format!(
                "ERROR: GLSL parse failed:\n{}",
                errors.emit_to_string(&preprocessed.source)
            )
        })?;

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
    let module_info = validator.validate(&module).map_err(|error| {
        format!(
            "ERROR: GLSL validation failed:\n{}",
            error.emit_to_string_with_path(&preprocessed.source, "glsl")
        )
    })?;

    // Replace user struct / UBO member names with collision-free sentinels so
    // Naga's `Namer` preserves them verbatim (even for digit-ending names like
    // `light0` or desktop GLSL keywords) and postprocessing restores exact
    // `_u<member>` names expected by `webgl_thread.rs::to_name_in_compiled_shader`.
    let struct_member_renames = prefix_user_struct_members(&mut module);

    let target_version = select_target_version(api_type, glsl_version);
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

    let mut raw_glsl = String::new();
    {
        let mut writer = glsl_back::Writer::new(
            &mut raw_glsl,
            &module,
            &module_info,
            &writer_options,
            &pipeline_options,
            bounds_check_policies,
        )
        .map_err(|error| format!("ERROR: GLSL writer setup failed: {error}\n"))?;
        writer
            .write()
            .map_err(|error| format!("ERROR: GLSL code generation failed: {error}\n"))?;
    }

    let translated_source = postprocess_naga_glsl(
        &raw_glsl,
        stage,
        &preprocessed.symbols,
        &struct_member_renames,
    );

    Ok(TranslationOutput {
        translated_source,
        info_log: String::new(),
    })
}

/// Replaces member names of user-defined `struct` types (including WebGL 2 UBO
/// block types) in `module.types` with unique sentinels that Naga's `Namer`
/// never mangles, returning a map from sentinel -> `_u<orig_member_name>`.
fn prefix_user_struct_members(module: &mut naga::Module) -> HashMap<String, String> {
    let predeclared: HashSet<naga::Handle<naga::Type>> = module
        .special_types
        .predeclared_types
        .values()
        .copied()
        .collect();
    let mut renames = HashMap::new();
    let updates: Vec<(naga::Handle<naga::Type>, naga::Type)> = module
        .types
        .iter()
        .filter_map(|(handle, ty)| {
            if predeclared.contains(&handle) {
                return None;
            }
            let struct_name = ty.name.as_deref()?;
            if struct_name == DEPTH_RANGE_STRUCT_NAME {
                return None;
            }
            let naga::TypeInner::Struct { ref members, span } = ty.inner else {
                return None;
            };
            // Skip synthetic entry-point I/O structs whose members carry bindings.
            if members.iter().any(|m| m.binding.is_some()) {
                return None;
            }
            let mut updated_members = Vec::with_capacity(members.len());
            let mut changed = false;
            for (member_idx, member) in members.iter().enumerate() {
                let mut next = member.clone();
                if let Some(orig_name) = member.name.as_deref() {
                    let sentinel = format!("_naga_sm_{}_{member_idx}_m", handle.index());
                    renames.insert(
                        sentinel.clone(),
                        format!("{SERVO_GLSL_NAME_PREFIX}{orig_name}"),
                    );
                    next.name = Some(sentinel);
                    changed = true;
                }
                updated_members.push(next);
            }
            changed.then(|| {
                (
                    handle,
                    naga::Type {
                        name: ty.name.clone(),
                        inner: naga::TypeInner::Struct {
                            members: updated_members,
                            span,
                        },
                    },
                )
            })
        })
        .collect();

    for (handle, updated_ty) in updates {
        module.types.replace(handle, updated_ty);
    }

    renames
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
    fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.start..self.end]
    }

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
    int_type: &'static str,
    zero_vec_type: Option<&'static str>,
}

fn bool_uniform_spec(type_name: &str) -> Option<BoolUniformSpec> {
    match type_name {
        "bool" => Some(BoolUniformSpec {
            int_type: "int",
            zero_vec_type: None,
        }),
        "bvec2" => Some(BoolUniformSpec {
            int_type: "ivec2",
            zero_vec_type: Some("ivec2"),
        }),
        "bvec3" => Some(BoolUniformSpec {
            int_type: "ivec3",
            zero_vec_type: Some("ivec3"),
        }),
        "bvec4" => Some(BoolUniformSpec {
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
}

struct PreprocessedShader {
    source: String,
    symbols: SymbolTable,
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

fn next_non_trivia(tokens: &[Token], mut idx: usize) -> Option<usize> {
    while idx < tokens.len() {
        if !tokens[idx].is_trivia() {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

/// Strips `//` and `/* */` comments from a directive line before splitting words.
fn strip_comments(line: &str) -> String {
    let sub_tokens = tokenize(line);
    let mut out = String::with_capacity(line.len());
    for tok in sub_tokens {
        match tok.kind {
            TokenKind::Comment => out.push(' '),
            _ => out.push_str(tok.text(line)),
        }
    }
    out
}

/// Returns `(directive_keyword, rest_of_line)` for a `#...` directive token.
fn split_directive(raw: &str) -> Option<(String, String)> {
    let cleaned = strip_comments(raw);
    let trimmed = cleaned.trim();
    let after_hash = trimmed.strip_prefix('#')?.trim_start();
    let mut parts = after_hash.splitn(2, char::is_whitespace);
    let keyword = parts.next()?.to_string();
    let rest = parts.next().unwrap_or("").trim().to_string();
    Some((keyword, rest))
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
) -> Option<(ParsedLayout, usize)> {
    if tokens.get(open_paren_idx)?.text(source) != "(" {
        return None;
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
        return None;
    }

    let mut parsed = ParsedLayout::default();
    for item in items_tokens {
        if item.is_empty() {
            continue;
        }
        if item.len() == 3
            && item[0].kind == TokenKind::Ident
            && item[1].text(source) == "="
            && item[2].kind == TokenKind::Number
        {
            let key = item[0].text(source);
            if let Ok(val) = item[2].text(source).parse::<u32>() {
                match key {
                    "location" => {
                        parsed.location = Some(val);
                        continue;
                    },
                    "binding" => {
                        parsed.binding = Some(val);
                        continue;
                    },
                    "set" => {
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

    Some((parsed, idx + 1))
}

fn parse_top_level_qualifiers(tokens: &[Token], source: &str, start: usize) -> ParsedQualifiers {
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
                        parse_layout_parens(tokens, source, paren_idx)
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
            "flat" | "smooth" | "noperspective" => {
                interpolation = Some(tok.text(source).to_string());
                idx = cur + 1;
            },
            "centroid" | "sample" => {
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

    ParsedQualifiers {
        layout,
        storage,
        interpolation,
        sampling,
        precision,
        has_invariant,
        next_idx: idx,
    }
}

/// Parses optional bracketed array suffixes (`[N]` or `[EXPR]`), returning
/// `(raw_suffix, numeric_element_count_if_constant, next_token_idx)`.
fn parse_array_suffix(tokens: &[Token], source: &str, start: usize) -> (String, u32, usize) {
    let mut suffix = String::new();
    let mut total_count = 1u32;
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
        if inner_tokens.len() == 1 && inner_tokens[0].kind == TokenKind::Number {
            if let Ok(n) = inner_tokens[0].text(source).parse::<u32>() {
                total_count = total_count.saturating_mul(n.max(1));
            }
        }
        idx = cur + 1;
    }

    (suffix, total_count, idx)
}

#[derive(Debug)]
struct ParsedDeclarator {
    name: String,
    array_suffix: String,
    array_len: u32,
}

/// Parses a type (`ident` or inline `struct ... { ... }`) plus optional array suffix
/// and a comma-separated declarator list terminated by `;`.
fn parse_typed_declarators(
    tokens: &[Token],
    source: &str,
    start: usize,
) -> Option<(String, Vec<ParsedDeclarator>, usize)> {
    let ty_idx = next_non_trivia(tokens, start)?;
    let (type_str, type_arr_suffix, type_arr_len, mut cur) =
        if tokens[ty_idx].kind == TokenKind::Ident && tokens[ty_idx].text(source) == "struct" {
            let mut scan = ty_idx + 1;
            let mut found_open = false;
            let mut depth = 0usize;
            while scan < tokens.len() {
                if tokens[scan].kind == TokenKind::Punct {
                    if tokens[scan].text(source) == "{" {
                        depth += 1;
                        found_open = true;
                    } else if tokens[scan].text(source) == "}" {
                        depth = depth.saturating_sub(1);
                        if found_open && depth == 0 {
                            scan += 1;
                            break;
                        }
                    }
                }
                scan += 1;
            }
            if !found_open || depth != 0 {
                return None;
            }
            let raw = source[tokens[ty_idx].start..tokens[scan - 1].end].to_string();
            let (arr_s, arr_n, after_arr) = parse_array_suffix(tokens, source, scan);
            (raw, arr_s, arr_n, after_arr)
        } else if tokens[ty_idx].kind == TokenKind::Ident {
            let raw = tokens[ty_idx].text(source).to_string();
            let (arr_s, arr_n, after_arr) = parse_array_suffix(tokens, source, ty_idx + 1);
            (raw, arr_s, arr_n, after_arr)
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
            parse_array_suffix(tokens, source, name_idx + 1);

        let mut combined_arr = type_arr_suffix.clone();
        combined_arr.push_str(&var_arr_suffix);
        let combined_len = type_arr_len.saturating_mul(var_arr_len);

        declarators.push(ParsedDeclarator {
            name,
            array_suffix: combined_arr,
            array_len: combined_len,
        });

        let sep_idx = next_non_trivia(tokens, after_arr)?;
        let sep_text = tokens[sep_idx].text(source);
        if tokens[sep_idx].kind == TokenKind::Punct && sep_text == ";" {
            return Some((type_str, declarators, sep_idx + 1));
        }
        if tokens[sep_idx].kind == TokenKind::Punct && sep_text == "," {
            cur = sep_idx + 1;
            continue;
        }
        return None;
    }
}

/// Finds the end of a top-level `struct Name { ... } [declarators];` definition.
fn find_struct_def_end(
    tokens: &[Token],
    source: &str,
    start: usize,
) -> Option<(usize, usize, usize)> {
    let name_idx = next_non_trivia(tokens, start)?;
    if tokens[name_idx].kind != TokenKind::Ident {
        return None;
    }
    let open_brace_idx = next_non_trivia(tokens, name_idx + 1)?;
    if tokens[open_brace_idx].kind != TokenKind::Punct || tokens[open_brace_idx].text(source) != "{"
    {
        return None;
    }

    let mut depth = 1usize;
    let mut idx = open_brace_idx + 1;
    while idx < tokens.len() && depth > 0 {
        if tokens[idx].kind == TokenKind::Punct {
            if tokens[idx].text(source) == "{" {
                depth += 1;
            } else if tokens[idx].text(source) == "}" {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
        idx += 1;
    }
    if depth != 0 {
        return None;
    }
    let close_brace_idx = idx;

    let mut scan = close_brace_idx + 1;
    while let Some(tok_idx) = next_non_trivia(tokens, scan) {
        if tokens[tok_idx].kind == TokenKind::Punct && tokens[tok_idx].text(source) == ";" {
            return Some((open_brace_idx, close_brace_idx, tok_idx + 1));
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

    let mut depth = 1usize;
    let mut idx = open_brace_idx + 1;
    while idx < tokens.len() && depth > 0 {
        if tokens[idx].kind == TokenKind::Punct {
            if tokens[idx].text(source) == "{" {
                depth += 1;
            } else if tokens[idx].text(source) == "}" {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
        idx += 1;
    }
    if depth != 0 {
        return None;
    }
    let close_brace_idx = idx;

    let mut scan = close_brace_idx + 1;
    while let Some(tok_idx) = next_non_trivia(tokens, scan) {
        if tokens[tok_idx].kind == TokenKind::Punct && tokens[tok_idx].text(source) == ";" {
            return Some((open_brace_idx, close_brace_idx, tok_idx + 1));
        }
        scan = tok_idx + 1;
    }
    None
}

fn alloc_free_slots(used: &mut HashSet<u32>, next_cursor: &mut u32, count: u32) -> u32 {
    let span = count.max(1);
    loop {
        let candidate = *next_cursor;
        let all_free =
            (candidate..candidate.saturating_add(span)).all(|slot| !used.contains(&slot));
        if all_free {
            for slot in candidate..candidate.saturating_add(span) {
                used.insert(slot);
            }
            *next_cursor = candidate.saturating_add(span);
            return candidate;
        }
        *next_cursor = candidate.saturating_add(1);
    }
}

/// Maps legacy ESSL 100 texture sampling function names to GLSL 450 equivalents.
fn rewrite_essl100_texture_fn(ident: &str, ext: WebGLExtensionFlags) -> Option<&'static str> {
    match ident {
        "texture2D" | "textureCube" => Some("texture"),
        "texture2DProj" => Some("textureProj"),
        "texture2DLodEXT" | "textureCubeLodEXT" if ext.ext_shader_texture_lod => Some("textureLod"),
        "texture2DProjLodEXT" if ext.ext_shader_texture_lod => Some("textureProjLod"),
        "texture2DGradEXT" | "textureCubeGradEXT" if ext.ext_shader_texture_lod => {
            Some("textureGrad")
        },
        "texture2DProjGradEXT" if ext.ext_shader_texture_lod => Some("textureProjGrad"),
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
            | "noperspective"
            | "centroid"
            | "sample"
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
    let mut non_trivia: Vec<Token> = tokens.iter().copied().filter(|t| !t.is_trivia()).collect();
    while non_trivia.len() >= 2
        && non_trivia
            .first()
            .is_some_and(|t| t.kind == TokenKind::Punct && t.text(source) == "(")
        && non_trivia
            .last()
            .is_some_and(|t| t.kind == TokenKind::Punct && t.text(source) == ")")
    {
        // Only strip outer parens if the opening '(' matches the final ')'.
        let mut depth = 0usize;
        let mut wraps_whole = true;
        for (i, tok) in non_trivia.iter().enumerate() {
            if tok.kind == TokenKind::Punct {
                if tok.text(source) == "(" {
                    depth += 1;
                } else if tok.text(source) == ")" {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && i + 1 < non_trivia.len() {
                        wraps_whole = false;
                        break;
                    }
                }
            }
        }
        if !wraps_whole {
            break;
        }
        non_trivia.remove(0);
        non_trivia.pop();
    }
    if non_trivia.len() == 1 && non_trivia[0].kind == TokenKind::Ident {
        Some(non_trivia[0].text(source))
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
    let (return_array_suffix, _, after_ret_arr) = parse_array_suffix(tokens, source, cur + 1);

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
            parse_array_suffix(param_slice, source, ty_idx + 1);

        let (param_name, name_array_suffix, after_name) =
            if let Some(n_idx) = next_non_trivia(param_slice, after_ty_arr) {
                if param_slice[n_idx].kind != TokenKind::Ident {
                    return None;
                }
                let n_text = param_slice[n_idx].text(source).to_string();
                let (n_arr, _, after_n_arr) = parse_array_suffix(param_slice, source, n_idx + 1);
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
) -> (Option<String>, String) {
    let semi_idx = end_idx.saturating_sub(1);
    let Some(inst_idx) = next_non_trivia(tokens, close_brace + 1) else {
        return (None, String::new());
    };
    if inst_idx >= semi_idx || tokens[inst_idx].kind != TokenKind::Ident {
        return (None, String::new());
    }
    let inst_name = tokens[inst_idx].text(source).to_string();
    let (arr_suffix, _, _) = parse_array_suffix(tokens, source, inst_idx + 1);
    (Some(inst_name), arr_suffix)
}

/// Strips member qualifiers (`lowp`/`mediump`/`highp`/`row_major`/`column_major`)
/// and rewrites `bool`/`bvecN` members inside UBO blocks to `int`/`ivecN` so
/// Naga accepts them under `AddressSpace::Uniform` with identical std140 layout.
fn rewrite_ubo_members(raw: &str) -> (String, Vec<(String, BoolUniformEntry)>) {
    let tokens = tokenize(raw);
    let mut out = String::with_capacity(raw.len());
    let mut bool_members = Vec::new();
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
            if matches!(
                text,
                "lowp" | "mediump" | "highp" | "row_major" | "column_major"
            ) {
                idx += 1;
                continue;
            }
            if text == "layout" {
                if let Some(paren_idx) = next_non_trivia(&tokens, idx + 1) {
                    if let Some((_, after_paren)) = parse_layout_parens(&tokens, raw, paren_idx) {
                        idx = after_paren;
                        continue;
                    }
                }
            }
            if let Some(spec) = bool_uniform_spec(text) {
                if let Some((_, decls, next_idx)) = parse_typed_declarators(&tokens, raw, idx) {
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
                    idx = next_idx;
                    continue;
                }
            }
        }
        out.push_str(tok.text(raw));
        idx += 1;
    }

    (out, bool_members)
}

struct BodyRewriteCtx<'a> {
    dialect: ShaderDialect,
    stage: naga::ShaderStage,
    extensions: WebGLExtensionFlags,
    samplers: &'a HashMap<String, SamplerRef>,
    bool_uniforms: &'a HashMap<String, BoolUniformEntry>,
    ubo_bool_members: &'a HashMap<(String, String), BoolUniformEntry>,
    helper_sampler_sigs: &'a HashMap<String, Vec<HelperSamplerSig>>,
    shadowed: &'a HashSet<String>,
}

#[derive(Default)]
struct BodyRewriteState {
    uses_frag_color: bool,
    uses_frag_data: bool,
    uses_depth_range: bool,
}

fn emit_bool_expr(spec: BoolUniformSpec, expr: &str, out: &mut String) {
    if let Some(ivec_ty) = spec.zero_vec_type {
        out.push_str(&format!("notEqual({expr}, {ivec_ty}(0))"));
    } else {
        out.push_str(&format!("({expr} != 0)"));
    }
}

/// Rewrites identifier references and helper calls inside shader bodies and `#define` bodies.
fn rewrite_body_tokens(
    tokens: &[Token],
    source: &str,
    ctx: &BodyRewriteCtx<'_>,
    state: &mut BodyRewriteState,
    out: &mut String,
) {
    let mut prev_non_trivia: Option<usize> = None;
    let mut idx = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx];
        let text = tok.text(source);

        if tok.kind == TokenKind::Directive {
            if let Some((keyword, _)) = split_directive(text) {
                if keyword == "define" {
                    let rewritten = rewrite_define_directive(text, ctx, state);
                    out.push_str(&rewritten);
                    idx += 1;
                    continue;
                }
            }
            out.push_str(text);
            idx += 1;
            continue;
        }

        if tok.kind == TokenKind::Ident {
            let preceded_by_dot = prev_non_trivia.is_some_and(|p| {
                tokens[p].kind == TokenKind::Punct && tokens[p].text(source) == "."
            });
            let preceded_by_type_kw = prev_non_trivia.is_some_and(|p| {
                tokens[p].kind == TokenKind::Ident
                    && is_glsl_builtin_type_keyword(tokens[p].text(source))
            });
            let next_nt = next_non_trivia(tokens, idx + 1);
            let followed_by_lparen = next_nt.is_some_and(|n| {
                tokens[n].kind == TokenKind::Punct && tokens[n].text(source) == "("
            });

            if !preceded_by_dot {
                // 1. Call to a helper function taking one or more sampler parameters:
                //    `sampleTile(u_img, uv)` -> `sampleTile(_naga_tex_u_img, _naga_smp_u_img, uv)`
                //    (or nested `inner(s, uv)` -> `inner(s_tex, s_smp, uv)`).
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
                                                    !ctx.shadowed.contains(ident)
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
                                        rewrite_body_tokens(arg_slice, source, ctx, state, out);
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

                // 2. Legacy ESSL 100 texture lookup functions.
                if ctx.dialect == ShaderDialect::Essl100 && followed_by_lparen {
                    if let Some(mapped) = rewrite_essl100_texture_fn(text, ctx.extensions) {
                        out.push_str(mapped);
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                }

                // 3. Direct reference to a sampler uniform or helper sampler parameter.
                if !preceded_by_type_kw && !ctx.shadowed.contains(text) {
                    if let Some(binding) = ctx.samplers.get(text) {
                        out.push_str(&format!(
                            "{}({}, {})",
                            binding.ctor, binding.tex, binding.smp
                        ));
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                }

                // 4. Named-instance UBO `bool`/`bvecN` member access (`u_ubo.flag` / `u_ubo.flags[i]`).
                if !preceded_by_type_kw
                    && !ctx.shadowed.contains(text)
                    && !ctx.ubo_bool_members.is_empty()
                {
                    if let Some(dot_idx) = next_nt {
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
                                            let base = format!("{text}.{mem_name}");
                                            emit_bool_expr(entry.spec, &base, out);
                                            prev_non_trivia = Some(mem_idx);
                                            idx = mem_idx + 1;
                                            continue;
                                        }
                                        if let Some(lbracket) = next_non_trivia(tokens, mem_idx + 1)
                                        {
                                            if let Some(rbracket) = find_matching_delim(
                                                tokens, source, lbracket, "[", "]",
                                            ) {
                                                let mut idx_expr = String::new();
                                                rewrite_body_tokens(
                                                    &tokens[lbracket + 1..rbracket],
                                                    source,
                                                    ctx,
                                                    state,
                                                    &mut idx_expr,
                                                );
                                                let full = format!("{text}.{mem_name}[{idx_expr}]");
                                                emit_bool_expr(entry.spec, &full, out);
                                                prev_non_trivia = Some(rbracket);
                                                idx = rbracket + 1;
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // 5. Top-level `uniform bool`/`bvecN` (and anonymous UBO `bool`/`bvecN` members).
                if !preceded_by_type_kw && !ctx.shadowed.contains(text) {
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
                                rewrite_body_tokens(
                                    &tokens[lbracket + 1..rbracket],
                                    source,
                                    ctx,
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
                if text == "gl_DepthRange" {
                    state.uses_depth_range = true;
                    out.push_str(DEPTH_RANGE_UNIFORM_NAME);
                    prev_non_trivia = Some(idx);
                    idx += 1;
                    continue;
                }
                if text == "gl_DepthRangeParameters" {
                    state.uses_depth_range = true;
                    out.push_str(DEPTH_RANGE_STRUCT_NAME);
                    prev_non_trivia = Some(idx);
                    idx += 1;
                    continue;
                }

                // 7. Legacy ESSL 100 fragment outputs & depth extension.
                if ctx.dialect == ShaderDialect::Essl100 && ctx.stage == naga::ShaderStage::Fragment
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
                    if text == "gl_FragDepthEXT" && ctx.extensions.ext_frag_depth {
                        out.push_str("gl_FragDepth");
                        prev_non_trivia = Some(idx);
                        idx += 1;
                        continue;
                    }
                }

                // 8. WebGL 2 vertex built-ins mapped to Vulkan GLSL 450 equivalents.
                if ctx.dialect == ShaderDialect::Essl300Es && ctx.stage == naga::ShaderStage::Vertex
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
        if !tok.is_trivia() {
            prev_non_trivia = Some(idx);
        }
        idx += 1;
    }
}

/// Rewrites identifier references inside the replacement list of a `#define`
/// directive while preserving `#define <NAME>[(params)]`.
fn rewrite_define_directive(
    raw: &str,
    ctx: &BodyRewriteCtx<'_>,
    state: &mut BodyRewriteState,
) -> String {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    // Skip leading whitespace and `#`
    while i < len && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= len || bytes[i] != b'#' {
        return raw.to_string();
    }
    i += 1;
    while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if !raw[i..].starts_with("define") {
        return raw.to_string();
    }
    i += "define".len();
    if i >= len || !bytes[i].is_ascii_whitespace() {
        return raw.to_string();
    }
    while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    // Skip macro name
    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    // Function-like macro parameter list ONLY when '(' immediately follows name
    if i < len && bytes[i] == b'(' {
        let mut depth = 1usize;
        i += 1;
        while i < len && depth > 0 {
            if bytes[i] == b'(' {
                depth += 1;
            } else if bytes[i] == b')' {
                depth -= 1;
            }
            i += 1;
        }
    }

    let prefix = &raw[..i];
    let replacement = &raw[i..];
    if replacement.trim().is_empty() {
        return raw.to_string();
    }

    let mut out = String::with_capacity(raw.len() + 32);
    out.push_str(prefix);
    let rep_tokens = tokenize(replacement);
    rewrite_body_tokens(&rep_tokens, replacement, ctx, state, &mut out);
    out
}

/// Strips `lowp`/`mediump`/`highp` inside struct definitions (Naga's
/// `parse_struct_declaration_list` does not accept member qualifiers yet).
fn strip_member_precision(raw: &str) -> String {
    let tokens = tokenize(raw);
    let mut out = String::with_capacity(raw.len());
    for tok in tokens {
        if tok.kind == TokenKind::Ident && matches!(tok.text(raw), "lowp" | "mediump" | "highp") {
            continue;
        }
        out.push_str(tok.text(raw));
    }
    out
}

fn preprocess_webgl_glsl(
    raw_source: &str,
    stage: naga::ShaderStage,
    webgl_version: WebGLVersion,
    extensions: WebGLExtensionFlags,
) -> Result<PreprocessedShader, String> {
    let normalized = raw_source.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.trim().is_empty() {
        return Err(String::from("ERROR: Shader source is empty\n"));
    }

    let tokens = tokenize(&normalized);

    // Phase 1: Validate `#version` & `#extension` directives and collect explicit
    // locations, explicit bindings, and sampler uniform names before emission.
    let mut dialect = ShaderDialect::Essl100;
    let mut version_token_idx: Option<usize> = None;
    let mut seen_non_trivia = false;

    for (idx, tok) in tokens.iter().enumerate() {
        if tok.is_trivia() {
            continue;
        }
        if tok.kind == TokenKind::Directive {
            if let Some((keyword, rest)) = split_directive(tok.text(&normalized)) {
                if keyword == "version" {
                    if seen_non_trivia || version_token_idx.is_some() {
                        return Err(String::from(
                            "ERROR: #version directive must occur before any other tokens\n",
                        ));
                    }
                    let parts: Vec<&str> = rest.split_whitespace().collect();
                    match parts.as_slice() {
                        ["100"] => {
                            dialect = ShaderDialect::Essl100;
                        },
                        ["300", "es"] => {
                            if webgl_version == WebGLVersion::WebGL1 {
                                return Err(String::from(
                                    "ERROR: #version 300 es is not supported in WebGL 1\n",
                                ));
                            }
                            dialect = ShaderDialect::Essl300Es;
                        },
                        _ => {
                            return Err(format!(
                                "ERROR: Unsupported WebGL GLSL version directive: {}\n",
                                tok.text(&normalized).trim()
                            ));
                        },
                    }
                    version_token_idx = Some(idx);
                }
            }
        }
        seen_non_trivia = true;
    }

    // Validate `#extension` directives now that `dialect` is known.
    for tok in &tokens {
        if tok.kind != TokenKind::Directive {
            continue;
        }
        let Some((keyword, rest)) = split_directive(tok.text(&normalized)) else {
            continue;
        };
        if keyword != "extension" {
            continue;
        }
        let Some((raw_name, raw_behavior)) = rest.split_once(':') else {
            return Err(format!(
                "ERROR: Malformed #extension directive: {}\n",
                tok.text(&normalized).trim()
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
            },
            "GL_OES_standard_derivatives" => {
                if dialect == ShaderDialect::Essl100
                    && behavior == "require"
                    && !extensions.oes_standard_derivatives
                {
                    return Err(String::from(
                        "ERROR: Extension GL_OES_standard_derivatives is not enabled\n",
                    ));
                }
            },
            "GL_EXT_shader_texture_lod" => {
                if dialect == ShaderDialect::Essl100
                    && behavior == "require"
                    && !extensions.ext_shader_texture_lod
                {
                    return Err(String::from(
                        "ERROR: Extension GL_EXT_shader_texture_lod is not enabled\n",
                    ));
                }
            },
            "GL_EXT_frag_depth" => {
                if dialect == ShaderDialect::Essl100
                    && behavior == "require"
                    && !extensions.ext_frag_depth
                {
                    return Err(String::from(
                        "ERROR: Extension GL_EXT_frag_depth is not enabled\n",
                    ));
                }
            },
            "GL_EXT_draw_buffers" => {},
            other => {
                if behavior == "require" {
                    return Err(format!("ERROR: Extension {other} is not supported\n"));
                }
            },
        }
    }

    // Pre-scan top-level declarations for explicit locations/bindings, sampler
    // uniforms, boolean uniforms, UBO bool members, and helper functions taking
    // sampler parameters.
    let mut used_in_locations: HashSet<u32> = HashSet::new();
    let mut used_out_locations: HashSet<u32> = HashSet::new();
    let mut used_bindings: HashSet<u32> = HashSet::new();
    let mut global_samplers: HashMap<String, SamplerRef> = HashMap::new();
    let mut bool_uniforms: HashMap<String, BoolUniformEntry> = HashMap::new();
    let mut ubo_bool_members: HashMap<(String, String), BoolUniformEntry> = HashMap::new();
    let mut helper_sampler_sigs: HashMap<String, Vec<HelperSamplerSig>> = HashMap::new();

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
                let quals = parse_top_level_qualifiers(&tokens, &normalized, idx);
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
                            let (_, ubo_bools) = rewrite_ubo_members(raw_members);
                            let (inst_name, _) =
                                parse_ubo_instance_tail(&tokens, &normalized, close_brace, end_idx);
                            for (mem_name, entry) in ubo_bools {
                                if let Some(ref inst) = inst_name {
                                    ubo_bool_members.insert((inst.clone(), mem_name), entry);
                                } else {
                                    bool_uniforms.insert(mem_name, entry);
                                }
                            }
                            idx = end_idx;
                            continue;
                        }
                        if let Some((ty, decls, end_idx)) =
                            parse_typed_declarators(&tokens, &normalized, quals.next_idx)
                        {
                            if let Some(spec) = sampler_spec(&ty) {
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
                            } else if let Some(spec) = bool_uniform_spec(&ty) {
                                for decl in decls {
                                    bool_uniforms.insert(
                                        decl.name,
                                        BoolUniformEntry {
                                            spec,
                                            is_array: !decl.array_suffix.is_empty(),
                                        },
                                    );
                                }
                            }
                            idx = end_idx;
                            continue;
                        }
                    } else if let Some((ty, decls, end_idx)) =
                        parse_typed_declarators(&tokens, &normalized, quals.next_idx)
                    {
                        if let Some(loc) = quals.layout.as_ref().and_then(|l| l.location) {
                            let first_span = decls.first().map_or(1, |decl| {
                                if decl.array_suffix.is_empty() {
                                    matrix_io_spec(&ty).map_or(1, |m| m.cols)
                                } else {
                                    decl.array_len.max(1)
                                }
                            });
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
                            for slot in loc..loc.saturating_add(first_span) {
                                target_set.insert(slot);
                            }
                        }
                        idx = end_idx;
                        continue;
                    }
                } else if let Some(header) =
                    parse_top_level_function_header(&tokens, &normalized, idx)
                {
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
                }
            }
            idx += 1;
        }
    }

    // Phase 2: Emit rewritten GLSL 450 core body + build `SymbolTable`.
    let mut symbols = SymbolTable::default();
    let mut next_in_location = 0u32;
    let mut next_out_location = 0u32;
    let mut next_binding = 0u32;
    let mut rewrite_state = BodyRewriteState::default();
    let mut matrix_inputs: Vec<MatrixIoVar> = Vec::new();
    let mut matrix_outputs: Vec<MatrixIoVar> = Vec::new();
    let empty_shadowed: HashSet<String> = HashSet::new();

    let mut body = String::with_capacity(normalized.len() + 256);
    let mut idx = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx];

        if tok.is_trivia() {
            body.push_str(tok.text(&normalized));
            idx += 1;
            continue;
        }

        if tok.kind == TokenKind::Directive {
            if Some(idx) == version_token_idx {
                body.push_str("// stripped webgl version\n");
                idx += 1;
                continue;
            }
            if let Some((keyword, _)) = split_directive(tok.text(&normalized)) {
                if keyword == "extension" {
                    body.push_str("// stripped webgl extension\n");
                    idx += 1;
                    continue;
                }
                if keyword == "define" {
                    let global_ctx = BodyRewriteCtx {
                        dialect,
                        stage,
                        extensions,
                        samplers: &global_samplers,
                        bool_uniforms: &bool_uniforms,
                        ubo_bool_members: &ubo_bool_members,
                        helper_sampler_sigs: &helper_sampler_sigs,
                        shadowed: &empty_shadowed,
                    };
                    let rewritten = rewrite_define_directive(
                        tok.text(&normalized),
                        &global_ctx,
                        &mut rewrite_state,
                    );
                    body.push_str(&rewritten);
                    idx += 1;
                    continue;
                }
            }
            body.push_str(tok.text(&normalized));
            idx += 1;
            continue;
        }

        if brace_depth == 0 && paren_depth == 0 && tok.kind == TokenKind::Ident {
            // Handle top-level `struct Name { ... };` definitions: strip member
            // precision qualifiers (unsupported by Naga's struct parser) and avoid
            // rewriting member names that happen to match sampler uniform names.
            if tok.text(&normalized) == "struct" {
                if let Some((open_brace, close_brace, end_idx)) =
                    find_struct_def_end(&tokens, &normalized, idx + 1)
                {
                    let header = &normalized[tok.start..tokens[open_brace].start];
                    let raw_members =
                        &normalized[tokens[open_brace].end..tokens[close_brace].start];
                    let clean_members = strip_member_precision(raw_members);
                    let tail = &normalized[tokens[close_brace].end..tokens[end_idx - 1].end];
                    body.push_str(&format!("{header}{{{clean_members}}}{tail}"));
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

            let quals = parse_top_level_qualifiers(&tokens, &normalized, idx);
            if let Some(storage) = quals.storage {
                // Handle standalone `layout(std140) uniform;` or `layout(...) in/out;`.
                if let Some(next_tok_idx) = next_non_trivia(&tokens, quals.next_idx) {
                    if tokens[next_tok_idx].kind == TokenKind::Punct
                        && tokens[next_tok_idx].text(&normalized) == ";"
                    {
                        if storage == StorageKind::Uniform {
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
                                None => alloc_free_slots(&mut used_bindings, &mut next_binding, 1),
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
                                out_layout_items.insert(0, String::from("std140"));
                            }
                            let layout_prefix = out_layout_items.join(", ");

                            let block_header_start =
                                next_non_trivia(&tokens, quals.next_idx).unwrap_or(quals.next_idx);
                            let block_name = normalized
                                [tokens[block_header_start].start..tokens[open_brace].start]
                                .trim();
                            let raw_members =
                                &normalized[tokens[open_brace].end..tokens[close_brace].start];
                            let (clean_members, _) = rewrite_ubo_members(raw_members);
                            let (instance_name, array_suffix) =
                                parse_ubo_instance_tail(&tokens, &normalized, close_brace, end_idx);
                            let tail =
                                &normalized[tokens[close_brace].end..tokens[end_idx - 1].end];

                            // Feed `std430` to Naga's GLSL parser so 2-row matrices
                            // (`mat2`, `mat2x2`, `mat3x2`, `mat4x2`) inside WebGL 2 UBOs
                            // bypass Naga's `UnsupportedMatrixWithTwoRowsInStd140` error;
                            // Naga's GLSL backend and our postprocessor emit valid
                            // `layout(std140)` (or user packing) for the target driver.
                            body.push_str(&format!(
                                "layout(std430, set = {set}, binding = {binding}) uniform {block_name} {{{clean_members}}}{tail}"
                            ));
                            symbols.ubo_blocks.push(UboBlockBinding {
                                set,
                                binding,
                                block_name: block_name.to_string(),
                                instance_name,
                                array_suffix,
                                layout_prefix,
                            });
                            idx = end_idx;
                            continue;
                        }

                        // Sub-case 2 & 3: Sampler uniform or default-block uniform.
                        if let Some((ty, decls, end_idx)) =
                            parse_typed_declarators(&tokens, &normalized, quals.next_idx)
                        {
                            if let Some(spec) = sampler_spec(&ty) {
                                for decl in decls {
                                    if !decl.array_suffix.is_empty() {
                                        return Err(format!(
                                            "ERROR: Sampler array '{}' is not supported by the naga GLSL backend\n",
                                            decl.name
                                        ));
                                    }
                                    let tex_binding =
                                        alloc_free_slots(&mut used_bindings, &mut next_binding, 1);
                                    let smp_binding =
                                        alloc_free_slots(&mut used_bindings, &mut next_binding, 1);
                                    body.push_str(&format!(
                                        "layout(set = 0, binding = {tex_binding}) uniform {} _naga_tex_{};\n\
                                         layout(set = 0, binding = {smp_binding}) uniform {} _naga_smp_{};",
                                        spec.texture_type,
                                        decl.name,
                                        spec.sampler_type,
                                        decl.name,
                                    ));
                                    symbols.samplers.push(SamplerBinding {
                                        tex_binding,
                                        orig_name: decl.name,
                                    });
                                }
                                idx = end_idx;
                                continue;
                            }

                            let emitted_ty = bool_uniform_spec(&ty)
                                .map(|spec| spec.int_type)
                                .unwrap_or(ty.as_str());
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
                                        ),
                                    }
                                } else {
                                    alloc_free_slots(&mut used_bindings, &mut next_binding, 1)
                                };
                                let set = quals.layout.as_ref().and_then(|l| l.set).unwrap_or(0);
                                if decl_i > 0 {
                                    body.push('\n');
                                }
                                body.push_str(&format!(
                                    "layout(set = {set}, binding = {binding}) uniform {prec_prefix}{emitted_ty} {}{};",
                                    decl.name, decl.array_suffix
                                ));
                                symbols.default_uniforms.push(DefaultUniformBinding {
                                    set,
                                    binding,
                                    orig_name: decl.name,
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
                        if let Some((ty, decls, end_idx)) =
                            parse_typed_declarators(&tokens, &normalized, quals.next_idx)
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
                                                for slot in loc..loc.saturating_add(mspec.cols) {
                                                    set.insert(slot);
                                                }
                                                (loc, true)
                                            },
                                            None => {
                                                let loc = if is_input {
                                                    alloc_free_slots(
                                                        &mut used_in_locations,
                                                        &mut next_in_location,
                                                        mspec.cols,
                                                    )
                                                } else {
                                                    alloc_free_slots(
                                                        &mut used_out_locations,
                                                        &mut next_out_location,
                                                        mspec.cols,
                                                    )
                                                };
                                                (loc, false)
                                            },
                                        };
                                        if decl_i > 0 {
                                            body.push('\n');
                                        }
                                        for col in 0..mspec.cols {
                                            body.push_str(&format!(
                                                "layout(location = {}) {interp_prefix}{sampling_prefix}{dir_kw} {prec_prefix}{} {}_col{col};\n",
                                                base_location + col,
                                                mspec.col_vec_type,
                                                decl.name,
                                            ));
                                        }
                                        body.push_str(&format!(
                                            "{prec_prefix}{} {};",
                                            mspec.mat_type, decl.name
                                        ));

                                        let mat_var = MatrixIoVar {
                                            orig_name: decl.name.clone(),
                                            mat_type: mspec.mat_type,
                                            cols: mspec.cols,
                                        };
                                        let mat_binding = MatrixLocationBinding {
                                            base_location,
                                            cols: mspec.cols,
                                            orig_name: decl.name,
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

                                let (location, is_explicit) = match explicit_loc {
                                    Some(loc) => {
                                        let set = if is_input {
                                            &mut used_in_locations
                                        } else {
                                            &mut used_out_locations
                                        };
                                        for slot in loc..loc.saturating_add(decl.array_len.max(1)) {
                                            set.insert(slot);
                                        }
                                        (loc, true)
                                    },
                                    None => {
                                        let loc = if is_input {
                                            alloc_free_slots(
                                                &mut used_in_locations,
                                                &mut next_in_location,
                                                decl.array_len,
                                            )
                                        } else {
                                            alloc_free_slots(
                                                &mut used_out_locations,
                                                &mut next_out_location,
                                                decl.array_len,
                                            )
                                        };
                                        (loc, false)
                                    },
                                };

                                if decl_i > 0 {
                                    body.push('\n');
                                }
                                body.push_str(&format!(
                                    "layout(location = {location}) {interp_prefix}{sampling_prefix}{dir_kw} {prec_prefix}{ty} {}{};",
                                    decl.name, decl.array_suffix
                                ));

                                let entry = LocationBinding {
                                    location,
                                    orig_name: decl.name,
                                    explicit_location: is_explicit,
                                    array_len: decl.array_len,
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
            } else if let Some(header) = parse_top_level_function_header(&tokens, &normalized, idx)
            {
                let param_names: HashSet<&str> = header
                    .params
                    .iter()
                    .filter_map(|p| p.name.as_deref())
                    .collect();

                let mut emitted_params: Vec<String> = Vec::new();
                let mut local_samplers = global_samplers.clone();
                let mut local_shadowed: HashSet<String> = HashSet::new();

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
                    body.push_str(&format!(
                        "{ret_ty}{} {}({});",
                        header.return_array_suffix,
                        header.name,
                        emitted_params.join(", ")
                    ));
                    idx = header.body_or_semi_idx + 1;
                    continue;
                }

                if let Some(close_brace) =
                    find_matching_delim(&tokens, &normalized, header.body_or_semi_idx, "{", "}")
                {
                    let fn_ctx = BodyRewriteCtx {
                        dialect,
                        stage,
                        extensions,
                        samplers: &local_samplers,
                        bool_uniforms: &bool_uniforms,
                        ubo_bool_members: &ubo_bool_members,
                        helper_sampler_sigs: &helper_sampler_sigs,
                        shadowed: &local_shadowed,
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
                            let cols_args: Vec<String> = (0..mat.cols)
                                .map(|c| format!("{}_col{c}", mat.orig_name))
                                .collect();
                            reconstruct_stmts.push_str(&format!(
                                "    {} = {}({});\n",
                                mat.orig_name,
                                mat.mat_type,
                                cols_args.join(", ")
                            ));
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
                                    body.push_str(&format!(
                                        "    {}_col{col} = {}[{col}];\n",
                                        mat.orig_name, mat.orig_name
                                    ));
                                }
                            }
                            body.push('}');
                        }
                    } else {
                        body.push_str(&format!(
                            "{ret_ty}{} {}({}) ",
                            header.return_array_suffix,
                            header.name,
                            emitted_params.join(", ")
                        ));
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

        // Non-interface token (consts, global initializers, fallback blocks).
        let global_ctx = BodyRewriteCtx {
            dialect,
            stage,
            extensions,
            samplers: &global_samplers,
            bool_uniforms: &bool_uniforms,
            ubo_bool_members: &ubo_bool_members,
            helper_sampler_sigs: &helper_sampler_sigs,
            shadowed: &empty_shadowed,
        };
        if tok.kind == TokenKind::Punct {
            match tok.text(&normalized) {
                "{" => {
                    let block_start = idx;
                    let mut depth = 1usize;
                    let mut scan = idx + 1;
                    while scan < tokens.len() && depth > 0 {
                        if tokens[scan].kind == TokenKind::Punct {
                            if tokens[scan].text(&normalized) == "{" {
                                depth += 1;
                            } else if tokens[scan].text(&normalized) == "}" {
                                depth -= 1;
                            }
                        }
                        scan += 1;
                    }
                    rewrite_body_tokens(
                        &tokens[block_start..scan],
                        &normalized,
                        &global_ctx,
                        &mut rewrite_state,
                        &mut body,
                    );
                    idx = scan;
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

        rewrite_body_tokens(
            &tokens[idx..=idx],
            &normalized,
            &global_ctx,
            &mut rewrite_state,
            &mut body,
        );
        idx += 1;
    }

    if rewrite_state.uses_frag_color && rewrite_state.uses_frag_data {
        return Err(String::from(
            "ERROR: Shader cannot statically reference both gl_FragColor and gl_FragData\n",
        ));
    }

    let mut final_source = String::with_capacity(body.len() + 256);
    final_source.push_str("#version 450 core\n");
    if dialect == ShaderDialect::Essl100 {
        if extensions.oes_standard_derivatives {
            final_source.push_str("#define GL_OES_standard_derivatives 1\n");
        }
        if extensions.ext_shader_texture_lod {
            final_source.push_str("#define GL_EXT_shader_texture_lod 1\n");
        }
        if extensions.ext_frag_depth {
            final_source.push_str("#define GL_EXT_frag_depth 1\n");
        }
        if extensions.max_draw_buffers > 1 {
            final_source.push_str("#define GL_EXT_draw_buffers 1\n");
        }
    }
    if rewrite_state.uses_depth_range {
        let depth_binding = alloc_free_slots(&mut used_bindings, &mut next_binding, 1);
        symbols.depth_range_binding = Some(depth_binding);
        final_source.push_str(&format!(
            "struct {DEPTH_RANGE_STRUCT_NAME} {{\n    float near;\n    float far;\n    float diff;\n}};\n\
             layout(set = 0, binding = {depth_binding}) uniform {DEPTH_RANGE_STRUCT_NAME} {DEPTH_RANGE_UNIFORM_NAME};\n"
        ));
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
        let draw_buffers = extensions.max_draw_buffers.max(1);
        final_source.push_str(&format!(
            "layout(location = 0) out vec4 _naga_gl_FragData[{draw_buffers}];\n"
        ));
        symbols.outputs.push(LocationBinding {
            location: 0,
            orig_name: String::from("webgl_FragData"),
            explicit_location: true,
            array_len: draw_buffers,
            is_builtin_frag_output: true,
        });
    }
    final_source.push_str(&body);

    Ok(PreprocessedShader {
        source: final_source,
        symbols,
    })
}

/// Replaces whole-identifier matches using a lookup table so prefixes like
/// `_p2vs_location1` never match `_p2vs_location10`.
fn replace_identifiers(source: &str, replacements: &HashMap<String, String>) -> String {
    if replacements.is_empty() {
        return source.to_string();
    }
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;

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
                out.push_str(replacement);
            } else {
                out.push_str(ident);
            }
        } else {
            let ch_len = source[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&source[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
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

fn rewrite_matrix_io_decl_line(
    trimmed: &str,
    col0_map: &HashMap<String, &MatrixLocationBinding>,
    drop_cols: &HashSet<String>,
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
    let words: Vec<&str> = after_layout.split_whitespace().collect();
    let Some(dir_idx) = words.iter().position(|&w| w == "in" || w == "out") else {
        return MatrixDeclAction::Keep;
    };
    if words.len() != dir_idx + 3 {
        return MatrixDeclAction::Keep;
    }
    let var_name = words[dir_idx + 2];
    if drop_cols.contains(var_name) {
        return MatrixDeclAction::Drop;
    }
    let Some(mat) = col0_map.get(var_name) else {
        return MatrixDeclAction::Keep;
    };
    let mut rebuilt = String::new();
    if had_layout && mat.explicit_location {
        rebuilt.push_str(&format!("layout(location = {}) ", mat.base_location));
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

/// Strips whole-identifier `<naga_var>.` prefixes used when Naga accesses
/// members of an anonymous WebGL 2 UBO block (`layout(std140) uniform Block { ... };`).
fn strip_anonymous_ubo_prefixes(source: &str, prefixes: &HashSet<String>) -> String {
    if prefixes.is_empty() {
        return source.to_string();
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
    out
}

/// Postprocesses Naga's emitted GLSL to restore Servo's WebGL runtime contract:
///
/// 1. Unwraps Naga's synthetic `layout(std140) uniform <T>_block_NStage { <T> _group_0_binding_B_st; };`
///    back into plain default-block `uniform <T> _u<name>;` declarations so
///    `glGetUniformLocation` and `glUniform*` work identically to ANGLE.
/// 2. Unwraps user WebGL 2 Uniform Interface Blocks (`layout(std140) uniform _uBlock { ... } [_uinst];`)
///    so `glGetUniformBlockIndex`, `glGetActiveUniformBlockName`, and
///    `glGetUniformIndices` match `components/webgl/webgl_thread.rs`.
/// 3. Restores matrix vertex attributes / varyings (`in mat4 _ua_instance;`),
///    built-in `gl_DepthRange`, and `_u`-prefixed struct field names while
///    stripping synthetic `naga_vs_first_instance` and implicit `layout(location = N)`.
fn postprocess_naga_glsl(
    raw_glsl: &str,
    stage: naga::ShaderStage,
    symbols: &SymbolTable,
    struct_member_renames: &HashMap<String, String>,
) -> String {
    let stage_suffix = match stage {
        naga::ShaderStage::Vertex => "vs",
        naga::ShaderStage::Fragment => "fs",
        _ => "cs",
    };

    let mut ident_map: HashMap<String, String> = struct_member_renames.clone();
    let mut default_uniform_naga_names: HashSet<String> = HashSet::new();
    let mut ubo_by_naga_var: HashMap<String, &UboBlockBinding> = HashMap::new();
    let mut anonymous_ubo_naga_vars: HashSet<String> = HashSet::new();
    let mut strip_location_for_naga_names: HashSet<String> = HashSet::new();

    for uniform in &symbols.default_uniforms {
        let naga_name = format!(
            "_group_{}_binding_{}_{stage_suffix}",
            uniform.set, uniform.binding
        );
        let target_name = format!("{SERVO_GLSL_NAME_PREFIX}{}", uniform.orig_name);
        default_uniform_naga_names.insert(naga_name.clone());
        ident_map.insert(naga_name, target_name);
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

    let in_prefix = match stage {
        naga::ShaderStage::Vertex => "_p2vs_location",
        naga::ShaderStage::Fragment => "_vs2fs_location",
        _ => "_in_location",
    };
    for input in &symbols.inputs {
        let count = input.array_len.max(1);
        for offset in 0..count {
            let loc = input.location + offset;
            let naga_name = format!("{in_prefix}{loc}");
            let target_name = if count == 1 {
                format!("{SERVO_GLSL_NAME_PREFIX}{}", input.orig_name)
            } else {
                format!("{SERVO_GLSL_NAME_PREFIX}{}_{offset}", input.orig_name)
            };
            if !input.explicit_location {
                strip_location_for_naga_names.insert(naga_name.clone());
            }
            ident_map.insert(naga_name, target_name);
        }
    }

    let out_prefix = match stage {
        naga::ShaderStage::Vertex => "_vs2fs_location",
        naga::ShaderStage::Fragment => "_fs2p_location",
        _ => "_out_location",
    };
    for output in &symbols.outputs {
        let count = output.array_len.max(1);
        for offset in 0..count {
            let loc = output.location + offset;
            let naga_name = format!("{out_prefix}{loc}");
            let target_name = if output.is_builtin_frag_output {
                if count == 1 {
                    output.orig_name.clone()
                } else {
                    format!("{}_{offset}", output.orig_name)
                }
            } else if count == 1 {
                format!("{SERVO_GLSL_NAME_PREFIX}{}", output.orig_name)
            } else {
                format!("{SERVO_GLSL_NAME_PREFIX}{}_{offset}", output.orig_name)
            };
            if !output.explicit_location && stage == naga::ShaderStage::Vertex {
                strip_location_for_naga_names.insert(naga_name.clone());
            }
            ident_map.insert(naga_name, target_name);
        }
    }

    let mut matrix_col0_map: HashMap<String, &MatrixLocationBinding> = HashMap::new();
    let mut matrix_drop_cols: HashSet<String> = HashSet::new();
    for mat_in in &symbols.matrix_inputs {
        for col in 0..mat_in.cols {
            let naga_name = format!("{in_prefix}{}", mat_in.base_location + col);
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
            let naga_name = format!("{out_prefix}{}", mat_out.base_location + col);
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
    let struct_by_name: HashMap<&str, &NagaStructBlock> =
        struct_blocks.iter().map(|b| (b.name.as_str(), b)).collect();
    let mut struct_start_to_idx: HashMap<usize, usize> = HashMap::new();
    let mut inside_struct_line: HashSet<usize> = HashSet::new();
    for (block_idx, block) in struct_blocks.iter().enumerate() {
        struct_start_to_idx.insert(block.start_line, block_idx);
        for line_i in block.start_line..=block.end_line {
            inside_struct_line.insert(line_i);
        }
    }

    let mut force_drop_structs: HashSet<String> = HashSet::new();
    let mut candidate_drop_structs: HashSet<String> = HashSet::new();
    if symbols.depth_range_binding.is_some() {
        force_drop_structs.insert(DEPTH_RANGE_STRUCT_NAME.to_string());
    }

    let first_instance_decl = format!("uniform uint {NAGA_FIRST_INSTANCE_UNIFORM};");
    let mut rewritten_non_struct: Vec<Option<String>> = vec![None; lines.len()];

    for (line_idx, &line) in lines.iter().enumerate() {
        if inside_struct_line.contains(&line_idx) {
            continue;
        }
        let trimmed = line.trim();
        let newline = if line.ends_with('\n') { "\n" } else { "" };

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

                if let Some((_, ubo)) = ubo_by_naga_var
                    .iter()
                    .find(|(sym, _)| contains_identifier(inner, sym))
                {
                    let struct_type_name = inner.split_whitespace().next().unwrap_or("");
                    if let Some(block_def) = struct_by_name.get(struct_type_name) {
                        candidate_drop_structs.insert(struct_type_name.to_string());
                        let unwrapped = if let Some(ref inst) = ubo.instance_name {
                            format!(
                                "layout({}) uniform {SERVO_GLSL_NAME_PREFIX}{} {{\n{}}} {SERVO_GLSL_NAME_PREFIX}{}{};{newline}",
                                ubo.layout_prefix,
                                ubo.block_name,
                                block_def.body_lines,
                                inst,
                                ubo.array_suffix,
                            )
                        } else {
                            format!(
                                "layout({}) uniform {SERVO_GLSL_NAME_PREFIX}{} {{\n{}}};{newline}",
                                ubo.layout_prefix, ubo.block_name, block_def.body_lines,
                            )
                        };
                        rewritten_non_struct[line_idx] = Some(unwrapped);
                        continue;
                    }
                }

                let inner_has_default_uniform = default_uniform_naga_names
                    .iter()
                    .any(|sym| contains_identifier(inner, sym));
                if inner_has_default_uniform {
                    rewritten_non_struct[line_idx] = Some(format!("uniform {inner}{newline}"));
                    continue;
                }
            }
        }

        // Collapse lowered matrix vertex attributes / varyings back into `in/out matN _u<name>;`.
        match rewrite_matrix_io_decl_line(trimmed, &matrix_col0_map, &matrix_drop_cols) {
            MatrixDeclAction::Drop => continue,
            MatrixDeclAction::Replace(rebuilt) => {
                rewritten_non_struct[line_idx] = Some(format!("{rebuilt}{newline}"));
                continue;
            },
            MatrixDeclAction::Keep => {},
        }

        // Strip synthetic `layout(location = N) ` from implicit-location inputs/varyings.
        if let Some(rest) = trimmed.strip_prefix("layout(location = ") {
            if let Some(close_idx) = rest.find(") ") {
                let after_layout = &rest[close_idx + 2..];
                let should_strip = strip_location_for_naga_names
                    .iter()
                    .any(|sym| contains_identifier(after_layout, sym));
                if should_strip {
                    rewritten_non_struct[line_idx] = Some(format!("{after_layout}{newline}"));
                    continue;
                }
            }
        }

        rewritten_non_struct[line_idx] = Some(line.to_string());
    }

    let mut non_struct_text = String::with_capacity(raw_glsl.len());
    for entry in rewritten_non_struct.iter().flatten() {
        non_struct_text.push_str(entry);
    }

    let mut dropped_structs: HashSet<String> = force_drop_structs;
    for candidate in candidate_drop_structs {
        let used_in_body = contains_identifier(&non_struct_text, &candidate);
        let used_in_other_struct = struct_blocks.iter().any(|b| {
            b.name != candidate
                && !dropped_structs.contains(&b.name)
                && contains_identifier(&b.body_lines, &candidate)
        });
        if !used_in_body && !used_in_other_struct {
            dropped_structs.insert(candidate);
        }
    }

    let mut assembled = String::with_capacity(raw_glsl.len());
    let mut line_idx = 0usize;
    while line_idx < lines.len() {
        if let Some(&block_idx) = struct_start_to_idx.get(&line_idx) {
            let block = &struct_blocks[block_idx];
            if !dropped_structs.contains(&block.name) {
                for l in &lines[block.start_line..=block.end_line] {
                    assembled.push_str(l);
                }
            }
            line_idx = block.end_line + 1;
            continue;
        }
        if let Some(ref text) = rewritten_non_struct[line_idx] {
            assembled.push_str(text);
        }
        line_idx += 1;
    }

    let stripped = strip_anonymous_ubo_prefixes(&assembled, &anonymous_ubo_naga_vars);
    replace_identifiers(&stripped, &ident_map)
}

fn contains_identifier(haystack: &str, needle: &str) -> bool {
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
            if &haystack[start..i] == needle {
                return true;
            }
        } else {
            let ch_len = haystack[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
    }
    false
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
            glsl_back::Version::Desktop(140)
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
                    .contains("uniform int _uu_extrude;")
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
                    .contains("uniform int _uu_use_tint;")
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

        assert!(out.translated_source.contains("uniform int _uu_flag;"));
        assert!(out.translated_source.contains("uniform int _uu_flags[2];"));
        assert!(out.translated_source.contains("uniform ivec2 _uu_mask;"));
        assert!(out.translated_source.contains("float pick(bool "));
        assert!(!out.translated_source.contains("_group_0_binding_"));
    }
}
