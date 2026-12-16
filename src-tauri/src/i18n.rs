use std::sync::atomic::{AtomicBool, Ordering};

static ARABIC: AtomicBool = AtomicBool::new(false);

pub fn is_arabic() -> bool {
    ARABIC.load(Ordering::Relaxed)
}

pub fn code() -> &'static str {
    if is_arabic() {
        "ar"
    } else {
        "en"
    }
}

pub fn apply(pref: &str) -> bool {
    let ar = resolve(pref, system_language().as_deref());
    ARABIC.swap(ar, Ordering::Relaxed) != ar
}

fn resolve(pref: &str, system: Option<&str>) -> bool {
    match pref {
        "ar" => true,
        "en" => false,
        _ => system.is_some_and(|l| l.to_ascii_lowercase().starts_with("ar")),
    }
}

fn system_language() -> Option<String> {
    let langs = objc2_foundation::NSLocale::preferredLanguages();
    langs.firstObject().map(|s| s.to_string())
}

pub fn ltr(s: &str) -> String {
    if is_arabic() {
        format!("\u{2066}{s}\u{2069}")
    } else {
        s.to_string()
    }
}

pub fn tr(en: &'static str) -> &'static str {
    if !is_arabic() {
        return en;
    }
    arabic(en).unwrap_or(en)
}

fn arabic(en: &str) -> Option<&'static str> {
    Some(match en {
        "Start Recording" => "بدء التسجيل",
        "Stop Recording" => "إيقاف التسجيل",
        "Pause Recording" => "إيقاف التسجيل مؤقتًا",
        "Resume Recording" => "استئناف التسجيل",
        "Show / Hide Teleprompter" => "إظهار/إخفاء الملقّن",
        "Open Cuecast" => "فتح Cuecast",
        "Open Recordings Folder" => "فتح مجلد التسجيلات",
        "Quit Cuecast" => "إنهاء Cuecast",
        "Cuecast — recording" => "Cuecast — جارٍ التسجيل",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_choice_wins_over_system() {
        assert!(resolve("ar", Some("en-US")));
        assert!(!resolve("en", Some("ar-EG")));
    }

    #[test]
    fn system_follows_first_preferred_language() {
        assert!(resolve("system", Some("ar-EG")));
        assert!(resolve("system", Some("AR")));
        assert!(!resolve("system", Some("en-GB")));
        assert!(!resolve("system", None));
    }

    #[test]
    fn every_tray_string_has_arabic() {
        for s in [
            "Start Recording",
            "Stop Recording",
            "Pause Recording",
            "Resume Recording",
            "Show / Hide Teleprompter",
            "Open Cuecast",
            "Open Recordings Folder",
            "Quit Cuecast",
            "Cuecast — recording",
        ] {
            assert!(arabic(s).is_some(), "{s}");
        }
    }
}
