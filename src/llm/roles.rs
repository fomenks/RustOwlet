//! Типизированные роли поверх примитива `Llm::ask` — §6.3/§6.4 архитектуры.
//! Весь LLM-мир для конвейера живёт здесь: answer / yes_no / json.

use std::sync::Arc;

use serde::de::DeserializeOwned;

use super::extract::extract_json;
use super::prompts::{self, MainChatParams};
use super::{ChatOutcome, ChatRequest, Llm, LlmError, Role};
use crate::config::{Config, Effort};
use crate::texts::Texts;

/// Ставки max_tokens по ролям (§6.3, таблица): answer 900, гейты 700, JSON 800.
const MAX_TOKENS_ANSWER: u32 = 900;
/// answer + поиск/документы: синтез фактов — effort low, 1200 (§6.3).
const MAX_TOKENS_GROUNDED: u32 = 1200;
/// answer с видео: ниже 1000 доказанно пусто (протокол §1e), ставка 1500.
const MAX_TOKENS_VIDEO: u32 = 1500;
const MAX_TOKENS_GATE: u32 = 700;
const MAX_TOKENS_JSON: u32 = 800;
/// M5: ставка роли «читатель» (docs/06, специка E).
const MAX_TOKENS_READER: u32 = 900;
/// Потолок после удвоения при finish_reason=length (§6.3).
const MAX_TOKENS_CEILING: u32 = 3000;
/// Автор навыка (спека skills): SKILL.md ≤12 KiB, с запасом хватает 1600.
const MAX_TOKENS_SKILL_AUTHOR: u32 = 1600;

/// Чем «тяжёлый» ответ: обычная болтовня — knob effort_answer; поиск/документы
/// и видео — effort low + повышенные токены (таблица §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum AnswerBudget {
    #[default]
    Dialog,
    Grounded,
    Video,
}

impl AnswerBudget {
    fn max_tokens(self) -> u32 {
        match self {
            Self::Dialog => MAX_TOKENS_ANSWER,
            Self::Grounded => MAX_TOKENS_GROUNDED,
            Self::Video => MAX_TOKENS_VIDEO,
        }
    }
    fn effort(self, cfg: &Config) -> Effort {
        match self {
            Self::Dialog => cfg.effort_answer,
            Self::Grounded | Self::Video => Effort::Low,
        }
    }
}

/// Контекст творческого ответа.
pub struct AnswerCtx<'a> {
    pub chat_id: i64,
    pub sender_name: &'a str,
    pub text: &'a str,
    /// Текст сообщения, на которое ответил пользователь (replyContext промпта).
    pub reply_text: Option<&'a str>,
    /// true — спонтанное вмешательство (режим «короткая реплика»).
    pub spontaneous: bool,
    /// Блок истории «Имя: текст» (последние 20 сообщений).
    pub history_block: &'a str,
    /// Спец-инструкция + досье (ai.js:225-235); пустая строка — досье нет.
    pub personal_info: &'a str,
    /// Блок «=== РЕЗУЛЬТАТЫ ПОИСКА ===» (§7.3); пустая строка — поиска не было.
    pub search_block: &'a str,
    /// Блок «=== НАВЫКИ ===» (спека skills); пустая строка — блока нет.
    pub skills_block: &'a str,
    /// Media-части (фото/стикер/видео) — content-массив вместо строки (§5.2).
    pub parts: Vec<serde_json::Value>,
    /// Ставки токенов/effort (таблица §6.3).
    pub budget: AnswerBudget,
}

/// Пост-обработка текста ответа — порт чистки ai.js:283-286 (снятие ```-ограждений).
fn clean_reply(text: &str) -> String {
    text.replace("```json", "")
        .replace("```", "")
        .trim()
        .to_string()
}

/// Основной диалоговый ответ. Политика finish_reason (§6.3): пустой content при
/// `length` — один повтор с `max_tokens × 2` (потолок 3000); снова пусто — ошибка,
/// вызывающий подставит in-character отмазку.
pub async fn answer(
    llm: &Arc<dyn Llm>,
    cfg: &Config,
    t: &Texts,
    ctx: &AnswerCtx<'_>,
) -> Result<String, LlmError> {
    let pr = &t.prompt;
    let reply_context = ctx
        .reply_text
        .map(|x| crate::texts::render(&pr.reply_context, &[("text", x)]))
        .unwrap_or_default();
    let user_prompt = prompts::main_chat(pr, &MainChatParams {
        time: &prompts::now_human(&cfg.tz, chrono::Utc::now()),
        spontaneous: ctx.spontaneous,
        sender_name: ctx.sender_name,
        user_message: ctx.text,
        reply_context: &reply_context,
        history: ctx.history_block,
        personal_info: ctx.personal_info,
        search_block: ctx.search_block,
        skills_block: ctx.skills_block,
    });

    // Media-ответ: content-массив — сначала промпт текстовой частью, затем
    // части вложений (image_url/video_url). Без медиа — обычная строка.
    let wire_parts = if ctx.parts.is_empty() {
        Vec::new()
    } else {
        let mut v = vec![serde_json::json!({"type": "text", "text": user_prompt})];
        v.extend(ctx.parts.iter().cloned());
        v
    };

    let base = ChatRequest {
        role: Role::Answer,
        system: Some(pr.system.clone()),
        user: user_prompt,
        parts: wire_parts,
        max_tokens: ctx.budget.max_tokens(),
        effort: ctx.budget.effort(cfg),
        temperature: Some(0.9), // creative-температура Сыча (ai.js:113)
        json_mode: false,
        chat_id: Some(ctx.chat_id),
    };

    let outcome = llm.clone().ask(base.clone()).await?;
    let mut text = clean_reply(&outcome.text);
    if text.is_empty() && outcome.finish_reason.as_deref() == Some("length") {
        tracing::warn!("finish_reason=length и content пуст — повтор с max_tokens ×2");
        let doubled = ChatRequest {
            max_tokens: (base.max_tokens * 2).min(MAX_TOKENS_CEILING),
            ..base
        };
        let retry = llm.clone().ask(doubled).await?;
        text = clean_reply(&retry.text);
    }
    if text.is_empty() {
        return Err(LlmError::Empty);
    }
    Ok(text)
}

/// Дешёвый YES/NO-гейт (shouldAnswer, search_gate и компания). Провал любого
/// вида — `false`: консервативная деградация как у Сыча (карта §5.3).
pub async fn yes_no(llm: &Arc<dyn Llm>, role: Role, prompt: String, chat_id: Option<i64>) -> bool {
    let req = ChatRequest {
        role,
        system: None,
        user: prompt,
        parts: Vec::new(),
        max_tokens: MAX_TOKENS_GATE,
        effort: Effort::None,
        temperature: Some(0.2), // «рабочая лошадка для логики» (config.js:27)
        json_mode: false,
        chat_id,
    };
    match llm.clone().ask(req).await {
        Ok(o) => {
            let verdict = o.text.trim().to_uppercase().contains("YES");
            tracing::debug!(role = role.as_str(), verdict, "гейт вынес вердикт");
            verdict
        }
        Err(e) => {
            tracing::warn!(role = role.as_str(), "гейт упал, молчим: {e}");
            false
        }
    }
}

/// JSON-роль с полным поясом (§6.4): json_object → extract_json → serde;
/// провал — один повтор с «ТОЛЬКО JSON»; и тогда None — вызывающий деградирует.
/// `effort` — по таблице §6.3: reflex/describe = none, archive = knob low.
pub async fn json<T: DeserializeOwned>(
    llm: &Arc<dyn Llm>,
    role: Role,
    prompt: String,
    chat_id: Option<i64>,
    effort: Effort,
    json_suffix: &str,
) -> Option<T> {
    let base = ChatRequest {
        role,
        system: None,
        user: prompt,
        parts: Vec::new(),
        max_tokens: MAX_TOKENS_JSON,
        effort,
        temperature: Some(0.2),
        json_mode: true,
        chat_id,
    };

    for attempt in 0..2 {
        let req = if attempt == 0 {
            base.clone()
        } else {
            ChatRequest {
                user: format!("{}{}", base.user, json_suffix),
                temperature: Some(0.2),
                ..base.clone()
            }
        };
        match llm.clone().ask(req).await {
            Ok(o) => {
                if let Some(slice) = extract_json(&o.text) {
                    match serde_json::from_str::<T>(slice) {
                        Ok(v) => return Some(v),
                        Err(e) => tracing::warn!(role = role.as_str(), attempt, "JSON не парсится: {e}"),
                    }
                } else {
                    tracing::warn!(role = role.as_str(), attempt, "в ответе нет JSON-объекта");
                }
            }
            Err(e) => tracing::warn!(role = role.as_str(), attempt, "JSON-вызов упал: {e}"),
        }
    }
    None
}

/// Результат warmup-проверки (стартовый self-check LLM, §10).
pub async fn warmup(llm: &Arc<dyn Llm>, ping: &str) -> Result<(), LlmError> {
    let req = ChatRequest::new(Role::Warmup, ping.to_string(), None);
    let outcome: ChatOutcome = llm.clone().ask(req).await?;
    if outcome.text.trim().is_empty() {
        return Err(LlmError::Empty);
    }
    Ok(())
}

// ---------- Роли вехи M2 ----------

/// Гейт «нужен ли поиск» (§7.1): YES/NO, effort none. Провал = нет поиска
/// (консервативно, как у Сыча при упавшем гейте).
pub async fn search_gate(llm: &Arc<dyn Llm>, pr: &crate::texts::Prompt, user_message: &str, chat_id: Option<i64>) -> bool {
    yes_no(
        llm,
        Role::SearchGate,
        prompts::search_gate(pr, user_message),
        chat_id,
    )
    .await
}

/// Ответ одного пользователя из A.4. serde: realName → real_name (имена в
/// промпте — camelCase, в БД — snake).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ArchiveUser {
    #[serde(rename = "realName", default)]
    pub real_name: Option<String>,
    #[serde(default)]
    pub facts: String,
    #[serde(default)]
    pub attitude: String,
    #[serde(default)]
    pub relationship: Option<i64>,
}

/// Результат батча «Архивариус»: ключи JSON — id пользователей строкой.
pub type ArchiveOut = std::collections::HashMap<String, ArchiveUser>;

/// Батч «Архивариус» (A.4, §8.1). max_tokens 1200 по таблице §6.3 —
/// отдельной ставки у json-роли нет, но archive ходит с effort knob'а.
pub async fn archive(
    llm: &Arc<dyn Llm>,
    t: &Texts,
    known_info: &str,
    chat_log: &str,
    chat_id: i64,
    effort: Effort,
) -> Option<ArchiveOut> {
    // У archive повышенный бюджет: выдача на 2+ пользователей легко переваливает
    // за 800 токенов, а обрезанный JSON = потеря батча (курсор не двинется).
    let prompt = prompts::archive(&t.prompt, known_info, chat_log);
    json_with_budget(llm, Role::Archive, prompt, Some(chat_id), effort, 1200, &t.prompt.json_suffix)
        .await
}

/// Рефлекс репутации после ответа (A.3, §8.2).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ReflexOut {
    #[serde(default)]
    pub relationship: Option<i64>,
    #[serde(default)]
    pub facts: String,
    #[serde(default)]
    pub attitude: String,
}

pub async fn reflex(
    llm: &Arc<dyn Llm>,
    t: &Texts,
    relationship: i64,
    facts: &str,
    last_messages: &str,
    chat_id: i64,
) -> Option<ReflexOut> {
    json(
        llm,
        Role::Reflex,
        prompts::reflex(&t.prompt, relationship, facts, last_messages),
        Some(chat_id),
        Effort::None,
        &t.prompt.json_suffix,
    )
    .await
}

/// Характеристика по досье («сыч кто я?», «расскажи про X») — A.8, role=describe.
pub async fn describe(
    llm: &Arc<dyn Llm>,
    t: &Texts,
    name: &str,
    data_json: &str,
    relationship: i64,
    chat_id: i64,
) -> Result<String, LlmError> {
    let req = ChatRequest {
        role: Role::Describe,
        system: Some(t.prompt.system.clone()),
        user: prompts::profile_description(&t.prompt, name, data_json, relationship),
        parts: Vec::new(),
        max_tokens: MAX_TOKENS_JSON,
        effort: Effort::None,
        temperature: Some(0.9),
        json_mode: false,
        chat_id: Some(chat_id),
    };
    let outcome = llm.clone().ask(req).await?;
    let text = clean_reply(&outcome.text);
    if text.is_empty() {
        return Err(LlmError::Empty);
    }
    Ok(text)
}

// ---------- Роли вехи M3 ----------

/// Автор навыка (спека «Навыки»): выдаёт полный текст SKILL.md. Отдельная
/// ставка таблицы §6.3: role=skills_author, effort medium, json_mode НЕ
/// используется — шлюз не варит response_format, текст валидирует skills.rs.
/// Учёт в llm_calls — общий для всех ролей (LlmClient пишет каждую попытку).
pub async fn author_skill(
    llm: &Arc<dyn Llm>,
    t: &Texts,
    prompt: String,
    chat_id: i64,
) -> Result<String, LlmError> {
    let req = ChatRequest {
        role: Role::SkillsAuthor,
        system: Some(t.prompt.system.clone()),
        user: prompt,
        parts: Vec::new(),
        max_tokens: MAX_TOKENS_SKILL_AUTHOR,
        effort: Effort::Medium,
        temperature: Some(0.3),
        json_mode: false,
        chat_id: Some(chat_id),
    };
    let outcome = llm.clone().ask(req).await?;
    // SKILL.md — файл, а не реплика чата: clean_reply здесь нельзя (он вырезает
    // все fence'ы, а по наличию ```bash в ответе skills.rs отвергает exec-навыки).
    // Снимаем только внешнюю ограду, если модель обернула файл целиком.
    let text = unwrap_reply_fences(&outcome.text);
    if text.is_empty() {
        return Err(LlmError::Empty);
    }
    Ok(text)
}

/// Срезать outer fence (```...``` вокруг всего ответа), сохранив внутреннее
/// содержимое дословно — в отличие от clean_reply, который вырезает fence'ы везде.
fn unwrap_reply_fences(text: &str) -> String {
    let t = text.trim();
    let Some(rest) = t.strip_prefix("```") else { return t.to_string() };
    let rest = rest.split_once('\n').map(|(_, r)| r).unwrap_or("");
    rest.strip_suffix("```").unwrap_or(rest).trim().to_string()
}

/// Allowlist эмодзи-реакций — дословный порт массива ai.js:313 (тот же набор
/// принимает Bot API для обычных ботов; составные ZWJ-последовательности
/// недостижимы: регулярка вытаскивает первый скаляр, как в JS).
pub const ALLOWED_EMOJI: &[&str] = &[
    "👍", "👎", "❤", "🔥", "🥰", "👏", "😁", "🤔", "🤯", "😱", "🤬", "😢", "🎉", "🤩",
    "🤮", "💩", "🙏", "👌", "🕊", "🤡", "🥱", "🥴", "😍", "🐳", "❤‍🔥", "🌚", "🌭",
    "💯", "🤣", "⚡", "🍌", "🏆", "💔", "🤨", "😐", "🍓", "🍾", "💋", "🖕", "😈",
    "😴", "😭", "🤓", "👻", "👨‍💻", "👀", "🎃", "🙈", "😇", "😨", "🤝", "✍", "🤗",
    "🫡", "🎅", "🎄", "☃", "💅", "🤪", "🗿", "🆒", "💘", "🙉", "🦄", "😘", "💊",
    "🙊", "😎", "👾", "🤷‍♂", "🤷", "🤷‍♀", "😡",
];

/// Первый pictographic-скаляр строки — порт JS-регулярки
/// `(\p{Emoji_Presentation}|\p{Extended_Pictographic})/u` (ai.js:316).
fn first_pictogram(text: &str) -> Option<&str> {
    static RE: std::sync::OnceLock<fancy_regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        fancy_regex::Regex::new(r"[\p{Emoji_Presentation}\p{Extended_Pictographic}]")
            .expect("unicode-свойства компилируются")
    });
    let m = re.find(text).ok().flatten()?;
    let piece = &text[m.range()];
    // «2» и «#» тоже Extended_Pictographic (как в JS) — но в allowlist их нет,
    // отсекаем сразу: поведение то же, защита нагляднее.
    if piece.is_ascii() {
        return None;
    }
    Some(piece)
}

/// Выбор эмодзи из ответа модели: первый pictogram, и только если он в allowlist
/// (проверка «в коде», контракт контрактов архитектуры §3). NULL/текст/чужой emoji — None.
pub fn pick_allowed_emoji(text: &str) -> Option<String> {
    let cand = first_pictogram(text)?;
    ALLOWED_EMOJI.iter().find(|e| **e == cand).map(|e| e.to_string())
}

/// Реакция на сообщение (A.6, 7%-шанс). Ставка гейтов (таблица §6.3):
/// effort none, 700. Провал вызова = None — как `catch → null` у Сыча.
pub async fn reaction(llm: &Arc<dyn Llm>, pr: &crate::texts::Prompt, context: &str, chat_id: i64) -> Option<String> {
    let req = ChatRequest {
        role: Role::Reaction,
        system: None,
        user: prompts::reaction(pr, context, &ALLOWED_EMOJI.join(" ")),
        parts: Vec::new(),
        max_tokens: MAX_TOKENS_GATE,
        effort: Effort::None,
        temperature: Some(0.2),
        json_mode: false,
        chat_id: Some(chat_id),
    };
    let outcome = llm.clone().ask(req).await.ok()?;
    pick_allowed_emoji(&outcome.text)
}

/// M5 «читатель» (docs/06): fact-выжимка из скачанных страниц. Ставка —
/// reasoning_effort low (спека E: здесь жуём большой текст, effort оправдан;
/// answer всё равно перескажет в характере), 900 токенов. finish_reason=length
/// при пустом content — один повтор с ×2 до потолка (правило §6.3, как answer).
/// Провал — None: конвейер деградирует на сниппеты (текущее поведение M2).
pub async fn reader(
    llm: &Arc<dyn Llm>,
    pr: &crate::texts::Prompt,
    question: &str,
    pages: &str,
    chat_id: i64,
) -> Option<String> {
    let base = ChatRequest {
        role: Role::Reader,
        system: None,
        user: prompts::reader(pr, question, pages),
        parts: Vec::new(),
        max_tokens: MAX_TOKENS_READER,
        effort: Effort::Low,
        temperature: Some(0.2),
        json_mode: false,
        chat_id: Some(chat_id),
    };
    for attempt in 0..2u32 {
        let req = if attempt == 0 {
            base.clone()
        } else {
            ChatRequest {
                max_tokens: (MAX_TOKENS_READER * 2).min(MAX_TOKENS_CEILING),
                ..base.clone()
            }
        };
        match llm.clone().ask(req).await {
            Ok(o) => {
                let text = o.text.trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
                if o.finish_reason.as_deref() == Some("length") && attempt == 0 {
                    tracing::warn!("читатель: finish_reason=length — повтор с max_tokens ×2");
                    continue;
                }
                tracing::debug!("читатель: пустой ответ — деградация на сниппеты");
                return None;
            }
            Err(e) => {
                tracing::warn!(attempt, "читатель: вызов упал ({e}) — деградация на сниппеты");
                return None;
            }
        }
    }
    None
}

/// Flavor-фраза для монетки/числа/«кто из нас» (A.9). Провал — голое значение
/// результата (порт фолбэка `catch → result` ai.js:390).
pub async fn flavor(llm: &Arc<dyn Llm>, t: &Texts, task: &str, result: &str, chat_id: i64) -> String {
    let req = ChatRequest {
        role: Role::Flavor,
        system: Some(t.prompt.system.clone()),
        user: prompts::flavor(&t.prompt, task, result),
        parts: Vec::new(),
        max_tokens: MAX_TOKENS_ANSWER,
        effort: Effort::None,
        temperature: Some(0.9),
        json_mode: false,
        chat_id: Some(chat_id),
    };
    match llm.clone().ask(req).await {
        Ok(o) => {
            let mut t = clean_reply(&o.text);
            // Порт .replace(/^["']|["']$/g,''): кавычки по краям — мусор оформления.
            while t.starts_with('"') || t.starts_with('\'') || t.starts_with('«') {
                t.remove(0);
                t = t.trim_start().to_string();
            }
            while t.ends_with('"') || t.ends_with('\'') || t.ends_with('»') {
                t.pop();
                t = t.trim_end().to_string();
            }
            if t.trim().is_empty() {
                result.to_string()
            } else {
                t
            }
        }
        Err(e) => {
            tracing::warn!("flavor упал ({e}), отдаю голый результат");
            result.to_string()
        }
    }
}

/// Разбор «напомни …» (A.10) в JSON; targetTime — строка/число/null как
/// прилетит, решают `resolve_fire_at` + валидация в reminders.rs.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ReminderParse {
    #[serde(rename = "targetTime", default)]
    pub target_time: Option<serde_json::Value>,
    #[serde(rename = "reminderText", default)]
    pub reminder_text: String,
    #[serde(default)]
    pub confirmation: String,
}

pub async fn parse_reminder(
    llm: &Arc<dyn Llm>,
    t: &Texts,
    now: &str,
    tz: &str,
    user_text: &str,
    context_text: &str,
    chat_id: i64,
) -> Option<ReminderParse> {
    let prompt = prompts::parse_reminder(&t.prompt, now, tz, user_text, context_text);
    let mut p: ReminderParse = json(
        llm,
        Role::ParseReminder,
        prompt,
        Some(chat_id),
        Effort::None,
        &t.prompt.json_suffix,
    )
    .await?;
    let empty = |v: &serde_json::Value| match v {
        serde_json::Value::Null => true,
        serde_json::Value::String(s) => s.trim().is_empty() || s.eq_ignore_ascii_case("null"),
        _ => false,
    };
    if p.target_time.as_ref().is_some_and(empty) {
        p.target_time = None;
    }
    if p.reminder_text.trim().is_empty() {
        p.reminder_text.clear();
    }
    if p.confirmation.trim().is_empty() {
        p.confirmation =
            crate::texts::render(&t.chat.reminder_confirm, &[("essence", &p.reminder_text)]);
    }
    Some(p)
}

/// Тот же пояс, что у `json`, но с индивидуальной ставкой max_tokens.
async fn json_with_budget<T: DeserializeOwned>(
    llm: &Arc<dyn Llm>,
    role: Role,
    prompt: String,
    chat_id: Option<i64>,
    effort: Effort,
    max_tokens: u32,
    json_suffix: &str,
) -> Option<T> {
    let base = ChatRequest {
        role,
        system: None,
        user: prompt,
        parts: Vec::new(),
        max_tokens,
        effort,
        temperature: Some(0.2),
        json_mode: true,
        chat_id,
    };
    for attempt in 0..2 {
        let req = if attempt == 0 {
            base.clone()
        } else {
            ChatRequest {
                user: format!("{}{}", base.user, json_suffix),
                ..base.clone()
            }
        };
        match llm.clone().ask(req).await {
            Ok(o) => {
                if let Some(slice) = extract_json(&o.text) {
                    match serde_json::from_str::<T>(slice) {
                        Ok(v) => return Some(v),
                        Err(e) => tracing::warn!(role = role.as_str(), attempt, "JSON не парсится: {e}"),
                    }
                } else {
                    tracing::warn!(role = role.as_str(), attempt, "в ответе нет JSON-объекта");
                }
            }
            Err(e) => tracing::warn!(role = role.as_str(), attempt, "JSON-вызов упал: {e}"),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{AskFuture, ChatOutcome as O};
    use std::sync::Mutex;

    /// Мок LLM: по роли отдаёт следующий ответ из очереди (или повторяет последний).
    type Queue = std::collections::VecDeque<(String, Option<String>)>;
    type Script = std::collections::HashMap<String, Queue>;

    pub struct ScriptedLlm {
        answers: Mutex<Script>,
        pub asked: Mutex<Vec<ChatRequest>>,
    }

    /// Сценарий: (роль, [(текст, finish_reason)]) — очереди по ролям.
    type ScriptIn<'a> = &'a [(&'a str, &'a [(&'a str, Option<&'a str>)])];

    impl ScriptedLlm {
        pub fn new(map: ScriptIn<'_>) -> Arc<ScriptedLlm> {
            let mut answers = std::collections::HashMap::new();
            for (role, queue) in map {
                answers.insert(
                    role.to_string(),
                    queue
                        .iter()
                        .map(|(t, f)| (t.to_string(), f.map(str::to_string)))
                        .collect(),
                );
            }
            Arc::new(ScriptedLlm {
                answers: Mutex::new(answers),
                asked: Mutex::new(Vec::new()),
            })
        }

        pub fn asked_requests(&self) -> Vec<ChatRequest> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl Llm for ScriptedLlm {
        fn ask(self: Arc<Self>, req: ChatRequest) -> AskFuture {
            let role = req.role.as_str().to_string();
            let next = {
                let mut a = self.answers.lock().unwrap();
                let q = a.entry(role.clone()).or_default();
                if q.len() > 1 {
                    q.pop_front()
                } else {
                    q.front().cloned()
                }
            };
            self.asked.lock().unwrap().push(req);
            let (text, finish) = next.unwrap_or_default();
            Box::pin(async move { Ok(O { text, finish_reason: finish }) })
        }
    }

    fn texts() -> Texts {
        crate::texts::load(std::path::Path::new("config/texts.toml")).expect("config/texts.toml")
    }

    fn test_config() -> Config {
        // Конфиг тестов собираем вручную: env трогать в тестах нельзя (Edition 2024).
        Config {
            telegram_token: "1:x".into(),
            openai_base_url: "http://localhost:1".into(),
            openai_api_keys: vec!["k".into()],
            llm_model: "m".into(),
            p_prob: 1.0,
            ..Config::test_value(std::env::temp_dir().join("sych-unused.db"))
        }
    }

    fn ctx<'a>(text: &'a str, history: &'a str) -> AnswerCtx<'a> {
        AnswerCtx {
            chat_id: 1,
            sender_name: "Васян",
            text,
            reply_text: None,
            spontaneous: false,
            history_block: history,
            personal_info: "",
            search_block: "",
            skills_block: "",
            parts: Vec::new(),
            budget: AnswerBudget::default(),
        }
    }

    #[tokio::test]
    async fn answer_uses_system_prompt_and_cleans_fences() {
        let mock = ScriptedLlm::new(&[("answer", &[("```json\n{\"мусор\":true}\n```\nготово", None)])]);
        let llm: Arc<dyn Llm> = mock.clone();
        let out = answer(&llm, &test_config(), &texts(), &ctx("сыч привет", "")).await.unwrap();
        // Чистка как у Сыча: просто вырезает ```json и ``` (двойной перевод строки — его же артефакт).
        assert_eq!(out, "{\"мусор\":true}\n\nготово");
        let asked = mock.asked_requests();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].system.as_deref().unwrap().starts_with("Ты — Сыч"));
        assert_eq!(asked[0].max_tokens, 900);
        assert_eq!(asked[0].effort, Effort::None);
        assert!(asked[0].user.contains("=== СИНХРОНИЗАЦИЯ ВРЕМЕНИ ==="));
        assert!(asked[0].user.contains("СЕГОДНЯ:"));
    }

    #[tokio::test]
    async fn answer_retries_once_on_length_with_doubled_budget() {
        let mock = ScriptedLlm::new(&[(
            "answer",
            &[
                ("", Some("length")),
                ("наконец-то текст", Some("stop")),
            ],
        )]);
        let llm: Arc<dyn Llm> = mock.clone();
        let out = answer(&llm, &test_config(), &texts(), &ctx("тест", "")).await.unwrap();
        assert_eq!(out, "наконец-то текст");
        let asked = mock.asked_requests();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[0].max_tokens, 900);
        assert_eq!(asked[1].max_tokens, 1800);
    }

    #[tokio::test]
    async fn answer_gives_up_after_second_empty() {
        let mock = ScriptedLlm::new(&[(
            "answer",
            &[("", Some("length")), ("", Some("length"))],
        )]);
        let llm: Arc<dyn Llm> = mock.clone();
        assert!(matches!(
            answer(&llm, &test_config(), &texts(), &ctx("тест", "")).await,
            Err(LlmError::Empty)
        ));
        assert_eq!(mock.asked_requests().len(), 2);
    }

    #[tokio::test]
    async fn yes_no_semantics() {
        let mock = ScriptedLlm::new(&[("should_answer", &[("YES", None)])]);
        let llm: Arc<dyn Llm> = mock.clone();
        assert!(yes_no(&llm, Role::ShouldAnswer, "вопрос".into(), Some(1)).await);

        let mock = ScriptedLlm::new(&[("should_answer", &[("Нет, NO", None)])]);
        let llm: Arc<dyn Llm> = mock.clone();
        assert!(!yes_no(&llm, Role::ShouldAnswer, "вопрос".into(), Some(1)).await);
    }

    #[tokio::test]
    async fn json_role_retries_with_strict_phrase() {
        #[derive(serde::Deserialize, PartialEq, Debug)]
        struct P {
            relationship: i64,
        }
        let mock = ScriptedLlm::new(&[(
            "reflex",
            &[("не то", None), ("{\"relationship\":41}", None)],
        )]);
        let llm: Arc<dyn Llm> = mock.clone();
        let got: Option<P> = json(&llm, Role::Reflex, "промпт".into(), Some(1), Effort::None, &texts().prompt.json_suffix).await;
        assert_eq!(got, Some(P { relationship: 41 }));
        let asked = mock.asked_requests();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].user.contains("ТОЛЬКО JSON"));
        assert!(asked[0].json_mode);
    }

    #[tokio::test]
    async fn json_role_gives_none_when_hopeless() {
        #[derive(serde::Deserialize)]
        struct P {
            #[allow(dead_code)]
            x: i64,
        }
        let mock = ScriptedLlm::new(&[("reflex", &[("не json", None)])]);
        let llm: Arc<dyn Llm> = mock.clone();
        let got: Option<P> = json(&llm, Role::Reflex, "п".into(), None, Effort::None, "сфкс").await;
        assert!(got.is_none());
    }

    // ---------- живое доказательство §3.27 (JSON-роль через шлюз) ----------

    /// Прогон: `set -a; . ./.env; set +a; cargo test --lib live_llm_json -- --ignored --nocapture`.
    /// До фикса давало `None` (шлюз отвечал 500 на response_format=json_object).
    #[tokio::test]
    #[ignore = "живой LLM-вызов; прогонять вручную флагом --ignored"]
    async fn live_llm_json_role_reflex_vozvraschaetsya() {
        use crate::store::Store;
        let cfg = crate::config::Config::from_env().expect(".env должен быть загружен");
        let pins = crate::net::parse_pins(&cfg.ip_pins).unwrap();
        let http = crate::net::build_client(&pins).unwrap();
        let dir = std::env::temp_dir().join(format!("sych-test-{}-livereflex", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), cfg.tz).await.unwrap();
        let llm: Arc<dyn Llm> = Arc::new(crate::llm::LlmClient::new(http, &cfg, store.clone()));
        let out = reflex(
            &llm,
            &crate::texts::load(std::path::Path::new("config/texts.toml")).expect("texts"),
            50,
            "Любит иронизировать, задаёт вопросы по Rust.",
            "Васян: сыч, ну как тебе мой код?
Сыч: Работает — уже хорошо. Но имена переменных как из рандома.",
            -7,
        )
        .await
        .expect("JSON-роль обязана вернуться после авто-отключения response_format");
        println!(
            "--- reflex: relationship={:?} delta-намерение, факты «{}»",
            out.relationship,
            out.facts
        );
        store.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }
}
