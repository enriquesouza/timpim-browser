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
/// when looking up uniforms, attributes, and fragment outputs in compiled GLSL.
const SERVO_GLSL_NAME_PREFIX: &str = "_u";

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
    let module = frontend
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
        // Image load bounds checks query textureQueryLevels/textureSamples,
        // which are desktop-GL-only features in Naga's GLSL backend.
        image_load: if target_version.is_es() {
            BoundsCheckPolicy::Unchecked
        } else {
            BoundsCheckPolicy::Restrict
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

    let translated_source = postprocess_naga_glsl(&raw_glsl, stage, &preprocessed.symbols);

    Ok(TranslationOutput {
        translated_source,
        info_log: String::new(),
    })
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

#[derive(Debug)]
struct LocationBinding {
    location: u32,
    orig_name: String,
    explicit_location: bool,
    array_len: u32,
    is_builtin_frag_output: bool,
}

#[derive(Debug)]
struct DefaultUniformBinding {
    binding: u32,
    orig_name: String,
}

#[derive(Debug)]
struct SamplerBinding {
    tex_binding: u32,
    orig_name: String,
}

#[derive(Debug, Default)]
struct SymbolTable {
    inputs: Vec<LocationBinding>,
    outputs: Vec<LocationBinding>,
    default_uniforms: Vec<DefaultUniformBinding>,
    samplers: Vec<SamplerBinding>,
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

/// Rewrites identifier references inside shader bodies and `#define` bodies.
#[allow(clippy::too_many_arguments)]
fn rewrite_body_tokens(
    tokens: &[Token],
    source: &str,
    dialect: ShaderDialect,
    stage: naga::ShaderStage,
    extensions: WebGLExtensionFlags,
    sampler_ctors: &HashMap<String, &'static str>,
    uses_frag_color: &mut bool,
    uses_frag_data: &mut bool,
    out: &mut String,
) {
    let mut prev_non_trivia: Option<usize> = None;
    for (idx, tok) in tokens.iter().enumerate() {
        let text = tok.text(source);
        if tok.kind == TokenKind::Directive {
            if let Some((keyword, _)) = split_directive(text) {
                if keyword == "define" {
                    let rewritten = rewrite_define_directive(
                        text,
                        dialect,
                        stage,
                        extensions,
                        sampler_ctors,
                        uses_frag_color,
                        uses_frag_data,
                    );
                    out.push_str(&rewritten);
                    continue;
                }
            }
            out.push_str(text);
            continue;
        }
        if tok.kind == TokenKind::Ident {
            let preceded_by_dot = prev_non_trivia.is_some_and(|p| {
                tokens[p].kind == TokenKind::Punct && tokens[p].text(source) == "."
            });
            let followed_by_lparen = next_non_trivia(tokens, idx + 1).is_some_and(|n| {
                tokens[n].kind == TokenKind::Punct && tokens[n].text(source) == "("
            });

            if !preceded_by_dot {
                if dialect == ShaderDialect::Essl100 && followed_by_lparen {
                    if let Some(mapped) = rewrite_essl100_texture_fn(text, extensions) {
                        out.push_str(mapped);
                        prev_non_trivia = Some(idx);
                        continue;
                    }
                }

                if let Some(&ctor) = sampler_ctors.get(text) {
                    out.push_str(&format!("{ctor}(_naga_tex_{text}, _naga_smp_{text})"));
                    prev_non_trivia = Some(idx);
                    continue;
                }

                if dialect == ShaderDialect::Essl100 && stage == naga::ShaderStage::Fragment {
                    if text == "gl_FragColor" {
                        *uses_frag_color = true;
                        out.push_str("_naga_gl_FragColor");
                        prev_non_trivia = Some(idx);
                        continue;
                    }
                    if text == "gl_FragData" {
                        *uses_frag_data = true;
                        out.push_str("_naga_gl_FragData");
                        prev_non_trivia = Some(idx);
                        continue;
                    }
                    if text == "gl_FragDepthEXT" && extensions.ext_frag_depth {
                        out.push_str("gl_FragDepth");
                        prev_non_trivia = Some(idx);
                        continue;
                    }
                }

                if dialect == ShaderDialect::Essl300Es && stage == naga::ShaderStage::Vertex {
                    if text == "gl_VertexID" {
                        out.push_str("int(gl_VertexIndex)");
                        prev_non_trivia = Some(idx);
                        continue;
                    }
                    if text == "gl_InstanceID" {
                        out.push_str("int(gl_InstanceIndex)");
                        prev_non_trivia = Some(idx);
                        continue;
                    }
                }
            }
        }

        out.push_str(text);
        if !tok.is_trivia() {
            prev_non_trivia = Some(idx);
        }
    }
}

/// Rewrites identifier references inside the replacement list of a `#define`
/// directive while preserving `#define <NAME>[(params)]`.
#[allow(clippy::too_many_arguments)]
fn rewrite_define_directive(
    raw: &str,
    dialect: ShaderDialect,
    stage: naga::ShaderStage,
    extensions: WebGLExtensionFlags,
    sampler_ctors: &HashMap<String, &'static str>,
    uses_frag_color: &mut bool,
    uses_frag_data: &mut bool,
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
    rewrite_body_tokens(
        &rep_tokens,
        replacement,
        dialect,
        stage,
        extensions,
        sampler_ctors,
        uses_frag_color,
        uses_frag_data,
        &mut out,
    );
    out
}

/// Strips `lowp`/`mediump`/`highp` inside UBO block bodies (Naga's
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

    // Pre-scan top-level declarations for explicit locations/bindings and sampler uniforms.
    let mut used_in_locations: HashSet<u32> = HashSet::new();
    let mut used_out_locations: HashSet<u32> = HashSet::new();
    let mut used_bindings: HashSet<u32> = HashSet::new();
    let mut sampler_ctors: HashMap<String, &'static str> = HashMap::new();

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
                    if let Some(loc) = quals.layout.as_ref().and_then(|l| l.location) {
                        match storage {
                            StorageKind::Attribute | StorageKind::In => {
                                used_in_locations.insert(loc);
                            },
                            StorageKind::Out => {
                                used_out_locations.insert(loc);
                            },
                            StorageKind::Varying => {
                                if stage == naga::ShaderStage::Vertex {
                                    used_out_locations.insert(loc);
                                } else {
                                    used_in_locations.insert(loc);
                                }
                            },
                            StorageKind::Uniform => {},
                        }
                    }
                    if let Some(binding) = quals.layout.as_ref().and_then(|l| l.binding) {
                        used_bindings.insert(binding);
                    }
                    if storage == StorageKind::Uniform {
                        if let Some((_, _, end_idx)) =
                            find_ubo_block_end(&tokens, &normalized, quals.next_idx)
                        {
                            idx = end_idx;
                            continue;
                        }
                        if let Some((ty, decls, end_idx)) =
                            parse_typed_declarators(&tokens, &normalized, quals.next_idx)
                        {
                            if let Some(spec) = sampler_spec(&ty) {
                                for decl in decls {
                                    sampler_ctors.insert(decl.name, spec.constructor);
                                }
                            }
                            idx = end_idx;
                            continue;
                        }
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
    let mut uses_frag_color = false;
    let mut uses_frag_data = false;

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
                    let rewritten = rewrite_define_directive(
                        tok.text(&normalized),
                        dialect,
                        stage,
                        extensions,
                        &sampler_ctors,
                        &mut uses_frag_color,
                        &mut uses_frag_data,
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
                            let mut layout_items: Vec<String> = quals
                                .layout
                                .as_ref()
                                .map(|l| l.other_items.clone())
                                .unwrap_or_default();
                            if !layout_items
                                .iter()
                                .any(|item| item == "std140" || item == "std430")
                            {
                                layout_items.insert(0, String::from("std140"));
                            }
                            layout_items.push(format!("set = {set}"));
                            layout_items.push(format!("binding = {binding}"));

                            let block_header_start =
                                next_non_trivia(&tokens, quals.next_idx).unwrap_or(quals.next_idx);
                            let block_name = normalized
                                [tokens[block_header_start].start..tokens[open_brace].start]
                                .trim();
                            let raw_members =
                                &normalized[tokens[open_brace].end..tokens[close_brace].start];
                            let clean_members = strip_member_precision(raw_members);
                            let tail =
                                &normalized[tokens[close_brace].end..tokens[end_idx - 1].end];

                            body.push_str(&format!(
                                "layout({}) uniform {block_name} {{{clean_members}}}{tail}",
                                layout_items.join(", ")
                            ));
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
                                    "layout(set = {set}, binding = {binding}) uniform {prec_prefix}{ty} {}{};",
                                    decl.name, decl.array_suffix
                                ));
                                symbols.default_uniforms.push(DefaultUniformBinding {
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
            }
        }

        // Non-interface token (function definitions, structs, consts, statements).
        // When entering a `{ ... }` block at top level, rewrite the entire block
        // via `rewrite_body_tokens` so dot-access and lookahead work cleanly.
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
                        dialect,
                        stage,
                        extensions,
                        &sampler_ctors,
                        &mut uses_frag_color,
                        &mut uses_frag_data,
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

        // Single non-block top-level token (e.g., global initializer or function header).
        rewrite_body_tokens(
            &tokens[idx..=idx],
            &normalized,
            dialect,
            stage,
            extensions,
            &sampler_ctors,
            &mut uses_frag_color,
            &mut uses_frag_data,
            &mut body,
        );
        idx += 1;
    }

    if uses_frag_color && uses_frag_data {
        return Err(String::from(
            "ERROR: Shader cannot statically reference both gl_FragColor and gl_FragData\n",
        ));
    }

    let mut final_source = String::with_capacity(body.len() + 128);
    final_source.push_str("#version 450 core\n");
    if uses_frag_color {
        final_source.push_str("layout(location = 0) out vec4 _naga_gl_FragColor;\n");
        symbols.outputs.push(LocationBinding {
            location: 0,
            orig_name: String::from("webgl_FragColor"),
            explicit_location: true,
            array_len: 1,
            is_builtin_frag_output: true,
        });
    } else if uses_frag_data {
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

/// Postprocesses Naga's emitted GLSL to restore Servo's WebGL runtime contract:
///
/// 1. Unwraps Naga's synthetic `layout(std140) uniform <T>_block_NStage { <T> _group_0_binding_B_st; };`
///    back into plain default-block `uniform <T> _u<name>;` declarations so
///    `glGetUniformLocation` and `glUniform*` work identically to ANGLE.
/// 2. Renames Naga's `_group_0_binding_*`, `_p2vs_location*`, `_vs2fs_location*`,
///    and `_fs2p_location*` symbols back to `_u<orig_name>` (matching
///    `components/webgl/webgl_thread.rs`'s `ANGLE_NAME_PREFIX = "_u"`), ensuring
///    independent vertex/fragment stages link varyings by name.
/// 3. Strips synthetic `layout(location = N)` from vertex inputs and varyings that
///    did not specify an explicit location in the WebGL source so
///    `glBindAttribLocation` continues to take effect.
fn postprocess_naga_glsl(
    raw_glsl: &str,
    stage: naga::ShaderStage,
    symbols: &SymbolTable,
) -> String {
    let stage_suffix = match stage {
        naga::ShaderStage::Vertex => "vs",
        naga::ShaderStage::Fragment => "fs",
        _ => "cs",
    };

    let mut ident_map: HashMap<String, String> = HashMap::new();
    let mut default_uniform_naga_names: HashSet<String> = HashSet::new();
    let mut strip_location_for_naga_names: HashSet<String> = HashSet::new();

    for uniform in &symbols.default_uniforms {
        let naga_name = format!("_group_0_binding_{}_{stage_suffix}", uniform.binding);
        let target_name = format!("{SERVO_GLSL_NAME_PREFIX}{}", uniform.orig_name);
        default_uniform_naga_names.insert(naga_name.clone());
        ident_map.insert(naga_name, target_name);
    }

    for sampler in &symbols.samplers {
        let naga_name = format!("_group_0_binding_{}_{stage_suffix}", sampler.tex_binding);
        let target_name = format!("{SERVO_GLSL_NAME_PREFIX}{}", sampler.orig_name);
        ident_map.insert(naga_name, target_name);
    }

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

    let mut rewritten_lines = String::with_capacity(raw_glsl.len());
    for line in raw_glsl.split_inclusive('\n') {
        let trimmed = line.trim();

        // Unwrap synthetic default-block uniform UBOs:
        // `layout(std140) uniform <block_name> { <inner_decl>; };`
        if trimmed.starts_with("layout(std140) uniform ") && trimmed.ends_with(" };") {
            if let Some(brace_pos) = trimmed.find(" { ") {
                let inner = &trimmed[brace_pos + 3..trimmed.len() - 3];
                let inner_has_default_uniform = default_uniform_naga_names
                    .iter()
                    .any(|sym| contains_identifier(inner, sym));
                if inner_has_default_uniform {
                    rewritten_lines.push_str("uniform ");
                    rewritten_lines.push_str(inner);
                    if line.ends_with('\n') {
                        rewritten_lines.push('\n');
                    }
                    continue;
                }
            }
        }

        // Strip synthetic `layout(location = N) ` from implicit-location inputs/varyings.
        if let Some(rest) = trimmed.strip_prefix("layout(location = ") {
            if let Some(close_idx) = rest.find(") ") {
                let after_layout = &rest[close_idx + 2..];
                let should_strip = strip_location_for_naga_names
                    .iter()
                    .any(|sym| contains_identifier(after_layout, sym));
                if should_strip {
                    rewritten_lines.push_str(after_layout);
                    if line.ends_with('\n') {
                        rewritten_lines.push('\n');
                    }
                    continue;
                }
            }
        }

        rewritten_lines.push_str(line);
    }

    replace_identifiers(&rewritten_lines, &ident_map)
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
}
