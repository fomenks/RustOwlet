//! LLM-клиент к OpenAI-совместимому эндпоинту (LiteLLM) — §6 архитектуры.
//!
//! Транспорт: `POST {base}/chat/completions`. Обязанности модуля: пул ключей
//! (round-robin при 429), backoff-ретраи с джиттером, circuit breaker, проверка
//! `finish_reason`, запись каждой попытки в `llm_calls`.

pub mod extract;
pub mod prompts;
pub mod roles;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{Config, Effort, JsonMode};
use crate::store::{LlmCallLog, Store};

/// Роли вызовов — значения колонки llm_calls.role (§4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Answer,
    ShouldAnswer,
    /// Стартовая ping-сессия (§10): ловит битый base_url/ключ до первого юзера.
    Warmup,
    // Роли контуров M2/M3 (реестр §6.1: имя роли = ключ метрик llm_calls.role).
    Reaction,
    Flavor,
    Describe,
    Archive,
    Reflex,
    ParseReminder,
    SearchGate,
    /// M5 «читалка»: fact-выжимка из текста скачанных страниц (effort low).
    Reader,
    /// Автор навыка (спека skills): выдаёт полный текст SKILL.md, effort medium.
    SkillsAuthor,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Answer => "answer",
            Role::ShouldAnswer => "should_answer",
            Role::Warmup => "warmup",
            Role::Reaction => "reaction",
            Role::Flavor => "flavor",
            Role::Describe => "describe",
            Role::Archive => "archive",
            Role::Reflex => "reflex",
            Role::ParseReminder => "parse_reminder",
            Role::SearchGate => "search_gate",
            Role::Reader => "reader",
            Role::SkillsAuthor => "skills_author",
        }
    }
}

/// Запрос к chat/completions. Роль и chat_id — для метрик llm_calls, в тело не попадают.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub role: Role,
    pub system: Option<String>,
    pub user: String,
    /// Media-части (M2, §5.2): непустой список становится content-массивом
    /// [{type:text},{type:image_url|video_url,…}] вместо строки `user`.
    /// Текст реплики тогда уже включён в части как {"type":"text"}.
    pub parts: Vec<serde_json::Value>,
    pub max_tokens: u32,
    pub effort: Effort,
    pub temperature: Option<f32>,
    /// response_format json_object — всегда для JSON-ролей (§6.4).
    pub json_mode: bool,
    pub chat_id: Option<i64>,
}

impl ChatRequest {
    fn new(role: Role, user: String, chat_id: Option<i64>) -> Self {
        Self {
            role,
            system: None,
            user,
            parts: Vec::new(),
            max_tokens: 700,
            effort: Effort::None,
            temperature: Some(0.2),
            json_mode: false,
            chat_id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatOutcome {
    pub text: String,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("LLM вернула HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("сетевая ошибка LLM: {0}")]
    Network(String),
    #[error("circuit breaker открыт: LLM отдыхает после серии отказов")]
    CircuitOpen,
    #[error("LLM вернула пустой ответ")]
    Empty,
}

pub type AskFuture = Pin<Box<dyn Future<Output = Result<ChatOutcome, LlmError>> + Send>>;

/// Минимальный примитив «мира LLM» (контракт §3). Реализации: `LlmClient` (сеть)
/// и мок в интеграционных тестах. `self: Arc<Self>` + боксированный future —
/// чтобы трейт оставался объектно-безопасным без внешних крейтов.
pub trait Llm: Send + Sync {
    fn ask(self: Arc<Self>, req: ChatRequest) -> AskFuture;
}

// ---------- DTO ответа ----------

#[derive(Debug, Deserialize)]
struct ApiResponse {
    #[serde(default)]
    choices: Vec<ApiChoice>,
    #[serde(default)]
    usage: Option<ApiUsage>,
}

#[derive(Debug, Deserialize)]
struct ApiChoice {
    message: ApiMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiUsage {
    #[serde(default)]
    prompt_tokens: Option<i64>,
    #[serde(default)]
    completion_tokens: Option<i64>,
    #[serde(default)]
    completion_tokens_details: Option<ApiReasoning>,
}

#[derive(Debug, Deserialize)]
struct ApiReasoning {
    #[serde(default)]
    reasoning_tokens: Option<i64>,
}

// ---------- DTO запроса ----------

#[derive(Serialize)]
struct WireRequest {
    model: String,
    messages: Vec<WireMessage>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    /// Проверено живым API (протокол В.3): "none" обнуляет reasoning-токены.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<&'static str>,
}

#[derive(Serialize)]
struct WireMessage {
    role: &'static str,
    /// Строка ИЛИ content-массив с media-частями (§5.2: image_url/video_url).
    content: serde_json::Value,
}

/// Максимум попыток; сетка 1с → 2с → 4с с джиттером ±20% (§6.2).
const ATTEMPTS: usize = 3;

fn backoff(attempt: usize) -> Duration {
    let base = (1u64 << attempt) as f64;
    let jitter: f64 = 0.8 + rand::random::<f64>() * 0.4;
    Duration::from_secs_f64(base * jitter)
}

/// Kill-switch (риск §13.7): 5 отказов подряд внутри минуты → пауза 5 минут.
/// Иначе при легшем LLM бот штормит квоту ретраями (болячка Сыча, карта §11.5.7).
struct Breaker {
    recent_failures: VecDeque<Instant>,
    open_until: Option<Instant>,
}

const BREAKER_THRESHOLD: usize = 5;
const BREAKER_WINDOW: Duration = Duration::from_secs(60);
const BREAKER_COOLDOWN: Duration = Duration::from_secs(300);

/// Total-таймаут по ролям (§6.1): answer 120 с, остальное 45 с.
fn request_timeout(role: Role) -> Duration {
    match role {
        Role::Answer => Duration::from_secs(120),
        _ => Duration::from_secs(45),
    }
}

pub struct LlmClient {
    http: reqwest::Client,
    base_url: String,
    keys: Vec<String>,
    next_key: AtomicUsize,
    model: String,
    store: Store,
    breaker: std::sync::Mutex<Breaker>,
    /// Живой статус «шлюз варит response_format=json_object». Стартовое значение
    /// даёт knob (auto = верим шлюзу), первое же «Unsupported response_format»
    /// выключает флаг до конца жизни процесса.
    json_object_ok: std::sync::atomic::AtomicBool,
    /// knob «force» — не отключать json_object никогда (даже при 5xx).
    json_object_forced: bool,
}

impl LlmClient {
    pub fn new(http: reqwest::Client, cfg: &Config, store: Store) -> Self {
        Self {
            http,
            base_url: cfg.openai_base_url.clone(),
            keys: cfg.openai_api_keys.clone(),
            next_key: AtomicUsize::new(0),
            model: cfg.llm_model.clone(),
            store,
            breaker: std::sync::Mutex::new(Breaker {
                recent_failures: VecDeque::new(),
                open_until: None,
            }),
            json_object_ok: std::sync::atomic::AtomicBool::new(cfg.llm_json_mode != JsonMode::Off),
            json_object_forced: cfg.llm_json_mode == JsonMode::Force,
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Чистый wire без флага поддержки — только для тестов формы запроса
    /// (боевой путь всегда идёт через `wire_with`).
    #[cfg(test)]
    fn wire(req: &ChatRequest, model: &str) -> WireRequest {
        Self::wire_with(req, model, true)
    }

    /// То же, но с решением про `response_format`. Наш LiteLLM-шлюз (пойман
    /// живьём 18.12.2026) отвечает 500 «Unsupported response_format type -
    /// json_object» на модели, которая его не варит: молчать с мёртвыми
    /// reflex/archive/parseReminder дороже, чем потерять аппаратный JSON-режим.
    /// При таком 5xx флаг гасится до конца процесса и дальше летим без
    /// response_format — промпты JSON-ролей требуют JSON словами, а
    /// `roles::json::extract_json` вытаскивает объект из любой обёртки (§6.4).
    fn wire_with(req: &ChatRequest, model: &str, json_object_ok: bool) -> WireRequest {
        let mut messages = Vec::with_capacity(2);
        if let Some(sys) = &req.system {
            messages.push(WireMessage {
                role: "system",
                content: serde_json::Value::String(sys.clone()),
            });
        }
        // Media-сообщение: content — массив частей (text + image_url/video_url),
        // обычный — строка. Формы равны для OpenAI-совместимого API (§5.2).
        let content = if req.parts.is_empty() {
            serde_json::Value::String(req.user.clone())
        } else {
            serde_json::Value::Array(req.parts.clone())
        };
        messages.push(WireMessage {
            role: "user",
            content,
        });
        WireRequest {
            model: model.to_string(),
            messages,
            max_tokens: req.max_tokens,
            temperature: req.temperature,
            reasoning_effort: Some(req.effort.as_str()),
            response_format: if req.json_mode && json_object_ok {
                // Сериализуется как {"type":"json_object"} (проверено В.1).
                Some("json_object")
            } else {
                None
            },
        }
    }

    fn breaker_allows(&self) -> bool {
        let mut b = self.breaker.lock().unwrap();
        if let Some(until) = b.open_until {
            if Instant::now() < until {
                return false;
            }
            b.open_until = None;
            b.recent_failures.clear();
            tracing::warn!("circuit breaker закрыт — снова стучимся к LLM");
        }
        true
    }

    fn note_failure(&self) {
        let mut b = self.breaker.lock().unwrap();
        let now = Instant::now();
        b.recent_failures.push_back(now);
        while let Some(&front) = b.recent_failures.front() {
            if now - front > BREAKER_WINDOW {
                b.recent_failures.pop_front();
            } else {
                break;
            }
        }
        if b.recent_failures.len() >= BREAKER_THRESHOLD {
            b.open_until = Some(now + BREAKER_COOLDOWN);
            b.recent_failures.clear();
            tracing::error!("circuit breaker ОТКРЫТ: 5 отказов за минуту, пауза на 5 минут");
        }
    }

    fn note_success(&self) {
        self.breaker.lock().unwrap().recent_failures.clear();
    }

    #[allow(clippy::too_many_arguments)]
    fn log_attempt(
        &self,
        req: &ChatRequest,
        key_idx: usize,
        ok: bool,
        status: Option<i64>,
        finish_reason: Option<&str>,
        usage: Option<&ApiUsage>,
        latency_ms: i64,
        error: Option<&str>,
    ) {
        self.store.log_llm_call(LlmCallLog {
            role: req.role.as_str().to_string(),
            model: self.model.clone(),
            key_idx: key_idx as i64,
            ok,
            http_status: status,
            finish_reason: finish_reason.map(str::to_string),
            prompt_tokens: usage.and_then(|u| u.prompt_tokens),
            completion_tokens: usage.and_then(|u| u.completion_tokens),
            reasoning_tokens: usage
                .and_then(|u| u.completion_tokens_details.as_ref())
                .and_then(|d| d.reasoning_tokens),
            latency_ms: Some(latency_ms),
            chat_id: req.chat_id,
            error: error.map(|e| e.chars().take(500).collect()),
        });
    }
}

/// Ответ шлюза про неподдерживаемый response_format (формулировки разные:
/// «Unsupported response_format type», «response_format is not supported»,
/// «json_object is not supported» — ловим по обоим маркерам).
fn json_object_rejected(body: &str) -> bool {
    let b = body.to_lowercase();
    let mentions = b.contains("response_format") || b.contains("json_object");
    let rejects = b.contains("unsupported") || b.contains("not supported") || b.contains("not support");
    mentions && rejects
}

impl Llm for LlmClient {
    fn ask(self: Arc<Self>, req: ChatRequest) -> AskFuture {
        Box::pin(async move {
            if !self.breaker_allows() {
                return Err(LlmError::CircuitOpen);
            }
            let url = format!("{}/chat/completions", self.base_url);
            let timeout = request_timeout(req.role);
            // Тело пересобираем на каждой попытке: флаг поддержки json_object
            // мог погаснуть прямо в этом цикле (первый 5xx от шлюза).
            let body_for = |me: &Self| -> String {
                let ok = me.json_object_ok.load(Ordering::Relaxed) || me.json_object_forced;
                serde_json::to_string(&Self::wire_with(&req, &me.model, ok))
                    .expect("WireRequest сериализуется всегда")
            };

            let mut last_err = String::from("неизвестная ошибка");
            for attempt in 0..ATTEMPTS {
                let key_idx = if attempt == 0 {
                    self.next_key.fetch_add(1, Ordering::Relaxed) % self.keys.len()
                } else {
                    // Ротация при 429: на ретраях берём следующий ключ (порт идеи ai.js:125-165).
                    self.next_key.fetch_add(1, Ordering::Relaxed) % self.keys.len()
                };
                let started = Instant::now();
                let body = body_for(&self);
                let resp = self
                    .http
                    .post(&url)
                    .timeout(timeout)
                    .bearer_auth(&self.keys[key_idx])
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.clone())
                    .send()
                    .await;

                let resp = match resp {
                    Ok(r) => r,
                    Err(e) => {
                        // Сетевые ошибки ретраим (карта §5.3 про fetch-ошибки).
                        last_err = format!("{e}");
                        let latency = started.elapsed().as_millis() as i64;
                        self.log_attempt(&req, key_idx, false, None, None, None, latency, Some(&last_err));
                        tracing::warn!(role = req.role.as_str(), attempt, "сеть до LLM сдохла: {e}");
                        if attempt + 1 < ATTEMPTS {
                            tokio::time::sleep(backoff(attempt)).await;
                        }
                        continue;
                    }
                };

                let status = resp.status();
                let latency = started.elapsed().as_millis() as i64;

                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    let retry_after = retry_after_secs(resp.headers());
                    last_err = "429 Too Many Requests".to_string();
                    self.log_attempt(&req, key_idx, false, Some(429), None, None, latency, Some(&last_err));
                    tracing::warn!(role = req.role.as_str(), attempt, "LLM 429, ротация ключа");
                    if attempt + 1 < ATTEMPTS {
                        let mut pause = backoff(attempt);
                        if let Some(ra) = retry_after {
                            pause = pause.max(ra);
                        }
                        tokio::time::sleep(pause).await;
                    }
                    continue;
                }

                if status.is_server_error() {
                    // Текст ошибки читаем: в нём ответ шлюза про неподдерживаемый
                    // response_format, и вообще без него 5xx диагностируется вслепую.
                    let detail = resp
                        .text()
                        .await
                        .unwrap_or_default()
                        .chars()
                        .take(400)
                        .collect::<String>();
                    if req.json_mode
                        && !self.json_object_forced
                        && self.json_object_ok.load(Ordering::Relaxed)
                        && json_object_rejected(&detail)
                    {
                        self.json_object_ok.store(false, Ordering::Relaxed);
                        tracing::warn!(
                            role = req.role.as_str(),
                            "шлюз не варит response_format=json_object — переключаемся без него (SYCH_LLM_JSON_MODE)"
                        );
                        // Пробуем сразу же, без бэк-оффа: это не лаг, а формат запроса.
                        continue;
                    }
                    last_err = format!(
                        "HTTP {}{}",
                        status.as_u16(),
                        if detail.is_empty() { String::new() } else { format!(": {}", detail.trim()) }
                    );
                    self.log_attempt(&req, key_idx, false, Some(status.as_u16() as i64), None, None, latency, Some(&last_err));
                    tracing::warn!(role = req.role.as_str(), attempt, "LLM 5xx: {}", status.as_u16());
                    if attempt + 1 < ATTEMPTS {
                        tokio::time::sleep(backoff(attempt)).await;
                    }
                    continue;
                }

                if status.is_client_error() {
                    // 4xx (кроме 429) — наш баг в запросе, не ретраим (§6.2).
                    let text = resp.text().await.unwrap_or_default();
                    let short: String = text.chars().take(300).collect();
                    self.log_attempt(&req, key_idx, false, Some(status.as_u16() as i64), None, None, latency, Some(&short));
                    self.note_failure();
                    return Err(LlmError::Http { status: status.as_u16(), body: short });
                }

                match resp.json::<ApiResponse>().await {
                    Ok(parsed) => {
                        let usage = parsed.usage.as_ref();
                        let choice = parsed.choices.into_iter().next();
                        let finish = choice.as_ref().and_then(|c| c.finish_reason.clone());
                        let text = choice
                            .map(|c| c.message.content.unwrap_or_default())
                            .unwrap_or_default();
                        self.log_attempt(&req, key_idx, true, Some(status.as_u16() as i64), finish.as_deref(), usage, latency, None);
                        self.note_success();
                        tracing::debug!(
                            role = req.role.as_str(),
                            finish = finish.as_deref().unwrap_or("-"),
                            "LLM ответила, {} симв.",
                            text.chars().count()
                        );
                        return Ok(ChatOutcome { text, finish_reason: finish });
                    }
                    Err(e) => {
                        last_err = format!("битый JSON ответа LLM: {e}");
                        self.log_attempt(&req, key_idx, false, Some(status.as_u16() as i64), None, None, latency, Some(&last_err));
                        tracing::warn!(role = req.role.as_str(), attempt, "{last_err}");
                        if attempt + 1 < ATTEMPTS {
                            tokio::time::sleep(backoff(attempt)).await;
                        }
                    }
                }
            }
            self.note_failure();
            Err(LlmError::Network(last_err))
        })
    }
}

/// Заголовок Retry-After в секундах (просьба §6.2 «honors Retry-After»).
fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_object_rejected_uznayet_verdict_shlyuza() {
        // Дословный ответ нашего LiteLLM от 18.12.2026.
        let litellm = r#"{"error":{"message":"litellm.APIConnectionError: OpenAIException - Unsupported response_format type - json_object"}}"#;
        assert!(json_object_rejected(litellm));
        assert!(json_object_rejected("response_format is not supported by this model"));
        // Обычные 5xx (лаг, перегруз) JSON-режим гасить не должны.
        assert!(!json_object_rejected("upstream timeout"));
        assert!(!json_object_rejected("rate limit exceeded"));
        assert!(
            !json_object_rejected("model json_object loaded successfully"),
            "упоминание без отказа — не сигнал к отключению"
        );
    }

    #[test]
    fn bez_response_format_kogda_flag_pogashen() {
        let req = ChatRequest {
            json_mode: true,
            ..ChatRequest::new(Role::Reflex, "j".into(), None)
        };
        assert_eq!(
            serde_json::to_value(LlmClient::wire_with(&req, "m", false))
                .unwrap()
                .get("response_format"),
            None,
            "с погашенным флагом JSON-режим в запросе не участвует"
        );
        assert_eq!(
            serde_json::to_value(LlmClient::wire_with(&req, "m", true)).unwrap()["response_format"],
            "json_object",
            "с флагом — как договорились протоколом В.1"
        );
    }

    #[test]
    fn wire_omits_absent_fields() {
        let req = ChatRequest::new(Role::ShouldAnswer, "t".into(), None);
        let w = LlmClient::wire(&req, "m");
        let json = serde_json::to_value(&w).unwrap();
        assert_eq!(json["reasoning_effort"], "none");
        assert!(json.get("response_format").is_none());
        assert_eq!(json["max_tokens"], 700);
        // System-часть ставим отдельным сообщением (OpenAI-стиль вместо Gemini systemInstruction).
        let req2 = ChatRequest {
            system: Some("s".into()),
            json_mode: true,
            ..req
        };
        let json = serde_json::to_value(LlmClient::wire(&req2, "m")).unwrap();
        assert_eq!(json["response_format"], "json_object");
        assert_eq!(json["messages"].as_array().unwrap().len(), 2);
        assert_eq!(json["messages"][0]["role"], "system");
    }

    #[test]
    fn role_names_match_schema_comment() {
        assert_eq!(Role::Answer.as_str(), "answer");
        assert_eq!(Role::ShouldAnswer.as_str(), "should_answer");
        assert_eq!(Role::SearchGate.as_str(), "search_gate");
    }
}
