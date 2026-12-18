//! `processMessage` — полная цепочка решений по сообщению (архитектура §5,
//! порт `logic.js:105-744`). Порядок узлов = порядок Сыча, ветки M2/M3 помечены
//! явно и пока проваливаются в общий ответ.

use std::sync::Arc;

use chrono::Utc;
use teloxide::types::Message;
use tracing::Instrument;

use crate::config::Config;
use crate::llm::roles::{self, AnswerCtx};
use crate::llm::Llm;
use crate::persona;
use crate::stats;
use crate::store::{Ingested, Store};
use crate::tg::{self, OutMsg, TgSender};
use crate::triggers;

/// Всё, что нужно конвейеру: конфиг, БД, LLM, отправка, id бота из getMe.
pub struct Ctx {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub llm: Arc<dyn Llm>,
    pub tg: Arc<dyn TgSender>,
    pub bot_user_id: i64,
}

/// Возраст сообщения, после которого оно «старьё» и игнорируется — порт index.js:70-72
/// (защита от «эха» при рестарте; дедуп по UNIQUE закрывает длинный простой).
const STALE_SECONDS: i64 = 120;

/// mainChat получает последние 20 сообщений (ai.js:215), YES/NO-гейт — 15 (logic.js:468).
const HISTORY_FOR_PROMPT: usize = 20;
const HISTORY_FOR_GATE: usize = 15;

/// Обработка одного Telegram-сообщения. Все ошибки — в лог, наружу не паникуем.
pub async fn process_message(ctx: Arc<Ctx>, msg: Message) {
    let chat_id = msg.chat.id.0;
    let message_id = msg.id.0;
    let user_id = msg.from.as_ref().map(|u| u.id.0 as i64);
    let span = tracing::info_span!("msg", chat_id, message_id, user_id);
    async move {
        if let Err(e) = inner(&ctx, msg).await {
            tracing::error!("конвейер не дошёл до конца: {e:#}");
        }
    }
    .instrument(span)
    .await;
}

/// Нормализация топика: жёсткая, как logic.js:109-114 — либо thread у сообщения,
/// либо thread у сообщения-родителя, иначе 'general'.
fn thread_of(msg: &Message) -> Option<i32> {
    msg.thread_id
        .or_else(|| msg.reply_to_message().and_then(|r| r.thread_id))
        .map(|t| t.0.0)
}

fn topic_key_of(msg: &Message) -> String {
    thread_of(msg)
        .map(|t| t.to_string())
        .unwrap_or_else(|| "general".to_string())
}

// Тип медиа — значения колонки messages.media_kind (§4.2); см. detect_media_kind.

fn chat_kind_str(msg: &Message) -> &'static str {
    // teloxide 0.17 прянет kind за аксессорами — пользуемся ими, как рекомендует крейт.
    let chat = &msg.chat;
    if chat.is_private() {
        "private"
    } else if chat.is_supergroup() {
        "supergroup"
    } else if chat.is_group() {
        "group"
    } else if chat.is_channel() {
        "channel"
    } else {
        "group"
    }
}

async fn inner(ctx: &Arc<Ctx>, msg: Message) -> anyhow::Result<()> {
    let chat_id = msg.chat.id.0;
    let message_id = msg.id.0 as i64;

    // [1] Старьё выбрасываем ДО всего остального.
    let now = Utc::now().timestamp();
    if msg.date.timestamp() < now - STALE_SECONDS {
        tracing::debug!("сообщение старше 2 минут — игнор");
        return Ok(());
    }

    let thread = thread_of(&msg);
    let topic_key = topic_key_of(&msg);
    let text = msg.text().or(msg.caption()).unwrap_or_default().to_string();
    let clean_lower = text.to_lowercase();
    let is_command = text.trim_start().starts_with('/');
    let media_kind = detect_media_kind(&msg);
    let has_media = media_kind.is_some();
    let voice_like = matches!(media_kind, Some("voice") | Some("audio"));

    // [2] Инжест + дедупликация: повторный update не обрабатывается вторично (§5.2).
    let ing = Ingested {
        message_id,
        chat_id,
        topic_key: topic_key.clone(),
        user_id: msg.from.as_ref().map(|u| u.id.0 as i64),
        username: msg.from.as_ref().and_then(|u| u.username.as_deref()).map(|u| u.to_lowercase()),
        first_name: msg.from.as_ref().map(|u| u.first_name.clone()).unwrap_or_default(),
        chat_kind: chat_kind_str(&msg).to_string(),
        chat_title: Some(chat_title_of(&msg)),
        text: text.clone(),
        media_kind: media_kind.map(str::to_string),
        reply_to_message_id: msg.reply_to_message().map(|r| r.id.0 as i64),
        created_at: msg.date.timestamp(),
        is_command,
    };
    if !ctx.store.ingest(ing).await? {
        tracing::debug!("дубликат update — закрываем без обработки");
        return Ok(());
    }

    // [9→M1] Войсы/аудио: persona-заглушка вместо молчания (§1; M4 заменит транскриптом).
    // Как у Сыча, отвечаем до проверки мута (logic.js:241-290).
    if voice_like {
        tracing::info!("войс/аудио → заглушка");
        let _ = ctx
            .tg
            .clone()
            .send(OutMsg {
                chat_id,
                thread,
                reply_to: Some(message_id),
                text: persona::voice_stub(),
                markdown: false,
            })
            .await?;
        return Ok(());
    }

    // Пусто и медиа нет — не с чем работать (logic.js:293).
    if text.is_empty() && !has_media {
        return Ok(());
    }

    // [13] Slash-команды — работают и в замученных топиках (проверка мута после них).
    if let Some(cmd) = triggers::command_of(&text) {
        // Some(()) — команда съедена; None — не наша slash-строка, идём дальше
        // как с текстом (так же ведёт себя конвейер Сыча: неизвестные команды
        // проваливались в общую ветку).
        if handle_command(ctx, &msg, &cmd, chat_id, thread).await.is_some() {
            return Ok(());
        }
    }

    // [14] СТРОГАЯ проверка мута: после команд, полный игнор любого остального текста.
    if ctx.store.is_muted(chat_id, &topic_key).await? {
        tracing::debug!("топик {topic_key} замучен — игнор");
        return Ok(());
    }

    // [6] Обращение: триггер-слово ИЛИ реплай на сообщение бота.
    let reply_to_bot = msg
        .reply_to_message()
        .and_then(|r| r.from.as_ref())
        .map(|u| u.id.0 as i64 == ctx.bot_user_id)
        .unwrap_or(false);
    let is_direct = triggers::has_trigger_word(&text) || reply_to_bot;

    // [15] Индикатор «печатает» — заводим заранее, как Сыч при обращении.
    let mut typing: Option<tg::TypingGuard> = if is_direct {
        Some(tg::TypingGuard::start(ctx.tg.clone(), chat_id, thread))
    } else {
        None
    };

    // [16] История — из messages (переживает рестарт); в промпт пойдёт последняя 20-ка.
    let history = ctx
        .store
        .history(chat_id, &topic_key, ctx.cfg.context_size)
        .await?;
    let history_block = format_history(&history, HISTORY_FOR_PROMPT);

    // [17] Точная строка «сыч стата/статистика» — репорт из llm_calls (M1).
    if triggers::is_stats_request(&clean_lower) {
        let report = stats::render(&ctx.store.stats_today().await?);
        tracing::info!("сыч стата отправлена");
        ctx.tg
            .clone()
            .send(OutMsg {
                chat_id,
                thread,
                reply_to: Some(message_id),
                text: report,
                markdown: true,
            })
            .await?;
        return Ok(());
    }

    // [18-19] Остальные триггеры Сыча: распознаны реестром, обработчики — M2/M3.
    let detected = triggers::detect(&clean_lower, is_direct);
    for t in &detected {
        match t {
            triggers::Trigger::Remind => {
                // TODO(M3): json::<Reminder>(parseReminder A.10) + INSERT reminders.
                tracing::debug!("триггер «напомни» — обработчик в M3, уходит в общий ответ");
            }
            triggers::Trigger::About(_) => {
                // TODO(M2): поиск профиля + profileDescription (A.8).
                tracing::debug!("триггер «расскажи про» — досье в M2, уходит в общий ответ");
            }
            triggers::Trigger::Coin | triggers::Trigger::Number(..) | triggers::Trigger::Who => {
                // TODO(M3): монетка/число/«кто из нас» + flavor (A.9).
                tracing::debug!("развлекательный триггер — в M3, уходит в общий ответ");
            }
            triggers::Trigger::Stata => {} // обработан выше
        }
    }

    // [20] Решение отвечать: обращение → всегда; иначе жребий p и YES/NO-гейт.
    let mut should_answer = is_direct;
    if !should_answer
        && text.chars().count() > 10
        && rand::random::<f64>() < ctx.cfg.p_prob
    {
        let gate_block = format_history(&history, HISTORY_FOR_GATE);
        should_answer = roles::yes_no(
            &ctx.llm,
            crate::llm::Role::ShouldAnswer,
            crate::llm::prompts::should_answer(&gate_block),
            Some(chat_id),
        )
        .await;
        tracing::info!(should_answer, "жребий сыгран, гейт решил");
    }

    // [21] Реакции 7% — M3 (там же allowlist ~70 emoji и setMessageReaction).
    if !should_answer {
        return Ok(());
    }

    // Медиа с обращением: в M1 vision нет — честная заглушка вместо кривого пустого ответа.
    if text.is_empty() && has_media {
        ctx.tg
            .clone()
            .send(OutMsg {
                chat_id,
                thread,
                reply_to: Some(message_id),
                text: persona::media_stub(),
                markdown: false,
            })
            .await?;
        return Ok(());
    }

    // [22] Ответ.
    if typing.is_none() {
        typing = Some(tg::TypingGuard::start(ctx.tg.clone(), chat_id, thread));
    }

    let reply_text = msg
        .reply_to_message()
        .and_then(|r| r.text().or(r.caption()).map(str::to_string));

    let answer_ctx = AnswerCtx {
        chat_id,
        sender_name: &msg.from.as_ref().map(|u| u.first_name.clone()).unwrap_or_else(|| "Unknown".into()),
        text: &text,
        reply_text: reply_text.as_deref(),
        spontaneous: !is_direct,
        history_block: &history_block,
        // TODO(M2): спец-инструкция + досье (ai.js:225-235).
        personal_info: "",
    };

    let reply = match roles::answer(&ctx.llm, &ctx.cfg, &answer_ctx).await {
        Ok(text) => text,
        Err(crate::llm::LlmError::Empty) => {
            tracing::error!("LLM вернула пустоту");
            report_admin(ctx, chat_id, "⚠️ LLM вернула пустую строку").await;
            persona::error_reply("503 overloaded")
        }
        Err(e) => {
            tracing::error!("LLM упала: {e:#}");
            report_admin(ctx, chat_id, &format!("LLM упала: {e:#}")).await;
            persona::error_reply(&e.to_string())
        }
    };

    let sent_id = tg::send_chunked(&ctx.tg, chat_id, thread, Some(message_id), &reply).await?;
    if let Some(mid) = sent_id {
        // Ответ бота — в ту же ленту: история строится из messages.
        ctx.store
            .append_bot_reply(chat_id, &topic_key, Some(mid), &reply)
            .await?;
        tracing::info!("ответ отправлен ({} симв.)", reply.chars().count());
    }
    // TODO(M2): рефлекс analyzeImmediate после отправленного ответа (fire-and-forget).

    drop(typing);
    Ok(())
}

/// Служебный репорт админу в личку; без ADMIN_USER_ID — только лог (деградация §10).
async fn report_admin(ctx: &Ctx, chat_id: i64, what: &str) {
    match ctx.cfg.admin_user_id {
        Some(admin) => {
            let _ = ctx
                .tg
                .clone()
                .send(OutMsg {
                    chat_id: admin,
                    thread: None,
                    reply_to: None,
                    text: format!("{what}\n📂 chat: {chat_id}"),
                    markdown: false,
                })
                .await;
        }
        None => tracing::warn!("репорт админу некому: ADMIN_USER_ID не задан — {what}"),
    }
}

/// Slash-команды M1: /start /help /version /mute /reset. Some(()) — команда съедена,
/// None — не наша команда (идём дальше как с текстом, поведение Сыча).
async fn handle_command(
    ctx: &Arc<Ctx>,
    msg: &Message,
    cmd: &str,
    chat_id: i64,
    thread: Option<i32>,
) -> Option<()> {
    // getBaseOptions у Сыча: parse_mode Markdown, без реплая (logic.js:73-77).
    let reply = |text: String| {
        let tg = ctx.tg.clone();
        async move {
            let _ = tg
                .send(OutMsg {
                    chat_id,
                    thread,
                    reply_to: None,
                    text,
                    markdown: true,
                })
                .await;
        }
    };
    match cmd {
        "/version" => {
            reply(format!(
                "🦉 **Sych Bot**\nВерсия: `v{}`",
                env!("CARGO_PKG_VERSION")
            ))
            .await;
            Some(())
        }
        "/help" | "/start" => {
            reply(help_text()).await;
            Some(())
        }
        "/mute" => {
            let topic_key = topic_key_of(msg);
            let now_muted = ctx.store.toggle_mute(chat_id, &topic_key).await.ok()?;
            tracing::info!(topic_key, now_muted, "/mute переключён");
            reply(if now_muted {
                "🦉 Окей молчу".to_string()
            } else {
                "🦉 Я тут".to_string()
            })
            .await;
            Some(())
        }
        "/reset" => {
            if let Err(e) = ctx.store.reset_chat(chat_id).await {
                tracing::error!("/reset не прошёл: {e:#}");
            }
            reply("🦉 Окей, всё забыл, ну было и было".to_string()).await;
            Some(())
        }
        _ => None,
    }
}

/// Справка — дословный порт `logic.js:323-350`.
fn help_text() -> String {
    format!(
        r#"*Вот тебе гайд*

**🦉 Вижу и Слышу:**
• Кидай войс — я расшифрую текст и напишу краткую суть.
• Кидай фото или видео — я пойму, что там, и прокомментирую.
• Я умею гуглить актуальную инфу.
• Напомню сделать что угодно, чтобы ты не забыл, просто напиши «Сыч напомни [Завтра, в следующий четверг или через пару минут]» — и я поставлю напоминание, или ответь реплаем на сообщение, в котором есть дата или время события.

**🎲 Развлекуха:**
• "Сыч кинь монетку" — Орел/Решка.
• "Сыч число 1-(цифра)" — Рандомное число.
• "Сыч кто из нас (текст)" — Выберу виноватого или счастливчика из чата.

**🕵️ Досье и Память:**
• "Сыч кто я?" — Мое честное мнение о тебе.
• "Сыч расскажи про @юзера" — Выдам базу про участника.

**⚙️ Настройки:**
• /mute — Режим тишины (перестану встревать в разговор сам).
• /reset — Сброс памяти (если я начал тупить или забыл контекст).
• /version — Узнать текущую версию бота.

_ver: {}_"#,
        env!("CARGO_PKG_VERSION")
    )
}

/// Блок истории для промпта: «Имя: текст», последние n записей (map из ai.js:215).
fn format_history(history: &[(String, String)], n: usize) -> String {
    let start = history.len().saturating_sub(n);
    history[start..]
        .iter()
        .map(|(name, text)| format!("{name}: {text}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Название чата — порт logic.js:165: title | username | first_name | Unknown.
fn chat_title_of(msg: &Message) -> String {
    msg.chat
        .title()
        .or_else(|| msg.chat.username())
        .or_else(|| msg.chat.first_name())
        .map(str::to_string)
        .unwrap_or_else(|| "Unknown".to_string())
}

/// Тип медиа по аксессорам teloxide (порядок как в ветке [22]a, но только классификация).
fn detect_media_kind(msg: &Message) -> Option<&'static str> {
    if msg.voice().is_some() {
        Some("voice")
    } else if msg.audio().is_some() {
        Some("audio")
    } else if msg.photo().is_some() {
        Some("photo")
    } else if msg.sticker().is_some() {
        Some("sticker")
    } else if msg.video().is_some() {
        Some("video")
    } else if msg.document().is_some() {
        Some("document")
    } else {
        None
    }
}
