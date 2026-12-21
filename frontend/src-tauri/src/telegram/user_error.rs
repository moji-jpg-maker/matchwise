use matchmaking_core::Locale;
use super::{callback::Callback, render, types::{button, Reply}};
#[derive(Debug)]
pub(super) enum Target {
    Introduction(String),
}

#[derive(Debug)]
pub(super) enum UserError {
    SaveFailed { what: Option<String>, detail: String },
    Busy { detail: String },
    OutcomeUnknown { check: Target, detail: String },
    Internal { detail: String },
}

impl From<String> for UserError {
    fn from(detail: String) -> Self {
        if let Some(encoded) = detail.strip_prefix(super::engine::FIELD_SAVE_ERROR_PREFIX) {
            if let Ok([what, detail]) = serde_json::from_str::<[String; 2]>(encoded) {
                return Self::SaveFailed { what: Some(what), detail };
            }
        }
        if let Some(cause) = detail.strip_prefix(super::engine::SAVE_ERROR_PREFIX) {
            return Self::SaveFailed { what: None, detail: cause.to_owned() };
        }
        let lower = detail.to_ascii_lowercase();
        if lower.contains("database is locked") || lower.contains("database is busy") {
            Self::Busy { detail }
        } else {
            Self::Internal { detail }
        }
    }
}

impl UserError {
    pub(super) fn record_metrics(&self) {
        use crate::runtime::metrics;
        let kind = match self {
            Self::SaveFailed { .. } => "save_failed",
            Self::Busy { .. } => "busy",
            Self::OutcomeUnknown { .. } => {
                metrics::inc_telegram_outcome_unknown();
                "outcome_unknown"
            }
            Self::Internal { .. } => "internal",
        };
        metrics::inc_telegram_user_error(kind);
    }

    pub(super) fn introduction(id: &str, detail: String) -> Self {
        Self::OutcomeUnknown { check: Target::Introduction(id.to_owned()), detail }
    }

    pub(super) fn retry_busy(&self) -> bool {
        matches!(self, Self::Busy { .. })
            || matches!(self, Self::SaveFailed { detail, .. } if matches!(Self::from(detail.clone()), Self::Busy { .. }))
    }

    pub(super) fn detail(&self) -> &str {
        match self {
            Self::SaveFailed { detail, .. } | Self::Busy { detail } |
            Self::OutcomeUnknown { detail, .. } | Self::Internal { detail } => detail,
        }
    }

    pub(super) fn reply(&self, chat: i64, locale: Locale, reference: &str, callback: Option<&str>) -> Reply {
        let mut keyboard = vec![vec![button(locale.pick("Open menu", "باز کردن منو"), "home:menu")]];
        let message = match self {
            Self::SaveFailed { what, .. } => match what {
                Some(what) => {
                    let label = render::esc(what);
                    match locale {
                        Locale::En => format!("Couldn’t save {label}. Please try again."),
                        Locale::Fa => format!("«{label}» ذخیره نشد. دوباره تلاش کنید."),
                    }
                }
                None => locale.pick("Your change wasn’t saved. Try again.", "تغییر شما ذخیره نشد. دوباره تلاش کنید.").to_owned(),
            },
            Self::Busy { .. } => locale.pick("The bot is busy. Wait a moment and try again.", "بات مشغول است. کمی بعد دوباره تلاش کنید.").to_owned(),
            Self::OutcomeUnknown { check: Target::Introduction(id), .. } => {
                let data = format!("match:open:{id}");
                if matches!(Callback::parse(&data), Some(Callback::MatchOpen(_))) {
                    keyboard.insert(0, vec![button(locale.pick("Open introduction", "باز کردن معرفی"), data)]);
                }
                locale.pick("Couldn’t confirm the result. Open the introduction to check.", "نتیجه تأیید نشد. برای بررسی، معرفی را باز کنید.").to_owned()
            }
            Self::Internal { .. } => locale.pick("Couldn’t finish that. Your earlier answers are saved.", "انجام نشد. پاسخ‌های قبلی شما ذخیره شده‌اند.").to_owned(),
        };
        if let Some(data) = callback.filter(|data| Callback::parse(data).is_some_and(Callback::safe_to_retry)) {
            keyboard.insert(0, vec![button(locale.pick("Try again", "تلاش دوباره"), data)]);
        }
        Reply::with_keyboard(chat, format!("{message}\n{} {reference}", locale.pick("Ref", "کد پیگیری")), keyboard)
    }
}

pub(crate) fn reference_id(update_id: i64) -> String {
    const DIGITS: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut value = update_id as u64;
    let mut reference = [b'0'; 6];
    for digit in reference.iter_mut().rev() {
        *digit = DIGITS[(value & 31) as usize];
        value >>= 5;
    }
    String::from_utf8(reference.to_vec()).expect("ASCII reference alphabet")
}
