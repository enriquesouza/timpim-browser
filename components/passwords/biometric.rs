/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Fork (timpim): optional macOS Touch ID / LocalAuthentication helper used to
//! gate sensitive password reveals in `about:passwords`.
//!
//! To match the login Keychain `.app` gating in `servoshell`, biometric prompts
//! are ONLY invoked when running on macOS inside a real, code-signed `.app`
//! bundle (`<name>.app/Contents/MacOS/<exe>` with `Contents/Info.plist` and
//! `Contents/_CodeSignature/CodeResources`) and when not overridden for
//! headless/test runs (`TIMPIM_PASSWORD_VAULT_KEY_FILE` or
//! `TIMPIM_DISABLE_BIOMETRIC`). Loose dev binaries, unit tests, headless runs,
//! and non-macOS platforms return `Ok(true)` immediately without blocking or
//! touching `LocalAuthentication.framework`.

#[cfg(any(target_os = "macos", test))]
use std::path::Path;

use crate::Result;

/// Return the enclosing `*.app` bundle directory if `exe` lives at
/// `<bundle>.app/Contents/MacOS/<binary>`.
#[cfg(any(target_os = "macos", test))]
fn app_bundle_root(exe: &Path) -> Option<&Path> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|name| name.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|name| name.to_str()) != Some("Contents") {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension().and_then(|ext| ext.to_str()) != Some("app") {
        return None;
    }
    Some(app_dir)
}

/// Whether `exe` belongs to a real, code-signed macOS `.app` bundle on disk.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn is_signed_app_bundle_exe(exe: &Path) -> bool {
    let Some(app_dir) = app_bundle_root(exe) else {
        return false;
    };
    let contents = app_dir.join("Contents");
    contents.join("Info.plist").is_file()
        && contents
            .join("_CodeSignature")
            .join("CodeResources")
            .is_file()
}

/// Pure gating helper used both at runtime and in unit tests so headless/test
/// safety can be verified deterministically without mutating process env vars.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn is_biometric_prompt_allowed_for(
    exe: &Path,
    has_key_file_override: bool,
    biometric_disabled: bool,
) -> bool {
    if has_key_file_override || biometric_disabled {
        return false;
    }
    is_signed_app_bundle_exe(exe)
}

/// Whether the current process is executing from inside a real, code-signed
/// macOS `.app` bundle.
pub fn is_running_in_app_bundle() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::env::current_exe().is_ok_and(|exe| is_signed_app_bundle_exe(&exe))
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
fn should_prompt_biometric() -> bool {
    // Never prompt during unit tests or headless/file-key test runs.
    if cfg!(test) {
        return false;
    }
    let has_key_file_override = std::env::var_os("TIMPIM_PASSWORD_VAULT_KEY_FILE").is_some();
    let biometric_disabled = std::env::var_os("TIMPIM_DISABLE_BIOMETRIC").is_some();
    std::env::current_exe().is_ok_and(|exe| {
        is_biometric_prompt_allowed_for(&exe, has_key_file_override, biometric_disabled)
    })
}

/// Prompt the device owner via macOS LocalAuthentication
/// (`LAPolicyDeviceOwnerAuthentication`: Touch ID / Apple Watch with automatic
/// fallback to the macOS user password) before revealing a saved password.
///
/// Returns:
/// * `Ok(true)` if the user authenticated successfully, or when biometric
///   gating is unavailable / skipped (non-macOS, loose dev binary, unsigned
///   bundle, headless/test runs, or device without passcode/biometry).
/// * `Ok(false)` if the user canceled or failed authentication.
/// * `Err(VaultError::Biometric(_))` on an unexpected framework failure.
pub fn authenticate_biometric(reason: &str) -> Result<bool> {
    #[cfg(target_os = "macos")]
    {
        if !should_prompt_biometric() {
            return Ok(true);
        }
        macos::evaluate_device_owner_authentication(reason)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = reason;
        Ok(true)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use core::ffi::{c_int, c_ulong, c_void};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use objc2::encode::{Encoding, RefEncode};
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, sel};
    use objc2_foundation::{NSError, NSInteger, NSString};

    use crate::{PasswordError, Result};

    // `LAPolicyDeviceOwnerAuthentication` (`<LocalAuthentication/LAPublicDefines.h>`):
    // Touch ID or macOS user password.
    const LA_POLICY_DEVICE_OWNER_AUTHENTICATION: NSInteger = 2;

    // `LAError` codes from `<LocalAuthentication/LAPublicDefines.h>`.
    const LA_ERROR_AUTHENTICATION_FAILED: NSInteger = -1;
    const LA_ERROR_USER_CANCEL: NSInteger = -2;
    const LA_ERROR_USER_FALLBACK: NSInteger = -3;
    const LA_ERROR_SYSTEM_CANCEL: NSInteger = -4;
    const LA_ERROR_PASSCODE_NOT_SET: NSInteger = -5;
    const LA_ERROR_BIOMETRY_NOT_AVAILABLE: NSInteger = -6;
    const LA_ERROR_BIOMETRY_NOT_ENROLLED: NSInteger = -7;
    const LA_ERROR_APP_CANCEL: NSInteger = -9;
    const LA_ERROR_NOT_INTERACTIVE: NSInteger = -1004;

    // Maximum time to wait for the LocalAuthentication reply callback before
    // invalidating the context and failing closed so the caller cannot hang
    // indefinitely.
    const BIOMETRIC_AUTH_TIMEOUT: Duration = Duration::from_secs(60);

    // Apple Block ABI flag indicating copy & dispose helpers in the descriptor.
    const BLOCK_HAS_COPY_DISPOSE: c_int = 1 << 25;

    // Bind `LocalAuthentication.framework` and reference an exported symbol so
    // Apple's `ld64`/`ld_prime` cannot dead-strip `-framework LocalAuthentication`
    // when `LAContext` is looked up dynamically via `AnyClass::get`.
    #[link(name = "LocalAuthentication", kind = "framework")]
    unsafe extern "C" {
        static LAErrorDomain: *const c_void;
    }

    unsafe extern "C" {
        static _NSConcreteStackBlock: [*const c_void; 32];
    }

    enum EvalOutcome {
        Authenticated,
        Failed {
            code: NSInteger,
            description: String,
        },
    }

    struct ReplyState {
        signal: (Mutex<Option<EvalOutcome>>, Condvar),
    }

    /// Apple Block ABI `Block_descriptor_2` (copy + dispose helpers).
    #[repr(C)]
    struct ReplyBlockDescriptor {
        reserved: c_ulong,
        size: c_ulong,
        copy: unsafe extern "C" fn(*mut c_void, *const c_void),
        dispose: unsafe extern "C" fn(*mut c_void),
    }

    /// Apple Block ABI `Block_literal_1` for
    /// `void (^)(BOOL success, NSError * _Nullable error)`.
    #[repr(C)]
    struct ReplyBlock {
        isa: *const c_void,
        flags: c_int,
        reserved: c_int,
        invoke: unsafe extern "C" fn(*mut ReplyBlock, Bool, *mut NSError),
        descriptor: *const ReplyBlockDescriptor,
        state: Arc<ReplyState>,
    }

    // SAFETY: `ReplyBlock` matches the Apple Block ABI layout with copy and
    // dispose helpers, so `&ReplyBlock` carries the `@?` block encoding
    // expected by `-[LAContext evaluatePolicy:localizedReason:reply:]`.
    unsafe impl RefEncode for ReplyBlock {
        const ENCODING_REF: Encoding = Encoding::Block;
    }

    unsafe extern "C" fn copy_reply_block(dst: *mut c_void, src: *const c_void) {
        let dst = dst.cast::<ReplyBlock>();
        let src = src.cast::<ReplyBlock>();
        // SAFETY: `_Block_copy` has allocated `dst` and bitwise-copied `src`
        // into it; clone the `Arc` into `dst` so both copies hold distinct
        // strong references that will be balanced by Rust `Drop` (stack) and
        // `dispose_reply_block` (heap).
        unsafe {
            let cloned = (*core::ptr::addr_of!((*src).state)).clone();
            core::ptr::write(core::ptr::addr_of_mut!((*dst).state), cloned);
        }
    }

    unsafe extern "C" fn dispose_reply_block(src: *mut c_void) {
        let src = src.cast::<ReplyBlock>();
        // SAFETY: `_Block_release` invokes this once when the heap block's
        // retain count reaches zero, releasing the heap copy's `Arc`.
        unsafe {
            core::ptr::drop_in_place(core::ptr::addr_of_mut!((*src).state));
        }
    }

    unsafe extern "C" fn invoke_reply_block(
        block: *mut ReplyBlock,
        success: Bool,
        error: *mut NSError,
    ) {
        // Never unwind across FFI into Objective-C.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            autoreleasepool(|_| {
                // SAFETY: `block` is a live stack or heap `ReplyBlock` owned by
                // the caller or the LocalAuthentication dispatch queue.
                let state = unsafe { &*core::ptr::addr_of!((*block).state) };
                let outcome = if success.as_bool() {
                    EvalOutcome::Authenticated
                } else if let Some(err) = unsafe { error.as_ref() } {
                    EvalOutcome::Failed {
                        code: err.code(),
                        description: err.localizedDescription().to_string(),
                    }
                } else {
                    EvalOutcome::Failed {
                        code: LA_ERROR_AUTHENTICATION_FAILED,
                        description: "authentication failed".to_owned(),
                    }
                };
                let (lock, cvar) = &state.signal;
                if let Ok(mut guard) = lock.lock() {
                    *guard = Some(outcome);
                    cvar.notify_all();
                }
            });
        }));
    }

    static REPLY_BLOCK_DESCRIPTOR: ReplyBlockDescriptor = ReplyBlockDescriptor {
        reserved: 0,
        size: core::mem::size_of::<ReplyBlock>() as c_ulong,
        copy: copy_reply_block,
        dispose: dispose_reply_block,
    };

    fn is_unavailable_fallback(code: NSInteger) -> bool {
        matches!(
            code,
            LA_ERROR_PASSCODE_NOT_SET
                | LA_ERROR_BIOMETRY_NOT_AVAILABLE
                | LA_ERROR_BIOMETRY_NOT_ENROLLED
                | LA_ERROR_NOT_INTERACTIVE
        )
    }

    fn is_user_denied(code: NSInteger) -> bool {
        matches!(
            code,
            LA_ERROR_AUTHENTICATION_FAILED
                | LA_ERROR_USER_CANCEL
                | LA_ERROR_USER_FALLBACK
                | LA_ERROR_SYSTEM_CANCEL
                | LA_ERROR_APP_CANCEL
        )
    }

    pub(super) fn evaluate_device_owner_authentication(reason: &str) -> Result<bool> {
        // Keep a live reference to `LAErrorDomain` so the linker retains
        // `LC_LOAD_DYLIB` for `LocalAuthentication.framework` and `LAContext`
        // is registered with the Objective-C runtime before lookup.
        let _ = std::hint::black_box(unsafe { core::ptr::addr_of!(LAErrorDomain) });

        let Some(context_class) = AnyClass::get(c"LAContext") else {
            log::debug!("LocalAuthentication: LAContext class unavailable; falling back");
            return Ok(true);
        };
        if context_class
            .instance_method(sel!(canEvaluatePolicy:error:))
            .is_none()
            || context_class
                .instance_method(sel!(evaluatePolicy:localizedReason:reply:))
                .is_none()
        {
            log::debug!("LocalAuthentication: LAContext selectors unavailable; falling back");
            return Ok(true);
        }

        autoreleasepool(|_| {
            let context: Option<Retained<AnyObject>> = unsafe { msg_send![context_class, new] };
            let Some(context) = context else {
                log::debug!("LocalAuthentication: failed to allocate LAContext; falling back");
                return Ok(true);
            };

            let can_evaluate: std::result::Result<(), Retained<NSError>> = unsafe {
                msg_send![
                    &*context,
                    canEvaluatePolicy: LA_POLICY_DEVICE_OWNER_AUTHENTICATION,
                    error: _
                ]
            };
            if let Err(error) = can_evaluate {
                let code = error.code();
                if is_unavailable_fallback(code) {
                    log::debug!(
                        "LocalAuthentication policy unavailable (code {code}); falling back"
                    );
                    return Ok(true);
                }
                return Err(PasswordError::Biometric(format!(
                    "LocalAuthentication preflight failed (code {code}): {}",
                    error.localizedDescription()
                )));
            }

            let reason_text = if reason.trim().is_empty() {
                "access saved passwords"
            } else {
                reason
            };
            let reason_ns = NSString::from_str(reason_text);
            let state = Arc::new(ReplyState {
                signal: (Mutex::new(None), Condvar::new()),
            });
            let reply_block = ReplyBlock {
                isa: unsafe { core::ptr::addr_of!(_NSConcreteStackBlock) }.cast::<c_void>(),
                flags: BLOCK_HAS_COPY_DISPOSE,
                reserved: 0,
                invoke: invoke_reply_block,
                descriptor: core::ptr::addr_of!(REPLY_BLOCK_DESCRIPTOR),
                state: Arc::clone(&state),
            };

            // Keep `context` alive until the reply block fires: Apple documents
            // that deallocating `LAContext` cancels an in-flight evaluation.
            let _: () = unsafe {
                msg_send![
                    &*context,
                    evaluatePolicy: LA_POLICY_DEVICE_OWNER_AUTHENTICATION,
                    localizedReason: &*reason_ns,
                    reply: &reply_block
                ]
            };

            let (lock, cvar) = &state.signal;
            let mut guard = lock.lock().map_err(|_| {
                PasswordError::Biometric("LocalAuthentication reply mutex poisoned".to_owned())
            })?;
            let deadline = Instant::now() + BIOMETRIC_AUTH_TIMEOUT;
            let mut timed_out = false;
            while guard.is_none() {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    timed_out = true;
                    break;
                };
                if remaining.is_zero() {
                    timed_out = true;
                    break;
                }
                let (next_guard, wait_result) =
                    cvar.wait_timeout(guard, remaining).map_err(|_| {
                        PasswordError::Biometric(
                            "LocalAuthentication reply condvar wait failed".to_owned(),
                        )
                    })?;
                guard = next_guard;
                if wait_result.timed_out() && guard.is_none() {
                    timed_out = true;
                    break;
                }
            }
            if timed_out {
                // Drop the mutex guard before invalidating `LAContext`, as
                // invalidation may invoke the reply block synchronously.
                drop(guard);
                log::warn!(
                    "LocalAuthentication timed out after {}s; invalidating context",
                    BIOMETRIC_AUTH_TIMEOUT.as_secs()
                );
                if context_class.instance_method(sel!(invalidate)).is_some() {
                    let _: () = unsafe { msg_send![&*context, invalidate] };
                }
                drop(context);
                return Ok(false);
            }
            let outcome = guard.take().expect("checked is_some above");
            drop(guard);
            drop(context);

            match outcome {
                EvalOutcome::Authenticated => Ok(true),
                EvalOutcome::Failed { code, description } => {
                    if is_user_denied(code) {
                        Ok(false)
                    } else if is_unavailable_fallback(code) {
                        log::debug!(
                            "LocalAuthentication unavailable during evaluation (code {code}); falling back"
                        );
                        Ok(true)
                    } else {
                        Err(PasswordError::Biometric(format!(
                            "LocalAuthentication failed (code {code}): {description}"
                        )))
                    }
                },
            }
        })
    }
}
