//! Обёртка над teloxide-ботом (§3): кэш getMe, trait отправки (мок в тестах),
//! markdown-нормализация и чанкование — порт `logic.js:653-724`, typing-heartbeat
//! 4 с / аварийный стоп 20 с — порт `logic.js:124-160`.

pub mod security;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context as _;
use teloxide::net::Download as _;
use teloxide::payloads::{
    SendAudioSetters, SendChatActionSetters, SendDocumentSetters, SendMessageSetters,
    SendPhotoSetters, SendVideoSetters, SendVoiceSetters, SetMessageReactionSetters,
};
use teloxide::prelude::Requester;
use teloxide::types::{
    ChatAction, ChatId, LinkPreviewOptions, MessageId, ParseMode, ReactionType, ReplyParameters,
    ThreadId,
};
use teloxide::Bot;
use tokio::task::JoinHandle;

use fancy_regex::Regex;

/// Сообщение «наружу»: чат, опциональные топик и реплай, markdown по желанию.
#[derive(Debug, Clone)]
pub struct OutMsg {
    pub chat_id: i64,
    pub thread: Option<i32>,
    pub reply_to: Option<i64>,
    pub text: String,
    pub markdown: bool,
}

/// Вид исходящего медиа (контракт ATTACH). Гифы сюда не доходят: attach.rs
/// заранее превращает их в Document (боты animation не аплоадят).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
    Audio,
    Voice,
    Document,
}

/// Медиа «наружу»: байты из памяти (fs-доступ на аутгоуне не светится), вид,
/// необязательная подпись (caption ≤1024) и имя файла для Bot API.
#[derive(Debug, Clone)]
pub struct OutMedia {
    pub chat_id: i64,
    pub thread: Option<i32>,
    pub reply_to: Option<i64>,
    pub bytes: Vec<u8>,
    pub kind: MediaKind,
    pub caption: Option<String>,
    pub name: Option<String>,
}

/// Имя файла по умолчанию, когда аттач пришёл без имени: Telegram требует
/// filename в multipart, содержимое он нюхает сам.
fn default_media_name(kind: MediaKind) -> String {
    match kind {
        MediaKind::Photo => "photo.jpg",
        MediaKind::Video => "video.mp4",
        MediaKind::Audio => "audio.mp3",
        MediaKind::Voice => "voice.ogg",
        MediaKind::Document => "document.bin",
    }
    .to_string()
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Абстракция отправки: боевая реализация — teloxide, в интеграционных тестах —
/// накопитель сообщений. `send` возвращает message id доставленного сообщения
/// (для записи ответа бота в ленту). `self: Arc<Self>` — объектная безопасность
/// без внешних крейтов.
pub trait TgSender: Send + Sync {
    fn send(self: Arc<Self>, m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>>;
    fn typing(self: Arc<Self>, chat_id: i64, thread: Option<i32>) -> BoxFuture<()>;
    /// getFile + скачивание содержимого (медиа-ветка §5.2). Проверяет лимит по
    /// метаданным файла, чтобы не качать 20-мегабайтные хвосты впустую.
    fn fetch_file(self: Arc<Self>, file_id: String, max_bytes: u64) -> BoxFuture<anyhow::Result<Vec<u8>>>;
    /// Реакция-эмодзи (M3, 7%-ветка). Ошибку глотает вызывающий — как `catch {}` у Сыча.
    fn set_reaction(self: Arc<Self>, chat_id: i64, message_id: i64, emoji: String) -> BoxFuture<anyhow::Result<()>>;
    /// Выйти из чата (security-протокол M3). Ошибка — только лог.
    fn leave_chat(self: Arc<Self>, chat_id: i64) -> BoxFuture<()>;
    /// Статус юзера в чате строчкой: creator|administrator|member|restricted|left|kicked.
    fn get_chat_member_status(self: Arc<Self>, chat_id: i64, user_id: i64) -> BoxFuture<anyhow::Result<String>>;
    /// Отправка медиа «наружу» (контракт ATTACH): фото/видео/аудио/голосовые/
    /// документы из памяти. Ошибку возвращаем наружу — вызывающий ответит
    /// in-character и цикл не оборвётся.
    fn send_media(self: Arc<Self>, m: OutMedia) -> BoxFuture<anyhow::Result<()>>;
}

/// Бот + кэшированный профиль из getMe. botId у Сыча брался из префикса токена
/// (config.js:20); здесь честнее — берём его у самого Telegram на старте.
pub struct Tg {
    pub bot: Bot,
    pub me: teloxide::types::User,
}

/// Боевая реализация TgSender.
pub struct TgSenderImpl {
    pub bot: Bot,
}

impl TgSender for TgSenderImpl {
    // teloxide считает Markdown deprecated (рекомендует V2), но Сыч годами жил именно
    // на legacy-Markdown с raw-fallback — сохраняем поведение, а не совет компилятора.
    #[allow(deprecated)]
    fn send(self: Arc<Self>, m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>> {
        Box::pin(async move {
            let mut req = self.bot.send_message(ChatId(m.chat_id), m.text.clone());
            if m.markdown {
                req = req.parse_mode(ParseMode::Markdown);
            }
            if let Some(t) = m.thread {
                req = req.message_thread_id(ThreadId(MessageId(t)));
            }
            if let Some(r) = m.reply_to {
                req = req.reply_parameters(ReplyParameters::new(MessageId(r as i32)));
            }
            // Отключаем авто-превью ссылок — у Сыча disable_web_page_preview: true.
            req = req.link_preview_options(LinkPreviewOptions {
                is_disabled: true,
                url: None,
                prefer_small_media: false,
                prefer_large_media: false,
                show_above_text: false,
            });
            match req.await {
                Ok(sent) => Ok(Some(sent.id.0 as i64)),
                Err(e) => Err(anyhow::Error::new(e).context("sendMessage не ушёл")),
            }
        })
    }

    fn typing(self: Arc<Self>, chat_id: i64, thread: Option<i32>) -> BoxFuture<()> {
        Box::pin(async move {
            let mut req = self
                .bot
                .send_chat_action(ChatId(chat_id), ChatAction::Typing);
            if let Some(t) = thread {
                req = req.message_thread_id(ThreadId(MessageId(t)));
            }
            // Ошибку глотаем: heartbeat — косметика (как .catch(() => {}) у Сыча).
            let _ = req.await;
        })
    }

    fn fetch_file(self: Arc<Self>, file_id: String, max_bytes: u64) -> BoxFuture<anyhow::Result<Vec<u8>>> {
        Box::pin(async move {
            // Порт getFileLink+axios(arraybuffer) из ветки медиа (logic.js:503-560).
            let file = self
                .bot
                .get_file(teloxide::types::FileId(file_id))
                .await
                .context("getFile не удался")?;
            // teloxide подставляет u32::MAX, когда размера в метаданных нет, —
            // тогда проверку пропускаем (как и Сыч: undefined > лимита == false).
            if file.meta.size != u32::MAX && file.meta.size as u64 > max_bytes {
                anyhow::bail!("файл {} байт не влезает в лимит {max_bytes}", file.meta.size);
            }
            let mut buf: Vec<u8> = Vec::new();
            self.bot
                .download_file(&file.path, &mut buf)
                .await
                .context("скачивание файла не удалось")?;
            Ok(buf)
        })
    }

    fn set_reaction(self: Arc<Self>, chat_id: i64, message_id: i64, emoji: String) -> BoxFuture<anyhow::Result<()>> {
        Box::pin(async move {
            self.bot
                .set_message_reaction(ChatId(chat_id), MessageId(message_id as i32))
                .reaction(vec![ReactionType::Emoji { emoji }])
                .await
                .context("setMessageReaction не ушёл")?;
            Ok(())
        })
    }

    fn leave_chat(self: Arc<Self>, chat_id: i64) -> BoxFuture<()> {
        Box::pin(async move {
            match self.bot.leave_chat(ChatId(chat_id)).await {
                Ok(_) => tracing::info!("вышел из чата {chat_id}"),
                Err(e) => tracing::warn!("leave_chat({chat_id}) не прошёл: {e}"),
            }
        })
    }

    fn get_chat_member_status(self: Arc<Self>, chat_id: i64, user_id: i64) -> BoxFuture<anyhow::Result<String>> {
        Box::pin(async move {
            let m = self
                .bot
                .get_chat_member(ChatId(chat_id), teloxide::types::UserId(user_id.unsigned_abs()))
                .await
                .context("getChatMember не прошёл")?;
            // Имена — ровно как в ответе Bot API (JS-Сыч сравнивал строки статуса).
            let s = match m.status() {
                teloxide::types::ChatMemberStatus::Owner => "creator",
                teloxide::types::ChatMemberStatus::Administrator => "administrator",
                teloxide::types::ChatMemberStatus::Member => "member",
                teloxide::types::ChatMemberStatus::Restricted => "restricted",
                teloxide::types::ChatMemberStatus::Left => "left",
                teloxide::types::ChatMemberStatus::Banned => "kicked",
            };
            Ok(s.to_string())
        })
    }

    fn send_media(self: Arc<Self>, m: OutMedia) -> BoxFuture<anyhow::Result<()>> {
        Box::pin(async move {
            // InputFile из памяти: fs-фича teloxide не нужна (и не включается),
            // multipart тащит сам teloxide-core через reqwest.
            let name =
                m.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| default_media_name(m.kind));
            // Копия имени — для лога: file_name забирает String себе ('static).
            let shown = name.clone();
            let file = teloxide::types::InputFile::memory(m.bytes).file_name(name);
            let chat = ChatId(m.chat_id);
            // У каждого Send* свой тип запроса, поэтому общие сеттеры — макросом.
            // Caption уходит без parse_mode: markdown в подписи ломает entity-парсер,
            // а текст ответа к этому моменту уже доставлен отдельно.
            macro_rules! send {
                ($req:expr, $what:literal) => {{
                    let mut req = $req;
                    if let Some(c) = m.caption.clone() {
                        req = req.caption(c);
                    }
                    if let Some(t) = m.thread {
                        req = req.message_thread_id(ThreadId(MessageId(t)));
                    }
                    if let Some(r) = m.reply_to {
                        req = req.reply_parameters(ReplyParameters::new(MessageId(r as i32)));
                    }
                    // Bot API всегда возвращает доставленное сообщение — заводим
                    // его id в info-лог: по нему проверяют приёмку live-тесты
                    // (--ignored) и разбирают инциденты «долетело/не долетело».
                    let sent = req.await.with_context(|| $what.to_string())?;
                    tracing::info!(
                        "медиа {:?} «{shown}» доставлено в чат {}, message_id={}",
                        m.kind, m.chat_id, sent.id.0
                    );
                    Ok::<(), anyhow::Error>(())
                }};
            }
            match m.kind {
                MediaKind::Photo => send!(self.bot.send_photo(chat, file), "SendPhoto не ушёл")?,
                MediaKind::Video => send!(self.bot.send_video(chat, file), "SendVideo не ушёл")?,
                MediaKind::Audio => send!(self.bot.send_audio(chat, file), "SendAudio не ушёл")?,
                MediaKind::Voice => send!(self.bot.send_voice(chat, file), "SendVoice не ушёл")?,
                MediaKind::Document => {
                    send!(self.bot.send_document(chat, file), "SendDocument не ушёл")?
                }
            }
            Ok(())
        })
    }
}

/// Доставка медиа с страховкой из лид-брифа §4: сбой SendAudio/SendVideo — повторить
/// тот же файл документом (Telegram придирчив к контейнерам аудио/видео).
/// Остальные виды и повторный сбой — ошибка наружу, вызывающий ответит
/// persona-текстом media_send_failed.
pub async fn send_media_retry(tg: &Arc<dyn TgSender>, m: OutMedia) -> anyhow::Result<()> {
    if !matches!(m.kind, MediaKind::Audio | MediaKind::Video) {
        return tg.clone().send_media(m).await;
    }
    // Клон только для потенциального повтора (не больше лимита медиа, разово).
    let mut fallback = m.clone();
    fallback.kind = MediaKind::Document;
    // Имя без хвоста оригинала было бы «document.bin» — оставляем понятное расширение.
    if fallback.name.is_none() {
        fallback.name = Some(default_media_name(m.kind));
    }
    match tg.clone().send_media(m.clone()).await {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::warn!("{kind:?} не ушёл ({e:#}), повторяю документом", kind = m.kind);
            tg.clone().send_media(fallback).await
        }
    }
}

#[cfg(test)]
pub mod stubs {
    use super::*;

    /// Заглушка отправки для тестов, которым отправка неинтересна (досье, поиск).
    pub struct NullSender;

    impl TgSender for NullSender {
        fn send(self: Arc<Self>, _m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>> {
            Box::pin(async { Ok(Some(1)) })
        }
        fn typing(self: Arc<Self>, _chat_id: i64, _thread: Option<i32>) -> BoxFuture<()> {
            Box::pin(async {})
        }
        fn fetch_file(self: Arc<Self>, _file_id: String, _max: u64) -> BoxFuture<anyhow::Result<Vec<u8>>> {
            Box::pin(async { anyhow::bail!("в NullSender файлов нет") })
        }
        fn set_reaction(self: Arc<Self>, _: i64, _: i64, _: String) -> BoxFuture<anyhow::Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn leave_chat(self: Arc<Self>, _: i64) -> BoxFuture<()> {
            Box::pin(async {})
        }
        fn get_chat_member_status(self: Arc<Self>, _: i64, _: i64) -> BoxFuture<anyhow::Result<String>> {
            Box::pin(async { anyhow::bail!("в NullSender нет чат-мемберов") })
        }
        fn send_media(self: Arc<Self>, _m: OutMedia) -> BoxFuture<anyhow::Result<()>> {
            Box::pin(async { anyhow::bail!("в NullSender медиа не шлются") })
        }
    }
}

// ---------- Markdown-нормализация ----------

/// Порт форматирования logic.js:659-679: заголовки `# …` → `*ЗАГОЛОВОК*`,
/// `**…**`/`__…__` → `*…*`, списки `*`/`-` → `•`, схлопывание 3+ переводов строк.
/// MarkdownV2 не берём: LLM ломает балансировку, у Сыча тот же worked-around
/// с аварийной отправкой без parse_mode.
pub fn normalize_markdown(src: &str) -> String {
    static CACHE: std::sync::OnceLock<[Regex; 5]> = std::sync::OnceLock::new();
    let [re_head, re_bold, re_under, re_bullets, re_blanks] =
        CACHE.get_or_init(|| {
            [
                Regex::new(r"(?m)^#{1,6}[ \t]*(.+?)[ \t]*$").unwrap(),
                Regex::new(r"\*\*([\s\S]+?)\*\*").unwrap(),
                Regex::new(r"__([\s\S]+?)__").unwrap(),
                Regex::new(r"(?m)^([ \t]*)[*\-][ \t]+").unwrap(),
                Regex::new(r"\n{3,}").unwrap(),
            ]
        });

    let out = re_head
        .replace_all(src, |c: &fancy_regex::Captures<'_, str>| {
            format!("\n*{}*", c[1].to_uppercase())
        })
        .to_string();
    let out = re_bold.replace_all(&out, "*$1*").to_string();
    let out = re_under.replace_all(&out, "*$1*").to_string();
    let out = re_bullets.replace_all(&out, "$1• ").to_string();
    re_blanks.replace_all(&out, "\n\n").to_string()
}

/// Лимит антиспам-обрезки и хвост — дословно logic.js:686-688.
pub const TOTAL_LIMIT: usize = 8500;
pub const CHUNK_LIMIT: usize = 4000;

/// Обрезка длинного ответа с фирменным хвостом «я устал».
pub fn cap_total(text: &str) -> String {
    if text.chars().count() <= TOTAL_LIMIT {
        return text.to_string();
    }
    let head: String = text.chars().take(TOTAL_LIMIT).collect();
    format!("{head}\n\n...[обсуждение слишком длинное, я устал]...")
}

/// Жёсткая нарезка по ≤4000 символов — порт `match(/[\s\S]{1,4000}/g)`
/// (жёстко по символам, как в JS; UTF-8 границы не рвём — итератор по chars).
pub fn chunk_chars(text: &str, limit: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if current.chars().count() >= limit {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Отправка ответа: нормализация → обрезка → чанки с Markdown; при любой ошибке
/// API — аварийный повтор СЫРЫМ текстом (оригиналом) без parse_mode
/// (logic.js:708-724). Возвращает id последнего доставленного сообщения.
pub async fn send_chunked(
    tg: &Arc<dyn TgSender>,
    chat_id: i64,
    thread: Option<i32>,
    reply_to: Option<i64>,
    raw: &str,
) -> anyhow::Result<Option<i64>> {
    let formatted = cap_total(&normalize_markdown(raw));
    let mut last_id = None;
    let mut failed: Option<anyhow::Error> = None;
    for chunk in chunk_chars(&formatted, CHUNK_LIMIT) {
        let r = tg
            .clone()
            .send(OutMsg {
                chat_id,
                thread,
                reply_to,
                text: chunk,
                markdown: true,
            })
            .await;
        match r {
            Ok(id) => last_id = id.or(last_id),
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    if let Some(e) = failed {
        tracing::warn!("Markdown-отправка не прошла ({e:#}), дублирую сырым текстом");
        let mut last_raw = None;
        for chunk in chunk_chars(raw, CHUNK_LIMIT) {
            match tg
                .clone()
                .send(OutMsg {
                    chat_id,
                    thread,
                    reply_to,
                    text: chunk,
                    markdown: false,
                })
                .await
            {
                Ok(id) => last_raw = id.or(last_raw),
                Err(e2) => {
                    // FATAL SEND ERROR: даже аварийная не ушла — лог, не паника (порт).
                    tracing::error!("и сырая отправка сдохла: {e2:#}");
                    break;
                }
            }
        }
        return Ok(last_raw);
    }
    Ok(last_id)
}

// ---------- Typing-heartbeat ----------

/// Индикатор «печатает»: первый сигнал сразу, далее каждые 4 с, аварийный стоп
/// через 20 с (порт logic.js:139-160). Остановка — `stop()` или `Drop`.
pub struct TypingGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TypingGuard {
    pub fn start(tg: Arc<dyn TgSender>, chat_id: i64, thread: Option<i32>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_task = stop.clone();
        let handle = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(20);
            tg.clone().typing(chat_id, thread).await; // первый — сразу
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(4));
            interval.tick().await; // первый tick мгновенный — пропускаем
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if stop_task.load(Ordering::Relaxed) {
                            break;
                        }
                        tg.clone().typing(chat_id, thread).await;
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        // «ПРЕДОХРАНИТЕЛЬ»: дольше 20 с печатать не должны.
                        tracing::debug!("typing safety: принудительная остановка в {chat_id}");
                        break;
                    }
                }
            }
        });
        Self { stop, handle: Some(handle) }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

impl Drop for TypingGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_normalization_ports_sych_rules() {
        // Заголовки → *ВЕРХНИМ*, ** → *, __ → *, списки → •, пустые строки → одна.
        let src = "## Заголовок\n**жирный** и __подчёркнутый__\n* пункт один\n- пункт два\n\n\n\nхвост";
        let out = normalize_markdown(src);
        assert!(out.contains("*ЗАГОЛОВОК*"), "{out}");
        assert!(out.contains("*жирный*"));
        assert!(!out.contains("**жирный**"));
        assert!(out.contains("*подчёркнутый*"));
        assert!(out.contains("• пункт один"));
        assert!(out.contains("• пункт два"));
        assert!(!out.contains("\n\n\n"));
        // Многострочный жирный: [\s\S]+? как в JS.
        assert_eq!(normalize_markdown("**раз\nдва**"), "*раз\nдва*");
    }

    #[test]
    fn total_cap_appends_tired_tail() {
        let long = "а".repeat(9000);
        let capped = cap_total(&long);
        assert!(capped.chars().count() > TOTAL_LIMIT);
        assert!(capped.ends_with("я устал]..."));
        assert_eq!(cap_total("коротко"), "коротко");
    }

    #[test]
    fn chunking_hard_split_like_js() {
        let text = "б".repeat(9500);
        let chunks = chunk_chars(&text, CHUNK_LIMIT);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].chars().count(), 4000);
        assert_eq!(chunks[2].chars().count(), 1500);
        assert_eq!(chunk_chars("", 10), Vec::<String>::new());
        // UTF-8 режется по символам, а не байтам — битых границ нет.
        let cyr = "ю".repeat(10);
        let ch = chunk_chars(&cyr, 3);
        assert_eq!(
            ch.iter().map(|c| c.chars().count()).collect::<Vec<_>>(),
            vec![3, 3, 3, 1]
        );
    }

    #[tokio::test]
    async fn send_chunked_falls_back_to_raw() {
        use tokio::sync::Mutex;
        struct FlakyMarkdown {
            attempts: Mutex<usize>,
            log: Mutex<Vec<OutMsg>>,
        }
        impl TgSender for FlakyMarkdown {
            fn send(self: Arc<Self>, m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>> {
                Box::pin(async move {
                    let mut a = self.attempts.lock().await;
                    *a += 1;
                    let n = *a;
                    self.log.lock().await.push(m);
                    if n == 1 {
                        Err(anyhow::anyhow!("400 can't parse entities"))
                    } else {
                        Ok(Some(n as i64))
                    }
                })
            }
            fn typing(self: Arc<Self>, _: i64, _: Option<i32>) -> BoxFuture<()> {
                Box::pin(async {})
            }
            fn fetch_file(self: Arc<Self>, _: String, _: u64) -> BoxFuture<anyhow::Result<Vec<u8>>> {
                Box::pin(async { anyhow::bail!("файлов нет") })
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
            fn send_media(self: Arc<Self>, _m: OutMedia) -> BoxFuture<anyhow::Result<()>> {
                Box::pin(async { Ok(()) })
            }
        }
        let flaky = Arc::new(FlakyMarkdown {
            attempts: Mutex::new(0),
            log: Mutex::new(Vec::new()),
        });
        let tg: Arc<dyn TgSender> = flaky.clone();
        let id = send_chunked(&tg, 1, None, Some(9), "**привет** мир")
            .await
            .unwrap();
        assert!(id.is_some());
        let log = flaky.log.lock().await;
        assert_eq!(log.len(), 2, "сначала markdown-попытка, затем сырой повтор");
        assert!(log[0].markdown, "первый заход — с Markdown");
        assert!(!log[1].markdown, "второй заход — без parse_mode");
        assert_eq!(log[1].text, "**привет** мир", "сырой вариант — оригинал без нормализации");
    }

    #[tokio::test]
    async fn send_media_retry_falls_back_to_document() {
        use tokio::sync::Mutex;
        /// Ловит виды/имена и валит запрошенные.
        struct KindTg {
            fail: Vec<MediaKind>,
            log: Mutex<Vec<(MediaKind, String)>>,
        }
        impl TgSender for KindTg {
            fn send(self: Arc<Self>, _m: OutMsg) -> BoxFuture<anyhow::Result<Option<i64>>> {
                Box::pin(async { Ok(Some(1)) })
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
            fn send_media(self: Arc<Self>, m: OutMedia) -> BoxFuture<anyhow::Result<()>> {
                Box::pin(async move {
                    let name = m.name.unwrap_or_else(|| "—".into());
                    self.log.lock().await.push((m.kind, name));
                    if self.fail.contains(&m.kind) {
                        anyhow::bail!("400 chat write failed: invalid {kind:?}", kind = m.kind);
                    }
                    Ok(())
                })
            }
        }
        let media = |kind: MediaKind| OutMedia {
            chat_id: 1,
            thread: Some(7),
            reply_to: None,
            bytes: vec![1, 2, 3],
            kind,
            caption: Some("подпись".into()),
            name: None,
        };
        // Аудио упало — повтор документом, имя fallback сохраняет mp3-расширение.
        let ktg = Arc::new(KindTg { fail: vec![MediaKind::Audio], log: Mutex::new(vec![]) });
        let tg: Arc<dyn TgSender> = ktg.clone();
        send_media_retry(&tg, media(MediaKind::Audio)).await.unwrap();
        let log = ktg.log.lock().await.clone();
        assert_eq!(
            log,
            vec![
                (MediaKind::Audio, "—".to_string()),
                (MediaKind::Document, "audio.mp3".to_string()),
            ],
            "после сбоя аудио тот же файл уходит документом"
        );
        // Успешное аудио не дублируется документом.
        let ktg = Arc::new(KindTg { fail: vec![], log: Mutex::new(vec![]) });
        let tg: Arc<dyn TgSender> = ktg.clone();
        send_media_retry(&tg, media(MediaKind::Audio)).await.unwrap();
        assert_eq!(ktg.log.lock().await.len(), 1, "повтора нет, когда первое ушло");
        // Voice не ретраится: ошибка идёт наружу.
        let ktg = Arc::new(KindTg { fail: vec![MediaKind::Voice], log: Mutex::new(vec![]) });
        let tg: Arc<dyn TgSender> = ktg.clone();
        assert!(send_media_retry(&tg, media(MediaKind::Voice)).await.is_err());
        assert_eq!(ktg.log.lock().await.len(), 1, "для voice повтор документом не делаем");
    }
}
