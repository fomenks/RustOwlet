//! Напоминания (архитектура §9.2): LLM-парсинг «Сыч напомни …» (промпт A.10,
//! TZ-правка п. 6.4/10) + тикер 60 с. Состояние живёт в таблице `reminders` —
//! рестарт ничего не теряет, просроченное срабатывает на первом тике.
//! Доставка идёт с `message_thread_id` из `topic_key` — фикс бага Сыча, который
//! слал в general даже из топика (карта §9).
//!
//! Фолбэк-парсер JSON — общий пояс `roles::json` (response_format json_object,
//! затем extract_json «найди JSON в тексте», затем один повтор). Время принимаем
//! снисходительно (ISO со смещением / наивное в SYCH_TZ / unix-секунды), но
//! валидируем окно: «вчера» от модели — не напоминание.

use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};

use crate::llm::prompts::now_human;
use crate::llm::roles;
use crate::pipeline::Ctx;
use crate::store::NewReminder;
use crate::tg::OutMsg;

/// Максимум в выборку за тик — порт LIMIT 20 (§9.2).
const DUE_LIMIT: i64 = 20;
/// Окно «осмысленного будущего»: дальше года планируем, «позавчера» не планируем.
const PAST_TOLERANCE_SEC: i64 = 90;
const FUTURE_LIMIT_SEC: i64 = 366 * 86400;

/// Обработка триггера «напомни|напоминай» (§9.2). `Ok(true)` — напоминание
/// поставлено и подтверждение отправлено; `Ok(false)` — модель не распарсила
/// время: как у Сычa, сообщение уходит в общий ответ (logic.js:414-416).
#[allow(clippy::too_many_arguments)]
pub async fn handle(
    ctx: &Arc<Ctx>,
    chat_id: i64,
    topic_key: &str,
    message_id: i64,
    user_id: i64,
    username: Option<String>,
    text: &str,
    reply_text: Option<&str>,
) -> anyhow::Result<bool> {
    let t = ctx.texts.get();
    let now = Utc::now();
    let now_str = now_human(&ctx.cfg.tz, now);
    let Some(parsed) = roles::parse_reminder(
        &ctx.llm,
        &t,
        &now_str,
        ctx.cfg.tz.name(),
        text,
        reply_text.unwrap_or(""),
        chat_id,
    )
    .await
    else {
        tracing::info!("AI не смог распарсить время напоминания — ухожу в общий ответ");
        return Ok(false);
    };
    let Some(fire_at) = resolve_fire_at(parsed.target_time.as_ref(), ctx.cfg.tz) else {
        tracing::info!("время напоминания не разобрано ({:?}) — ухожу в общий ответ", parsed.target_time);
        return Ok(false);
    };
    if fire_at < now.timestamp() - PAST_TOLERANCE_SEC || fire_at > now.timestamp() + FUTURE_LIMIT_SEC {
        tracing::warn!("напоминание вне окна (fire_at={fire_at}, now={}) — отбрасываю", now.timestamp());
        return Ok(false);
    }
    let essence = if parsed.reminder_text.trim().is_empty() {
        t.chat.reminder_essence.as_str()
    } else {
        parsed.reminder_text.trim()
    };
    // Имя для «⏰ {username}, напоминаю!» — как logic.js:408: у Сыч хранил `@username`,
    // а при его отсутствии first_name. first_name конвейер отдельно не тащит, поэтому
    // без юзернейма зовём по id — смысл тот же: к кому обращаемся.
    let raw = username.as_deref().unwrap_or_default().trim_start_matches('@');
    let display = if raw.is_empty() { format!("user{user_id}") } else { format!("@{raw}") };
    let id = ctx
        .store
        .add_reminder(NewReminder {
            chat_id,
            topic_key: topic_key.to_string(),
            user_id,
            username: Some(display),
            fire_at,
            text: essence.to_string(),
        })
        .await?;
    tracing::info!(id, fire_at, "напоминание поставлено");
    // Подтверждение — реплаем с Markdown (getReplyOptions у Сыча).
    ctx.tg
        .clone()
        .send(OutMsg {
            chat_id,
            thread: topic_thread(topic_key),
            reply_to: Some(message_id),
            text: parsed.confirmation.clone(),
            markdown: true,
        })
        .await?;
    Ok(true)
}

/// Топик напоминания → thread_id доставки (фикс карты §9): 'general' — без нити.
pub fn topic_thread(topic_key: &str) -> Option<i32> {
    if topic_key == "general" {
        None
    } else {
        topic_key.parse::<i32>().ok()
    }
}

/// `targetTime` из JSON → unix. Строка: ISO 3339 со смещением (промпт требует
/// именно его), затем наивные варианты — они трактуются как локальное время
/// `SYCH_TZ` (та же TZ, что показана модели). Число — unix-секунды (мс тоже).
pub fn resolve_fire_at(v: Option<&serde_json::Value>, tz: chrono_tz::Tz) -> Option<i64> {
    match v? {
        serde_json::Value::String(s) => parse_time_str(s, tz),
        serde_json::Value::Number(n) => n.as_i64().map(|x| if x.abs() > 100_000_000_000 { x / 1000 } else { x }),
        _ => None,
    }
}

fn parse_time_str(raw: &str, tz: chrono_tz::Tz) -> Option<i64> {
    let s = raw.trim().trim_matches('"').trim();
    if s.is_empty() || s.eq_ignore_ascii_case("null") {
        return None;
    }
    static OFFSET_FORMATS: [&str; 3] =
        ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M%:z", "%Y-%m-%d %H:%M:%S %:z"];
    static NAIVE_FORMATS: [&str; 5] = [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%d.%m.%Y %H:%M",
    ];
    for f in OFFSET_FORMATS {
        if let Ok(dt) = DateTime::parse_from_str(s, f) {
            return Some(dt.timestamp());
        }
    }
    for f in NAIVE_FORMATS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, f) {
            // Сумерки/полдень при переходе DST: earliest, паники нет.
            return tz.from_local_datetime(&naive).earliest().map(|dt| dt.timestamp());
        }
    }
    None
}

/// Фатальна ли ошибка отправки: повторять бессмысленно (юзер заблокировал бота,
/// бота кикнули, чата нет). Остальное (сеть, 5xx, flood) — временное, растим
/// attempts и пробуем на следующем тике. Порт улучшенного поведения §9.2:
/// Сыч удалял напоминание на ПЕРВОЙ ошибке — молчаливая потеря.
pub fn classify_send_error(err: &str) -> Option<String> {
    let low = err.to_lowercase();
    static FATAL: [&str; 6] = [
        "blocked",
        "bot is not a member",
        "kicked",
        "chat not found",
        "user is deactivated",
        "chat_id_invalid",
    ];
    if let Some(pat) = FATAL.iter().find(|p| low.contains(*p)) {
        let brief = err.lines().next().unwrap_or_default();
        return Some(format!("telegram: {brief} (по шаблону «{pat}»)").chars().take(200).collect());
    }
    None
}

/// Один тик разносчика: всё, что поспело (и просроченное после рестарта).
pub async fn tick(ctx: &Arc<Ctx>) {
    let now = Utc::now().timestamp();
    let due = match ctx.store.due_reminders(now, DUE_LIMIT).await {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("тикер напоминаний: выборка не удалась: {e:#}");
            return;
        }
    };
    if due.is_empty() {
        return;
    }
    let t = ctx.texts.get();
    tracing::info!(count = due.len(), "[REMINDER] сработало напоминаний");
    for r in due {
        // Порт формата logic.js:40: «⏰ {username}, напоминаю!\n\n{text}».
        let who = r.username.clone().unwrap_or_else(|| format!("user{}", r.user_id));
        let text = crate::texts::render(&t.chat.reminder_deliver, &[("who", &who), ("text", &r.text)]);
        let msg = OutMsg {
            chat_id: r.chat_id,
            thread: topic_thread(&r.topic_key),
            reply_to: None,
            text,
            markdown: false,
        };
        match ctx.tg.clone().send(msg).await {
            Ok(_) => {
                tracing::info!(id = r.id, "[REMINDER] успешно отправлено: {}", r.text);
                ctx.store.reminder_sent(r.id).await;
            }
            Err(e) => {
                let fatal = classify_send_error(&e.to_string());
                tracing::warn!(id = r.id, "не смог отправить в {}: {e:#}", r.chat_id);
                ctx.store.reminder_failed(r.id, fatal).await;
            }
        }
    }
}

/// Фоновый тикер (порт setInterval 60 с из index.js:34-60). Первый тик —
/// немедленный: просроченные после рестарта доходят сразу после старта.
pub async fn worker_loop(ctx: Arc<Ctx>) {
    tracing::info!("тикер напоминаний: тик 60 с");
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
    loop {
        interval.tick().await;
        tick(&ctx).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{AskFuture, ChatOutcome, ChatRequest, Llm as LlmTrait};
    use crate::store::Store;
    use crate::tg::{BoxFuture, OutMsg, TgSender};
    use std::sync::atomic::AtomicU64;
    use std::sync::Mutex;

    use chrono_tz::Tz;

    fn tz() -> Tz {
        chrono_tz::Europe::Moscow
    }

    // ---------- разбор времени ----------

    #[test]
    fn iso_with_offset_wins() {
        // 11:00 Москвы = 08:00 UTC на 19.12.2026.
        let v = serde_json::json!("2026-12-19T11:00:00+03:00");
        assert_eq!(resolve_fire_at(Some(&v), tz()), Some(1797667200));
        // смещение «минус» тоже живёт
        let v = serde_json::json!("2026-12-19T11:00:00-05:00");
        assert_eq!(resolve_fire_at(Some(&v), tz()), Some(1797667200 + 8 * 3600));
    }

    #[test]
    fn naive_time_is_local_tz() {
        // Модель без смещения — трактуем как SYCH_TZ (Москва), не как UTC.
        for v in [
            "2026-12-19T11:00:00",
            "2026-12-19T11:00",
            "2026-12-19 11:00:00",
            "2026-12-19 11:00",
            "19.12.2026 11:00",
        ] {
            assert_eq!(resolve_fire_at(Some(&serde_json::json!(v)), tz()), Some(1797667200), "формат: {v}");
        }
    }

    #[test]
    fn unix_seconds_and_millis() {
        assert_eq!(resolve_fire_at(Some(&serde_json::json!(1766149200)), tz()), Some(1766149200));
        assert_eq!(resolve_fire_at(Some(&serde_json::json!(1797667200000i64)), tz()), Some(1797667200));
    }

    #[test]
    fn broken_time_is_none() {
        for v in [
            serde_json::json!(null),
            serde_json::json!("null"),
            serde_json::json!(""),
            serde_json::json!("завтра после обеда"),
            serde_json::json!("11:00"),
            serde_json::json!(true),
        ] {
            assert_eq!(resolve_fire_at(Some(&v), tz()), None, "не должен разбираться: {v}");
        }
    }

    // ---------- классификация ошибок доставки и топики ----------

    #[test]
    fn send_error_classification() {
        assert!(classify_send_error("[403] Forbidden: bot was blocked by the user").is_some());
        assert!(classify_send_error("Bad Request: chat not found").is_some());
        assert!(classify_send_error("Forbidden: bot is not a member of the supergroup chat").is_some());
        assert!(classify_send_error("error sending request: timeout").is_none());
        assert!(classify_send_error("[429] Too Many Requests: retry after 30").is_none());
    }

    #[test]
    fn topic_thread_mapping() {
        assert_eq!(topic_thread("general"), None);
        assert_eq!(topic_thread("42"), Some(42));
        assert_eq!(topic_thread("мусор"), None);
    }

    // ---------- сквозной прогон: временная БД + скриптованная LLM + mock-отправка ----------

    /// LLM, всегда отвечающая одним «сырым» текстом — проверяем и фолбэк-парсер:
    /// текст приходит в ```json-обёртке, с вступлением или разбитый.
    struct CannedLlm(String);
    impl LlmTrait for CannedLlm {
        fn ask(self: Arc<Self>, _req: ChatRequest) -> AskFuture {
            Box::pin(async move {
                Ok(ChatOutcome { text: self.0.to_string(), finish_reason: Some("stop".into()) })
            })
        }
    }

    /// Отправитель: помнит исходящие, умеет падать заданным текстом ошибки.
    struct RecTg {
        sent: Mutex<Vec<OutMsg>>,
        fail_with: Mutex<Option<String>>,
    }
    impl RecTg {
        fn new() -> Arc<Self> {
            Arc::new(Self { sent: Mutex::new(Vec::new()), fail_with: Mutex::new(None) })
        }
    }
    impl TgSender for RecTg {
        fn send(self: Arc<Self>, m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>> {
            Box::pin(async move {
                if let Some(err) = self.fail_with.lock().unwrap().clone() {
                    anyhow::bail!(err);
                }
                self.sent.lock().unwrap().push(m);
                Ok(Some(1))
            })
        }
        fn typing(self: Arc<Self>, _: i64, _: Option<i32>) -> BoxFuture<()> {
            Box::pin(async {})
        }
        fn fetch_file(self: Arc<Self>, _: String, _: u64) -> BoxFuture<anyhow::Result<Vec<u8>>> {
            Box::pin(async { anyhow::bail!("нет файлов") })
        }
        fn set_reaction(self: Arc<Self>, _: i64, _: i64, _: String) -> BoxFuture<anyhow::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn leave_chat(self: Arc<Self>, _: i64) -> BoxFuture<()> {
            Box::pin(async {})
        }
        fn get_chat_member_status(self: Arc<Self>, _: i64, _: i64) -> BoxFuture<anyhow::Result<String>> {
            Box::pin(async { anyhow::bail!("нет статусов") })
        }
        fn send_media(self: Arc<Self>, _m: crate::tg::OutMedia) -> BoxFuture<anyhow::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sych-test-{}-{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("sych.db")
    }

    async fn make_ctx(path: std::path::PathBuf, llm_text: String, tg: Arc<RecTg>) -> Arc<Ctx> {
        use rand::SeedableRng as _;
        let cfg = crate::config::Config::test_value(path.clone());
        let store = Store::open(&path, cfg.tz).await.unwrap();
        let llm: Arc<dyn LlmTrait> = Arc::new(CannedLlm(llm_text));
        Arc::new(Ctx {
            cfg: Arc::new(cfg),
            store,
            llm,
            tg,
            bot_user_id: 777,
            http: reqwest::Client::new(),
            answers: AtomicU64::new(0),
            rng: Arc::new(std::sync::Mutex::new(rand::rngs::StdRng::seed_from_u64(42))),
            skills: crate::skills::SkillCache::new(),
            texts: Arc::new(crate::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
live: crate::sources::builtin_arc(),
        })
    }

    /// Синхронизация с FIFO-писателем: ack этой записи придёт после всех прежних команд.
    async fn settle(store: &Store) {
        store.append_bot_reply(1, "sync", None, "").await.unwrap();
    }

    /// Ответ модели «как по протоколу». Время — «через два дня», чтобы дата не
    /// протухала и попадала в окно валидации (§9.2: не дальше 366 суток).
    /// Возвращает (json, ожидаемый fire_at).
    fn good_json() -> (String, i64) {
        let when = Utc::now() + chrono::Duration::days(2);
        let json = format!(
            r#"{{"targetTime": "{}", "reminderText": "созвон", "confirmation": "⏰ Окей, напомню про созвон. Держись."}}"#,
            when.to_rfc3339()
        );
        (json, when.timestamp())
    }

    #[tokio::test]
    async fn handle_sets_reminder_and_confirms() {
        let path = temp_db("rem-handle");
        let tg = RecTg::new();
        let (answer, expected_ts) = good_json();
        let ctx = make_ctx(path.clone(), answer, tg.clone()).await;
        let ok = handle(
            &ctx,
            -100,
            "42",
            55,
            9,
            Some("@vasya".into()),
            "сыч напомни завтра в 11:00 созвон",
            None,
        )
        .await
        .unwrap();
        assert!(ok, "корректная формулировка обязана поставить напоминание");
        {
            let out = tg.sent.lock().unwrap();
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].reply_to, Some(55), "подтверждение — реплаем");
            assert_eq!(out[0].thread, Some(42), "подтверждение — в тот же топик");
            assert!(out[0].text.contains("напомню про созвон"));
        }
        settle(&ctx.store).await;
        let due = ctx.store.due_reminders(i64::MAX, 20).await.unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].topic_key, "42", "топик сохранён для доставки");
        assert_eq!(due[0].text, "созвон");
        assert_eq!(due[0].fire_at, expected_ts, "время взято ровно из ответа модели");
        assert_eq!(due[0].username.as_deref(), Some("@vasya"), "имя для строки «⏰ username, напоминаю!»");
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn fallback_parser_takes_json_from_mess() {
        // Модель «рассыпалась»: JSON в ```-обёртке с вступлением — фолбэк обязан вытащить.
        let messy = format!("Держи, я подумал:\n```json\n{}\n```", good_json().0);
        let path = temp_db("rem-fallback");
        let tg = RecTg::new();
        let ctx = make_ctx(path.clone(), messy, tg.clone()).await;
        let ok = handle(&ctx, -100, "general", 1, 9, None, "сыч напомни", Some("Созвон завтра в 11:00"))
            .await
            .unwrap();
        assert!(ok, "фолбэк-парсер обязан найти JSON в тексте");
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn unparsable_time_falls_through_to_answer() {
        let path = temp_db("rem-broken");
        let tg = RecTg::new();
        let ctx = make_ctx(path.clone(), "Я не понял, когда именно напоминать.".to_string(), tg.clone()).await;
        let ok = handle(&ctx, -100, "general", 1, 9, None, "сыч напомни когда-нибудь", None)
            .await
            .unwrap();
        assert!(!ok, "без времени — как у Сыча: в общий ответ");
        assert!(tg.sent.lock().unwrap().is_empty(), "подтверждений быть не должно");
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn tick_delivers_overdue_after_restart_with_thread() {
        // Просроченное в топик 42 + «рестарт» (shutdown+reopen): доставка на первом
        // же тике, с message_thread_id (фикс карты §9), sent_at выставлен.
        let path = temp_db("rem-tick");
        let tg = RecTg::new();
        let ctx = make_ctx(path.clone(), good_json().0, tg.clone()).await;
        ctx.store
            .add_reminder(NewReminder {
                chat_id: -100,
                topic_key: "42".into(),
                user_id: 9,
                username: Some("@vasya".into()),
                fire_at: Utc::now().timestamp() - 3600,
                text: "просроченное".into(),
            })
            .await
            .unwrap();
        settle(&ctx.store).await;
        ctx.store.shutdown().await;
        drop(ctx);
        let ctx = make_ctx(path.clone(), good_json().0, tg.clone()).await;
        tick(&ctx).await;
        {
            let out = tg.sent.lock().unwrap();
            assert_eq!(out.len(), 1, "просроченное доставлено на первом тике после рестарта");
            assert_eq!(out[0].thread, Some(42));
            assert_eq!(out[0].text, "⏰ @vasya, напоминаю!\n\nпросроченное");
            assert!(!out[0].markdown, "доставка — сырым, как у Сыча");
        }
        settle(&ctx.store).await;
        assert!(ctx.store.due_reminders(i64::MAX, 20).await.unwrap().is_empty(), "sent_at выставлен");
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn blocked_user_marks_failed_without_crash() {
        let path = temp_db("rem-blocked");
        let tg = RecTg::new();
        *tg.fail_with.lock().unwrap() = Some("[403] Forbidden: bot was blocked by the user".into());
        let ctx = make_ctx(path.clone(), good_json().0, tg.clone()).await;
        ctx.store
            .add_reminder(NewReminder {
                chat_id: -100,
                topic_key: "general".into(),
                user_id: 9,
                username: Some("@vasya".into()),
                fire_at: 1,
                text: "долгое".into(),
            })
            .await
            .unwrap();
        settle(&ctx.store).await;
        tick(&ctx).await;
        settle(&ctx.store).await;
        tick(&ctx).await; // второй тик: строка уже с failed_reason — брать нечего
        let read = rusqlite::Connection::open(&path).unwrap();
        let (reason, attempts): (Option<String>, i64) = read
            .query_row("SELECT failed_reason, attempts FROM reminders", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert!(reason.is_some(), "блок юзера — failed_reason сразу, не через 10 тиков");
        assert!(reason.unwrap().contains("blocked"));
        assert_eq!(attempts, 1, "после метки строка не трогается");
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn transient_error_burns_ten_attempts_then_fails() {
        let path = temp_db("rem-attempts");
        let tg = RecTg::new();
        *tg.fail_with.lock().unwrap() = Some("error sending request: timeout".into());
        let ctx = make_ctx(path.clone(), good_json().0, tg.clone()).await;
        ctx.store
            .add_reminder(NewReminder {
                chat_id: -100,
                topic_key: "general".into(),
                user_id: 9,
                username: None,
                fire_at: 1,
                text: "упорное".into(),
            })
            .await
            .unwrap();
        settle(&ctx.store).await;
        for _ in 0..12 {
            tick(&ctx).await;
            settle(&ctx.store).await;
        }
        let read = rusqlite::Connection::open(&path).unwrap();
        let (reason, attempts): (Option<String>, i64) = read
            .query_row("SELECT failed_reason, attempts FROM reminders", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(attempts, 10, "рост attempts до лимита, не дальше");
        assert_eq!(reason.as_deref(), Some("попытки исчерпаны (10)"));
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    // ---------- живые доказательства §9.2 (реальная модель) ----------

    /// Прогон: `set -a; . ./.env; set +a; cargo test --lib live_reminder -- --ignored --nocapture`.
    /// ВАЖНО: возвращаем и каталог — убирать надо ЕГО, а не `cfg.db_path.parent()`:
    /// cfg приходит из `.env`, там боевой `data/sych.db`, и один такой cleanup
    /// уже снёс живую папку data/ (18.12.2026, восстановили из fd процесса).
    async fn real_llm(
        tag: &str,
    ) -> (
        Arc<dyn LlmTrait>,
        crate::config::Config,
        Store,
        std::path::PathBuf,
    ) {
        let cfg = crate::config::Config::from_env().expect(".env должен быть загружен");
        let pins = crate::net::parse_pins(&cfg.ip_pins).unwrap();
        let http = crate::net::build_client(&pins).unwrap();
        // тег обязателен: параллельные live-тесты не должны делить одну БД.
        let dir = std::env::temp_dir().join(format!("sych-test-{}-live-{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), cfg.tz).await.unwrap();
        let llm: Arc<dyn LlmTrait> =
            Arc::new(crate::llm::LlmClient::new(http, &cfg, store.clone()));
        (llm, cfg, store, dir)
    }

    /// Живой прогон A.10: «завтра в 11:00 созвон» обязан превратиться в
    /// завтрашний 11:00 по SYCH_TZ (не в 11:00 UTC и не в «через час»).
    #[tokio::test]
    #[ignore = "живой LLM-вызов; прогонять вручную флагом --ignored"]
    async fn live_reminder_parse_zavtra_v_11() {
        let (llm, cfg, store, dir) = real_llm("parse").await;
        let now_str = now_human(&cfg.tz, Utc::now());
        let parsed = crate::llm::roles::parse_reminder(
            &llm,
            &crate::texts::load(std::path::Path::new("config/texts.toml")).expect("texts"),
            &now_str,
            cfg.tz.name(),
            "сыч напомни завтра в 11:00 созвон",
            "",
            -1,
        )
        .await
        .expect("модель обязана отдать JSON");
        let ts = resolve_fire_at(parsed.target_time.as_ref(), cfg.tz)
            .expect("время распарсилось (JSON или фолбэк-парсер)");
        let got = chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0).unwrap();
        let want = cfg
            .tz
            .from_local_datetime(
                &(chrono::Utc::now().date_naive() + chrono::Duration::days(1))
                    .and_hms_opt(11, 0, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap();
        let diff = (got - want.with_timezone(&chrono::Utc)).num_minutes().abs();
        println!(
            "--- parseReminder: fire_at={} (ожидали {}, расхождение {diff} мин), текст «{}», подтверждение «{}»",
            got.to_rfc3339(),
            want.to_rfc3339(),
            parsed.reminder_text,
            parsed.confirmation
        );
        assert!(diff <= 5, "моделю надо поймать «завтра в 11:00» с точностью до 5 мин, {diff}");
        assert!(parsed.reminder_text.contains("созвон") || !parsed.reminder_text.is_empty());
        store.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Живой прогон всей ветки: handle() → INSERT + подтверждение в характере.
    #[tokio::test]
    #[ignore = "живой LLM-вызов; прогонять вручную флагом --ignored"]
    async fn live_reminder_handle_stores_and_confirms() {
        use rand::SeedableRng as _;
        let (llm, cfg, store, dir) = real_llm("handle").await;
        let tg = RecTg::new();
        let ctx = Arc::new(Ctx {
            cfg: Arc::new(cfg),
            store,
            llm,
            tg: tg.clone(),
            bot_user_id: 777,
            http: reqwest::Client::new(),
            answers: AtomicU64::new(0),
            rng: Arc::new(std::sync::Mutex::new(rand::rngs::StdRng::seed_from_u64(1))),
            skills: crate::skills::SkillCache::new(),
            texts: Arc::new(crate::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
live: crate::sources::builtin_arc(),
        });
        let ok = handle(
            &ctx,
            -100,
            "general",
            11,
            9,
            Some("vasya".into()),
            "сыч напомни завтра в 11:00 созвон",
            None,
        )
        .await
        .unwrap();
        assert!(ok, "живая модель обязана поставить напоминание");
        let due = ctx.store.due_reminders(i64::MAX, 10).await.unwrap();
        println!(
            "--- напоминание в БД: text «{}», кому {:?}, когда {}, подтверждение «{}»",
            due[0].text,
            due[0].username,
            chrono::DateTime::<chrono::Utc>::from_timestamp(due[0].fire_at, 0)
                .unwrap()
                .to_rfc3339(),
            tg.sent.lock().unwrap()[0].text
        );
        assert_eq!(due[0].username.as_deref(), Some("@vasya"));
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }

}