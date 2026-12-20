//! Sample the machine and desktop process on the recorder thread.
use vilicus_protocol::performance::Resources;

#[cfg(windows)]
fn ticks(f: windows_sys::Win32::Foundation::FILETIME) -> u64 {
    (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
}

/// Cumulative scheduled CPU time, sampled on the UI thread itself.
#[cfg(windows)]
pub(crate) fn thread_cpu_us() -> Option<u64> {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // The pseudo-handle refers to this thread and all four outputs are writable.
    unsafe {
        (GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        ) != 0)
            .then(|| (ticks(kernel) + ticks(user)) / 10)
    }
}

#[cfg(not(windows))]
pub(crate) fn thread_cpu_us() -> Option<u64> {
    None
}

#[cfg(windows)]
pub(super) fn sample(previous: Option<(u64, u64)>) -> (Resources, Option<(u64, u64)>) {
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{GetCurrentProcess, GetSystemTimes},
    };
    let (mut idle, mut kernel, mut user) = Default::default();
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_MEMORY_COUNTERS_EX::default();
    // All buffers are writable for the supplied struct sizes and the handle is our process.
    unsafe {
        let current = (GetSystemTimes(&mut idle, &mut kernel, &mut user) != 0)
            .then(|| (ticks(idle), ticks(kernel) + ticks(user)));
        let cpu_pct = previous
            .zip(current)
            .and_then(|((old_idle, old_total), (idle, total))| {
                let total = total.checked_sub(old_total)?;
                total
                    .checked_sub(idle.checked_sub(old_idle)?)?
                    .saturating_mul(100)
                    .checked_div(total)
            });
        let available_mib = (GlobalMemoryStatusEx(&mut mem) != 0).then_some(mem.ullAvailPhys >> 20);
        let process_sampled = GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut process).cast(),
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ) != 0;
        (
            Resources {
                cpu_pct,
                available_mib,
                rss_mib: process_sampled.then_some(process.WorkingSetSize as u64 >> 20),
                private_mib: process_sampled.then_some(process.PrivateUsage as u64 >> 20),
            },
            current,
        )
    }
}

#[cfg(not(windows))]
pub(super) fn sample(_: Option<(u64, u64)>) -> (Resources, Option<(u64, u64)>) {
    (Resources::default(), None)
}
