# Архитектура sych-rs — Rust-версия бота «Сыч»

- Дата: 2026-12-18.
- Основано: [Карта знаний Сыча](sych-knowledge-map.md) (далее «карта», ссылки вида §N.x), исходники Node.js (`/tmp/opencode/sych-bot`, ссылки вида `logic.js:NNN`), [Протокол проверки API](01-probe-api.md) (далее «протокол», ссылки вида «протокол §N»).
- Все сетевые проверки, на которые ссылается документ, прогнаны живым `curl`/`cargo` 2026-12-18 с этой машины; сырые фрагменты — Приложение В. Секреты нигде не фиксируются.

---

## 1. Цель и границы MVP

**Цель:** рабочий Rust-бот, сохраняющий поведение Сыча (персона, мимикрия, досье, репутация, триггеры), поверх другой LLM-инфраструктуры (LiteLLM / `qwen3.8-flash-next` вместо Gemini) и без Google Search grounding. Обоснование переносимого/заменяемого — карта §11.1–11.3.

**Ядро MVP — «диалог + накопление статистики»:**

1. Диалог в группах и личке: ответы при обращении (regex «сыч|sych» с границами слова или реплай боту) и вероятностное вмешательство 1% + YES/NO-гейт (карта §1.3, `logic.js:460-471`).
2. Накопление: все сообщения в SQLite (`messages`), досье-контуры (карта §4.2), учёт каждого LLM-вызова (`llm_calls`), отчёт «сыч стата» из БД.
3. Переносимые команды (карта §1.2, Приложение Б): `/start` `/help` `/version` `/mute` `/reset` `/restart` (админ).
4. Переносимые текстовые триггеры: «сыч стата/статистика», «Сыч напомни…», «Сыч расскажи про X / кто такой X / мнение о X / поясни за X», «Сыч кинь монетку», «Сыч число|рандом N-M», «Сыч кто из нас…» / «сыч кто», «Сыч кто я?» (через досье), реакции-эмодзи 7%, in-character ошибки 5×3 (карта §1.1, `logic.js:12-63`).
5. Медиа в диалоге: фото/статичные стикеры → base64 `image_url` (проверено, протокол §1c), видео ≤20 МБ → нестандартный `video_url` LiteLLM (проверено, протокол §1e) с повышенной ставкой токенов.
6. Поиск через DuckDuckGo вместо googleSearch-grounding (карта §6, §11.2).
7. Охранное поведение: фильтр старых сообщений 2 мин (`index.js:70-72`), «верный оруженосец»/Хатико (`index.js:77-122`), алерты админу, пересылка чужих ЛС — в M3 (карта §1.3, §7).

**Чего НЕТ в MVP (осознанно):**

- **Войсы/аудио (M4).** У Сыча транскрибируются *все* войсы в чате (`logic.js:241-290`). Rust-эндпоинт LiteLLM audio не проверялся и не заявлен; локальный `whisper-rs` на хосте workstation — единственный реалистичный путь, но GPU занят генерацией Cat-O-Gen, CPU-инференс — отдельная история с весами и latency. В MVP на войс бот отвечает **вежливой заглушкой in-character** (один фиксированный набор фраз, типа «Голосом не умею, напиши текстом — я ленивая сова») вместо молчания: молчание выглядит как поломка, заглушка честно сообщает границу и сохраняет характер (карта §1.1 — весь UX Сыча держится на «живости»). Транскрипт в чат (формат «📝 Суть / 🎤 Текст») вернётся в M4.
- Voice-пути, `setMessageReaction` на premium-эмодзи, кастомные emoji-реакции.
- Webhook-режим, docker, CI — не в MVP (у Сыча тоже нет, карта §7).
- Ротация «кругов» Flash/Lite — концепции больше нет (один провайдер), заменена backoff-ретраями (карта §11.2).

**Критерий MVP в целом:** бот ведёт себя как Сыч в текстовом диалоге, статистика копится и видна командой, переживает рестарт без потери истории и напоминаний (у Сыча история в RAM — рестарт обнулял всё, карта §3.2; здесь это фикс, а не регресс).

---

## 2. Стек

### 2.1 teloxide vs poise — выбор: **teloxide 0.17**

| Критерий | teloxide 0.17.0 | poise 0.7.1 |
|---|---|---|
| Модель диспетчеризации | `Router` + фильтры, команды — как один из фильтров | макросы `#[command]` + авто-регистрация slash-команд |
| Соответствие поведению Сыча | ✅ основной трафик — **произвольный текст** с regex-триггером и реплаями (карта §1.2, `config.js:30`, `logic.js:118-122`); диспетчер фреймворка всё равно обходится до разбора | ❌ рассчитан на «сообщение = команда», которой нет в тексте |
| Кастомные гейты до диспатча | ✅ дедупликация, фильтр 2 мин, мьюты по топикам, security — наш конвейер первым | частично — приходится обходить |
| Зрелость | активные релизы 0.15→0.17; `set_message_reaction` в payloads (проверено по `teloxide-core/src/payloads/set_message_reaction.rs` v0.15.0-v0.17.x); `Bot::with_client` для кастомного `reqwest::Client` (проверено по `teloxide-core/src/bot.rs:90` v0.15.0) — это канал для пининга IPv4 | заморожен 01.2024–04.2026 (crates.io: 0.6.1 → 0.6.2), возрождён недавно — тонкий след продакшена |
| Зависимость | — | poise сам построен поверх teloxide → выбор teloxide ничего не теряет |

**Вывод:** teloxide 0.17, `default-features = false, features = ["macros", "rustls"]`. Slash-команд всего шесть, и почти все с нестандартным гейтом (`/restart` — только админ `logic.js:362-368`, `/mute` — состояние топика `logic.js:352-355`); `ChatCommand`-derive teloxide закрывает их без слоя poise, а текстовые триггеры в любом случае парсит наш `pipeline`.

### 2.2 Таблица зависимостей (верифицировано сборкой 2026-12-18, п. 2.3)

| Крейт | Версия | Роль в проекте | Почему (ссылка) |
|---|---|---|---|
| teloxide | 0.17.0, фичи `macros`,`rustls`, без default | Bot API: polling, sendMessage, реакции, getFile | п. 2.1; `set_message_reaction` для 7%-реакций (карта §3.1[21]) |
| tokio | 1.54 | runtime, интервалы, mpsc, сигналы | единый асинк-стек teloxide; тикер 60 с, heartbeat, write-queue (карта §9) |
| reqwest | **0.12.28** (не 0.13!), `rustls-tls` | LLM HTTP, скачивание медиа, DDG/Wikipedia | `ClientBuilder::resolve` — пининг IPv4 (протокол §2, следствие 3); 0.12 потому что teloxide 0.17 зависит на reqwest 0.12 — иначе две копии клиента в бинарнике |
| rusqlite | 0.43, фича `bundled` | SQLite-хранилище | «bundled» компилирует SQLite сам — не требует системного libsqlite3 (карта §10) |
| rusqlite_migration | 2.9 | миграции схемы | закреплён на rusqlite ^0.43 — поэтому rusqlite 0.43, **не 0.44**: связка 0.44 + rusqlite_migration даёт конфликт `links="sqlite3"` (проверено resolver'ом 2026-12-18, Приложение В.5) |
| tracing + tracing-subscriber | 0.1.45 / 0.3.24 | логи с env-filter | замена `console.log`-патча (карта §2, `index.js:7-20`) |
| fancy-regex | 0.21 | триггеры с lookbehind по кириллице | `regex` не умеет lookbehind (карта §11.5.1); дословный порт `config.js:30` |
| chrono / chrono-tz | 0.4.46 / 0.10.4 | время, TZ-константа | чинить путаницу Москва/ЕКБ (карта §8 конец) |
| rand | 0.9 | монетка, рандом, «кто из нас», 1%/7% | (`logic.js:433-457,467,474`) |
| serde / serde_json | 1 / 1.0.157 | DTO LLM, JSON-контур | карта §10 |
| dotenvy | 0.15.7 | .env | аналог dotenv (`config.js:2`) |
| scraper | 0.29 | парсинг HTML DDG | селекторы `.result__a` / `.result__snippet` (п. 7) |
| anyhow / thiserror | 1 / 2 | ошибки: lib vs binary | карта §11.4 «ключевые решения» |
| whisper-rs | M4 | STT войсов на CPU | GPU занят генерацией (карта §10, §11.5.3) |

### 2.3 rustls вместо системного OpenSSL — проверено

Teloxide **по умолчанию тянет native-tls (= системный OpenSSL)** — `teloxide/Cargo.toml`: `default = ["native-tls", …]`, `rustls = ["teloxide-core/rustls"]` (проверено по v0.15.0 и v0.17.0, карта §10 не уточняла — это ловушка). Поэтому зависимости объявляются строго так:

```toml
teloxide = { version = "0.17", default-features = false, features = ["macros", "rustls"] }
reqwest  = { version = "0.12", default-features = false, features = ["rustls-tls", "json", "stream"] }
rusqlite = { version = "0.43", features = ["bundled"] }
```

Доказательство: scratch-проект `/tmp/opencode/stackcheck` со всем стеком выше (teloxide, tokio, reqwest, rusqlite+rusqlite_migration, tracing, fancy-regex, chrono/chrono-tz, rand, serde, dotenvy, scraper, anyhow, thiserror) — `cargo check` завершился успешно 2026-12-18; в `Cargo.lock` **ноль** пакетов `openssl*`, `cargo tree -i openssl-sys` — «did not match any packages»; `rustls` присутствует. Системный OpenSSL не нужен. (Тестовый Cargo.lock содержит reqwest 0.12.28, rusqlite 0.43.0, teloxide 0.17.0.)

### 2.4 Пининг IPv4 (обязательный)

DNS `api.telegram.org` отдаёт только AAAA, IPv6-маршрута нет — все запросы весят (протокол §2, следствие 3). Решение — модуль `net.rs`: один конструктор `reqwest::Client` со таблицей пинов (`ClientBuilder::resolve`), дефолтная запись `api.telegram.org:443 → 149.154.167.220:443` (проверено: getMe ok, бот `@test_bot`, id `1234567890`), переопределяется env `SYCH_IP_PINS=host=ip;host=ip`. Teloxide получает клиента через `Bot::with_client(token, client)` (проверено в исходниках, п. 2.1). Wikipedia-пины — см. п. 7.2 (там IPv6-таймауты наблюдались выборочно). Пины протухают — стартовый self-check `getMe` даёт явную ошибку «проверь SYCH_IP_PINS», а не вечный таймаут.

---

## 3. Структура src/

Дерево согласовано с картой §11.4; отличия помечены ✚.

```
src/
├── main.rs        // bootstrap: конфиг → self-check (getMe, LLM /models, миграции) →
│                  // spawn: poller, reminders-tick(60s), dossier-worker, prune-task; graceful shutdown
├── config.rs      // Config::from_env() + валидация (п. 10), дефолты knob-ов
├── net.rs         ✚ reqwest::Client со столом IPv4-пинов; таймауты по умолчанию
├── tg/
│   ├── mod.rs     // teloxide Bot (with_client), getMe-кэш id бота; хелперы: send_chunked
│   │              //   (markdown-нормализация, ≤4000/чанк, 8500 хвост, raw-fallback — порт logic.js:653-724),
│   │              //   typing-heartbeat 4с/стоп 20с (порт logic.js:124-160), set_reaction
│   └── security.rs// оруженосец/Хатико/алерты/пересылка ЛС (порт index.js:77-122, logic.js:167-239) — M3
├── pipeline.rs    // processMessage: полная цепочка решений по сообщению (п. 5, порт logic.js:105-744)
├── triggers.rs    // regex-реестр: главный триггер + все текстовые фразы (п. 9.1, порт logic.js:385-457)
├── llm/
│   ├── mod.rs     // LlmClient: POST {base}/chat/completions; ретраи, пул ключей, finish_reason
│   │              //   (п. 6), метрика в llm_calls на каждый вызов
│   ├── roles.rs   // типизированные обёртки: answer(), yes_no(), reaction(), json::<T>() по ролям (п. 6.4)
│   ├── prompts.rs // 10 промптов 1-в-1 из Приложения А карты + адаптации (поиск-блок, TZ)
│   └── extract.rs // extract_json(): снять ```-обёртки, срез от первого { до последнего }
│                  //   (порт паттерна ai.js:332-372), фолбэк провала
├── search.rs      // DDG-html парсер, wiki-фолбэки, кэш, формат инжекции (п. 7)
├── media.rs       // getFile→bytes, лимит 20 МБ, MIME-allowlist, SSRF-политика URL-картинок
│                  //   (у Сыча её не было — карта §11.3), image→data-URL, video→video_url
├── store.rs       // rusqlite: однопоточный writer (mpsc), пул readers, миграции, репозитории
├── dossier.rs     // «Архивариус» (батч 20) + рефлекс после ответа (п. 8)
├── reminders.rs   // тикер 60 с + переживание рестартов (п. 9.2)
├── stats.rs       // «сыч стата» из llm_calls (GROUP BY day), суточный срез
└── persona.rs     // getSychErrorReply 5×3 (порт logic.js:12-63), flavor-хелперы, заглушка войсов
```

**Ключевые интерфейсы (контракты между модулями):**

```rust
// store.rs — единственный писатель; все мутации через канал:
pub enum StoreCmd { IngestMessage(Ingested), AppendHistory(HistEntry), UpsertProfiles(Vec<ProfilePatch>),
                    LogLlmCall(LlmCallLog), ScheduleReminder(Reminder), MarkReminderSent(i64), /* … */ }
pub struct Store { tx: mpsc::UnboundedSender<StoreCmd> }  // Clone; send неблокирующий
impl Store { /* read-методы идут через Connection в spawn_blocking (WAL ⇒ читатели не блокируются) */ }

// llm/roles.rs — весь LLM-мир в пяти примитивах:
pub async fn answer(&self, ctx: &AnswerCtx) -> anyhow::Result<String>;        // creative, effort none/low
pub async fn yes_no(&self, prompt: &str) -> Result<bool, ()>;                 // гейты; провал => false
pub async fn reaction(&self, ctx: &str) -> Option<String>;                    // allowlist-проверка в коде
pub async fn json<T: DeserializeOwned>(&self, role: Role, p: &str, maxTok: u32) -> Option<T>; // json_object+extract
pub async fn describe_media(&self, part: ContentPart, question: &str) -> anyhow::Result<String>;
```

Почему так: конвейер Сыча — одна линия с кучей `if` (`logic.js:105-744`); в Rust она остаётся одной линией в `pipeline.rs` (читаемость против исходника 1-в-1, карта §11.1), но точками расширения становятся `search.rs`, `dossier.rs`, `reminders.rs`. Письма в БД только через канал — см. п. 4.3 (single-writer, карта §11.4).

---

## 4. Схема SQLite

### 4.1 Прагмы и миграции

```sql
PRAGMA journal_mode = WAL;        -- читатели не блокируются писателем; нужно из-за reader-запросов
PRAGMA synchronous = NORMAL;      -- стандартная пара с WAL; риск ≤ последней транзакции при падении ОС
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
```

Миграции — `rusqlite_migration::Migrations` (таблица `migrations` ведёт сама крейт), each version = один `.up()` DDL. Правило: миграции только аддитивные (ALTER ADD / CREATE), DROP колонок — следующей версией после releases-недели. Версию схемы дублировать в `meta('schema_version')` для логов.

### 4.2 DDL v1

```sql
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);

CREATE TABLE users (
  user_id     INTEGER PRIMARY KEY,            -- Telegram id
  username    TEXT,                           -- последний известный @username (lower, без @)
  first_name  TEXT NOT NULL DEFAULT '',
  last_seen_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE chats (
  chat_id   INTEGER PRIMARY KEY,
  kind      TEXT NOT NULL CHECK (kind IN ('private','group','supergroup','channel')),
  title     TEXT,                             -- обновляется с каждого сообщения (storage.js:124-141)
  updated_at INTEGER NOT NULL
);

-- аналог db.json chats.users{} для «кто из нас» и поиска досье (storage.js:164-170)
CREATE TABLE chat_members (
  chat_id      INTEGER NOT NULL REFERENCES chats(chat_id),
  user_id      INTEGER NOT NULL REFERENCES users(user_id),
  display_name TEXT NOT NULL,                 -- '@username|Имя' — семантика trackUser
  msg_count    INTEGER NOT NULL DEFAULT 1,
  first_seen   INTEGER NOT NULL,
  last_seen    INTEGER NOT NULL,
  PRIMARY KEY (chat_id, user_id)
);

-- мьюты по топикам; topic_key='general' для null-thread (порт storage.js:172-199)
CREATE TABLE chat_topics (
  chat_id   INTEGER NOT NULL,
  topic_key TEXT NOT NULL,
  muted     INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (chat_id, topic_key)
);

-- единая лента + переживающая рестарт история + дедупликация апдейтов
CREATE TABLE messages (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  message_id  INTEGER NOT NULL,
  chat_id     INTEGER NOT NULL,
  topic_key   TEXT NOT NULL DEFAULT 'general',
  user_id     INTEGER,                        -- NULL у service-сообщений
  sender_name TEXT,
  text        TEXT,                           -- text || caption (logic.js:116)
  media_kind  TEXT,                           -- NULL|photo|sticker|video|document|voice|audio
  reply_to_message_id INTEGER,
  is_from_bot INTEGER NOT NULL DEFAULT 0,
  created_at  INTEGER NOT NULL,               -- msg.date (unix)
  ingested_at INTEGER NOT NULL,
  UNIQUE (chat_id, message_id)                -- ← идемпотентность: INSERT OR IGNORE, повтор = не обрабатываем
);
CREATE INDEX idx_messages_ctx ON messages (chat_id, topic_key, id);

-- досье-«профили» (порт profiles.json, карта §4.1) — локальны для чата, как у Сыча
CREATE TABLE profiles (
  chat_id      INTEGER NOT NULL,
  user_id      INTEGER NOT NULL,
  real_name    TEXT,
  facts        TEXT NOT NULL DEFAULT '',      -- ≤4000 символов (prompts.js:104)
  attitude     TEXT NOT NULL DEFAULT '',
  relationship INTEGER NOT NULL DEFAULT 50 CHECK (relationship BETWEEN 0 AND 100),
  updated_by   TEXT CHECK (updated_by IN ('reflex','batch','manual')),
  updated_at   INTEGER NOT NULL,
  PRIMARY KEY (chat_id, user_id)
);

-- курсор «Архивариуса»: сколько сообщений чата уже разобрано (вместо analysisBuffers в RAM)
CREATE TABLE dossier_state (
  chat_id            INTEGER PRIMARY KEY,
  last_processed_id  INTEGER NOT NULL DEFAULT 0,   -- messages.id
  pending            INTEGER NOT NULL DEFAULT 0    -- накоплено к разбору
);

CREATE TABLE reminders (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  chat_id     INTEGER NOT NULL,
  topic_key   TEXT NOT NULL DEFAULT 'general',     -- фикс: Сыч слал в general даже из топика (карта §9)
  user_id     INTEGER NOT NULL,
  username    TEXT,
  fire_at     INTEGER NOT NULL,                    -- unix UTC
  text        TEXT NOT NULL,
  created_at  INTEGER NOT NULL,
  attempts    INTEGER NOT NULL DEFAULT 0,
  sent_at     INTEGER,                             -- NULL = ждёт; заполнено = не брать
  failed_reason TEXT
);
CREATE INDEX idx_reminders_due ON reminders (fire_at) WHERE sent_at IS NULL;

-- учёт каждого LLM-вызова: «сыч стата», бюджет, разбор отказов
CREATE TABLE llm_calls (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  ts           INTEGER NOT NULL,
  day          INTEGER NOT NULL,                   -- YYYYMMDD — суточные отчёты без функций в WHERE
  role         TEXT NOT NULL,                      -- answer|should_answer|reaction|flavor|describe|
                                                   -- archive|reflex|parse_reminder|search_gate
  model        TEXT NOT NULL,
  key_idx      INTEGER NOT NULL DEFAULT 0,
  ok           INTEGER NOT NULL,
  http_status  INTEGER,
  finish_reason TEXT,                              -- stop|length|… (протокол §1e: length ⇒ пустой content)
  prompt_tokens     INTEGER,
  completion_tokens INTEGER,
  reasoning_tokens  INTEGER,
  latency_ms   INTEGER,
  chat_id      INTEGER,
  error        TEXT
);
CREATE INDEX idx_llm_day ON llm_calls (day, role);

-- персональные спец-инструкции (порт instructions.json; hot-reload файла оставляем как фичу,
-- но катим в БД при старте — файл остаётся editable-источником истины, карта §4.1)
CREATE TABLE instructions (
  username TEXT PRIMARY KEY,                       -- lower-case
  text     TEXT NOT NULL
);

CREATE TABLE search_cache (
  query      TEXT PRIMARY KEY,                     -- нормализованный (trim+lower)
  hits_json  TEXT NOT NULL,                        -- [{title,url,snippet}]
  source     TEXT NOT NULL,                        -- ddg|wiki_summary|wiki_search
  created_at INTEGER NOT NULL
);
```

Соответствие исходнику: `db.json chats/mutedTopics/users/reminders` → `chats/chat_topics/chat_members/reminders`; `profiles.json` → `profiles` (тот же ключ `chatId×userId`, карта §4.1); `chatHistory` (RAM ring 30, карта §3.2) → читается из `messages` (`WHERE chat_id=? AND topic_key=? ORDER BY id DESC LIMIT 30`); `/reset` чистит `messages` по chat_id (семантика «сброс контекста» сохраняется, карта §1.2) и обнуляет `dossier_state.pending` (курсор батчей — тоже часть «буфера анализа»).

**Осознанные отклонения от Сыча:** история keyed по `(chat_id, topic_key)`, а не только chat_id (у Сыча топики делили один контекст — `logic.js:7`; в форумах это путаница, мьюты-то уже topic-scoped); `reasoning_tokens` отдельной колонкой (у Gemini не было; без неё бюджет врёт — протокол §1b).

### 4.3 Стратегия записи

Single-writer (карта §11.4): один task владеет `Connection` (write-соединение), остальные шлют `StoreCmd` в mpsc; батчинг — писать пачками до 20 команд или каждые 200 мс (аналог debounce 5 с Сыча, `storage.js:11-13`, но агрессивнее: SQLite WAL это позволяет, а потеря данных больнее, чем 5-секондное окно). Readers — отдельные пул-соединения с `query_only`. Итог: никаких `SQLITE_BUSY` в горячем пути, `forceSave` на SIGTERM не нужен (данные уже в БД — лучше Сыча).

Ретеншен: `messages` — trim-таск раз в сутки: старее 90 дней ИЛИ дальше 500-го сообщения от хвоста чата — удалить (досье и статистика не пострадают: факты уже в `profiles`, `llm_calls` не трогаем). `search_cache` — TTL вычитывается при чтении, vacuum мусора раз в сутки.

---

## 5. Конвейер сообщения

### 5.1 Sequence-диаграмма (порядок = Сыч, карта §3.1; отличия — дедуп и история из БД)

```mermaid
sequenceDiagram
    autonumber
    participant TG as Telegram (long polling, teloxide)
    participant F as фильтр апдейтов
    participant DB as SQLite (store)
    participant P as pipeline.rs
    participant L as LlmClient
    participant S as search.rs

    TG->>F: Update::Message
    F->>F: msg.date < now-120s ⇒ отбросить (index.js:70-72)
    F->>DB: INSERT OR IGNORE INTO messages (chat_id, message_id, ...)
    alt строка не вставлена (дубликат update)
        DB-->>F: 0 rows ⇒ закрыть апдейт
    end
    Note over F,P: далее только «впервые видимое» сообщение; группа→security (M3) в tg/security.rs
    F->>P: process(Ingested)
    P->>DB: track_user, update chat title, dossier_state.pending += 1
    P->>DB: chat_topics.muted? (только после команд, как у Сыча logic.js:370-375)
    alt voice/audio
        P-->>TG: persona-заглушка «пиши текстом» (M4: транскрипт)
    else slash-команда
        P->>DB: /mute|/reset|/version...
        P-->>TG: ответ
    else точный триггер (стата/монетка/число/кто из нас)
        P->>DB: «сыч стата» ⇒ GROUP BY day llm_calls
        P-->>TG: результат (+ flavor LLM — M3)
    else «Сыч напомни …»
        P->>L: json(parseReminder) effort=none, json_object
        P->>DB: INSERT reminders
        P-->>TG: confirmation из JSON
    else медиа (фото/стикер/видео/док)
        P->>DB: история (30 из messages)
        P->>L: answer() с content-part (image_url / video_url base64)
    else нет триггера
        P->>P: text.len()>10 && rand<0.01? (logic.js:467)
        opt прошли жребий
            P->>L: yes_no(shouldAnswer) effort=none
        end
    end
    opt идем отвечать
        P->>P: нужен поиск? yes_no(search_gate) (п.7.1)
        opt YES
            P->>S: search(query): cache → ddg-html → wiki-фолбэки
            S-->>P: top-5 {title,url,snippet}
        end
        P->>DB: профиль+score ⇒ блок ДОСЬЕ (ai.js:227-235)
        P->>L: answer(history, dossier, search_block)
        L-->>P: content, finish_reason
        alt finish_reason == length && content пуст
            P->>L: retry ×1 c max_tokens ×2
            L-->>P: content или фолбэк
        end
        P->>TG: typing-heartbeat 4с (start раньше) ⇒ markdown-нормализация ⇒ чанки ≤4000 ⇒ send
        P->>DB: messages += ответ бота, llm_calls += запись
        P--)P: spawn рефлекс (analyzeImmediate-контур, fire-and-forget)
    end
```

### 5.2 Обоснования ключевых узлов

- **Дедупликация апдейтов через `UNIQUE(chat_id, message_id)`.** Long-polling после рестарта может вернуть уже обработанные апдейты (offset в teloxide хранится только в памяти поллера), а Сыч защищался лишь фильтром 2 мин (`index.js:70-72`) — этого мало на длинных даунтаймах. Идемпотентность на вставке — единственная честная граница: «обработано ровно один раз» без внешнего state.
- **shouldAnswer-гейт.** 1% жребий в коде, затем LLM YES/NO по последним 15 сообщениям (порт `logic.js:467-471`, `ai.js:393-400`). Дешёвый вызов с `reasoning_effort=none` (проверка В.3: 3 токена вместо 55), провал ⇒ `false` — как у Сыча (карта §5.3).
- **История из SQLite, а не RAM-ring.** Прямое требование к переносу (карта §3.2 «узкое место», §11.5.11): рестарт/деплой не обнуляют контекст; тот же SELECT кормит и «Архивариуса» (нет отдельного `analysisBuffers` — курсор `dossier_state` поверх той же таблицы). Роли в блоке истории — по-прежнему «Имя: текст», не user/assistant (карта §3.2).
- **Медиа.** Фото/стикер → `{"type":"image_url","image_url":{"url":"data:<mime>;base64,…"}}` (работает, протокол §1c). Видео ≤20 МБ → LiteLLM-расширение `{"type":"video_url","video_url":{"url":"data:video/mp4;base64,…"}}` (работает, протокол §1e; как `image_url` — HTTP 400, не путать). Документ ≤20 МБ и MIME-allowlist — текстовый конвейер (в MVP описание документа отдельным describe-вызовом; в M1 допустимо не поддерживать документы вовсе). Картинки по URL — только после SSRF-политики (allowlist расширений + приватные IP-диапазоны отклонять; у Сыча была дыра, карта §11.3).
- **Войсы** — ветка-заглушка до M4 (см. §1).
- **Ответ: обычный запрос, НЕ streaming.** Обоснование: Telegram не показывает печать посимвольно — пришлось бы редактировать черновик (≈1 edit/сек/чат лимитами API, плюс мусор «изменено»), а Сыч уже скрывает латентность typing-heartbeat 4 с (`logic.js:124-160`) и шлёт финальные чанки; SSE добавляет парсер, обрывы и двойной учёт finish_reason ради выгоды, которую пользователь не видит. Решение обратимо: `LlmClient::answer_stream()` — задел на M4+ (например, «живой» режим для админа).
- **Обязательная проверка `finish_reason`.** Модель reasoning-типа: при нехватке budget `content` пустой при HTTP 200 (протокол §1e: 80 токенов ⇒ пусто). Политика в п. 6.3: default-ставки ≥700, `length` ⇒ один retry ×2, затем частичный content, иначе in-character-отмазка. Это же пишется в `llm_calls.finish_reason` — видно деградации.
- **Отправка.** Порт `logic.js:653-724`: заголовки→`*Жирный*`, `**`→`*`, списки→`•`, хвост «я устал» на 8500, чанки ≤4000, при ошибке парсинга — повтор без parse_mode. `MarkdownV2` не берём (LLM ломает балансировку; у Сыча worked-around-подход сохранён).

---

## 6. LLM-клиент (LiteLLM / OpenAI-совместимый)

### 6.1 Транспорт и конфигурация

`POST {OPENAI_BASE_URL}/chat/completions`, `Authorization: Bearer <ключ>`, модель `LLM_MODEL` (`qwen3.8-flash-next`, проверено `/models` — протокол §1a). Таймауты: connect 10 с; total 120 с на `answer()` (reasoning-модель медленная), 45 с на гейты/JSON. Ключи: `OPENAI_API_KEY`, `OPENAI_API_KEY_2…_N` — пул, round-robin по 429 (порт идеи ротации `ai.js:125-165`, но без «кругов Flash/Lite», карта §11.2).

### 6.2 Ретраи

Бэк-офф 1с → 2с → 4с (+jitter ±20%), максимум 3 попытки, honors `Retry-After` (если есть). Ретраим: 429, 5xx, сетевые ошибки. Не ретраим 4xx (кроме 429) — это наш баг в запросе. Паузы обязательны: у Сыча `keys*2+1` попыток *без пауз* уже агрессивен и штормит (карта §11.5.7). Все попытки — в `llm_calls` (ok/http_status).

### 6.3 Политика max_tokens и reasoning_effort (по живым данным 2026-12-18)

Модель резонинговая: reasoning выжигает budget, при `finish_reason=length` content пуст (протокол §1b, §1e). Обнаружено сегодня: эндпоинт принимает `reasoning_effort` (LiteLLM-параметр) — `"none"` обнуляет reasoning (`completion 3 токена, reasoning 0` против baseline `55/50`), `"low"` оставляет умеренный (`198/127` на приветствие). Ставки по ролям:

| Роль | `reasoning_effort` (дефолт) | `max_tokens` | Комментарий |
|---|---|---|---|
| `answer` (диалог) | `none` (knob `SYCH_EFFORT_ANSWER`) | **900** (≥700) | персона держится промптом: на приветствие effort=none дал годный in-character ответ 35 токенов (В.3); effort `low` — +127 reasoning-токенов на ровном месте |
| `answer` + поиск/документы | `low` | 1200 | синтез фактов — тут размышление полезно |
| `answer` с видео | `low` | **1500** (≥1000, протокол §1e) | ниже 1000 доказанно пусто |
| гейты (`should_answer`, `reaction`, `search_gate`) | `none` | 700 | YES/NO/эмодзи; запас ≥700 по требованию, при none не расходуется |
| JSON (`parse_reminder`, `reflex`, `archive`, `describe`) | `none` (`archive` — knob `low`) | 800–1200 (archive) | JSON-режим принудительно, п. 6.4 |

`finish_reason=length` ⇒ retry ×1 с `max_tokens ×2` (потолок 3000) ⇒ если снова length: непустой partial использовать, пустой — `persona::error_reply` + репорт админу (порт `logic.js:633-650`). `reasoning_content` из ответа — **никогда не уходит в чат** (отдельное поле, проверено В.1) и не пишется в историю.

### 6.4 JSON-вывод: ПРОВЕРЕНО живым API

- `response_format: {"type":"json_object"}` — **поддерживается**: HTTP 200, валидный JSON, `finish_reason=stop` (В.1). Используем всегда для JSON-ролей.
- `response_format: {"type":"json_schema", strict:true}` — тоже принят (HTTP 200, вывод по схеме), но доказать *принудительность* схемы на одном вызове нельзя (LiteLLM мог просто пробросить её в промпт). Не полагаемся: считаем best-effort.
- Поэтому для каждого JSON-вызова — **пояс парсинга с фолбэком** (паттерн Сыча `ai.js:332-372` усилен):
  1. запрос с `response_format=json_object`;
  2. `extract_json()`: снять ```` ``` ````-обёртки, срез от первого `{` до последнего `}`;
  3. `serde_json::from_str` в целевую структуру с **мягкими полями** (`#[serde(default)]`, числовые коридоры клампятся в коде, а не доверяются модели: `relationship` — clamp 0..100, дельта рефлекс-контура — clamp ±20 «законов инерции» `prompts.js:96-100`, `facts` — truncate 4000);
  4. провал шага 3 ⇒ повтор ×1 сTemperature 0.2 и явной фразой «ТОЛЬКО JSON»; ⇒ `None`, вызывающий деградирует как у Сыча: «Не знаю такого», голое число, `should_answer=false` (карта §5.3).
- Отдельный вывод проверки: модель путает «сегодня» (В.1: назвала «завтра» как 2026-06-21 и 2026-04-05). ⇒ **Любой временной промпт обязан инжектировать `СЕГОДНЯ: <now в SYCH_TZ>`** (как `mainChat` у Сыча, `prompts.js:41-75`), а `parseReminder` парсит относительно инжектированного now, никогда не доверяя внутренним часам модели. Это сильнее исходной мотивации карта §8 (TZ-несогласованность).

---

## 7. Поиск (замена googleSearch-grounding)

### 7.1 Детект «нужен поиск»

Правила «когда гуглить» у Сыча живут в системном промпте (`prompts.js:24-31`, карта §6) и исполнялись внутренне. На OpenAI-совместимом API grounding-инструмента нет (карта §6), поэтому — двухшаговая схема карты §11.2: перед `answer()` отдельный дешёвый `yes_no`-гейт (`search_gate`, effort=none, 3 токена — В.3) по тем же правилам (прямая просьба / свежие факты; запрет в трепе). Провал гейта = нет поиска (консервативно). Исключения без гейта: «сыч расскажи про X» — это досье, не поиск (карта §1.2).

### 7.2 Эндпоинты: ПРОВЕРЕНО curl с этой машины 2026-12-18

| Эндпоинт | Результат проверки | Решение |
|---|---|---|
| **`GET https://html.duckduckgo.com/html/?q=<urlencoded>`** | **HTTP 200, 34 306 байт, 1.6 с.** Реальная выдача по «курс доллара рубля»: snippets ЦБ РФ («Центральный банк Российской Федерации установил с 18.12.2026 следующие курсы…»), Investing.com, Рамблер/Финансы (В.2) | **Основной.** UA браузера, `Accept-Language: ru` |
| `GET https://lite.duckduckgo.com/lite/?q=` | **HTTP 202**, тело — антибот-страница (`anomaly.js?sv=lite&cc=botnet`, `anomaly-modal`), 0 результатов (В.2) | ❌ не использовать (ловушка 202 «как будто ОК») |
| `GET https://duckduckgo.com/html/?q=` | HTTP 302 → `html.duckduckgo.com` | не нужен, ходим сразу на html.-поддомен |
| `GET https://api.duckduckgo.com/?q=…&format=json` | HTTP 200, но Instant-Answer: по «Telegram» — пустые AbstractText/Answer (В.2) | опциональное обогащение, не источник выдачи |
| `GET https://ru.wikipedia.org/api/rest_v1/page/summary/<заголовок>` | **HTTP 200** (3249 б, «Совообразные» по «Совы») — **только с форсированным IPv4**: без `-4` коннект висит (DNS отдаёт и битый AAAA-путь; таймаут 30 с, В.4) | **Фолбэк-1.** Пин в `net.rs`-таблице (`SYCH_IP_PINS`), timeout 6 с |
| `GET https://ru.wikipedia.org/w/api.php?action=query&list=search&…&format=json` | работает нестабильно: 200 за 0.38 с, следующая попытка — коннект-таймаут (В.4) | **Фолбэк-2**, timeout 6 с, максимум 1 попытка |

**Цепочка:** кэш → ddg-html (×2 попытки, 250 мс пауза) → wiki REST summary (заголовок = запрос, для «who is X» хорошо) → wiki search API (brat-top-1 summary) → в ответе честное «не гуглится» in-character. Смена UA/куки не нужна на html.-эндпоинте (200 без cookies подтверждено).

**Парсинг DDG-HTML** (`scraper`): блок `div.result`; заголовок и ссылка — `a.result__a`; сниппет — `.result__snippet`. Ссылки — редирект `//duckduckgo.com/l/?uddg=<percent-encoded>&rut=…` (реальные примеры в В.2): доставать `uddg`, percent-decode, отбрасывать результаты без href (ad-блоки `.result--ad`) и домены `duckduckgo.com`. Топ-5, порядок как в выдаче.

**Кэш:** таблица `search_cache`, ключ — lower(trim(query)), TTL 15 мин (свежесть для «курса доллара»), при отказе всей цепочки — stale-запись до 24 ч (stale-if-error). Кэш переживает рестарт (в отличие от RAM).

### 7.3 Формат инжекции в промпт (адаптация grounding-формата Сыча)

Сыч: ответ Google приходил внутри текста модели, ссылки дописывались строкой `"\n\nНашел тут: [title](uri) • …"` ≤3 шт. (`ai.js:290-304`). У нас факты приходят снаружи, поэтому в `mainChat` между блоком истории и репликой вставляется (правки шаблона — минимальные, текст промптов 1-в-1 иначе):

```
=== РЕЗУЛЬТАТЫ ПОИСКА (DuckDuckGo, снимок на момент запроса) ===
1. {title}
   {snippet}
   URL: {url}
2. …
Правила: опирайся на эти данные как на свежие; не пересказывай дословно;
не сообщай пользователю, что «тебе передали результаты» — ты сам загуглил.
```

После ответа бот дописывает `Нашел тут: …` теми же ссылками (≤3, уникальные) — поведение 1-в-1 с Сычом (карта §6, §11.2). Если модель проигнорировала блок (пустой ответ после поиска) — повтор без блока и без поиска (двойной поиск = двойная латентность).

---

## 8. Досье и статистика: два LLM-контура Сыча

Порт карты §4.2; вместо RAM-буферов — таблицы и фоновые задачи.

### 8.1 Батч «Архивариус» (каждые 20 сообщений чата)

- **Накопление:** каждое принятое сообщение инкрементит `dossier_state.pending`. При `pending ≥ 20` — задача в очередь `dossier-worker` (semaphore = 2 параллельных, чтобы не создавать фоновый 429-шторм).
- **Разбор:** выбрать `messages.id > last_processed_id AND id ≤ текущий max` (ровно те 20+, что и у Сыча), форматировать `[ID:x] Имя: текст` (порт `logic.js:90-103`), приложить текущие досье участников (`knownInfo`) → `json::<ArchiveOut>(archive)` (промпт A.4 карты).
- **Транзакция записи (одна на батч):** для каждого userId — clamp `relationship` к [delta ≤ ±10] (правило промпта дублируется в коде, `prompts.js:143`), `facts` truncate 4000, UPSERT `profiles`, затем `dossier_state` = (`last_processed_id`, `pending -= N`) — всё в одной транзакции, курсор двигается только вместе с записью (нет двойного разбора одного батча при рестарте).
- **Стоимость:** 1 вызов на 20 сообщений; effort `low` (knob; консолидация фактов — место, где reasoning оправдан), max_tokens 1200. В `llm_calls.role='archive'`.
- Провал вызова/парсинга — курсор не двигается, повтор в следующем цикле (досье не теряет сообщения — «принцип несгораемой суммы», `prompts.js:122-127`).

### 8.2 Рефлекс после ответа (репутация)

- Срабатывает после каждого **отправленного** ответа бота (порт `logic.js:726-742`): `tokio::spawn` fire-and-forget, промпт A.3, `json::<ReflexOut>` effort=none, 800 токенов.
- Вход: последние 5 сообщений истории из `messages` + текущий профиль автора спровоцировавшего сообщения (у Сыча — из RAM-слайса).
- **Кламп в коде:** дельта |Δrelationship| ≤ 20 («пределы» `prompts.js:96-100`), clamp 0..100, facts ≤4000; `updated_by='reflex'`.
- Транзакция — UPSERT одного профиля.
- **Стоимость и защита:** у Сыча это «+1 вызов на каждый ответ» (карта §11.5.6). При effort=none это ~сотни токенов на ответ — терпимо, но: (а) рефлекс не ставит ответ под вопрос (fire-and-forget), (б) semaphore=1 с дропом новых задач при глубине >5 (перегруженный чат не должен жечь квоту), (в) всё видно в `llm_calls.role='reflex'`.
- Чтение профиля в диалоге: score→статус-строка ВРАГ/ХОЛОД/БРАТАН (≤20/≤40/≥80) + facts (порт `ai.js:227-235`).

### 8.3 Пользовательская статистика

У Сыча считались только ключи (карта §4.3). У нас: «сыч стата» — `SELECT day, role, SUM(ok), SUM(NOT ok), SUM(completion_tokens) … WHERE day = today GROUP BY role` + суммарно, формат близок к сычовскому отчёту (`ai.js:81-87`), но по ролям вместо ключей (ключ один обычно; при пуле — `GROUP BY key_idx`). Дополнительно бесплатно из тех же таблиц: активность чатов (`chat_members.msg_count`, `messages`), латентность LLM (`AVG(latency_ms)`) — для эксплуатации. Суточный сброс счётчиков Сыча (lazy-полночь, `ai.js:38-60`) не портируется: в БД его роль выполняет колонка `day` (карта §11.3 «явный суточный таск» — таск только на prune).

---

## 9. Триггеры и напоминания

### 9.1 Регулярки (fancy-regex)

Главный триггер — дословный порт `config.js:30`: `(?i)(?<![а-яёa-z])(сыч|sych)(?![а-яёa-z])` (lookbehind/lookahead — причина fancy-regex, карта §11.5.1; альтернатива «ручной скан» отклонена: реестр фраз всё равно требует regex-движка, а 15 строк ручной проверки не покрывают «сыч» внутри «насыщенный»). Флаг `u` + `\p{Alphabetic}` допустимы как эквивалент — проверить юнит-таблицей: «Сыч», «сыч», «сыЧу», «Сыча», «насыч», «sych», «Sych!», «ысыч» — 6/8 должны сработать (как в JS).

Вторичные триггеры — порты конкретных regex из `logic.js:385-457` (карта §1.2): стата (точная строка), «напомни|напоминай» + обращение, «расскажи про|кто такой|мнение о|поясни за», монетка (корни монетк/кинь/брось/подбрось/подкинь), «число|рандом N-M», «кто из (нас|тут|здесь|в чате|сегодня)». Порядок проверки = порядок Сыча (таблица конвейера [17]→[19] карты §3.1), иначе «сыч напомни, кто такой Васян» уйдёт не в ту ветку.

### 9.2 Напоминания: планировщик и переживание рестартов

- **Создание:** триггер → `json::<Reminder>(parseReminder)` (промпт A.10, TZ-правки п. 6.4/10) → `INSERT reminders(fire_at_unix)`. Подтверждение — `confirmation` из JSON (модель формулирует «сегодня/завтра» по инжектированному now).
- **Тикер:** `tokio::select!` c `interval(60s)` (порт `index.js:34-60`): `SELECT … WHERE sent_at IS NULL AND failed_reason IS NULL AND fire_at ≤ now ORDER BY fire_at LIMIT 20`; доставка **с `message_thread_id` из `topic_key`** (фикс бага Сыча, карта §9); успех ⇒ `sent_at=now`; ошибка Telegram ⇒ `attempts+1`, повтор на следующем тике, при attempts ≥ 10 (или «бот заблокирован/не в чате») ⇒ `failed_reason` и больше не трогать (Сыч удалял и на первой ошибке — молчаливая потеря, тот же §9).
- **Рестарт:** состояние в таблице — ничего не теряется; просроченные срабатывают на первом тике (как у Сыча с JSON-файлом). Формат «⏰ {username}, напоминаю! {text}» — порт.
- Задачи `reminders`/`dossier-worker`/`prune` — обычные `tokio::spawn` с `JoinHandle` в `main.rs`; shutdown по SIGTERM/SIGINT: поллер стоп, тикеры стоп, writer-дрain канала (аналог `forceSave` бессмысленен — SQLite).

---

## 10. Конфигурация

`.env` (dotenvy; в git не попадает — уже в `.gitignore`). Проверка стартового комплекта: `TELEGRAM_BOT_TOKEN`, `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `LLM_MODEL` присутствуют в текущем `.env` — **`ADMIN_USER_ID` нет**, поэтому он опционален с деградацией (см. таблицу).

| Переменная | Обязательна | Дефолт | Валидация при старте |
|---|---|---|---|
| `TELEGRAM_BOT_TOKEN` | ✅ | — | непустой; стартовый `getMe` (проверяет и пин, и токен) |
| `OPENAI_BASE_URL` | ✅ | — | `https?://…`, на `GET /models` 200 |
| `OPENAI_API_KEY` | ✅ | — | непустой |
| `OPENAI_API_KEY_2…_N` | — | — | пул для 429 (карта §8) |
| `LLM_MODEL` | ✅ | — | присутствует в `/models` (иначе warn, не abort) |
| `ADMIN_USER_ID` | — | нет | есть int ⇒ админ-фичи (security, /restart, пересылки, ЛС) активны; нет ⇒ **warn в лог** и фичи выключены — для smoke-M1 не нужен |
| `SYCH_TZ` | — | `Europe/Moscow` | `chrono_tz::Tz::from_str`; одна TZ на всё: время в промпты, «завтра» в parseReminder, сутки в `llm_calls.day` (чинит «Москва vs ЕКБ», карта §8; дефолт — Москва, т.к. mainChat-время у Сыча московское `ai.js:191-201`, а промпт A.10 переписывается на `{{TZ}}`, п. 6.4) |
| `SYCH_IP_PINS` | — | `api.telegram.org=149.154.167.220;ru.wikipedia.org=185.15.59.224` | format `host=ip[,ip][;…]` |
| `SYCH_DB_PATH` | — | `data/sych.db` | каталог создаётся; по умолчанию WAL |
| `SYCH_EFFORT_ANSWER`, `SYCH_EFFORT_ARCHIVE` | — | `none`, `low` | enum none/low/medium |
| `SYCH_P_PROB`, `SYCH_P_REACT` | — | `0.01`, `0.07` | 0..1 (PORT вероятностей, карта §8) |
| `SYCH_CONTEXT_SIZE`, `SYCH_BUFFER_SIZE` | — | `30`, `20` | >0 (вместо дублирующего `contextSize`, карта §8) |
| `SYCH_MAX_MEDIA_MB` | — | `20` | лимит getFile (карта §3.3) |
| `SYCH_SEARCH_DOMAINS_ALLOW` | — | пусто (запретить всё? нет: см. media.rs) | для картинок-по-URL: домены через `,` |
| `RUST_LOG` | — | `info,sych=debug` | tracing-subscriber env-filter |

Порядок старта (fail-fast, всё до поллинга): dotenv → Config → tracing init → миграции → net-клиент → `getMe` → `GET /models` → warmup-проверка (1 короткая «ping»-сессия LLM с effort=none, max_tokens 700 — ловит битый base_url/ключ/модель до первого юзера) → spawn задач. Любая ошибка обязательной проверки ⇒ exit с внятным сообщением (у Сыча конфиг валидировался молча-криво, карта §8).

---

## 11. Логирование (tracing) и учёт LLM-вызовов

- `tracing-subscriber` env-filter, compact-формат, timestamp; span-иерархия: `msg{chat_id message_id user_id}` → `pipeline::branch{branch="trigger|answer|gate"}` → `llm{role attempt}` → `send{chunk}`. trace_id не городим (не распределённая система), но `chat_id+message_id` связывает лог↔`llm_calls.chat_id`.
- Уровни: error — отказы цепочек; warn — ретраи, фолбэки цепочки поиска, length-ретраи, отсутствие ADMIN_USER_ID; info — ответы/команды/досье-батчи (одна строка на событие, как метки `index.js:7-20`, но структурированно); debug — промпт-размеры (не тексты промптов целиком в проде — там персональные данные и секреты юзеров), HTTP статусы.
- **Каждый LLM-вызов → строка в `llm_calls`** (включая фейльные попытки) — источник «сыч стата», бюджета и разбора «почему пусто было вчера». Ошибки LLM в чат подаются in-character (`persona::error_reply`, порт 5×3, `logic.js:12-63`) + уведомление админу (если настроен).
- Ротация логов — stdout + journald/systemd (см. M3, деплой), файл не нужен.

---

## 12. Вехи и критерии приёмки

Каждая веха принимаетcя на **живом** боте `@test_bot` (smoke с реальными сообщениями в тестовом чате), не только тестами.

### M1 — Ядро: текстовый диалог + статистика + базовые команды
Объём: `main/config/net/tg/pipeline/triggers/llm(без поиска)/store(миграции)/persona`; история из SQLite; гейт 1%+YES/NO; in-character ошибки; чанкование; typing-heartbeat; `llm_calls` + «сыч стата»; `/start /help /version /mute /reset`.
**Приёмка:**
1. `cargo check` без openssl (уже доказано, Приложение В.5) + `cargo test` зелёные (юниты: extract_json, триггер-таблица, markdown-нормализация, clamp-правила);
2. после старта `getMe`/`/models` self-check проходит, бот отвечает на реплай и на «сыч …» в живом чате в характере (проверка человеком 3+ реплик, без «Вот ответ:»);
3. сообщения старше 2 мин игнорируются; повторный update не вызывает повторный ответ (дедуп — вручную проверить рестартом mid-диалога: история цела — контекст после рестарта сохраняется, на 3 сообщениях «помнит»);
4. `/mute` в топике глушит ответы в нём, `/reset` чистит контекст (следующий ответ без опоры на прежнее);
5. «сыч стата» показывает сегодняшние счётчики по ролям из БД;
6. рестарт процесса (SIGTERM) — никаких потерянных сообщений: всё в `messages` (сверить count до/после).

### M2 — Поиск + контуры досье (+медиа фото/видео)
Объём: `search.rs` (цепочка п. 7.2 + кэш), search_gate, досье-контуры п. 8, «сыч кто я?», «расскажи про X», фото/стикер vision, видео через `video_url`, документы по allowlist.
**Приёмка:**
1. «сыч нагугли курс доллара» — ответ по свежим данным + строка «Нашел тут: …» с рабочими ссылками; DDG-down (override в config на битый URL) — фолбэк wiki даёт ответ или честный отказ in-character, кэш (второй тот же запрос) отвечает быстрее и без сети (лог);
2. 20 сообщений от 2+ юзеров в тестовом чате ⇒ через ≤1 мин в `profiles` появились real_name/facts/relationship (проверить SQL-запросом), «сыч кто я» отвечает по досье;
3. оскорбление бота ⇒ relationship падает (≤15 за ответ, clamp ±20 — видно в логе дельты), благодарность ⇒ растёт;
4. фото (красный круг) ⇒ корректное описание (тот же тест, что протокол §1c); видео ≤20 МБ ⇒ описание с effort=low/1500 токенов; `finish_reason=length` в логах не остаётся unretried;
5. после 2×20 сообщений досье *не теряет* прежних фактов (принцип несгораемой суммы — выборочная проверка diff facts).

### M3 — Триггеры/напоминания/прочие команды + деплой
Объём: напоминания п. 9.2, реакции 7% с allowlist, монетка/число/«кто из нас», security-протокол (оруженосец, Хатико, алерты, пересылка ЛС + отворот), `/restart` (systemd), instructions hot-reload, картинка-по-URL с SSRF-политикой.
**Приёмка:**
1. «сыч напомни завтра в 11:00 созвон» ⇒ confirmation с правильным временем в `SYCH_TZ`; в чат/топик (thread_id!) прилетает «⏰ …» ≤65 с после срока; рестарт бота между созданием и срабатыванием не теряет напоминание (проверить принудительно); заблокировавшему юзеру — failed_reason, не краш;
2. монетка/число/«кто из нас» — flavors со вставленным результатом, «кто из нас» выбирает только из `chat_members`;
3. реакции: на 30+ скучных/острых сообщений в тестовом чате — хотя бы единичные валидные эмодзи из allowlist (статистика в логе), никаких «🏳️‍🌈-составных» падений sendMessageReaction (ошибки глотаются как у Сыча);
4. admin вышел из группы ⇒ «Батя ушел» + выход бота; message в группе без админа ⇒ грубая фраза + leave (тест-группа);
5. systemd unit с `Restart=always`, SIGTERM ⇒ чистый shutdown без panic в journal.

### M4 (опционально) — Войсы
Объём: `whisper-rs` (CPU! GPU занят генерацией Cat-O-Gen — карта §11.5.3), модель base/small, очередь OGG→PCM→текст, формат «📝 Суть / 🎤 Текст» с порогом краткости 0.65 (порт `logic.js:266-275`), замена заглушки.
**Приёмка:** войс 30 с транскрибируется и публикуется ≤60 с на CPU (замерить); транскрипты идут в `messages(media_kind='voice')` и участвуют в досье-батчах; ошибка STT ⇒ заглушка возвращается, бот не падает.

---

## 13. Риски и меры

| # | Риск | Доказательство/источник | Мера |
|---|---|---|---|
| 1 | **Reasoning-токены**: пустой ответ при HTTP 200 | протокол §1b, §1e; В.1, В.3 | ставки ≥700/≥1500 (видео), `reasoning_effort` по ролям (проверено: none ⇒ 0 reasoning), проверка `finish_reason` + retry ×2, мониторинг доли `length` в `llm_calls` |
| 2 | **Внутренние часы модели врут** («завтра» = июнь/апрель при декабре!) | В.1 | время всегда инжектируется в промпт (`СЕГОДНЯ: … {{TZ}}`); парсинг дат относительно now; никогда не доверять ISO-дате «из головы» модели |
| 3 | **IPv4-пининг Telegram** (DNS AAAA-only, маршрут отсутствует) | протокол §2 | `net.rs` таблица пинов → `Bot::with_client`; self-check `getMe` на старте; пин переопределяется env; при смене DC — одна правка env |
| 4 | **Нестабильность DDG HTML** (антибот, редизайн разметки, 429) | проверка В.2 (lite уже в капче, `cc=botnet`); карта §11.5.4 | основной эндпоинт выбран за доказанный 200 без cookies; retry+пауза; цепочка фолбэков wiki; кэш stale-if-error 24 ч; селекторы в одном месте `search.rs` + регрессионный тест на сохранённом HTML (В.2 файл) |
| 5 | **IPv6-ловушка Wikipedia/всего исходящего HTTP** | В.4 (30-с зависания без `-4`) | пиновать и wiki; shared-client c явными таймаутами (connect 10 с); при добавлении новых хостов — только через `net.rs` |
| 6 | **Rate limit Telegram** (429, getChatMember на каждом сообщении) | карта §11.5.9 | LRU-кэш членства 60 с; honor `Retry-After` у reqwest-ретраев Telegram-вызовов; батчинг реакций (не ставить боту-реакцию на своё сообщение); heartbeat не чаще 4 с |
| 7 | **Шторм ретраев LLM** (у Сыча попытки без пауз) | карта §11.5.7 | backoff с паузами и jitter, потолок попыток, kill-switch: 5 подряд фейлов за минуту ⇒ 5 мин перерыв (circuit breaker в `LlmClient`) |
| 8 | **Стоимость рефлекс-контура** (+1 вызов на каждый ответ) | карта §11.5.6 | effort=none, semaphore+drop при перегрузе, бюджет-дашборд `llm_calls` (суточная сумма токенов), knob частоты рефлекс (`SYCH_REFLEX_EVERY=1`) |
| 9 | **Markdown-поломка ответов Telegram** | карта §11.5.8 | нормализация-порт + повтор без parse_mode (1-в-1 `logic.js:708-724`) |
| 10 | **SSRF через картинки по URL** | карта §3.3/§11.3 (`logic.js:572-591` без защиты) | allowlist доменов (env), резолв имени → отклонять приватные диапазоны, лимит тела 20 МБ, только http(s) |
| 11 | **Персона-промпт и приватность досье** (prompt injection, пересылка ЛС) | карта §11.5.10 | защита словами в промптах остаётся (порт); пересылка чужих ЛС — за флагом (ADMIN_USER_ID); тексты промптов не пишутся в логи debug |
| 12 | **Протухание захардкоженных IP** (Telegram DC, wiki) | общий | env-переопределение + явные ошибки self-check вместо зависаний; документировано в README (M3) |

---

## Приложение В. Протокол проверок 2026-12-18 (сырые фрагменты)

Секреты не печатались: ключ передавался только через заголовок из shell-переменной.

### В.1 `response_format` на живом эндпоинте

`json_object` — **принят**:
```bash
curl -sS "$OPENAI_BASE_URL/chat/completions" -H "Authorization: Bearer $OPENAI_API_KEY" \
  -H "Content-Type: application/json" -d '{ "model": "'"$LLM_MODEL"'", "max_tokens": 700,
  "response_format": {"type": "json_object"},
  "messages": [{"role":"user","content":"Верни JSON строго вида {\"targetTime\":...} …"}] }'
```
```json
{"choices":[{"finish_reason":"stop","message":{"content":"{\"targetTime\":\"2026-06-21T18:00:00\",\"reminderText\":\"Полить цветы\",\"confirmation\":\"Напомню завтра в 18:00 полить цветы.\"}" ...
```
⚠️ Дата «завтра» = 2026-06-21 при фактическом 2026-12-18 → риск 2.

`json_schema` (strict) — тоже HTTP 200, вывод по схеме (принудительность недоказуема одним вызовом, п. 6.4).

### В.2 Поиск

```
html.duckduckgo.com/html/?q=курс+доллара+рубля → HTTP 200, 34306 bytes, 1.6 s
snippet#1: «Центральный банк Российской Федерации установил с 18.12.2026 следующие курсы…»
title #2: «Курс доллара к рублю, котировки USD RUB - Investing.com»
href    : //duckduckgo.com/l/?uddg=https%3A%2F%2Fcbr.ru%2Fcurrency_base%2Fdaily%2F&rut=65e6…
lite.duckduckgo.com/lite/?q=…                → HTTP 202, 15061 bytes
   тело: anomaly.js?sv=lite&cc=botnet&ti=1797586854 … anomaly-modal__mask   ← антибот, НЕ выдача
duckduckgo.com/html/?q=test                  → HTTP 302 → https://html.duckduckgo.com/html/?q=test (200)
api.duckduckgo.com/?q=Telegram&format=json   → HTTP 200, AbstractText:"", Answer:""   ← IAD пусто
```
(Полный HTML ddg-html сохранён: `/tmp/opencode/ddg-html.html` — регресс-тест парсера.)

### В.3 `reasoning_effort` и ставки токенов (та же «7*8», max_tokens=600)

| запрос | completion | reasoning | content |
|---|---|---|---|
| baseline (без параметра) | 55 | 50 | `"\n\n56"` |
| `"reasoning_effort":"none"` | **3** | **0** | `"56"` |
| `"chat_template_kwargs":{"enable_thinking":false}` | 3 | 0 | `"56"` |

Persona-проверка (приветствие в чат): `none` ⇒ 35 токенов, in-character ответ; `low` ⇒ 198 (reasoning 127), тоже годно — отсюда policy п. 6.3.

### В.4 Wikipedia ru (только с форсированным IPv4)

```
curl   … ru.wikipedia.org/api/rest_v1/… → HTTP 000 (timeout 30 s)     ← DNS+AAAA без маршрута
curl -4 … ru.wikipedia.org/api/rest_v1/page/summary/Совы → HTTP 200, 3249 b
   {"title":"Совообразные", "type":"standard", …}
curl -4 … w/api.php?action=query&list=search&srsearch=Совы …
   try1: HTTP 200 in 0.38 s   try2: timeout 20 s   ← нестабильно, отсюда роль «фолбэка-2»
```

### В.5 Scratch-сборка стека

`/tmp/opencode/stackcheck` (полный стек п. 2.2, teloxide без default-фич с `rustls`, rusqlite **0.43** + rusqlite_migration 2.9): `cargo check` — `Finished dev profile … in 16.03s`, exit 0; `grep -c 'name = "openssl' Cargo.lock` → **0**; `cargo tree -i openssl-sys` → «did not match any packages». Проба с rusqlite 0.44 была отклонена resolver'ом (`failed to select a version for libsqlite3-sys … links="sqlite3"`, rusqlite_migration тянет ^0.43) — отсюда фиксация 0.43.

### В.6 Telegram

getMe с `--resolve api.telegram.org:443:149.154.167.220` — `ok:true`, `@test_bot`, id `1234567890` (протокол §2); напрямую по DNS — таймаут.
