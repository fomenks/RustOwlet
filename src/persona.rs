//! Персона: in-character отмазки об ошибках (порт `getSychErrorReply`, logic.js:12-63,
//! 5 категорий × 3 варианта — перенос 1-в-1 по карте §11.1) и заглушка войсов (§1:
//! молчание выглядит поломкой, заглушка честно сообщает границу и сохраняет характер).

use rand::Rng;

fn pick(phrases: &[&str; 3]) -> String {
    phrases[rand::rng().random_range(0..3)].to_string()
}

/// Подбор отмазки по тексту ошибки — категории и ключевые слова как у Сыча.
pub fn error_reply(err_text: &str) -> String {
    let e = err_text.to_lowercase();

    // 1. ЦЕНЗУРА (Safety / Blocked)
    if ["prohibited", "safety", "blocked", "policy"].iter().any(|k| e.contains(k)) {
        return pick(&[
            "🤬 Гугл опять включил моралиста и зацензурил мой ответ. Сказал, что мы тут слишком токсичные. Сорян.",
            "🔞 Не, ну это бан. Нейронка отказалась это генерить, говорит \"Violation of Safety Policy\". Слишком грязно даже для меня.",
            "👮‍♂️ Опа, цензура подъехала. Гугл считает, что этот контент оскорбляет чьи-то нежные чувства. Попробуй помягче спросить.",
        ]);
    }

    // 2. ПЕРЕГРУЗКА (503 / Overloaded)
    if ["503", "overloaded", "unavailable", "timeout"].iter().any(|k| e.contains(k)) {
        return pick(&[
            "🔥 Там у Гугла сервера плавятся. Говорят \"Model is overloaded\". Подожди минуту, пусть остынут.",
            "🐌 Гугл тупит страшно, 503-я ошибка. Я запрос кинул, а там тишина. Походу, китайцы опять все видеокарты заняли.",
            "💤 Чёт нейронка устала. Пишет \"Service Unavailable\". Дай ей перекур пару секунд.",
        ]);
    }

    // 3. ЛИМИТЫ (429 / Quota)
    if ["429", "quota", "exhausted", "лимит"].iter().any(|k| e.contains(k)) {
        return pick(&[
            "💸 Всё, пацаны, лимиты всё. Мы слишком много болтаем, Гугл перекрыл краник. Ждем отката квоты.",
            "🛑 Стопэ. Ошибка 429 — \"Too Many Requests\". Я слишком быстро отвечаю, меня притормозили. Ща отдышусь.",
            "📉 Квота всё. Гугл сказал «хватит болтать». Попробуй позже.",
        ]);
    }

    // 4. ТЯЖЕЛЫЙ ЗАПРОС (400 / Too Large)
    if ["400", "too large", "invalid argument"].iter().any(|k| e.contains(k)) {
        return pick(&[
            "🐘 Ты мне библиотеку Конгресса скинул? Гугл говорит, файл слишком жирный, я это не переварю.",
            "📜 Много буков. Ошибка \"Payload size limit\". Сократи басню, братан, не лезет.",
            "💾 Файл слишком жирный, не лезет в промпт. Давай что-то полегче.",
        ]);
    }

    // 5. ДЕФОЛТНАЯ ОШИБКА (зовём админа)
    pick(&[
        "🛠 Так, у меня шестеренки встали. Какая-то дичь в коде. Админ, просыпайся, тут всё сломалось!",
        "💥 Я упал. Критическая ошибка. Админ чини давай, я работать не могу.",
        "🚑 Хьюстон, у нас проблемы. Я поймал баг и не знаю, что делать. Админ, выручай.",
    ])
}

/// Заглушка для войсов/аудио до M4 (архитектура §1): фиксированный набор фраз.
pub fn voice_stub() -> String {
    pick(&[
        "🎤 Голосом не умею, напиши текстом — я ленивая сова, лишний раз уши не напрягаю.",
        "🦉 Уши у совы технические, не технические: расшифровывать войсы пока не научился. Пиши буквами.",
        "📻 Это для меня шум болот. Озвучь мысль текстом, а транскрипт мне обещают в следующей жизни.",
    ])
}

/// Заглушка для медиа-сообщений до M2: в M1 нет vision-контура, и молчание на
/// «сыч + фото» выглядело бы поломкой — отвечаем честной фразой в характере.
pub fn media_stub() -> String {
    pick(&[
        "👁 Картинки/видео пока на уме не держу — эта часть мозга в очереди на следующую прошивку. Подпиши словами.",
        "🖼 Медиа я ещё не варю, только текст. Опиши, что там, — разберёмся.",
        "📎 Файлишко вижу, а вот понять его не могу: глаза обещают в следующей версии. Напиши, что там.",
    ])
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

    #[test]
    fn categories_match_substrings() {
        // Каждая категория — одна из трёх своих фраз; pick случаен, поэтому
        // проверяем принадлежность множеству, а не конкретную строку.
        fn one_of(err: &str, want: &[char]) -> bool {
            (0..24).all(|_| error_reply(err).chars().any(|c| want.contains(&c)))
        }
        assert!(one_of("HTTP 429 Too Many Requests", &['💸', '🛑', '📉']));
        assert!(one_of("Error 503 model overloaded", &['🔥', '🐌', '💤']));
        assert!(one_of("PROHIBITED content", &['🤬', '🔞', '👮']));
        assert!(one_of("400 payload too large", &['🐘', '📜', '💾']));
        // Мусор — дефолтная категория.
        assert!(one_of("мистическая дичь", &['🛠', '💥', '🚑']));
    }

    #[test]
    fn error_reply_stays_in_character() {
        for probe in ["503", "timeout", "429 quota", "safety", "400", "???"] {
            let r = error_reply(probe);
            assert!(!r.is_empty());
            assert!(!r.contains("Я языковая модель"));
        }
    }

    #[test]
    fn voice_stub_never_silent() {
        assert!(!voice_stub().is_empty());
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
