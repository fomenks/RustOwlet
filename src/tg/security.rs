//! Security-протокол «Верный оруженосец» / «Хатико» / алерты админу / пересылка
//! чужих ЛС — порт `index.js:77-122` и `logic.js:167-239`.
//!
//! Всё включается только при заданном `ADMIN_USER_ID` (таблица §10: нет id —
//! warn в лог и фичи спят; для smoke-инстанса это штатно). Порядок вызовов в
//! конвейере соответствует Сычу: проверка группы — до любой обработки текста,
//! «Батя ушёл» — сразу, алерт о новом чате и политика ЛС — в начале логики.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::collections::HashMap;

use teloxide::types::Message;

use crate::pipeline::Ctx;
use crate::tg::OutMsg;

/// Результат охранного гейта.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Живём, обрабатываем сообщение дальше.
    Pass,
    /// Протокол отработал (уход/отворот) — конвейер сворачивается.
    Handled,
}

/// Статусы, при которых «Батя рядом» (allowedStatuses из index.js:84).
const PRESENCE_OK: [&str; 3] = ["creator", "administrator", "member"];

/// TTL кэша присутствия админа (60 с, риск §13.6: getChatMember на каждом
/// сообщении убивает rate-limit). Кэшируем только «всё хорошо»: провал — это
/// всегда выход, кэшировать нечего.
const PRESENCE_TTL_SEC: i64 = 60;

fn presence_cache() -> &'static Mutex<HashMap<i64, i64>> {
    static CACHE: OnceLock<Mutex<HashMap<i64, i64>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Охранная проверка перед разбором сообщения. Вызывается в конвейере сразу
/// после инжеста/дедупа (инжест — учёт, он безопасен и до решения о выходе).
pub async fn gate(ctx: &Arc<Ctx>, msg: &Message) -> Decision {
    let Some(admin) = ctx.cfg.admin_user_id else { return Decision::Pass };
    let t = ctx.texts.get();
    let c = &t.chat;

    // === «ХАТИКО»: админ вышел — уходим следом (index.js:115-122) ===
    if let Some(left) = msg.left_chat_member()
        && left.id.0 as i64 == admin
    {
        tracing::info!("админ вышел из чата {} — «Батя ушел», ухожу следом", msg.chat.id.0);
        let _ = ctx
            .tg
            .clone()
            .send(OutMsg {
                chat_id: msg.chat.id.0,
                thread: None,
                reply_to: None,
                text: c.goodbye_admin_left.clone(),
                markdown: false,
            })
            .await;
        ctx.tg.clone().leave_chat(msg.chat.id.0).await;
        return Decision::Handled;
    }

    // === «ОРУЖЕНОСЕЦ»: в любой группе проверяем присутствие админа (index.js:77-113) ===
    if !msg.chat.is_private() {
        match admin_present(ctx, msg.chat.id.0, admin).await {
            Present::Yes => {}
            Present::Absent => {
                tracing::info!("чат {} без админа — прощальная фраза и выход", msg.chat.id.0);
                let phrase = match ctx.pick(&c.goodbyes) {
                    Some(p) => p.clone(),
                    None => {
                        tracing::warn!("goodbyes пусты (texts.toml) — выхожу без фразы");
                        ctx.tg.clone().leave_chat(msg.chat.id.0).await;
                        return Decision::Handled;
                    }
                };
                let _ = ctx
                    .tg
                    .clone()
                    .send(OutMsg {
                        chat_id: msg.chat.id.0,
                        thread: None,
                        reply_to: None,
                        text: phrase.to_string(),
                        markdown: false,
                    })
                    .await;
                ctx.tg.clone().leave_chat(msg.chat.id.0).await;
                return Decision::Handled;
            }
            Present::Unknown(leave_it) => {
                // Ветка catch из index.js:104-113: при «чата нет / бота кикнули / Forbidden»
                // выходим молча; сетевой лаг — продолжаем работать как ни в чём не бывало.
                if leave_it {
                    tracing::warn!("getChatMember({}) сказал, что нас тут не ждут — выхожу", msg.chat.id.0);
                    ctx.tg.clone().leave_chat(msg.chat.id.0).await;
                    return Decision::Handled;
                }
                tracing::debug!("проверка присутствия не удалась (лаг) — работаем дальше");
            }
        }
    }

    // === ЛС чужака: стук админу + отворот-поворот (logic.js:186-218) ===
    if msg.chat.is_private() && msg.chat.id.0 != admin {
        let Some(from) = msg.from.as_ref() else { return Decision::Pass };
        let sender = crate::texts::render(
            &c.dm_sender,
            &[
                ("username", from.username.as_deref().unwrap_or(&c.dm_no_username)),
                ("name", &from.first_name),
            ],
        );
        let text = msg.text().or(msg.caption()).unwrap_or_default();
        let content = if text.trim().is_empty() {
            c.dm_file.clone()
        } else {
            crate::texts::render(&c.dm_text, &[("text", text)])
        };
        let _ = ctx
            .tg
            .clone()
            .send(OutMsg {
                chat_id: admin,
                thread: None,
                reply_to: None,
                text: crate::texts::render(&c.dm_report, &[("sender", &sender), ("content", &content)]),
                markdown: false,
            })
            .await;
        let command = crate::triggers::command_of(text).unwrap_or_default();
        if command != "/start" {
            // Пауза «для реализма» (sleep 1500 + typing у Сыча) — оставляем смысл,
            // не занимая воркера: typing и сразу отворот.
            ctx.tg.clone().typing(msg.chat.id.0, None).await;
            let _ = ctx
                .tg
                .clone()
                .send(OutMsg {
                    chat_id: msg.chat.id.0,
                    thread: None,
                    reply_to: None,
                    text: c.dm_refusal.clone(),
                    markdown: true,
                })
                .await;
            tracing::info!("личка от не-админа: переслал и отвёл");
            return Decision::Handled;
        }
    }

    Decision::Pass
}

enum Present {
    Yes,
    Absent,
    /// getChatMember упал; bool — молча выйти (чата нет/кикнули/Forbidden).
    Unknown(bool),
}

async fn admin_present(ctx: &Arc<Ctx>, chat_id: i64, admin: i64) -> Present {
    let now = chrono::Utc::now().timestamp();
    if let Some(t) = presence_cache().lock().unwrap().get(&chat_id)
        && now - t < PRESENCE_TTL_SEC
    {
        return Present::Yes;
    }
    match ctx.tg.clone().get_chat_member_status(chat_id, admin).await {
        Ok(status) => {
            if PRESENCE_OK.contains(&status.as_str()) {
                presence_cache().lock().unwrap().insert(chat_id, now);
                Present::Yes
            } else {
                tracing::info!("статус админа в {chat_id}: {status} — не участник");
                Present::Absent
            }
        }
        Err(e) => {
            let m = e.to_string().to_lowercase();
            tracing::warn!("ошибка проверки прав в {chat_id}: {e:#}");
            // Порт ветки catch: выходим только когда чата реально нет / кикнули /
            // Forbidden; лаг API — остаёмся. «restricted» в JS не был в allowlist.
            Present::Unknown(
                m.contains("chat not found") || m.contains("kicked") || m.contains("forbidden"),
            )
        }
    }
}

/// Алерт «🔔 НОВЫЙ КОНТАКТ» — порт logic.js:167-190. Зовётся из конвейера,
/// когда чат встречен впервые (проверка has_chat — до инжеста).
pub async fn alert_new_chat(ctx: &Arc<Ctx>, msg: &Message, text: &str) {
    let Some(admin) = ctx.cfg.admin_user_id else { return };
    let t = ctx.texts.get();
    let c = &t.chat;
    let chat_id = msg.chat.id.0;
    if chat_id == admin {
        return; // сам админ себе не стучит
    }
    let title = msg
        .chat
        .title()
        .or_else(|| msg.chat.username())
        .or_else(|| msg.chat.first_name())
        .unwrap_or("Unknown");
    let inviter = msg.from.as_ref().map(|u| {
        crate::texts::render(
            &c.dm_sender,
            &[
                ("username", u.username.as_deref().unwrap_or(&c.dm_no_username)),
                ("name", &u.first_name),
            ],
        )
    });
    let mut alert = crate::texts::render(
        &c.alert_new,
        &[("title", title), ("chat_id", &chat_id.to_string())],
    );
    match (&inviter, msg.chat.is_private()) {
        (Some(who), true) => {
            alert.push_str(&crate::texts::render(&c.alert_wrote, &[("who", who), ("text", text)]))
        }
        (Some(who), false) => {
            let added_bot = msg
                .new_chat_members()
                .is_some_and(|users| users.iter().any(|u| u.id.0 as i64 == ctx.bot_user_id));
            if added_bot {
                alert.push_str(&crate::texts::render(&c.alert_added, &[("who", who)]));
            } else {
                alert.push_str(&crate::texts::render(
                    &c.alert_activated,
                    &[("who", who), ("text", text)],
                ));
            }
        }
        (None, _) => {}
    }
    let _ = ctx
        .tg
        .clone()
        .send(OutMsg { chat_id: admin, thread: None, reply_to: None, text: alert, markdown: false })
        .await;
    tracing::info!("алерт о новом чате {chat_id} отправлен админу");
}

/// Сброс кэша присутствия (тесты; на рестарте процесса кэш пустеет сам).
#[cfg(test)]
pub fn reset_presence_cache() {
    presence_cache().lock().unwrap().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{AskFuture, ChatRequest, Llm, ChatOutcome};
    use crate::tg::{BoxFuture, TgSender};
    use chrono::Utc;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    // ---------- мок-отправитель с настраиваемым статусом ----------

    struct SecTg {
        status: Mutex<Result<String, String>>,
        calls: std::sync::atomic::AtomicUsize,
        left: Mutex<Vec<i64>>,
        sent: Mutex<Vec<OutMsg>>,
        reacted: Mutex<Vec<(i64, i64, String)>>,
    }
    impl SecTg {
        fn ok(status: &str) -> Arc<Self> {
            Arc::new(Self {
                status: Mutex::new(Ok(status.into())),
                calls: Default::default(),
                left: Mutex::new(Vec::new()),
                sent: Mutex::new(Vec::new()),
                reacted: Mutex::new(Vec::new()),
            })
        }
        fn err(msg: &str) -> Arc<Self> {
            let s = SecTg::ok("member");
            *s.status.lock().unwrap() = Err(msg.into());
            s
        }
    }
    impl TgSender for SecTg {
        fn send(self: Arc<Self>, m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>> {
            Box::pin(async move {
                self.sent.lock().unwrap().push(m);
                Ok(Some(1))
            })
        }
        fn typing(self: Arc<Self>, _: i64, _: Option<i32>) -> BoxFuture<()> {
            Box::pin(async {})
        }
        fn fetch_file(self: Arc<Self>, _: String, _: u64) -> BoxFuture<anyhow::Result<Vec<u8>>> {
            Box::pin(async { anyhow::bail!("нет") })
        }
        fn set_reaction(self: Arc<Self>, c: i64, m: i64, e: String) -> BoxFuture<anyhow::Result<()>> {
            Box::pin(async move {
                self.reacted.lock().unwrap().push((c, m, e));
                Ok(())
            })
        }
        fn leave_chat(self: Arc<Self>, chat_id: i64) -> BoxFuture<()> {
            Box::pin(async move {
                self.left.lock().unwrap().push(chat_id);
            })
        }
        fn get_chat_member_status(self: Arc<Self>, _: i64, _: i64) -> BoxFuture<anyhow::Result<String>> {
            Box::pin(async move {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                match self.status.lock().unwrap().as_ref() {
                    Ok(s) => Ok(s.clone()),
                    Err(e) => anyhow::bail!("{e}"),
                }
            })
        }
        fn send_media(self: Arc<Self>, _m: crate::tg::OutMedia) -> BoxFuture<anyhow::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct QuietLlm;
    impl Llm for QuietLlm {
        fn ask(self: Arc<Self>, _r: ChatRequest) -> AskFuture {
            Box::pin(async { Ok(ChatOutcome { text: "ок".into(), finish_reason: Some("stop".into()) }) })
        }
    }

    /// БД каждого теста — в своей директории: `finish` сносит именно её,
    /// и параллельные тесты не делят один файл (проектный паттерн temp_db).
    fn temp_db(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sych-test-{}-sec-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("sych.db")
    }

    async fn ctx_with(tag: &str, tg: Arc<SecTg>, admin: Option<i64>) -> Arc<Ctx> {
        use rand::SeedableRng as _;
        let path = temp_db(tag);
        let mut cfg = crate::config::Config::test_value(path.clone());
        cfg.admin_user_id = admin;
        let store = crate::store::Store::open(&path, cfg.tz).await.unwrap();
        Arc::new(Ctx {
            cfg: Arc::new(cfg),
            store,
            llm: Arc::new(QuietLlm),
            tg,
            bot_user_id: 777,
            http: reqwest::Client::new(),
            answers: AtomicU64::new(0),
            rng: Arc::new(Mutex::new(rand::rngs::StdRng::seed_from_u64(1))),
            skills: crate::skills::SkillCache::new(),
            texts: Arc::new(crate::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
live: crate::sources::builtin_arc(),
        })
    }

    fn msg(v: serde_json::Value) -> Message {
        let mut base = json!({
            "message_id": 5, "date": Utc::now().timestamp(),
            "chat": {"id": -1001, "type": "supergroup", "title": "Группа"},
            "from": {"id": 42, "is_bot": false, "first_name": "Васян", "username": "vasya"},
            "text": "сыч привет",
        });
        for (k, v2) in v.as_object().unwrap() {
            base[k] = v2.clone();
        }
        serde_json::from_value(base).expect("синтетический message парсится")
    }

    async fn finish(ctx: Arc<Ctx>) {
        ctx.store.shutdown().await;
        std::fs::remove_dir_all(ctx.cfg.db_path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn sleeps_without_admin_id() {
        reset_presence_cache();
        let tg = SecTg::ok("left"); // даже «админ вышел» — проверка не дёргается
        let ctx = ctx_with("sleep", tg.clone(), None).await;
        assert_eq!(gate(&ctx, &msg(json!({}))).await, Decision::Pass);
        assert_eq!(tg.calls.load(Ordering::SeqCst), 0, "без ADMIN_USER_ID протокол спит");
        assert!(tg.left.lock().unwrap().is_empty());
        finish(ctx).await;
    }

    #[tokio::test]
    async fn group_without_admin_says_goodbye_and_leaves() {
        reset_presence_cache();
        let tg = SecTg::ok("left");
        let ctx = ctx_with("goodbye", tg.clone(), Some(1)).await;
        assert_eq!(gate(&ctx, &msg(json!({}))).await, Decision::Handled);
        assert_eq!(tg.left.lock().unwrap().as_slice(), &[-1001]);
        {
            let sent = tg.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].text.contains("уёбываю"), "прощальная фраза из списка Сыча");
        }
        finish(ctx).await;
    }

    #[tokio::test]
    async fn admin_present_passes_and_caches() {
        reset_presence_cache();
        let tg = SecTg::ok("administrator");
        let ctx = ctx_with("present", tg.clone(), Some(1)).await;
        let m = msg(json!({"chat": {"id": -2002, "type": "supergroup", "title": "X"}}));
        assert_eq!(gate(&ctx, &m).await, Decision::Pass);
        assert_eq!(gate(&ctx, &m).await, Decision::Pass);
        assert_eq!(tg.calls.load(Ordering::SeqCst), 1, "второй заход — из кэша 60 с");
        finish(ctx).await;
    }

    #[tokio::test]
    async fn api_lag_does_not_leave_but_fatal_error_does() {
        reset_presence_cache();
        let tg = SecTg::err("error sending request: timeout");
        let ctx = ctx_with("lag", tg.clone(), Some(1)).await;
        assert_eq!(gate(&ctx, &msg(json!({}))).await, Decision::Pass, "лаг API — остаёмся");
        assert!(tg.left.lock().unwrap().is_empty());
        finish(ctx).await;

        reset_presence_cache();
        let tg = SecTg::err("Forbidden: bot was kicked from the group chat");
        let ctx = ctx_with("kick", tg.clone(), Some(1)).await;
        assert_eq!(gate(&ctx, &msg(json!({}))).await, Decision::Handled);
        assert_eq!(tg.left.lock().unwrap().as_slice(), &[-1001], "кикнули — выходим молча");
        assert!(tg.sent.lock().unwrap().is_empty());
        finish(ctx).await;
    }

    #[tokio::test]
    async fn hatiko_follows_the_batya() {
        reset_presence_cache();
        let tg = SecTg::ok("creator");
        let ctx = ctx_with("hatiko", tg.clone(), Some(1)).await;
        let m = msg(json!({
            "left_chat_member": {"id": 1, "is_bot": false, "first_name": "Батя"},
            "text": serde_json::Value::Null,
        }));
        assert_eq!(gate(&ctx, &m).await, Decision::Handled);
        let want = ctx.texts.get().chat.goodbye_admin_left.clone();
        assert_eq!(tg.sent.lock().unwrap()[0].text, want);
        assert_eq!(tg.left.lock().unwrap().as_slice(), &[-1001]);
        finish(ctx).await;
    }

    #[tokio::test]
    async fn stranger_dm_forwarded_and_deflected() {
        reset_presence_cache();
        let tg = SecTg::ok("member");
        let ctx = ctx_with("dm", tg.clone(), Some(1)).await;
        let m = msg(json!({
            "chat": {"id": 42, "type": "private", "first_name": "Васян"},
            "text": "сыч, а кто ты",
        }));
        assert_eq!(gate(&ctx, &m).await, Decision::Handled);
        {
            let sent = tg.sent.lock().unwrap();
            assert_eq!(sent[0].chat_id, 1, "сначала стук админу");
            assert!(sent[0].text.contains("📩 ЛС от @vasya"));
            assert_eq!(sent[1].chat_id, 42, "потом отворот юзеру");
            assert!(sent[1].text.contains("только с Админом"));
        }
        finish(ctx).await;
    }

    #[tokio::test]
    async fn stranger_start_passes_after_report() {
        reset_presence_cache();
        let tg = SecTg::ok("member");
        let ctx = ctx_with("start", tg.clone(), Some(1)).await;
        let m = msg(json!({
            "chat": {"id": 42, "type": "private", "first_name": "Васян"},
            "text": "/start",
        }));
        assert_eq!(gate(&ctx, &m).await, Decision::Pass, "/start — как у Сыча: пропускаем");
        assert_eq!(tg.sent.lock().unwrap().len(), 1, "отчёт админу всё равно был");
        finish(ctx).await;
    }

    #[tokio::test]
    async fn admin_dm_passes_silently() {
        reset_presence_cache();
        let tg = SecTg::ok("member");
        let ctx = ctx_with("admin", tg.clone(), Some(1)).await;
        let m = msg(json!({
            "chat": {"id": 1, "type": "private", "first_name": "Батя"},
            "from": {"id": 1, "is_bot": false, "first_name": "Батя"},
            "text": "сыч статус",
        }));
        assert_eq!(gate(&ctx, &m).await, Decision::Pass);
        assert!(tg.sent.lock().unwrap().is_empty(), "на админа не стучим");
        finish(ctx).await;
    }

    #[tokio::test]
    async fn new_chat_alert_ports_sych_format() {
        reset_presence_cache();
        let tg = SecTg::ok("member");
        let ctx = ctx_with("alert", tg.clone(), Some(1)).await;
        // Настоящее сервисное сообщение «добавили бота» приходит БЕЗ text: у
        // teloxide kind — untagged-enum, и текст вытеснил бы new_chat_members.
        let m = msg(json!({
            "text": serde_json::Value::Null,
            "new_chat_members": [{"id": 777, "is_bot": true, "first_name": "Сыч"}],
        }));
        alert_new_chat(&ctx, &m, "сыч привет").await;
        {
            let sent = tg.sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].chat_id == 1);
            assert!(sent[0].text.contains("НОВЫЙ КОНТАКТ"));
            assert!(sent[0].text.contains("Меня добавил: @vasya"), "АЛЕРТ: {:?}", sent[0].text);
        }
        finish(ctx).await;
    }
}
