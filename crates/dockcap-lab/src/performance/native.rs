//! Read-only libproc queries. No task ports, target mutation or process control.
use super::{CpuTimebase, Identity, ProcessSample, Result};
use std::{ffi::CStr, mem::MaybeUninit};

pub fn sample(pid: i32) -> Result<ProcessSample> {
    if pid <= 0 {
        return Err("PID must be positive".into());
    }
    let mut raw = MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: libc's opaque pointer argument points at storage for exactly the
    // requested flavor, as specified by libproc.h. Only read it after success.
    let result =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, raw.as_mut_ptr().cast()) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: successful RUSAGE_INFO_V2 initialized the complete flavor buffer.
    let raw = unsafe { raw.assume_init() };
    if raw.ri_proc_start_abstime == 0 {
        return Err("process start identity unavailable".into());
    }
    Ok(ProcessSample {
        identity: Identity {
            pid,
            start_abstime: raw.ri_proc_start_abstime,
            executable_uuid: raw.ri_uuid,
        },
        user_ticks: raw.ri_user_time,
        system_ticks: raw.ri_system_time,
        resident_bytes: raw.ri_resident_size,
        footprint_bytes: raw.ri_phys_footprint,
    })
}

pub fn executable(pid: i32) -> Result<String> {
    let mut bytes = [0u8; 4096];
    // SAFETY: writable bounded buffer matches the size supplied to libproc.
    let n = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if n <= 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let end = bytes
        .iter()
        .position(|&b| b == 0)
        .ok_or("unterminated process path")?;
    // Preserve path bytes exactly; refuse an unrepresentable JSON path rather
    // than silently replace source bytes with the Unicode replacement character.
    Ok(std::str::from_utf8(&bytes[..end])?.to_owned())
}

pub fn sysctl_string(name: &CStr) -> Result<String> {
    let mut bytes = [0u8; 1024];
    let mut length = bytes.len();
    // SAFETY: read-only query (newp is null); kernel writes within oldlenp.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let end = bytes[..length]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(length);
    Ok(std::str::from_utf8(&bytes[..end])?.to_owned())
}

pub fn cpu_timebase() -> Result<CpuTimebase> {
    let mut info = MaybeUninit::<mach2::mach_time::mach_timebase_info>::zeroed();
    // SAFETY: writable storage for the exact Mach structure; read on success.
    let status = unsafe { mach2::mach_time::mach_timebase_info(info.as_mut_ptr()) };
    if status != 0 {
        return Err(format!("mach_timebase_info failed: {status}").into());
    }
    // SAFETY: successful Mach call initialized the structure.
    let info = unsafe { info.assume_init() };
    let clock = CpuTimebase {
        numerator: info.numer,
        denominator: info.denom,
    };
    clock.nanoseconds(0)?;
    Ok(clock)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rusage_ns() -> u64 {
        let mut raw = MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: valid rusage output storage, queried only for this process.
        assert_eq!(
            unsafe { libc::getrusage(libc::RUSAGE_SELF, raw.as_mut_ptr()) },
            0
        );
        // SAFETY: successful getrusage initialized the output.
        let raw = unsafe { raw.assume_init() };
        ((raw.ru_utime.tv_sec + raw.ru_stime.tv_sec) as u64) * 1_000_000_000
            + ((raw.ru_utime.tv_usec + raw.ru_stime.tv_usec) as u64) * 1000
    }
    #[test]
    fn native_cpu_units_match_independent_getrusage_seconds() {
        let baseline = rusage_ns();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // Accumulate enough actual CPU to expose an Apple-silicon timebase error.
        while rusage_ns() - baseline < 100_000_000 {
            std::hint::black_box((0u64..10000).fold(0u64, u64::wrapping_add));
            assert!(
                std::time::Instant::now() < deadline,
                "insufficient CPU for unit cross-check"
            );
        }
        let sample = sample(std::process::id() as i32).unwrap();
        let actual = cpu_timebase()
            .unwrap()
            .nanoseconds(sample.user_ticks + sample.system_ticks)
            .unwrap();
        assert!(
            actual.abs_diff(rusage_ns()) < 10_000_000,
            "libproc/Mach conversion differs from getrusage"
        );
    }
}
