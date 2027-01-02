/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Selecting the default global allocator for Servo, and exposing common
//! allocator introspection APIs for memory profiling.

use std::os::raw::c_void;

#[cfg(not(feature = "allocation-tracking"))]
#[global_allocator]
static ALLOC: Allocator = Allocator;

#[cfg(feature = "allocation-tracking")]
#[global_allocator]
static ALLOC: crate::tracking::AccountingAlloc<Allocator> =
    crate::tracking::AccountingAlloc::with_allocator(Allocator);

#[cfg(feature = "allocation-tracking")]
mod tracking;

pub fn is_tracking_unmeasured() -> bool {
    cfg!(feature = "allocation-tracking")
}

pub fn dump_unmeasured(_writer: impl std::io::Write) {
    #[cfg(feature = "allocation-tracking")]
    ALLOC.dump_unmeasured_allocations(_writer);
}

pub fn disable_unmeasured_tracking() {
    #[cfg(feature = "allocation-tracking")]
    ALLOC.disable();
}

pub struct HeapReport {
    pub path: &'static str,
    pub size: Option<usize>,
}

pub use crate::platform::*;

/// Returns to the operating system the pages the allocator keeps for reuse, on the
/// platforms whose allocator keeps any. Returns the allocator's error code, or 0.
///
/// jemalloc keeps freed pages in the arena of the thread that allocated them and gives them
/// back only while that arena is in use again, so the arenas of a thread that has exited -
/// a tab that was discarded - hold on to their pages for good. Callers ask for a purge
/// once the memory of a closed page has actually been released.
pub fn purge_freed_pages() -> i32 {
    crate::platform::purge_freed_pages()
}

type EnclosingSizeFn = unsafe extern "C" fn(*const c_void) -> usize;

/// # Safety
/// No restrictions. The passed pointer is never dereferenced.
/// This function is only marked unsafe because the MallocSizeOfOps APIs
/// requires an unsafe function pointer.
#[cfg(feature = "allocation-tracking")]
unsafe extern "C" fn enclosing_size_impl(ptr: *const c_void) -> usize {
    let (adjusted, size) = crate::ALLOC.enclosing_size(ptr);
    if size != 0 {
        crate::ALLOC.note_allocation(adjusted, size);
    }
    size
}

#[expect(non_upper_case_globals)]
#[cfg(feature = "allocation-tracking")]
pub static enclosing_size: Option<EnclosingSizeFn> = Some(crate::enclosing_size_impl);

#[expect(non_upper_case_globals)]
#[cfg(not(feature = "allocation-tracking"))]
pub static enclosing_size: Option<EnclosingSizeFn> = None;

#[cfg(target_vendor = "apple")]
fn release_apple_malloc_zones() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(
            zone: *mut libc::malloc_zone_t,
            goal: libc::size_t,
        ) -> libc::size_t;
    }
    // SAFETY: Passing a null zone advises libsystem_malloc to relieve pressure
    // across all registered malloc zones (including SpiderMonkey, CoreText,
    // VideoToolbox, and Metal C/ObjC heaps); goal 0 requests maximal relief.
    unsafe {
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

#[cfg(jemalloc_enabled)]
mod platform {
    use std::ffi::CStr;
    use std::mem::size_of_val;
    use std::os::raw::c_void;
    use std::ptr;
    use std::sync::OnceLock;

    use tikv_jemalloc_sys::{mallctl, mallctlbymib, mallctlnametomib};
    pub use tikv_jemallocator::Jemalloc as Allocator;

    // On Apple targets, tikv-jemalloc-sys compiles jemalloc with
    // `--with-jemalloc-prefix=_rjem_` and excludes background threads
    // (Darwin is in `NO_BG_THREAD_TARGETS`; `background_thread:true` hangs/aborts
    // bootstrap). Lowering `narenas`, `dirty_decay_ms`, `tcache_max`, and
    // `oversize_threshold` cuts arena fragmentation and triggers jemalloc's eager
    // OS purge on `free()` for >=2 MiB allocations.
    #[cfg(target_vendor = "apple")]
    const MALLOC_CONF_STR: &CStr =
        c"narenas:4,dirty_decay_ms:1000,muzzy_decay_ms:0,oversize_threshold:2097152,tcache_max:4096";

    #[cfg(target_vendor = "apple")]
    #[used]
    #[allow(non_upper_case_globals)]
    #[unsafe(no_mangle)]
    pub static _rjem_malloc_conf: Option<&'static std::ffi::c_char> =
        // SAFETY: `MALLOC_CONF_STR` is a static NUL-terminated C string.
        Some(unsafe { &*MALLOC_CONF_STR.as_ptr() });

    // On Linux, jemalloc supports background decay threads. Export both the
    // default `_rjem_`-prefixed symbol and the unprefixed `malloc_conf` symbol
    // so configuration applies regardless of how `tikv-jemalloc-sys` was linked.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    const MALLOC_CONF_STR: &CStr =
        c"narenas:4,dirty_decay_ms:1000,muzzy_decay_ms:0,oversize_threshold:2097152,background_thread:true";

    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    #[used]
    #[allow(non_upper_case_globals)]
    #[unsafe(no_mangle)]
    pub static _rjem_malloc_conf: Option<&'static std::ffi::c_char> =
        // SAFETY: `MALLOC_CONF_STR` is a static NUL-terminated C string.
        Some(unsafe { &*MALLOC_CONF_STR.as_ptr() });

    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    #[used]
    #[allow(non_upper_case_globals)]
    #[unsafe(no_mangle)]
    pub static malloc_conf: Option<&'static std::ffi::c_char> =
        // SAFETY: `MALLOC_CONF_STR` is a static NUL-terminated C string.
        Some(unsafe { &*MALLOC_CONF_STR.as_ptr() });

    fn resolve_mib<const N: usize>(name: &CStr) -> Option<[usize; N]> {
        let mut mib = [0usize; N];
        let mut miblen = N;
        // SAFETY: `name` is NUL-terminated and `mib` has room for `miblen` entries.
        let rv = unsafe { mallctlnametomib(name.as_ptr(), mib.as_mut_ptr(), &mut miblen) };
        if rv == 0 && miblen == N {
            Some(mib)
        } else {
            None
        }
    }

    /// Advance jemalloc's stats epoch once so subsequent `stats.*` queries return
    /// a fresh, consistent snapshot without locking all arenas multiple times.
    fn advance_epoch() -> bool {
        static EPOCH_MIB: OnceLock<Option<[usize; 1]>> = OnceLock::new();
        let mut epoch: u64 = 0;
        let epoch_ptr = &raw mut epoch;
        let mut epoch_len = size_of_val(&epoch);

        // Using the same values for the `old` and `new` parameters is enough
        // to get the statistics updated.
        let rv = if let Some(mib) = EPOCH_MIB.get_or_init(|| resolve_mib(c"epoch")) {
            unsafe {
                mallctlbymib(
                    mib.as_ptr(),
                    mib.len(),
                    epoch_ptr.cast(),
                    &mut epoch_len,
                    epoch_ptr.cast(),
                    epoch_len,
                )
            }
        } else {
            unsafe {
                mallctl(
                    c"epoch".as_ptr(),
                    epoch_ptr.cast(),
                    &mut epoch_len,
                    epoch_ptr.cast(),
                    epoch_len,
                )
            }
        };
        rv == 0
    }

    fn jemalloc_stat_cached(
        mib_cache: &OnceLock<Option<[usize; 2]>>,
        value_name: &CStr,
    ) -> Option<usize> {
        let mut value: usize = 0;
        let value_ptr = &raw mut value;
        let mut value_len = size_of_val(&value);

        let rv = if let Some(mib) = mib_cache.get_or_init(|| resolve_mib(value_name)) {
            unsafe {
                mallctlbymib(
                    mib.as_ptr(),
                    mib.len(),
                    value_ptr.cast(),
                    &mut value_len,
                    ptr::null_mut(),
                    0,
                )
            }
        } else {
            unsafe {
                mallctl(
                    value_name.as_ptr(),
                    value_ptr.cast(),
                    &mut value_len,
                    ptr::null_mut(),
                    0,
                )
            }
        };

        (rv == 0).then_some(value)
    }

    #[cold]
    pub fn heap_reports() -> Vec<crate::HeapReport> {
        // Before we request measurements of interest, advance the "epoch" once.
        // Without that jemalloc gives cached statistics(!) which can be highly
        // inaccurate, while advancing it per-stat would lock every arena repeatedly.
        if !advance_epoch() {
            return Vec::new();
        }

        static ALLOCATED_MIB: OnceLock<Option<[usize; 2]>> = OnceLock::new();
        static ACTIVE_MIB: OnceLock<Option<[usize; 2]>> = OnceLock::new();
        static RESIDENT_MIB: OnceLock<Option<[usize; 2]>> = OnceLock::new();
        static MAPPED_MIB: OnceLock<Option<[usize; 2]>> = OnceLock::new();
        static RETAINED_MIB: OnceLock<Option<[usize; 2]>> = OnceLock::new();

        vec![
            crate::HeapReport {
                path: "jemalloc-heap-allocated",
                size: jemalloc_stat_cached(&ALLOCATED_MIB, c"stats.allocated"),
            },
            crate::HeapReport {
                path: "jemalloc-heap-active",
                size: jemalloc_stat_cached(&ACTIVE_MIB, c"stats.active"),
            },
            crate::HeapReport {
                path: "jemalloc-heap-resident",
                size: jemalloc_stat_cached(&RESIDENT_MIB, c"stats.resident"),
            },
            crate::HeapReport {
                path: "jemalloc-heap-mapped",
                size: jemalloc_stat_cached(&MAPPED_MIB, c"stats.mapped"),
            },
            crate::HeapReport {
                path: "jemalloc-heap-retained",
                size: jemalloc_stat_cached(&RETAINED_MIB, c"stats.retained"),
            },
        ]
    }

    /// Flushes the calling thread's tcache, purges every jemalloc arena
    /// (`arena.<i>.purge` with `MALLOCX_ARENA_ALL` (4096) as the index), and on
    /// Apple platforms relieves system `libsystem_malloc` zones.
    /// Returns the allocator's error code, or 0.
    pub fn purge_freed_pages() -> i32 {
        static TCACHE_FLUSH_MIB: OnceLock<Option<[usize; 3]>> = OnceLock::new();
        static ARENA_PURGE_MIB: OnceLock<Option<[usize; 3]>> = OnceLock::new();

        // Flush the calling thread's tcache into its arena before purging so
        // recently freed objects on this thread can be reclaimed immediately.
        if let Some(mib) = TCACHE_FLUSH_MIB.get_or_init(|| resolve_mib(c"thread.tcache.flush")) {
            // SAFETY: `thread.tcache.flush` takes no input and produces no output.
            unsafe {
                mallctlbymib(
                    mib.as_ptr(),
                    mib.len(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    0,
                );
            }
        } else {
            // SAFETY: `thread.tcache.flush` takes no input and produces no output.
            unsafe {
                mallctl(
                    c"thread.tcache.flush".as_ptr(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    0,
                );
            }
        }

        // SAFETY: `arena.4096.purge` takes no input and produces no output.
        let rv = if let Some(mib) = ARENA_PURGE_MIB.get_or_init(|| resolve_mib(c"arena.4096.purge"))
        {
            unsafe {
                mallctlbymib(
                    mib.as_ptr(),
                    mib.len(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    0,
                )
            }
        } else {
            unsafe {
                mallctl(
                    c"arena.4096.purge".as_ptr(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    0,
                )
            }
        };

        #[cfg(target_vendor = "apple")]
        crate::release_apple_malloc_zones();

        rv
    }

    /// Get the size of a heap block.
    ///
    /// # Safety
    ///
    /// Passing a non-heap allocated pointer to this function results in undefined behavior.
    pub unsafe extern "C" fn usable_size(ptr: *const c_void) -> usize {
        let size = unsafe { tikv_jemallocator::usable_size(ptr) };
        #[cfg(feature = "allocation-tracking")]
        crate::ALLOC.note_allocation(ptr, size);
        size
    }

    /// Memory allocation APIs compatible with libc
    pub mod libc_compat {
        pub use tikv_jemalloc_sys::{free, malloc, realloc};
    }
}

#[cfg(all(not(windows), not(jemalloc_enabled)))]
mod platform {
    pub use std::alloc::System as Allocator;
    use std::os::raw::c_void;

    /// Get the size of a heap block.
    ///
    /// # Safety
    ///
    /// Passing a non-heap allocated pointer to this function results in undefined behavior.
    pub unsafe extern "C" fn usable_size(ptr: *const c_void) -> usize {
        #[cfg(target_vendor = "apple")]
        unsafe {
            let size = libc::malloc_size(ptr);
            #[cfg(feature = "allocation-tracking")]
            crate::ALLOC.note_allocation(ptr, size);
            size
        }

        #[cfg(not(target_vendor = "apple"))]
        unsafe {
            let size = libc::malloc_usable_size(ptr as *mut _);
            #[cfg(feature = "allocation-tracking")]
            crate::ALLOC.note_allocation(ptr, size);
            size
        }
    }

    pub mod libc_compat {
        pub use libc::{free, malloc, realloc};
    }

    pub fn heap_reports() -> Vec<crate::HeapReport> {
        Vec::new()
    }

    /// Relieves system malloc zones on Apple targets; no-op on other system allocators.
    pub fn purge_freed_pages() -> i32 {
        #[cfg(target_vendor = "apple")]
        crate::release_apple_malloc_zones();
        0
    }
}

#[cfg(windows)]
mod platform {
    pub use std::alloc::System as Allocator;
    use std::os::raw::c_void;

    use windows_sys::Win32::Foundation::FALSE;
    use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapSize, HeapValidate};

    /// Get the size of a heap block.
    ///
    /// # Safety
    ///
    /// Passing a non-heap allocated pointer to this function results in undefined behavior.
    pub unsafe extern "C" fn usable_size(mut ptr: *const c_void) -> usize {
        unsafe {
            let heap = GetProcessHeap();

            if HeapValidate(heap, 0, ptr) == FALSE {
                ptr = *(ptr as *const *const c_void).offset(-1)
            }

            let size = HeapSize(heap, 0, ptr) as usize;
            #[cfg(feature = "allocation-tracking")]
            crate::ALLOC.note_allocation(ptr, size);
            size
        }
    }

    pub fn heap_reports() -> Vec<crate::HeapReport> {
        Vec::new()
    }

    /// The system allocator has nothing to purge.
    pub fn purge_freed_pages() -> i32 {
        0
    }
}
