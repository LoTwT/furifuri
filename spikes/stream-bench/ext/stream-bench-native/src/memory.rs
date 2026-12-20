//! Zero-dependency cross-platform process memory sampling for macOS, Windows, and Linux.
//!
//! Complements NSH's built-in `perfStats().memory` so headless tests and every
//! desktop host report accurate current and peak memory footprints.

use nsh_core::prelude::*;

/// Process memory reading in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, JsObject)]
pub struct MemorySample {
    /// Current physical footprint (macOS) or working set / RSS (Windows, Linux) in bytes.
    pub current_bytes: u64,
    /// OS-reported lifetime peak RSS / peak working set in bytes.
    pub os_peak_bytes: u64,
}

/// Reads current and OS-peak process memory in bytes.
pub fn sample_process_memory() -> MemorySample {
    platform::sample()
}

#[cfg(target_os = "macos")]
mod platform {
    use super::MemorySample;
    use std::ffi::{c_int, c_uint, c_void};

    const TASK_VM_INFO: c_uint = 22;
    const TASK_VM_INFO_COUNT: c_uint = 42;
    const RUSAGE_SELF: c_int = 0;

    #[repr(C)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: u64,
        min_address: u64,
        max_address: u64,
        ledger_phys_footprint_peak: i64,
        ledger_purgeable_nonvolatile: i64,
        ledger_purgeable_novolatile_compressed: i64,
        ledger_purgeable_volatile: i64,
        ledger_purgeable_volatile_compressed: i64,
        ledger_tag_network_nonvolatile: i64,
        ledger_tag_network_nonvolatile_compressed: i64,
        ledger_tag_network_volatile: i64,
        ledger_tag_network_volatile_compressed: i64,
        ledger_tag_media_footprint: i64,
        ledger_tag_media_footprint_compressed: i64,
        ledger_tag_media_nofootprint: i64,
        ledger_tag_media_nofootprint_compressed: i64,
        ledger_tag_graphics_footprint: i64,
        ledger_tag_graphics_footprint_compressed: i64,
        ledger_tag_graphics_nofootprint: i64,
        ledger_tag_graphics_nofootprint_compressed: i64,
        ledger_tag_neural_footprint: i64,
        ledger_tag_neural_footprint_compressed: i64,
        ledger_tag_neural_nofootprint: i64,
        ledger_tag_neural_nofootprint_compressed: i64,
        limit_bytes_remaining: u64,
        decompressions: i32,
        ledger_swapins: i64,
        ledger_tag_neural_nofootprint_total: i64,
        ledger_tag_neural_nofootprint_peak: i64,
    }

    #[repr(C)]
    struct Timeval {
        tv_sec: i64,
        tv_usec: i32,
        _pad: i32,
    }

    #[repr(C)]
    struct Rusage {
        ru_utime: Timeval,
        ru_stime: Timeval,
        ru_maxrss: i64,
        _rest: [i64; 13],
    }

    unsafe extern "C" {
        fn mach_task_self() -> c_uint;
        fn task_info(
            target_task: c_uint,
            flavor: c_uint,
            task_info_out: *mut c_void,
            task_info_out_cnt: *mut c_uint,
        ) -> c_int;
        fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
    }

    pub fn sample() -> MemorySample {
        let mut current = 0u64;
        let mut peak = 0u64;

        let mut vm: TaskVmInfo = unsafe { std::mem::zeroed() };
        let mut count = (std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<u32>()) as c_uint;
        if count < TASK_VM_INFO_COUNT {
            count = TASK_VM_INFO_COUNT;
        }
        let kr = unsafe {
            task_info(
                mach_task_self(),
                TASK_VM_INFO,
                (&raw mut vm).cast::<c_void>(),
                &raw mut count,
            )
        };
        if kr == 0 {
            current = if vm.phys_footprint > 0 {
                vm.phys_footprint
            } else {
                vm.resident_size
            };
            if vm.ledger_phys_footprint_peak > 0 {
                peak = vm.ledger_phys_footprint_peak as u64;
            } else {
                peak = vm.resident_size_peak;
            }
        }

        let mut usage: Rusage = unsafe { std::mem::zeroed() };
        if unsafe { getrusage(RUSAGE_SELF, &raw mut usage) } == 0 && usage.ru_maxrss > 0 {
            // On macOS, ru_maxrss is reported in bytes.
            peak = peak.max(usage.ru_maxrss as u64);
            if current == 0 {
                current = usage.ru_maxrss as u64;
            }
        }

        MemorySample {
            current_bytes: current,
            os_peak_bytes: peak.max(current),
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::MemorySample;
    use std::ffi::c_void;

    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    pub fn sample() -> MemorySample {
        let mut counters: ProcessMemoryCounters = unsafe { std::mem::zeroed() };
        counters.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let ok = unsafe {
            K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, counters.cb)
        };
        if ok != 0 {
            MemorySample {
                current_bytes: counters.working_set_size as u64,
                os_peak_bytes: counters.peak_working_set_size as u64,
            }
        } else {
            MemorySample::default()
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod platform {
    use super::MemorySample;

    pub fn sample() -> MemorySample {
        let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
            return MemorySample::default();
        };
        let mut current = 0u64;
        let mut peak = 0u64;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                current = parse_kb(rest);
            } else if let Some(rest) = line.strip_prefix("VmHWM:") {
                peak = parse_kb(rest);
            }
        }
        MemorySample {
            current_bytes: current,
            os_peak_bytes: peak.max(current),
        }
    }

    fn parse_kb(rest: &str) -> u64 {
        rest.split_whitespace()
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_nonzero_process_memory() {
        let sample = sample_process_memory();
        assert!(
            sample.current_bytes > 0,
            "expected nonzero current memory, got {sample:?}"
        );
        assert!(sample.os_peak_bytes >= sample.current_bytes);
    }
}
