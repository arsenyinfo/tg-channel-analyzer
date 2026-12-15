use super::CopyVariant;
pub(super) fn render_credit_addendum(language: &str, granted: i32) -> String {
    if language == "ru" {
        let last_two = granted.rem_euclid(100);
        let analyses = if (11..=14).contains(&last_two) {
            "бесплатных анализов"
        } else {
            match granted.rem_euclid(10) {
                1 => "бесплатный анализ",
                2..=4 => "бесплатных анализа",
                _ => "бесплатных анализов",
            }
        };
        format!("🎁 А ещё мы добавили вам <b>{granted} {analyses}</b>.")
    } else {
        let analyses = if granted == 1 {
            "free analysis"
        } else {
            "free analyses"
        };
        format!("🎁 As a bonus, we added <b>{granted} {analyses}</b> to your balance.")
    }
}

pub(super) fn render_message(language: &str, granted: i32, copy_variant: CopyVariant) -> String {
    let russian = language == "ru";
    let (opening, cta) = match (russian, copy_variant) {
        (false, CopyVariant::A) => (
            "⚡ <b>Channel analysis now runs on Google’s newest Gemini model</b>\n\nIt understands more context, catches subtler patterns, and produces a deeper, sharper report.",
            "Send a link to your own channel, a blogger, or any public figure.",
        ),
        (false, CopyVariant::B) => (
            "👀 <b>What does a Telegram channel reveal between the lines?</b>\n\nGoogle’s newest Gemini model analyzes posts together, connects details across time, and notices patterns that are easy to miss.",
            "Send any public channel link and see what it finds.",
        ),
        (false, CopyVariant::C) => (
            "🔎 <b>Send a channel. We’ll read between the lines.</b>\n\nChannel analysis just got a major upgrade with Google’s newest Gemini model: more context, better connections, deeper conclusions.",
            "Try it on your own channel—or someone you’re curious about.",
        ),
        (true, CopyVariant::A) => (
            "⚡ <b>Теперь каналы анализирует новейшая модель Gemini от Google</b>\n\nОна учитывает больше контекста, замечает тонкие закономерности и делает разбор глубже и точнее.",
            "Отправьте ссылку на свой канал, канал блогера или другого публичного автора.",
        ),
        (true, CopyVariant::B) => (
            "👀 <b>Что Telegram-канал рассказывает между строк?</b>\n\nНовейшая модель Gemini от Google анализирует посты в контексте, связывает детали и замечает закономерности, которые легко упустить.",
            "Отправьте ссылку на любой публичный канал и посмотрите, что она найдёт.",
        ),
        (true, CopyVariant::C) => (
            "🔎 <b>Пришлите канал — мы прочитаем между строк</b>\n\nМы перевели анализ на новейшую модель Gemini от Google: больше контекста, точнее связи, глубже выводы.",
            "Проверьте свой канал или кого-то, кто вам интересен.",
        ),
    };

    if granted > 0 {
        format!(
            "{opening}\n\n{}\n\n{cta}",
            render_credit_addendum(language, granted)
        )
    } else {
        format!("{opening}\n\n{cta}")
    }
}
