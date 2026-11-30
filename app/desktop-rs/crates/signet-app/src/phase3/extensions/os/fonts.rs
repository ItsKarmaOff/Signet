//! Installed font families, per platform.

use signet_extensions::api::os::FontEntry;

#[cfg(target_os = "macos")]
pub fn installed() -> Vec<FontEntry> {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_foundation::NSString;
    // SAFETY: NSFontManager is queried on the main thread (the host runs there); every pointer is checked.
    let names: Vec<String> = unsafe {
        let manager: *mut AnyObject = msg_send![objc2::class!(NSFontManager), sharedFontManager];
        if manager.is_null() {
            return Vec::new();
        }
        let families: *mut AnyObject = msg_send![manager, availableFontFamilies];
        if families.is_null() {
            return Vec::new();
        }
        let count: usize = msg_send![families, count];
        (0..count)
            .filter_map(|i| {
                let s: *mut AnyObject = msg_send![families, objectAtIndex: i];
                (!s.is_null()).then(|| (*(s as *const NSString)).to_string())
            })
            .collect()
    };
    signet_extensions::api::os_parse::fonts_from(names.into_iter())
}

#[cfg(target_os = "windows")]
pub fn installed() -> Vec<FontEntry> {
    super::proc::run_text("reg", &["query", r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts"]).map(|t| signet_extensions::api::os_parse::windows_font_registry(&t)).unwrap_or_default()
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
pub fn installed() -> Vec<FontEntry> {
    super::proc::run_text("fc-list", &[":", "family"]).map(|t| signet_extensions::api::os_parse::fc_list(&t)).unwrap_or_default()
}
