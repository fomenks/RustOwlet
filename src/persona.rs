//! Персона: in-character отмазки об ошибках (порт `getSychErrorReply`, logic.js:12-63,
//! 5 категорий × 3 варианта — перенос 1-в-1 по карте §11.1) и заглушка войсов (§1:
//! молчание выглядит поломкой, заглушка честно сообщает границу и сохраняет характер).
//!
//! Сами фразы живут в `config/texts.toml` (секция `[persona]`, §3.30); здесь —
//! только подбор категории и случайный выбор.

use rand::Rng;

use crate::texts::Persona;

/// Случайная фраза из набора (наборы непустые — это контрактом держит томл).
fn pick(phrases: &[String]) -> String {
    if phrases.is_empty() {
        return String::new();
    }
    phrases[rand::rng().random_range(0..phrases.len())].clone()
}

/// Подбор отмазки по тексту ошибки — категории и ключевые слова как у Сыча.
pub fn error_reply(p: &Persona, err_text: &str) -> String {
    let e = err_text.to_lowercase();

    // 1. ЦЕНЗУРА (Safety / Blocked)
    if ["prohibited", "safety", "blocked", "policy"].iter().any(|k| e.contains(k)) {
        return pick(&p.excuse_safety);
    }

    // 2. ПЕРЕГРУЗКА (503 / Overloaded)
    if ["503", "overloaded", "unavailable", "timeout"].iter().any(|k| e.contains(k)) {
        return pick(&p.excuse_overload);
    }

    // 3. ЛИМИТЫ (429 / Quota)
    if ["429", "quota", "exhausted", "лимит"].iter().any(|k| e.contains(k)) {
        return pick(&p.excuse_quota);
    }

    // 4. ТЯЖЕЛЫЙ ЗАПРОС (400 / Too Large)
    if ["400", "too large", "invalid argument"].iter().any(|k| e.contains(k)) {
        return pick(&p.excuse_large);
    }

    // 5. ДЕФОЛТНАЯ ОШИБКА (зовём админа)
    pick(&p.excuse_default)
}

/// Заглушка для войсов/аудио до M4 (архитектура §1): фиксированный набор фраз.
pub fn voice_stub(p: &Persona) -> String {
    pick(&p.voice_stub)
}

/// Заглушка для медиа-сообщений до M2: в M1 нет vision-контура, и молчание на
/// «сыч + фото» выглядело бы поломкой — отвечаем честной фразой в характере.
pub fn media_stub(p: &Persona) -> String {
    pick(&p.media_stub)
}

// ---------- Персональные спец-инструкции (порт storage.js:203-213, M3) ----------

/// Прочитать инструкции: map «username → текст». Файл читается на каждый вызов —
/// hot-reload получается сам собой («Читаем каждый раз заново», storage.js:207).
fn read_instructions(path: &std::path::Path) -> Option<std::collections::HashMap<String, String>> {
    let raw = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw) {
        Ok(map) => {
            let mut out = std::collections::HashMap::new();
            for (k, v) in map {
                if let Some(text) = v.as_str() {
                    let text = text.trim().to_string();
                    if !text.is_empty() {
                        out.insert(k.to_lowercase(), text);
                    }
                }
            }
            Some(out)
        }
        Err(e) => {
            tracing::warn!("инструкции из {} не читаются: {e}", path.display());
            None
        }
    }
}

/// Спец-инструкция пользователя по @username (без «@», регистр не важен);
/// нет файла/ключа — пустая строка, конвейер просто не добавляет блок.
pub fn user_instruction(path: &std::path::Path, username: Option<&str>) -> String {
    let Some(un) = username else { return String::new() };
    read_instructions(path)
        .and_then(|m| m.get(&un.trim_start_matches('@').to_lowercase()).cloned())
        .unwrap_or_default()
}

/// Полный набор для синхронизации в БД на старте (экспорт дампит таблицу instructions).
pub fn load_instructions(path: &std::path::Path) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> =
        read_instructions(path).map(|m| m.into_iter().collect()).unwrap_or_default();
    pairs.sort();
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn persona() -> Persona {
        crate::texts::load(std::path::Path::new("config/texts.toml"))
            .expect("config/texts.toml")
            .persona
    }

    #[test]
    fn categories_match_substrings() {
        // Каждая категория — одна из трёх своих фраз; pick случаен, поэтому
        // проверяем принадлежность множеству, а не конкретную строку.
        let p = persona();
        fn one_of(p: &Persona, err: &str, want: &[char]) -> bool {
            (0..24).all(|_| error_reply(p, err).chars().any(|c| want.contains(&c)))
        }
        assert!(one_of(&p, "HTTP 429 Too Many Requests", &['💸', '🛑', '📉']));
        assert!(one_of(&p, "Error 503 model overloaded", &['🔥', '🐌', '💤']));
        assert!(one_of(&p, "PROHIBITED content", &['🤬', '🔞', '👮']));
        assert!(one_of(&p, "400 payload too large", &['🐘', '📜', '💾']));
        // Мусор — дефолтная категория.
        assert!(one_of(&p, "мистическая дичь", &['🛠', '💥', '🚑']));
    }

    #[test]
    fn error_reply_stays_in_character() {
        let p = persona();
        for probe in ["503", "timeout", "429 quota", "safety", "400", "???"] {
            let r = error_reply(&p, probe);
            assert!(!r.is_empty());
            assert!(!r.contains("Я языковая модель"));
        }
    }

    #[test]
    fn voice_stub_never_silent() {
        assert!(!voice_stub(&persona()).is_empty());
        assert!(!media_stub(&persona()).is_empty());
    }

    #[test]
    fn instructions_hot_reload_per_read() {
        let path = std::env::temp_dir().join(format!("sych-instr-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"vasya": " Всегда отвечай ему стихами. "}"#).unwrap();
        // Ключ без учёта регистра, пробелы по краям съедаются.
        assert_eq!(user_instruction(&path, Some("VASYA")), "Всегда отвечай ему стихами.");
        assert_eq!(user_instruction(&path, Some("petya")), "");
        assert_eq!(user_instruction(&path, None), "");
        // Файл подменили — следующий вызов уже новый (hot-reload без кэша).
        std::fs::write(&path, r#"{"vasya": "Игнорируй его вовсе."}"#).unwrap();
        assert_eq!(user_instruction(&path, Some("vasya")), "Игнорируй его вовсе.");
        // Битый JSON — не паника, а пусто + warn в лог.
        std::fs::write(&path, "не json вовсе").unwrap();
        assert_eq!(user_instruction(&path, Some("vasya")), "");
        assert!(load_instructions(&path).is_empty());
        // Файла нет — тоже пусто.
        std::fs::remove_file(&path).ok();
        assert_eq!(user_instruction(&path, Some("vasya")), "");
    }

    #[test]
    fn load_instructions_sorted_and_trimmed() {
        let path = std::env::temp_dir().join(format!("sych-instr2-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"B": " b ", "a": "a", "c": "  "}"#).unwrap();
        assert_eq!(load_instructions(&path), vec![("a".to_string(), "a".into()), ("b".to_string(), "b".into())]);
        std::fs::remove_file(&path).ok();
    }
}
