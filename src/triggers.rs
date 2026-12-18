//! Реестр текстовых триггеров (архитектура §9.1, порт `config.js:30` и `logic.js:385-457`).
//!
//! Главный триггер — дословный порт JS-регулярки с lookbehind/lookahead по кириллице;
//! обычный `regex` их не умеет, поэтому fancy-regex. Вторичные фразы проверяются
//! в порядке Сыча (§9.1: иначе «сыч напомни, кто такой Васян» уйдёт не в ту ветку).

use fancy_regex::Regex as FancyRegex;

/// Все регекстры реестра компилируются лениво один раз; порядок = приоритет Сыча.
const MAIN_TRIGGER: &str = r"(?i)(?<![а-яёa-z])(сыч|sych)(?![а-яёa-z])";
const ABOUT: &str = r"(?:расскажи про|кто так(?:ой|ая)|мнение о|поясни за)\s+(.+)";
const COIN: &str = r"(монетк|кинь|брось|подбрось|подкинь)";
const RANGE: &str = r"(\d+)-(\d+)";
const WHO: &str = r"(?:кто|кого)\s+(?:из нас|тут|здесь|в чате|сегодня)";
const WHO_BARE: &str = r"сыч\W+кто\??$";
/// Навыки (спека): фразы создания/удаления. Текст приходит уже в нижнем
/// регистре (контракт detect); `(?s)` — многострочная просьба автора.
const SKILL_CREATE: &str = r"(?:создай навык|придумай навык|научись)\s*:?\s*(?s)(.+)";
const SKILL_DELETE: &str = r"удали навык\s+(\S+)";

const I_MAIN: usize = 0;
const I_ABOUT: usize = 1;
const I_COIN: usize = 2;
const I_RANGE: usize = 3;
const I_WHO: usize = 4;
const I_WHO_BARE: usize = 5;
const I_SKILL_CREATE: usize = 6;
const I_SKILL_DELETE: usize = 7;

fn re(idx: usize) -> &'static FancyRegex {
    static CACHE: std::sync::OnceLock<[FancyRegex; 8]> = std::sync::OnceLock::new();
    let all = CACHE.get_or_init(|| {
        [MAIN_TRIGGER, ABOUT, COIN, RANGE, WHO, WHO_BARE, SKILL_CREATE, SKILL_DELETE].map(|p| {
            FancyRegex::new(p).expect("регулярка из константы компилируется")
        })
    });
    &all[idx]
}

/// Обращение к боту словом «сыч/sych» с правильными границами слова.
/// Проверяется по исходному тексту: регекстр case-insensitive.
pub fn has_trigger_word(text: &str) -> bool {
    re(I_MAIN).is_match(text).unwrap_or(false)
}

/// Точные фразы статистики (logic.js:385 — сравнение всей строки; приводим сами,
/// чтобы вызывающий не обязан был помнить о регистре).
pub fn is_stats_request(text: &str) -> bool {
    let t = text.trim().to_lowercase();
    t == "сыч стата" || t == "сыч статистика"
}

/// Распознанный текстовый триггер; приоритет = порядок объявления (порядок Сыча).
#[derive(Debug, Clone, PartialEq)]
pub enum Trigger {
    /// «сыч стата» / «сыч статистика» — M1.
    Stata,
    /// «напомни|напоминай» при обращении — M3.
    Remind,
    /// «расскажи про X / кто такой X / мнение о X / поясни за X» — M2 (досье).
    About(String),
    /// Монетка — M3.
    Coin,
    /// «число|рандом N-M» — M3.
    Number(i64, i64),
    /// «кто из нас/тут/…», голое «сыч кто» — M3.
    Who,
    /// «сыч создай|придумай навык …», «сыч научись …» — спека «Навыки».
    /// В конвейере съедается только админом; приоритет перед развлекалкой.
    SkillCreate(String),
    /// «сыч удали навык <name>» — спека «Навыки».
    SkillDelete(String),
}

/// Все совпавшие триггеры в приоритетном порядке Сыча (первым идёт победитель).
/// `clean_lower` — уже приведённый к нижнему регистру текст, `is_direct` — было ли
/// обращение (триггер-слово или реплай боту), как в logic.js:393.
pub fn detect(clean_lower: &str, is_direct: bool) -> Vec<Trigger> {
    let mut out = Vec::new();
    if is_stats_request(clean_lower) {
        out.push(Trigger::Stata);
    }
    if is_direct && (clean_lower.contains("напомни") || clean_lower.contains("напоминай")) {
        out.push(Trigger::Remind);
    }
    // Навыки: при обращении и до развлекухи (порядок объявления = приоритет).
    if is_direct {
        if let Some(cap) = re(I_SKILL_DELETE).captures(clean_lower).ok().flatten() {
            let name = cap[1].trim_matches(&['"', '\'', '?', '!', '.', ','][..]).to_string();
            if !name.is_empty() {
                out.push(Trigger::SkillDelete(name));
            }
        }
        if let Some(cap) = re(I_SKILL_CREATE).captures(clean_lower).ok().flatten() {
            let request = cap[1].trim().to_string();
            if !request.is_empty() {
                out.push(Trigger::SkillCreate(request));
            }
        }
    }
    let has_word = has_trigger_word(clean_lower);
    if has_word {
        if let Some(cap) = re(I_ABOUT).captures(clean_lower).ok().flatten() {
            let target = cap[1].trim().trim_end_matches('?').trim().to_string();
            if !target.is_empty() {
                out.push(Trigger::About(target));
            }
        }
        if re(I_COIN).is_match(clean_lower).unwrap_or(false) {
            out.push(Trigger::Coin);
        }
        if clean_lower.contains("число") || clean_lower.contains("рандом") {
            let range = re(I_RANGE)
                .captures(clean_lower)
                .ok()
                .flatten()
                .and_then(|cap| Some((cap[1].parse::<i64>().ok()?, cap[2].parse::<i64>().ok()?)));
            if let Some((lo, hi)) = range {
                out.push(Trigger::Number(lo, hi));
            }
        }
        let bare = clean_lower.trim() == "сыч кто";
        if re(I_WHO).is_match(clean_lower).unwrap_or(false)
            || re(I_WHO_BARE).is_match(clean_lower).unwrap_or(false)
            || bare
        {
            out.push(Trigger::Who);
        }
    }
    out
}

/// Разбор slash-команды: `/mute@SychBot текст` → `/mute` (порт logic.js:162).
pub fn command_of(text: &str) -> Option<String> {
    let first = text.trim().split(&[' ', '\t', '\n', '@'][..]).next()?;
    if first.starts_with('/') {
        Some(first.to_lowercase())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Таблица §9.1. Ожидаемые значения сняты живым node с регуляркой config.js:30
    /// (см. docs/03-otkloneniya.md: документ обещал «6/8», реальность JS — 4/8).
    #[test]
    fn main_trigger_table_matches_js() {
        let table = [
            ("Сыч", true),
            ("сыч", true),
            ("сыЧу", false),
            ("Сыча", false),
            ("насыч", false),
            ("sych", true),
            ("Sych!", true),
            ("ысыч", false),
            // дополнительные границы из продуктивной жизни:
            ("сыч: привет", true),
            ("Сыч, ты где", true),
            ("Насыщенный", false),
            ("sychobot", false),
            ("СыЧ", true),
        ];
        for (text, want) in table {
            assert_eq!(has_trigger_word(text), want, "регресс на «{text}»");
        }
    }

    #[test]
    fn stats_is_exact_line() {
        assert!(is_stats_request("сыч стата"));
        assert!(is_stats_request(" Сыч Статистика "));
        assert!(!is_stats_request("сыч стата плз"));
        assert!(!is_stats_request("дай стату"));
    }

    /// Порядок проверок = порядок Сыча (главный риск §9.1). detect получает
    /// уже lower-case текст — как конвейер Сыча (cleanText).
    #[test]
    fn detect_priority_order() {
        let d = detect("сыч напомни, кто такой васян", true);
        assert_eq!(d[0], Trigger::Remind, "напоминание важнее «кто такой»");
        assert_eq!(d[1], Trigger::About("васян".into()));

        let d = detect("сыч кинь монетку", true);
        assert_eq!(d[0], Trigger::Coin);

        let d = detect("сыч число 5-90", true);
        assert_eq!(d[0], Trigger::Number(5, 90));

        let d = detect("сыч кто из нас сегодня лучший", true);
        assert_eq!(d[0], Trigger::Who);

        let d = detect("сыч кто", true);
        assert_eq!(d[0], Trigger::Who);

        let d = detect("сыч расскажи про петю?", true);
        assert_eq!(d[0], Trigger::About("петю".into()));

        // Та же фрака в верхнем регистре через конвейер даст lower — проверяем границу.
        let d = detect("Сыч Напомни завтра", true);
        assert!(!d.contains(&Trigger::Remind), "detect ждёт lower-case, контракт документации");
    }

    #[test]
    fn detect_respects_direct_call_gate() {
        // «напомни» без обращения — не.Remind (нужен триггер/реплай, logic.js:393).
        let d = detect("напомни мне завтра", false);
        assert!(!d.contains(&Trigger::Remind));
        // Фичи-ветки требуют триггер-слово (logic.js:420).
        let d = detect("расскажи про петю", false);
        assert!(!d.iter().any(|t| matches!(t, Trigger::About(_))));
    }

    #[test]
    fn skill_phrases_are_detected_with_priority() {
        let d = detect("сыч создай навык: по фразе «посчитай ворон» отвечать сколько ворон сядет на забор", true);
        assert_eq!(
            d[0],
            Trigger::SkillCreate("по фразе «посчитай ворон» отвечать сколько ворон сядет на забор".into()),
            "создание — первым идёт, до развлекухи"
        );

        let d = detect("сыч научись считать ворон", true);
        assert_eq!(d[0], Trigger::SkillCreate("считать ворон".into()));

        let d = detect("Сыч ПРИДУМАЙ НАВЫК   шутить про понедельники".to_lowercase().as_str(), true);
        assert_eq!(d[0], Trigger::SkillCreate("шутить про понедельники".into()));

        let d = detect("сыч удали навык ravens?", true);
        assert_eq!(d[0], Trigger::SkillDelete("ravens".into()));

        // Пустая просьба — не триггер (уйдёт в общий ответ, как у Сыча с мусором).
        assert!(!detect("сыч создай навык", true).iter().any(|t| matches!(t, Trigger::SkillCreate(_))));
        // Без обращения фразы не работают.
        assert!(detect("создай навык считать ворон", false).is_empty());
    }

    #[test]
    fn commands_parsed_like_sych() {
        assert_eq!(command_of("/Mute"), Some("/mute".into()));
        assert_eq!(command_of("/reset@SychBot"), Some("/reset".into()));
        assert_eq!(command_of("  /help  ещё текст"), Some("/help".into()));
        assert_eq!(command_of("сыч стата"), None);
    }
}
