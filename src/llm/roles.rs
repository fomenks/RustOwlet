//! Типизированные роли поверх примитива `Llm::ask` — §6.3/§6.4 архитектуры.
//! Весь LLM-мир для конвейера живёт здесь: answer / yes_no / json.

use std::sync::Arc;

use serde::de::DeserializeOwned;

use super::extract::extract_json;
use super::prompts::{self, MainChatParams};
use super::{ChatOutcome, ChatRequest, Llm, LlmError, Role};
use crate::config::{Config, Effort};

/// Ставки max_tokens по ролям (§6.3, таблица): answer 900, гейты 700, JSON 800.
const MAX_TOKENS_ANSWER: u32 = 900;
const MAX_TOKENS_GATE: u32 = 700;
const MAX_TOKENS_JSON: u32 = 800;
/// Потолок после удвоения при finish_reason=length (§6.3).
const MAX_TOKENS_CEILING: u32 = 3000;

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
    /// Спец-инструкция + досье; в M1 пустая строка (контуры — M2).
    pub personal_info: &'a str,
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
pub async fn answer(llm: &Arc<dyn Llm>, cfg: &Config, ctx: &AnswerCtx<'_>) -> Result<String, LlmError> {
    let reply_context = ctx
        .reply_text
        .map(|t| format!("!!! ПОЛЬЗОВАТЕЛЬ ОТВЕТИЛ НА СООБЩЕНИЕ:\n\"{t}\""))
        .unwrap_or_default();
    let user_prompt = prompts::main_chat(&MainChatParams {
        time: &prompts::now_human(&cfg.tz, chrono::Utc::now()),
        spontaneous: ctx.spontaneous,
        sender_name: ctx.sender_name,
        user_message: ctx.text,
        reply_context: &reply_context,
        history: ctx.history_block,
        personal_info: ctx.personal_info,
    });

    let base = ChatRequest {
        role: Role::Answer,
        system: Some(prompts::SYSTEM.to_string()),
        user: user_prompt,
        max_tokens: MAX_TOKENS_ANSWER,
        effort: cfg.effort_answer,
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

/// Дешёвый YES/NO-гейт (shouldAnswer и компания). Провал любого вида — `false`:
/// консервативная деградация как у Сыча (карта §5.3).
pub async fn yes_no(llm: &Arc<dyn Llm>, role: Role, prompt: String, chat_id: Option<i64>) -> bool {
    let req = ChatRequest {
        role,
        system: None,
        user: prompt,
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
pub async fn json<T: DeserializeOwned>(
    llm: &Arc<dyn Llm>,
    role: Role,
    prompt: String,
    chat_id: Option<i64>,
) -> Option<T> {
    let base = ChatRequest {
        role,
        system: None,
        user: prompt,
        max_tokens: MAX_TOKENS_JSON,
        effort: Effort::None,
        temperature: Some(0.2),
        json_mode: true,
        chat_id,
    };

    for attempt in 0..2 {
        let req = if attempt == 0 {
            base.clone()
        } else {
            ChatRequest {
                user: format!("{}\n\nТОЛЬКО JSON, без пояснений.", base.user),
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
pub async fn warmup(llm: &Arc<dyn Llm>) -> Result<(), LlmError> {
    let req = ChatRequest::new(
        Role::Warmup,
        "ping — ответь одним словом".to_string(),
        None,
    );
    let outcome: ChatOutcome = llm.clone().ask(req).await?;
    if outcome.text.trim().is_empty() {
        return Err(LlmError::Empty);
    }
    Ok(())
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

    fn test_config() -> Config {
        // Конфиг тестов собираем вручную: env трогать в тестах нельзя (Edition 2024).
        Config {
            telegram_token: "1:x".into(),
            openai_base_url: "http://localhost:1".into(),
            openai_api_keys: vec!["k".into()],
            llm_model: "m".into(),
            admin_user_id: None,
            tz: chrono_tz::Europe::Moscow,
            ip_pins: String::new(),
            db_path: std::env::temp_dir().join("sych-unused.db"),
            effort_answer: Effort::None,
            effort_archive: Effort::Low,
            p_prob: 1.0,
            p_react: 0.0,
            context_size: 30,
            buffer_size: 20,
            max_media_mb: 20,
            search_domains_allow: String::new(),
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
        }
    }

    #[tokio::test]
    async fn answer_uses_system_prompt_and_cleans_fences() {
        let mock = ScriptedLlm::new(&[("answer", &[("```json\n{\"мусор\":true}\n```\nготово", None)])]);
        let llm: Arc<dyn Llm> = mock.clone();
        let out = answer(&llm, &test_config(), &ctx("сыч привет", "")).await.unwrap();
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
        let out = answer(&llm, &test_config(), &ctx("тест", "")).await.unwrap();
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
            answer(&llm, &test_config(), &ctx("тест", "")).await,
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
        let got: Option<P> = json(&llm, Role::Reflex, "промпт".into(), Some(1)).await;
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
        let got: Option<P> = json(&llm, Role::Reflex, "п".into(), None).await;
        assert!(got.is_none());
    }
}
