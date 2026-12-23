//! Конфигурация: `.env` через dotenvy, валидация стартового комплекта (архитектура §10).
//! Fail-fast: отсутствующие обязательные переменные или битые значения — ошибка старта.

use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Context, bail};
use chrono_tz::Tz;

/// Дефолтная таблица IPv4-пинов (архитектура §2.4): у api.telegram.org DNS отдаёт
/// только AAAA, IPv6-маршрута на хосте нет — без пина запросы весят.
pub const DEFAULT_IP_PINS: &str = "api.telegram.org=149.154.167.220;ru.wikipedia.org=185.15.59.224";

/// База DDG для навыка «net-find» (страница за vqd-токеном + картинки i.js).
pub const DEFAULT_FIND_DDG_BASE: &str = "https://duckduckgo.com";

/// База MediaWiki-API Викисклада — каталожный фолбэк навыка «net-find».
pub const DEFAULT_FIND_BASE: &str = "https://commons.wikimedia.org/w/api.php";

/// Цепочка безключевых источников навыка «net-find» (ROTATION, замер
/// 23.12.2026): DDG (антибот 202 — пускай будет, но не вечно первым),
/// Openverse (анонимный JSON 200), Bing (скрейп murl), Викисклад — всегда
/// последний гарант. Разделители — пробелы/запятые; неизвестные имена навык
/// тихо пропускает; qwant/ecosia при замере дали 403 — в цепочку не брать.
pub const DEFAULT_FIND_SOURCES: &str = "ddg openverse bing commons";

/// Уровень `reasoning_effort` для LLM-вызовов (протокол §1b/В.3: "none" обнуляет reasoning).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    None,
    Low,
    Medium,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::None => "none",
            Effort::Low => "low",
            Effort::Medium => "medium",
        }
    }
}

impl FromStr for Effort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Effort::None),
            "low" => Ok(Effort::Low),
            "medium" => Ok(Effort::Medium),
            other => Err(format!("ожидался none|low|medium, получено «{other}»")),
        }
    }
}

/// Отношение к `response_format: {"type":"json_object"}` у шлюза (§6.4).
/// `Auto` — стартуем с ним и отключаемся при первом же «Unsupported
/// response_format» (наш LiteLLM живьём 18.12.2026); `Off` — сразу без него;
/// `Force` — не отключаться никогда (для эндпоинтов, где JSON-режим обязателен).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonMode {
    Auto,
    Off,
    Force,
}

impl FromStr for JsonMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(JsonMode::Auto),
            "off" | "no" => Ok(JsonMode::Off),
            "force" | "on" | "yes" => Ok(JsonMode::Force),
            other => Err(format!("ожидался auto|off|force, получено «{other}»")),
        }
    }
}

/// Итоговый конфиг процесса. Обязательные поля — как таблица §10.
#[derive(Debug, Clone)]
pub struct Config {
    pub telegram_token: String,
    pub openai_base_url: String,
    /// Пул ключей: OPENAI_API_KEY + OPENAI_API_KEY_2..N (round-robin при 429).
    pub openai_api_keys: Vec<String>,
    pub llm_model: String,
    /// Опционален: без него админ-фичи (security, /restart, алерты) выключены — warn в лог.
    pub admin_user_id: Option<i64>,
    /// Одна TZ на всё: время в промпты, «завтра» в parseReminder, сутки в llm_calls.day.
    pub tz: Tz,
    /// SYCH_IP_PINS — «host=ip[,ip][;…]»; пустая строка означает «без пинов».
    pub ip_pins: String,
    pub db_path: PathBuf,
    pub effort_answer: Effort,
    /// Knob для батча «Архивариус» (§6.3: консолидация фактов — effort low).
    pub effort_archive: Effort,
    /// Поддержка `response_format: json_object` шлюзом (см. enum JsonMode).
    pub llm_json_mode: JsonMode,
    /// Вероятность добровольного вмешательства в разговор (карта §1.3, 1%).
    pub p_prob: f64,
    /// Вероятность эмодзи-реакции (7%, порт джокера logic.js:480).
    pub p_react: f64,
    /// Размер ленты чата, которую храним и читаем из messages (ring-30 у Сыча).
    pub context_size: usize,
    /// Порог батча «Архивариуса» (20 сообщений).
    pub buffer_size: usize,
    /// Лимит скачивания медиа через getFile (20 МБ — потолок Telegram).
    pub max_media_mb: u32,
    /// Allowlist доменов для картинок по URL (SSRF-политика §13.10); пусто = все,
    /// но приватные адреса запрещены всегда.
    pub search_domains_allow: String,
    // ---- M5: живые данные и читалка (docs/06) ----
    /// Lane живых данных включена (погода/курсы без LLM-гейта).
    pub live_enabled: bool,
    /// Читалка включена (скачивание страниц + выжимка ролью «читатель»).
    pub reader_enabled: bool,
    /// Город по умолчанию для «погода» без города (пусто — переспросим).
    pub default_city: String,
    /// Сколько верхних результатов читалка успевает прочесть на один ответ.
    pub read_max_pages: usize,
    /// Потолок скачиваемого HTML одной страницы, байт.
    pub read_max_bytes: u64,
    /// Таймаут одной страницы/одного API-вызова, сек.
    pub read_timeout_s: u64,
    /// Потолок извлечённого текста одной страницы, знаков.
    pub read_max_chars: usize,
    /// База геокодера Open-Meteo (без ключа).
    pub geocode_base: String,
    /// База прогнозов Open-Meteo (без ключа).
    pub meteo_base: String,
    /// Фид курсов ЦБ РФ (XML, windows-1251 — парсим только ASCII-поля).
    pub cbr_url: String,
    /// База DDG html-выдачи; отдельный knob, чтобы приёмка §12.1 могла подменить
    /// её на битый URL и проверить фолбэк Wikipedia (и тесты гоняют на заглушке).
    pub search_ddg_base: String,
    /// База ru.wikipedia.org для REST-summary фолбэка (§7.2).
    pub search_wiki_base: String,
    // ---- Навык «net-find» (поиск картинки/файла в интернете, docs/06 §6.8) ----
    /// База DDG для навыка net-find: страница за vqd-токеном (`GET <base>/?q=`)
    /// и картинки (`GET <base>/i.js`); пусто — навык пропускает DDG-ветку.
    pub find_ddg_base: String,
    /// База MediaWiki-API Викисклада — каталожная ветка навыка net-find
    /// (generator=search + imageinfo), финальный гарант цепочки источников.
    pub find_base: String,
    /// Порядок источников цепочки net-find (ROTATION с раскачкой старта):
    /// список имён ddg/openverse/bing/commons через пробел/запятую;
    /// неизвестные имена навык тихо пропускает, Викисклад остаётся гарантом
    /// даже вычеркнутым. Тесты подставляют короткий список, чтобы офлайн-
    /// контур не дёргал боевые базы Openverse/Bing.
    pub find_sources: String,
    /// Тестовая заглушка цепочки: непустой URL перетягивает все базы
    /// net-find на одну локальную точку; в бою пусто (лишних knobs под
    /// каждый источник не заводим — замер 23.12.2026).
    pub find_stub: String,
    /// Рефлекс делать на каждом N-м ответе (защита бюджета, риск §13.8); 1 = каждый.
    pub reflex_every: u64,
    /// Имя systemd-юнита для /restart (M3); вне systemd команда честно отказывает.
    pub systemd_unit: String,
    /// Команда рестарта целиком; пусто = `systemctl restart <unit>.service`.
    /// Нужна, когда юнит пользовательский: `systemctl --user restart sych-rs`.
    pub restart_cmd: String,
    /// Файл персональных спец-инструкций (порт instructions.json): читается на
    /// каждый ответ — hot-reload «бесплатно», как fs.readFileSync у Сыча.
    pub instructions_path: PathBuf,
    /// Каталог подсистемы «Навыки» (спека skills): относительный от cwd или
    /// абсолютный. Нет каталога — пустой набор + warn, бот не падает.
    pub skills_path: PathBuf,
    /// Глобальный выключатель bash в навыках (exec-расширение): false —
    /// bash-fence блоки не исполняются никогда (warn разово), навык отдаётся без блока.
    pub skill_exec: bool,
    /// Таймаут одного bash-блока навыка, секунды; по нему убивается процесс.
    pub skill_exec_timeout: u64,
    /// Файл статических текстов/промптов (тексты вынесены из кода — заказ
    /// пользователя, §3.30). Относительный от cwd или абсолютный. На старте
    /// отсутствует/битый — fail-fast; в рантайме hot-reload по mtime+размеру.
    pub texts_path: PathBuf,
    // ---- Исходящее медиа (контракт ATTACH, lead brief media-out) ----
    /// Глобальный выключатель исходящего медиа: false — маркеры [[ATTACH:]]
    /// вырезаются, но ничего не отправляется.
    pub media_out: bool,
    /// Лимит размера не-фото исходящего медиа, МБ. Потолок 50 МБ — верх Bot API.
    pub media_out_max_mb: u32,
    /// Доп. allowlist-корни исходящего медиа через `;` (сверх skills-каталога,
    /// `data/inbox` и `data/media-out`).
    pub media_out_dirs: String,
    /// TTL временных файлов media-out/inbox, часы; чистка на старте и почасово.
    pub media_tmp_ttl_hours: u64,
}

fn get_str(name: &str) -> anyhow::Result<String> {
    let v = std::env::var(name).unwrap_or_default();
    let v = v.trim().to_string();
    if v.is_empty() {
        bail!("переменная {name} обязательна и не может быть пустой (см. .env.example)");
    }
    Ok(v)
}

fn get_opt_str(name: &str, default: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => default.to_string(),
    }
}

fn get_parsed<T: FromStr>(name: &str, default: T, what: &str) -> anyhow::Result<T>
where
    T::Err: std::fmt::Display,
{
    let raw = get_opt_str(name, "");
    if raw.is_empty() {
        return Ok(default);
    }
    raw.parse::<T>()
        .map_err(|e| anyhow::anyhow!("{name}: некорректное значение «{raw}» ({what}): {e}"))
}

/// Bool-knob: true/false (плюс 1/0, yes/no, on/off). Битое значение — ошибка
/// старта (fail-fast §10), как у остальных парсиков.
fn get_bool(name: &str, default: bool) -> anyhow::Result<bool> {
    let raw = get_opt_str(name, "");
    match raw.to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => bail!("переменная {name} ожидает true/false, получено «{other}»"),
    }
}

impl Config {
    /// Читает окружение (dotenv уже выполнен в main) и валидирует его до старта поллинга.
    pub fn from_env() -> anyhow::Result<Self> {
        let base_url = get_str("OPENAI_BASE_URL")?;
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            bail!("OPENAI_BASE_URL должен начинаться с http(s)://, получено «{base_url}»");
        }

        // Пул ключей: пока идут OPENAI_API_KEY_2, _3… — собираем (порт идеи config.js:5-13).
        let mut keys = vec![get_str("OPENAI_API_KEY")?];
        let mut i = 2;
        while let Ok(k) = std::env::var(format!("OPENAI_API_KEY_{i}")) {
            let k = k.trim().to_string();
            if k.is_empty() {
                break;
            }
            keys.push(k);
            i += 1;
        }

        let tz = match std::env::var("SYCH_TZ") {
            Ok(v) if !v.trim().is_empty() => Tz::from_str(v.trim())
                .map_err(|e| anyhow::anyhow!("SYCH_TZ: неизвестная зона «{v}»: {e}"))?,
            _ => chrono_tz::Europe::Moscow,
        };

        let p_prob = get_parsed("SYCH_P_PROB", 0.01, "0..1")?;
        let p_react = get_parsed("SYCH_P_REACT", 0.07, "0..1")?;
        if !(0.0..=1.0).contains(&p_prob) || !(0.0..=1.0).contains(&p_react) {
            bail!("SYCH_P_PROB и SYCH_P_REACT должны лежать в 0..=1");
        }

        let admin_user_id = match std::env::var("ADMIN_USER_ID") {
            Ok(v) if !v.trim().is_empty() => Some(v.trim().parse::<i64>().with_context(
                || "ADMIN_USER_ID должен быть числом (Telegram user id)",
            )?),
            _ => None,
        };

        Ok(Self {
            telegram_token: get_str("TELEGRAM_BOT_TOKEN")?,
            openai_base_url: base_url.trim_end_matches('/').to_string(),
            openai_api_keys: keys,
            llm_model: get_str("LLM_MODEL")?,
            admin_user_id,
            tz,
            ip_pins: get_opt_str("SYCH_IP_PINS", DEFAULT_IP_PINS),
            db_path: PathBuf::from(get_opt_str("SYCH_DB_PATH", "data/sych.db")),
            effort_answer: get_parsed("SYCH_EFFORT_ANSWER", Effort::None, "none|low|medium")?,
            effort_archive: get_parsed("SYCH_EFFORT_ARCHIVE", Effort::Low, "none|low|medium")?,
            llm_json_mode: get_parsed("SYCH_LLM_JSON_MODE", JsonMode::Auto, "auto|off|force")?,
            p_prob,
            p_react,
            context_size: get_parsed("SYCH_CONTEXT_SIZE", 30usize, ">0")?,
            buffer_size: get_parsed("SYCH_BUFFER_SIZE", 20usize, ">0")?,
            max_media_mb: get_parsed("SYCH_MAX_MEDIA_MB", 20u32, ">0")?,
            search_domains_allow: get_opt_str("SYCH_SEARCH_DOMAINS_ALLOW", ""),
            live_enabled: get_opt_str("SYCH_LIVE_DATA", "1") != "0",
            reader_enabled: get_opt_str("SYCH_READER", "1") != "0",
            default_city: get_opt_str("SYCH_DEFAULT_CITY", "Москва"),
            read_max_pages: get_parsed("SYCH_READER_MAX_PAGES", 3, "число")?,
            read_max_bytes: get_parsed("SYCH_READER_MAX_BYTES", 600_000, "число")?,
            read_timeout_s: get_parsed("SYCH_READER_TIMEOUT_S", 12, "число")?,
            read_max_chars: get_parsed("SYCH_READER_MAX_CHARS", 6_000, "число")?,
            geocode_base: get_opt_str(
                "SYCH_GEOCODE_BASE",
                "https://geocoding-api.open-meteo.com",
            ),
            meteo_base: get_opt_str("SYCH_METEO_BASE", "https://api.open-meteo.com"),
            cbr_url: get_opt_str("SYCH_CBR_URL", "https://www.cbr.ru/scripts/XML_daily.asp"),
            search_ddg_base: get_opt_str("SYCH_SEARCH_DDG_BASE", "https://html.duckduckgo.com/html")
                .trim_end_matches('/')
                .to_string(),
            search_wiki_base: get_opt_str("SYCH_SEARCH_WIKI_BASE", "https://ru.wikipedia.org")
                .trim_end_matches('/')
                .to_string(),
            // net-find: цепочка ROTATION безключевых источников; базы и список
            // переопределяются на локальную заглушку в интеграционных тестах
            // (SYCH_FIND_STUB перетягивает все базы, find_sources сужает цепочку).
            find_ddg_base: get_opt_str("SYCH_DDG_BASE", DEFAULT_FIND_DDG_BASE)
                .trim_end_matches('/')
                .to_string(),
            find_base: get_opt_str("SYCH_FIND_BASE", DEFAULT_FIND_BASE),
            find_sources: get_opt_str("SYCH_FIND_SOURCES", DEFAULT_FIND_SOURCES),
            find_stub: get_opt_str("SYCH_FIND_STUB", ""),
            reflex_every: get_parsed("SYCH_REFLEX_EVERY", 1u64, ">=1")?.max(1),
            systemd_unit: get_opt_str("SYCH_SYSTEMD_UNIT", "sych-rs"),
            restart_cmd: get_opt_str("SYCH_RESTART_CMD", ""),
            instructions_path: PathBuf::from(get_opt_str("SYCH_INSTRUCTIONS_PATH", "data/instructions.json")),
            skills_path: PathBuf::from(get_opt_str("SYCH_SKILLS_PATH", "skills/")),
            skill_exec: get_bool("SYCH_SKILL_EXEC", true)?,
            skill_exec_timeout: get_parsed("SYCH_SKILL_EXEC_TIMEOUT", 10u64, ">0")?.max(1),
            texts_path: PathBuf::from(get_opt_str("SYCH_TEXTS_PATH", "config/texts.toml")),
            media_out: get_bool("SYCH_MEDIA_OUT", true)?,
            // 50 МБ — потолок загрузки Bot API; выше knob'а всё равно не пустят.
            media_out_max_mb: get_parsed("SYCH_MEDIA_OUT_MAX_MB", 50u32, "1..=50")?.clamp(1, 50),
            media_out_dirs: get_opt_str("SYCH_MEDIA_OUT_DIRS", ""),
            media_tmp_ttl_hours: get_parsed("SYCH_MEDIA_TMP_TTL_HOURS", 24u64, ">0")?.max(1),
        })
    }

    /// Рефлекс делать на этом ответе? n — номер ответа (0 = первый).
    pub fn reflex_due(&self, n: u64) -> bool {
        (n + 1).is_multiple_of(self.reflex_every)
    }

    /// Конфиг для тестов: env не читаем (Edition 2024 — `set_var` опасен),
    /// сети не трогаем, пути — временные. Поля-заглушки помечены явно.
    #[cfg(test)]
    pub fn test_value(db_path: std::path::PathBuf) -> Config {
        Config {
            telegram_token: "1:x".into(),
            openai_base_url: "http://127.0.0.1:1".into(),
            openai_api_keys: vec!["ключ-для-тестов".into()],
            llm_model: "m".into(),
            admin_user_id: None,
            tz: chrono_tz::Europe::Moscow,
            ip_pins: String::new(),
            db_path,
            effort_answer: Effort::None,
            effort_archive: Effort::Low,
            llm_json_mode: JsonMode::Auto,
            p_prob: 0.0,
            p_react: 0.0,
            context_size: 30,
            buffer_size: 20,
            max_media_mb: 20,
            search_domains_allow: String::new(),
            live_enabled: true,
            reader_enabled: true,
            default_city: "Тестоградск".into(),
            read_max_pages: 3,
            read_max_bytes: 600_000,
            read_timeout_s: 12,
            read_max_chars: 6_000,
            geocode_base: "https://geocoding-api.open-meteo.com".into(),
            meteo_base: "https://api.open-meteo.com".into(),
            cbr_url: "https://www.cbr.ru/scripts/XML_daily.asp".into(),
            search_ddg_base: "https://html.duckduckgo.com/html".into(),
            search_wiki_base: "https://ru.wikipedia.org".into(),
            // Дефолты net-find — боевые базы: интеграционные тесты net-find
            // подставляют локальные заглушки явно, остальные их не дёргают.
            find_ddg_base: DEFAULT_FIND_DDG_BASE.into(),
            find_base: DEFAULT_FIND_BASE.into(),
            find_sources: DEFAULT_FIND_SOURCES.into(),
            find_stub: String::new(),
            reflex_every: 1,
            systemd_unit: "sych-rs-test".into(),
            restart_cmd: String::new(),
            instructions_path: std::env::temp_dir().join("sych-test-instructions.json"),
            // Заведомо несуществующий каталог: тесты skills используют свои fixture.
            skills_path: std::env::temp_dir().join("sych-test-skills-absent"),
            // Тесты по умолчанию не запускают процессы; exec-тесты включают явно.
            skill_exec: false,
            skill_exec_timeout: 10,
            // Тексты — боевой файл репо (cargo test идёт из корня крейта);
            // сценарии hot-edit подставляют свой временный путь явно.
            texts_path: PathBuf::from("config/texts.toml"),
            media_out: true,
            media_out_max_mb: 50,
            media_out_dirs: String::new(),
            media_tmp_ttl_hours: 24,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_parses_known_values() {
        // env трогать в тестах нельзя (Edition 2024) — конфиг собирают через
        // Config::test_value, а parse-логику смотрим здесь.
        assert_eq!("none".parse::<Effort>().unwrap().as_str(), "none");
        assert_eq!("LOW".parse::<Effort>().unwrap().as_str(), "low");
        assert_eq!(" medium ".parse::<Effort>().unwrap().as_str(), "medium");
        assert!("ultra".parse::<Effort>().is_err());
    }

    #[test]
    fn reflex_knob_cuts_frequency() {
        let base = Config::test_value(std::env::temp_dir().join("sych-x.db"));
        assert!(base.reflex_due(0), "reflex_every=1 — рефлекс на каждом ответе");
        let every2 = Config {
            reflex_every: 2,
            ..base.clone()
        };
        assert!(!every2.reflex_due(0), "первый ответ пропущен");
        assert!(every2.reflex_due(1), "второй — рефлекс");
        assert!(!every2.reflex_due(2));
        assert!(every2.reflex_due(3));
    }
}
