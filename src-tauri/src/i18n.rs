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
    let ar = resolve(pref, &system_languages());
    ARABIC.swap(ar, Ordering::Relaxed) != ar
}

fn primary(tag: &str) -> String {
    tag.split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn resolve<S: AsRef<str>>(pref: &str, system: &[S]) -> bool {
    match pref {
        "ar" => true,
        "en" => false,
        _ => system
            .iter()
            .map(|t| primary(t.as_ref()))
            .find(|p| p == "ar" || p == "en")
            .is_some_and(|p| p == "ar"),
    }
}

fn system_languages() -> Vec<String> {
    objc2_foundation::NSLocale::preferredLanguages()
        .iter()
        .map(|s| s.to_string())
        .collect()
}

pub fn ltr(s: &str) -> String {
    if is_arabic() {
        format!("\u{2066}{s}\u{2069}")
    } else {
        s.to_string()
    }
}

/// Like `tr`, for messages made at run time (errors). Unknown ones stay English.
pub fn tr_text(en: &str) -> String {
    match is_arabic().then(|| arabic(en)).flatten() {
        Some(a) => a.to_string(),
        None => en.to_string(),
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
        "Show Recorder Bar" => "إظهار شريط التسجيل",
        "Open Recordings Folder" => "فتح مجلد التسجيلات",
        "Quit Cuecast" => "إنهاء Cuecast",
        "Open at Login" => "الفتح عند تسجيل الدخول",
        "Open at Login (Needs Approval)" => "الفتح عند تسجيل الدخول (يحتاج إلى موافقة)",
        "Cuecast — recording" => "Cuecast — جارٍ التسجيل",
        "Profiles" => "الملفات الشخصية",
        "Turn the camera on before you start recording." => "شغّل الكاميرا قبل بدء التسجيل.",
        "The camera didn’t start in time, so it may be missing from the start of this recording." => "لم تبدأ الكاميرا في الوقت المناسب، لذا قد لا تظهر في بداية هذا التسجيل.",
        "New Profile…" => "ملف شخصي جديد…",
        "Manage Profiles…" => "إدارة الملفات الشخصية…",
        "No Profiles Yet" => "لا توجد ملفات شخصية بعد",
        "Finish the recording before changing profiles." => "أنهِ التسجيل قبل تغيير الملف الشخصي.",
        "That profile no longer exists." => "لم يعد هذا الملف الشخصي موجودًا.",
        "Another profile is being applied. Try again in a moment." => {
            "يجري تطبيق ملف شخصي آخر. حاول مرة أخرى بعد قليل."
        }
        "A video is still being exported. If you quit now, the export is cancelled." => {
            "لا يزال تصدير فيديو جاريًا. إذا أنهيت التطبيق الآن فسيُلغى التصدير."
        }
        "An AI app wants to use this folder for recordings. AI apps will be able to open, export, upload and delete the videos in it." => {
            "يريد أحد تطبيقات الذكاء الاصطناعي استخدام هذا المجلد للتسجيلات. ستتمكن هذه التطبيقات من فتح مقاطع الفيديو الموجودة فيه وتصديرها ورفعها وحذفها."
        }
        "Allow" => "سماح",
        "Don’t Allow" => "عدم السماح",
        "Quit" => "إنهاء",
        "Keep Exporting" => "متابعة التصدير",
        "Check for Updates…" => "البحث عن تحديثات…",
        "About Cuecast" => "حول Cuecast",
        "Settings…" => "الإعدادات…",
        "Services" => "الخدمات",
        "Hide Cuecast" => "إخفاء Cuecast",
        "Hide Others" => "إخفاء الآخرين",
        "Show All" => "إظهار الكل",
        "Cuecast is installing an update." => "يجري الآن تثبيت تحديث لـ Cuecast.",
        "The recording couldn’t be read to the end, so the video wasn’t saved. The file may be damaged, or its disk may have been disconnected." => {
            "تعذّرت قراءة التسجيل حتى نهايته، لذلك لم يُحفظ الفيديو. قد يكون الملف تالفًا أو القرص الموجود عليه قد فُصل."
        }
        "The microphone audio couldn’t be added to the video. It is kept in the project, so you can still export it." => {
            "تعذّرت إضافة صوت الميكروفون إلى الفيديو. الصوت محفوظ في المشروع، لذلك لا يزال بإمكانك تصديره."
        }
        "The microphone audio couldn’t be added to the video. It was saved as a separate audio file in your recordings folder." => {
            "تعذّرت إضافة صوت الميكروفون إلى الفيديو. حُفظ الصوت في ملف منفصل داخل مجلد التسجيلات."
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_choice_wins_over_system() {
        assert!(resolve("ar", &["en-US"]));
        assert!(!resolve("en", &["ar-EG"]));
    }

    #[test]
    fn system_follows_first_supported_preferred_language() {
        assert!(resolve("system", &["ar-EG"]));
        assert!(resolve("system", &["AR"]));
        assert!(resolve("system", &["ar_SA"]));
        assert!(resolve("system", &["fr-FR", "ar-EG", "en-US"]));
        assert!(!resolve("system", &["fr-FR", "en-US", "ar-EG"]));
        assert!(!resolve("system", &["en-GB"]));
        assert!(!resolve::<&str>("system", &[]));
    }

    #[test]
    fn system_ignores_other_languages_starting_with_ar() {
        for tag in ["arn-CL", "arc", "arg", "arw"] {
            assert!(!resolve("system", &[tag]), "{tag}");
        }
    }

    #[test]
    fn every_menu_string_has_arabic() {
        for s in [
            "Start Recording",
            "Stop Recording",
            "Pause Recording",
            "Resume Recording",
            "Show / Hide Teleprompter",
            "Open Cuecast",
            "Show Recorder Bar",
            "Open Recordings Folder",
            "Quit Cuecast",
            "Open at Login",
            "Open at Login (Needs Approval)",
            "Cuecast — recording",
            "Profiles",
            "New Profile…",
            "Manage Profiles…",
            "No Profiles Yet",
            "Finish the recording before changing profiles.",
            "That profile no longer exists.",
            "Another profile is being applied. Try again in a moment.",
            "A video is still being exported. If you quit now, the export is cancelled.",
            "An AI app wants to use this folder for recordings. AI apps will be able to open, export, upload and delete the videos in it.",
            "Allow",
            "Don’t Allow",
            "Quit",
            "Keep Exporting",
            "Check for Updates…",
            "About Cuecast",
            "Settings…",
            "Services",
            "Hide Cuecast",
            "Hide Others",
            "Show All",
            "Cuecast is installing an update.",
            "The recording couldn’t be read to the end, so the video wasn’t saved. The file may be damaged, or its disk may have been disconnected.",
            "The microphone audio couldn’t be added to the video. It is kept in the project, so you can still export it.",
            "The microphone audio couldn’t be added to the video. It was saved as a separate audio file in your recordings folder.",
        ] {
            assert!(arabic(s).is_some(), "{s}");
        }
    }
}
