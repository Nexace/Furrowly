//! OS power, thermal and memory pressure sampling. Errors degrade to the
//! default (not paused) value for that field; sampling never panics or spawns.

use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::governor::{MemPressure, Thermal};
use crate::governor::{
    PowerProbe, PowerState, PowerSupply, ThermalZone, linux_on_battery, linux_thermal,
    parse_psi_memory,
};

const CACHE_FOR: Duration = Duration::from_secs(30);
static CACHE: Mutex<Option<(Instant, PowerState)>> = Mutex::new(None);

/// Samples the host OS; results are cached for 30 s process-wide.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemPower;

impl PowerProbe for SystemPower {
    fn sample(&self) -> PowerState {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((at, state)) = *cache
            && at.elapsed() < CACHE_FOR
        {
            return state;
        }
        let state = sample_os();
        *cache = Some((Instant::now(), state));
        state
    }
}

// Only the Linux sampler uses these outside tests.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn sorted_dirs(dir: &Path, prefix: &str) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn sample_linux(root: &Path) -> PowerState {
    let supplies: Vec<PowerSupply> = sorted_dirs(&root.join("sys/class/power_supply"), "")
        .iter()
        .filter_map(|dir| {
            Some(PowerSupply {
                kind: read_trim(&dir.join("type"))?,
                online: read_trim(&dir.join("online")).map(|s| s == "1"),
                status: read_trim(&dir.join("status")),
            })
        })
        .collect();
    let zones: Vec<ThermalZone> = sorted_dirs(&root.join("sys/class/thermal"), "thermal_zone")
        .iter()
        .filter_map(|dir| {
            let temp_millic = read_trim(&dir.join("temp"))?.parse().ok()?;
            let trips = (0..)
                .map_while(|n| {
                    let kind = read_trim(&dir.join(format!("trip_point_{n}_type")))?;
                    Some((kind, read_trim(&dir.join(format!("trip_point_{n}_temp")))))
                })
                .filter_map(|(kind, temp)| Some((kind, temp?.parse().ok()?)))
                .collect();
            Some(ThermalZone { temp_millic, trips })
        })
        .collect();
    PowerState {
        on_battery: linux_on_battery(&supplies),
        thermal: linux_thermal(&zones),
        memory_pressure: fs::read_to_string(root.join("proc/pressure/memory"))
            .map(|s| parse_psi_memory(&s))
            .unwrap_or_default(),
    }
}

#[cfg(target_os = "linux")]
fn sample_os() -> PowerState {
    sample_linux(Path::new("/"))
}

#[cfg(windows)]
fn sample_os() -> PowerState {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    // SAFETY: SYSTEM_POWER_STATUS is plain data; zeroed is a valid value.
    let mut power: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `power` is a valid, writable SYSTEM_POWER_STATUS.
    let power_ok = unsafe { GetSystemPowerStatus(&mut power) } != 0;
    // SAFETY: MEMORYSTATUSEX is plain data; zeroed is a valid value.
    let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `mem` is a valid MEMORYSTATUSEX with dwLength set as required.
    let mem_ok = unsafe { GlobalMemoryStatusEx(&mut mem) } != 0;
    PowerState {
        // 0 = offline (battery), 1 = online, 255 = unknown.
        on_battery: power_ok && power.ACLineStatus == 0,
        thermal: Thermal::Nominal,
        memory_pressure: match mem.dwMemoryLoad {
            load if mem_ok && load >= 97 => MemPressure::Critical,
            load if mem_ok && load >= 90 => MemPressure::Warn,
            _ => MemPressure::Normal,
        },
    }
}

#[cfg(target_os = "macos")]
fn sample_os() -> PowerState {
    PowerState {
        on_battery: macos::on_battery(),
        thermal: macos::thermal(),
        memory_pressure: macos::memory_pressure(),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn sample_os() -> PowerState {
    PowerState::default()
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, c_char, c_void};

    use crate::governor::{MemPressure, Thermal};

    type CFTypeRef = *const c_void;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, len: isize, enc: u32) -> u8;
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
        fn IOPSGetProvidingPowerSourceType(snapshot: CFTypeRef) -> CFTypeRef;
    }

    // Foundation is linked so the NSProcessInfo class is registered with the runtime.
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    /// `IOPSGetProvidingPowerSourceType` is "AC Power", "Battery Power" or "UPS Power".
    pub(super) fn on_battery() -> bool {
        // SAFETY: no preconditions; returns an owned snapshot or null.
        let snapshot = unsafe { IOPSCopyPowerSourcesInfo() };
        if snapshot.is_null() {
            return false;
        }
        // SAFETY: `snapshot` is a live snapshot; the result is borrowed (Get rule).
        let kind = unsafe { IOPSGetProvidingPowerSourceType(snapshot) };
        let mut buf = [0 as c_char; 32];
        // SAFETY: `kind` is checked non-null and `buf` is writable for its length.
        let ok = !kind.is_null()
            && unsafe {
                CFStringGetCString(
                    kind,
                    buf.as_mut_ptr(),
                    buf.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                )
            } != 0;
        // SAFETY: we own `snapshot` (Copy rule) and release it exactly once, after the last use of `kind`.
        unsafe { CFRelease(snapshot) };
        // SAFETY: CFStringGetCString NUL-terminated `buf` when it succeeded.
        ok && unsafe { CStr::from_ptr(buf.as_ptr()) }.to_bytes() == b"Battery Power"
    }

    /// `[[NSProcessInfo processInfo] thermalState]`: 0 nominal, 1 fair, 2 serious, 3 critical.
    pub(super) fn thermal() -> Thermal {
        // SAFETY: NUL-terminated literals; these lookups have no other preconditions.
        let (class, info_sel, state_sel) = unsafe {
            (
                objc_getClass(c"NSProcessInfo".as_ptr()),
                sel_registerName(c"processInfo".as_ptr()),
                sel_registerName(c"thermalState".as_ptr()),
            )
        };
        if class.is_null() {
            return Thermal::Nominal;
        }
        type SendObj = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
        type SendInt = unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize;
        // SAFETY: objc_msgSend must be called through the method's exact signature;
        // +processInfo takes no arguments and returns an object.
        let info = unsafe {
            std::mem::transmute::<unsafe extern "C" fn(), SendObj>(objc_msgSend)(class, info_sel)
        };
        if info.is_null() {
            return Thermal::Nominal;
        }
        // SAFETY: -thermalState takes no arguments and returns NSInteger; `info` is the shared singleton.
        let state = unsafe {
            std::mem::transmute::<unsafe extern "C" fn(), SendInt>(objc_msgSend)(info, state_sel)
        };
        match state {
            1 => Thermal::Fair,
            2 => Thermal::Serious,
            3 => Thermal::Critical,
            _ => Thermal::Nominal,
        }
    }

    /// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical.
    pub(super) fn memory_pressure() -> MemPressure {
        let mut level: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        // SAFETY: `level`/`len` describe a valid writable i32; no new value is set.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&raw mut level).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        match (rc, level) {
            (0, 2) => MemPressure::Warn,
            (0, 4) => MemPressure::Critical,
            _ => MemPressure::Normal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governor::{MemPressure, Thermal};

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn linux_fake_sysfs_on_battery_and_hot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "sys/class/power_supply/AC/type", "Mains\n");
        write(root, "sys/class/power_supply/AC/online", "0\n");
        write(root, "sys/class/power_supply/BAT0/type", "Battery\n");
        write(root, "sys/class/power_supply/BAT0/status", "Discharging\n");
        write(root, "sys/class/thermal/thermal_zone0/temp", "95000\n");
        write(
            root,
            "sys/class/thermal/thermal_zone0/trip_point_0_type",
            "passive\n",
        );
        write(
            root,
            "sys/class/thermal/thermal_zone0/trip_point_0_temp",
            "90000\n",
        );
        write(
            root,
            "proc/pressure/memory",
            "some avg10=15.00 avg60=1.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        assert_eq!(
            sample_linux(root),
            PowerState {
                on_battery: true,
                thermal: Thermal::Serious,
                memory_pressure: MemPressure::Warn
            }
        );
    }

    #[test]
    fn linux_missing_files_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(sample_linux(dir.path()), PowerState::default());
    }

    #[test]
    fn system_sample_is_fast_and_does_not_panic() {
        let started = Instant::now();
        let first = sample_os();
        let uncached = started.elapsed();
        let a = SystemPower.sample();
        let b = SystemPower.sample();
        assert_eq!(a, b, "second sample comes from the cache");
        assert!(
            uncached < Duration::from_millis(50),
            "uncached sample took {uncached:?}"
        );
        assert!(started.elapsed() < Duration::from_millis(50));
        println!("host power state: {first:?}");
    }
}
