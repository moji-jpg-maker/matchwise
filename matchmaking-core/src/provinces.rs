//! Canonical Iranian provinces, for the registration wizard and the rule extractor.
//!
//! A typed name is matched after folding Persian letter variants, zero-width characters and a leading «استان»,
//! and English names are accepted too. The stored value is always the canonical Persian name.

/// The 31 provinces, in the canonical Persian spelling.
pub const PROVINCES: [&str; 31] = [
    "تهران",
    "البرز",
    "اصفهان",
    "فارس",
    "خراسان رضوی",
    "خراسان شمالی",
    "خراسان جنوبی",
    "آذربایجان شرقی",
    "آذربایجان غربی",
    "اردبیل",
    "بوشهر",
    "چهارمحال و بختیاری",
    "گیلان",
    "گلستان",
    "همدان",
    "هرمزگان",
    "ایلام",
    "کرمان",
    "کرمانشاه",
    "کهگیلویه و بویراحمد",
    "کردستان",
    "خوزستان",
    "لرستان",
    "مرکزی",
    "مازندران",
    "قم",
    "قزوین",
    "سمنان",
    "سیستان و بلوچستان",
    "یزد",
    "زنجان",
];

/// English and common spellings, paired with the canonical province.
const ALIASES: &[(&str, &[&str])] = &[
    ("tehran", &["تهران"]),
    ("alborz", &["البرز"]),
    ("isfahan", &["esfahan", "اصفهان"]),
    ("fars", &["فارس"]),
    ("khorasan razavi", &["خراسان رضوی"]),
    ("north khorasan", &["خراسان شمالی"]),
    ("south khorasan", &["خراسان جنوبی"]),
    ("east azerbaijan", &["آذربایجان شرقی"]),
    ("west azerbaijan", &["آذربایجان غربی"]),
    ("ardabil", &["اردبیل"]),
    ("bushehr", &["بوشهر"]),
    ("chaharmahal and bakhtiari", &["چهارمحال و بختیاری", "چهارمحال بختیاری"]),
    ("gilan", &["گیلان"]),
    ("golestan", &["گلستان"]),
    ("hamadan", &["همدان"]),
    ("hormozgan", &["هرمزگان"]),
    ("ilam", &["ایلام"]),
    ("kerman", &["کرمان"]),
    ("kermanshah", &["کرمانشاه"]),
    ("kohgiluyeh and boyer-ahmad", &["کهگیلویه و بویراحمد", "کهگیلویه بویراحمد"]),
    ("kurdistan", &["کردستان"]),
    ("khuzestan", &["خوزستان"]),
    ("lorestan", &["لرستان"]),
    ("markazi", &["مرکزی"]),
    ("mazandaran", &["مازندران"]),
    ("qom", &["قم"]),
    ("qazvin", &["قزوین"]),
    ("semnan", &["سمنان"]),
    ("sistan and baluchestan", &["سیستان و بلوچستان", "سیستان بلوچستان"]),
    ("yazd", &["یزد"]),
    ("zanjan", &["زنجان"]),
];

/// Fold Persian letter variants and zero-width characters, drop a leading «استان», and collapse spaces.
pub fn normalize_province(input: &str) -> String {
    let folded: String = input
        .chars()
        .filter(|c| !matches!(c, '\u{200c}' | '\u{200d}' | '\u{feff}'))
        .map(|c| match c {
            'ي' => 'ی',
            'ك' => 'ک',
            'ۀ' | 'ة' => 'ه',
            other => other,
        })
        .collect();
    let mut text = folded.trim().to_lowercase();
    for prefix in ["استان ", "استان"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.trim().to_string();
            break;
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The canonical Persian province a typed name names, if any.
pub fn match_province(input: &str) -> Option<&'static str> {
    let needle = normalize_province(input);
    if needle.is_empty() {
        return None;
    }
    let canonical = |persian: &[&str]| -> Option<&'static str> {
        persian.iter().find_map(|alias| PROVINCES.iter().copied().find(|p| p == alias))
    };
    for (english, persian) in ALIASES {
        if needle == *english {
            return canonical(persian);
        }
        for alias in *persian {
            if needle == normalize_province(alias) {
                return canonical(persian);
            }
        }
    }
    // A canonical name with no alias row still matches itself.
    PROVINCES.iter().copied().find(|p| normalize_province(p) == needle)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur.push((prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost));
        }
        prev = cur;
    }
    *prev.last().unwrap_or(&a.len())
}

/// Up to `limit` close province names for a typo, closest first.
pub fn suggest_provinces(input: &str, limit: usize) -> Vec<&'static str> {
    let needle = normalize_province(input);
    if needle.is_empty() {
        return vec![];
    }
    let mut scored: Vec<(usize, &'static str)> = PROVINCES
        .iter()
        .copied()
        .map(|p| (levenshtein(&needle, &normalize_province(p)), p))
        .filter(|(distance, p)| *distance <= 3 || *distance * 3 <= normalize_province(p).chars().count())
        .collect();
    scored.sort_by_key(|(distance, p)| (*distance, *p));
    scored.into_iter().take(limit).map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_letters_and_english_names() {
        assert_eq!(match_province("فارس"), Some("فارس"));
        assert_eq!(match_province("استان فارس"), Some("فارس"));
        assert_eq!(match_province("تهران"), Some("تهران"));
        assert_eq!(match_province("fars"), Some("فارس"));
        assert_eq!(match_province("Esfahan"), Some("اصفهان"));
        assert_eq!(match_province("کهگيلويه و بويراحمد"), Some("کهگیلویه و بویراحمد"));
        assert_eq!(match_province("nowhere"), None);
    }

    #[test]
    fn suggests_close_names() {
        let suggestions = suggest_provinces("فارص", 2);
        assert!(suggestions.contains(&"فارس"), "{suggestions:?}");
    }
}
