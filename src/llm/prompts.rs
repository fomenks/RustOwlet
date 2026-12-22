//! Сборка LLM-промптов — Приложение А карты знаний (`prompts.js`), перенос 1-в-1.
//! Разрешённые адаптации (§3: «адаптации (поиск-блок, TZ)»):
//!  * блок «ВАЖНО ПРО ПОИСК» описывает инжектируемый блок результатов DuckDuckGo
//!    вместо googleSearch-grounding (его в OpenAI-совместимом API нет);
//!  * время инжектируется в SYCH_TZ, а не жёстко «Europe/Moscow» (чинит путаницу
//!    Москва/ЕКБ, карта §8).
//!
//! Сами тексты живут в `config/texts.toml` (секция `[prompt]`, перенос — §3.30):
//! здесь только композиция. Побайтовую идентичность сборки с дореволюционными
//! константами сторожит `tests/texts_golden.rs`.

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use crate::texts::{render, Prompt};

/// Формат строки «СЕГОДНЯ: …» — как getCurrentTime у Сыча (ai.js:191-201),
/// но в SYCH_TZ. Модель обязана получать время извне: её внутренние часы врут
/// (протокол В.1: «завтра» оказалось июнем/апрелем).
pub fn now_human(tz: &Tz, now: DateTime<Utc>) -> String {
    use chrono::{Datelike, Weekday};
    let local = now.with_timezone(tz);
    let weekday = match local.weekday() {
        Weekday::Mon => "понедельник",
        Weekday::Tue => "вторник",
        Weekday::Wed => "среда",
        Weekday::Thu => "четверг",
        Weekday::Fri => "пятница",
        Weekday::Sat => "суббота",
        Weekday::Sun => "воскресенье",
    };
    format!("{weekday}, {}.{}.{} {:02}:{:02}", local.day(), local.month(), local.year(), local.hour(), local.minute())
        .to_string()
}

use chrono::Timelike;

/// Параметры mainChat-шаблона (A.2, prompts.js:41-75).
pub struct MainChatParams<'a> {
    pub time: &'a str,
    pub spontaneous: bool,
    pub sender_name: &'a str,
    pub user_message: &'a str,
    /// «!!! ПОЛЬЗОВАТЕЛЬ ОТВЕТИЛ НА СООБЩЕНИЕ: "…"» (ai.js:221-223).
    pub reply_context: &'a str,
    /// Последние ~20 сообщений, формат «Имя: текст».
    pub history: &'a str,
    /// Спец-инструкция + досье (ai.js:225-235); пустая строка — досье нет.
    pub personal_info: &'a str,
    /// Блок «=== РЕЗУЛЬТАТЫ ПОИСКА ===» (§7.3); пустая строка — поиска не было.
    pub search_block: &'a str,
    /// Блок «=== НАВЫКИ ===» (спека skills); пустая строка — навыков нет/не видно.
    /// Вставляется после search_block перед репликой; A.2 иначе не тронут.
    pub skills_block: &'a str,
}

/// Шаблон на каждый ответ — A.2, структура и текст 1-в-1 (текст — texts.toml).
pub fn main_chat(pr: &Prompt, p: &MainChatParams<'_>) -> String {
    let mode = if p.spontaneous { &pr.mode_spont } else { &pr.mode_answer };
    render(
        &pr.main_chat,
        &[
            ("time", p.time),
            ("mode", mode),
            ("sender", p.sender_name),
            ("message", p.user_message),
            ("reply_context", p.reply_context),
            ("history", p.history),
            ("search_block", p.search_block),
            ("skills_block", p.skills_block),
            ("personal_info", p.personal_info),
        ],
    )
}

/// YES/NO-гейт добровольного вмешательства — A.7 (prompts.js:192-201), дословно.
pub fn should_answer(pr: &Prompt, messages_block: &str) -> String {
    render(&pr.should_answer, &[("messages_block", messages_block)])
}

/// YES/NO-гейт «нужен ли поиск» (§7.1) — адаптация правил prompts.js:24-31
/// («когда гуглить») к отдельному дешёвому вызову: в OpenAI-совместимом API
/// внутреннего grounding-инструмента нет, решение выносится снаружи.
pub fn search_gate(pr: &Prompt, user_message: &str) -> String {
    render(&pr.search_gate, &[("user_message", user_message)])
}

/// Блок результатов поиска для вставки в main_chat (§7.3, адаптация
/// grounding-формата Сыча: факты приходят снаружи, правила — не палиться).
pub fn search_block(pr: &Prompt, hits: &[(String, String, String)]) -> String {
    block_with(pr, &pr.search_header, hits)
}

/// M5: блок с произвольной шляпкой (живые данные / читалка) — строки и правила
/// общие, отличается только заголовок: модель одинаково «переваривает» любой.
pub fn block_with(pr: &Prompt, header: &str, hits: &[(String, String, String)]) -> String {
    let mut s = header.to_string();
    for (i, (title, snippet, url)) in hits.iter().enumerate() {
        s.push_str(&render(
            &pr.search_row,
            &[("n", &format!("{}", i + 1)), ("title", title), ("snippet", snippet), ("url", url)],
        ));
    }
    s.push_str(&pr.search_footer);
    s
}

/// M5: блок живых данных (погода/курсы — API-lane).
pub fn live_block(pr: &Prompt, hits: &[(String, String, String)]) -> String {
    block_with(pr, &pr.live_header, hits)
}

/// M5: блок выжимок прочитанных страниц (читалка).
pub fn reader_block(pr: &Prompt, hits: &[(String, String, String)]) -> String {
    block_with(pr, &pr.reader_header, hits)
}

/// M5: промпт роли «читатель» — fact-выжимка из скачанных текстов.
pub fn reader(pr: &Prompt, question: &str, pages: &str) -> String {
    render(&pr.reader, &[("question", question), ("pages", pages)])
}

/// Строка источников после ответа — порт ai.js:290-304 («Нашел тут: …», ≤3).
pub fn links_line(pr: &Prompt, hits: &[(String, String, String)]) -> Option<String> {
    let mut seen: Vec<&str> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    for (title, _, url) in hits {
        if seen.contains(&url.as_str()) {
            continue;
        }
        seen.push(url);
        links.push(render(&pr.link_tpl, &[("title", title), ("url", url)]));
        if links.len() == 3 {
            break;
        }
    }
    if links.is_empty() {
        return None;
    }
    Some(format!("{}{}", pr.links_prefix, links.join(&pr.links_sep)))
}

/// Досье-блок в промпт ответа — порт ai.js:227-235 (статусы ВРАГ/ХОЛОД/БРАТАН).
pub fn dossier_block(pr: &Prompt, facts: &str, relationship: i64) -> String {
    let relation_text = if relationship <= 20 {
        render(&pr.status_enemy, &[("r", &relationship.to_string())])
    } else if relationship <= 40 {
        render(&pr.status_cold, &[("r", &relationship.to_string())])
    } else if relationship >= 80 {
        render(&pr.status_bro, &[("r", &relationship.to_string())])
    } else {
        String::new()
    };
    render(
        &pr.dossier_tpl,
        &[(
            "facts",
            if facts.trim().is_empty() { &pr.dossier_no_facts } else { facts.trim() },
        ), ("relation", &relation_text)],
    )
}

/// Рефлекс репутации после ответа — A.3 (prompts.js:78-112), дословно.
pub fn reflex(pr: &Prompt, relationship: i64, facts: &str, last_messages: &str) -> String {
    render(
        &pr.reflex,
        &[
            ("relationship", &relationship.to_string()),
            ("facts", facts),
            ("last_messages", last_messages),
        ],
    )
}

/// Батч «Архивариус» — A.4 (prompts.js:115-156), дословно.
pub fn archive(pr: &Prompt, known_info: &str, chat_log: &str) -> String {
    render(&pr.archive, &[("known_info", known_info), ("chat_log", chat_log)])
}

/// Характеристика по досье («сыч кто я?», «расскажи про X») — A.8
/// (prompts.js:204-219), дословно; data_json — serializable-профиль.
pub fn profile_description(pr: &Prompt, name: &str, data_json: &str, relationship: i64) -> String {
    render(
        &pr.profile_description,
        &[("name", name), ("data_json", data_json), ("relationship", &relationship.to_string())],
    )
}

/// A.6 (prompts.js:178-189) — выбор реакции на последнее сообщение диалога;
/// allowlist передаётся в промпте, проверка «свой/чужой» — в коде (roles).
pub fn reaction(pr: &Prompt, context: &str, allowed_emojis: &str) -> String {
    render(&pr.reaction, &[("context", context), ("allowed_emojis", allowed_emojis)])
}

/// A.9 (prompts.js:222-225) — одна фраза в характере с обязательным результатом.
pub fn flavor(pr: &Prompt, task: &str, result: &str) -> String {
    render(&pr.flavor, &[("task", task), ("result", result)])
}

/// A.10 (prompts.js:228-258) — парсинг «напомни …» в JSON.
///
/// Две правки против JS-оригинала (обещаны архитектурой §6.4/§10): часовой пояс
/// берётся из knob `SYCH_TZ` (у Сыча был намертво вписан Екатеринбург с правилом
/// «МСК +2» — источник путаницы карта §8), и «своим» временем считается именно
/// он; ISO отдаётся со смещением, чтобы время не гуляло при разборе.
pub fn parse_reminder(pr: &Prompt, now: &str, tz: &str, user_text: &str, context_text: &str) -> String {
    let ctx = if context_text.trim().is_empty() { &pr.no_context } else { context_text };
    render(&pr.parse_reminder, &[("now", now), ("tz", tz), ("ctx", ctx), ("user_text", user_text)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr() -> Prompt {
        crate::texts::load(std::path::Path::new("config/texts.toml"))
            .expect("config/texts.toml")
            .prompt
    }

    /// Живой A.1: адаптированный поиск-блок не должен обещать «доступ к гуглу»
    /// (M1 без поиска), но обязан сохранить запреты A.1.
    #[test]
    fn system_has_no_google_left() {
        let s = &pr().system;
        assert!(!s.contains("доступ к гуглу"));
        assert!(s.contains("РЕЗУЛЬТАТЫ ПОИСКА"));
        assert!(s.contains("Никогда не говори \"Я языковая модель\""));
        assert!(s.contains("Кубик в Кубе"));
    }

    #[test]
    fn time_string_is_human_readable_ru() {
        // 18.12.2026 08:30 UTC = 11:30 в Москве, это пятница.
        let utc = chrono::NaiveDate::from_ymd_opt(2026, 12, 18)
            .unwrap()
            .and_hms_opt(8, 30, 0)
            .unwrap()
            .and_utc();
        let s = now_human(&chrono_tz::Europe::Moscow, utc);
        assert!(s.contains("18.12.2026"), "{s}");
        assert!(s.contains("11:30"), "{s}");
        assert!(s.starts_with("пятница"), "{s}");
    }

    #[test]
    fn main_chat_keeps_anchors() {
        let p = MainChatParams {
            time: "пятница, 18.12.2026 11:30",
            spontaneous: false,
            sender_name: "Васян",
            user_message: "сыч привет",
            reply_context: "",
            history: "Васян: сыч привет",
            personal_info: "",
            search_block: "",
            skills_block: "",
        };
        let t = main_chat(&pr(), &p);
        assert!(t.contains("=== СИНХРОНИЗАЦИЯ ВРЕМЕНИ ==="));
        assert!(t.contains("РЕЖИМ: Ответ на вопрос (информативно)"));
        assert!(!t.contains("!!! ПОЛЬЗОВАТЕЛЬ"));
        assert!(t.contains("Васян: сыч привет"));
        let p2 = MainChatParams { spontaneous: true, ..p };
        assert!(main_chat(&pr(), &p2).contains("РЕЖИМ: Вмешательство (короткая реплика)"));
    }

    #[test]
    fn skills_block_sits_after_search_before_reply() {
        let p = MainChatParams {
            time: "пятница, 18.12.2026 11:30",
            spontaneous: false,
            sender_name: "Васян",
            user_message: "сыч посчитай ворон",
            reply_context: "",
            history: "",
            personal_info: "ПИ",
            search_block: "ПОИСК-БЛОК",
            skills_block: "НАВЫК-БЛОК",
        };
        let t = main_chat(&pr(), &p);
        let (a, b, c, d) = (
            t.find("ПОИСК-БЛОК").unwrap(),
            t.find("НАВЫК-БЛОК").unwrap(),
            t.find("ПИ").unwrap(),
            t.find("Васян: сыч посчитай ворон").unwrap(),
        );
        assert!(a < b && b < c && c < d, "порядок: поиск → навыки → досье → реплика");
        let bare = MainChatParams { skills_block: "", ..p };
        assert!(!main_chat(&pr(), &bare).contains("НАВЫК"), "пустой блок не добавляет мусора");
    }

    #[test]
    fn links_line_dedups_and_caps_at_three() {
        let hits: Vec<(String, String, String)> = [
            ("A", "https://a.ru"),
            ("B", "https://b.ru"),
            ("A2", "https://a.ru"),
            ("C", "https://c.ru"),
            ("D", "https://d.ru"),
        ]
        .iter()
        .map(|(t, u)| (t.to_string(), "сн".into(), u.to_string()))
        .collect();
        let line = links_line(&pr(), &hits).unwrap();
        assert!(line.starts_with("\n\nНашел тут: "), "{line}");
        assert_eq!(line.matches("](").count(), 3, "не больше трёх ссылок: {line}");
        assert!(!line.contains("https://d.ru"), "четвёртая отсекается: {line}");
        assert_eq!(links_line(&pr(), &[]), None);
    }

    #[test]
    fn dossier_statuses_and_no_facts() {
        let p = pr();
        assert!(dossier_block(&p, "факт", 10).contains("ВРАГ (10/100)"));
        assert!(dossier_block(&p, "факт", 30).contains("ХОЛОД (30/100)"));
        assert!(dossier_block(&p, "факт", 95).contains("БРАТАН (95/100)"));
        let mid = dossier_block(&p, "факт", 55);
        assert!(!mid.contains("СТАТУС"), "для 41..79 статуса нет: {mid}");
        assert!(dossier_block(&p, "   ", 55).contains("Факты: Нет"));
    }

    #[test]
    fn reminder_context_fallback() {
        let p = pr();
        assert!(parse_reminder(&p, "время", "UTC", "напомни", "   ").contains("КОНТЕКСТ): \"Нет контекста\""));
        assert!(parse_reminder(&p, "время", "UTC", "напомни", "Стрим").contains("КОНТЕКСТ): \"Стрим\""));
    }

    #[test]
    fn search_block_rows_are_numbered() {
        let hits: Vec<(String, String, String)> = [("Т", "С", "U")]
            .iter()
            .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
            .collect();
        let s = search_block(&pr(), &hits);
        assert!(s.starts_with("=== РЕЗУЛЬТАТЫ ПОИСКА (DuckDuckGo"), "{s}");
        assert!(s.contains("1. Т\n   С\n   URL: U\n"), "{s}");
        assert!(s.ends_with("ты сам загуглил."), "{s}");
    }
}
