//! Все статические тексты бота — в `config/texts.toml` (файл конфигурации текстов,
//! явный заказ пользователя; запись §3.30 в реестре отклонений). Код ходит сюда
//! через [`Texts`] и single-pass [`render`]; глобальных static нет — тексты
//! передаются явно (DI) оттуда, где они нужны.
//!
//! Побайтовая идентичность переноса защищена golden-набором
//! (`tests/texts_golden.rs`): каждый шаблон с фиксированными параметрами обязан
//! рендериться ровно как дореволюционные константы кода (эталонные литералы
//! выпилены из них; для SYSTEM/main_chat — ещё и хэш).
//!
//! Загрузка: на старте файла нет/он битый — fail-fast (как прочие конфиг-ошибки,
//! §10). В рантайме файл перечитывается по fingerprint (mtime+размер); битый
//! hot-edit — warn и работа на последней хорошей копии: ответы не роняем.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::Deserialize;

/// Корень текстов: секции по доменам, поля = ключи TOML (snake_case).
/// Неизвестный ключ — ошибка (опечатка в текстовом файле обязана быть видна).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Texts {
    pub prompt: Prompt,
    pub persona: Persona,
    pub chat: Chat,
    pub skills: Skills,
}

/// LLM-промпты и their окрестности (бывший `llm::prompts` + роли-фрагменты).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prompt {
    /// A.1 — системная роль.
    pub system: String,
    /// A.2 — шаблон на каждый ответ.
    pub main_chat: String,
    pub mode_answer: String,
    pub mode_spont: String,
    /// Обёртка «пользователь ответил на …».
    pub reply_context: String,
    pub should_answer: String,
    pub search_gate: String,
    pub search_header: String,
    pub search_row: String,
    pub search_footer: String,
    /// M5: шляпка блока живых данных (погода/курсы) — строки те же, search_row.
    pub live_header: String,
    /// M5: шляпка блока выжимок прочитанных страниц (читалка).
    pub reader_header: String,
    /// M5: промпт роли «читатель» — fact-выжимка из текстов страниц.
    pub reader: String,
    pub links_prefix: String,
    pub links_sep: String,
    pub link_tpl: String,
    pub dossier_tpl: String,
    pub dossier_no_facts: String,
    pub status_enemy: String,
    pub status_cold: String,
    pub status_bro: String,
    pub reflex: String,
    pub archive: String,
    pub profile_description: String,
    pub reaction: String,
    pub flavor: String,
    pub parse_reminder: String,
    pub no_context: String,
    pub json_suffix: String,
    pub warmup_ping: String,
    /// Заглушка пустого knownInfo в A.4.
    pub known_empty: String,
    /// Блок персональных спец-инструкций в сборке промпта.
    pub spec_instruction: String,
}

/// Персона: in-character отмазки и заглушки (былый `persona.rs`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Persona {
    pub excuse_safety: Vec<String>,
    pub excuse_overload: Vec<String>,
    pub excuse_quota: Vec<String>,
    pub excuse_large: Vec<String>,
    pub excuse_default: Vec<String>,
    pub voice_stub: Vec<String>,
    pub media_stub: Vec<String>,
}

/// Ответы/реплики конвейера и подсистем (pipeline, reminders, stats, media, security).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chat {
    pub sticker_suffix: String,
    pub coin_heads: String,
    pub coin_tails: String,
    pub coin_task: String,
    pub number_task: String,
    pub who_empty: String,
    pub who_task: String,
    pub admin_empty: String,
    pub admin_fell: String,
    pub reaction_ctx: String,
    pub doc_prefix: String,
    pub doc_cut: String,
    pub version_line: String,
    pub restart_reloading: String,
    pub restart_no_systemd: String,
    pub restart_empty: String,
    pub restart_spawn: String,
    pub restart_nostart: String,
    pub restart_refused: String,
    pub mute_on: String,
    pub mute_off: String,
    pub reset_done: String,
    pub help_guide: String,
    pub media_too_big: String,
    pub media_bad_format: String,
    pub media_unreadable: String,
    // --- Исходящее медиа (контракт ATTACH): отказные и провал доставки ---
    /// Медиа не ушло в Telegram (даже повтор документом).
    pub media_send_failed: String,
    /// Путь вне allowlist-корней или файла нет ({name}).
    pub media_denied_path: String,
    /// Файл не влез в размерный лимит ({name}, {limit}).
    pub media_too_large: String,
    /// Содержимое не совпало с типом или тип не опознан ({name}).
    pub media_bad_type: String,
    /// Больше четырёх аттачей на ответ — лишние отброшены.
    pub media_too_many: String,
    /// Отказанный файл сохранён в inbox и его обработает навык ({note},{path}).
    pub media_saved_for_skills: String,
    pub reminder_essence: String,
    pub reminder_confirm: String,
    pub reminder_deliver: String,
    /// M5: «погода без города и без SYCH_DEFAULT_CITY» — встречный вопрос.
    pub live_ask_city: String,
    pub stats_empty: String,
    pub stats_header: String,
    pub stats_row: String,
    pub stats_fail: String,
    pub stats_tokens: String,
    pub stats_total: String,
    pub goodbye_admin_left: String,
    pub goodbyes: Vec<String>,
    pub dm_refusal: String,
    pub dm_sender: String,
    pub dm_no_username: String,
    pub dm_file: String,
    pub dm_text: String,
    pub dm_report: String,
    pub alert_new: String,
    pub alert_wrote: String,
    pub alert_added: String,
    pub alert_activated: String,
}

/// Тексты подсистемы «Навыки» (бывший `skills.rs`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Skills {
    /// Шапка блока «=== НАВЫКИ ===» с правилом молчания.
    pub block_header: String,
    pub index_header: String,
    pub exec_header: String,
    pub exec_bash: String,
    pub exec_timeout: String,
    pub exec_exit: String,
    pub exec_none: String,
    pub exec_stderr: String,
    /// Строка в exec-секции: сколько файлов из stdout навыка будут приложены
    /// к ответу этого хода (контракт ATTACH).
    pub exec_attach_note: String,
    /// Строка в skills-блоке: путь сохранённого входящего файла (SYCH_INBOX_FILE).
    pub inbox_note: String,
    pub refs_header: String,
    pub tree_empty: String,
    pub tree_header: String,
    pub tree_admin_mark: String,
    pub denied: String,
    pub created_card: String,
    pub deleted_card: String,
    pub failed_line: String,
    /// Причина отказа «exec-навык из чата» (вставляется в failed_line).
    pub exec_deny_reason: String,
    /// Спека автора в промпте роли skills_author.
    pub author_spec: String,
    pub author_meta: String,
    pub author_names: String,
    pub author_no_names: String,
}

/// Прочитать и разобрать файл текстов. Ошибки — по-русски, как у прочих конфигов.
pub fn load(path: &Path) -> anyhow::Result<Texts> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("тексты {}: файл не читается: {e}", path.display()))?;
    toml::from_str::<Texts>(&raw)
        .map_err(|e| anyhow::anyhow!("тексты {}: файл не разбирается: {e}", path.display()))
}

/// Отпечаток файла (размер + mtime): изменился — перечитывать.
fn fingerprint(path: &Path) -> Option<String> {
    let md = std::fs::metadata(path).ok()?;
    let mt = md.modified().ok().map(|t| {
        t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    })?;
    Some(format!("{}:{mt}", md.len()))
}

/// Кэш текстов с hot-reload: [`TextCache::get`] сверяет fingerprint и перечитывает
/// файл при изменении; битая правка — warn, продолжаем на последней хорошей копии.
/// Хранение — `Mutex<Arc<Texts>>` (писателей нет, арка клонируется на чтение).
#[derive(Debug)]
pub struct TextCache {
    path: std::path::PathBuf,
    cur: Mutex<Arc<Texts>>,
    fp: Mutex<Option<String>>,
}

impl TextCache {
    /// Загрузить с диска (стартовый путь: ошибка — наружу, fail-fast).
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            cur: Mutex::new(Arc::new(load(path)?)),
            fp: Mutex::new(fingerprint(path)),
        })
    }

    /// Актуальные тексты; перечитывает при изменении файла. Файл пропал/испортился
    /// после старта — warn и старая копия (ответы не роняем).
    pub fn get(&self) -> Arc<Texts> {
        let path = self.path.as_path();
        let fp = fingerprint(path);
        let same = self.fp.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == fp.as_deref();
        if !same {
            match load(path) {
                Ok(t) => {
                    tracing::info!("тексты: перечитан {}", path.display());
                    *self.cur.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(t);
                    *self.fp.lock().unwrap_or_else(|e| e.into_inner()) = fp;
                }
                Err(e) => tracing::warn!("{e:#} — работаю на прошлой версии текстов"),
            }
        }
        self.cur.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Подставить плейсхолдеры `{key}` за ОДИН проход: вставленные значения не
/// сканируются повторно (пользовательский текст не может подменить шаблон),
/// нераспознанные `{...}` (JSON-примеры в промптах) пишутся как стоят.
pub fn render(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{'
            && let Some(rel) = bytes[i + 1..].iter().position(|&b| b == b'}')
        {
            let key = &template[i + 1..i + 1 + rel];
            if is_ident(key) {
                match args.iter().find(|(k, _)| *k == key) {
                    Some((_, v)) => out.push_str(v),
                    None => out.push_str(&template[i..=i + rel + 1]),
                }
                i += rel + 2;
                continue;
            }
        }
        let end = next_char_boundary(template, i);
        out.push_str(&template[i..end]);
        i = end;
    }
    out
}

/// Имя плейсхолдера: строчные буквы/цифры/подчёркивание (ASCII).
fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn next_char_boundary(s: &str, i: usize) -> usize {
    let mut j = i + 1;
    while j < s.len() && !s.is_char_boundary(j) {
        j += 1;
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Живой файл репо обязан парситься и кормить golden-тесты.
    #[test]
    fn repo_texts_parse_and_are_rich() {
        let t = load(Path::new("config/texts.toml")).expect("config/texts.toml обязан разбираться");
        assert!(t.prompt.system.starts_with("Ты — Сыч"));
        assert!(t.chat.help_guide.contains("Вот тебе гайд"));
        assert_eq!(t.persona.excuse_safety.len(), 3);
        assert_eq!(t.chat.goodbyes.len(), 5);
    }

    /// Полный минимальный документ (все поля) — для тестов битости/секций.
    fn mini_full() -> String {
        let mut s = String::new();
        for (sec, keys) in SECTIONS {
            s.push_str(&format!("[{sec}]\n"));
            for k in *keys {
                let arr = k.starts_with("excuse") || *k == "voice_stub" || *k == "media_stub" || *k == "goodbyes";
                s.push_str(&format!("{k} = {}\n", if arr { "[\"х\"]" } else { "\"х\"" }));
            }
        }
        s
    }

    const SECTIONS: &[(&str, &[&str])] = &[
        ("prompt", &[
            "system", "main_chat", "mode_answer", "mode_spont", "reply_context", "should_answer",
            "search_gate", "search_header", "search_row", "search_footer", "links_prefix", "links_sep",
            "live_header", "reader_header", "reader",
            "link_tpl", "dossier_tpl", "dossier_no_facts", "status_enemy", "status_cold", "status_bro",
            "reflex", "archive", "profile_description", "reaction", "flavor", "parse_reminder",
            "no_context", "json_suffix", "warmup_ping", "known_empty", "spec_instruction"]),
        ("persona", &[
            "excuse_safety", "excuse_overload", "excuse_quota", "excuse_large", "excuse_default",
            "voice_stub", "media_stub"]),
        ("chat", &[
            "sticker_suffix", "coin_heads", "coin_tails", "coin_task", "number_task", "who_empty",
            "who_task", "admin_empty", "admin_fell", "reaction_ctx", "doc_prefix", "doc_cut",
            "version_line", "restart_reloading", "restart_no_systemd", "restart_empty", "restart_spawn",
            "restart_nostart", "restart_refused", "mute_on", "mute_off", "reset_done", "help_guide",
            "media_too_big", "media_bad_format", "media_unreadable", "media_send_failed",
            "media_denied_path", "media_too_large", "media_bad_type", "media_too_many",
            "media_saved_for_skills", "reminder_essence",
            "reminder_confirm", "reminder_deliver", "live_ask_city", "stats_empty", "stats_header", "stats_row",
            "stats_fail", "stats_tokens", "stats_total", "goodbye_admin_left", "goodbyes",
            "dm_refusal",
            "dm_sender", "dm_no_username", "dm_file", "dm_text", "dm_report", "alert_new",
            "alert_wrote", "alert_added", "alert_activated"]),
        ("skills", &[
            "block_header", "index_header", "exec_header", "exec_bash", "exec_timeout", "exec_exit",
            "exec_none", "exec_stderr", "exec_attach_note", "inbox_note",
            "refs_header", "tree_empty", "tree_header", "tree_admin_mark",
            "denied", "created_card", "deleted_card", "failed_line", "exec_deny_reason",
            "author_spec", "author_meta", "author_names", "author_no_names"]),
    ];

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("sych-texts-{}-{name}", std::process::id()))
    }

    #[test]
    fn parse_ok_missing_and_unknown() {
        let p = temp("parse");
        std::fs::write(&p, mini_full()).unwrap();
        let t = load(&p).expect("полный мини-документ обязан парситься");
        assert_eq!(t.prompt.system, "х");
        // Нет секций — внятная ошибка с именем первой недостающей секции.
        std::fs::write(&p, "").unwrap();
        let e = load(&p).unwrap_err().to_string();
        assert!(e.contains("prompt"), "{e}");
        // Неизвестный ключ — тоже ошибка (опечатка видна сразу).
        let mut s = mini_full();
        s.push_str("\nлишний = 1\n");
        let e = load(&p).unwrap_err().to_string();
        assert!(e.contains("лишний") || e.contains("не разбирается"), "{e}");
        // Битый TOML — не паника.
        std::fs::write(&p, "[[[урок").unwrap();
        assert!(load(&p).unwrap_err().to_string().contains("не разбирается"));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn hot_reload_keeps_last_good() {
        let p = temp("reload");
        std::fs::write(&p, mini_full()).unwrap();
        let cache = TextCache::load(&p).unwrap();
        let first = cache.get();
        assert_eq!(first.chat.mute_on, "х");
        // Битая правка на лету — warn и прошлая версия.
        std::fs::write(&p, "[prompt\nбитый").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let same = cache.get();
        assert!(Arc::ptr_eq(&first, &same), "битый hot-edit обязан оставить прошлую копию");
        // Исправили (другое значение) — следующий get уже новый.
        std::fs::write(&p, mini_full().replace("mute_on = \"х\"", "mute_on = \"длиннее\"").as_bytes()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(cache.get().chat.mute_on, "длиннее");
        // Файл пропал — тоже прошлая копия, не паника.
        std::fs::remove_file(&p).ok();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(cache.get().chat.mute_on, "длиннее");
    }

    #[test]
    fn render_single_pass_semantics() {
        assert_eq!(render("а {x} б", &[("x", "1")]), "а 1 б");
        // Неизвестные и «JSON-подобные» скобки сохраняются как стоят.
        assert_eq!(render("{{ \"a\": 1 }} {нет-такого}", &[("x", "1")]), "{{ \"a\": 1 }} {нет-такого}");
        // Вставленное значение не сканируется повторно: пользователь не подменит шаблон.
        assert_eq!(render("{a} {b}", &[("a", "{b}"), ("b", "X")]), "{b} X");
        // Один и тот же плейсхолдер встречается несколько раз.
        assert_eq!(render("{r} и {r}", &[("r", "раз")]), "раз и раз");
        // Кириллица и emoji вокруг скобок не ломают проход.
        assert_eq!(render("🦉 «{name}»!", &[("name", "Сыч")]), "🦉 «Сыч»!");
    }
}
