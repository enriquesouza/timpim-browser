/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process;

use crate::sampler::{NativeStack, Sampler};

type MonitoredThreadId = mach2::mach_types::thread_act_t;

// Several types in this file are currently not used in a Linux or Windows build.
type Address = *const u8;

/// The registers used for stack unwinding
struct Registers {
    /// Instruction pointer.
    pub instruction_ptr: Address,
    /// Stack pointer.
    pub stack_ptr: Address,
    /// Frame pointer.
    pub frame_ptr: Address,
}

pub struct MacOsSampler {
    thread_id: MonitoredThreadId,
    /// Fixed stack bounds `[stack_bottom, stack_top)` for the monitored pthread.
    /// Captured via `pthread_from_mach_thread_np` at registration time so the
    /// sampler stays `Send` and never acquires pthread list locks while the
    /// target thread is suspended.
    stack_bottom: usize,
    stack_top: usize,
}

impl Default for MacOsSampler {
    #[expect(unsafe_code)]
    fn default() -> Self {
        let thread_id = unsafe { mach2::mach_init::mach_thread_self() };
        let (stack_bottom, stack_top) = unsafe { target_stack_bounds(thread_id) };
        Self {
            thread_id,
            stack_bottom,
            stack_top,
        }
    }
}

impl Drop for MacOsSampler {
    #[expect(unsafe_code)]
    fn drop(&mut self) {
        if self.thread_id != mach2::port::MACH_PORT_NULL {
            unsafe {
                let _ = mach2::mach_port::mach_port_deallocate(
                    mach2::traps::mach_task_self(),
                    self.thread_id,
                );
            }
        }
    }
}

impl Sampler for MacOsSampler {
    #[expect(unsafe_code)]
    fn suspend_and_sample_thread(&self) -> Result<NativeStack, ()> {
        if self.thread_id == mach2::port::MACH_PORT_NULL {
            return Err(());
        }
        // Warning: The "critical section" begins here.
        // In the critical section we must not allocate, lock, or touch
        // unshareable process-global state (including the panic hook).
        let native_stack = unsafe {
            if let Err(()) = suspend_thread(self.thread_id) {
                return Err(());
            };
            let native_stack = match get_registers(self.thread_id) {
                Ok(regs) => Ok(frame_pointer_stack_walk(
                    regs,
                    self.stack_bottom,
                    self.stack_top,
                )),
                Err(()) => Err(()),
            };
            if let Err(()) = resume_thread(self.thread_id) {
                process::abort();
            }
            native_stack
        };
        // NOTE: End of "critical section".
        native_stack
    }
}

fn check_kern_return(kret: mach2::kern_return::kern_return_t) -> Result<(), ()> {
    if kret != mach2::kern_return::KERN_SUCCESS {
        return Err(());
    }
    Ok(())
}

#[expect(unsafe_code)]
#[expect(deprecated)] // `thread_suspend2` is not available on macOS 15 and older SDKs.
unsafe fn suspend_thread(thread_id: MonitoredThreadId) -> Result<(), ()> {
    check_kern_return(unsafe { mach2::thread_act::thread_suspend(thread_id) })
}

#[expect(unsafe_code)]
unsafe fn get_registers(thread_id: MonitoredThreadId) -> Result<Registers, ()> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        let mut state = mach2::structs::x86_thread_state64_t::new();
        let mut state_count = mach2::structs::x86_thread_state64_t::count();
        let kret = unsafe {
            mach2::thread_act::thread_get_state(
                thread_id,
                mach2::thread_status::x86_THREAD_STATE64,
                (&mut state) as *mut _ as *mut _,
                &mut state_count,
            )
        };
        check_kern_return(kret)?;
        Ok(Registers {
            instruction_ptr: state.__rip as Address,
            stack_ptr: state.__rsp as Address,
            frame_ptr: state.__rbp as Address,
        })
    }
    #[cfg(target_arch = "aarch64")]
    {
        let mut state = mach2::structs::arm_thread_state64_t::new();
        let mut state_count = mach2::structs::arm_thread_state64_t::count();
        let kret = unsafe {
            mach2::thread_act::thread_get_state(
                thread_id,
                mach2::thread_status::ARM_THREAD_STATE64,
                (&mut state) as *mut _ as *mut _,
                &mut state_count,
            )
        };
        check_kern_return(kret)?;
        Ok(Registers {
            instruction_ptr: state.__pc as Address,
            stack_ptr: state.__sp as Address,
            frame_ptr: state.__fp as Address,
        })
    }
}
#[expect(unsafe_code)]
#[expect(deprecated)] // `thread_resume2` is not available on macOS 15 and older SDKs.
unsafe fn resume_thread(thread_id: MonitoredThreadId) -> Result<(), ()> {
    check_kern_return(unsafe { mach2::thread_act::thread_resume(thread_id) })
}

#[expect(unsafe_code)]
unsafe fn target_stack_bounds(thread_id: MonitoredThreadId) -> (usize, usize) {
    if thread_id == mach2::port::MACH_PORT_NULL {
        return (0, 0);
    }
    let pthread = unsafe { libc::pthread_from_mach_thread_np(thread_id) };
    if pthread.is_null() {
        return (0, 0);
    }
    // On Darwin, `pthread_get_stackaddr_np` returns the high (top) address of
    // the downward-growing stack and `pthread_get_stacksize_np` is in bytes.
    let stack_top_ptr = unsafe { libc::pthread_get_stackaddr_np(pthread) };
    let stack_size = unsafe { libc::pthread_get_stacksize_np(pthread) };
    if stack_top_ptr.is_null() || stack_size == 0 {
        return (0, 0);
    }
    let stack_top = stack_top_ptr as usize;
    let Some(stack_bottom) = stack_top.checked_sub(stack_size) else {
        return (0, 0);
    };
    (stack_bottom, stack_top)
}

#[inline]
fn strip_pac(ptr: *mut std::ffi::c_void) -> *mut std::ffi::c_void {
    #[cfg(target_arch = "aarch64")]
    {
        // Clear ARM64 pointer-authentication / TBI tag bits above the 47-bit
        // user virtual address space before recording return addresses.
        (ptr as usize & 0x0000_7fff_ffff_ffff) as *mut std::ffi::c_void
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        ptr
    }
}

#[expect(unsafe_code)]
unsafe fn frame_pointer_stack_walk(
    regs: Registers,
    stack_bottom: usize,
    stack_top: usize,
) -> NativeStack {
    // Note: this function will only work with code built with:
    // --dev,
    // or --with-frame-pointer.
    let mut native_stack = NativeStack::default();
    if stack_bottom == 0 || stack_top <= stack_bottom {
        return native_stack;
    }
    let frame_align = std::mem::align_of::<*mut std::ffi::c_void>();
    let frame_record_bytes = 2 * std::mem::size_of::<*mut std::ffi::c_void>();
    unsafe {
        let pc = strip_pac(regs.instruction_ptr as *mut std::ffi::c_void);
        let stack = regs.stack_ptr as *mut std::ffi::c_void;
        let _ = native_stack.process_register(pc, stack);
        let mut current = regs.frame_ptr as *mut *mut std::ffi::c_void;
        while !current.is_null() {
            let current_addr = current as usize;
            if current_addr & (frame_align - 1) != 0 {
                break;
            }
            if current_addr < stack_bottom {
                break;
            }
            let Some(frame_end) = current_addr.checked_add(frame_record_bytes) else {
                break;
            };
            if frame_end > stack_top {
                break;
            }
            let next = *current as *mut *mut std::ffi::c_void;
            let lr = strip_pac(*current.add(1));
            let caller_sp = current.add(2) as *mut std::ffi::c_void;
            if let Err(()) = native_stack.process_register(lr, caller_sp) {
                break;
            }
            if next <= current {
                break;
            }
            current = next;
        }
    }
    native_stack
}
