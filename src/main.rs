//! Bootstrap: конфиг → самопроверки (миграции, getMe, /models, warmup LLM) →
//! long polling с корректной остановкой по SIGTERM/SIGINT (порядок старта — §10).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, bail};
use teloxide::dispatching::{Dispatcher, UpdateHandler};
use teloxide::prelude::Requester;
use teloxide::types::Update;
use teloxide::Bot;
use tracing_subscriber::EnvFilter;

use sych_rs::config::Config;
use sych_rs::llm::roles;
use sych_rs::llm::LlmClient;
use sych_rs::net;
use sych_rs::pipeline::{self, Ctx};
use sych_rs::store::{self, Store};
use sych_rs::tg::{TgSender, TgSenderImpl};

/// Bootstrap и крошечный CLI. Без аргументов — обычный запуск бота;
/// `export`/`import` — резервное копирование базы (расширение M1, README
/// «Резервное копирование и восстановление»). Разбор аргументов ручной:
/// таблица зависимостей §2.2 строга, а грамматика — три флага.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // dotenv не обязателен: процесс можно запускать и с чистым окружением.
    // Он нужен и CLI (SYCH_DB_PATH живёт в .env), поэтому до разбора аргументов.
    let _ = dotenvy::dotenv();

    let argv: Vec<String> = std::env::args().skip(1).collect();
    if let Some(sub) = argv.first() {
        match run_cli(sub, &argv[1..]) {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                eprintln!("ошибка: {e:#}");
                std::process::exit(1);
            }
        }
    }
    run_bot().await
}

fn usage() -> &'static str {
    "использование:\n  \
     sych-rs                                — запустить бота\n  \
     sych-rs export --out <файл> [--db <путь>] — снимок базы в JSON\n  \
     sych-rs import --in  <файл> [--db <путь>] — восстановление базы из снимка"
}

/// Значение флага вида `--имя значение`; если флаг есть, а значения нет — ошибка.
fn flag(args: &[String], name: &str) -> anyhow::Result<Option<PathBuf>> {
    match args.iter().position(|a| a == name) {
        Some(i) => match args.get(i + 1) {
            Some(v) if !v.starts_with("--") => Ok(Some(PathBuf::from(v))),
            _ => bail!("флаг {name} требует значение (путь к файлу)"),
        },
        None => Ok(None),
    }
}

/// Та же логика дефолта, что у бота: SYCH_DB_PATH или data/sych.db.
fn cli_db_path(args: &[String]) -> anyhow::Result<PathBuf> {
    if let Some(p) = flag(args, "--db")? {
        return Ok(p);
    }
    Ok(match std::env::var("SYCH_DB_PATH") {
        Ok(v) if !v.trim().is_empty() => PathBuf::from(v.trim()),
        _ => PathBuf::from("data/sych.db"),
    })
}

/// Возвращает код выхода процесса (0 — успех, 2 — неверная команда).
fn run_cli(sub: &str, args: &[String]) -> anyhow::Result<i32> {
    match sub {
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(0)
        }
        "export" => {
            let out = flag(args, "--out")?.context("export требует --out <файл>")?;
            let db = cli_db_path(args)?;
            let st = store::export_db(&db, &out)?;
            println!(
                "экспорт {}: снимок схемы v{}, {} таблиц(ь), {} строк(а) → {}",
                db.display(),
                st.schema_version,
                st.tables.len(),
                st.total_rows(),
                out.display()
            );
            for (t, n) in st.tables.iter().filter(|(_, n)| *n > 0) {
                println!("  {t}: {n}");
            }
            Ok(0)
        }
        "import" => {
            let inp = flag(args, "--in")?.context("import требует --in <файл>")?;
            let db = cli_db_path(args)?;
            let st = store::import_db(&db, &inp)?;
            println!(
                "импорт в {}: восстановлено {} таблиц(ь), {} строк(а) (схема v{})",
                db.display(),
                st.tables.len(),
                st.total_rows(),
                st.schema_version
            );
            for (t, n) in st.tables.iter().filter(|(_, n)| *n > 0) {
                println!("  {t}: {n}");
            }
            Ok(0)
        }
        other => {
            eprintln!("неизвестная команда: {other}\n{}", usage());
            Ok(2)
        }
    }
}

/// Полноценный запуск бота: самопроверки (§10) → long polling.
async fn run_bot() -> anyhow::Result<()> {

    // §11: compact-логи с timestamp; RUST_LOG, дефолт — info + наши debug.
    tracing_subscriber::fmt()
        .compact()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,sych_rs=debug")),
        )
        .init();

    let cfg = Arc::new(Config::from_env().context("конфигурация не собрана")?);
    tracing::info!(
        "Сыч запущен и готов пояснять за жизнь (v{}, модель {}, TZ {})",
        env!("CARGO_PKG_VERSION"),
        cfg.llm_model,
        cfg.tz
    );
    if cfg.admin_user_id.is_none() {
        // Деградация по таблице §10: админ-фичи выключены, smoke-M1 это не ломает.
        tracing::warn!("ADMIN_USER_ID не задан — security/алерты//restart выключены");
    }

    // 1. Хранилище: каталог, прагмы, миграции, писатель.
    let store = Store::open(&cfg.db_path, cfg.tz).await?;

    // 2. HTTP-клиент со столом IPv4-пинов (без него Telegram не достижим, протокол §2).
    let pins = net::parse_pins(&cfg.ip_pins).context("разобрать SYCH_IP_PINS")?;
    let http = net::build_client(&pins)?;

    // 3. getMe: проверяет и пин, и токен; ошибка понятная, а не вечный таймаут.
    let bot = Bot::with_client(cfg.telegram_token.clone(), http.clone());
    let me = bot.get_me().await.map_err(|e| {
        anyhow::anyhow!(
            "getMe не прошёл ({e}) — проверь TELEGRAM_BOT_TOKEN и SYCH_IP_PINS \
             (api.telegram.org должен пиниться на IPv4 DC)"
        )
    })?;
    tracing::info!("getMe ok: @{} (id {})", me.username.as_deref().unwrap_or("?"), me.id.0);

    // 4. LiteLLM: GET /models + присутствие модели (нет — warn, не abort, по §10).
    check_models(&http, &cfg).await.context("проверка /models не прошла")?;

    // 4.5 Тексты: единый файл config/texts.toml (перенос — §3.30). На старте
    // обязан читаться (fail-fast, как прочие конфиг-ошибки); далее hot-reload.
    let texts_cache = Arc::new(
        sych_rs::texts::TextCache::load(&cfg.texts_path).context("файл текстов не загружается")?,
    );

    // 5. Warmup: один короткий LLM-вызов ловит битый ключ/модель до первого юзера.
    let llm = Arc::new(LlmClient::new(http.clone(), &cfg, store.clone()));
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        roles::warmup(&(llm.clone() as _), &texts_cache.get().prompt.warmup_ping),
    )
    .await
    .map_err(|_| anyhow::anyhow!("warmup LLM завис (60 с) — проверь OPENAI_BASE_URL"))?
    .context("warmup LLM не прошёл")?;
    tracing::info!("warmup LLM ok");

    // 6. Конвейер + поллинг; остановка по SIGTERM/SIGINT с drain-ом писателя.
    let tg: Arc<dyn TgSender> = Arc::new(TgSenderImpl { bot: bot.clone() });
    // Навыки: прогрев кэша первым сканом при старте (нет каталога — warn, пустой
    // набор, не падение; далее hot-reload по fingerprint на каждой сборке промпта).
    let skills_cache = sych_rs::skills::warm(&cfg.skills_path);
    let ctx = Arc::new(Ctx {
        cfg: cfg.clone(),
        store: store.clone(),
        llm,
        tg,
        bot_user_id: me.id.0 as i64,
        http: http.clone(),
        answers: std::sync::atomic::AtomicU64::new(0),
        rng: std::sync::Arc::new(std::sync::Mutex::new(rand_rng_seed())),
        skills: skills_cache,
        texts: texts_cache,
        live: sych_rs::sources::builtin_arc(),
    });

    // Фоновый «Архивариус» (M2, §8.1): тикер 60 с, батчи по 20 сообщений.
    // Живёт до конца процесса; kill при остановке не нужен — задания fire-and-forget.
    {
        let wctx = ctx.clone();
        tokio::spawn(async move { sych_rs::dossier::worker_loop(wctx).await });
    }
    // Media-out (контракт ATTACH, лид-бриф §3): песочницы <data>/media-out и
    // <data>/inbox + TTL-sweep (SYCH_MEDIA_TMP_TTL_HOURS) — первый проход сразу
    // при старте (пережившее простой добро не должно жить вечно), далее почасово.
    sych_rs::attach::ensure_media_dirs(&cfg);
    {
        let wcfg = cfg.clone();
        tokio::spawn(async move { sych_rs::attach::sweep_loop(wcfg).await });
    }
    // Тикер напоминаний (M3, §9.2): тот же ритм 60 с; первый тик немедленный —
    // просроченные после рестарта доходят сразу.
    {
        let wctx = ctx.clone();
        tokio::spawn(async move { sych_rs::reminders::worker_loop(wctx).await });
    }
    // Инструкции: файл → таблица (экспорт их забирал и в M1; источник истины — файл).
    {
        let list = sych_rs::persona::load_instructions(&cfg.instructions_path);
        if !list.is_empty() {
            tracing::info!("инструкции: {} шт. синхронизировано в БД", list.len());
            store.sync_instructions(list).await;
        }
    }

    // teloxide 0.17 / dptree: нас интересуют только новые сообщения (редактированные
    // не обрабатывались и у Сыча: bot.on('message')). Один endpoint на весь апдейт:
    // цепочка branch+endpoint+endpoint зациклила бы dptree в «Dead code detected»
    // (второй обработчик по его статической сигнатуре недостижим).
    let msg_ctx = ctx.clone();
    let handler = teloxide::prelude::dptree::entry().endpoint(move |update: Update| {
        let ctx = msg_ctx.clone();
        async move {
            match update.kind {
                teloxide::types::UpdateKind::Message(msg) => {
                    pipeline::process_message(ctx, msg).await;
                }
                other => {
                    tracing::trace!("апдейт без нового сообщения: {other:?}");
                }
            }
            Ok::<(), anyhow::Error>(())
        }
    });
    let handler: UpdateHandler<_> = handler;

    let mut dp = Dispatcher::builder(bot, handler).build();

    tokio::select! {
        r = dp.dispatch() => {
            // В штатном режиме dispatch не возвращается; вернётся — значит поллинг умер.
            tracing::error!("поллинг завершился сам: {r:?}");
        }
        _ = shutdown_signal() => {
            tracing::info!("сигнал остановки: гасим поллинг и осушаем очередь писателя");
        }
    }
    drop(dp);

    store.shutdown().await;
    tracing::info!("Сыч корректно лёг спать");
    Ok(())
}

/// GET {base}/models (проверка из §10); секрет только в заголовке, не в логах.
async fn check_models(http: &reqwest::Client, cfg: &Config) -> anyhow::Result<()> {
    let url = format!("{}/models", cfg.openai_base_url);
    let resp = http
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .bearer_auth(&cfg.openai_api_keys[0])
        .send()
        .await
        .with_context(|| format!("запрос {url} не дошёл (проверь сеть/IPv6)"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("GET {url} вернул HTTP {}", status.as_u16());
    }
    let body: serde_json::Value = resp.json().await.context("/models отдал не JSON")?;
    let ids: Vec<&str> = body["data"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m["id"].as_str())
                .collect()
        })
        .unwrap_or_default();
    if ids.iter().any(|id| *id == cfg.llm_model) {
        tracing::info!("/models ok: модель {} доступна (всего {})", cfg.llm_model, ids.len());
    } else {
        tracing::warn!("/models ok, но модели {} там нет — проверь LLM_MODEL", cfg.llm_model);
    }
    Ok(())
}

/// SIGTERM (systemd) или Ctrl+C.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("registered SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("пойман SIGINT"),
        _ = term.recv() => tracing::info!("пойман SIGTERM"),
    }
}

/// Сид общего жребия конвейера: от ОС, а если ОС-энтропия недоступна — от часов
/// (детерминированные сиды — прерогатива тестов, Ctx::rng там ставится вручную).
fn rand_rng_seed() -> rand::rngs::StdRng {
    use rand::SeedableRng as _;
    rand::rngs::StdRng::try_from_os_rng().unwrap_or_else(|_| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x5EC1_2026);
        rand::rngs::StdRng::seed_from_u64(nanos)
    })
}
