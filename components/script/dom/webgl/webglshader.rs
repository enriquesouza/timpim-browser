/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://www.khronos.org/registry/webgl/specs/latest/1.0/webgl.idl
use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use script_bindings::cell::DomRefCell;
use script_bindings::domstring::{EncodedBytes, TracedDOMString};
use script_bindings::reflector::{DomObject, reflect_weak_referenceable_dom_object};
use script_bindings::weakref::WeakRef;
use servo_canvas_traits::webgl::{
    GLLimits, GlType, WebGLCommand, WebGLError, WebGLResult, WebGLSLVersion, WebGLShaderId,
    WebGLVersion, webgl_channel,
};
#[cfg(feature = "webgl")]
use {
    crate::dom::webgl::extensions::WebGLExtensions,
    crate::dom::webgl::extensions::extfragdepth::EXTFragDepth,
    crate::dom::webgl::extensions::extshadertexturelod::EXTShaderTextureLod,
    crate::dom::webgl::extensions::oesstandardderivatives::OESStandardDerivatives,
    crate::dom::webgl::webglobject::WebGLObject,
    crate::dom::webgl::webglrenderingcontext::{Operation, WebGLRenderingContext},
    crate::dom::webglrenderingcontext::capture_webgl_backtrace,
};

use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::webgl::naga_translator;

#[derive(Clone, Copy, Debug, JSTraceable, MallocSizeOf, PartialEq)]
pub(crate) enum ShaderCompilationStatus {
    NotCompiled,
    Succeeded,
    Failed,
}

#[derive(JSTraceable, MallocSizeOf)]
struct DroppableWebGLShader {
    context: WeakRef<WebGLRenderingContext>,
    #[no_trace]
    id: WebGLShaderId,
    marked_for_deletion: Cell<bool>,
}

impl DroppableWebGLShader {
    fn send_with_fallibility(&self, command: WebGLCommand, fallibility: Operation) {
        if let Some(root) = self.context.root() {
            let result = root.sender().send(command, capture_webgl_backtrace());
            if matches!(fallibility, Operation::Infallible) {
                result.expect("Operation failed");
            }
        }
    }

    fn mark_for_deletion(&self, operation_fallibility: Operation) {
        if !self.marked_for_deletion.get() {
            self.marked_for_deletion.set(true);
            self.send_with_fallibility(WebGLCommand::DeleteShader(self.id), operation_fallibility);
        }
    }
}

impl Drop for DroppableWebGLShader {
    fn drop(&mut self) {
        self.mark_for_deletion(Operation::Fallible);
    }
}

#[dom_struct]
pub(crate) struct WebGLShader {
    webgl_object: WebGLObject,
    gl_type: u32,
    source: DomRefCell<TracedDOMString>,
    info_log: DomRefCell<TracedDOMString>,
    attached_counter: Cell<u32>,
    compilation_status: Cell<ShaderCompilationStatus>,
    droppable: DroppableWebGLShader,
}

impl WebGLShader {
    fn new_inherited(context: &WebGLRenderingContext, id: WebGLShaderId, shader_type: u32) -> Self {
        Self {
            webgl_object: WebGLObject::new_inherited(context),
            gl_type: shader_type,
            source: Default::default(),
            info_log: Default::default(),
            attached_counter: Cell::new(0),
            compilation_status: Cell::new(ShaderCompilationStatus::NotCompiled),
            droppable: DroppableWebGLShader {
                context: WeakRef::new(context),
                id,
                marked_for_deletion: Cell::new(false),
            },
        }
    }

    pub(crate) fn maybe_new(
        cx: &mut JSContext,
        context: &WebGLRenderingContext,
        shader_type: u32,
    ) -> Option<DomRoot<Self>> {
        let (sender, receiver) = webgl_channel().unwrap();
        context.send_command(WebGLCommand::CreateShader(shader_type, sender));
        receiver
            .recv()
            .unwrap()
            .map(|id| WebGLShader::new(cx, context, id, shader_type))
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        context: &WebGLRenderingContext,
        id: WebGLShaderId,
        shader_type: u32,
    ) -> DomRoot<Self> {
        reflect_weak_referenceable_dom_object(
            cx,
            Rc::new(WebGLShader::new_inherited(context, id, shader_type)),
            &*context.global(),
        )
    }
}

impl WebGLShader {
    pub(crate) fn id(&self) -> WebGLShaderId {
        self.droppable.id
    }

    pub(crate) fn gl_type(&self) -> u32 {
        self.gl_type
    }

    fn update_associated_memory_size(&self) {
        let total_bytes =
            self.source.borrow().len_utf8_or_latin1() + self.info_log.borrow().len_utf8_or_latin1();
        self.reflector().update_memory_size(self, total_bytes);
    }

    #[expect(unsafe_code)]
    fn translate_source(
        &self,
        api_type: GlType,
        webgl_version: WebGLVersion,
        glsl_version: WebGLSLVersion,
        extensions: naga_translator::WebGLExtensionFlags,
    ) -> Result<naga_translator::TranslationOutput, String> {
        let source_ref = self.source.borrow();
        // SAFETY: `translate_shader` is pure Rust and never triggers SpiderMonkey GC.
        let no_gc = unsafe { NoGC::new() };
        let encoded = source_ref.encoded_bytes(&no_gc);
        let source_str: Cow<'_, str> = match &encoded {
            EncodedBytes::Utf8((_, bytes)) => std::str::from_utf8(bytes)
                .expect("DOMString UTF-8 bytes must be valid UTF-8")
                .into(),
            EncodedBytes::Latin1((_, bytes)) => {
                if bytes.is_ascii() {
                    std::str::from_utf8(bytes)
                        .expect("ASCII bytes must be valid UTF-8")
                        .into()
                } else {
                    Cow::Owned(bytes.iter().map(|&b| b as char).collect())
                }
            },
        };
        naga_translator::translate_shader(
            &source_str,
            self.gl_type,
            api_type,
            webgl_version,
            glsl_version,
            extensions,
        )
    }

    /// glCompileShader
    pub(crate) fn compile(
        &self,
        api_type: GlType,
        webgl_version: WebGLVersion,
        glsl_version: WebGLSLVersion,
        limits: &GLLimits,
        ext: &WebGLExtensions,
    ) -> WebGLResult<()> {
        if self.droppable.marked_for_deletion.get() && !self.is_attached() {
            return Err(WebGLError::InvalidValue);
        }
        if self.compilation_status.get() != ShaderCompilationStatus::NotCompiled {
            debug!("Compiling already compiled shader {}", self.id());
        }

        let extensions = naga_translator::WebGLExtensionFlags {
            oes_standard_derivatives: ext.is_enabled::<OESStandardDerivatives>(),
            ext_shader_texture_lod: ext.is_enabled::<EXTShaderTextureLod>(),
            ext_frag_depth: ext.is_enabled::<EXTFragDepth>(),
            max_draw_buffers: if webgl_version == WebGLVersion::WebGL2 {
                limits.max_draw_buffers
            } else {
                1
            },
        };

        match self.translate_source(api_type, webgl_version, glsl_version, extensions) {
            Ok(output) => {
                debug!("Shader translated (naga): {}", output.translated_source);
                self.upcast().send_command(WebGLCommand::CompileShader(
                    self.id(),
                    output.translated_source,
                ));
                self.compilation_status
                    .set(ShaderCompilationStatus::Succeeded);
                *self.info_log.borrow_mut() = output.info_log.into();
            },
            Err(error_log) => {
                self.compilation_status.set(ShaderCompilationStatus::Failed);
                debug!(
                    "Shader {} compilation failed (naga): {}",
                    self.id(),
                    error_log
                );
                *self.info_log.borrow_mut() = error_log.into();
            },
        }
        self.update_associated_memory_size();

        Ok(())
    }

    /// Mark this shader as deleted (if it wasn't previously)
    /// and delete it as if calling glDeleteShader.
    /// Currently does not check if shader is attached
    pub(crate) fn mark_for_deletion(&self, operation_fallibility: Operation) {
        self.droppable.mark_for_deletion(operation_fallibility);
    }

    pub(crate) fn is_marked_for_deletion(&self) -> bool {
        self.droppable.marked_for_deletion.get()
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.droppable.marked_for_deletion.get() && !self.is_attached()
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.attached_counter.get() > 0
    }

    pub(crate) fn increment_attached_counter(&self) {
        self.attached_counter.set(self.attached_counter.get() + 1);
    }

    pub(crate) fn decrement_attached_counter(&self) {
        assert!(self.attached_counter.get() > 0);
        self.attached_counter.set(self.attached_counter.get() - 1);
    }

    /// glGetShaderInfoLog
    pub(crate) fn info_log(&self) -> DOMString {
        self.info_log.borrow().clone().root()
    }

    /// Get the shader source
    pub(crate) fn source(&self) -> DOMString {
        self.source.borrow().clone().root()
    }

    /// glShaderSource
    pub(crate) fn set_source(&self, source: DOMString) {
        *self.source.borrow_mut() = source.traced();
        self.update_associated_memory_size();
    }

    pub(crate) fn successfully_compiled(&self) -> bool {
        self.compilation_status.get() == ShaderCompilationStatus::Succeeded
    }
}
