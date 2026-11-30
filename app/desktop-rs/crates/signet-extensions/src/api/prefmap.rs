//! From a `chrome.privacy`, `accessibilityFeatures` or `fontSettings` value to the Chromium preferences that make it real.
//!
//! The extension API keeps its own state (who controls what, the value it reads back); this table says what the engine
//! must be told. A setting with no preference is `not_controllable`: it reads back its default and ignores writes, which is
//! how Chrome itself answers for a feature the platform does not have.

use serde_json::{json, Value};

/// One engine preference; `None` gives the preference its default back.
pub type PrefChange = (String, Option<Value>);

/// How a bool or string value becomes the preference's value.
#[derive(Clone, Copy)]
enum Map {
    /// The value as it is.
    Same,
    /// `networkPredictionEnabled`: standard (0) or disabled (2).
    Prediction,
    /// `thirdPartyCookiesAllowed`: allow all (0) or block third party (1).
    Cookies,
    /// `animationPolicy`: allowed (0), once (1), none (2).
    Animation,
}

/// `(setting key, [(preference, mapping)])` for every setting the engine can honour.
const TABLE: &[(&str, &[(&str, Map)])] = &[
    ("privacy.network.networkPredictionEnabled", &[("net.network_prediction_options", Map::Prediction)]),
    ("privacy.network.webRTCMultipleRoutesEnabled", &[("webrtc.multiple_routes_enabled", Map::Same)]),
    ("privacy.network.webRTCNonProxiedUdpEnabled", &[("webrtc.nonproxied_udp_enabled", Map::Same)]),
    ("privacy.services.alternateErrorPagesEnabled", &[("alternate_error_pages.enabled", Map::Same)]),
    ("privacy.services.autofillAddressEnabled", &[("autofill.profile_enabled", Map::Same)]),
    ("privacy.services.autofillCreditCardEnabled", &[("autofill.credit_card_enabled", Map::Same)]),
    ("privacy.services.autofillEnabled", &[("autofill.profile_enabled", Map::Same), ("autofill.credit_card_enabled", Map::Same)]),
    ("privacy.services.passwordSavingEnabled", &[("credentials_enable_service", Map::Same)]),
    ("privacy.services.safeBrowsingEnabled", &[("safebrowsing.enabled", Map::Same)]),
    ("privacy.services.safeBrowsingExtendedReportingEnabled", &[("safebrowsing.scout_reporting_enabled", Map::Same)]),
    ("privacy.services.searchSuggestEnabled", &[("search.suggest_enabled", Map::Same)]),
    ("privacy.services.spellingServiceEnabled", &[("spellcheck.use_spelling_service", Map::Same)]),
    ("privacy.services.translationServiceEnabled", &[("translate.enabled", Map::Same)]),
    ("privacy.websites.adMeasurementEnabled", &[("privacy_sandbox.m1.ad_measurement_enabled", Map::Same)]),
    ("privacy.websites.doNotTrackEnabled", &[("enable_do_not_track", Map::Same)]),
    ("privacy.websites.fledgeEnabled", &[("privacy_sandbox.m1.fledge_enabled", Map::Same)]),
    ("privacy.websites.hyperlinkAuditingEnabled", &[("enable_a_ping", Map::Same)]),
    ("privacy.websites.referrersEnabled", &[("enable_referrers", Map::Same)]),
    ("privacy.websites.relatedWebsiteSetsEnabled", &[("privacy_sandbox.related_website_sets_enabled", Map::Same)]),
    ("privacy.websites.thirdPartyCookiesAllowed", &[("profile.cookie_controls_mode", Map::Cookies)]),
    ("privacy.websites.topicsEnabled", &[("privacy_sandbox.m1.topics_enabled", Map::Same)]),
    ("accessibilityFeatures.animationPolicy", &[("webkit.webprefs.animation_policy", Map::Animation)]),
    // Widevine and the other DRM modules are switched this way on Windows only.
    #[cfg(target_os = "windows")]
    ("privacy.websites.protectedContentEnabled", &[("settings.privacy.drm_enabled", Map::Same)]),
];

/// Keys the platform has no preference for: they read back their default and are `not_controllable`.
pub fn is_controllable(key: &str) -> bool {
    key == "privacy.network.webRTCIPHandlingPolicy" || key == "proxy.settings" || TABLE.iter().any(|(k, _)| *k == key)
}

fn convert(m: Map, v: &Value) -> Option<Value> {
    match m {
        Map::Same => Some(v.clone()),
        Map::Prediction => Some(json!(if v.as_bool()? { 0 } else { 2 })),
        Map::Cookies => Some(json!(if v.as_bool()? { 0 } else { 1 })),
        Map::Animation => Some(json!(match v.as_str()? {
            "allowed" => 0,
            "once" => 1,
            "none" => 2,
            _ => return None,
        })),
    }
}

/// The preferences to set for a setting that now has `value`. Empty for a key this table does not know.
pub fn engine_prefs(key: &str, value: &Value) -> Vec<PrefChange> {
    if let Some((_, prefs)) = TABLE.iter().find(|(k, _)| *k == key) {
        return prefs.iter().filter_map(|(name, m)| convert(*m, value).map(|v| (name.to_string(), Some(v)))).collect();
    }
    font_prefs(key, value)
}

/// `fontSettings.font.<family>.<script>` and `fontSettings.size.<default|fixed|minimum>` keys; a null value clears.
fn font_prefs(key: &str, value: &Value) -> Vec<PrefChange> {
    let Some(rest) = key.strip_prefix("fontSettings.") else { return Vec::new() };
    let pref = if let Some(which) = rest.strip_prefix("size.") {
        match which {
            "default" => "webkit.webprefs.default_font_size",
            "fixed" => "webkit.webprefs.default_fixed_font_size",
            "minimum" => "webkit.webprefs.minimum_font_size",
            _ => return Vec::new(),
        }
        .to_string()
    } else if let Some(family_script) = rest.strip_prefix("font.") {
        format!("webkit.webprefs.fonts.{family_script}")
    } else {
        return Vec::new();
    };
    vec![(pref, (!value.is_null()).then(|| value.clone()))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn booleans_map_to_their_preference_and_special_values_are_converted() {
        assert_eq!(engine_prefs("privacy.websites.doNotTrackEnabled", &json!(true)), [("enable_do_not_track".to_string(), Some(json!(true)))]);
        assert_eq!(engine_prefs("privacy.network.networkPredictionEnabled", &json!(false))[0].1, Some(json!(2)));
        assert_eq!(engine_prefs("privacy.network.networkPredictionEnabled", &json!(true))[0].1, Some(json!(0)));
        assert_eq!(engine_prefs("privacy.websites.thirdPartyCookiesAllowed", &json!(false))[0].1, Some(json!(1)));
        assert_eq!(engine_prefs("accessibilityFeatures.animationPolicy", &json!("once"))[0].1, Some(json!(1)));
        assert!(engine_prefs("accessibilityFeatures.animationPolicy", &json!("weird")).is_empty());
    }

    #[test]
    fn the_legacy_autofill_switch_drives_both_preferences() {
        let p = engine_prefs("privacy.services.autofillEnabled", &json!(false));
        assert_eq!(p.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["autofill.profile_enabled", "autofill.credit_card_enabled"]);
    }

    #[test]
    fn font_keys_become_webkit_preferences_and_null_clears() {
        assert_eq!(engine_prefs("fontSettings.font.sansserif.Zyyy", &json!("Arial")), [("webkit.webprefs.fonts.sansserif.Zyyy".to_string(), Some(json!("Arial")))]);
        assert_eq!(engine_prefs("fontSettings.size.minimum", &Value::Null), [("webkit.webprefs.minimum_font_size".to_string(), None)]);
        assert_eq!(engine_prefs("fontSettings.size.fixed", &json!(14))[0].0, "webkit.webprefs.default_fixed_font_size");
        assert!(engine_prefs("fontSettings.nonsense", &json!(1)).is_empty() && engine_prefs("unknown", &json!(1)).is_empty());
    }

    #[test]
    fn what_has_no_preference_is_not_controllable() {
        assert!(is_controllable("privacy.services.safeBrowsingEnabled") && is_controllable("proxy.settings"));
        assert!(!is_controllable("privacy.services.hotwordSearchEnabled"));
        #[cfg(not(target_os = "windows"))]
        assert!(!is_controllable("privacy.websites.protectedContentEnabled"));
    }
}
