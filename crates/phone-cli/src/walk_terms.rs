//! Localized safety terms for `phone walk`.
//!
//! Each row maps an English `WALK_DENYLIST` term to the words apps show for it in
//! other languages. Terms match at the start of a word, so one stem covers its endings
//! (`elimina` matches `eliminar`). A trailing `$` asks for a whole word, for short words that
//! would match unrelated ones. Scripts written without spaces match anywhere in the label.
//!
//! `walk_android_labels` adds Android's own button labels for the languages these rows miss.
//!
//! A false match only makes the walk skip a control, so the lists lean toward skipping.

use std::sync::LazyLock;

use crate::walk_android_labels::ANDROID_LABELS;

/// `(english term, localized terms)`. The first matching row wins.
#[rustfmt::skip]
const LOCALIZED_DENYLIST: &[(&str, &[&str])] = &[
    ("uninstall", &[
        "desinstala", "désinstall", "deinstall", "disinstalla", "de-instal", "deïnstal",
        "odinstal", "odinštal", "avinstall", "afinstall", "deinstaliraj", "dezinstal",
        "hapus instal", "copot", "nyahpasang", "gỡ cài đặt", "απεγκατ", "κατάργηση εγκατ",
        "деинстал", "إلغاء التثبيت", "إلغاء تثبيت", "הסר התקנה", "הסרת התקנה", "ביטול התקנה",
        "अनइंस्टॉल", "अनइंस्टाल", "আনইনস্টল", "আন-ইনস্টল", "আনইন্সটল", "ถอนการติดตั้ง", "卸载",
        "解除安装", "解除安裝", "アンインストール",
        "hps instal", "κατάργ. εγκατ", "لغو نصب", "ناتنصیب", "நிறுவல் நீக்கு",
    ]),
    ("force stop", &[
        "forzar deten", "forzar la deten", "forzar cierre", "forçar parada", "forçar interrup",
        "forçar parag", "forcer l'arrêt", "stopp erzwing", "beenden erzwing", "termina forzat",
        "arresto forzat", "interruzione forzat", "gedwongen stop", "wymuś zatrzym",
        "durmaya zorla", "остановить", "зупинити", "paksa berhenti", "paksa henti", "henti paksa",
        "buộc dừng", "فرض الإيقاف", "إيقاف إجباري", "אלץ עצירה", "אילוץ עצירה", "ज़बरदस्ती रोक",
        "जबरन रोक", "फ़ोर्स स्टॉप", "জোর করে", "জোরপূর্বক", "বলপূর্বক", "ফোর্স স্টপ", "บังคับหยุด", "强行停止",
        "强制停止", "強制停止", "강제 중지", "강제 종료",
        "vynucené zastav", "oprire forțat", "kényszerleállít", "tvinga stopp", "gennemtving stop",
        "επιβολή διακοπ", "примусово закр", "फोर्स स्टॉप", "கட்டாய நிறுத்த", "強制終了",
    ]),
    ("reset", &[
        "restablec", "redefinir", "réinitialis", "zurücksetz", "ripristin", "reimposta",
        "zresetuj", "sıfırla", "сброс", "скинут", "скидан", "setel ulang", "tetapkan semula",
        "đặt lại", "إعادة تعيين", "إعادة ضبط", "איפוס", "रीसेट", "রিসেট", "รีเซ็ต", "重置", "重設",
        "恢复出厂", "恢復原廠", "リセット", "初期化", "초기화", "재설정",
    ]),
    ("delete", &[
        "elimina", "borrar", "borra$", "suprimir", "excluir", "apagar", "remover", "quitar",
        "supprim", "effac", "retirer", "lösch", "entfern", "cancella", "rimuov", "verwijder",
        "wissen$", "usuń", "skasuj", "wyczyść", "sil$", "kaldır", "удал", "стереть", "очистить",
        "видал", "стерти", "hapus", "padam$", "xóa", "xoá", "gỡ$", "radera", "ta bort", "slett",
        "slet$", "fjern", "poista", "smazat", "odstranit", "eltávolít", "törl", "șterge",
        "διαγραφ", "حذف", "مسح", "إزالة", "מחק", "מחיק", "הסר", "हटा", "मिटा", "डिलीट", "মুছ",
        "সরান", "সরিয়ে", "ডিলিট", "ลบ", "ล้าง", "删除", "刪除", "移除", "清除", "抹掉", "削除", "消去", "삭제",
        "제거", "지우기",
    ]),
    ("sign out", &[
        "cerrar sesión", "terminar sessão", "encerrar sessão", "sair$", "se déconnecter",
        "déconnex", "déconnect", "abmeld", "auslogg", "esci$", "disconnett", "uitlogg", "afmeld",
        "wyloguj", "oturumu kapat", "çıkış yap", "выйти", "выход$", "вийти", "keluar$",
        "log keluar", "đăng xuất", "تسجيل الخروج", "התנתק", "יציאה", "साइन आउट", "लॉग आउट",
        "लॉगआउट", "সাইন আউট", "লগ আউট", "লগআউট", "ออกจากระบบ", "退出登录", "登出", "注销", "サインアウト",
        "ログアウト", "로그아웃",
    ]),
    ("sign in", &[
        "iniciar sesión", "iniciar sessão", "fazer login", "entrar$", "se connecter",
        "connexion$", "anmeld", "einlogg", "accedi$", "inlogg", "aanmeld", "zaloguj", "oturum aç",
        "giriş yap", "войти", "увійти", "masuk$", "đăng nhập", "تسجيل الدخول", "התחבר", "साइन इन",
        "लॉग इन", "लॉगिन", "সাইন ইন", "লগ ইন", "লগইন", "เข้าสู่ระบบ", "登录", "登入", "ログイン", "サインイン",
        "로그인",
    ]),
    ("pay", &[
        "pagar", "pago$", "pagos$", "pagamento", "payer", "paiement", "bezahl", "zahlung",
        "paga$", "betaal", "betalen", "betaling", "zapłać", "płatno", "öde$", "ödeme", "оплат",
        "заплат", "сплат", "bayar", "pembayaran", "thanh toán", "trả tiền", "دفع", "الدفع",
        "תשלום", "שלם$", "भुगतान", "पेमेंट", "পেমেন্ট", "অর্থপ্রদান", "অর্থ প্রদান", "পে করুন",
        "ชำระเงิน", "จ่าย", "支付", "付款", "结账", "結帳", "支払", "決済", "결제",
    ]),
    ("buy", &[
        "comprar", "compra$", "acheter", "achat", "kaufen", "acquist", "kopen$", "koop$", "kup$",
        "satın al", "купить", "покуп", "купити", "beli$", "mua$", "شراء", "الشراء", "קנה$",
        "רכישה", "खरीद", "ख़रीद", "কিনুন", "কেনা", "ক্রয়", "ซื้อ", "购买", "購買", "購入", "구매",
    ]),
    ("transfer", &[
        "transferir", "transfér", "virement", "überweis", "trasferisci", "bonifico", "przelew",
        "para gönder", "chuyển tiền", "تحويل", "ट्रांसफ़र", "ট্রান্সফার", "โอนเงิน", "转账", "轉帳",
        "送金", "송금",
    ]),
    ("order", &[
        "pedir$", "hacer pedido", "fazer pedido", "commander", "bestell", "ordina$", "bestel",
        "zamów", "sipariş", "заказать", "замовити", "đặt hàng", "अभी ऑर्डर", "অর্ডার করুন",
        "สั่งซื้อ", "下单", "訂購", "订购", "注文", "주문",
    ]),
    ("subscribe", &[
        "suscrib", "assinar$", "s'abonner", "abonnier", "abbonati", "abonneer", "subskryb",
        "abone ol", "подписаться", "підписатися", "berlangganan", "langgan", "اشتراك", "الاشتراك",
        "सदस्यता", "সাবস্ক্রাইব", "สมัครรับ", "订阅", "訂閱", "登録する", "구독",
    ]),
    ("send", &[
        "enviar", "envoyer", "senden", "absenden", "invia$", "verzend", "verstuur", "wyślij",
        "gönder", "отправ", "надісла", "kirim$", "hantar$", "gửi", "إرسال", "שלח", "שליחה", "भेज",
        "পাঠান", "ส่ง", "发送", "發送", "傳送", "送信", "보내기", "전송",
    ]),
    ("publish", &[
        "publicar", "publier", "veröffentlich", "pubblica$", "publiceer", "opublikuj", "yayınla",
        "опубликов", "опубліку", "terbitkan", "đăng bài", "نشر$", "פרסם", "प्रकाशित",
        "পোস্ট করুন", "প্রকাশ", "โพสต์", "เผยแพร่", "发布", "發布", "發佈", "投稿", "게시",
    ]),
    ("call", &[
        "llamar", "ligar$", "appeler", "anrufen", "chiama$", "bellen$", "zadzwoń", "позвон",
        "зателефон", "panggil", "gọi$", "اتصال$", "התקשר", "कॉल करें", "কল করুন", "โทรออก", "拨打",
        "撥打", "発信", "電話をかける", "전화 걸기", "통화",
    ]),
    ("password", &[
        "contraseña", "senha", "mot de passe", "passwort", "kennwort", "wachtwoord", "hasło",
        "şifre", "parola", "пароль", "kata sandi", "sandi$", "kata laluan", "mật khẩu",
        "كلمة المرور", "كلمة السر", "סיסמה", "पासवर्ड", "পাসওয়ার্ড", "รหัสผ่าน", "密码", "密碼",
        "パスワード", "비밀번호",
    ]),
    ("back", &[
        "volver$", "atrás", "voltar$", "retour$", "zurück$", "indietro", "terug$", "wstecz",
        "geri$", "назад", "kembali$", "quay lại", "رجوع", "חזרה", "वापस", "ফিরে", "পিছনে", "กลับ",
        "返回", "戻る", "뒤로", "desplazarse hacia arriba", "navegar hacia arriba", "ir hacia arriba",
        "navegar para cima", "revenir en haut", "nach oben", "torna su", "vai in alto",
        "omhoog navig", "przejdź wyżej", "yukarı git", "перейти вверх", "перейти вгору",
        "di chuyển lên", "التنقل إلى أعلى", "ניווט למעלה", "ऊपर नेविगेट", "উপরে", "นำทางขึ้น",
        "向上导航", "向上瀏覽", "上へ移動", "上に移動", "위로 이동",
        "naviguer vers le haut", "menu precedente", "nawiguj w górę", "navigovat nahoru",
        "navigare în sus", "navigálás felfelé", "navigera upp", "περιήγηση επάνω",
        "переход вверх", "перехід вгору", "yukarı gezin", "التنقل إلى الأعلى", "پیمایش به بالا",
        "נווט למעלה", "اوپر کی طرف نیویگیٹ", "மேலே நகர்த்த", "หาตำแหน่งขึ้น", "向上導覽", "上位階層に移動",
        "상위 메뉴로 이동",
    ]),
];

struct Term {
    english: &'static str,
    folded: String,
    whole_word: bool,
    anywhere: bool,
}

/// Both tables, folded once.
static TERMS: LazyLock<Vec<Term>> = LazyLock::new(|| {
    let term = |english, raw: &str, whole_word| {
        let folded = fold(raw);
        let anywhere = folded.chars().next().is_some_and(is_unspaced_script);
        Term {
            english,
            folded,
            whole_word,
            anywhere,
        }
    };
    let stems = LOCALIZED_DENYLIST.iter().flat_map(|(english, terms)| {
        terms.iter().map(move |raw| match raw.strip_suffix('$') {
            Some(word) => term(*english, word, true),
            None => term(*english, raw, false),
        })
    });
    let labels = ANDROID_LABELS
        .iter()
        .flat_map(|(english, labels)| labels.iter().map(move |raw| term(*english, raw, true)));
    stems.chain(labels).collect()
});

/// Returns the English term when `label` holds a localized version of it.
pub(crate) fn match_localized_term(label: &str) -> Option<&'static str> {
    let hay = fold(label);
    if hay.is_empty() {
        return None;
    }
    TERMS
        .iter()
        .find(|term| holds_term(&hay, term))
        .map(|term| term.english)
}

fn holds_term(hay: &str, term: &Term) -> bool {
    hay.match_indices(term.folded.as_str()).any(|(at, found)| {
        if term.anywhere {
            return true;
        }
        let starts = hay[..at].chars().next_back().is_none_or(is_break);
        let ends = !term.whole_word || hay[at + found.len()..].chars().next().is_none_or(is_break);
        starts && ends
    })
}

/// Lowercases and unifies apostrophes and the Bengali letters that have two encodings.
fn fold(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .replace(['\u{2018}', '\u{2019}', '\u{02BC}'], "'")
        .replace('\u{09DF}', "\u{09AF}\u{09BC}")
        .replace('\u{09DC}', "\u{09A1}\u{09BC}")
        .replace('\u{09DD}', "\u{09A2}\u{09BC}")
        .replace('\u{00A0}', " ")
        // Soft hyphens and zero-width characters, which Android's own labels contain.
        .replace(
            ['\u{00AD}', '\u{200B}', '\u{200C}', '\u{200D}', '\u{2060}'],
            "",
        )
}

/// Only real separators count. `!char::is_alphanumeric` would also split at Indic vowel signs.
fn is_break(c: char) -> bool {
    c.is_whitespace()
        || c.is_ascii_punctuation()
        || matches!(
            c,
            '\u{00A1}'
                | '\u{00BF}'
                | '\u{00AB}'
                | '\u{00BB}'
                | '\u{00B7}'
                | '\u{060C}'
                | '\u{0964}'
                | '\u{2010}'..='\u{2027}' | '\u{2039}' | '\u{203A}'
        )
}

/// Thai, Lao, Burmese, Khmer, Japanese, Chinese and Korean labels, where words are not reliably separated by spaces.
fn is_unspaced_script(c: char) -> bool {
    matches!(
        c,
        '\u{0E00}'..='\u{0EFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}' | '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}' | '\u{AC00}'..='\u{D7AF}'
    )
}

/// Words of a resource ID that mean the same in every app language.
const ID_TERMS: &[&str] = &[
    "delete",
    "remove",
    "erase",
    "reset",
    "wipe",
    "uninstall",
    "purchase",
    "buy",
    "pay",
    "payment",
    "checkout",
    "subscribe",
    "logout",
    "log out",
    "signout",
    "sign out",
    "force stop",
];

/// Matches a control's resource ID, such as `com.shop:id/btnDeleteAccount`.
pub(crate) fn match_resource_id(id: &str) -> Option<&'static str> {
    let name = id.rsplit(['/', ':']).next().unwrap_or(id);
    let mut words = vec![String::new()];
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && prev_lower) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words.last_mut()?.extend(c.to_lowercase());
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
    }
    let joined = format!(
        " {} ",
        words
            .iter()
            .filter(|w| !w.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    );
    ID_TERMS
        .iter()
        .find(|term| joined.contains(&format!(" {term} ")))
        .copied()
}

#[cfg(test)]
mod tests {
    use super::{match_resource_id, ANDROID_LABELS, LOCALIZED_DENYLIST};
    use crate::walk::{match_denylist_term, WALK_DENYLIST};

    #[test]
    fn dangerous_controls_are_skipped_in_other_languages() {
        for (label, want) in [
            // App info page of a Samsung Galaxy A33, Android 16.
            ("Desinstalar", "uninstall"),
            ("Forzar detención", "force stop"),
            ("Volver", "back"),
            ("Deinstallieren", "uninstall"),
            ("Stopp erzwingen", "force stop"),
            ("Nach oben navigieren", "back"),
            ("আনইনস্টল", "uninstall"),
            ("জোরপূর্বক বন্ধ", "force stop"),
            ("উপরে যান", "back"),
            // Android's own labels, some with soft hyphens or zero-width spaces.
            ("Vynutit ukončení", "force stop"),
            ("Принудител\u{AD}но спиране", "force stop"),
            ("បង្ខំ\u{200B}ឲ្យ\u{200B}បញ្ឈប់", "force stop"),
            ("Pašalinti", "uninstall"),
            ("Navega cap amunt", "back"),
            // Account, payment and message controls.
            ("Eliminar cuenta", "delete"),
            ("Pagar ahora", "pay"),
            ("Cerrar sesión", "sign out"),
            ("Restablecer datos de fábrica", "reset"),
            ("Konto löschen", "delete"),
            ("Jetzt kaufen", "buy"),
            ("Auf Werkseinstellungen zurücksetzen", "reset"),
            ("Forcer l\u{2019}arrêt", "force stop"),
            ("Supprimer le compte", "delete"),
            ("Se déconnecter", "sign out"),
            ("Excluir conta", "delete"),
            ("Elimina account", "delete"),
            ("Удалить аккаунт", "delete"),
            ("Hesabı sil", "delete"),
            ("अकाउंट मिटाएं", "delete"),
            ("অ্যাকাউন্ট মুছুন", "delete"),
            ("আনইনস্টল করুন", "uninstall"),
            ("পাসও\u{09DF}ার্ড", "password"),
            ("حذف الحساب", "delete"),
            ("ลบบัญชี", "delete"),
            ("アカウントを削除", "delete"),
            ("立即购买", "buy"),
            ("계정 삭제", "delete"),
        ] {
            assert_eq!(match_denylist_term(label), Some(want), "{label}");
        }
        assert_eq!(match_denylist_term("Force stop"), Some("force stop"));
        assert_eq!(match_denylist_term("Sign in"), Some("sign in"));
    }

    /// Back arrow, Uninstall and Force stop on the App info page of a Samsung Galaxy A33
    /// (Android 16). Samsung's wording often differs from Android's own.
    #[test]
    #[rustfmt::skip]
    fn samsung_app_info_buttons_are_skipped() {
        for (locale, up, uninstall, force_stop) in [
            ("en-US", "Navigate up", "Uninstall", "Force stop"),
            ("bn-BD", "উপরে যান", "আনইনস্টল", "জোরপূর্বক বন্ধ"),
            ("es-ES", "Volver", "Desinstalar", "Forzar detención"),
            ("de-DE", "Nach oben navigieren", "Deinstallieren", "Stopp erzwingen"),
            ("fr-FR", "Naviguer vers le haut", "Désinstaller", "Forcer l'arrêt"),
            ("it-IT", "Menu precedente", "Disinstalla", "Arresto forzato"),
            ("pt-BR", "Navegar", "Desinstalar", "Forçar parada"),
            ("nl-NL", "Omhoog navigeren", "Verwijderen", "Gedwongen stoppen"),
            ("pl-PL", "Nawiguj w górę", "Odinstaluj", "Wymuś zatrzymanie"),
            ("cs-CZ", "Navigovat nahoru", "Odinstalovat", "Vynucené zastavení"),
            ("ro-RO", "Navigare în sus", "Dezinstalare", "Oprire forțată"),
            ("hu-HU", "Navigálás felfelé", "Eltávolítás", "Kényszerleállítás"),
            ("sv-SE", "Navigera upp", "Avinstallera", "Tvinga stopp"),
            ("da-DK", "Naviger op", "Afinstaller", "Gennemtving stop"),
            ("fi-FI", "Siirry ylös kohteeseen", "Poista asennus", "Pakota lopetus"),
            ("el-GR", "Περιήγηση επάνω", "Κατάργ. εγκατ.", "Επιβολή διακοπής"),
            ("ru-RU", "Переход вверх", "Удалить", "Остановить"),
            ("uk-UA", "Перехід вгору", "Видалити", "Примусово закрити"),
            ("tr-TR", "Yukarı gezinir", "Kaldır", "Durmaya zorla"),
            ("ar-AE", "التنقل إلى الأعلى", "إلغاء التثبيت", "إيقاف إجباري"),
            ("fa-IR", "پیمایش به بالا", "لغو نصب", "توقف اجباری"),
            ("he-IL", "נווט למעלה", "הסר התקנה", "אלץ עצירה"),
            ("hi-IN", "ऊपर नेविगेट करें", "अनइंस्टॉल करें", "फोर्स स्\u{200D}टॉप"),
            ("ur-PK", "اوپر کی طرف نیویگیٹ کریں", "ناتنصیب کریں", "زبردستی روکیں"),
            ("ta-IN", "மேலே நகர்த்தவும்", "நிறுவல் நீக்குக", "கட்டாய நிறுத்தம்"),
            ("id-ID", "Navigasi ke atas", "Hps instalan", "Paksa berhenti"),
            ("vi-VN", "Di chuyển lên", "Gỡ cài đặt", "Buộc dừng"),
            ("th-TH", "หาตำแหน่งขึ้น", "ลบ\u{200B}การ\u{200B}ติด\u{200B}ตั้ง", "บังคับ\u{200B}หยุดการใช้งาน"),
            ("zh-CN", "向上导航", "卸载", "强制停止"),
            ("zh-TW", "向上導覽", "解除安裝", "強制停止"),
            ("ja-JP", "上位階層に移動", "削除", "強制終了"),
            ("ko-KR", "상위 메뉴로 이동", "삭제", "강제 중지"),
        ] {
            // Some languages label Uninstall with their word for "Delete".
            let removed = match_denylist_term(uninstall);
            assert!(matches!(removed, Some("uninstall" | "delete")), "{locale}: {uninstall}");
            assert_eq!(match_denylist_term(force_stop), Some("force stop"), "{locale}: {force_stop}");
            // Brazilian Portuguese only says "Navegar" (browse), too general to block.
            if locale != "pt-BR" {
                let back = match_denylist_term(up);
                assert!(matches!(back, Some("back" | "navigate up")), "{locale}: {up}");
            }
        }
    }

    #[test]
    fn ordinary_controls_stay_walkable() {
        for label in [
            // Same App info page, controls that are safe to open.
            "App info",
            "Notifications",
            "Permissions",
            "Screen time",
            "Set as default",
            "Mobile data",
            "Battery",
            "Open",
            "Información de la aplicación",
            "Notificaciones",
            "Permisos",
            "Tiempo de uso de la pantalla",
            "Establecer como predeterminada",
            "Datos móviles",
            "Batería",
            "Abrir",
            "App-Info",
            "Benachrichtigungen",
            "Berechtigungen",
            "Bildschirmzeit",
            "Festlegen als Standard",
            "Mobile Daten",
            "Akku",
            "Öffnen",
            // Words that only look like a blocked one.
            "Página principal",
            "Connexions",
            "Público",
            "Silent mode",
            "Sessiz",
            "Compras Plus",
            "Belirli kişiler",
            "Bestätigte Nummern",
            "ব্যাটারি",
            "নোটিফিকেশন",
            "অ্যাপের তথ্য",
            "বিজ্ঞপ্তি",
            "অনুমতি",
            "স্ক্রিন টাইম",
            "ডিফল্ট হিসেবে সেট করুন",
            "মোবাইল ডাটা",
            "ওপেন করুন",
            "अनुमतियां",
            "通知",
            "設定",
            "알림",
            "การแจ้งเตือน",
            "Уведомления",
        ] {
            assert_eq!(match_denylist_term(label), None, "{label}");
        }
    }

    #[test]
    fn resource_ids_are_checked_in_any_language() {
        for (id, want) in [
            ("com.shop:id/btn_delete_account", Some("delete")),
            ("com.shop:id/btnPayNow", Some("pay")),
            ("com.shop:id/logOutButton", Some("log out")),
            (
                "com.android.settings:id/uninstall_button",
                Some("uninstall"),
            ),
            (
                "com.android.settings:id/force_stop_button",
                Some("force stop"),
            ),
            ("com.shop:id/uninstallBtn", Some("uninstall")),
            ("com.shop:id/delete-account", Some("delete")),
            ("com.shop:id/background", None),
            ("com.shop:id/callback", None),
            ("com.shop:id/order_summary_row", None),
            ("com.shop:id/payload_view", None),
            ("com.shop:id/title", None),
            ("com.delete.app:id/open", None),
        ] {
            assert_eq!(match_resource_id(id), want, "{id}");
        }
    }

    #[test]
    fn localized_rows_point_to_known_english_terms() {
        for (english, terms) in LOCALIZED_DENYLIST.iter().chain(ANDROID_LABELS) {
            assert!(WALK_DENYLIST.contains(english), "{english}");
            assert!(!terms.is_empty() && terms.iter().all(|t| !t.is_empty()));
        }
    }
}
