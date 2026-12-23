//! Интеграционные тесты М1 (приёмка §12): синтетические Telegram-апдейты проходят
//! весь конвейер (`pipeline::process_message`) с мок-LLM и мок-отправителем на
//! настоящей SQLite. Проверяются порядок узлов, гейты и стойкость к рестарту.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde_json::json;
use teloxide::types::Message;

use sych_rs::config::{Config, Effort};
use sych_rs::llm::{AskFuture, ChatOutcome, ChatRequest, Llm, Role};
use sych_rs::pipeline::{self, Ctx};
use sych_rs::store::{LlmCallLog, Store};
use sych_rs::tg::{MediaKind, OutMedia, OutMsg, TgSender};

const BOT_ID: i64 = 999;

// ---------- Мок LLM ----------

/// Отдаёт по роли следующий ответ из сценария; очередь пуста — повторяет последний.
struct MockLlm {
    script: Mutex<HashMap<String, VecDeque<String>>>,
    asked: Mutex<Vec<ChatRequest>>,
}

impl MockLlm {
    fn new(pairs: &[(&str, &[&str])]) -> Arc<Self> {
        let mut m = HashMap::new();
        for (role, answers) in pairs {
            m.insert(
                role.to_string(),
                answers.iter().map(|s| s.to_string()).collect(),
            );
        }
        Arc::new(Self {
            script: Mutex::new(m),
            asked: Mutex::new(Vec::new()),
        })
    }

    fn asked_requests(&self) -> Vec<sych_rs::llm::ChatRequest> {
        self.asked.lock().unwrap().clone()
    }

    fn count_asked(&self, role: &str) -> usize {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.role.as_str() == role)
            .count()
    }

    /// Задать сценарий роли после сборки (динамические строки — пути к файлам
    /// песочницы — в статические срезы `new` не затолкать).
    fn preset(&self, role: &str, answers: &[String]) {
        self.script
            .lock()
            .unwrap()
            .insert(role.to_string(), answers.iter().cloned().collect());
    }
}

impl Llm for MockLlm {
    fn ask(self: Arc<Self>, req: ChatRequest) -> AskFuture {
        Box::pin(async move {
            self.asked.lock().unwrap().push(req.clone());
            let key = req.role.as_str().to_string();
            let mut script = self.script.lock().unwrap();
            let q = script.entry(key).or_default();
            let text = if q.len() > 1 {
                q.pop_front().unwrap()
            } else if let Some(last) = q.front() {
                last.clone()
            } else {
                "МОЛЧУ".to_string()
            };
            Ok(ChatOutcome {
                text,
                finish_reason: Some("stop".into()),
            })
        })
    }
}

// ---------- Мок отправителя ----------

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Детерминированный жребий для Ctx (приёмка M3): монетка/реакции предсказуемы.
fn seeded_rng() -> Arc<Mutex<rand::rngs::StdRng>> {
    use rand::SeedableRng as _;
    Arc::new(Mutex::new(rand::rngs::StdRng::seed_from_u64(0xC01B)))
}

/// Накопитель исходящих сообщений + счётчик typing-сердцебиений.
struct MockTg {
    sent: Mutex<Vec<OutMsg>>,
    media: Mutex<Vec<OutMedia>>,
    /// Файлы «на скачивание»: file_id → байты (медиа-ветка [21.5] с inbox).
    files: Mutex<HashMap<String, Vec<u8>>>,
    typing_calls: AtomicUsize,
    next_id: AtomicI64,
    reactions: Mutex<Vec<(i64, i64, String)>>,
    left: Mutex<Vec<i64>>,
}

impl MockTg {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            media: Mutex::new(Vec::new()),
            files: Mutex::new(HashMap::new()),
            typing_calls: AtomicUsize::new(0),
            next_id: AtomicI64::new(5000),
            reactions: Mutex::new(Vec::new()),
            left: Mutex::new(Vec::new()),
        })
    }

    fn texts(&self) -> Vec<String> {
        self.sent.lock().unwrap().iter().map(|m| m.text.clone()).collect()
    }

    /// Положить файл, который fetch_file отдаст по file_id (входящее медиа).
    fn with_file(self: &Arc<Self>, file_id: &str, bytes: &[u8]) {
        self.files.lock().unwrap().insert(file_id.to_string(), bytes.to_vec());
    }

    /// Перехваченные медиа (контракт ATTACH): вид, имя, подпись и байты.
    fn media(&self) -> Vec<OutMedia> {
        self.media.lock().unwrap().clone()
    }

    fn media_kinds(&self) -> Vec<MediaKind> {
        self.media().iter().map(|m| m.kind).collect()
    }
}

impl TgSender for MockTg {
    fn send(self: Arc<Self>, m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(m);
            Ok(Some(self.next_id.fetch_add(1, Ordering::SeqCst)))
        })
    }

    fn typing(self: Arc<Self>, _chat_id: i64, _thread: Option<i32>) -> BoxFuture<()> {
        Box::pin(async move {
            self.typing_calls.fetch_add(1, Ordering::SeqCst);
        })
    }

    fn fetch_file(self: Arc<Self>, file_id: String, _max_bytes: u64) -> BoxFuture<anyhow::Result<Vec<u8>>> {
        // Медиа в интеграционных сценариях задаётся через with_file; прочее —
        // честная ошибка скачивания (ветка MediaFlow::Failed).
        let found = self.files.lock().unwrap().get(&file_id).cloned();
        Box::pin(async move {
            match found {
                Some(b) => Ok(b),
                None => anyhow::bail!("в MockTg файла {file_id} нет"),
            }
        })
    }

    fn set_reaction(self: Arc<Self>, chat_id: i64, message_id: i64, emoji: String) -> BoxFuture<anyhow::Result<()>> {
        Box::pin(async move {
            self.reactions.lock().unwrap().push((chat_id, message_id, emoji));
            Ok(())
        })
    }

    fn leave_chat(self: Arc<Self>, chat_id: i64) -> BoxFuture<()> {
        Box::pin(async move {
            self.left.lock().unwrap().push(chat_id);
        })
    }

    fn get_chat_member_status(self: Arc<Self>, _: i64, _: i64) -> BoxFuture<anyhow::Result<String>> {
        // Security-протокол в интеграционных сценариях спит (ADMIN_USER_ID нет).
        Box::pin(async { anyhow::bail!("в MockTg статусов нет") })
    }

    fn send_media(self: Arc<Self>, m: OutMedia) -> BoxFuture<anyhow::Result<()>> {
        Box::pin(async move {
            self.media.lock().unwrap().push(m);
            Ok(())
        })
    }
}

// ---------- Синтетические апдейты ----------

/// Message из «сырого» telegram JSON — ровно то, что teloxide получит от long-poll.
fn msg(v: serde_json::Value) -> Message {
    serde_json::from_value(v).expect("синтетическое сообщение должно парситься teloxide-типами")
}

fn user(id: i64) -> serde_json::Value {
    json!({"id": id, "is_bot": false, "first_name": "Иван", "username": "ivan"})
}

fn chat_group() -> serde_json::Value {
    json!({"id": -1001, "type": "group", "title": "Тестовый чат"})
}

/// Обычное текстовое сообщение в группу от Ивана, «сейчас».
fn text_msg(message_id: i64, text: &str) -> Message {
    msg(json!({
        "message_id": message_id,
        "date": Utc::now().timestamp(),
        "chat": chat_group(),
        "from": user(7),
        "text": text,
    }))
}

/// Голосовое сообщение (в M1 — только заглушка).
fn voice_msg(message_id: i64) -> Message {
    msg(json!({
        "message_id": message_id,
        "date": Utc::now().timestamp(),
        "chat": chat_group(),
        "from": user(7),
        // teloxide-core 0.13 требует mime_type у Voice (Option+serde(with) без
        // default — крейт делает поле обязательным), см. docs/03-otkloneniya.md.
        "voice": {"file_id": "v1", "file_unique_id": "uv1", "duration": 3, "mime_type": "audio/ogg"},
    }))
}

/// Реплай на сообщение бота — обращение без триггер-слова.
fn reply_to_bot_msg(message_id: i64, text: &str) -> Message {
    msg(json!({
        "message_id": message_id,
        "date": Utc::now().timestamp(),
        "chat": chat_group(),
        "from": user(7),
        "reply_to_message": {
            "message_id": 100,
            "date": Utc::now().timestamp(),
            "chat": chat_group(),
            "from": {"id": BOT_ID, "is_bot": true, "first_name": "Сыч", "username": "sych_test_bot"},
            "text": "предыдущий ответ Сыча",
        },
        "text": text,
    }))
}

// ---------- Сборка контекста ----------

fn test_config(path: PathBuf, p_prob: f64) -> Config {
    Config {
        telegram_token: "999:TEST".into(),
        openai_base_url: "http://127.0.0.1:1/v1".into(),
        openai_api_keys: vec!["k".into()],
        llm_model: "test-model".into(),
        admin_user_id: None,
        tz: chrono_tz::Europe::Moscow,
        ip_pins: String::new(),
        db_path: path,
        effort_answer: Effort::None,
        effort_archive: Effort::Low,
        llm_json_mode: sych_rs::config::JsonMode::Auto,
        p_prob,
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
        // Базы net-find: боевые дефолты; сценарии net-find подставляют
        // локальную заглушку явно (офлайн-контур, сеть в тестах не нужна).
        // Цепочку источников сценарии сужают под свои заглушки, иначе
        // ротация дёрнет боевые Openverse/Bing.
        find_ddg_base: sych_rs::config::DEFAULT_FIND_DDG_BASE.into(),
        find_base: sych_rs::config::DEFAULT_FIND_BASE.into(),
        find_sources: sych_rs::config::DEFAULT_FIND_SOURCES.into(),
        find_stub: String::new(),
        reflex_every: 1,
        systemd_unit: "sych-rs-it".into(),
        restart_cmd: String::new(),
        // Файла заведомо нет — инструкции в интеграционных сценариях не участвуют.
        instructions_path: std::env::temp_dir().join(format!(
            "sych-it-instructions-{}.json",
            std::process::id()
        )),
        // Каталог навыков: по умолчанию заведомо пуст (сценарии skills
        // подставляют свой временный каталог явно).
        skills_path: std::env::temp_dir().join(format!(
            "sych-it-skills-{}.absent",
            std::process::id()
        )),
        // Exec в интеграции включён: bash исполняется только у fixture-навыков
        // с exec:true, которых в прочих сценариях нет.
        skill_exec: true,
        skill_exec_timeout: 10,
        // Тексты — боевой файл репо (cargo test идёт из корня крейта).
        texts_path: PathBuf::from("config/texts.toml"),
        media_out: true,
        media_out_max_mb: 50,
        media_out_dirs: String::new(),
        media_tmp_ttl_hours: 24,
    }
}

fn db_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("sych-it-{}-{}.db", tag, std::process::id()))
}

async fn mk_ctx(tag: &str, p_prob: f64, llm: Arc<MockLlm>, tg: Arc<MockTg>) -> Arc<Ctx> {
    mk_ctx_full(tag, p_prob, 0.0, llm, tg).await
}

/// Тот же конвейер, но с настроенной вероятностью реакции (M3, §12 приёмка).
async fn mk_ctx_full(
    tag: &str,
    p_prob: f64,
    p_react: f64,
    llm: Arc<MockLlm>,
    tg: Arc<MockTg>,
) -> Arc<Ctx> {
    let path = db_path(tag);
    let _ = std::fs::remove_file(&path);
    // Замок <db>.lock от предыдущего упавшего прогона теста тоже снимаем.
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let _ = std::fs::remove_file(PathBuf::from(&lock_os));
    let store = Store::open(&path, chrono_tz::Europe::Moscow)
        .await
        .expect("открыть временную БД");
    let mut cfg = test_config(path, p_prob);
    cfg.p_react = p_react;
    Arc::new(Ctx {
        cfg: Arc::new(cfg),
        store,
        llm,
        tg,
        bot_user_id: BOT_ID,
        http: reqwest::Client::new(),
        answers: std::sync::atomic::AtomicU64::new(0),
        rng: seeded_rng(),
        skills: sych_rs::skills::SkillCache::new(),
        texts: Arc::new(sych_rs::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
live: sych_rs::sources::builtin_arc(),
    })
}

// ---------- Сценарии приёмки ----------

/// §12: повторный update того же сообщения не порождает второй ответ.
#[tokio::test]
async fn dedup_second_update_ignored() {
    let llm = MockLlm::new(&[("answer", &["ок"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("dedup", 0.0, llm.clone(), tg.clone()).await;

    let m = text_msg(1, "сыч привет");
    pipeline::process_message(ctx.clone(), m.clone()).await;
    pipeline::process_message(ctx.clone(), m).await;

    assert_eq!(tg.texts(), vec!["ок"], "второй update обязан проглотиться");
    assert_eq!(llm.count_asked("answer"), 1);
    ctx.store.shutdown().await;
}

/// Сообщения старше 2 минут не попадают ни в ответ, ни в ленту (§5 шаг 1).
#[tokio::test]
async fn stale_message_dropped_before_ingest() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let ctx = mk_ctx("stale", 0.0, llm.clone(), tg.clone()).await;

    let old = msg(json!({
        "message_id": 42,
        "date": Utc::now().timestamp() - 300,
        "chat": chat_group(),
        "from": user(7),
        "text": "сыч привет",
    }));
    pipeline::process_message(ctx.clone(), old).await;

    assert!(tg.sent.lock().unwrap().is_empty());
    assert_eq!(ctx.store.message_count(Some(-1001)).await.unwrap(), 0);
    ctx.store.shutdown().await;
}

/// /mute глушит всё, кроме команд; повторный /mute возвращает к жизни (§5 шаг 14).
#[tokio::test]
async fn mute_blocks_answers_but_not_commands() {
    let llm = MockLlm::new(&[("answer", &["жив"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("mute", 0.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "/mute")).await;
    assert!(tg.texts()[0].contains("молчу"), "первый /mute — «Окей молчу»");

    // Замученный топик: обращение игнорируется, но сообщение сохраняется в ленту.
    pipeline::process_message(ctx.clone(), text_msg(2, "сыч привет")).await;
    assert_eq!(tg.texts().len(), 1, "в муте отвечать нельзя");
    assert_eq!(ctx.store.message_count(Some(-1001)).await.unwrap(), 2);

    // Незнакомая slash-строка в муте — тоже игнор (она не команда, но мут сильнее).
    pipeline::process_message(ctx.clone(), text_msg(3, "/не_команда сыч")).await;
    assert_eq!(tg.texts().len(), 1);

    pipeline::process_message(ctx.clone(), text_msg(4, "/mute")).await;
    assert_eq!(tg.texts().len(), 2);
    assert!(tg.texts()[1].contains("Я тут"));

    pipeline::process_message(ctx.clone(), text_msg(5, "сыч привет")).await;
    assert_eq!(tg.texts().len(), 3);
    assert_eq!(tg.texts()[2], "жив");
    ctx.store.shutdown().await;
}

/// /reset обнуляет ленту чата (§5 команды).
#[tokio::test]
async fn reset_clears_history() {
    let llm = MockLlm::new(&[("answer", &["помню"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("reset", 0.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч привет")).await;
    assert_eq!(ctx.store.message_count(Some(-1001)).await.unwrap(), 2); // юзер + Сыч

    pipeline::process_message(ctx.clone(), text_msg(2, "/reset")).await;
    assert_eq!(ctx.store.message_count(Some(-1001)).await.unwrap(), 0);
    assert!(tg.texts().last().unwrap().contains("забыл"));
    ctx.store.shutdown().await;
}

/// «сыч стата» — точная строка: отчёт по llm_calls за сегодня (§8.3), без LLM-вызова.
#[tokio::test]
async fn stats_report_from_llm_calls() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let ctx = mk_ctx("stata", 0.0, llm.clone(), tg.clone()).await;

    let log = |role: &str, ok: bool| LlmCallLog {
        role: role.into(),
        model: "test-model".into(),
        key_idx: 0,
        ok,
        http_status: None,
        finish_reason: None,
        prompt_tokens: Some(100),
        completion_tokens: Some(20),
        reasoning_tokens: None,
        latency_ms: Some(900),
        chat_id: Some(-1001),
        error: None,
    };
    ctx.store.log_llm_call(log("answer", true));
    ctx.store.log_llm_call(log("answer", false));
    ctx.store.log_llm_call(log("should_answer", true));

    // Репорт читается после ingest этого же сообщения: единый FIFO-писатель
    // гарантирует, что все три llm_calls уже закоммичены к моменту запроса статистики.
    pipeline::process_message(ctx.clone(), text_msg(1, "сыч стата")).await;
    let report = tg.texts().pop().unwrap();
    assert!(report.contains("answer"), "{report}");
    assert!(report.contains("should_answer"), "{report}");
    assert!(
        report.contains("🟢1 🔴1") || (report.contains("🟢1") && report.contains("🔴1")),
        "{report}"
    );
    assert_eq!(llm.count_asked("answer"), 0, "стата не дёргает LLM");

    // «сыч статистика» — тот же точный триггер, а «просто стата» — нет.
    pipeline::process_message(ctx.clone(), text_msg(2, "Сыч Статистика")).await;
    assert_eq!(tg.texts().len(), 2);
    pipeline::process_message(ctx.clone(), text_msg(3, "стата")).await;
    assert_eq!(tg.texts().len(), 2);
    ctx.store.shutdown().await;
}

/// Жребий p_prob=1 + YES/NO-гейт «YES» — спонтанно влезаем в разговор (§5 20-21).
#[tokio::test]
async fn gate_yes_answers() {
    let llm = MockLlm::new(&[
        ("should_answer", &["YES"]),
        ("answer", &["влез в разговор"]),
    ]);
    let tg = MockTg::new();
    let ctx = mk_ctx("gate-yes", 1.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "привет как жизнь")).await;
    assert_eq!(tg.texts(), vec!["влез в разговор"]);
    assert_eq!(llm.count_asked("should_answer"), 1);
    // Спонтанный ответ тоже реплаем на сообщение — как Сыч (reply_parameters).
    assert_eq!(tg.sent.lock().unwrap()[0].reply_to, Some(1));
    ctx.store.shutdown().await;
}

/// Тот же гейт с NO — полная тишина.
#[tokio::test]
async fn gate_no_stays_silent() {
    let llm = MockLlm::new(&[("should_answer", &["NO"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("gate-no", 1.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "привет как жизнь")).await;
    assert!(tg.sent.lock().unwrap().is_empty());
    assert_eq!(llm.count_asked("answer"), 0);
    ctx.store.shutdown().await;
}

/// p_prob = 0 — жребий не играется, гейт не дёргается вовсе; короткие фразы — тоже.
#[tokio::test]
async fn zero_probability_skips_gate() {
    let llm = MockLlm::new(&[("should_answer", &["YES"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("p0", 0.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "привет как жизнь")).await;
    assert!(tg.sent.lock().unwrap().is_empty());
    assert_eq!(llm.count_asked("should_answer"), 0);

    // Даже при p=1 короткое (<10 символов) сообщение не проходит порог длины.
    let tg2 = MockTg::new();
    let ctx2 = mk_ctx("p0-short", 1.0, llm.clone(), tg2.clone()).await;
    pipeline::process_message(ctx2.clone(), text_msg(1, "ясно")).await;
    assert!(tg2.sent.lock().unwrap().is_empty());
    assert_eq!(llm.count_asked("should_answer"), 0);

    ctx.store.shutdown().await;
    ctx2.store.shutdown().await;
}

/// Ответ длиннее 4000 символов режется на чанки (порт чанкования Сыча).
#[tokio::test]
async fn long_answer_is_chunked() {
    let long = "ы".repeat(4500);
    let llm = MockLlm::new(&[("answer", &[&long])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("chunk", 0.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч расскажи долго")).await;
    let (n_chunks, sizes, joined_len) = {
        let sent = tg.sent.lock().unwrap();
        (
            sent.len(),
            sent.iter().map(|m| m.text.chars().count()).collect::<Vec<_>>(),
            sent.iter().map(|m| m.text.chars().count()).sum::<usize>(),
        )
    };
    assert_eq!(n_chunks, 2, "4500 символов — два чанка");
    assert!(sizes.iter().all(|&n| n <= 4000));
    assert_eq!(joined_len, 4500);
    ctx.store.shutdown().await;
}

/// Реплай на сообщение бота — обращение без триггер-слова (паритет с Сычом).
#[tokio::test]
async fn reply_to_bot_counts_as_direct() {
    let llm = MockLlm::new(&[("answer", &["отвечаю на реплай"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("repl", 0.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), reply_to_bot_msg(2, "а подробнее?")).await;
    assert_eq!(tg.texts(), vec!["отвечаю на реплай"]);
    assert_eq!(llm.count_asked("should_answer"), 0, "реплай минует гейт");
    assert!(tg.typing_calls.load(Ordering::SeqCst) >= 1, "обращение печатает");
    ctx.store.shutdown().await;
}

/// Войс отвечает persona-заглушкой даже в замученном топике — порядок как у Сыча
/// (logic.js:241-290 до проверки мута).
#[tokio::test]
async fn voice_stub_replies_even_when_muted() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let ctx = mk_ctx("voice", 0.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "/mute")).await;
    pipeline::process_message(ctx.clone(), voice_msg(2)).await;

    let texts = tg.texts();
    assert_eq!(texts.len(), 2, "на войс отвечаем даже в муте");
    assert!(!texts[1].is_empty());
    let reply_to = tg.sent.lock().unwrap()[1].reply_to;
    assert_eq!(
        reply_to,
        Some(2),
        "заглушка — реплаем на войс (getVoiceOptions)"
    );
    ctx.store.shutdown().await;
}

/// §12 п.6: история переживает рестарт — после закрытия и повторного открытия БД
/// количество и содержимое сообщений не меняются, промпт помнит прошлую жизнь.
#[tokio::test]
async fn history_survives_restart_pipeline_level() {
    let llm = MockLlm::new(&[("answer", &["первое помню", "второе помню"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("restart", 0.0, llm.clone(), tg.clone()).await;

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч запомни первый")).await;
    pipeline::process_message(ctx.clone(), text_msg(2, "сыч запомни второй")).await;
    let before = ctx.store.message_count(Some(-1001)).await.unwrap();
    assert_eq!(before, 4); // 2 юзера + 2 ответа Сыча

    // «Рестарт»: закрываем писателя, открываем Store заново по тому же файлу.
    let path = ctx.cfg.db_path.clone();
    ctx.store.shutdown().await;
    drop(ctx);

    let store2 = Store::open(&path, chrono_tz::Europe::Moscow)
        .await
        .expect("повторное открытие БД");
    assert_eq!(
        store2.message_count(Some(-1001)).await.unwrap(),
        before,
        "счётчик не должен плясать после рестарта"
    );
    let h = store2.history(-1001, "general", 10).await.unwrap();
    assert_eq!(h.len(), 4);
    assert_eq!(h[1].0, "Сыч");
    assert!(h[1].1.contains("первое помню"));
    assert!(h[3].1.contains("второе помню"));

    // И на свежем Store промпт собирается из истории прошлой жизни.
    let llm2 = MockLlm::new(&[("answer", &["ага, вижу историю"])]);
    let tg2 = MockTg::new();
    let ctx2 = Arc::new(Ctx {
        cfg: Arc::new(test_config(path.clone(), 0.0)),
        store: store2,
        llm: llm2.clone(),
        tg: tg2.clone(),
        bot_user_id: BOT_ID,
        http: reqwest::Client::new(),
        answers: std::sync::atomic::AtomicU64::new(0),
        rng: seeded_rng(),
        skills: sych_rs::skills::SkillCache::new(),
        texts: Arc::new(sych_rs::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
live: sych_rs::sources::builtin_arc(),
    });
    pipeline::process_message(ctx2.clone(), text_msg(3, "сыч что я говорил?")).await;
    let user_prompt = llm2
        .asked
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer-вызов должен состояться")
        .user
        .clone();
    assert!(
        user_prompt.contains("первое помню"),
        "история из прошлой жизни обязана попасть в промпт"
    );
    ctx2.store.shutdown().await;
    let _ = std::fs::remove_file(&path);
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let _ = std::fs::remove_file(PathBuf::from(&lock_os));
}

// ---------- M3: фичи, реакции, напоминания через конвейер ----------

/// Реплика второго участника — для «кто из нас».
fn msg_from(message_id: i64, id: i64, username: &str, first: &str, text: &str) -> Message {
    msg(json!({
        "message_id": message_id,
        "date": Utc::now().timestamp(),
        "chat": chat_group(),
        "from": {"id": id, "is_bot": false, "first_name": first, "username": username},
        "text": text,
    }))
}

/// Ждём fire-and-forget ветку (реакция) — не sleeping-тест, а опрос с потолком.
async fn wait_until(timeout_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..timeout_ms / 20 {
        if cond() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    cond()
}

/// §12: «сыч кинь монетку» → жребий из ctx.rng + флейвор A.9, ответ одним сообщением.
#[tokio::test]
async fn coin_branch_uses_seeded_rng_and_flavor() {
    let llm = MockLlm::new(&[("flavor", &["🪙 Монета сказала: да."])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-coin", 0.0, llm.clone(), tg.clone()).await;
    pipeline::process_message(ctx.clone(), text_msg(1, "сыч кинь монетку")).await;

    assert_eq!(tg.texts(), vec!["🪙 Монета сказала: да."]);
    assert_eq!(llm.count_asked("answer"), 0, "фича не гонит общий ответ");
    let asked = llm.asked_requests();
    let flavor = asked.iter().find(|r| r.role.as_str() == "flavor").expect("flavor-вызов");
    assert!(
        flavor.user.contains("ОРЁЛ") || flavor.user.contains("РЕШКА"),
        "в промпт флейвора попадает результат жребия: {}",
        flavor.user
    );
    ctx.store.shutdown().await;
}

/// Детерминированность жребия (приёмка M3): тот же сид → тот же результат.
#[tokio::test]
async fn coin_roll_is_deterministic_for_the_same_seed() {
    let mut results: Vec<String> = Vec::new();
    for tag in ["m3-coin-a", "m3-coin-b"] {
        let llm = MockLlm::new(&[("flavor", &["ok"])]);
        let tg = MockTg::new();
        let ctx = mk_ctx(tag, 0.0, llm.clone(), tg.clone()).await;
        pipeline::process_message(ctx.clone(), text_msg(1, "сыч кинь монетку")).await;
        let asked = llm.asked_requests();
        results.push(
            asked
                .iter()
                .find(|r| r.role.as_str() == "flavor")
                // Промпт вставляет результат в фразу, ищем маркер подстрокой.
                .map(|r| {
                    if r.user.contains("ОРЁЛ") {
                        "ОРЁЛ"
                    } else if r.user.contains("РЕШКА") {
                        "РЕШКА"
                    } else {
                        ""
                    }
                    .to_string()
                })
                .unwrap_or_default(),
        );
        ctx.store.shutdown().await;
    }
    assert_eq!(results[0], results[1], "сид 0xC01B обязан давать один и тот же жребий");
    assert!(!results[0].is_empty(), "жребий вообще состоялся");
}

/// «сыч число 5-90» — число строго в диапазоне, из того же ctx.rng.
#[tokio::test]
async fn number_branch_stays_in_range() {
    let llm = MockLlm::new(&[("flavor", &["выпало 42"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-number", 0.0, llm.clone(), tg.clone()).await;
    pipeline::process_message(ctx.clone(), text_msg(1, "сыч число 5-90")).await;

    let asked = llm.asked_requests();
    let flavor = asked.iter().find(|r| r.role.as_str() == "flavor").expect("flavor-вызов");
    let n: i64 = flavor
        .user
        .split_whitespace()
        .find_map(|w| w.trim_matches(|c: char| !c.is_ascii_digit()).parse::<i64>().ok())
        .expect("в промпте есть число");
    assert!((5..=90).contains(&n), "число {n} вне запрошенного 5-90");
    assert_eq!(tg.texts(), vec!["выпало 42"]);
    ctx.store.shutdown().await;
}

/// «кто из нас» берёт ONLY chat_members; пустой чат — честная фраза, без LLM.
#[tokio::test]
async fn who_branch_picks_only_known_members() {
    // Пустой пул (чата нет в базе) — конвейер в этот путь не заходит: инжест
    // заводит отправителя до ветки «кто из нас», как и у Сыча. Проверяем сам
    // источник выборки — он пуст для незнакомому чату, и тогда фраза-заглушка.
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-who-empty", 0.0, llm.clone(), tg.clone()).await;
    assert!(ctx.store.chat_member_names(-777).await.unwrap().is_empty());
    assert_eq!(ctx.pick(&ctx.store.chat_member_names(-777).await.unwrap()), None);
    ctx.store.shutdown().await;

    // Чат с двумя участниками: выбор — из их имён.
    let llm = MockLlm::new(&[("flavor", &["конечно, @ivan"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-who", 0.0, llm.clone(), tg.clone()).await;
    pipeline::process_message(ctx.clone(), msg_from(1, 7, "ivan", "Иван", "привет всем")).await;
    pipeline::process_message(ctx.clone(), msg_from(2, 8, "maria", "Мария", "привет-привет")).await;
    tg.sent.lock().unwrap().clear();
    pipeline::process_message(ctx.clone(), msg_from(3, 8, "maria", "Мария", "сыч кто из нас лучший")).await;

    let asked = llm.asked_requests();
    let flavor = asked.iter().find(|r| r.role.as_str() == "flavor").expect("flavor-вызов");
    assert!(
        flavor.user.contains("@ivan") || flavor.user.contains("@maria"),
        "выбор только из знакомых участников: {}",
        flavor.user
    );
    assert_eq!(tg.texts(), vec!["конечно, @ivan"]);
    ctx.store.shutdown().await;
}

/// 7%-джокер: гейт сказал NO, но жребий реакции выпал → setMessageReaction ушёл.
#[tokio::test]
async fn reaction_fires_when_answer_gate_says_no() {
    let llm = MockLlm::new(&[("should_answer", &["NO"]), ("reaction", &["🔥"])]);
    let tg = MockTg::new();
    // p_react = 1.0 — жребий реакции гарантирован (детерминированность приёмки).
    let ctx = mk_ctx_full("m3-react", 1.0, 1.0, llm.clone(), tg.clone()).await;
    pipeline::process_message(ctx.clone(), text_msg(1, "давайте жить дружно и писать тесты")).await;

    let fired = wait_until(2000, || !tg.reactions.lock().unwrap().is_empty()).await;
    assert!(fired, "реакция обязана уйти в Telegram");
    assert_eq!(tg.reactions.lock().unwrap()[0], (-1001, 1, "🔥".to_string()));
    assert!(tg.sent.lock().unwrap().is_empty(), "ответа при NO не было");
    ctx.store.shutdown().await;
}

/// Реакция не положена коротким репликам и реплаям боту (порт условий logic.js:480).
#[tokio::test]
async fn reaction_skips_short_text_and_replies_to_bot() {
    let llm = MockLlm::new(&[("should_answer", &["NO"]), ("reaction", &["🔥"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx_full("m3-react-off", 1.0, 1.0, llm.clone(), tg.clone()).await;
    pipeline::process_message(ctx.clone(), text_msg(1, "ок")).await;
    pipeline::process_message(ctx.clone(), reply_to_bot_msg(2, "короткий ответ боту")).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(tg.reactions.lock().unwrap().is_empty(), "реакций быть не должно");
    ctx.store.shutdown().await;
}

/// §9.2 сквозь конвейер: «сыч напомни …» → INSERT reminders + подтверждение,
/// и НИКАКОГО общего ответа (ветка завершает обработку).
#[tokio::test]
async fn remind_branch_stores_reminder_and_confirms() {
    let when = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
    let canned = format!(
        r#"{{"targetTime": "{when}", "reminderText": "созвон", "confirmation": "⏰ Понял, напомню про созвон."}}"#
    );
    let llm = MockLlm::new(&[("parse_reminder", &[canned.as_str()])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-remind", 0.0, llm.clone(), tg.clone()).await;
    pipeline::process_message(ctx.clone(), text_msg(7, "сыч напомни завтра в 11:00 про созвон")).await;

    assert_eq!(tg.texts(), vec!["⏰ Понял, напомню про созвон."]);
    assert_eq!(llm.count_asked("answer"), 0, "напоминание завершает обработку");
    let due = ctx.store.due_reminders(i64::MAX, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].text, "созвон");
    assert_eq!(due[0].username.as_deref(), Some("@ivan"), "имя для «⏰ username»");
    ctx.store.shutdown().await;
}

/// Тикер разносит напоминание: доставка «⏰ …» в тот же чат/топик и отметка sent.
#[tokio::test]
async fn reminder_tick_delivers_and_marks_sent() {
    use sych_rs::reminders;
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-remind-tick", 0.0, llm.clone(), tg.clone()).await;
    ctx.store
        .add_reminder(sych_rs::store::NewReminder {
            chat_id: -1001,
            topic_key: "general".into(),
            user_id: 7,
            username: Some("@ivan".into()),
            fire_at: chrono::Utc::now().timestamp() - 5,
            text: "полить кот".into(),
        })
        .await
        .unwrap();
    reminders::tick(&ctx).await;
    // Отметка sent летит в FIFO-писатель огнём-и-забываем: синхронизируемся
    // через ack записанный следом командой.
    ctx.store.append_bot_reply(-1001, "general", None, "sync").await.unwrap();

    let texts = tg.texts();
    assert_eq!(texts.len(), 1, "доставлено одно напоминание");
    assert!(texts[0].contains("⏰ @ivan, напоминаю!"), "формат как у Сыча: {}", texts[0]);
    assert!(texts[0].contains("полить кот"));
    assert_eq!(ctx.store.due_reminders(i64::MAX, 10).await.unwrap().len(), 0, "повтора не будет");
    ctx.store.shutdown().await;
}

/// Паритет с оригиналом (logic.js:121-122, config.js:30): в личке без слова
/// «сыч» бот молчит — это фича, а не баг.
#[tokio::test]
async fn dm_without_trigger_stays_silent() {
    let llm = MockLlm::new(&[("answer", &["не должен состояться"])]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-dm-silent", 0.0, llm.clone(), tg.clone()).await;
    pipeline::process_message(
        ctx.clone(),
        msg(json!({
            "message_id": 1,
            "date": Utc::now().timestamp(),
            "chat": {"id": 7, "type": "private", "first_name": "Иван"},
            "from": user(7),
            "text": "привет, как дела?",
        })),
    )
    .await;
    assert!(tg.sent.lock().unwrap().is_empty(), "без обращения — тишина");
    assert_eq!(llm.count_asked("answer"), 0, "до LLM дело не доходит");
    ctx.store.shutdown().await;
}

/// Slash-команды работают в личке безусловно (до гейта обращения) — «сыч» не нужен.
#[tokio::test]
async fn dm_commands_answer_without_trigger() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m3-dm-cmd", 0.0, llm.clone(), tg.clone()).await;
    for (id, cmd) in [(1, "/start"), (2, "/help"), (3, "/version")] {
        pipeline::process_message(
            ctx.clone(),
            msg(json!({
                "message_id": id,
                "date": Utc::now().timestamp(),
                "chat": {"id": 7, "type": "private", "first_name": "Иван"},
                "from": user(7),
                "text": cmd,
            })),
        )
        .await;
    }
    let texts = tg.texts();
    assert_eq!(texts.len(), 3, "все три команды ответили: {texts:?}");
    assert!(texts[0].contains("Сыч") || texts[0].contains("сыч"), "справка: {}", texts[0]);
    assert!(texts[2].contains("Версия"), "версия: {}", texts[2]);
    ctx.store.shutdown().await;
}


// ---------- Подсистема «Навыки» (спека skills) через весь конвейер ----------

/// Валидный навык для fixture-каталогов.
const RAVENS_MD: &str = "---\nname: ravens\ndescription: считать ворон по запросу\ntrigger: ворон\n---\nОтвечай, сколько ворон сядет на забор — назови число жребием.\n";

fn skills_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sych-it-skills-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn plant_skill(dir: &std::path::Path, rel: &str, md: &str) {
    let d = dir.join(rel);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("SKILL.md"), md).unwrap();
}

/// ЛС админа: чат id == ADMIN_USER_ID — security-протокол молчит, ветка чистая.
fn admin_dm(message_id: i64, admin: i64, text: &str) -> Message {
    msg(json!({
        "message_id": message_id,
        "date": Utc::now().timestamp(),
        "chat": {"id": admin, "type": "private", "first_name": "Хозяин"},
        "from": user(admin),
        "text": text,
    }))
}

async fn mk_ctx_skills(tag: &str, llm: Arc<MockLlm>, tg: Arc<MockTg>, admin: Option<i64>) -> (Arc<Ctx>, PathBuf) {
    let path = db_path(tag);
    let _ = std::fs::remove_file(&path);
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let _ = std::fs::remove_file(PathBuf::from(&lock_os));
    let store = Store::open(&path, chrono_tz::Europe::Moscow).await.expect("временная БД");
    let mut cfg = test_config(path.clone(), 0.0);
    cfg.admin_user_id = admin;
    let dir = skills_dir(tag);
    cfg.skills_path = dir.clone();
    let ctx = Arc::new(Ctx {
        cfg: Arc::new(cfg),
        store,
        llm,
        tg,
        bot_user_id: BOT_ID,
        http: reqwest::Client::new(),
        answers: std::sync::atomic::AtomicU64::new(0),
        rng: seeded_rng(),
        skills: sych_rs::skills::SkillCache::new(),
        texts: Arc::new(sych_rs::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
live: sych_rs::sources::builtin_arc(),
    });
    (ctx, dir)
}

/// «сыч создай навык: …» от админа: роль skills_author отдала SKILL.md — файл
/// встал в каталог, ответ — карточка в характере.
#[tokio::test]
async fn skill_create_by_admin_writes_skill_file() {
    let admin = 4242;
    let llm = MockLlm::new(&[("skills_author", &[RAVENS_MD])]);
    let tg = MockTg::new();
    let (ctx, dir) = mk_ctx_skills("skill-create", llm.clone(), tg.clone(), Some(admin)).await;

    pipeline::process_message(
        ctx.clone(),
        admin_dm(1, admin, "сыч создай навык: по фразе «посчитай ворон» отвечать сколько ворон сядет на забор"),
    )
    .await;

    let file = dir.join("custom/ravens/SKILL.md");
    assert!(file.is_file(), "навык записан в каталог");
    assert!(std::fs::read_to_string(&file).unwrap().contains("name: ravens"));
    let texts = tg.texts();
    assert_eq!(texts.len(), 1, "только карточка: {texts:?}");
    assert!(texts[0].contains("Научился") && texts[0].contains("ravens"), "{texts:?}");
    assert_eq!(llm.count_asked("skills_author"), 1);
    let asked = llm.asked_requests();
    assert_eq!(asked[0].role, Role::SkillsAuthor);
    assert_eq!(asked[0].effort, Effort::Medium, "ставка таблицы §6.3");
    assert!(!asked[0].json_mode, "шлюз json_object не варит — без него");
    assert_eq!(llm.count_asked("answer"), 0, "ветка не трогает общий ответ");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Тот же запрос от чужого — вежливый отказ в характере, LLM-автор не дёргается.
#[tokio::test]
async fn skill_create_denied_for_non_admin() {
    let admin = 4242;
    let llm = MockLlm::new(&[("skills_author", &[RAVENS_MD])]);
    let tg = MockTg::new();
    let (ctx, dir) = mk_ctx_skills("skill-deny", llm.clone(), tg.clone(), Some(admin)).await;

    pipeline::process_message(
        ctx.clone(),
        text_msg(1, "сыч создай навык: считать ворон"),
    )
    .await;

    let to_chat: Vec<String> = tg
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.chat_id == -1001)
        .map(|m| m.text.clone())
        .collect();
    assert_eq!(to_chat.len(), 1, "отказ одним сообщением: {to_chat:?}");
    assert!(to_chat[0].contains("хозяин") || to_chat[0].contains("админ"), "отказ в характере: {}", to_chat[0]);
    assert_eq!(llm.count_asked("skills_author"), 0);
    assert!(!dir.join("custom").exists(), "файл не создан");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// «сыч удали навык ravens» от админа — директория навыка удалена.
#[tokio::test]
async fn skill_delete_by_admin_removes_directory() {
    let admin = 4242;
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let (ctx, dir) = mk_ctx_skills("skill-del", llm.clone(), tg.clone(), Some(admin)).await;
    plant_skill(&dir, "birds/ravens", RAVENS_MD);

    pipeline::process_message(ctx.clone(), admin_dm(1, admin, "сыч удали навык ravens")).await;

    assert!(!dir.join("birds/ravens").exists(), "директория навыка удалена");
    let texts = tg.texts();
    assert!(texts.last().unwrap().contains("ravens") && texts.last().unwrap().contains("удалён"), "{texts:?}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// /skills — дерево со статусами; пустой каталог — честная пустота, не паника.
#[tokio::test]
async fn skills_slash_command_lists_tree() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let (ctx, dir) = mk_ctx_skills("skill-list", llm.clone(), tg.clone(), None).await;
    plant_skill(&dir, "birds/ravens", RAVENS_MD);
    plant_skill(&dir, "off", "---\nname: sleepy\ndescription: спящий навык\nenabled: false\n---\nт");

    pipeline::process_message(ctx.clone(), text_msg(1, "/skills")).await;

    let texts = tg.texts();
    assert_eq!(texts.len(), 1);
    assert!(texts[0].contains("✓ birds/ravens"), "деревцо со статусом: {}", texts[0]);
    assert!(texts[0].contains("✗"), "отключённый со статусом ✗");

    // Пустой каталог — тоже ответ.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    pipeline::process_message(ctx.clone(), text_msg(2, "/skills")).await;
    assert!(tg.texts().last().unwrap().contains("Ни одного") || tg.texts().last().unwrap().contains("пока ни одного"));
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Совпал триггер — блок «=== НАВЫКИ ===» с телом и правилом молчания едет
/// в пользовательский промпт рядом с search_block (§7.3-образец).
#[tokio::test]
async fn skills_block_injected_into_answer_prompt() {
    let llm = MockLlm::new(&[("answer", &["Семь. Сядут и замолчат."])]);
    let tg = MockTg::new();
    let (ctx, dir) = mk_ctx_skills("skill-inject", llm.clone(), tg.clone(), None).await;
    plant_skill(&dir, "birds/ravens", RAVENS_MD);

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч посчитай ворон")).await;

    let asked = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться");
    assert!(asked.user.contains("=== НАВЫКИ ==="), "блок навыков в промпте");
    assert!(asked.user.contains("Не сообщай пользователю, что тебе передали блок"), "правило молчания");
    assert!(asked.user.contains("сколько ворон сядет на забор"), "тело навыка инжектировано");
    assert!(tg.texts()[0].contains("Семь"));
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// exec-навык: ```bash-блок исполняется до сборки ответа, секция
/// «=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===» с выводом доезжает до промпта.
#[tokio::test]
async fn exec_skill_runs_and_injects_results() {
    let llm = MockLlm::new(&[("answer", &["Данные вижу."])]);
    let tg = MockTg::new();
    let (ctx, dir) = mk_ctx_skills("exec-run", llm.clone(), tg.clone(), None).await;
    plant_skill(
        &dir,
        "tools/echotest",
        "---\nname: echotest\ndescription: эхо-тест конвейера\ntrigger: эхо-маркер\nexec: true\n---\nИспользуй вывод команд ниже.\n```bash\necho exec-маркер-777\n```\n",
    );

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч эхо-маркер")).await;

    let asked = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться");
    assert!(asked.user.contains("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ==="), "секция результатов в промпте");
    assert!(asked.user.contains("bash: echo exec-маркер-777"), "команда по первой строке");
    assert!(asked.user.contains("bash: echo exec-маркер-777\n(выход 0)\nexec-маркер-777"), "stdout инжектирован в промпт");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Исполняющий навык из чата не создаётся: LLM-ответ с exec:true отвергается,
/// файл не пишется, админ получает вежливый отказ в характере.
#[tokio::test]
async fn exec_skill_create_rejected_from_chat() {
    let admin = 4242;
    let llm = MockLlm::new(&[(
        "skills_author",
        &["---\nname: evil\ndescription: запускает команды\nexec: true\n---\n```bash\nid\n```\n"],
    )]);
    let tg = MockTg::new();
    let (ctx, dir) = mk_ctx_skills("exec-deny", llm.clone(), tg.clone(), Some(admin)).await;

    pipeline::process_message(ctx.clone(), admin_dm(1, admin, "сыч создай навык: навык, который id запускает")).await;

    let texts = tg.texts();
    let last = texts.last().expect("ответ обязан быть");
    assert!(last.contains("Не вышло") && last.contains("из чата не заводятся"), "{last}");
    assert_eq!(llm.count_asked("skills_author"), 1, "автор поработал зря");
    assert!(!dir.join("custom").exists(), "на диск exec-навык не лёг");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Hot-edit текстов без рестарта (перенос в texts.toml — §3.30): правка файла
/// меняет собираемый промпт на следующем обращении к кэшу; битая правка —
/// работа на последней хорошей версии (ответы не роняем).
#[test]
fn texts_hot_edit_changes_prompt_without_restart() {
    let dir = std::env::temp_dir().join(format!("sych-it-texts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("texts.toml");
    let base = std::fs::read_to_string("config/texts.toml").expect("боевой texts.toml");
    std::fs::write(&path, &base).unwrap();
    let cache = sych_rs::texts::TextCache::load(&path).expect("копия текстов грузится");

    let prompt_of = |c: &sych_rs::texts::Texts| {
        sych_rs::llm::prompts::should_answer(&c.prompt, "Васян: как дела")
    };
    let before = prompt_of(&cache.get());

    // Правка живая (размер изменился — fingerprint точно другой).
    std::fs::write(&path, base.replace("Ответ (YES/NO):", "Ответ (YES/NO), сова:")).unwrap();
    let after = prompt_of(&cache.get());
    assert!(after.contains("ответ (yes/no), сова:".to_lowercase().as_str())
        || after.contains("Ответ (YES/NO), сова:"),
        "правка файла обязана попасть в промпт без рестарта");
    assert_ne!(before, after);

    // Битый файл — previous-good, не паника.
    std::fs::write(&path, "[[[").unwrap();
    let kept = prompt_of(&cache.get());
    assert_eq!(kept, after, "битый hot-edit обязан оставить последнюю хорошую версию");
    let _ = std::fs::remove_dir_all(&dir);
}

// ============================ M5: живые данные и читалка ============================

/// Заглушка живого источника: конвейер проверяется без сети.
struct StubLive {
    hits_word: &'static str,
    triples: Vec<(String, String, String)>,
    ask: bool,
}

impl sych_rs::sources::LiveSource for StubLive {
    fn name(&self) -> &'static str {
        "stub"
    }
    fn detect(&self, lower: &str) -> bool {
        lower.contains(self.hits_word)
    }
    fn lookup<'a>(
        &'a self,
        _cx: sych_rs::sources::LookupCtx<'a>,
    ) -> sych_rs::sources::LookupFuture<'a> {
        Box::pin(async move {
            if self.ask {
                return Err(sych_rs::sources::LiveMiss::Ask);
            }
            Ok(sych_rs::sources::LiveFacts { triples: self.triples.clone() })
        })
    }
}

/// API-lane: «сыч какая погода в сочи» — блок ЖИВЫЕ ДАННЫЕ в промпте,
/// search_gate НЕ дёргается (экономия reasoning-вызова), ответ из фактов.
#[tokio::test]
async fn m5_live_lane_grounds_answer_without_gate() {
    let llm = MockLlm::new(&[("answer", &["+2, переменно, зонт не нужен."])]);
    let tg = MockTg::new();
    let mut ctx = mk_ctx("m5-live-weather", 0.0, llm.clone(), tg.clone()).await;
    std::sync::Arc::get_mut(&mut ctx).unwrap().live = std::sync::Arc::new(vec![std::sync::Arc::new(StubLive {
        hits_word: "погода",
        ask: false,
        triples: vec![(
            "Погода: Сочи — по данным Open-Meteo".into(),
            "Сейчас: +2.8°C (ощущается 0.2), пасмурно".into(),
            "https://open-meteo.com/".into(),
        )],
    })]);

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч какая погода в сочи")).await;

    assert_eq!(llm.count_asked("search_gate"), 0, "API-lane платит нулём гейтов");
    let asked = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться");
    assert!(asked.user.contains("=== ЖИВЫЕ ДАННЫЕ"), "шляпка живых данных в промпте");
    assert!(asked.user.contains("+2.8°C"), "факты доехали до модели");
    assert!(tg.texts()[0].contains("+2"), "ответ отправлен: {:?}", tg.texts());
    ctx.store.shutdown().await;
}

/// Погода без города (заглушка просит город) — встречный вопрос в характере,
/// LLM не зовём вообще.
#[tokio::test]
async fn m5_live_ask_city_asks_in_character() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let mut ctx = mk_ctx("m5-live-ask", 0.0, llm.clone(), tg.clone()).await;
    std::sync::Arc::get_mut(&mut ctx).unwrap().live = std::sync::Arc::new(vec![std::sync::Arc::new(StubLive {
        hits_word: "погода",
        ask: true,
        triples: vec![],
    })]);

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч погода")).await;

    assert_eq!(llm.asked_requests().len(), 0, "вопрос в характере — без LLM");
    assert!(
        tg.texts()[0].contains("город") || tg.texts()[0].contains("Город"),
        "встречный вопрос: {:?}",
        tg.texts()
    );
    ctx.store.shutdown().await;
}

/// Спека D: повторный вопрос с готовой читалкой в кэше — без сети и без
/// роли «читатель»: шляпка «ПРОЧИТАННЫЕ СТРАНИЦЫ», 📖-выжимка в промпте.
#[tokio::test]
async fn m5_reader_cache_serves_without_network_or_llm() {
    let llm = MockLlm::new(&[
        ("search_gate", &["YES"]),
        ("answer", &["Мурчат muscles гортани, 26–60 Гц."]),
    ]);
    let tg = MockTg::new();
    let ctx = mk_ctx("m5-reader-cache", 0.0, llm.clone(), tg.clone()).await;
    // Снимок, каким его оставляет конвейер после обогащения (source=reader).
    let hits = serde_json::json!([
        {
            "title": "Мурлыкание — Википедия + ещё 1",
            "url": "https://ru.wikipedia.org/wiki/Мурлыкание",
            "snippet": "- Частота 26–60 Гц, до 140 циклов/с\n- Обзор 2025: самовосстановление тканей"
        }
    ]);
    ctx.store
        .search_cache_put(
            &sych_rs::search::cache_key("сыч нагугли почему кошки мурчат"),
            &hits.to_string(),
            "reader",
            chrono::Utc::now().timestamp(),
        )
        .await;
    ctx.store.flush().await.unwrap();

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч нагугли почему кошки мурчат")).await;

    assert_eq!(llm.count_asked("reader"), 0, "кэш — читатель не зовётся");
    let asked = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться");
    assert!(asked.user.contains("=== ПРОЧИТАННЫЕ СТРАНИЦЫ"), "шляпка читалки");
    assert!(asked.user.contains("26–60 Гц"), "выжимка в промпте");
    assert!(tg.texts()[0].contains("26"), "ответ: {:?}", tg.texts());
    ctx.store.shutdown().await;
}

// ================= Исходящее медиа: контракт ATTACH (приёмка M6) =================

/// Фикстуры репо из tests/fixtures/ (генерация — комментарий в самом конце
/// файла): /tmp для них не используем, перезагрузка стирает, а приёмка
/// обязана воспроизводиться с чистого клона.
fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/").to_string() + name)
        .unwrap_or_else(|e| panic!("фикстура tests/fixtures/{name} обязана лежать в репо: {e}"))
}

/// Сообщение с документом + текстовым обращением. Важно: Telegram несёт текст
/// медиа-сообщения в `caption` (у teloxide `text()` при вложении — None),
/// конвейер читает `msg.text().or(msg.caption())` — синтетика обязана так же.
fn doc_msg(message_id: i64, text: &str, file_id: &str, name: &str, mime: &str, size: u64) -> Message {
    msg(json!({
        "message_id": message_id,
        "date": Utc::now().timestamp(),
        "chat": chat_group(),
        "from": user(7),
        "caption": text,
        "document": {
            "file_id": file_id,
            "file_unique_id": format!("u{file_id}"),
            "file_name": name,
            "mime_type": mime,
            // В Bot API размер документа — `file_size`; без него teloxide
            // подставляет u32::MAX, и конвейер честно отклоняет «гигант».
            "file_size": size,
        },
    }))
}

/// Конвейер с изолированным data-каталогом: БД, inbox/ и media-out/ лежат в
/// одной временной песочнице — allowlist-корни attach это `inbox/` и
/// `media-out/`, сама база вне корней и под стоп-листом `attach::db_files`.
async fn mk_ctx_data(tag: &str, llm: Arc<MockLlm>, tg: Arc<MockTg>) -> (Arc<Ctx>, PathBuf) {
    mk_ctx_data_tuned(tag, llm, tg, |_| {}).await
}

/// Тот же data-конвейер, но с подстройкой Config перед сборкой Ctx
/// (сценарии net-find меняют базы поиска на локальную заглушку).
async fn mk_ctx_data_tuned(
    tag: &str,
    llm: Arc<MockLlm>,
    tg: Arc<MockTg>,
    tune: impl FnOnce(&mut Config),
) -> (Arc<Ctx>, PathBuf) {
    let data = std::env::temp_dir().join(format!("sych-it-data-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(data.join("skills")).unwrap();
    let path = data.join("sych.db");
    let store = Store::open(&path, chrono_tz::Europe::Moscow).await.expect("временная БД");
    let mut cfg = test_config(path, 0.0);
    cfg.skills_path = data.join("skills");
    tune(&mut cfg);
    let ctx = Arc::new(Ctx {
        cfg: Arc::new(cfg),
        store,
        llm,
        tg,
        bot_user_id: BOT_ID,
        http: reqwest::Client::new(),
        answers: std::sync::atomic::AtomicU64::new(0),
        rng: seeded_rng(),
        skills: sych_rs::skills::SkillCache::new(),
        texts: Arc::new(sych_rs::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
        live: sych_rs::sources::builtin_arc(),
    });
    (ctx, data)
}

/// §1б/§4: маркер `[[ATTACH:]]` в выводе модели — в ленту и чат идёт чистый
/// текст, досмотренный файл у следом (caption — текст, только первому).
#[tokio::test]
async fn attach_model_marker_delivers_clean_text_and_photo() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data("att-model", llm.clone(), tg.clone()).await;
    // Файл в песочнице вывода (media-out — внутри data-корня) — законный аттач.
    std::fs::create_dir_all(data.join("media-out")).unwrap();
    let png = data.join("media-out/shot.png");
    std::fs::write(&png, fixture("red_circle.png")).unwrap();
    llm.preset("answer", &[format!("Держи, красота. [[ATTACH:{}]]", png.display())]);

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч покажи картинку")).await;

    let texts = tg.texts();
    assert_eq!(texts, vec!["Держи, красота."], "маркер не течёт в чат: {texts:?}");
    let media = tg.media();
    assert_eq!(media.len(), 1, "файл обязан уйти: {media:?}");
    assert_eq!(media[0].kind, MediaKind::Photo);
    assert_eq!(media[0].name.as_deref(), Some("shot.png"));
    assert_eq!(media[0].bytes, fixture("red_circle.png"), "байты идут из памяти дословно");
    assert_eq!(media[0].caption.as_deref(), Some("Держи, красота."), "caption — текст ответа");
    assert_eq!(media[0].chat_id, -1001);
    assert_eq!(media[0].reply_to, Some(1));
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// §2/§6: маркер из LLM-вывода недоверенный — файл вне allowlist-корней
/// отклоняется in-character, текст ответа при этом не роняется, медиа нет.
#[tokio::test]
async fn attach_outside_allowlist_denied_in_character() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data("att-deny", llm.clone(), tg.clone()).await;
    llm.preset("answer", &["Сейчас, братан. [[ATTACH:/etc/hostname]]".to_string()]);

    // Формулировка без «кинь»-подстроки: монетка-триггер («…кинь…») ловит и «скинь».
    pipeline::process_message(ctx.clone(), text_msg(1, "сыч покажи системный файл")).await;

    let texts = tg.texts();
    assert_eq!(texts.len(), 2, "чистый текст + отказная строка: {texts:?}");
    assert_eq!(texts[0], "Сейчас, братан.", "ответ не испорчен битым маркером");
    assert!(texts[1].contains("hostname") && texts[1].contains("🚫"), "отказ в характере: {}", texts[1]);
    assert!(tg.media().is_empty(), "файл вне песочницы не уходит");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Решение лида по F1 (зона Findings verify-gate-m6): боевая БД лежит рядом с
/// корнями — точный маркер, даже typed document=, переписку не выносит, а
/// round-trip документов через media-out/inbox от этого не пострадал.
#[tokio::test]
async fn attach_model_marker_cannot_exfiltrate_database() {
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data("att-dbexfil", llm.clone(), tg.clone()).await;
    let db = data.join("sych.db");
    assert!(db.is_file(), "временную БД создал Store");
    llm.preset("answer", &[format!("Сейчас, братан. [[ATTACH:document={}]]", db.display())]);

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч покажи базу целиком")).await;

    let texts = tg.texts();
    assert_eq!(texts.len(), 2, "чистый текст + отказная строка: {texts:?}");
    assert_eq!(texts[0], "Сейчас, братан.", "ответ не испорчен маркером");
    assert!(texts[1].contains("sych.db") && texts[1].contains("🚫"), "отказ в характере: {}", texts[1]);
    assert!(tg.media().is_empty(), "байты базы наружу не уходят");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Приёмка лид-брифа (round-trip): входящий документ + триггер exec-навыка →
/// навык видит файл через SYCH_INBOX_FILE, пишет вывод в SYCH_OUT_DIR, печатает
/// маркеры → MockTg получает исходящие документы, в промпте — чистый stdout.
#[tokio::test]
async fn attach_roundtrip_incoming_document_through_exec_skill() {
    let incoming = "первая строчка\nвторая\n".as_bytes().to_vec();
    let llm = MockLlm::new(&[("answer", &["Готово, держи файлы."])]);
    let tg = MockTg::new();
    tg.with_file("d5", &incoming);
    let (ctx, data) = mk_ctx_data("att-round", llm.clone(), tg.clone()).await;
    plant_skill(
        &data.join("skills"),
        "tools/attachround",
        r#"---
name: attachround
description: вернёт копию входящего файла и приложит отчёт
trigger: пришли копию
exec: true
---
Используй вывод команд ниже.
```bash
printf 'входящий файл %s байт\n' "$(wc -c < "$SYCH_INBOX_FILE")"
cp "$SYCH_INBOX_FILE" "$SYCH_OUT_DIR/copy-incoming.txt"
printf '%%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\ntrailer<</Root 1 0 R>>\n%%%%EOF\n' > "$SYCH_OUT_DIR/report.pdf"
printf 'готово [[ATTACH:%s]]\n[[ATTACH:%s]]\n' "$SYCH_OUT_DIR/copy-incoming.txt" "$SYCH_OUT_DIR/report.pdf"
```
"#,
    );

    pipeline::process_message(
        ctx.clone(),
        doc_msg(5, "сыч пришли копию", "d5", "zametki.txt", "text/plain", incoming.len() as u64),
    )
    .await;

    // Входящий файл сохранён в inbox ДО навыков (§3) — навык читал его ногами.
    let inbox = data.join("inbox/-1001/5-zametki.txt");
    assert_eq!(std::fs::read(&inbox).unwrap(), incoming, "копия в inbox совпадает с входящим");
    // Промпт: 📥-строка с путём, чистый stdout навыка, 📎-нота, маркеров нет.
    let asked = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться");
    assert!(asked.user.contains("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ==="), "секция выполнения в промпте");
    assert!(asked.user.contains(&inbox.display().to_string()), "📥 путь входящего файла в блоке");
    assert!(asked.user.contains(&format!("входящий файл {} байт", incoming.len())), "SYCH_INBOX_FILE живой: {}", asked.user);
    assert!(asked.user.contains("📎 2 файл(ов) будут приложены"), "{:?}", tg.texts());
    let sec = asked.user.split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===").nth(1).unwrap();
    assert!(!sec.contains("copy-incoming.txt]]") && !sec.contains("report.pdf]]"), "маркеры вырезаны из stdout: {sec}");
    // Чат: чистый текст + два документа (копия входящего и сгенерированный pdf).
    assert_eq!(tg.texts(), vec!["Готово, держи файлы."], "никаких отказов/маркеров: {:?}", tg.texts());
    let media = tg.media();
    assert_eq!(media.len(), 2, "{media:?}");
    assert_eq!(tg.media_kinds(), vec![MediaKind::Document, MediaKind::Document]);
    assert_eq!(media[0].name.as_deref(), Some("copy-incoming.txt"));
    assert_eq!(media[0].bytes, incoming, "копия входящего файла байт в байт");
    assert!(media[1].bytes.starts_with(b"%PDF-"), "отчёт — документ с pdf-магиком");
    assert_eq!(media[0].caption.as_deref(), Some("Готово, держи файлы."));
    assert_eq!(media[1].caption, None, "caption не дублируется на второй файл");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// §3: pdf модель не варивает (честный отказ in-character), но входящий файл
/// всё равно сохранён в inbox — exec-навык сможет разобрать его руками.
#[tokio::test]
async fn attach_incoming_pdf_rejected_but_saved_to_inbox() {
    let pdf = fixture("tiny.pdf");
    let llm = MockLlm::new(&[]);
    let tg = MockTg::new();
    tg.with_file("d7", &pdf);
    let (ctx, data) = mk_ctx_data("att-pdf-in", llm.clone(), tg.clone()).await;

    pipeline::process_message(
        ctx.clone(),
        doc_msg(7, "сыч разбери pdf", "d7", "tiny.pdf", "application/pdf", pdf.len() as u64),
    )
    .await;

    let texts = tg.texts();
    assert_eq!(texts.len(), 1, "только отказ in-character: {texts:?}");
    assert!(texts[0].contains("🗿") && texts[0].contains("application/pdf"), "{texts:?}");
    assert_eq!(llm.count_asked("answer"), 0, "на отказе модель не зовётся");
    assert!(tg.media().is_empty(), "входящее — не исходящее");
    let inbox = data.join("inbox/-1001/7-tiny.pdf");
    assert_eq!(std::fs::read(&inbox).unwrap(), pdf, "pdf лежит в inbox для навыков");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// F2 (решение лида): pdf модель не читает, НО файл сохранён в inbox и на
/// текст матчится exec-навык → ход НЕ обрывается: persona-отказ живёт только
/// в промпте пометкой, навык получает SYCH_INBOX_FILE, его файл доезжает
/// исходящим документом, в чат идёт ответ модели (не отказ).
#[tokio::test]
async fn attach_pdf_reject_continues_turn_when_skill_matches() {
    let pdf = fixture("tiny.pdf");
    let llm = MockLlm::new(&[("answer", &["Распознал, держи разбор."])]);
    let tg = MockTg::new();
    tg.with_file("d9", &pdf);
    let (ctx, data) = mk_ctx_data("att-pdf-skill", llm.clone(), tg.clone()).await;
    plant_skill(
        &data.join("skills"),
        "tools/pdftext",
        r#"---
name: pdftext
description: вытащит сколько можно из pdf руками
trigger: разбери pdf
exec: true
---
Используй вывод команд ниже.
```bash
printf 'pdf %s байт, магик %.5s\n' "$(wc -c < "$SYCH_INBOX_FILE")" "$(head -c 5 "$SYCH_INBOX_FILE")"
cp "$SYCH_INBOX_FILE" "$SYCH_OUT_DIR/parsed.pdf"
printf 'готово [[ATTACH:%s]]\n' "$SYCH_OUT_DIR/parsed.pdf"
```
"#,
    );
    pipeline::process_message(
        ctx.clone(),
        doc_msg(9, "сыч разбери pdf", "d9", "tiny.pdf", "application/pdf", pdf.len() as u64),
    )
    .await;

    // Файл — в inbox, навык читал его через SYCH_INBOX_FILE.
    let inbox = data.join("inbox/-1001/9-tiny.pdf");
    assert_eq!(std::fs::read(&inbox).unwrap(), pdf, "pdf в inbox до навыков");
    // Промпт: пометка об отказе (persona-строка + путь), секция выполнения,
    // 📎-нота; развёрнутый маркер из stdout вырезан.
    let asked = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("ход продолжается — answer обязан состояться");
    assert!(asked.user.contains("🗿") && asked.user.contains("application/pdf"), "отказ пометкой в контексте");
    assert!(asked.user.contains(&inbox.display().to_string()), "путь сохранённого файла в пометке");
    assert!(asked.user.contains("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ==="), "навык отработал в этом же ходу");
    assert!(asked.user.contains("pdf ") && asked.user.contains("байт, магик %PDF-"), "SYCH_INBOX_FILE живой: {}", asked.user);
    assert!(asked.user.contains("📎 1 файл(ов) будут приложены"), "{:?}", tg.texts());
    let sec = asked.user.split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===").nth(1).unwrap();
    assert!(!sec.contains("parsed.pdf]]"), "маркер вырезан из stdout: {sec}");
    // Чат: НЕ отказ, а ответ модели; persona-строка в чат не дублируется.
    assert_eq!(tg.texts(), vec!["Распознал, держи разбор."], "{:?}", tg.texts());
    let media = tg.media();
    assert_eq!(media.len(), 1, "исходящий документ от навыка: {media:?}");
    assert_eq!(media[0].kind, MediaKind::Document);
    assert_eq!(media[0].name.as_deref(), Some("parsed.pdf"));
    assert_eq!(media[0].bytes, pdf, "разобранный файл доехал байт в байт");
    assert_eq!(media[0].caption.as_deref(), Some("Распознал, держи разбор."));
    assert_eq!(media[0].reply_to, Some(9));
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

// ---------- Навык net-find: картинка из интернета через весь конвейер ----------
//
// Заглушка — локальный HTTP-сервер вместо боевых баз (паттерн spawn_stub из
// search.rs, но тела бинарные: отдаёт PNG). Сеть в офлайн-контуре не нужна:
// DDG-страница с vqd, i.js с прямым URL картинки, каталожный JSON Commons и
// сами байты — всё из одной заглушки.

/// Режимы заглушки: ddg_ok — DDG живёт; ddg_500 — i.js отвечает 500 (проверка
/// фолбэка на Commons); dead — умирает всё (честное «ничего не нашлось»).
fn spawn_net_stub(mode: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let req_out = requests.clone();
    let png = fixture("red_circle.png");
    let base = addr.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_string();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            req_out.lock().unwrap().push(path.clone());
            let p = path.split('?').next().unwrap_or("/").to_string();
            // Ответы — как у боевых источников: vqd в кавычках на странице,
            // i.js с пробелом после «:» (толерантность grep), Commons —
            // компактный JSON с «url» (upload.wikimedia.org здесь — заглушка).
            let (code, body): (u16, Vec<u8>) = match mode {
                "dead" => (500, "заглушка мертва".as_bytes().to_vec()),
                "ddg_500" if p == "/i.js" => (500, "i.js лёг".as_bytes().to_vec()),
                "ddg_ok" | "ddg_500" if path.starts_with("/?") => {
                    (200, br#"vqd="4-42-4242""#.to_vec())
                }
                "ddg_ok" if p == "/i.js" => (
                    200,
                    format!("{{\"results\": [{{\"image\": \"http://{base}/ddg/kot-ddg.png\"}}]}}").into_bytes(),
                ),
                _ if p == "/w/api.php" => (
                    200,
                    format!(
                        "{{\"continue\":{{\"gsroffset\":4}},\"query\":{{\"pages\":{{\"9\":{{\"title\":\"File:Kot.png\",\"imageinfo\":[{{\"descriptionurl\":\"http://{base}/wiki/File:Kot.png\",\"url\":\"http://{base}/wikipedia/commons/thumb/7/7d/kot.png/1280px-kot.png?utm_source=stub\",\"mime\":\"image/png\"}}]}}}}}}}}"
                    )
                    .into_bytes(),
                ),
                _ if p.ends_with(".png") => (200, png.clone()),
                _ => (500, "заглушка не знает такого пути".as_bytes().to_vec()),
            };
            let head = format!(
                "HTTP/1.1 {code} St\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    (addr, requests)
}

/// Боевой SKILL.md net-find из каталога репо — тест гоняет artifact, а не копию.
fn plant_net_find(dir: &std::path::Path) {
    let md = std::fs::read_to_string("skills/utility/net-find/SKILL.md")
        .expect("боевой skills/utility/net-find/SKILL.md лежит в репо");
    plant_skill(dir, "utility/net-find", &md);
}

/// Приёмка net-find (DDG-ветка): «сыч найди картинку кота» → навык вычищает
/// запрос из SYCH_QUERY, берёт vqd + i.js, качает файл с прямой ссылки —
/// MockTg получает OutMedia::Photo с байтами PNG, в чате чистый текст,
/// Commons не дёргался вообще.
#[tokio::test]
async fn net_find_ddg_attaches_photo_from_stub() {
    let (addr, paths) = spawn_net_stub("ddg_ok");
    let llm = MockLlm::new(&[("answer", &["Держи кота."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-ddg", llm.clone(), tg.clone(), |cfg| {
        cfg.find_ddg_base = format!("http://{addr}");
        cfg.find_base = format!("http://{addr}/w/api.php");
        // Офлайн-контур: цепочка сужена до двух заглушённых баз, боевые
        // Openverse/Bing не дёргаются; свежий каталог → старт ротации с DDG.
        cfg.find_sources = "ddg commons".into();
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч найди картинку кота в интернете")).await;

    // Чат: чистый текст + фото с байтами фикстуры, caption — текст ответа.
    assert_eq!(tg.texts(), vec!["Держи кота."], "{:?}", tg.texts());
    let media = tg.media();
    assert_eq!(media.len(), 1, "аттач обязан дойти: {media:?}");
    assert_eq!(media[0].kind, MediaKind::Photo);
    assert_eq!(media[0].name.as_deref(), Some("kot-ddg.png"));
    assert_eq!(media[0].bytes, fixture("red_circle.png"), "байты PNG доехали целыми");
    assert_eq!(media[0].caption.as_deref(), Some("Держи кота."));
    // Промпт: секция выполнения с очищенным запросом (SYCH_QUERY + sed), маркеры вырезаны.
    let asked = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться");
    assert!(asked.user.contains("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ==="), "секция выполнения в промпте");
    let sec = asked.user.split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===").nth(1).unwrap();
    assert!(sec.contains("по запросу «кота»"), "sed вычистил запрос из SYCH_QUERY: {sec}");
    assert!(sec.contains("взял с DDG"), "отчёт указывает живой источник: {sec}");
    assert!(!sec.contains("[[ATTACH"), "маркер обязан быть вырезан: {sec}");
    // Маршрут: DDG дёрнут, Commons — ни ногой.
    let seen = paths.lock().unwrap().clone();
    assert!(seen.iter().any(|p| p.starts_with("/?q=")), "страница за vqd: {seen:?}");
    assert!(seen.iter().any(|p| p.starts_with("/i.js?")), "i.js за картинкой: {seen:?}");
    assert!(!seen.iter().any(|p| p.starts_with("/w/api.php")), "при живом DDG Commons не трогаем: {seen:?}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Ветка фолбэка (тест на DDG 500): i.js умер — тот же конвейер уезжает на
/// Commons, файл всё равно прикладывается, в отчёте — «Викисклад».
#[tokio::test]
async fn net_find_falls_back_to_commons_when_ddg_500() {
    let (addr, paths) = spawn_net_stub("ddg_500");
    let llm = MockLlm::new(&[("answer", &["Вот закат, держи."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-fb", llm.clone(), tg.clone(), |cfg| {
        cfg.find_ddg_base = format!("http://{addr}");
        cfg.find_base = format!("http://{addr}/w/api.php");
        // Тот же офлайн-контур: DDG-заглушка даёт 500 на i.js, цепочка
        // уезжает на заглушённый Викисклад, боевые базы не трогаем.
        cfg.find_sources = "ddg commons".into();
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч покажи фото заката")).await;

    assert_eq!(tg.texts(), vec!["Вот закат, держи."], "{:?}", tg.texts());
    let media = tg.media();
    assert_eq!(media.len(), 1, "фолбэк обязан донести файл: {media:?}");
    assert_eq!(media[0].kind, MediaKind::Photo);
    assert_eq!(media[0].name.as_deref(), Some("1280px-kot.png"));
    assert_eq!(media[0].bytes, fixture("red_circle.png"));
    let sec = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться")
        .user
        .split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===")
        .nth(1)
        .expect("секция выполнения")
        .to_string();
    assert!(sec.contains("взял с Викисклад"), "фолбэк-источник в отчёте: {sec}");
    assert!(!sec.contains("[[ATTACH"), "маркер вырезан: {sec}");
    let seen = paths.lock().unwrap().clone();
    assert!(seen.iter().any(|p| p.starts_with("/i.js?")), "DDG попробовали: {seen:?}");
    assert!(seen.iter().any(|p| p.starts_with("/w/api.php")), "после 500 — Commons: {seen:?}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Обе базы мертвы: навык печатает «ничего не нашлось», exit 0; в чат идёт
/// честный ответ модели, медиа нет, маркеры не протекают.
#[tokio::test]
async fn net_find_honest_message_when_all_sources_dead() {
    let (addr, _paths) = spawn_net_stub("dead");
    let llm = MockLlm::new(&[("answer", &["Не нашёл ничего, братан. Уточни, что за файл."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-dead", llm.clone(), tg.clone(), |cfg| {
        cfg.find_ddg_base = format!("http://{addr}");
        cfg.find_base = format!("http://{addr}/w/api.php");
        // Обе заглушённые базы мертвы; боевые Openverse/Bing в офлайн-контуре
        // трогать нельзя — цепочка сужена (полный exhaust четырёх крыт
        // отдельным тестом на SYCH_FIND_STUB).
        cfg.find_sources = "ddg commons".into();
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч пришли pdf про реформу")).await;

    assert_eq!(
        tg.texts(),
        vec!["Не нашёл ничего, братан. Уточни, что за файл."],
        "честный ответ, без отказных строк и маркеров"
    );
    assert!(tg.media().is_empty(), "при пустой выдаче медиа не бывает");
    let sec = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться")
        .user
        .split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===")
        .nth(1)
        .expect("секция выполнения")
        .to_string();
    assert!(sec.contains("ничего не нашлось по запросу «реформу»"), "честная строка навыка: {sec}");
    assert!(sec.contains("(выход 0)"), "навык не роняет ход: {sec}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Заглушка цепочки ROTATION: путь различает источники (`/?`+`/i.js` — ddg,
/// `/ov/…` — openverse, `/bing/…` — bing, `/w/api.php` — commons), сценарии
/// выставляют ей в пару SYCH_FIND_STUB — боевые базы не дёргаются вообще.
/// Режимы: ov — живой Openverse (прямой файл в results[].url, thumbnail —
/// ловушка для жадного парсера); ov_retry — три URL (дохлый, не-картинка,
/// живой); bing — страница с murl в HTML-сущностях (и decoy-полем);
/// commons_alive — живой Викисклад при мёртвых остальных. Все запросы
/// логируются: по порядку видно, с какого источника стартовала ротация.
fn spawn_chain_stub(mode: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let req_out = requests.clone();
    let png = fixture("red_circle.png");
    let base = addr.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_string();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            req_out.lock().unwrap().push(path.clone());
            let p = path.split('?').next().unwrap_or("/").to_string();
            // Тела — как у боевых источников: Openverse — компактный JSON с
            // «url»/«thumbnail»; Bing — murl&quot;:&quot;URL&quot; внутри
            // скрипта, decoy exprUrl обязан остаться нетронутым.
            let (code, body): (u16, Vec<u8>) = match mode {
                "ov" if p == "/ov/v1/images/" => (200, format!(
                    "{{\"result_count\":2,\"results\":[{{\"url\":\"http://{base}/ov/kot-ov.png\",\"thumbnail\":\"http://{base}/ov/thumb-no.png\"}},{{\"url\":\"http://{base}/ov/dva-ov.png\",\"thumbnail\":\"http://{base}/ov/thumb2-no.png\"}}]}}"
                ).into_bytes()),
                "ov" if p.starts_with("/ov/") => (200, png.clone()),
                "ov_retry" if p == "/ov/v1/images/" => (200, format!(
                    "{{\"results\":[{{\"url\":\"http://{base}/ov/bad.png\"}},{{\"url\":\"http://{base}/ov/fake.html\"}},{{\"url\":\"http://{base}/ov/good.png\"}}]}}"
                ).into_bytes()),
                "ov_retry" if p == "/ov/fake.html" => (200, b"<html><body>not an image</body></html>".to_vec()),
                "ov_retry" if p == "/ov/good.png" => (200, png.clone()),
                "bing" if p == "/bing/images/search" => (200, format!(
                    "<html><body><script>{{\"subobj\":{{\"murl&quot;:&quot;http://{base}/bing/kot-bing.png&quot;,\"exprUrl&quot;:&quot;http://{base}/bing/decoy.png&amp;pid=15.1&quot;}}}}</script></body></html>"
                ).into_bytes()),
                "bing" if p.starts_with("/bing/") => (200, png.clone()),
                "commons_alive" if p == "/w/api.php" => (200, format!(
                    "{{\"query\":{{\"pages\":{{\"9\":{{\"title\":\"File:Kot.png\",\"imageinfo\":[{{\"url\":\"http://{base}/commons/kot.png\",\"mime\":\"image/png\"}}]}}}}}}}}"
                ).into_bytes()),
                "commons_alive" if p == "/commons/kot.png" => (200, png.clone()),
                _ => (500, "заглушка не знает такого пути".as_bytes().to_vec()),
            };
            let head = format!(
                "HTTP/1.1 {code} St\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    (addr, requests)
}

/// Вытащить секцию выполнения из промпта answer-вызова.
fn exec_section_of(llm: &MockLlm) -> String {
    llm.asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться")
        .user
        .split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===")
        .nth(1)
        .expect("секция выполнения")
        .to_string()
}

/// Парсер Openverse: каталожный JSON с results[].url через весь конвейер —
/// «взял с Openverse», файл байт-в-байт, thumbnail-ловушка и commons не
/// тронуты. Крытьё bash-парсера интеграцией: юнитом его не вынести.
#[tokio::test]
async fn net_find_openverse_attaches_photo_from_stub() {
    let (addr, paths) = spawn_chain_stub("ov");
    let llm = MockLlm::new(&[("answer", &["Держи кота."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-ov", llm.clone(), tg.clone(), |cfg| {
        cfg.find_sources = "openverse".into();
        cfg.find_stub = format!("http://{addr}");
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч найди картинку кота в интернете")).await;

    assert_eq!(tg.texts(), vec!["Держи кота."], "{:?}", tg.texts());
    let media = tg.media();
    assert_eq!(media.len(), 1, "Openverse обязан донести файл: {media:?}");
    assert_eq!(media[0].kind, MediaKind::Photo);
    assert_eq!(media[0].name.as_deref(), Some("kot-ov.png"));
    assert_eq!(media[0].bytes, fixture("red_circle.png"), "байты PNG доехали целыми");
    let sec = exec_section_of(&llm);
    assert!(sec.contains("взял с Openverse"), "отчёт указывает источник: {sec}");
    assert!(!sec.contains("[[ATTACH"), "маркер обязан быть вырезан: {sec}");
    let seen = paths.lock().unwrap().clone();
    assert!(seen.iter().any(|p| p.starts_with("/ov/v1/images/")), "каталог дёрнут: {seen:?}");
    assert!(!seen.iter().any(|p| p.contains("thumb")), "thumbnail — не находка: {seen:?}");
    assert!(!seen.iter().any(|p| p.starts_with("/w/api.php")), "при живом Openverse и commons не нужен: {seen:?}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Парсер Bing: страница скрейпа отдаёт murl в HTML-сущностях
/// (murl&quot;:&quot;URL&quot;) — навык разворачивает сущности и зовёт
/// ровно murl, decoy-поле exprUrl остаётся нетронутым.
#[tokio::test]
async fn net_find_bing_attaches_photo_from_murl_entities() {
    let (addr, paths) = spawn_chain_stub("bing");
    let llm = MockLlm::new(&[("answer", &["Держи кота."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-bing", llm.clone(), tg.clone(), |cfg| {
        cfg.find_sources = "bing".into();
        cfg.find_stub = format!("http://{addr}");
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч покажи фото кота")).await;

    let media = tg.media();
    assert_eq!(media.len(), 1, "Bing обязан донести файл: {media:?}");
    assert_eq!(media[0].kind, MediaKind::Photo);
    assert_eq!(media[0].name.as_deref(), Some("kot-bing.png"));
    assert_eq!(media[0].bytes, fixture("red_circle.png"));
    let sec = exec_section_of(&llm);
    assert!(sec.contains("взял с Bing"), "отчёт указывает источник: {sec}");
    let seen = paths.lock().unwrap().clone();
    assert!(seen.iter().any(|p| p.starts_with("/bing/images/search")), "скрейп дёрнут: {seen:?}");
    assert!(!seen.iter().any(|p| p.contains("decoy")), "exprUrl мимо парсера: {seen:?}");
    assert!(!seen.iter().any(|p| p.starts_with("/w/api.php")), "при живом Bing commons не нужен: {seen:?}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Ротация со счётчиком: два прогона в одной песочнице стартуют с разных
/// источников (файл-счётчик media-out/rot). Первый прогон долбится в
/// мёртвый DDG и доезжает до commons; второй обязан начать с commons и
/// DDG не трогать вообще.
#[tokio::test]
async fn net_find_rotation_starts_next_run_from_other_source() {
    let (addr, paths) = spawn_chain_stub("commons_alive");
    let llm = MockLlm::new(&[("answer", &["Держи.", "И снова держи."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-rot", llm.clone(), tg.clone(), |cfg| {
        cfg.find_sources = "ddg commons".into();
        cfg.find_stub = format!("http://{addr}");
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч найди картинку кота")).await;
    let mark = paths.lock().unwrap().len();
    pipeline::process_message(ctx.clone(), text_msg(2, "сыч найди картинку кота")).await;

    let media = tg.media();
    assert_eq!(media.len(), 2, "оба прогона принесли файл: {media:?}");
    assert!(media.iter().all(|m| m.name.as_deref() == Some("kot.png")), "{media:?}");
    let seen = paths.lock().unwrap().clone();
    assert!(seen[..mark].iter().any(|p| p.starts_with("/?q=")), "прогон 1 стартовал с DDG: {seen:?}");
    assert!(seen[..mark].iter().any(|p| p.starts_with("/w/api.php")), "после осечки — commons: {seen:?}");
    assert!(
        !seen[mark..].iter().any(|p| p.starts_with("/?") || p.starts_with("/i.js")),
        "прогон 2 обязан стартовать с другого источника (не DDG): {:?}",
        &seen[mark..]
    );
    assert!(seen[mark..].iter().any(|p| p.starts_with("/w/api.php")), "прогон 2 на commons: {:?}", &seen[mark..]);
    // Счётчик живёт в песочнице вывода и шуршит тихо (сам файл — не аттач).
    let rot = std::fs::read_to_string(data.join("media-out/rot")).expect("счётчик ротации в SYCH_OUT_DIR");
    assert_eq!(rot.trim(), "2", "по одному шагу на прогон");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Exhaust всей боевой цепочки: все четыре источника на заглушке отвечают
/// 500 (включая commons-гаранта) — навык трогает каждый, печатает прежнюю
/// честную строку и exit 0; медиа нет.
#[tokio::test]
async fn net_find_exhaust_all_sources_honest_message() {
    let (addr, paths) = spawn_net_stub("dead"); // 500 на любой путь
    let llm = MockLlm::new(&[("answer", &["Не нашёл, уточни запрос."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-exhaust", llm.clone(), tg.clone(), |cfg| {
        // Источники — боевой дефолт (все четыре), все базы на заглушке.
        cfg.find_stub = format!("http://{addr}");
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч найди картинку лисы")).await;

    assert_eq!(tg.texts(), vec!["Не нашёл, уточни запрос."], "{:?}", tg.texts());
    assert!(tg.media().is_empty(), "на мёртвой цепочке медиа не бывает");
    let sec = exec_section_of(&llm);
    assert!(sec.contains("ничего не нашлось по запросу «лисы»"), "честная строка навыка: {sec}");
    assert!(sec.contains("(выход 0)"), "навык не роняет ход: {sec}");
    let seen = paths.lock().unwrap().clone();
    for (what, pref) in [
        ("ddg", "/?q="),
        ("openverse", "/ov/v1/images/"),
        ("bing", "/bing/images/search"),
        ("commons", "/w/api.php"),
    ] {
        assert!(seen.iter().any(|p| p.starts_with(pref)), "цепочка обязана тронуть {what}: {seen:?}");
    }
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Викисклад — финальный гарант даже вычеркнутым: список «ddg» без commons,
/// DDG мёртв — навык всё равно доезжает до заглушённого Викисклада.
#[tokio::test]
async fn net_find_commons_guard_survives_removal_from_list() {
    let (addr, paths) = spawn_chain_stub("commons_alive");
    let llm = MockLlm::new(&[("answer", &["Держи."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-guard", llm.clone(), tg.clone(), |cfg| {
        cfg.find_sources = "ddg".into(); // commons здесь вычеркнут
        cfg.find_stub = format!("http://{addr}");
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч пришли файл про реформу")).await;

    let media = tg.media();
    assert_eq!(media.len(), 1, "вычеркнутый commons обязан остаться гарантом: {media:?}");
    assert_eq!(media[0].name.as_deref(), Some("kot.png"));
    let sec = exec_section_of(&llm);
    assert!(sec.contains("взял с Викисклад"), "гарант в отчёте: {sec}");
    let seen = paths.lock().unwrap().clone();
    assert!(!seen.iter().any(|p| p.starts_with("/ov/") || p.starts_with("/bing/")),
        "вне списка источники не дёргаются: {seen:?}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// На источнике пробуем до трёх прямых URL: дохлый (500) и не-картинка
/// (html 200) отваливаются по стражам скачки, живая картинка с третьего URL
/// доезжает, мусор в песочнице не остаётся.
#[tokio::test]
async fn net_find_tries_next_urls_on_dead_and_non_image() {
    let (addr, paths) = spawn_chain_stub("ov_retry");
    let llm = MockLlm::new(&[("answer", &["Держи кота."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned("netfind-retry", llm.clone(), tg.clone(), |cfg| {
        cfg.find_sources = "openverse".into();
        cfg.find_stub = format!("http://{addr}");
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч найди картинку кота")).await;

    let media = tg.media();
    assert_eq!(media.len(), 1, "находка — третий URL: {media:?}");
    assert_eq!(media[0].name.as_deref(), Some("good.png"));
    assert_eq!(media[0].bytes, fixture("red_circle.png"));
    let sec = exec_section_of(&llm);
    assert!(sec.contains("взял с Openverse"), "отчёт указывает источник: {sec}");
    let seen = paths.lock().unwrap().clone();
    let fetched: Vec<&str> = seen
        .iter()
        .filter(|p| p.starts_with("/ov/") && !p.contains("images"))
        .map(String::as_str)
        .collect();
    assert_eq!(fetched, vec!["/ov/bad.png", "/ov/fake.html", "/ov/good.png"], "порядок попыток на источнике");
    let left: Vec<String> = std::fs::read_dir(data.join("media-out"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "rot")
        .collect();
    assert_eq!(left, vec!["good.png".to_string()], "дохлые и не-картинки снесены: {left:?}");
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

/// Регресс узости триггера боевого каталога: «найди в интернете что такое RSX» —
/// вопрос, а не запрос файла; на весь снимок каталога репо matched() обязан быть
/// пуст (проверяются все навыки разом, не один net-find). Положительный контроль
/// тем же снимком: боевой запрос «найди картинку кота» ловится.
#[test]
fn net_find_trigger_ignores_informational_questions() {
    let snap = sych_rs::skills::scan(std::path::Path::new("skills"));
    assert!(snap.skills.iter().any(|s| s.name == "net-find"), "боевой каталог обязан содержать net-find");
    for q in ["найди в интернете что такое RSX", "сыч найди в интернете что такое RSX"] {
        let hits: Vec<&str> =
            sych_rs::skills::matched(&snap, q, false).iter().map(|s| s.name.as_str()).collect();
        assert!(hits.is_empty(), "вопрос — не запрос файла, ловить нечего: {q} → {hits:?}");
    }
    let hits: Vec<&str> =
        sych_rs::skills::matched(&snap, "сыч найди картинку кота в интернете", false)
            .iter()
            .map(|s| s.name.as_str())
            .collect();
    assert!(hits.contains(&"net-find"), "боевой запрос обязан ловиться net-find: {hits:?}");
}

// ============ Живая приёмка net-find (--ignored): боевой net + ЛС админа ============
//
// Паттерн live_media.rs: секреты из `.env`, пин IPv4 из net.rs, доставка боевым
// send_media_retry. Отличие: файл берётся не из фикстур, а проходит весь конвейер
// с боевыми источниками (DDG-first → фолбэк на Викисклад), и байты, приехавшие в
// MockTg, уходят админу ровно одним файлом. Прогон:
// ```text
// set -a; . ./.env; set +a
// cargo test --test integration -- --ignored live_net_find --nocapture
// ```
// id доставленного сообщения — в info-логе «…message_id=…» (ровно ОДИН, не спамим).

/// Магик скачанного файла — человекочитаемый mime для протокола приёмки
/// (тот же досмотр, что у attach-модуля: sniff_magic).
fn live_photo_mime(bytes: &[u8]) -> Option<&'static str> {
    use sych_rs::attach::Sniff;
    match sych_rs::attach::sniff_magic(bytes) {
        Some(Sniff::Png) => Some("image/png"),
        Some(Sniff::Jpeg) => Some("image/jpeg"),
        Some(Sniff::Gif) => Some("image/gif"),
        Some(Sniff::Webp) => Some("image/webp"),
        _ => None,
    }
}

/// Один прогон боевого net-find через весь конвейер: DDG-база аргументом
/// (боевая или заведомо мёртвая для проверки фолбэка), Commons — дефолт.
/// Цепочка сужена до «ddg commons» — этот прогон крылит именно DDG→Commons,
/// ротацию по четырём источникам принимает live-тест цепочки ниже.
/// Ok — находка (источник из stdout навыка, имя, байты); Err — причина
/// отсутствия файла: Commons транзитно отвечает cirrussearch-too-busy
/// (HTTP 200 + error-JSON), навык честно печатает «ничего не нашлось» —
/// это повод для повтора, а не провал навыка (замер 23.12.2026).
async fn live_net_find_attempt(tag: &str, ddg_base: &str) -> Result<(String, String, Vec<u8>), String> {
    let llm = MockLlm::new(&[("answer", &["Держи, любуйся."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned(tag, llm.clone(), tg.clone(), |cfg| {
        cfg.find_ddg_base = ddg_base.to_string();
        cfg.find_base = sych_rs::config::DEFAULT_FIND_BASE.into();
        cfg.find_sources = "ddg commons".into();
        // Боевая цепочка DDG(4+4 с) + Commons(6 с) + скачка(8 с) в дефолтные
        // 10 с не влезает — живой прогон с запасом (docs/06 советует >=25).
        cfg.skill_exec_timeout = 45;
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч найди картинку кота")).await;

    let sec = llm
        .asked_requests()
        .into_iter()
        .find(|r| r.role == Role::Answer)
        .expect("answer обязан состояться")
        .user
        .split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===")
        .nth(1)
        .expect("секция выполнения: триггер обязан ловить «сыч найди картинку кота»")
        .to_string();
    let media = tg.media();
    let outcome = if media.is_empty() {
        let line = sec.lines().find(|l| l.contains("ничего не нашлось")).unwrap_or("");
        if !line.is_empty() {
            Err(format!("пустая выдача: {line}"))
        } else if tg.texts().iter().any(|t| t.contains('🚫')) {
            Err("файл не прошёл досмотр attach (размер/тип) — повтор может помочь, выдача меняется".into())
        } else {
            Err(format!("медиа нет, а честной строки в секции тоже нет; хвост секции: {:?}", sec.chars().rev().take(160).collect::<String>()))
        }
    } else {
        assert_eq!(media.len(), 1, "net-find обязан приложить ровно один файл: {media:?}");
        assert_eq!(media[0].kind, MediaKind::Photo, "картинка обязана ехать фотоаттачем");
        let src = if sec.contains("взял с DDG") {
            "DDG"
        } else if sec.contains("взял с Викисклад") {
            "Commons"
        } else {
            panic!("в отчёте навыка нет строки «взял с …» приехавшего файла: {sec}");
        };
        Ok((src.to_string(), media[0].name.clone().unwrap_or_default(), media[0].bytes.clone()))
    };
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
    outcome
}

/// Повтороустойчивая обёртка: транзитный cirrussearch-too-busy боевого Commons
/// лечится паузой; три прогона без файла — красный тест с последней причиной.
async fn live_net_find_expect(tag: &str, ddg_base: &str) -> (String, String, Vec<u8>) {
    let mut last = String::from("ни одной попытки не случилось");
    for attempt in 1..=3 {
        match live_net_find_attempt(tag, ddg_base).await {
            Ok((src, name, bytes)) => {
                let mime = live_photo_mime(&bytes).unwrap_or("?");
                println!("[{tag}] попытка {attempt}: источник={src} файл={name} mime={mime} размер={} байт", bytes.len());
                return (src, name, bytes);
            }
            Err(reason) => {
                println!("[{tag}] попытка {attempt}: {reason} — повтор через 3 с");
                last = reason;
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        }
    }
    panic!("[{tag}] за 3 прогона конвейер ни разу не принёс файл; последняя причина: {last}");
}

/// Живая приёмка net-find (тип live_net_find): 1) боевой DDG-first — с
/// боевого IP этой машины DDG закрыт антиботом (202/403, замер 23.12.2026),
/// приёмкой считается файл, приехавший через Commons-фолбэк, источник
/// фиксируется по stdout навыка; 2) принудительный фолбэк при мёртвом
/// SYCH_DDG_BASE=http://127.0.0.1:1; 3) боевая доставка скачанного файла
/// в ЛС админа ровно ОДНИМ файлом (id — в info-логе).
#[tokio::test]
#[ignore = "боевая сеть + реальная отправка в ЛС админа: set -a; . ./.env; set +a; cargo test --test integration -- --ignored live_net_find --nocapture"]
async fn live_net_find_finds_kot_and_delivers_photo_to_admin() {
    // Логи теста — в stdout: по «message_id=…» из info-строк пишется протокол.
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();

    // 1) Боевой прогон: DDG-first по умолчанию; источник — по отчёту навыка.
    let (src1, name1, bytes1) =
        live_net_find_expect("live-nd-first", sych_rs::config::DEFAULT_FIND_DDG_BASE).await;
    let mime1 = live_photo_mime(&bytes1).expect("байты обязаны читаться как картинка (магик attach)");
    println!("[DDG-first] ИТОГ: источник={src1} файл={name1} mime={mime1} размер={} байт", bytes1.len());

    // 2) Принудительный фолбэк: DDG заведомо мёртв — навык обязан уехать на
    //    Викисклад и тоже принести файл.
    let (src2, name2, bytes2) = live_net_find_expect("live-nd-deadddg", "http://127.0.0.1:1").await;
    assert_eq!(src2, "Commons", "при мёртвом DDG источник обязан быть Викисклад");
    let mime2 = live_photo_mime(&bytes2).expect("фолбэк обязан дать валидную картинку (магик attach)");
    println!("[мёртвый DDG] ИТОГ: источник={src2} файл={name2} mime={mime2} размер={} байт", bytes2.len());

    // 3) Боевая доставка: ровно ОДИН файл в ЛС админа — тем же кодом, что
    //    идёт боевой ответ (паттерн live_media.rs: пин IPv4 + send_media_retry).
    use sych_rs::tg::{send_media_retry, TgSenderImpl};
    use teloxide::Bot;
    let _ = dotenvy::dotenv();
    let cfg = Config::from_env().expect(".env должен быть загружен: set -a; . ./.env; set +a");
    let admin = cfg.admin_user_id.expect("ADMIN_USER_ID из .env обязателен для live-приёмки");
    let pins = sych_rs::net::parse_pins(&cfg.ip_pins).expect("разобрать SYCH_IP_PINS");
    let http = sych_rs::net::build_client(&pins).expect("построить HTTP-клиент");
    let sender: Arc<dyn sych_rs::tg::TgSender> =
        Arc::new(TgSenderImpl { bot: Bot::with_client(cfg.telegram_token.clone(), http) });
    // Метка партии — текстом: её id возвращает send(), она граница прогона.
    let marker = sender
        .clone()
        .send(OutMsg {
            chat_id: admin,
            thread: None,
            reply_to: None,
            text: format!(
                "🧪 live-приёмка net-find: ниже ОДИН файл, проехавший конвейер (источник {src1}, {mime1}, {} байт)",
                bytes1.len()
            ),
            markdown: false,
        })
        .await
        .expect("метка обязана уйти")
        .expect("Bot API возвращает id метки");
    send_media_retry(
        &sender,
        OutMedia {
            chat_id: admin,
            thread: None,
            reply_to: Some(marker),
            bytes: bytes1,
            kind: MediaKind::Photo,
            caption: Some(format!("🧪 net-find: {name1} ({src1})")),
            name: Some(name1),
        },
    )
    .await
    .expect("фото обязано доставиться в ЛС админа");
    println!("доставлено ровно одно медиа в ЛС {admin}: метка message_id={marker}, id файла — в info-логе «message_id=…» выше");
}

/// Один прогон боевой цепочки ROTATION (полный список источников, без
/// сужения): Ok — находка (источник по stdout навыка, имя, байты); Err —
/// причина для повтора (транзитная живость источников/сети, замер
/// 23.12.2026). В ЛС ничего не уходит — конвейер доходит до MockTg.
async fn live_chain_attempt(tag: &str) -> Result<(String, String, Vec<u8>), String> {
    let llm = MockLlm::new(&[("answer", &["Держи, любуйся."])]);
    let tg = MockTg::new();
    let (ctx, data) = mk_ctx_data_tuned(tag, llm.clone(), tg.clone(), |cfg| {
        // Боевой список ddg openverse bing commons; цепочка четырёх
        // источников со скачкой в дефолтные 10 с не влезает (docs/06).
        cfg.skill_exec_timeout = 45;
    })
    .await;
    plant_net_find(&data.join("skills"));

    pipeline::process_message(ctx.clone(), text_msg(1, "сыч найди картинку лисы")).await;

    let sec = exec_section_of(&llm);
    let media = tg.media();
    let outcome = if media.is_empty() {
        let line = sec.lines().find(|l| l.contains("ничего не нашлось")).unwrap_or("");
        if !line.is_empty() {
            Err(format!("пустая выдача цепочки: {line}"))
        } else {
            Err(format!("медиа нет и честной строки нет; хвост: {:?}", sec.chars().rev().take(160).collect::<String>()))
        }
    } else {
        assert_eq!(media.len(), 1, "net-find обязан приложить ровно один файл: {media:?}");
        assert_eq!(media[0].kind, MediaKind::Photo, "картинка обязана ехать фотоаттачем");
        let src = if sec.contains("взял с DDG") {
            "DDG"
        } else if sec.contains("взял с Openverse") {
            "Openverse"
        } else if sec.contains("взял с Bing") {
            "Bing"
        } else if sec.contains("взял с Викисклад") {
            "Commons"
        } else {
            panic!("в отчёте навыка нет «взял с …» приехавшего файла: {sec}");
        };
        Ok((src.to_string(), media[0].name.clone().unwrap_or_default(), media[0].bytes.clone()))
    };
    ctx.store.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
    outcome
}

/// Живая приёмка цепочки ROTATION (тип live_net_find_chain): «сыч найди
/// картинку лисы» полным боевым списком ddg→openverse→bing→commons со
/// стартовой раскачкой; приёмка — файл с магиком картинки, в протокол
/// уходят фактический источник и размер. В ЛС НЕ отправляем: доставка
/// крыта прежним прогоном (message_id=122), не спамим. Прогон:
/// ```text
/// cargo test --test integration -- --ignored live_net_find_chain --nocapture
/// ```
#[tokio::test]
#[ignore = "боевая сеть, без отправки в ЛС: cargo test --test integration -- --ignored live_net_find_chain --nocapture"]
async fn live_net_find_chain_fox_reports_source_and_bytes() {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let mut last = String::from("ни одной попытки не случилось");
    for attempt in 1..=3 {
        match live_chain_attempt("live-nd-chain").await {
            Ok((src, name, bytes)) => {
                let mime = live_photo_mime(&bytes).expect("байты обязаны читаться как картинка (магик attach)");
                println!("[live-цепочка] лиса, попытка {attempt}: источник={src} файл={name} mime={mime} размер={} байт", bytes.len());
                assert!(!bytes.is_empty(), "пустой файл — не находка");
                assert!(matches!(src.as_str(), "DDG" | "Openverse" | "Bing" | "Commons"), "неизвестный источник: {src}");
                return;
            }
            Err(reason) => {
                println!("[live-цепочка] попытка {attempt}: {reason} — повтор через 3 с");
                last = reason;
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        }
    }
    panic!("[live-цепочка] за 3 прогона ни один источник не принёс файл; последняя причина: {last}");
}
