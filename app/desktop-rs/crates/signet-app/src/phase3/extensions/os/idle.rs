//! User inactivity and the lock state, per platform.

/// Seconds since the last keyboard or mouse input.
#[cfg(target_os = "macos")]
pub fn seconds() -> Option<u64> {
    let text = super::proc::run_text("ioreg", &["-c", "IOHIDSystem", "-d", "4"])?;
    signet_extensions::api::os_parse::ioreg_idle_seconds(&text)
}

#[cfg(target_os = "windows")]
pub fn seconds() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `info` is a valid, correctly sized LASTINPUTINFO.
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    // SAFETY: no arguments.
    let now = unsafe { GetTickCount() };
    Some(u64::from(now.wrapping_sub(info.dwTime)) / 1000)
}

/// GNOME's idle monitor first (works on Wayland and X11), then `xprintidle` on X11.
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn seconds() -> Option<u64> {
    use signet_extensions::api::os_parse::{mutter_idle_seconds, xprintidle_seconds};
    if let Some(t) = super::proc::run_text("gdbus", &["call", "--session", "--dest", "org.gnome.Mutter.IdleMonitor", "--object-path", "/org/gnome/Mutter/IdleMonitor/Core", "--method", "org.gnome.Mutter.IdleMonitor.GetIdletime"]) {
        if let Some(s) = mutter_idle_seconds(&t) {
            return Some(s);
        }
    }
    xprintidle_seconds(&super::proc::run_text("xprintidle", &[])?)
}

/// The session is locked.
#[cfg(target_os = "macos")]
pub fn locked() -> bool {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_foundation::NSString;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *mut AnyObject;
    }
    // SAFETY: the dictionary is owned (Copy rule) and released below; the key is a live NSString.
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return false;
        }
        let key = NSString::from_str("CGSSessionScreenIsLocked");
        let value: *mut AnyObject = msg_send![dict, objectForKey: &*key];
        let locked = !value.is_null() && msg_send![value, boolValue];
        let _: () = msg_send![dict, release];
        locked
    }
}

/// While the workstation is locked the input desktop belongs to the lock screen and cannot be opened.
#[cfg(target_os = "windows")]
pub fn locked() -> bool {
    use windows_sys::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop};
    const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
    // SAFETY: the handle is closed right after the check.
    unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_SWITCHDESKTOP);
        if desktop.is_null() {
            return true;
        }
        CloseDesktop(desktop);
        false
    }
}

/// logind's `LockedHint` of the current session.
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn locked() -> bool {
    let Ok(session) = std::env::var("XDG_SESSION_ID") else { return false };
    super::proc::run_text("loginctl", &["show-session", &session, "-p", "LockedHint", "--value"]).is_some_and(|t| t.trim() == "yes")
}
