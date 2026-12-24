//! OS-enforced CPU budget for the managed Windows service process.
use std::{io, mem::size_of, ptr};

use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
            JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
            JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0, JobObjectCpuRateControlInformation,
            SetInformationJobObject,
        },
        Threading::{BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass},
    },
};

/// Keep the job handle alive for the lifetime of the service.
pub struct CpuLimit(HANDLE);

impl Drop for CpuLimit {
    fn drop(&mut self) {
        // SAFETY: this object owns the valid handle returned by CreateJobObjectW.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Cap all service threads to five percent of machine CPU capacity.
pub fn limit_cpu() -> io::Result<CpuLimit> {
    // SAFETY: null parameters request an unnamed job with default security.
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let guard = CpuLimit(job);
    let information = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
        ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
        Anonymous: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION_0 { CpuRate: 500 },
    };
    // SAFETY: the guard owns a live job, and information points to the specified structure.
    if unsafe {
        SetInformationJobObject(
            job,
            JobObjectCpuRateControlInformation,
            (&information as *const JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
            size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetCurrentProcess is valid for both APIs; the job remains alive in guard.
    let process = unsafe { GetCurrentProcess() };
    if unsafe { SetPriorityClass(process, BELOW_NORMAL_PRIORITY_CLASS) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { AssignProcessToJobObject(job, process) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use windows_sys::Win32::System::JobObjects::QueryInformationJobObject;

    #[test]
    fn foreground_service_does_not_select_managed_limit() {
        let shutdown = super::super::Shutdown::default();
        assert!(!shutdown.is_windows_managed(false));
        assert!(shutdown.is_windows_managed(true));
    }

    #[test]
    fn managed_cpu_limit_is_enforced_by_windows() {
        const CHILD: &str = "ZDIRSTAT_CPU_LIMIT_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let job = limit_cpu().unwrap();
            let mut actual = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
            // SAFETY: job is live and actual is a writable structure of the declared size.
            let ok = unsafe {
                QueryInformationJobObject(
                    job.0,
                    JobObjectCpuRateControlInformation,
                    (&mut actual as *mut JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
                    size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
                    ptr::null_mut(),
                )
            };
            assert_ne!(ok, 0, "{}", io::Error::last_os_error());
            assert_eq!(
                actual.ControlFlags,
                JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP
            );
            // SAFETY: CpuRate is the active union field for the hard cap.
            assert_eq!(unsafe { actual.Anonymous.CpuRate }, 500);
            return;
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::service::windows_cpu::tests::managed_cpu_limit_is_enforced_by_windows",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "CPU-limit child failed: {status}");
    }
}
