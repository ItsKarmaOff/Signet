//! CPU, memory, monitors and volumes (`system.*`), per platform.

// Each platform uses a different part of these.
#[allow(unused_imports)]
use super::proc::{run_ok, run_text, Cache};
#[allow(unused_imports)]
use signet_extensions::api::os::{CpuInfo, CpuTimes, DisplayInfo, EjectResult, MemoryInfo, StorageUnit};
#[allow(unused_imports)]
use signet_extensions::api::os_parse as parse;
#[allow(unused_imports)]
use std::time::Duration;

/// Chrome's names for the architectures.
fn arch_name() -> String {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86" => "x86_32",
        other => other,
    }
    .to_string()
}

// --------------------------------------------------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
pub fn cpu_info() -> CpuInfo {
    let sysctl = |k: &str| run_text("sysctl", &["-n", k]).map(|t| t.trim().to_string()).unwrap_or_default();
    let features = sysctl("machdep.cpu.features").split_whitespace().map(|f| f.to_lowercase()).collect();
    CpuInfo { arch_name: arch_name(), model_name: sysctl("machdep.cpu.brand_string"), features, processors: mac_cpu_times(), temperatures: Vec::new() }
}

/// Cumulative ticks of every logical processor from the Mach host (a tick is 10 ms).
#[cfg(target_os = "macos")]
fn mac_cpu_times() -> Vec<CpuTimes> {
    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_processor_info(host: u32, flavor: i32, count: *mut u32, info: *mut *mut i32, info_count: *mut u32) -> i32;
        fn vm_deallocate(task: u32, address: usize, size: usize) -> i32;
        static mach_task_self_: u32;
    }
    const PROCESSOR_CPU_LOAD_INFO: i32 = 2;
    let (mut count, mut info, mut info_count) = (0u32, std::ptr::null_mut::<i32>(), 0u32);
    // SAFETY: out parameters are valid; on success `info` holds `info_count` integers that are freed below.
    unsafe {
        if host_processor_info(mach_host_self(), PROCESSOR_CPU_LOAD_INFO, &mut count, &mut info, &mut info_count) != 0 || info.is_null() {
            return Vec::new();
        }
        let slice = std::slice::from_raw_parts(info, info_count as usize);
        // user, system, idle, nice per processor.
        let out = slice.chunks_exact(4).map(|c| CpuTimes { user: (c[0] as u32 as f64 + c[3] as u32 as f64) * 10.0, kernel: c[1] as u32 as f64 * 10.0, idle: c[2] as u32 as f64 * 10.0 }).collect();
        vm_deallocate(mach_task_self_, info as usize, info_count as usize * std::mem::size_of::<i32>());
        out
    }
}

#[cfg(target_os = "macos")]
pub fn memory_info() -> Option<MemoryInfo> {
    let capacity: f64 = run_text("sysctl", &["-n", "hw.memsize"])?.trim().parse().ok()?;
    let available = parse::vm_stat_available(&run_text("vm_stat", &[])?)?;
    Some(MemoryInfo { capacity, available })
}

/// Every screen, in the top-left coordinates of the primary one.
#[cfg(target_os = "macos")]
pub fn displays() -> Vec<DisplayInfo> {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSRect, NSString};
    // SAFETY: NSScreen is queried on the main thread (the host runs there) and every pointer is checked.
    unsafe {
        let screens: *mut AnyObject = msg_send![objc2::class!(NSScreen), screens];
        if screens.is_null() {
            return Vec::new();
        }
        let count: usize = msg_send![screens, count];
        let mut out = Vec::with_capacity(count);
        let mut primary_h = 0.0;
        for i in 0..count {
            let sc: *mut AnyObject = msg_send![screens, objectAtIndex: i];
            let frame: NSRect = msg_send![sc, frame];
            let visible: NSRect = msg_send![sc, visibleFrame];
            let scale: f64 = msg_send![sc, backingScaleFactor];
            if i == 0 {
                primary_h = frame.size.height;
            }
            let name_obj: *mut AnyObject = msg_send![sc, localizedName];
            let name = if name_obj.is_null() { format!("Display {}", i + 1) } else { (*(name_obj as *const NSString)).to_string() };
            let rect = |r: &NSRect| signet_extensions::api::os::Rect { left: r.origin.x as i64, top: (primary_h - r.origin.y - r.size.height) as i64, width: r.size.width as i64, height: r.size.height as i64 };
            out.push(DisplayInfo {
                id: i.to_string(),
                internal: name.contains("Built-in"),
                name,
                primary: i == 0,
                bounds: rect(&frame),
                work_area: rect(&visible),
                dpi_x: 72.0 * scale,
                dpi_y: 72.0 * scale,
                rotation: 0,
                touch: false,
            });
        }
        out
    }
}

/// Volumes under `/Volumes`; what is removable comes from `diskutil`, asked once per volume that appears.
#[cfg(target_os = "macos")]
pub fn storage_units() -> Vec<StorageUnit> {
    use signet_extensions::api::os::StorageKind;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static KINDS: OnceLock<Mutex<HashMap<String, StorageKind>>> = OnceLock::new();
    let kinds = KINDS.get_or_init(Default::default);
    let Some(df) = run_text("df", &["-kP"]) else { return Vec::new() };
    parse::df_posix(&df)
        .into_iter()
        .filter(|(dev, mount, _)| dev.starts_with("/dev/") && (mount == "/" || mount.starts_with("/Volumes/")))
        .map(|(_, mount, capacity)| {
            let kind = if mount == "/" {
                StorageKind::Fixed
            } else {
                let cached = kinds.lock().ok().and_then(|k| k.get(&mount).copied());
                cached.unwrap_or_else(|| {
                    let k = match run_text("diskutil", &["info", &mount]) {
                        Some(t) if parse::diskutil_removable(&t) => StorageKind::Removable,
                        Some(_) => StorageKind::Fixed,
                        None => StorageKind::Unknown,
                    };
                    if let Ok(mut m) = kinds.lock() {
                        m.insert(mount.clone(), k);
                    }
                    k
                })
            };
            let name = if mount == "/" { "Macintosh HD".to_string() } else { mount.trim_start_matches("/Volumes/").to_string() };
            StorageUnit { id: format!("mount:{mount}"), name, kind, capacity }
        })
        .collect()
}

#[cfg(target_os = "macos")]
pub fn eject(id: &str) -> EjectResult {
    let Some(mount) = id.strip_prefix("mount:").filter(|m| m.starts_with("/Volumes/")) else { return EjectResult::NoSuchDevice };
    if !storage_units().iter().any(|u| u.id == id) {
        return EjectResult::NoSuchDevice;
    }
    if run_ok("diskutil", &["eject", mount]) {
        EjectResult::Success
    } else {
        // `diskutil` refuses with "dissented by PID" when something has a file open.
        EjectResult::InUse
    }
}

// --------------------------------------------------------------------------------------------------------- Windows

#[cfg(target_os = "windows")]
pub fn cpu_info() -> CpuInfo {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let ms = |f: &FILETIME| ((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)) as f64 / 10_000.0;
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: three valid FILETIME out parameters.
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
    // Windows gives one total for the machine (kernel includes idle): each logical processor gets an equal share.
    let share = |v: f64| v / n as f64;
    let times = if ok { CpuTimes { user: share(ms(&user)), kernel: share(ms(&kernel) - ms(&idle)), idle: share(ms(&idle)) } } else { CpuTimes::default() };
    CpuInfo { arch_name: arch_name(), model_name: std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default(), features: Vec::new(), processors: vec![times; n], temperatures: Vec::new() }
}

#[cfg(target_os = "windows")]
pub fn memory_info() -> Option<MemoryInfo> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a zeroed MEMORYSTATUSEX with its length set, as the API requires.
    let mut s: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    s.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `s` is valid for writes.
    (unsafe { GlobalMemoryStatusEx(&mut s) } != 0).then(|| MemoryInfo { capacity: s.ullTotalPhys as f64, available: s.ullAvailPhys as f64 })
}

#[cfg(target_os = "windows")]
pub fn displays() -> Vec<DisplayInfo> {
    use signet_extensions::api::os::Rect;
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
    use windows_sys::Win32::UI::HiDpi::GetDpiForMonitor;

    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
        // SAFETY: `data` is the Vec passed below, alive for the whole enumeration.
        let list = unsafe { &mut *(data as *mut Vec<HMONITOR>) };
        list.push(monitor);
        1
    }
    let mut monitors: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only pushes into `monitors`.
    unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(each), &mut monitors as *mut Vec<HMONITOR> as LPARAM) };
    let mut out = Vec::new();
    for (i, m) in monitors.into_iter().enumerate() {
        // SAFETY: zeroed struct with cbSize set; the monitor handle came from the enumeration.
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(m, &mut info as *mut MONITORINFOEXW as *mut _) } == 0 {
            continue;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        // SAFETY: valid out parameters; a failure leaves the 96 dpi default.
        unsafe { GetDpiForMonitor(m, 0, &mut dx, &mut dy) };
        let scale = f64::from(dx.max(96)) / 96.0;
        // The engine and the windows work in device independent pixels.
        let dip = |r: &RECT| Rect { left: (f64::from(r.left) / scale) as i64, top: (f64::from(r.top) / scale) as i64, width: (f64::from(r.right - r.left) / scale) as i64, height: (f64::from(r.bottom - r.top) / scale) as i64 };
        let device = String::from_utf16_lossy(&info.szDevice).trim_end_matches('\0').to_string();
        out.push(DisplayInfo {
            id: i.to_string(),
            name: device,
            primary: info.monitorInfo.dwFlags & 1 != 0,
            internal: false,
            bounds: dip(&info.monitorInfo.rcMonitor),
            work_area: dip(&info.monitorInfo.rcWork),
            dpi_x: f64::from(dx),
            dpi_y: f64::from(dy),
            rotation: 0,
            touch: false,
        });
    }
    out
}

#[cfg(target_os = "windows")]
pub fn storage_units() -> Vec<StorageUnit> {
    use signet_extensions::api::os::StorageKind;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives};
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: no arguments.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    // A: and B: are floppy drives.
    for i in 2..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `root` is NUL terminated.
        let kind = match unsafe { GetDriveTypeW(root.as_ptr()) } {
            DRIVE_REMOVABLE => StorageKind::Removable,
            DRIVE_FIXED => StorageKind::Fixed,
            _ => continue,
        };
        let mut total = 0u64;
        // SAFETY: `total` is a valid out parameter, the others are optional.
        unsafe { GetDiskFreeSpaceExW(root.as_ptr(), std::ptr::null_mut(), &mut total, std::ptr::null_mut()) };
        out.push(StorageUnit { id: format!("drive:{letter}"), name: format!("{letter}:"), kind, capacity: total as f64 });
    }
    out
}

/// Windows has no scriptable "safely remove" without a helper; the call says so.
#[cfg(target_os = "windows")]
pub fn eject(id: &str) -> EjectResult {
    if storage_units().iter().any(|u| u.id == id) { EjectResult::Failure } else { EjectResult::NoSuchDevice }
}

// ---------------------------------------------------------------------------------------------------------- Linux

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn cpu_info() -> CpuInfo {
    let (model_name, features) = std::fs::read_to_string("/proc/cpuinfo").map(|t| parse::cpuinfo(&t)).unwrap_or_default();
    let processors = std::fs::read_to_string("/proc/stat").map(|t| parse::proc_stat(&t)).unwrap_or_default();
    CpuInfo { arch_name: arch_name(), model_name, features, processors, temperatures: Vec::new() }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn memory_info() -> Option<MemoryInfo> {
    parse::meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// `xrandr` answers on X11 and, through XWayland, on most Wayland sessions.
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn displays() -> Vec<DisplayInfo> {
    static CACHE: std::sync::OnceLock<Cache<Vec<DisplayInfo>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Cache::new(Duration::from_secs(2))).get(|| run_text("xrandr", &["--query"]).map(|t| parse::xrandr(&t)).unwrap_or_default())
}

/// `lsblk` is run again only when the list of mounts changed.
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn storage_units() -> Vec<StorageUnit> {
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<(String, Vec<StorageUnit>)>> = OnceLock::new();
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let last = LAST.get_or_init(Default::default);
    if let Ok(mut g) = last.lock() {
        if g.0 != mounts || g.1.is_empty() {
            let units = run_text("lsblk", &["-P", "-b", "-o", "NAME,RM,SIZE,MOUNTPOINT,LABEL,TYPE"]).map(|t| parse::lsblk(&t)).unwrap_or_default();
            *g = (mounts, units);
        }
        return g.1.clone();
    }
    Vec::new()
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn eject(id: &str) -> EjectResult {
    let Some(dev) = id.strip_prefix("dev:").filter(|d| d.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')) else { return EjectResult::NoSuchDevice };
    if !storage_units().iter().any(|u| u.id == id) {
        return EjectResult::NoSuchDevice;
    }
    if run_ok("udisksctl", &["unmount", "-b", &format!("/dev/{dev}")]) { EjectResult::Success } else { EjectResult::InUse }
}
