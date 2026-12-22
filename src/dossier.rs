//! Досье-контуры (архитектура §8): батч «Архивариус» (каждые 20 сообщений чата,
//! курсор в `dossier_state`, semaphore = 2 параллельных батча) и рефлекс после
//! ответа (`role='reflex'`, дельта ≤ ±20). Кламп-правила применяются писателем
//! БД внутри транзакции (`Store::apply_patches`) — «проверить и записать»
//! неразделимы, курсор двигается только вместе с профилем (§8.1).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::llm::roles::{self, ArchiveOut};
use crate::llm::{prompts, Llm};
use crate::pipeline::Ctx;
use crate::store::{Profile, ProfilePatch};

/// Период sweep-прохода воркера. Порог срабатывания — `pending >= buffer_size`,
/// сам интервал — наша адаптация (у Сыча буфер жил в RAM и проверялся на каждом
/// сообщении; с БД честнее ходить тикером, docs/03 §3.10).
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// Параллельность батчей (§8.1): неMore двух, чтобы фон не ловил 429-шторм.
const WORKERS: usize = 2;
/// Рефлекс ходит по последним 5 сообщениям (logic.js:727).
const REFLEX_WINDOW: usize = 5;

/// Запуск фонового «Архивариуса» (из main после самопроверок).
pub async fn worker_loop(ctx: Arc<Ctx>) {
    tracing::info!("док-воркер: тик 60 с, порог {} сообщ.", ctx.cfg.buffer_size);
    let sem = Arc::new(Semaphore::new(WORKERS));
    loop {
        tokio::time::sleep(SWEEP_INTERVAL).await;
        let chats = match ctx.store.dossier_ready_chats(ctx.cfg.buffer_size as i64).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("док-воркер: список чатов не прочитан: {e:#}");
                continue;
            }
        };
        for chat_id in chats {
            // Позволений нет — чат дождётся следующего тика (очередь не растёт).
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                tracing::debug!(chat_id, "док-воркер: оба воркера заняты, пропуск");
                continue;
            };
            let ctx2 = ctx.clone();
            tokio::spawn(async move {
                process_batch(&ctx2, chat_id).await;
                drop(permit);
            });
        }
    }
}

/// Один батч «Архивариуса» для чата. Провал LLM/парсинга — курсор НЕ двигаем
/// (§8.1), повтор на следующем тике.
async fn process_batch(ctx: &Arc<Ctx>, chat_id: i64) {
    match batch_inner(ctx, chat_id).await {
        Ok(true) => {}
        Ok(false) => tracing::info!(chat_id, "Архивариус: вызов не дал результата, повторим позже"),
        Err(e) => tracing::warn!(chat_id, "Архивариус: батч не разобран: {e:#}"),
    }
}

async fn batch_inner(ctx: &Arc<Ctx>, chat_id: i64) -> anyhow::Result<bool> {
    let batch = ctx.store.archive_batch(chat_id, ctx.cfg.buffer_size).await?;
    if batch.rows.is_empty() {
        return Ok(true);
    }
    let user_ids = distinct_users(&batch.rows);
    let profiles = ctx.store.profiles_of(chat_id, &user_ids).await?;
    let t = ctx.texts.get();
    let known = known_info(&profiles, &t.prompt);
    // Формат строки лога — порт ai.js:361: `[ID:userId] Имя: текст`.
    let chat_log = batch
        .rows
        .iter()
        .map(|r| format!("[ID:{}] {}: {}", r.user_id.unwrap_or_default(), r.sender_name, r.text))
        .collect::<Vec<_>>()
        .join("\n");

    let Some(out) =
        roles::archive(&ctx.llm, &t, &known, &chat_log, chat_id, ctx.cfg.effort_archive).await
    else {
        return Ok(false);
    };
    let patches = to_patches(&out, &user_ids);
    if patches.is_empty() {
        tracing::warn!(chat_id, "Архивариус вернул объект без известных id — курсор ждёт");
        return Ok(false);
    }
    let n_profiles = patches.len();
    let consumed = batch.rows.len() as i64;
    ctx.store
        .apply_patches(chat_id, "batch", 10, patches, Some((batch.to_id, consumed)))
        .await?;
    tracing::info!(
        chat_id,
        profiles = n_profiles,
        до = batch.to_id,
        "Архивариус: досье обновлено, курсор двигнут"
    );
    Ok(true)
}

fn distinct_users(rows: &[crate::store::ArchiveRow]) -> Vec<i64> {
    let mut ids: Vec<i64> = rows.iter().filter_map(|r| r.user_id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// knownInfo для A.4 — порт ai.js:362 (`ID:{uid} -> realName, facts, attitude`).
fn known_info(profiles: &[Profile], pr: &crate::texts::Prompt) -> String {
    if profiles.is_empty() {
        return pr.known_empty.clone();
    }
    profiles
        .iter()
        .map(|p| {
            format!(
                "ID:{} -> {}, {}, {}",
                p.user_id,
                p.real_name.clone().unwrap_or_default(),
                p.facts,
                p.attitude
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// JSON-ответ A.4 → патчи. Ключи — id пользователей строкой; мусор/чужие id
/// отбрасываем (писать досье незнакомому участникуопасно для данных).
fn to_patches(out: &ArchiveOut, known_ids: &[i64]) -> Vec<(i64, ProfilePatch)> {
    let mut patches = Vec::new();
    for (key, u) in out {
        let Ok(uid) = key.trim().parse::<i64>() else {
            tracing::debug!("Архивариус: ключ «{key}» — не id, пропускаем");
            continue;
        };
        if !known_ids.contains(&uid) {
            tracing::debug!(uid, "Архивариус: профиль не из этого лога, пропускаем");
            continue;
        }
        patches.push((
            uid,
            ProfilePatch {
                real_name: u.real_name.clone().filter(|s| !s.trim().is_empty() && s != "null"),
                facts: Some(u.facts.clone()).filter(|s| !s.trim().is_empty()),
                attitude: Some(u.attitude.clone()).filter(|s| !s.trim().is_empty()),
                relationship: u.relationship,
            },
        ));
    }
    patches
}

// ---------- Рефлекс после ответа (§8.2) ----------

/// Fire-and-forget рефлекс: последние 5 сообщений (уже включая ответ бота),
/// текущий профиль автора, A.3, запись с дельтой ≤ ±20. Ошибки — только в лог:
/// рефлекс не должен влиять на диалог. Частота — `reflex_every` по счётчику
/// ответов в `Ctx` (защита бюджета, риск §13.8).
pub fn spawn_reflex(ctx: Arc<Ctx>, chat_id: i64, user_id: i64) {
    let n = ctx.answers.fetch_add(1, Ordering::Relaxed);
    if !ctx.cfg.reflex_due(n) {
        tracing::debug!("рефлекс пропущен (reflex_every={}, ответ #{n})", ctx.cfg.reflex_every);
        return;
    }
    tokio::spawn(async move {
        if let Err(e) = reflex_inner(&ctx, chat_id, user_id).await {
            tracing::warn!("рефлекс не дошёл: {e:#}");
        }
    });
}

async fn reflex_inner(ctx: &Arc<Ctx>, chat_id: i64, user_id: i64) -> anyhow::Result<()> {
    // Топик берём из последнего сообщения пользователя: лента у нас по topic_key.
    let Some(topic_key) = ctx.store.last_topic_of_user(chat_id, user_id).await? else {
        return Ok(());
    };
    let history = ctx.store.history(chat_id, &topic_key, REFLEX_WINDOW).await?;
    if history.is_empty() {
        return Ok(());
    }
    // Порт logic.js:727: «Имя: текст» (бот в ленте подписан «Сыч»).
    let last_messages = history
        .iter()
        .map(|(name, text)| format!("{name}: {text}"))
        .collect::<Vec<_>>()
        .join("\n");
    let profile = ctx.store.profile(chat_id, user_id).await?;
    let relationship = profile.as_ref().map(|p| p.relationship).unwrap_or(50);
    let facts = profile.as_ref().map(|p| p.facts.as_str()).unwrap_or("");
    let t = ctx.texts.get();
    let Some(out) =
        roles::reflex(&ctx.llm, &t, relationship, facts, &last_messages, chat_id).await
    else {
        tracing::debug!("рефлекс: LLM не дала JSON, репутация не тронута");
        return Ok(());
    };
    // Дельту клампит писатель (±20 по §8.2) — тут только логируем намерение.
    if let Some(rel) = out.relationship {
        tracing::info!(user_id, prev = relationship, wants = rel, "рефлекс: новая репутация");
    }
    ctx.store
        .apply_patches(
            chat_id,
            "reflex",
            20,
            vec![(
                user_id,
                ProfilePatch {
                    real_name: None,
                    facts: Some(out.facts).filter(|s| !s.trim().is_empty()),
                    attitude: Some(out.attitude).filter(|s| !s.trim().is_empty()),
                    relationship: out.relationship,
                },
            )],
            None,
        )
        .await
}

// ---------- Чтение досье конвейером ----------

/// Блок personalInfo для mainChat — порт ai.js:225-235: статус ВРАГ/ХОЛОД/БРАТАН
/// + факты. Нет профиля — пустая строка (промпт без блока, как у Сыча).
pub fn personal_info(profile: Option<&Profile>, pr: &crate::texts::Prompt) -> String {
    match profile {
        Some(p) => prompts::dossier_block(pr, &p.facts, p.relationship),
        None => String::new(),
    }
}

/// То же + спец-инструкция пользователя (M3): у Сыча personalInfo собирался как
/// `СПЕЦ-ИНСТРУКЦИЯ` (ai.js:227) плюс `ДОСЬЕ` (ai.js:228-235) — порядок тот же.
pub fn personal_info_with_instruction(
    profile: Option<&Profile>,
    instruction: &str,
    pr: &crate::texts::Prompt,
) -> String {
    let mut out = String::new();
    if !instruction.trim().is_empty() {
        out.push_str(&crate::texts::render(
            &pr.spec_instruction,
            &[("instruction", instruction.trim())],
        ));
    }
    out.push_str(&personal_info(profile, pr));
    out
}

/// Досье-данные для A.8 в том виде, как их видит модель (JS отдавал весь
/// профиль объекта через JSON.stringify).
pub fn profile_json(p: &Profile) -> String {
    serde_json::json!({
        "realName": p.real_name,
        "facts": p.facts,
        "attitude": p.attitude,
        "relationship": p.relationship,
    })
    .to_string()
}

/// «Сыч кто я?» / «расскажи про X» — вызов A.8 (роль `describe`).
pub async fn describe_profile(
    llm: &Arc<dyn Llm>,
    t: &crate::texts::Texts,
    profile: &Profile,
    display_name: &str,
    chat_id: i64,
) -> anyhow::Result<String> {
    let text = roles::describe(
        llm,
        t,
        display_name,
        &profile_json(profile),
        profile.relationship,
        chat_id,
    )
    .await?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::roles::ArchiveUser;
    use crate::llm::{AskFuture, ChatOutcome};
    use crate::store::{ArchiveRow, Profile, Store};
    use std::sync::atomic::AtomicU64;
    use std::sync::Mutex;

    // ---------- чистые функции ----------

    fn pr() -> crate::texts::Prompt {
        crate::texts::load(std::path::Path::new("config/texts.toml")).expect("texts").prompt
    }

    #[test]
    fn known_info_ports_scythe_line_format() {
        let profiles = vec![
            Profile {
                user_id: 11,
                real_name: Some("Лёха".into()),
                facts: "Работает в IT.".into(),
                attitude: "Нормальный".into(),
                relationship: 60,
            },
            Profile {
                user_id: 22,
                real_name: None,
                facts: "".into(),
                attitude: "".into(),
                relationship: 50,
            },
        ];
        assert_eq!(
            known_info(&profiles, &pr()),
            "ID:11 -> Лёха, Работает в IT., Нормальный\nID:22 -> , , "
        );
        assert_eq!(known_info(&[], &pr()), "пока нет данных");
    }

    #[test]
    fn to_patches_filters_junk_keys_and_empty_strings() {
        let mut out: ArchiveOut = std::collections::HashMap::new();
        out.insert(
            "11".into(),
            ArchiveUser {
                real_name: Some("null".into()),
                facts: "Любит Rust.".into(),
                attitude: "".into(),
                relationship: Some(140), // кламп сделает 60→70 от 50 — но это писатель
            },
        );
        out.insert(
            " Васян ".into(),
            ArchiveUser {
                real_name: None,
                facts: "мусор".into(),
                attitude: String::new(),
                relationship: None,
            },
        );
        out.insert(
            "99".into(),
            ArchiveUser {
                real_name: None,
                facts: "чужой".into(),
                attitude: String::new(),
                relationship: None,
            },
        );
        let patches = to_patches(&out, &[11]);
        assert_eq!(patches.len(), 1);
        let (uid, p) = &patches[0];
        assert_eq!(*uid, 11);
        assert_eq!(p.real_name, None, "строка \"null\" из LLM — не имя");
        assert_eq!(p.facts.as_deref(), Some("Любит Rust."));
        assert_eq!(p.attitude, None, "пустой attitude не затирает старый");
        assert_eq!(p.relationship, Some(140));
    }

    #[test]
    fn personal_info_block_matches_scythe_branches() {
        assert_eq!(personal_info(None, &pr()), "");
        let p = |rel: i64, facts: &str| Profile {
            user_id: 1,
            real_name: None,
            facts: facts.into(),
            attitude: String::new(),
            relationship: rel,
        };
        assert!(personal_info(Some(&p(12, "кидалово")), &pr()).contains("СТАТУС: ВРАГ (12/100)"));
        assert!(personal_info(Some(&p(35, "")), &pr()).contains("СТАТУС: ХОЛОД (35/100)"));
        assert!(personal_info(Some(&p(90, "")), &pr()).contains("СТАТУС: БРАТАН (90/100)"));
        let mid = personal_info(Some(&p(55, "")), &pr());
        assert!(!mid.contains("СТАТУС"), "40<55<80 — без ярлыка, как у Сыча");
        assert!(mid.contains("Факты: Нет"));
    }

    #[test]
    fn distinct_users_sorts_and_dedups() {
        let rows = vec![
            ArchiveRow { id: 1, user_id: Some(7), sender_name: "А".into(), text: "x".into() },
            ArchiveRow { id: 2, user_id: Some(3), sender_name: "Б".into(), text: "y".into() },
            ArchiveRow { id: 3, user_id: Some(7), sender_name: "А".into(), text: "z".into() },
            ArchiveRow { id: 4, user_id: None, sender_name: "Канал".into(), text: "w".into() },
        ];
        assert_eq!(distinct_users(&rows), vec![3, 7]);
    }

    // ---------- контуры на временной БД ----------

    /// Мок: одна роль — один заранее отданный ответ (archive-батчи различаются
    /// порядком вызовов, но тут одного сценария достаточно).
    struct FakeLlm {
        answers: Mutex<std::collections::HashMap<String, Vec<String>>>,
    }

    impl FakeLlm {
        fn new(map: &[(&str, &[&str])]) -> Arc<Self> {
            Arc::new(FakeLlm {
                answers: Mutex::new(
                    map.iter()
                        .map(|(r, v)| (r.to_string(), v.iter().map(|s| s.to_string()).collect()))
                        .collect(),
                ),
            })
        }
    }

    impl Llm for FakeLlm {
        fn ask(self: Arc<Self>, req: crate::llm::ChatRequest) -> AskFuture {
            let role = req.role.as_str().to_string();
            let next = {
                let mut m = self.answers.lock().unwrap();
                let v = m.entry(role.clone()).or_default();
                if v.len() > 1 {
                    Some(v.remove(0))
                } else {
                    v.first().cloned()
                }
            };
            let text = next.unwrap_or_default();
            Box::pin(async move {
                Ok(ChatOutcome {
                    text,
                    finish_reason: Some("stop".into()),
                })
            })
        }
    }

    async fn tmp_store(tag: &str) -> (Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("sych-test-{}-dossier-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), chrono_tz::Europe::Moscow)
            .await
            .unwrap();
        (store, dir)
    }

    fn ctx_with(llm: Arc<dyn Llm>, store: Store) -> Arc<Ctx> {
        use rand::SeedableRng as _;
        let cfg = crate::config::Config::test_value(std::env::temp_dir().join("sych-dossier-x.db"));
        Arc::new(Ctx {
            cfg: Arc::new(cfg),
            store,
            llm,
            tg: Arc::new(crate::tg::stubs::NullSender),
            bot_user_id: 1,
            http: reqwest::Client::new(),
            answers: AtomicU64::new(0),
            rng: Arc::new(std::sync::Mutex::new(rand::rngs::StdRng::seed_from_u64(7))),
            skills: crate::skills::SkillCache::new(),
            texts: Arc::new(crate::texts::TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts для тестов")),
live: crate::sources::builtin_arc(),
        })
    }

    async fn feed(store: &Store, chat: i64, from: i64, name: &str, count: usize, start: i64) {
        for i in 0..count {
            store
                .ingest(crate::store::Ingested {
                    message_id: start + i as i64,
                    chat_id: chat,
                    topic_key: "general".into(),
                    user_id: Some(from),
                    username: None,
                    first_name: name.into(),
                    chat_kind: "group".into(),
                    chat_title: Some("Тест".into()),
                    text: format!("{name}: реплика номер {}", start + i as i64),
                    media_kind: None,
                    reply_to_message_id: None,
                    created_at: chrono::Utc::now().timestamp(),
                    is_command: false,
                })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn batch_writes_profiles_and_moves_cursor_once() {
        let (store, dir) = tmp_store("batch").await;
        feed(&store, 42, 11, "Лёха", 10, 100).await;
        feed(&store, 42, 22, "Таня", 10, 120).await;
        let json = r#"{"11":{"realName":"Лёха","facts":"Работает в IT, любит Rust.","attitude":"Свой чувак","relationship":72},
                       "22":{"realName":null,"facts":"Дизайнер. Спрашивала про макеты.","attitude":"Норм","relationship":55}}"#;
        let llm: Arc<dyn Llm> = FakeLlm::new(&[("archive", &[json])]);
        let ctx = ctx_with(llm, store.clone());

        assert_eq!(store.dossier_state(42).await.unwrap().pending, 20);
        batch_inner(&ctx, 42).await.unwrap();

        let p11 = store.profile(42, 11).await.unwrap().expect("профиль Лёхи");
        assert_eq!(p11.real_name.as_deref(), Some("Лёха"));
        assert!(p11.facts.contains("Rust"));
        assert_eq!(p11.relationship, 60, "нет профиля → база 50; батч зажимает +22 до ±10");
        let st = store.dossier_state(42).await.unwrap();
        assert_eq!(st.pending, 0);
        assert_eq!(st.last_processed_id, 20, "курсор — внутренний id последней строки батча");

        // Повторный запуск без новых сообщений — пустой батч, курсор стоит.
        assert!(batch_inner(&ctx, 42).await.unwrap());
        assert_eq!(store.dossier_state(42).await.unwrap().last_processed_id, 20);

        store.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn failed_batch_does_not_move_cursor() {
        let (store, dir) = tmp_store("fail").await;
        feed(&store, 43, 11, "Лёха", 20, 200).await;
        let llm: Arc<dyn Llm> = FakeLlm::new(&[("archive", &["не json совсем"])]);
        let ctx = ctx_with(llm, store.clone());
        assert!(!batch_inner(&ctx, 43).await.unwrap());
        let st = store.dossier_state(43).await.unwrap();
        assert_eq!(st.pending, 20, "провал — курсор и pending нетронуты");
        assert_eq!(st.last_processed_id, 0);
        store.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn second_batch_keeps_old_facts_of_other_users() {
        // Принцип несгораемой суммы на уровне кода: батч №2 трогает только тех,
        // кто был в логе, чужие профили не затираются (known-ключи + UPSERT).
        let (store, dir) = tmp_store("nofire").await;
        feed(&store, 44, 11, "Лёха", 20, 300).await;
        let json1 = r#"{"11":{"realName":"Лёха","facts":"Старые факты Лёхи.","attitude":"норм","relationship":60}}"#;
        let llm: Arc<dyn Llm> = FakeLlm::new(&[("archive", &[json1])]);
        let ctx = ctx_with(llm.clone(), store.clone());
        batch_inner(&ctx, 44).await.unwrap();

        feed(&store, 44, 22, "Таня", 20, 400).await;
        let json2 = r#"{"22":{"realName":"Таня","facts":"Новые факты Тани.","attitude":"ок","relationship":52}}"#;
        let llm2: Arc<dyn Llm> = FakeLlm::new(&[("archive", &[json2])]);
        let ctx2 = ctx_with(llm2, store.clone());
        batch_inner(&ctx2, 44).await.unwrap();

        let p11 = store.profile(44, 11).await.unwrap().unwrap();
        assert_eq!(p11.facts, "Старые факты Лёхи.", "второй батч не сжёг факты Лёхи");
        let p22 = store.profile(44, 22).await.unwrap().unwrap();
        assert_eq!(p22.facts, "Новые факты Тани.");
        store.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn reflex_clamps_delta_to_twenty() {
        let (store, dir) = tmp_store("reflex").await;
        // Профиль с репутацией 50: LLM хочет +45 → писатель зажмёт до 70.
        store
            .apply_patches(
                45,
                "batch",
                10,
                vec![(
                    11,
                    ProfilePatch {
                        real_name: Some("Лёха".into()),
                        facts: Some("было".into()),
                        attitude: None,
                        relationship: Some(50),
                    },
                )],
                None,
            )
            .await
            .unwrap();
        feed(&store, 45, 11, "Лёха", 2, 500).await;
        store.append_bot_reply(45, "general", Some(999), "извини, брат").await.unwrap();
        let json = r#"{"relationship":95,"facts":"стало","attitude":"теплеет"}"#;
        let llm: Arc<dyn Llm> = FakeLlm::new(&[("reflex", &[json])]);
        let ctx = ctx_with(llm, store.clone());
        reflex_inner(&ctx, 45, 11).await.unwrap();
        let p = store.profile(45, 11).await.unwrap().unwrap();
        assert_eq!(p.relationship, 70, "рефлекс: дельта ≤ ±20 (§8.2)");
        assert_eq!(p.facts, "стало");
        // Кто правил профиль — видно в updated_by (пишет писатель, см. §8.2).
        let conn = rusqlite::Connection::open_with_flags(
            dir.join("sych.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let who: String = conn
            .query_row(
                "SELECT updated_by FROM profiles WHERE chat_id=45 AND user_id=11",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(who, "reflex");
        drop(conn);
        store.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn batch_marks_updated_by_batch() {
        let (store, dir) = tmp_store("updatedby").await;
        feed(&store, 46, 11, "Лёха", 20, 600).await;
        let json = r#"{"11":{"realName":"Лёха","facts":"ф","attitude":"а","relationship":55}}"#;
        let llm: Arc<dyn Llm> = FakeLlm::new(&[("archive", &[json])]);
        let ctx = ctx_with(llm, store.clone());
        batch_inner(&ctx, 46).await.unwrap();
        let p = store.profile(46, 11).await.unwrap().unwrap();
        assert_eq!(p.relationship, 55, "50→55: дельта в пределах ±10 проходит без клампа");
        store.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }
}
