//! SQLite-хранилище (архитектура §4): single-writer через mpsc-канал, читатели —
//! отдельные read-only соединения (WAL не блокируется писателем).
//!
//! Горячий путь: `ingest` вставляет сообщение с `INSERT OR IGNORE` по
//! UNIQUE(chat_id, message_id) и возвращает «новое ли» — это граница идемпотентности
//! для дедупликации апдейтов поллинга (§5.2).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::Utc;
use chrono_tz::Tz;
use rusqlite::{Connection, OpenFlags, params};
use rusqlite_migration::{M, Migrations, SchemaVersion};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

/// Схема v1 — дословно §4.2 архитектуры. Все таблицы заводятся сразу: профили,
/// напоминания и кэш поиска добавятся в M2/M3, но миграция остаётся v1 (аддитивность).
const DDL_V1: &str = r#"
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE users (
  user_id     INTEGER PRIMARY KEY,
  username    TEXT,
  first_name  TEXT NOT NULL DEFAULT '',
  last_seen_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE chats (
  chat_id   INTEGER PRIMARY KEY,
  kind      TEXT NOT NULL CHECK (kind IN ('private','group','supergroup','channel')),
  title     TEXT,
  updated_at INTEGER NOT NULL
);

CREATE TABLE chat_members (
  chat_id      INTEGER NOT NULL REFERENCES chats(chat_id),
  user_id      INTEGER NOT NULL REFERENCES users(user_id),
  display_name TEXT NOT NULL,
  msg_count    INTEGER NOT NULL DEFAULT 1,
  first_seen   INTEGER NOT NULL,
  last_seen    INTEGER NOT NULL,
  PRIMARY KEY (chat_id, user_id)
);

CREATE TABLE chat_topics (
  chat_id   INTEGER NOT NULL,
  topic_key TEXT NOT NULL,
  muted     INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (chat_id, topic_key)
);

CREATE TABLE messages (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  message_id  INTEGER NOT NULL,
  chat_id     INTEGER NOT NULL,
  topic_key   TEXT NOT NULL DEFAULT 'general',
  user_id     INTEGER,
  sender_name TEXT,
  text        TEXT,
  media_kind  TEXT,
  reply_to_message_id INTEGER,
  is_from_bot INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL,
  ingested_at INTEGER NOT NULL,
  UNIQUE (chat_id, message_id)
);
CREATE INDEX idx_messages_ctx ON messages (chat_id, topic_key, id);

CREATE TABLE profiles (
  chat_id      INTEGER NOT NULL,
  user_id      INTEGER NOT NULL,
  real_name    TEXT,
  facts        TEXT NOT NULL DEFAULT '',
  attitude     TEXT NOT NULL DEFAULT '',
  relationship INTEGER NOT NULL DEFAULT 50 CHECK (relationship BETWEEN 0 AND 100),
  updated_by   TEXT CHECK (updated_by IN ('reflex','batch','manual')),
  updated_at   INTEGER NOT NULL,
  PRIMARY KEY (chat_id, user_id)
);

CREATE TABLE dossier_state (
  chat_id            INTEGER PRIMARY KEY,
  last_processed_id  INTEGER NOT NULL DEFAULT 0,
  pending            INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE reminders (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  chat_id     INTEGER NOT NULL,
  topic_key   TEXT NOT NULL DEFAULT 'general',
  user_id     INTEGER NOT NULL,
  username    TEXT,
  fire_at     INTEGER NOT NULL,
  text        TEXT NOT NULL,
  created_at  INTEGER NOT NULL,
  attempts    INTEGER NOT NULL DEFAULT 0,
  sent_at     INTEGER,
  failed_reason TEXT
);
CREATE INDEX idx_reminders_due ON reminders (fire_at) WHERE sent_at IS NULL;

CREATE TABLE llm_calls (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  ts           INTEGER NOT NULL,
  day          INTEGER NOT NULL,
  role         TEXT NOT NULL,
  model        TEXT NOT NULL,
  key_idx      INTEGER NOT NULL DEFAULT 0,
  ok           INTEGER NOT NULL,
  http_status  INTEGER,
  finish_reason TEXT,
  prompt_tokens     INTEGER,
  completion_tokens INTEGER,
  reasoning_tokens  INTEGER,
  latency_ms   INTEGER,
  chat_id      INTEGER,
  error        TEXT
);
CREATE INDEX idx_llm_day ON llm_calls (day, role);

CREATE TABLE instructions (
  username TEXT PRIMARY KEY,
  text     TEXT NOT NULL
);

CREATE TABLE search_cache (
  query      TEXT PRIMARY KEY,
  hits_json  TEXT NOT NULL,
  source     TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
"#;

/// Максимум команд в одной транзакции писателя (§4.3: батчи до 20).
const WRITE_BATCH: usize = 20;
/// Пауза коалесинга из §4.3 в M1 сознательно не выдерживается (см. writer_loop);
/// константа осталась для тестов, ожидающих гарантированной отправки батча.
#[allow(dead_code)]
const WRITE_BATCH_PAUSE: Duration = Duration::from_millis(200);

/// Список миграций — единственное место, откуда берётся схема (и экспорт/импорт
/// сверяют версию именно с ним).
fn migrations() -> Migrations<'static> {
    Migrations::new(vec![M::up(DDL_V1)])
}

/// Версия схемы, которую ожидает этот бинарь: прогоняем весь список миграций
/// по in-memory базе — так нельзя соврать про реальную схему.
fn expected_schema_version() -> i64 {
    let m = migrations();
    let mut conn = match Connection::open_in_memory() {
        Ok(c) => c,
        Err(_) => return 0,
    };
    if m.to_latest(&mut conn).is_err() {
        return 0;
    }
    match m.current_version(&conn) {
        Ok(SchemaVersion::Inside(n)) => n.get() as i64,
        _ => 0,
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------- Замок базы ----------
//
// Одна база — один живой Сыч. Писатель при запуске пишет `<db>.lock` с PID и
// снимает его при выходе; `import_db` отказывается работать при живом замке
// (требование приёмки: импорт только на остановленном боте). PID проверяем
// через /proc — без внешних крейтов; дамп-файл после краша считается протухшим.

fn lock_path(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(".lock");
    PathBuf::from(s)
}

fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

fn lock_owner(db: &Path) -> Option<u32> {
    let raw = std::fs::read_to_string(lock_path(db)).ok()?;
    raw.trim().parse().ok()
}

/// Занять замок базы. Ошибка — если другой живой процесс уже держит её.
fn acquire_lock(db: &Path) -> Result<PathBuf> {
    let lock = lock_path(db);
    if let Some(pid) = lock_owner(db) {
        if pid_alive(pid) {
            if pid != std::process::id() {
                anyhow::bail!(
                    "база {} уже занята процессом {pid} — Сыч на одну базу запускают один раз",
                    db.display()
                );
            }
            // Наш собственный PID: предыдущий писатель ещё осушает очередь после
            // shutdown() в этом же процессе — подождём, пока он снимет замок.
            for _ in 0..100 {
                if !lock.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // Владелец мёртв (или завис навечно) — замок протух, перехватываем.
        let _ = std::fs::remove_file(&lock);
    }
    std::fs::write(&lock, format!("{}\n", std::process::id()))
        .with_context(|| format!("не записать замок {}", lock.display()))?;
    Ok(lock)
}

/// Сообщение на вход конвейера: всё, что мы извлекаем из teloxide `Message`.
#[derive(Debug, Clone)]
pub struct Ingested {
    pub message_id: i64,
    pub chat_id: i64,
    pub topic_key: String,
    pub user_id: Option<i64>,
    /// Без «@», в нижнем регистре (семантика колонки users.username).
    pub username: Option<String>,
    pub first_name: String,
    /// private|group|supergroup|channel
    pub chat_kind: String,
    pub chat_title: Option<String>,
    pub text: String,
    pub media_kind: Option<String>,
    pub reply_to_message_id: Option<i64>,
    /// msg.date (unix)
    pub created_at: i64,
    /// Команды «/...» не питают буфер «Архивариуса» (порт logic.js:309-312).
    pub is_command: bool,
}

/// Запись в llm_calls: каждый вызов LLM, включая фейльные попытки (§11).
#[derive(Debug, Clone)]
pub struct LlmCallLog {
    pub role: String,
    pub model: String,
    pub key_idx: i64,
    pub ok: bool,
    pub http_status: Option<i64>,
    pub finish_reason: Option<String>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub latency_ms: Option<i64>,
    pub chat_id: Option<i64>,
    pub error: Option<String>,
}

/// Ответ /mute: новое состояние мьюта топика.
#[derive(Debug, Clone)]
pub struct MuteToggle {
    pub chat_id: i64,
    pub topic_key: String,
}

/// Команды единственного писателя. Мутация БД — только через них.
/// Каждая команда получает «ack» — его отправляем строго ПОСЛЕ коммита, чтобы
/// дождавшийся видел уже записанное (иначе была бы гонка чтения с коммитом).
enum StoreCmd {
    /// Вставка сообщения; ответ — `true`, если строка новая (не дубликат апдейта).
    Ingest(Box<Ingested>, oneshot::Sender<bool>),
    /// Ответ бота в ленту (включается в историю как «Сыч: …»).
    AppendBotReply {
        chat_id: i64,
        topic_key: String,
        message_id: Option<i64>,
        text: String,
        ack: oneshot::Sender<()>,
    },
    ToggleMute(MuteToggle, oneshot::Sender<bool>),
    /// NOOP с ack: очередь писателя FIFO — ack означает, что все
    /// предыдущие fire-and-forget команды уже исполнены (тесты/гарантии).
    Flush(oneshot::Sender<()>),
    /// /reset: чистим ленту чата и обнуляем курсор/буфер «Архивариуса» (§4.2).
    ResetChat { chat_id: i64, ack: oneshot::Sender<()> },
    LogLlmCall(Box<LlmCallLog>),
    /// Кэш выдачи поиска (§7.2): переопределяет запись по тому же ключу.
    CacheSearch {
        query: String,
        hits_json: String,
        source: String,
        ts: i64,
    },
    /// Пачка профилей из LLM-контуров (§8): кламп по текущему значению происходит
    /// здесь, внутри транзакции — «проверить и записать» неразделимы. Вместе с
    /// профилями двигается курсор «Архивариуса» (курсор = Some((to_id, N))).
    ApplyPatches {
        chat_id: i64,
        who: &'static str,
        max_delta: i64,
        patches: Vec<(i64, ProfilePatch)>,
        cursor: Option<(i64, i64)>,
        ack: oneshot::Sender<()>,
    },
    /// Напоминание к созданию (§9.2): ответ — id строки, он же ключ тикера.
    AddReminder(Box<NewReminder>, oneshot::Sender<i64>),
    /// Неудачная попытка доставки: attempts+1; `fatal` (юзер заблокировал бота,
    /// бот не в чате) или переполнение попыток — метка failed_reason навсегда.
    ReminderFailed { id: i64, fatal: Option<String> },
    /// Успешная доставка — sent_at (строка перестаёт браться тикером).
    ReminderSent { id: i64 },
    /// Персональные инструкции из файла в БД (M3): полная замена набора, чтобы
    /// они попадали в экспорт; живой текст конвейер читает из файла (hot-reload).
    SyncInstructions(Vec<(String, String)>),
}

/// Напоминание к записи (§9.2).
#[derive(Debug, Clone)]
pub struct NewReminder {
    pub chat_id: i64,
    pub topic_key: String,
    pub user_id: i64,
    pub username: Option<String>,
    pub fire_at: i64,
    pub text: String,
}

/// Очередное напоминание из выборки тикера.
#[derive(Debug, Clone, PartialEq)]
pub struct ReminderRow {
    pub id: i64,
    pub chat_id: i64,
    pub topic_key: String,
    pub user_id: i64,
    pub username: Option<String>,
    pub fire_at: i64,
    pub text: String,
}

/// Счётчики «сыч стата» по роли за сутки (§8.3).
#[derive(Debug, Clone, PartialEq)]
pub struct RoleStats {
    pub role: String,
    pub ok: i64,
    pub fail: i64,
    pub tokens: i64,
    pub avg_latency_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DayStats {
    pub day: i64,
    pub by_role: Vec<RoleStats>,
    pub calls: i64,
    pub failed: i64,
    pub tokens: i64,
    pub avg_latency_ms: Option<i64>,
}

/// Патч досье из LLM-контуров (M2). Кламп-правила §6.4 применяются в коде,
/// а не «на доверии модели»: |Δrelationship| ≤ 20, итог 0..100, facts ≤ 4000 символов.
#[derive(Debug, Clone, Default)]
pub struct ProfilePatch {
    pub real_name: Option<String>,
    pub facts: Option<String>,
    pub attitude: Option<String>,
    pub relationship: Option<i64>,
}

impl ProfilePatch {
    /// Законы инерции: итог 0..100, дельта от предыдущего — не больше `max_delta`
    /// (рефлекс — ±20, `prompts.js:96-100`; батч «Архивариуса» — ±10, `prompts.js:143`).
    pub fn clamp(self, prev_relationship: i64, max_delta: i64) -> Self {
        let relationship = self.relationship.map(|r| {
            let r = r.clamp(0, 100);
            let delta = (r - prev_relationship).clamp(-max_delta, max_delta);
            (prev_relationship + delta).clamp(0, 100)
        });
        Self { relationship, ..self }
    }

    /// Потолок длины фактов из prompts.js:104.
    pub fn truncated_facts(facts: &str) -> String {
        facts.chars().take(4000).collect()
    }
}

/// Профиль участника (прочитанный `profiles`) — кормит блок ДОСЬЕ и A.8.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub user_id: i64,
    pub real_name: Option<String>,
    pub facts: String,
    pub attitude: String,
    pub relationship: i64,
}

/// Курсор «Архивариуса» на чат (`dossier_state`).
#[derive(Debug, Clone, Copy, Default)]
pub struct DossierState {
    pub last_processed_id: i64,
    pub pending: i64,
}

/// Один рядок батча для A.4: `[ID:x] Имя: текст` + автор для записи профиля.
#[derive(Debug, Clone)]
pub struct ArchiveRow {
    pub id: i64,
    pub user_id: Option<i64>,
    pub sender_name: String,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct ArchiveBatch {
    /// messages.id, до которого включительно разобрали (куда двигать курсор).
    pub to_id: i64,
    pub rows: Vec<ArchiveRow>,
}

const PROFILE_COLS: &str = "user_id, real_name, facts, attitude, relationship";

fn row_to_profile(r: &rusqlite::Row<'_>) -> rusqlite::Result<Profile> {
    Ok(Profile {
        user_id: r.get(0)?,
        real_name: r.get(1)?,
        facts: r.get(2)?,
        attitude: r.get(3)?,
        relationship: r.get(4)?,
    })
}

/// Клонируемая ручка на хранилище: отправка писателю + read-only соединение.
/// `Connection` не `Sync`, поэтому Mutex; держим его только внутри блокирующих
/// секций в `spawn_blocking` — readers с WAL никого не ждут (§4.3).
#[derive(Clone)]
pub struct Store {
    tx: Arc<tokio::sync::Mutex<Option<mpsc::UnboundedSender<StoreCmd>>>>,
    read: Arc<Mutex<Connection>>,
    tz: Tz,
    path: Arc<PathBuf>,
    writer: Arc<tokio::sync::Mutex<Option<std::thread::JoinHandle<()>>>>,
}

impl Store {
    /// Открывает БД: каталог, прагмы (§4.1), миграции, запуск писателя.
    pub async fn open(path: &Path, tz: Tz) -> Result<Store> {
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("не создать каталог БД {}", dir.display()))?;
        }
        let write_conn = Connection::open(path)
            .with_context(|| format!("не открыть БД {}", path.display()))?;
        let read_conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("не открыть read-only {}", path.display()))?;
        for conn in [&write_conn, &read_conn] {
            Self::apply_pragmas(conn)?;
        }

        let mut write_conn = write_conn;
        let migrations = migrations();
        migrations
            .to_latest(&mut write_conn)
            .context("миграции схемы не прошли")?;
        // Версию схемы дублируем в meta для логов (§4.1).
        let version = match migrations.current_version(&write_conn)? {
            SchemaVersion::Inside(n) => n.get(),
            SchemaVersion::Outside(_) | SchemaVersion::NoneSet => 0,
        };
        write_conn.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![version.to_string()],
        )?;
        tracing::info!("схема БД v{version} готова ({})", path.display());

        // Замок — прямо перед рождением писателя: с этого момента база занята.
        let lock = acquire_lock(path)?;
        let (tx, rx) = mpsc::unbounded_channel::<StoreCmd>();
        let writer = std::thread::spawn(move || writer_loop(rx, write_conn, tz, lock));

        Ok(Store {
            tx: Arc::new(tokio::sync::Mutex::new(Some(tx))),
            read: Arc::new(Mutex::new(read_conn)),
            tz,
            path: Arc::new(path.to_path_buf()),
            writer: Arc::new(tokio::sync::Mutex::new(Some(writer))),
        })
    }

    fn apply_pragmas(conn: &Connection) -> Result<()> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(())
    }

    /// Отправить команду писателю, дождаться ответа канала.
    async fn send<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(oneshot::Sender<R>) -> StoreCmd,
    {
        let (rs, rx) = oneshot::channel();
        {
            let guard = self.tx.lock().await;
            let tx = guard.as_ref().context("писатель БД уже остановлен")?;
            tx.send(f(rs)).context("канал писателя закрыт")?;
        }
        rx.await.context("писатель БД не ответил")
    }

    async fn fire(&self, cmd: StoreCmd) -> Result<()> {
        let guard = self.tx.lock().await;
        let tx = guard.as_ref().context("писатель БД уже остановлен")?;
        tx.send(cmd).context("канал писателя закрыт")?;
        Ok(())
    }

    /// Дедуп по UNIQUE(chat_id, message_id): false — такой update уже обрабатывали.
    pub async fn ingest(&self, ing: Ingested) -> Result<bool> {
        self.send(move |r| StoreCmd::Ingest(Box::new(ing), r)).await
    }

    pub async fn append_bot_reply(
        &self,
        chat_id: i64,
        topic_key: &str,
        message_id: Option<i64>,
        text: &str,
    ) -> Result<()> {
        let (ack, rx) = oneshot::channel();
        self.fire(StoreCmd::AppendBotReply {
            chat_id,
            topic_key: topic_key.to_string(),
            message_id,
            text: text.to_string(),
            ack,
        })
        .await?;
        rx.await.context("писатель БД не подтвердил запись")
    }

    pub async fn toggle_mute(&self, chat_id: i64, topic_key: &str) -> Result<bool> {
        self.send(move |r| {
            StoreCmd::ToggleMute(
                MuteToggle {
                    chat_id,
                    topic_key: topic_key.to_string(),
                },
                r,
            )
        })
        .await
    }

    pub async fn reset_chat(&self, chat_id: i64) -> Result<()> {
        let (ack, rx) = oneshot::channel();
        self.fire(StoreCmd::ResetChat { chat_id, ack }).await?;
        rx.await.context("писатель БД не подтвердил /reset")
    }

    /// Огонь-и-забыли: учёт LLM-вызова.
    pub fn log_llm_call(&self, log: LlmCallLog) {
        let tx = self.tx.clone();
        // Мок-канал в тестах может быть уже закрыт — не паникуем, только лог.
        tokio::spawn(async move {
            let guard = tx.lock().await;
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(StoreCmd::LogLlmCall(Box::new(log)));
            }
        });
    }

    pub async fn is_muted(&self, chat_id: i64, topic_key: &str) -> Result<bool> {
        let read = self.read.clone();
        let topic_key = topic_key.to_string();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            // Нет строчки — не замучен (query_row без row это Err, берём ok()).
            let muted: Option<i64> = read
                .query_row(
                    "SELECT muted FROM chat_topics WHERE chat_id = ?1 AND topic_key = ?2",
                    params![chat_id, topic_key],
                    |row| row.get(0),
                )
                .ok();
            Ok(muted.unwrap_or(0) != 0)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Лента чата за топик: последние `limit` сообщений, старые → новые.
    /// Пары («Имя:», текст) — формат истории для промпта («Имя: текст», карта §3.2).
    /// Последний топик, где юзер мелькал (для рефлекса: ленту читаем по topic_key).
    pub async fn last_topic_of_user(&self, chat_id: i64, user_id: i64) -> Result<Option<String>> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let t = read
                .query_row(
                    "SELECT topic_key FROM messages WHERE chat_id = ?1 AND user_id = ?2
                     ORDER BY id DESC LIMIT 1",
                    params![chat_id, user_id],
                    |r| r.get::<_, String>(0),
                )
                .ok();
            Ok(t)
        })
        .await
        .context("читатель БД panicked")?
    }

    pub async fn history(&self, chat_id: i64, topic_key: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let read = self.read.clone();
        let topic_key = topic_key.to_string();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut stmt = read.prepare(
                "SELECT sender_name, text FROM messages
                 WHERE chat_id = ?1 AND topic_key = ?2 AND text IS NOT NULL
                 ORDER BY id DESC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![chat_id, topic_key, limit as i64], |row| {
                let name: Option<String> = row.get(0)?;
                let text: String = row.get(1)?;
                Ok((name.unwrap_or_else(|| "Unknown".into()), text))
            })?;
            let mut out: Vec<(String, String)> = rows.collect::<rusqlite::Result<_>>()?;
            out.reverse();
            Ok(out)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Счётчики за сегодня (в SYCH_TZ) по ролям — источник «сыч стата» (§8.3).
    pub async fn stats_today(&self) -> Result<DayStats> {
        let read = self.read.clone();
        let day = self.today();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut stmt = read.prepare(
                "SELECT role,
                        COALESCE(SUM(ok), 0),
                        COALESCE(SUM(1 - ok), 0),
                        COALESCE(SUM(completion_tokens), 0),
                        AVG(latency_ms)
                 FROM llm_calls WHERE day = ?1 GROUP BY role ORDER BY role",
            )?;
            let by_role = stmt
                .query_map(params![day], |row| {
                    Ok(RoleStats {
                        role: row.get(0)?,
                        ok: row.get(1)?,
                        fail: row.get(2)?,
                        tokens: row.get(3)?,
                        avg_latency_ms: row.get::<_, Option<f64>>(4)?.map(|v| v as i64),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            let (calls, failed, tokens, avg): (i64, i64, i64, Option<f64>) = read.query_row(
                "SELECT COUNT(*), COALESCE(SUM(1 - ok), 0), COALESCE(SUM(completion_tokens), 0), AVG(latency_ms)
                 FROM llm_calls WHERE day = ?1",
                params![day],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            Ok(DayStats {
                day,
                by_role,
                calls,
                failed,
                tokens,
                avg_latency_ms: avg.map(|v| v as i64),
            })
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Для приёмки п.6: сверка количества сообщений до/после рестарта.
    pub async fn message_count(&self, chat_id: Option<i64>) -> Result<i64> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let n = match chat_id {
                Some(c) => read.query_row(
                    "SELECT COUNT(*) FROM messages WHERE chat_id = ?1",
                    params![c],
                    |r| r.get(0),
                ),
                None => read.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)),
            }?;
            Ok(n)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// YYYYMMDD в configured TZ (колонка llm_calls.day).
    pub fn today(&self) -> i64 {
        Utc::now()
            .with_timezone(&self.tz)
            .format("%Y%m%d")
            .to_string()
            .parse()
            .unwrap_or(0)
    }

    // ---------- Кэш поиска (§7.2) ----------

    /// Сырая строка кэша: (hits_json, source, created_at). TTL решает вызывающий —
    /// ему же нужен stale-if-error (24 ч) тем же чтением.
    pub async fn search_cache_row(&self, query: &str) -> Result<Option<(String, String, i64)>> {
        let read = self.read.clone();
        let query = query.to_string();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let row = read
                .query_row(
                    "SELECT hits_json, source, created_at FROM search_cache WHERE query = ?1",
                    params![query],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok();
            Ok(row)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Класть в кэш — fire-and-forget: провал кэша не должен тормозить ответ.
    pub async fn search_cache_put(&self, query: &str, hits_json: &str, source: &str, ts: i64) {
        let cmd = StoreCmd::CacheSearch {
            query: query.to_string(),
            hits_json: hits_json.to_string(),
            source: source.to_string(),
            ts,
        };
        let _ = self.fire(cmd).await;
    }

    /// Дождаться, пока писатель переварит всё отправленное до этого вызова
    /// (очередь FIFO). Нужен тестам и редким «гарантированно записать» местам.
    pub async fn flush(&self) -> Result<()> {
        self.send(StoreCmd::Flush).await
    }

    // ---------- «Архивариус» и профили (§8) ----------

    pub async fn dossier_state(&self, chat_id: i64) -> Result<DossierState> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let st = read.query_row(
                "SELECT last_processed_id, pending FROM dossier_state WHERE chat_id = ?1",
                params![chat_id],
                |r| Ok(DossierState {
                    last_processed_id: r.get(0)?,
                    pending: r.get(1)?,
                }),
            )?;
            Ok(st)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Чаты, у которых буфер «Архивариуса» переполнен (для sweep-прохода воркера).
    pub async fn dossier_ready_chats(&self, min_pending: i64) -> Result<Vec<i64>> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut stmt = read.prepare(
                "SELECT chat_id FROM dossier_state WHERE pending >= ?1 ORDER BY pending DESC",
            )?;
            let ids = stmt
                .query_map(params![min_pending], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()?;
            Ok(ids)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Очередь на разбор: сообщения чата после курсора (строгая граница `to_id` —
    /// что попали в батч, то и разобрано; новые приходящие — уже следующий батч).
    pub async fn archive_batch(&self, chat_id: i64, limit: usize) -> Result<ArchiveBatch> {
        let read = self.read.clone();
        let st = self.dossier_state(chat_id).await?;
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut stmt = read.prepare(
                "SELECT id, user_id, sender_name, text FROM messages
                 WHERE chat_id = ?1 AND id > ?2 AND user_id IS NOT NULL
                 ORDER BY id LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(params![chat_id, st.last_processed_id, limit as i64], |r| {
                    Ok(ArchiveRow {
                        id: r.get(0)?,
                        user_id: r.get(1)?,
                        sender_name: r.get(2)?,
                        text: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let to_id = rows.last().map(|r| r.id).unwrap_or(st.last_processed_id);
            Ok(ArchiveBatch { to_id, rows })
        })
        .await
        .context("читатель БД panicked")?
    }

    pub async fn profile(&self, chat_id: i64, user_id: i64) -> Result<Option<Profile>> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let p = read
                .query_row(
                    &format!("SELECT {PROFILE_COLS} FROM profiles WHERE chat_id = ?1 AND user_id = ?2"),
                    params![chat_id, user_id],
                    row_to_profile,
                )
                .ok();
            Ok(p)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Досье участников по id — knownInfo для A.4.
    pub async fn profiles_of(&self, chat_id: i64, user_ids: &[i64]) -> Result<Vec<Profile>> {
        let read = self.read.clone();
        let ids = user_ids.to_vec();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut out = Vec::new();
            for id in &ids {
                if let Ok(p) = read
                    .query_row(
                        &format!("SELECT {PROFILE_COLS} FROM profiles WHERE chat_id = ?1 AND user_id = ?2"),
                        params![chat_id, id],
                        row_to_profile,
                    )
                {
                    out.push(p);
                }
            }
            Ok(out)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Поиск цели для «расскажи про X» (порт storage.js:268-291): сначала точное
    /// совпадение username участника чата, затем real_name из досье (без регистра).
    /// Игла — без «@».
    pub async fn profile_by_handle(&self, chat_id: i64, needle: &str) -> Result<Option<Profile>> {
        let read = self.read.clone();
        let needle = needle.trim().trim_start_matches('@').to_lowercase();
        if needle.is_empty() {
            return Ok(None);
        }
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let by_username = read.query_row(
                "SELECT p.user_id, p.real_name, p.facts, p.attitude, p.relationship
                 FROM profiles p JOIN users u ON u.user_id = p.user_id
                 WHERE p.chat_id = ?1 AND lower(u.username) = ?2",
                params![chat_id, needle],
                row_to_profile,
            );
            if let Ok(p) = by_username {
                return Ok(Some(p));
            }
            let by_real_name = read.query_row(
                &format!(
                    "SELECT {PROFILE_COLS} FROM profiles
                     WHERE chat_id = ?1 AND real_name IS NOT NULL
                       AND lower(real_name) LIKE '%' || ?2 || '%' LIMIT 1"
                ),
                params![chat_id, needle],
                row_to_profile,
            );
            Ok(by_real_name.ok())
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Записать профили (и, если это батч, двигануть курсор) одной транзакцией.
    pub async fn apply_patches(
        &self,
        chat_id: i64,
        who: &'static str,
        max_delta: i64,
        patches: Vec<(i64, ProfilePatch)>,
        cursor: Option<(i64, i64)>,
    ) -> Result<()> {
        self.send(move |ack| StoreCmd::ApplyPatches {
            chat_id,
            who,
            max_delta,
            patches,
            cursor,
            ack,
        })
        .await
    }

    // ---------- Напоминания (§9.2) ----------

    /// Записать напоминание; ack — id строки (детерминированный для тестов).
    pub async fn add_reminder(&self, r: NewReminder) -> Result<i64> {
        self.send(move |ack| StoreCmd::AddReminder(Box::new(r), ack)).await
    }

    /// Что пора разносить: без sent/failed, срок наступил, по сроку, ≤limit.
    /// Просроченные (после рестарта) приходят здесь же первыми (§9.2).
    pub async fn due_reminders(&self, now: i64, limit: i64) -> Result<Vec<ReminderRow>> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut st = read.prepare_cached(
                "SELECT id, chat_id, topic_key, user_id, username, fire_at, text
                 FROM reminders
                 WHERE sent_at IS NULL AND failed_reason IS NULL AND fire_at <= ?1
                 ORDER BY fire_at LIMIT ?2",
            )?;
            let rows = st.query_map(params![now, limit], |r| {
                Ok(ReminderRow {
                    id: r.get(0)?,
                    chat_id: r.get(1)?,
                    topic_key: r.get(2)?,
                    user_id: r.get(3)?,
                    username: r.get(4)?,
                    fire_at: r.get(5)?,
                    text: r.get(6)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Доставка состоялась: sent_at.
    pub async fn reminder_sent(&self, id: i64) {
        let _ = self.fire(StoreCmd::ReminderSent { id }).await;
    }

    /// Доставка не удалась: attempts+1; `fatal` — метка сразу (блок юзера/нет чата).
    pub async fn reminder_failed(&self, id: i64, fatal: Option<String>) {
        let _ = self.fire(StoreCmd::ReminderFailed { id, fatal }).await;
    }

    // ---------- Разное (M3) ----------

    /// Отображаемые имена участников чата — пул для «кто из нас»
    /// (порт storage.js:164-170, где getRandomUser брал ключи chats.users).
    pub async fn chat_member_names(&self, chat_id: i64) -> Result<Vec<String>> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut st = read
                .prepare_cached("SELECT display_name FROM chat_members WHERE chat_id = ?1")?;
            let rows = st.query_map(params![chat_id], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Известен ли чат (для алерта «НОВЫЙ КОНТАКТ», порт logic.js:169).
    pub async fn has_chat(&self, chat_id: i64) -> Result<bool> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let n: i64 = read
                .query_row("SELECT COUNT(*) FROM chats WHERE chat_id = ?1", params![chat_id], |r| r.get(0))?;
            Ok(n > 0)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Инструкции из файла в таблицу (полная замена); fire-and-forget —
    /// источник истины остаётся файл, таблица нужна для экспорта.
    pub async fn sync_instructions(&self, list: Vec<(String, String)>) {
        let _ = self.fire(StoreCmd::SyncInstructions(list)).await;
    }

    /// Instructions из таблицы (отсортированы по username) — для приёмки дампа
    /// и диагностики «почему Сыч отвечает этому юзеру стихами».
    pub async fn all_instructions(&self) -> Result<Vec<(String, String)>> {
        let read = self.read.clone();
        tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            let mut st =
                read.prepare_cached("SELECT username, text FROM instructions ORDER BY username")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await
        .context("читатель БД panicked")?
    }

    /// Штатная остановка: закрываем канал, ждём, пока писатель досушит очередь (данные уже в WAL).
    pub async fn shutdown(&self) {
        self.tx.lock().await.take();
        if let Some(handle) = self.writer.lock().await.take() {
            let _ = tokio::task::spawn_blocking(move || handle.join()).await;
        }
        tracing::info!("писатель БД осушён, {} остановлен", self.path.display());
    }
}

/// Цикл единственного писателя: команда → транзакция; в очередь заглядываем сразу
/// и гасим пачку до 20 команд одним коммитом. Окно ожидания не заводим сознательно:
/// ответ ingest нужен конвейеру синхронно, а WAL-коммит и так миллисекундный (см.
/// docs/03-otkloneniya.md).
fn writer_loop(mut rx: mpsc::UnboundedReceiver<StoreCmd>, conn: Connection, tz: Tz, lock: PathBuf) {
    loop {
        let Some(first) = rx.blocking_recv() else { break };
        let mut batch = vec![first];
        while batch.len() < WRITE_BATCH {
            match rx.try_recv() {
                Ok(cmd) => batch.push(cmd),
                Err(_) => break,
            }
        }
        let tx = match conn.unchecked_transaction() {
            Ok(tx) => tx,
            Err(e) => {
                tracing::error!("писатель БД: не начать транзакцию: {e}");
                continue;
            }
        };
        let mut done: Vec<Done> = Vec::new();
        for cmd in batch {
            if let Err(e) = apply_cmd(&tx, cmd, tz, &mut done) {
                tracing::error!("писатель БД: команда не применена: {e}");
            }
        }
        if let Err(e) = tx.commit() {
            tracing::error!("писатель БД: коммит не прошёл: {e}");
            continue; // ack-и не рассылаем: вызвавшие увидят закрытый канал
        }
        for f in done.drain(..) {
            f();
        }
    }
    // Канал закрыт (Store::shutdown или падение последнего Handle): писатель
    // дописал всё, что успел принять, — снимаем замок владения базой.
    let _ = std::fs::remove_file(&lock);
}

/// Ответы-«ack» отложенные: высылаются только после успешного коммита.
type Done = Box<dyn FnOnce() + Send>;

fn apply_cmd(
    tx: &rusqlite::Transaction<'_>,
    cmd: StoreCmd,
    tz: Tz,
    done: &mut Vec<Done>,
) -> Result<()> {
    match cmd {
        StoreCmd::Ingest(ing, respond) => {
            let is_new = tx.execute(
                "INSERT OR IGNORE INTO messages
                 (message_id, chat_id, topic_key, user_id, sender_name, text, media_kind,
                  reply_to_message_id, is_from_bot, created_at, ingested_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10)",
                params![
                    ing.message_id,
                    ing.chat_id,
                    ing.topic_key,
                    ing.user_id,
                    ing.first_name,
                    opt_str(&ing.text),
                    ing.media_kind,
                    ing.reply_to_message_id,
                    ing.created_at,
                    now_unix(),
                ],
            )? > 0;

            // Чат и участники обновляются с каждого сообщения, даже дубликата
            // (title «обновляется с каждого сообщения», storage.js:124-141).
            tx.execute(
                "INSERT INTO chats (chat_id, kind, title, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(chat_id) DO UPDATE SET kind = excluded.kind,
                     title = excluded.title, updated_at = excluded.updated_at",
                params![ing.chat_id, ing.chat_kind, ing.chat_title, now_unix()],
            )?;
            if let Some(user_id) = ing.user_id {
                tx.execute(
                    "INSERT INTO users (user_id, username, first_name, last_seen_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(user_id) DO UPDATE SET username = excluded.username,
                         first_name = excluded.first_name, last_seen_at = excluded.last_seen_at",
                    params![user_id, ing.username, ing.first_name, now_unix()],
                )?;
                let display = match &ing.username {
                    Some(u) => format!("@{u}"),
                    None => ing.first_name.clone(),
                };
                tx.execute(
                    "INSERT INTO chat_members (chat_id, user_id, display_name, msg_count, first_seen, last_seen)
                     VALUES (?1, ?2, ?3, 1, ?4, ?4)
                     ON CONFLICT(chat_id, user_id) DO UPDATE SET
                         display_name = excluded.display_name,
                         msg_count = msg_count + 1,
                         last_seen = excluded.last_seen",
                    params![ing.chat_id, user_id, display, now_unix()],
                )?;
                // Курсор «Архивариуса»: pending растёт на каждое неприветственное
                // сообщение, кроме slash-команд (порт logic.js:309-312).
                if is_new && !ing.is_command {
                    tx.execute(
                        "INSERT INTO dossier_state (chat_id, last_processed_id, pending)
                         VALUES (?1, 0, 1)
                         ON CONFLICT(chat_id) DO UPDATE SET pending = pending + 1",
                        params![ing.chat_id],
                    )?;
                }
            }
            let is_new_for_ack = is_new;
            done.push(Box::new(move || {
                let _ = respond.send(is_new_for_ack);
            }));
        }
        StoreCmd::AppendBotReply {
            chat_id,
            topic_key,
            message_id,
            text,
            ack,
        } => {
            // Реальный id отправленного сообщения либо синтетический отрицательный
            // (если до Telegram не дошло — в историю Сыч тоже добавлял ответ).
            let mid = message_id.unwrap_or_else(|| -now_unix());
            tx.execute(
                "INSERT OR IGNORE INTO messages
                 (message_id, chat_id, topic_key, user_id, sender_name, text, media_kind,
                  reply_to_message_id, is_from_bot, created_at, ingested_at)
                 VALUES (?1, ?2, ?3, NULL, 'Сыч', ?4, NULL, NULL, 1, ?5, ?5)",
                params![mid, chat_id, topic_key, text, now_unix()],
            )?;
            done.push(Box::new(move || {
                let _ = ack.send(());
            }));
        }
        StoreCmd::ToggleMute(t, respond) => {
            tx.execute(
                "INSERT INTO chat_topics (chat_id, topic_key, muted) VALUES (?1, ?2, 1)
                 ON CONFLICT(chat_id, topic_key) DO UPDATE SET muted = 1 - muted",
                params![t.chat_id, t.topic_key],
            )?;
            let muted: i64 = tx.query_row(
                "SELECT muted FROM chat_topics WHERE chat_id = ?1 AND topic_key = ?2",
                params![t.chat_id, t.topic_key],
                |r| r.get(0),
            )?;
            done.push(Box::new(move || {
                let _ = respond.send(muted != 0);
            }));
        }
        StoreCmd::ResetChat { chat_id, ack } => {
            let n = tx.execute("DELETE FROM messages WHERE chat_id = ?1", params![chat_id])?;
            tx.execute(
                "INSERT INTO dossier_state (chat_id, last_processed_id, pending)
                 VALUES (?1, 0, 0)
                 ON CONFLICT(chat_id) DO UPDATE SET last_processed_id = 0, pending = 0",
                params![chat_id],
            )?;
            tracing::info!("/reset: чат {chat_id}, удалено сообщений: {n}");
            done.push(Box::new(move || {
                let _ = ack.send(());
            }));
        }
        // NOOP: ack уходит после обработки всей предшествующей очереди (FIFO).
        StoreCmd::Flush(ack) => {
            done.push(Box::new(move || {
                let _ = ack.send(());
            }));
        }
        StoreCmd::LogLlmCall(log) => {
            let now = Utc::now().with_timezone(&tz);
            let day: i64 = now.format("%Y%m%d").to_string().parse().unwrap_or(0);
            tx.execute(
                "INSERT INTO llm_calls
                 (ts, day, role, model, key_idx, ok, http_status, finish_reason,
                  prompt_tokens, completion_tokens, reasoning_tokens, latency_ms, chat_id, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    now_unix(),
                    day,
                    log.role,
                    log.model,
                    log.key_idx,
                    log.ok as i64,
                    log.http_status,
                    log.finish_reason,
                    log.prompt_tokens,
                    log.completion_tokens,
                    log.reasoning_tokens,
                    log.latency_ms,
                    log.chat_id,
                    log.error,
                ],
            )?;
        }
        StoreCmd::CacheSearch { query, hits_json, source, ts } => {
            tx.execute(
                "INSERT INTO search_cache (query, hits_json, source, created_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(query) DO UPDATE SET
                     hits_json = excluded.hits_json,
                     source = excluded.source,
                     created_at = excluded.created_at",
                params![query, hits_json, source, ts],
            )?;
        }
        StoreCmd::ApplyPatches {
            chat_id,
            who,
            max_delta,
            patches,
            cursor,
            ack,
        } => {
            for (user_id, patch) in patches {
                // Читаем текущий профиль в той же транзакции: дельта считается от
                // ровно того значения, под которое пишем (нет гонки batch/reflex).
                let cur: Option<(Option<String>, String, String, i64)> = tx
                    .query_row(
                        "SELECT real_name, facts, attitude, relationship
                         FROM profiles WHERE chat_id = ?1 AND user_id = ?2",
                        params![chat_id, user_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .ok();
                let prev_rel = cur.as_ref().map(|c| c.3).unwrap_or(50);
                let clamped = patch.clone().clamp(prev_rel, max_delta);
                let real_name = clamped.real_name.clone().or_else(|| cur.as_ref().and_then(|c| c.0.clone()));
                let facts = match &clamped.facts {
                    Some(f) if !f.trim().is_empty() => ProfilePatch::truncated_facts(f),
                    _ => cur.as_ref().map(|c| c.1.clone()).unwrap_or_default(),
                };
                let attitude = match &clamped.attitude {
                    Some(a) if !a.trim().is_empty() => a.clone(),
                    _ => cur.as_ref().map(|c| c.2.clone()).unwrap_or_default(),
                };
                let relationship = clamped.relationship.unwrap_or(prev_rel);
                tx.execute(
                    "INSERT INTO profiles
                     (chat_id, user_id, real_name, facts, attitude, relationship, updated_by, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(chat_id, user_id) DO UPDATE SET
                         real_name = excluded.real_name,
                         facts = excluded.facts,
                         attitude = excluded.attitude,
                         relationship = excluded.relationship,
                         updated_by = excluded.updated_by,
                         updated_at = excluded.updated_at",
                    params![
                        chat_id,
                        user_id,
                        real_name,
                        facts,
                        attitude,
                        relationship,
                        who,
                        now_unix(),
                    ],
                )?;
            }
            if let Some((to_id, consumed)) = cursor {
                // Курсор двигается только вместе с профилем (§8.1): сюда мы дошли,
                // значит патчи записаны — сообщение «разобрано».
                tx.execute(
                    "UPDATE dossier_state SET last_processed_id = ?2,
                     pending = MAX(pending - ?3, 0) WHERE chat_id = ?1",
                    params![chat_id, to_id, consumed],
                )?;
            }
            done.push(Box::new(move || {
                let _ = ack.send(());
            }));
        }
        StoreCmd::AddReminder(r, ack) => {
            tx.execute(
                "INSERT INTO reminders (chat_id, topic_key, user_id, username, fire_at, text, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![r.chat_id, r.topic_key, r.user_id, r.username, r.fire_at, r.text, now_unix()],
            )?;
            let id = tx.last_insert_rowid();
            done.push(Box::new(move || {
                let _ = ack.send(id);
            }));
        }
        StoreCmd::ReminderSent { id } => {
            tx.execute(
                "UPDATE reminders SET sent_at = ?2 WHERE id = ?1",
                params![id, now_unix()],
            )?;
        }
        StoreCmd::ReminderFailed { id, fatal } => {
            // Счётчик растёт всегда; фатальная причина (блок юзера, бот не в чате)
            // или десятая неудача — метка, после которой тикер строку не трогает.
            tx.execute(
                "UPDATE reminders
                 SET attempts = attempts + 1,
                     failed_reason = CASE
                         WHEN failed_reason IS NOT NULL THEN failed_reason
                         WHEN ?2 IS NOT NULL THEN ?2
                         WHEN attempts + 1 >= 10 THEN 'попытки исчерпаны (10)'
                         ELSE NULL
                     END
                 WHERE id = ?1 AND sent_at IS NULL",
                params![id, fatal],
            )?;
        }
        StoreCmd::SyncInstructions(list) => {
            tx.execute("DELETE FROM instructions", [])?;
            for (username, text) in list {
                tx.execute(
                    "INSERT INTO instructions (username, text) VALUES (?1, ?2)
                     ON CONFLICT(username) DO UPDATE SET text = excluded.text",
                    params![username, text],
                )?;
            }
        }
    }
    Ok(())
}

fn opt_str(s: &str) -> Option<&str> {
    if s.is_empty() { None } else { Some(s) }
}

// ---------- Экспорт/импорт всей базы в JSON ----------
//
// Расширение объёма M1 по требованию пользователя: резервные копии бота — один
// человекочитаемый JSON-файл. Экспорт — консистентный снимок (одна read-транзакция,
// WAL даёт её даже при работающем боте); импорт — одна write-транзакция
// «всё или ничего» и только на остановленном боте (замок `<db>.lock`, см. выше).

/// Идентификатор и версия формата дампа: при изменении формата растёт version,
/// импорт старых дампов тогда отказывается явно, а не портит базу.
const DUMP_FORMAT: &str = "sych-rs-db-export";
const DUMP_VERSION: u32 = 1;

/// Без этих таблиц дамп не может быть базой Сыча (полный список схемы v1).
const REQUIRED_TABLES: [&str; 12] = [
    "chat_members",
    "chat_topics",
    "chats",
    "dossier_state",
    "instructions",
    "llm_calls",
    "messages",
    "meta",
    "profiles",
    "reminders",
    "search_cache",
    "users",
];

#[derive(Debug, Serialize, Deserialize)]
struct TableDump {
    name: String,
    columns: Vec<String>,
    rows: Vec<Vec<serde_json::Value>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DbDump {
    format: String,
    version: u32,
    schema_version: i64,
    generated_at: String,
    /// Таблицы отсортированы по имени, колонки — в порядке определения: дамп
    /// детерминирован, и round-trip сравним побайтово (кроме generated_at).
    tables: Vec<TableDump>,
}

/// Итог экспорта/импорта: версия схемы и число строк по таблицам.
#[derive(Debug, Clone)]
pub struct DumpStats {
    pub schema_version: i64,
    pub tables: Vec<(String, usize)>,
}

impl DumpStats {
    pub fn total_rows(&self) -> usize {
        self.tables.iter().map(|(_, n)| n).sum()
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Все данные таблицы в алфавитном порядке. `sqlite_sequence` сохраняем
/// осознанно (счётчики AUTOINCREMENT не должны рассинхронизироваться), прочие
/// `sqlite_%` — внутреннее служебное, их в дампе быть не должно.
fn data_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table'
         AND (name NOT LIKE 'sqlite_%' OR name = 'sqlite_sequence')
         ORDER BY name",
    )?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", quote_ident(table)))?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if cols.is_empty() {
        anyhow::bail!("таблица {table} не найдена");
    }
    Ok(cols)
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

/// SQLite → JSON. BLOB (в схеме М1 их нет, но формат честный) — объект {"$blob": hex}.
fn value_to_json(vr: rusqlite::types::ValueRef<'_>) -> serde_json::Value {
    use rusqlite::types::ValueRef as VR;
    match vr {
        VR::Null => serde_json::Value::Null,
        VR::Integer(i) => serde_json::json!(i),
        VR::Real(f) => serde_json::json!(f),
        VR::Text(s) => serde_json::json!(String::from_utf8_lossy(s).into_owned()),
        VR::Blob(b) => serde_json::json!({"$blob": hex_encode(b)}),
    }
}

/// JSON → SQLite: обратное к value_to_json превращение.
fn json_to_sql(v: &serde_json::Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as SV;
    match v {
        serde_json::Value::Null => SV::Null,
        serde_json::Value::Bool(b) => SV::Integer(*b as i64),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => SV::Integer(i),
            None => SV::Real(n.as_f64().unwrap_or(0.0)),
        },
        serde_json::Value::String(s) => SV::Text(s.clone()),
        // Объект с валидным $blob — это BLOB из дампа; любой другой объект —
        // обычное JSON-содержимое TEXT-колонки, пишем как текст.
        serde_json::Value::Object(o)
            if o.len() == 1
                && o.get("$blob").and_then(|b| b.as_str()).and_then(hex_decode).is_some() =>
        {
            SV::Blob(hex_decode(o["$blob"].as_str().unwrap()).unwrap())
        }
        other => SV::Text(other.to_string()),
    }
}

/// Снимок всей базы в один JSON-файл. Работает и при запущенном боте:
/// чтение идёт в одной read-транзакции, WAL даёт ей консистентный снапшот.
pub fn export_db(db: &Path, out: &Path) -> Result<DumpStats> {
    if !db.exists() {
        anyhow::bail!(
            "база {} не существует — проверь SYCH_DB_PATH или --db",
            db.display()
        );
    }
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("не открыть {} для чтения", db.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let schema_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;

    conn.execute_batch("BEGIN;")?;
    let dump = (|| -> Result<DbDump> {
        let mut tables = Vec::new();
        for name in data_tables(&conn)? {
            let columns = table_columns(&conn, &name)?;
            let select = format!(
                "SELECT {} FROM {}",
                columns
                    .iter()
                    .map(|c| quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", "),
                quote_ident(&name)
            );
            let mut stmt = conn.prepare(&select)?;
            let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
            let mut q = stmt.query([])?;
            while let Some(row) = q.next()? {
                let mut vals = Vec::with_capacity(columns.len());
                for i in 0..columns.len() {
                    vals.push(value_to_json(row.get_ref(i)?));
                }
                rows.push(vals);
            }
            tables.push(TableDump { name, columns, rows });
        }
        Ok(DbDump {
            format: DUMP_FORMAT.to_string(),
            version: DUMP_VERSION,
            schema_version,
            generated_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            tables,
        })
    })();
    let dump = match dump {
        Ok(d) => {
            conn.execute_batch("COMMIT;")?;
            d
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            return Err(e);
        }
    };

    if let Some(dir) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("не создать каталог {}", dir.display()))?;
    }
    let file = std::fs::File::create(out)
        .with_context(|| format!("не создать файл дампа {}", out.display()))?;
    serde_json::to_writer_pretty(&file, &dump).context("не сериализовать дамп в JSON")?;

    Ok(DumpStats {
        schema_version,
        tables: dump.tables.iter().map(|t| (t.name.clone(), t.rows.len())).collect(),
    })
}

/// Восстановление базы из дампа: валидация формата/версии/таблиц, затем одна
/// транзакция (сначала полное очищение, потом вставки) — «всё или ничего».
/// Требуется остановленный бот: живой замок `<db>.lock` — понятная ошибка.
/// Если базы ещё нет, она создаётся с текущей схемой (сценарий новой машины).
pub fn import_db(db: &Path, dump_path: &Path) -> Result<DumpStats> {
    // 1. Бот должен быть остановлен.
    if let Some(pid) = lock_owner(db) {
        if pid_alive(pid) {
            anyhow::bail!(
                "Сыч работает (pid {pid}) — останови бота перед импортом, база должна быть свободна"
            );
        }
        let _ = std::fs::remove_file(lock_path(db)); // протухший замок после краша
    }

    // 2. Дамп: формат, версия схемы, обязательные таблицы.
    let raw = std::fs::read_to_string(dump_path)
        .with_context(|| format!("не прочитать дамп {}", dump_path.display()))?;
    let dump: DbDump = serde_json::from_str(&raw)
        .context("дамп не разобран: это не JSON в формате экспорта Сыча")?;
    if dump.format != DUMP_FORMAT || dump.version != DUMP_VERSION {
        anyhow::bail!(
            "дамп в формате {:?} v{}, этот бинарь понимает {DUMP_FORMAT} v{DUMP_VERSION}",
            dump.format,
            dump.version
        );
    }
    let want = expected_schema_version();
    if dump.schema_version != want {
        anyhow::bail!(
            "дамп со схемой v{}, этот Сыч ждёт v{want} — нужен бинарь своей версии или миграция",
            dump.schema_version
        );
    }
    let have: Vec<&str> = dump.tables.iter().map(|t| t.name.as_str()).collect();
    for t in REQUIRED_TABLES {
        if !have.contains(&t) {
            anyhow::bail!("в дампе нет обязательной таблицы {t} — это не база Сыча");
        }
    }

    // 3. Живая база: создать при отсутствии (миграции), иначе открыть.
    let fresh = !db.exists();
    if let Some(dir) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("не создать каталог {}", dir.display()))?;
    }
    let mut conn = Connection::open(db)
        .with_context(|| format!("не открыть БД {}", db.display()))?;
    Store::apply_pragmas(&conn)?;
    if fresh {
        migrations()
            .to_latest(&mut conn)
            .context("не создать схему базы при импорте")?;
        tracing::info!("база {} создана под импорт", db.display());
    }
    // Внешние ключи гасим на это соединение: дамп применяется целиком, порядок
    // вставки алфавитный и порядок вставки об FK думать не должен.
    conn.pragma_update(None, "foreign_keys", "OFF")?;

    // Колонки каждой таблицы дампа должны совпадать с живой схемой.
    for td in &dump.tables {
        let cols = table_columns(&conn, &td.name)
            .with_context(|| format!("в базе нет таблицы {} из дампа", td.name))?;
        if cols != td.columns {
            anyhow::bail!(
                "таблица {} в базе и в дампе имеет разные наборы колонок: база {cols:?}, дамп {:?}",
                td.name,
                td.columns
            );
        }
    }

    // 4. «Всё или ничего»: BEGIN IMMEDIATE ловит и живого писателя (BUSY).
    let tx = conn
        .transaction()
        .context("не начать транзакцию импорта: база занята (Сыч работает?)")?;
    // sqlite_sequence чищим и заполняем ПОСЛЕДНИМ: вставки в таблицы с
    // AUTOINCREMENT сами диригируют этой таблицей по ходу импорта.
    for name in data_tables(&tx)? {
        if name == "sqlite_sequence" {
            continue;
        }
        tx.execute(&format!("DELETE FROM {}", quote_ident(&name)), [])?;
    }
    let mut stats = Vec::with_capacity(dump.tables.len());
    for td in &dump.tables {
        if td.name == "sqlite_sequence" {
            // Вставки выше уже накрутили свои счётчики — поверх пишем честные
            // значения из дампа: сначала чистим, потом кладём строки файла.
            tx.execute("DELETE FROM sqlite_sequence", [])?;
        }
        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            quote_ident(&td.name),
            td.columns
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", "),
            (1..=td.columns.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        let mut stmt = tx.prepare(&sql)?;
        for row in &td.rows {
            if row.len() != td.columns.len() {
                anyhow::bail!(
                    "строка таблицы {} в дампе содержит {} значений, ожидалось {}",
                    td.name,
                    row.len(),
                    td.columns.len()
                );
            }
            let vals: Vec<rusqlite::types::Value> = row.iter().map(json_to_sql).collect();
            stmt.execute(rusqlite::params_from_iter(vals))?;
        }
        stats.push((td.name.clone(), td.rows.len()));
    }
    tx.commit()
        .context("транзакция импорта отменена — база не изменена")?;

    Ok(DumpStats {
        schema_version: dump.schema_version,
        tables: stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Временная БД с уникальным именем; удаляется в конце теста.
    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sych-test-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("sych.db")
    }

    fn ingested(chat: i64, mid: i64, text: &str) -> Ingested {
        Ingested {
            message_id: mid,
            chat_id: chat,
            topic_key: "general".into(),
            user_id: Some(42),
            username: Some("vasya".into()),
            first_name: "Васян".into(),
            chat_kind: "group".into(),
            chat_title: Some("Тест".into()),
            text: text.into(),
            media_kind: None,
            reply_to_message_id: None,
            created_at: now_unix(),
            is_command: false,
        }
    }

    #[tokio::test]
    async fn ingest_dedups_and_tracks() {
        let path = temp_db("dedup");
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        assert!(store.ingest(ingested(1, 100, "привет")).await.unwrap());
        // Повторный update того же сообщения — не новое.
        assert!(!store.ingest(ingested(1, 100, "привет")).await.unwrap());
        assert_eq!(store.message_count(Some(1)).await.unwrap(), 1);
        store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn mute_toggle_and_history_order() {
        let path = temp_db("mute");
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        assert!(!store.is_muted(7, "general").await.unwrap());
        assert!(store.toggle_mute(7, "general").await.unwrap());
        assert!(store.is_muted(7, "general").await.unwrap());
        assert!(!store.toggle_mute(7, "general").await.unwrap());

        for i in 1..=3 {
            store.ingest(ingested(7, i, &format!("реплика {i}"))).await.unwrap();
        }
        store.append_bot_reply(7, "general", Some(999), "ответ сыча").await.unwrap();
        let h = store.history(7, "general", 30).await.unwrap();
        assert_eq!(h.len(), 4);
        assert_eq!(h[0].1, "реплика 1");
        assert_eq!(h[3], ("Сыч".to_string(), "ответ сыча".to_string()));
        store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn history_survives_restart() {
        // Приёмка M1 п.6: после перезапуска соединения счётчик и лента не меняются.
        let path = temp_db("restart");
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        for i in 1..=3 {
            store.ingest(ingested(3, i, &format!("m{i}"))).await.unwrap();
        }
        let before = store.message_count(None).await.unwrap();
        store.shutdown().await;

        let store2 = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        assert_eq!(store2.message_count(None).await.unwrap(), before);
        let h = store2.history(3, "general", 30).await.unwrap();
        assert_eq!(h.len(), 3);
        assert_eq!(h[2].1, "m3");
        store2.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn reset_clears_chat_and_dossier_pending() {
        let path = temp_db("reset");
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        store.ingest(ingested(5, 1, "раз")).await.unwrap();
        store.ingest(ingested(5, 2, "два")).await.unwrap();
        store.ingest(ingested(6, 1, "чужой чат")).await.unwrap();
        store.reset_chat(5).await.unwrap();
        assert_eq!(store.message_count(Some(5)).await.unwrap(), 0);
        assert_eq!(store.message_count(Some(6)).await.unwrap(), 1);
        let read = store.read.clone();
        let pending: i64 = tokio::task::spawn_blocking(move || {
            let read = read.lock().unwrap();
            read.query_row(
                "SELECT pending FROM dossier_state WHERE chat_id = 5",
                [],
                |r| r.get(0),
            )
            .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(pending, 0);
        store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[tokio::test]
    async fn llm_calls_feed_day_stats() {
        let path = temp_db("stats");
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        let mk = |role: &str, ok: bool| LlmCallLog {
            role: role.into(),
            model: "qwen3.8-flash-next".into(),
            key_idx: 0,
            ok,
            http_status: if ok { Some(200) } else { Some(429) },
            finish_reason: Some("stop".into()),
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            reasoning_tokens: Some(0),
            latency_ms: Some(123),
            chat_id: Some(1),
            error: None,
        };
        store.log_llm_call(mk("answer", true));
        store.log_llm_call(mk("answer", false));
        store.log_llm_call(mk("should_answer", true));
        // Даем писателю отработать батч.
        tokio::time::sleep(WRITE_BATCH_PAUSE * 3).await;
        let s = store.stats_today().await.unwrap();
        assert_eq!(s.calls, 3);
        assert_eq!(s.failed, 1);
        let answer = s.by_role.iter().find(|r| r.role == "answer").unwrap();
        assert_eq!((answer.ok, answer.fail, answer.tokens), (1, 1, 10));
        store.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn clamp_rules_per_section_6_4() {
        // Рефлекс: дельта ±20, батч: ±10 (§8.2/prompts.js); итог всегда 0..100.
        let p = ProfilePatch {
            relationship: Some(120),
            ..Default::default()
        };
        assert_eq!(p.clamp(50, 20).relationship, Some(70));
        let p = ProfilePatch {
            relationship: Some(120),
            ..Default::default()
        };
        assert_eq!(p.clamp(50, 10).relationship, Some(60));
        let p = ProfilePatch {
            relationship: Some(-80),
            ..Default::default()
        };
        assert_eq!(p.clamp(10, 20).relationship, Some(0));
        let p = ProfilePatch {
            relationship: Some(75),
            ..Default::default()
        };
        assert_eq!(p.clamp(50, 20).relationship, Some(70));
        // facts короче 4000 — без изменений, длиннее — усечение по символам.
        let long = "ф".repeat(5000);
        assert_eq!(ProfilePatch::truncated_facts(&long).chars().count(), 4000);
    }

    // ---------- Экспорт/импорт (расширение M1) ----------

    /// Живая база с содержимым для тестов дампов: лента, мут, ответ бота, llm_calls.
    async fn seeded_db(name: &str) -> PathBuf {
        let path = temp_db(name);
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        for i in 1..=3 {
            store.ingest(ingested(7, i, &format!("строка {i}"))).await.unwrap();
        }
        store.toggle_mute(7, "general").await.unwrap();
        store.log_llm_call(LlmCallLog {
            role: "answer".into(),
            model: "m".into(),
            key_idx: 0,
            ok: true,
            http_status: None,
            finish_reason: None,
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            reasoning_tokens: None,
            latency_ms: Some(120),
            chat_id: Some(7),
            error: None,
        });
        // M3: напоминание и спец-инструкция — тоже должны пережить дамп.
        store
            .add_reminder(NewReminder {
                chat_id: 7,
                topic_key: "42".into(),
                user_id: 42,
                username: Some("@vasya".into()),
                fire_at: 1_800_000_000,
                text: "полить кот".into(),
            })
            .await
            .unwrap();
        store.sync_instructions(vec![("vasya".into(), "Отвечай стихами.".into())]).await;
        // FIFO-писатель + ack этой команды гарантирует, что llm_calls уже в базе.
        store
            .append_bot_reply(7, "general", Some(55), "ответ для дампа")
            .await
            .unwrap();
        store.shutdown().await;
        path
    }

    /// Дамп без generated_at — для побайтового сравнения (метка времени различается).
    fn dump_body(path: &Path) -> String {
        let raw = std::fs::read_to_string(path).unwrap();
        let mut d: DbDump = serde_json::from_str(&raw).unwrap();
        d.generated_at = String::new();
        serde_json::to_string(&d).unwrap()
    }

    #[tokio::test]
    async fn export_import_round_trip() {
        let a = seeded_db("dump-a").await;
        let dir = a.parent().unwrap();
        let d1 = dir.join("d1.json");
        let st1 = export_db(&a, &d1).unwrap();
        assert_eq!(st1.schema_version, expected_schema_version());
        assert!(st1.total_rows() >= 13, "лента + чат/мут/курсор + llm_calls + meta");

        // Целевой базы нет — импорт сам создаёт файл со схемой (новый сервер).
        let b = dir.join("restored.db");
        let st2 = import_db(&b, &d1).unwrap();
        assert_eq!(st1.tables, st2.tables, "набор таблиц и строк не изменился");

        // Второй экспорт (уже восстановленной базы) побайтово равен первому.
        let d2 = dir.join("d2.json");
        export_db(&b, &d2).unwrap();
        assert_eq!(dump_body(&d1), dump_body(&d2), "round-trip обязан быть без потерь");

        // Содержимое живо и через обычный Store.
        let store = Store::open(&b, chrono_tz::Europe::Moscow).await.unwrap();
        assert_eq!(store.message_count(Some(7)).await.unwrap(), 4);
        assert!(store.is_muted(7, "general").await.unwrap());
        let stats = store.stats_today().await.unwrap();
        assert!(stats.by_role.iter().any(|r| r.role == "answer" && r.ok == 1));
        store.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }

    /// M2: схемы досье/поиска (profiles, dossier_state, search_cache) переживают
    /// экспорт/импорт без потерь — приёмочное требование вехи M2.
    #[tokio::test]
    async fn export_import_round_trip_with_dossier_and_cache() {
        let path = temp_db("dump-m2");
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        for i in 1..=3 {
            store.ingest(ingested(7, i, &format!("реплика {i}"))).await.unwrap();
        }
        store
            .apply_patches(
                7,
                "batch",
                10,
                vec![(
                    42,
                    ProfilePatch {
                        real_name: Some("Лёха".into()),
                        facts: Some("Работает в IT. Любит Rust.".into()),
                        attitude: Some("свой".into()),
                        // 50 + 7 = 57: в пределах батч-клампа ±10 — проходит как есть.
                        relationship: Some(57),
                    },
                )],
                Some((3, 3)),
            )
            .await
            .unwrap();
        store
            .search_cache_put(
                "курс доллара",
                r#"[{"title":"ЦБ","url":"https://cbr.ru","snippet":"курсы"}]"#,
                "ddg",
                1_700_000_000,
            )
            .await;
        // M3: напоминание и спец-инструкция — тоже должны пережить дамп.
        store
            .add_reminder(NewReminder {
                chat_id: 7,
                topic_key: "42".into(),
                user_id: 42,
                username: Some("@vasya".into()),
                fire_at: 1_800_000_000,
                text: "полить кот".into(),
            })
            .await
            .unwrap();
        store
            .sync_instructions(vec![("vasya".into(), "Отвечай стихами.".into())])
            .await;
        // ack этой записи — синхронизация с писателем перед дампом.
        store.append_bot_reply(7, "general", Some(9), "тук").await.unwrap();

        let dir = path.parent().unwrap();
        let d1 = dir.join("m2.json");
        export_db(&path, &d1).unwrap();
        let b = dir.join("m2-restored.db");
        import_db(&b, &d1).unwrap();
        let d2 = dir.join("m2b.json");
        export_db(&b, &d2).unwrap();
        assert_eq!(dump_body(&d1), dump_body(&d2), "round-trip M2-таблиц без потерь");

        let restored = Store::open(&b, chrono_tz::Europe::Moscow).await.unwrap();
        let p = restored.profile(7, 42).await.unwrap().expect("досье после импорта");
        assert_eq!(p.real_name.as_deref(), Some("Лёха"));
        assert_eq!(p.relationship, 57);
        assert_eq!(p.facts, "Работает в IT. Любит Rust.");
        let st = restored.dossier_state(7).await.unwrap();
        assert_eq!((st.last_processed_id, st.pending), (3, 0), "курсор тоже в дампе");
        let cached = restored.search_cache_row("курс доллара").await.unwrap().expect("кэш в дампе");
        assert_eq!(cached.1, "ddg");
        assert!(cached.0.contains("cbr.ru"));
        // M3: напоминание (с топиком и адресатом) и инструкция доехали до новой базы.
        let due = restored.due_reminders(2_000_000_000, 10).await.unwrap();
        assert_eq!(due.len(), 1, "напоминание в дампе");
        assert_eq!((due[0].chat_id, due[0].topic_key.as_str(), due[0].text.as_str()), (7, "42", "полить кот"));
        assert_eq!(due[0].username.as_deref(), Some("@vasya"));
        assert_eq!(
            restored.all_instructions().await.unwrap(),
            vec![("vasya".to_string(), "Отвечай стихами.".to_string())],
            "инструкции в дампе"
        );
        restored.shutdown().await;
        store.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn import_rejects_broken_json() {
        let a = seeded_db("dump-broken").await;
        let dir = a.parent().unwrap();
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "{ это не json, извините").unwrap();
        let err = import_db(&dir.join("c.db"), &bad).unwrap_err().to_string();
        assert!(err.contains("не разобран"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn import_rejects_foreign_schema_version() {
        let a = seeded_db("dump-ver").await;
        let dir = a.parent().unwrap();
        let d = dir.join("d.json");
        export_db(&a, &d).unwrap();
        let mut dump: DbDump =
            serde_json::from_str(&std::fs::read_to_string(&d).unwrap()).unwrap();
        dump.schema_version = 42;
        std::fs::write(&d, serde_json::to_vec(&dump).unwrap()).unwrap();
        let err = import_db(&dir.join("c.db"), &d).unwrap_err().to_string();
        assert!(err.contains("v42"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn import_rejects_dump_without_required_tables() {
        let a = seeded_db("dump-notab").await;
        let dir = a.parent().unwrap();
        let d = dir.join("d.json");
        export_db(&a, &d).unwrap();
        let mut dump: DbDump =
            serde_json::from_str(&std::fs::read_to_string(&d).unwrap()).unwrap();
        dump.tables.retain(|t| t.name != "messages");
        std::fs::write(&d, serde_json::to_vec(&dump).unwrap()).unwrap();
        let err = import_db(&dir.join("c.db"), &d).unwrap_err().to_string();
        assert!(err.contains("messages"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn import_refuses_while_store_is_open() {
        let path = temp_db("dump-busy");
        let store = Store::open(&path, chrono_tz::Europe::Moscow).await.unwrap();
        let d = path.parent().unwrap().join("d.json");
        // Экспорт при работающем боте — можно (консистентный снимок через WAL).
        export_db(&path, &d).unwrap();
        // Импорт — нельзя: замок занят живым процессом.
        let err = import_db(&path, &d).unwrap_err().to_string();
        assert!(err.contains("останови"), "{err}");
        store.shutdown().await;
        // Бот остановлен — импорт проходит.
        import_db(&path, &d).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
