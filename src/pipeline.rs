//! `processMessage` — полная цепочка решений по сообщению (архитектура §5,
//! порт `logic.js:105-744`). Порядок узлов = порядок Сыча, ветки M2/M3 помечены
//! явно и пока проваливаются в общий ответ.

use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use chrono::Utc;
use teloxide::types::Message;
use tracing::Instrument;

use crate::attach;
use crate::config::Config;
use crate::dossier;
use crate::llm::roles::{self, AnswerBudget, AnswerCtx};
use crate::llm::Llm;
use crate::media::{self, Prepared, VisionKind};
use crate::persona;
use crate::reminders;
use crate::search;
use crate::skills;
use crate::sources;
use crate::stats;
use crate::store::{Ingested, Store};
use crate::texts;
use crate::tg::{self, OutMedia, OutMsg, TgSender};
use crate::triggers;

/// Всё, что нужно конвейеру: конфиг, БД, LLM, отправка, id бота из getMe.
pub struct Ctx {
    pub cfg: Arc<Config>,
    pub store: Store,
    pub llm: Arc<dyn Llm>,
    pub tg: Arc<dyn TgSender>,
    pub bot_user_id: i64,
    /// HTTP-клиент с пинами net.rs — им поиск ходит в DDG/Wikipedia (§7.2).
    pub http: reqwest::Client,
    /// Счётчик отправленных ответов — по нему `reflex_every` режет рефлекс.
    pub answers: AtomicU64,
    /// Общий генератор жребиев (монетка/число/«кто из нас»/1%/7%): в бою seeded
    /// от ОС, в тестах — детерминированный (приёмка M3 «детерминированный rng»).
    pub rng: Arc<std::sync::Mutex<rand::rngs::StdRng>>,
    /// Кэш каталога навыков со сменой по fingerprint (спека «Навыки»).
    pub skills: Arc<skills::SkillCache>,
    /// Все статические тексты/промпты из config/texts.toml (перенос — §3.30):
    /// кэш с hot-reload, на каждой сборке ответа отдаёт актуальную версию.
    pub texts: Arc<texts::TextCache>,
    /// M5: реестр живых источников (погода/курсы). В тестах подменяется
    /// заглушкой — конвейер проверяется без сети.
    pub live: Arc<Vec<Arc<dyn sources::LiveSource>>>,
}

impl Ctx {
    /// Равномерный жребий [0,1) — то же, что `Math.random()` у Сыча.
    pub fn roll(&self) -> f64 {
        use rand::Rng as _;
        self.rng.lock().unwrap().random()
    }

    /// Целое из [lo, hi] включительно; при hi <= lo — просто lo (защита от «число 90-5»).
    pub fn roll_range(&self, lo: i64, hi: i64) -> i64 {
        use rand::Rng as _;
        if hi <= lo {
            return lo;
        }
        // Делим остаток от 2^64 честно: span заведомо < 2^32, перекос пренебрежим.
        let span = (hi - lo) as u64;
        let r = self.rng.lock().unwrap().random::<u64>() % (span + 1);
        lo + r as i64
    }

    /// Случайный элемент (для «кто из нас»); пусто → None.
    pub fn pick<'a, T>(&self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            return None;
        }
        let idx = (self.roll() * items.len() as f64) as usize;
        items.get(idx.min(items.len() - 1))
    }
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
    // Тексты/промпты — актуальная версия config/texts.toml (hot-reload, §3.30).
    let tx = ctx.texts.get();
    use crate::texts::render as rend;

    // [1] Старьё выбрасываем ДО всего остального.
    let now = Utc::now().timestamp();
    if msg.date.timestamp() < now - STALE_SECONDS {
        tracing::debug!("сообщение старше 2 минут — игнор");
        return Ok(());
    }

    let thread = thread_of(&msg);
    let topic_key = topic_key_of(&msg);
    let mut text = msg.text().or(msg.caption()).unwrap_or_default().to_string();
    // Порт logic.js:499-501: стикер подписывается эмодзи в тексте (картинку
    // анимированного Сыч не тащил — подпись остаётся единственным сигналом).
    if let Some(st) = msg.sticker()
        && let Some(e) = st.emoji.as_deref() {
            text.push_str(&rend(&tx.chat.sticker_suffix, &[("emoji", e)]));
        }
    let clean_lower = text.to_lowercase();
    let is_command = text.trim_start().starts_with('/');
    let media_kind = detect_media_kind(&msg);
    let has_media = media_kind.is_some();
    let voice_like = matches!(media_kind, Some("voice") | Some("audio"));

    // [2] Инжест + дедупликация: повторный update не обрабатывается вторично (§5.2).
    // Перед инжестом подсматриваем, был ли чат в базе — для алерта «новый контакт».
    let known_chat = ctx.store.has_chat(chat_id).await.unwrap_or(true);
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

    // [2.5] M3 security-протокол (§1, карта §1.3): алерт о новом чате, «Батя ушёл»,
    // «чат без админа», пересылка чужих ЛС — до всякой другой обработки.
    // Без ADMIN_USER_ID весь модуль спит (деградация §10).
    if !known_chat {
        tg::security::alert_new_chat(ctx, &msg, &text).await;
    }
    if tg::security::gate(ctx, &msg).await == tg::security::Decision::Handled {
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
                text: persona::voice_stub(&tx.persona),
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

    // Текст сообщения, на которое ответил пользователь — нужен и парсеру
    // напоминаний (contextText A.10), и фичам, и промпту.
    let reply_text = msg
        .reply_to_message()
        .and_then(|r| r.text().or(r.caption()).map(str::to_string));

    // [17] Точная строка «сыч стата/статистика» — репорт из llm_calls (M1).
    if triggers::is_stats_request(&clean_lower) {
        let report = stats::render(&ctx.store.stats_today().await?, &tx.chat);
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

    // [18] «напомни|напоминай» при обращении — M3, §9.2: A.10 → INSERT reminders →
    // подтверждение. Не распарсилось время — как у Сыча, уходим в общий ответ.
    let detected = triggers::detect(&clean_lower, is_direct);
    if detected.contains(&triggers::Trigger::Remind)
        && !has_media
        && let Some(uid) = msg.from.as_ref().map(|u| u.id.0 as i64)
    {
        let username = msg.from.as_ref().and_then(|u| u.username.clone());
        if reminders::handle(ctx, chat_id, &topic_key, message_id, uid, username, &text, reply_text.as_deref())
            .await?
        {
            drop(typing);
            return Ok(());
        }
    }

    // [19] Остальные триггеры Сыча: About — досье-веткой ниже (M2), Stata — выше.
    // Остальные обработчики — под [19.6].

    // [19.4] Навыки: «сыч создай навык …» / «сыч удали навык X» — до досье и
    // развлекухи (приоритет спеки). Доступно только ADMIN_USER_ID; без него
    // ветка спит (деградация §10), не-админу — вежливый отказ в характере.
    if let Some(answer) = skills_branch(ctx, &msg, &detected, chat_id).await {
        return finish_one_shot(ctx, &topic_key, chat_id, thread, message_id, answer, typing).await;
    }

    // [19.5] Досье-ответы (M2, A.8): «сыч кто я?» и «расскажи про X» идут через
    // профиль, а не через болтовню с personalInfo (требование вехи; карта §4.2).
    if is_direct {
        if is_self_profile_request(&clean_lower) {
            let uid = msg.from.as_ref().map(|u| u.id.0 as i64);
            let display = msg.from.as_ref().map(|u| u.first_name.clone()).unwrap_or_else(|| "Unknown".into());
            let profile = match uid {
                Some(u) => ctx.store.profile(chat_id, u).await?,
                None => None,
            };
            let shown = profile.as_ref().and_then(|p| p.real_name.clone()).unwrap_or(display);
            let answer = describe_or_placeholder(ctx, profile, &shown, chat_id).await;
            return finish_one_shot(ctx, &topic_key, chat_id, thread, message_id, answer, typing).await;
        }
        let about = detected.iter().find_map(|t| match t {
            triggers::Trigger::About(n) => Some(n.clone()),
            _ => None,
        });
        if let Some(needle) = about {
            if let Some(p) = ctx.store.profile_by_handle(chat_id, &needle).await? {
                let shown = p.real_name.clone().unwrap_or_else(|| needle.clone());
                let answer = describe_or_placeholder(ctx, Some(p), &shown, chat_id).await;
                return finish_one_shot(ctx, &topic_key, chat_id, thread, message_id, answer, typing).await;
            }
            tracing::debug!("досье на «{needle}» нет — уходит в общий ответ");
        }
    }

    // [19.6] Развлекуха (M3, logic.js:433-457): монетка / «число N-M» / «кто из нас».
    // Порядок веток = порядок Сыча; жребии — из ctx.rng (тесты сидят детерминированно).
    for t in &detected {
        match t {
            triggers::Trigger::Coin => {
                // Порт Math.random() > 0.5 ? "ОРЁЛ" : "РЕШКА".
                let result = if ctx.roll() > 0.5 { &tx.chat.coin_heads } else { &tx.chat.coin_tails };
                let answer = roles::flavor(&ctx.llm, &tx, &tx.chat.coin_task, result, chat_id).await;
                return finish_one_shot(ctx, &topic_key, chat_id, thread, message_id, answer, typing).await;
            }
            triggers::Trigger::Number(lo, hi) => {
                let rand = ctx.roll_range(*lo, *hi);
                let task = rend(&tx.chat.number_task, &[("lo", &lo.to_string()), ("hi", &hi.to_string())]);
                let answer = roles::flavor(&ctx.llm, &tx, &task, &rand.to_string(), chat_id).await;
                return finish_one_shot(ctx, &topic_key, chat_id, thread, message_id, answer, typing).await;
            }
            triggers::Trigger::Who => {
                // «кто из нас» берёт ONLY участников chat_members — как getRandomUser
                // по ключам chats.users (storage.js:164-170), а не всю таблицу users.
                let members = ctx.store.chat_member_names(chat_id).await.unwrap_or_default();
                let answer = match ctx.pick(&members) {
                    None => tx.chat.who_empty.clone(),
                    Some(name) => {
                        let task = rend(&tx.chat.who_task, &[("question", &text)]);
                        roles::flavor(&ctx.llm, &tx, &task, name, chat_id).await
                    }
                };
                return finish_one_shot(ctx, &topic_key, chat_id, thread, message_id, answer, typing).await;
            }
            _ => {}
        }
    }

    // [20] Решение отвечать: обращение → всегда; иначе жребий p и YES/NO-гейт.
    let mut should_answer = is_direct;
    if !should_answer
        && text.chars().count() > 10
        && ctx.roll() < ctx.cfg.p_prob
    {
        let gate_block = format_history(&history, HISTORY_FOR_GATE);
        should_answer = roles::yes_no(
            &ctx.llm,
            crate::llm::Role::ShouldAnswer,
            crate::llm::prompts::should_answer(&tx.prompt, &gate_block),
            Some(chat_id),
        )
        .await;
        tracing::info!(should_answer, "жребий сыгран, гейт решил");
    }

    // [21] Не ответил — может, хотя бы отреакирует (M3, 7% джокер logic.js:480).
    if !should_answer {
        maybe_react(ctx, message_id, chat_id, &text, reply_to_bot, &history).await;
        return Ok(());
    }

    // [21.5] Медиа (M2, §5.2): фото/стикер/видео → vision-части, текстовые
    // документы → в текст сообщения. Отказ по формату/весу — persona-строка.
    // Скачанные фото/видео/документы параллельно ложатся в <data>/inbox/<chat_id>/
    // (контракт ATTACH §3) — навык получит путь через SYCH_INBOX_FILE даже тогда,
    // когда модель вложение «не ест».
    let mut parts: Vec<serde_json::Value> = Vec::new();
    let mut budget = AnswerBudget::Dialog;
    let mut prompt_text = text.clone();
    let mut inbox_file: Option<PathBuf> = None;
    if has_media {
        let (flow, saved) = prepare_media(ctx, &msg, &tx).await;
        inbox_file = saved;
        match flow {
            MediaFlow::Vision { part, kind } => {
                parts.push(part);
                budget = match kind {
                    VisionKind::Video => AnswerBudget::Video,
                    // Фото/стикер — «синтез фактов с картинки», ставка как у
                    // поиска (docs/03 §3.11: в таблице §6.3 строки для фото нет).
                    VisionKind::Image => AnswerBudget::Grounded,
                };
            }
            MediaFlow::TextDoc(block) => {
                prompt_text = if prompt_text.is_empty() {
                    block
                } else {
                    format!("{prompt_text}\n\n{block}")
                };
                budget = AnswerBudget::Grounded;
            }
            MediaFlow::Reject(line) => {
                // Лид-решение по F2 (гейт M6): честный отказ модели читать
                // файл — НЕ повод обрывать ход, если файл лёг в inbox И его
                // есть чем обработать (матчится хотя бы один навык). Тогда
                // persona-строка уходит в контекст пометкой, навык получит
                // SYCH_INBOX_FILE как обычно (ниже, в [22]), его аттачи
                // доедут до ответа. Навыка нет — боевое поведение как раньше:
                // один отказ in-character ранним выходом. (Войсы/аудио сюда
                // не доходят — их заглушка отсекает выше, до [21.5].)
                let takeover = inbox_file.is_some()
                    && skills_can_handle(ctx, &prompt_text, is_admin_sender(ctx, &msg));
                if !takeover {
                    tracing::info!("медиа отклонено: {line}");
                    return finish_one_shot(ctx, &topic_key, chat_id, thread, message_id, line, typing).await;
                }
                let path = inbox_file.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                tracing::info!("медиа отклонено ({line}) — подхватывает навык, ход продолжается");
                let note = rend(&tx.chat.media_saved_for_skills, &[("note", &line), ("path", &path)]);
                prompt_text = if prompt_text.is_empty() {
                    note
                } else {
                    format!("{prompt_text}\n\n{note}")
                };
                // Ответ будет опираться на вывод навыка о локальном файле —
                // ставка как у прочитанных документов (TextDoc выше).
                budget = AnswerBudget::Grounded;
            }
            MediaFlow::Failed => {
                // Порт ветки catch у Сыча: качание упало — отвечаем хотя бы текстом.
                if prompt_text.is_empty() {
                    return finish_one_shot(
                        ctx,
                        &topic_key,
                        chat_id,
                        thread,
                        message_id,
                        persona::media_stub(&tx.persona),
                        typing,
                    )
                    .await;
                }
                tracing::warn!("медиа не скачалось — отвечаем только текстом");
            }
        }
    } else if prompt_text.is_empty() {
        return Ok(());
    }

    // [21.6] Картинка-по-URL (M3, §5.2): Сыч тащил первую jpg/png/gif-ссылку из
    // текста (или реплая) без всякой защиты (карта §11.3). Мы берём ту же ветку,
    // но с SSRF-политикой: отказ по приватным адресам/чужим редиректам — тихий,
    // отвечаем текстом (как пустой catch у Сыча, только с логом). Контракт ATTACH
    // §1в: скачанные сырые байты храним и докидываем фото к ответу (vision-часть
    // остаётся), под SYCH_MEDIA_OUT.
    let mut url_photo: Option<OutMedia> = None;
    if !has_media && parts.is_empty() {
        let candidate = media::extract_image_url(&prompt_text)
            .or_else(|| reply_text.as_deref().and_then(media::extract_image_url));
        if let Some(url) = candidate {
            let max_bytes = ctx.cfg.max_media_mb as u64 * 1024 * 1024;
            match media::fetch_url_image(&ctx.cfg.search_domains_allow, max_bytes, &url, &tx.chat).await {
                Ok(Prepared::Vision { part, kind, bytes }) => {
                    parts.push(part);
                    budget = match kind {
                        VisionKind::Video => AnswerBudget::Video,
                        VisionKind::Image => AnswerBudget::Grounded,
                    };
                    if ctx.cfg.media_out
                        && let Some(k) =
                            attach::bytes_as_media(&bytes, attach::MediaLimits::from_cfg(&ctx.cfg))
                    {
                        url_photo = Some(OutMedia {
                            chat_id,
                            thread,
                            reply_to: Some(message_id),
                            bytes,
                            kind: k,
                            caption: None,
                            name: None,
                        });
                    }
                    tracing::info!("картинка по URL взята (SSRF-политика пройдена)");
                }
                Ok(Prepared::TextDoc { .. }) => unreachable!("картинка текстовым не бывает"),
                Err(why) => tracing::info!("картинка по URL отклонена: {why}"),
            }
        }
    }

    // [21.65] M5 API-lane «живые данные» (docs/06): погода/курсы — паттерн-детект,
    // 1 сетевой вызов + 1 LLM-реплика, БЕЗ search_gate: интент детерминированный,
    // платить reasoning-моделью за «да, это поиск» — расточительство (обоснование
    // маршрутизации — docs/03 §3.32).
    let mut live_facts: Option<Vec<(String, String, String)>> = None;
    if is_direct && !has_media && parts.is_empty() && prompt_text.chars().count() > 3 && ctx.cfg.live_enabled {
        let lower = prompt_text.to_lowercase();
        let cx = crate::sources::LookupCtx {
            http: &ctx.http,
            store: &ctx.store,
            cfg: &ctx.cfg,
            lower: &lower,
        };
        match crate::sources::lookup_live(&ctx.live, cx).await {
            crate::sources::LiveOutcome::Facts { source, triples } => {
                tracing::info!(source, count = triples.len(), "живые данные инжектированы");
                live_facts = Some(triples);
            }
            crate::sources::LiveOutcome::Ask => {
                return finish_one_shot(
                    ctx,
                    &topic_key,
                    chat_id,
                    thread,
                    message_id,
                    tx.chat.live_ask_city.clone(),
                    typing,
                )
                .await;
            }
            crate::sources::LiveOutcome::Nothing => {}
        }
    }

    // [21.7] Поиск (M2, §7.1): отдельный дешёвый гейт перед answer(); треп,
    // медиа и спонтанные вмешательства не гуглятся (дешевле молчать, чем штормить).
    // M5: сверху — API-lane (её блок заменяет поисковый), внутри — читалка.
    let mut hits: Vec<search::Hit> = Vec::new();
    let mut search_block = String::new();
    if let Some(triples) = live_facts {
        budget = AnswerBudget::Grounded;
        search_block = crate::llm::prompts::live_block(&tx.prompt, &triples);
    } else if is_direct && !has_media && parts.is_empty() && prompt_text.chars().count() > 3
        && roles::search_gate(&ctx.llm, &tx.prompt, &prompt_text, Some(chat_id)).await {
            let out = search::search(&ctx.http, &ctx.store, &ctx.cfg, &prompt_text).await;
            if out.is_empty() {
                tracing::info!("поиск не дал результатов — отвечаю по своим знаниям");
            } else {
                let mut source = out.source;
                hits = out.hits;
                // M5 читалка: живую выдачу дочитываем top-N страницами (кэш
                // свежести уже отработал — сюда приходит только живая выдача).
                if ctx.cfg.reader_enabled
                    && matches!(
                        source,
                        search::Source::Ddg | search::Source::WikiSummary | search::Source::WikiSearch
                    )
                {
                    let read = crate::reader::enrich(
                        &ctx.cfg,
                        &ctx.store,
                        &ctx.llm,
                        &tx.prompt,
                        hits.clone(),
                        &prompt_text,
                        chat_id,
                    )
                    .await;
                    if read.enriched() {
                        hits = read.hits;
                        source = search::Source::Reader;
                        // Перекладываем снимок под ключом вопроса: повторный
                        // вопрос вернёт выжимку без сети и без LLM (спека D).
                        ctx.store
                            .search_cache_put(
                                &search::cache_key(&prompt_text),
                                &serde_json::to_string(&hits).unwrap_or_default(),
                                "reader",
                                chrono::Utc::now().timestamp(),
                            )
                            .await;
                        tracing::info!(
                            live = read.read_live,
                            cached = read.cached,
                            "читалка: выжимка инжектирована"
                        );
                    }
                }
                budget = AnswerBudget::Grounded;
                search_block = if matches!(source, search::Source::Reader) {
                    crate::llm::prompts::reader_block(&tx.prompt, &hit_triples(&hits))
                } else {
                    crate::llm::prompts::search_block(&tx.prompt, &hit_triples(&hits))
                };
                tracing::info!(count = hits.len(), source = source.as_str(), "поиск инжектирован");
            }
        }

    // [22] Ответ.
    if typing.is_none() {
        typing = Some(tg::TypingGuard::start(ctx.tg.clone(), chat_id, thread));
    }

    // Досье автора реплики + его спец-инструкция — блок personalInfo (порт ai.js:225-235).
    let sender_uid = msg.from.as_ref().map(|u| u.id.0 as i64);
    let sender_profile = match sender_uid {
        Some(u) => ctx.store.profile(chat_id, u).await.unwrap_or(None),
        None => None,
    };
    // M3: hot-reload персональных инструкций — файл читается заново на каждый ответ.
    let sender_username = msg.from.as_ref().and_then(|u| u.username.clone());
    let instruction = persona::user_instruction(&ctx.cfg.instructions_path, sender_username.as_deref());
    let personal_info =
        dossier::personal_info_with_instruction(sender_profile.as_ref(), &instruction, &tx.prompt);

    // Навыки (спека «Навыки»): hot-reload по fingerprint перед каждой сборкой
    // промпта; блок встаёт после search_block перед репликой (см. prompts).
    // Совпавшие exec-навыки исполняются здесь же — до отправки запроса модели;
    // файлы из их stdout (контракт ATTACH) доедут до ответного хода.
    let skills_snapshot = ctx.skills.snapshot(&ctx.cfg.skills_path);
    let sender_is_admin = is_admin_sender(ctx, &msg);
    let injection = skills::injection_block(
        &ctx.cfg,
        &tx.skills,
        &skills_snapshot,
        &prompt_text,
        sender_is_admin,
        inbox_file.as_deref(),
    )
    .await;
    let skills_block = injection.block;

    let answer_ctx = AnswerCtx {
        chat_id,
        sender_name: &msg.from.as_ref().map(|u| u.first_name.clone()).unwrap_or_else(|| "Unknown".into()),
        text: &prompt_text,
        reply_text: reply_text.as_deref(),
        spontaneous: !is_direct,
        history_block: &history_block,
        personal_info: &personal_info,
        search_block: &search_block,
        skills_block: &skills_block,
        parts,
        budget,
    };

    let mut reply = roles::answer(&ctx.llm, &ctx.cfg, &tx, &answer_ctx).await;
    // §7.3: после поиска модель вернула пустоту — повтор БЕЗ блока и без
    // второго поиска (двойной поиск = двойная латентность). Блок бывает только
    // без медиа, поэтому parts в повторе заведомо пустой.
    if matches!(reply, Err(crate::llm::LlmError::Empty)) && !search_block.is_empty() {
        tracing::warn!("пустой ответ с блоком поиска — повтор без блока");
        let bare = AnswerCtx {
            chat_id,
            sender_name: answer_ctx.sender_name,
            text: &prompt_text,
            reply_text: reply_text.as_deref(),
            spontaneous: !is_direct,
            history_block: &history_block,
            personal_info: &personal_info,
            search_block: "",
            skills_block: &skills_block,
            parts: Vec::new(),
            budget: AnswerBudget::Dialog,
        };
        reply = roles::answer(&ctx.llm, &ctx.cfg, &tx, &bare).await;
    }

    let reply = match reply {
        Ok(text) => text,
        Err(crate::llm::LlmError::Empty) => {
            tracing::error!("LLM вернула пустоту");
            report_admin(ctx, chat_id, &tx.chat.admin_empty).await;
            persona::error_reply(&tx.persona, "503 overloaded")
        }
        Err(e) => {
            tracing::error!("LLM упала: {e:#}");
            report_admin(ctx, chat_id, &rend(&tx.chat.admin_fell, &[("err", &format!("{e:#}"))])).await;
            persona::error_reply(&tx.persona, &e.to_string())
        }
    };

    // Строка источников — порт ai.js:290-304: «Нашел тут: [t](u) • …» ≤3.
    let reply = if hits.is_empty() {
        reply
    } else if let Some(line) = crate::llm::prompts::links_line(&tx.prompt, &hit_triples(&hits)) {
        format!("{reply}{line}")
    } else {
        reply
    };

    // Контракт ATTACH (§1б/§4): маркеры [[ATTACH:]] в выводе модели — недоверенные:
    // вырезаются (в ленту и в историю идёт чистый текст), файлы проходят досмотр
    // attach-модулем и уходят после текста. Первыми — файлы навыка (о них модель
    // видела «📎» в exec-секции), затем маркеры модели, затем фото из поиска;
    // сверх потолка в 4 всё отклоняется с TooMany (in-character строка).
    let (reply, model_media, mut rejected) = split_attach(ctx, &reply);
    let mut attachments = injection.media;
    attach::cap_add(&mut attachments, &mut rejected, model_media);
    let mut media: Vec<OutMedia> = attachments
        .into_iter()
        .map(|a| OutMedia {
            chat_id,
            thread,
            reply_to: Some(message_id),
            bytes: a.bytes,
            kind: a.kind,
            caption: None,
            name: Some(a.name),
        })
        .collect();
    if let Some(photo) = url_photo {
        if media.len() < attach::MAX_ATTACHMENTS {
            media.push(photo);
        } else {
            tracing::warn!("фото из поиска не влезло в потолок аттачей ответа");
        }
    }
    let notes = rejected_notes(ctx, &rejected);
    let sent_id =
        deliver(ctx, &topic_key, chat_id, thread, message_id, reply, media, notes, typing).await?;
    if sent_id.is_some() {
        // Рефлекс после ОТПРАВЛЕННОГО ответа (M2, §8.2): fire-and-forget.
        if let Some(uid) = sender_uid {
            dossier::spawn_reflex(ctx.clone(), chat_id, uid);
        }
    }
    Ok(())
}

/// Ветка создания/удаления навыков (спека «Навыки»). Some(текст) — ветка
/// съела сообщение; None — спит (ADMIN_USER_ID не задан или триггера нет).
async fn skills_branch(ctx: &Arc<Ctx>, msg: &Message, detected: &[triggers::Trigger], chat_id: i64) -> Option<String> {
    let admin = ctx.cfg.admin_user_id?; // не задан — ветка спит (деградация §10)
    let t = detected.iter().find(|t| matches!(t, triggers::Trigger::SkillCreate(_) | triggers::Trigger::SkillDelete(_)))?;
    if msg.from.as_ref().map(|u| u.id.0 as i64) != Some(admin) {
        tracing::info!("команда навыков от не-админа — вежливый отказ");
        return Some(skills::denied(&ctx.texts.get().skills));
    }
    let snap = ctx.skills.snapshot(&ctx.cfg.skills_path);
    let tx = ctx.texts.get();
    let k = &tx.skills;
    let answer = match t {
        triggers::Trigger::SkillCreate(request) => {
            match skills::create_skill(&ctx.llm, &ctx.cfg, &ctx.texts.get(), &snap, request, chat_id).await {
                Ok(created) => skills::created_card(&created, k),
                Err(reason) => {
                    tracing::warn!("создание навыка не удалось: {reason}");
                    skills::failed_line(&reason, k)
                }
            }
        }
        triggers::Trigger::SkillDelete(name) => match skills::delete_skill(&ctx.cfg.skills_path, &snap, name) {
            Ok(()) => skills::deleted_card(name, k),
            Err(reason) => {
                tracing::warn!("удаление навыка не удалось: {reason}");
                skills::failed_line(&reason, k)
            }
        },
        _ => return None,
    };
    Some(answer)
}

/// «Сыч кто я?» / «кто я такой» — порт намерения ветки «досье» (карта §1.2:
/// у Сыча ответ уходил в общий LLM, но с инжектированным personalInfo; по
/// требованию вехи M2 делаем честный вызов A.8).
fn is_self_profile_request(lower: &str) -> bool {
    static RE: std::sync::OnceLock<fancy_regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        fancy_regex::Regex::new(r"(?:^|[\s,!])(?:кто|какий|какой)\s+я(?:\s|$|[?!.])").expect("regex")
    });
    re.is_match(lower).unwrap_or(false)
}

/// A.8 по профилю; пустой досье-профиль тоже отдаём модели — «фактов мало,
/// так и скажи» (пункт 5 промпта A.8), а не сочиняем заглушку.
async fn describe_or_placeholder(ctx: &Arc<Ctx>, profile: Option<crate::store::Profile>, name: &str, chat_id: i64) -> String {
    let empty = crate::store::Profile {
        user_id: 0,
        real_name: None,
        facts: String::new(),
        attitude: String::new(),
        relationship: 50,
    };
    let p = profile.as_ref().unwrap_or(&empty);
    match dossier::describe_profile(&ctx.llm, &ctx.texts.get(), p, name, chat_id).await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("describe упал: {e:#}");
            persona::error_reply(&ctx.texts.get().persona, &e.to_string())
        }
    }
}

/// Реакция-эмодзи 7% (M3, logic.js:480): fire-and-forget после решения НЕ отвечать.
/// Условия Сыча: не реплай боту, текст >10, жребий < p_react. Ошибки глотаются —
/// реакция косметика, ронять конвейер или спамить в лог она не вправе.
async fn maybe_react(
    ctx: &Arc<Ctx>,
    message_id: i64,
    chat_id: i64,
    text: &str,
    reply_to_bot: bool,
    history: &[(String, String)],
) {
    if reply_to_bot || text.chars().count() <= 10 {
        return;
    }
    if ctx.roll() >= ctx.cfg.p_react {
        return;
    }
    let ctx = ctx.clone();
    let text = text.to_string();
    let history_block = format_history(history, HISTORY_FOR_GATE);
    // Порт context: последние ~10 сообщений + само сообщение для реакции.
    let context = crate::texts::render(
        &ctx.texts.get().chat.reaction_ctx,
        &[("history", &history_block), ("text", &text)],
    );
    tokio::spawn(async move {
        let emoji = roles::reaction(&ctx.llm, &ctx.texts.get().prompt, &context, chat_id).await;
        match emoji {
            Some(e) => {
                let r = ctx.tg.clone().set_reaction(chat_id, message_id, e).await;
                if let Err(err) = r {
                    tracing::debug!("реакцию не приняли: {err:#}");
                }
            }
            None => tracing::debug!("модель не стала реагировать (NULL)"),
        }
    });
}

/// Одиночный ответ (досье/отказ/развлекуха): те же правила ATTACH, что у
/// основного ответа — маркеры вырезаются, досмотренные файлы уходят следом.
async fn finish_one_shot(
    ctx: &Arc<Ctx>,
    topic_key: &str,
    chat_id: i64,
    thread: Option<i32>,
    reply_to: i64,
    text: String,
    typing: Option<tg::TypingGuard>,
) -> anyhow::Result<()> {
    let (clean, attachments, rejected) = split_attach(ctx, &text);
    let media = attachments
        .into_iter()
        .map(|a| OutMedia {
            chat_id,
            thread,
            reply_to: Some(reply_to),
            bytes: a.bytes,
            kind: a.kind,
            caption: None,
            name: Some(a.name),
        })
        .collect();
    let notes = rejected_notes(ctx, &rejected);
    deliver(ctx, topic_key, chat_id, thread, reply_to, clean, media, notes, typing)
        .await
        .map(|_| ())
}

/// Разобрать исходящий текст по контракту ATTACH: под SYCH_MEDIA_OUT — полный
/// досмотр (файлы только из allowlist-корней), без флага — одно вырезание
/// маркеров. Без маркеров дисковых ходов нет вовсе.
fn split_attach(
    ctx: &Ctx,
    text: &str,
) -> (String, Vec<attach::Attachment>, Vec<attach::Rejected>) {
    if !text.contains("[[ATTACH") {
        return (text.to_string(), Vec::new(), Vec::new());
    }
    if !ctx.cfg.media_out {
        return (attach::strip_markers(text), Vec::new(), Vec::new());
    }
    let ex = attach::extract(
        text,
        &attach::media_roots(&ctx.cfg),
        &attach::db_files(&ctx.cfg),
        attach::MediaLimits::from_cfg(&ctx.cfg),
    );
    (ex.text, ex.media, ex.rejected)
}

/// Отказные строки по отклонённым маркерам (лид-бриф §2): {name} — имя файла
/// из маркера, {limit} — размерный потолок. Дубли (модель повторила битый
/// маркер) схлопываются, спамить в чат нечем не будем.
fn rejected_notes(ctx: &Ctx, rejected: &[attach::Rejected]) -> Vec<String> {
    if rejected.is_empty() {
        return Vec::new();
    }
    let c = &ctx.texts.get().chat;
    let mut out: Vec<String> = Vec::new();
    for r in rejected {
        let name = r
            .raw
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&r.raw)
            .trim_matches(|ch| ch == '[' || ch == ']')
            .to_string();
        let line = match r.reason {
            attach::RejectReason::TooLarge => texts::render(
                &c.media_too_large,
                &[
                    ("name", &name),
                    ("limit", &format!("10 МБ фото / {} МБ прочее", ctx.cfg.media_out_max_mb)),
                ],
            ),
            attach::RejectReason::TooMany => c.media_too_many.clone(),
            attach::RejectReason::TypeMismatch | attach::RejectReason::BadFormat => {
                texts::render(&c.media_bad_type, &[("name", &name)])
            }
            attach::RejectReason::NotFound | attach::RejectReason::OutsideRoots => {
                texts::render(&c.media_denied_path, &[("name", &name)])
            }
        };
        if !out.contains(&line) {
            out.push(line);
        }
    }
    out
}

/// Доставка ответа хода (контракт ATTACH §4): сначала чистый текст чанками,
/// затем медиа: caption — весь текст, если ≤1024 знаков (и только у первого
/// файла, подпись не должна дублироваться чанками), иначе медиа без подписи.
/// Сбой SendAudio/SendVideo повторяется документом (send_media_retry); финальный
/// сбой — persona-строка media_send_failed, цикл не рвётся. Ответ бота пишется
/// в ленту чистым текстом; возвращает id последнего текстового сообщения.
// Единая точка доставки хода: набор параметров — зеркало finish_one_shot + медиа.
#[allow(clippy::too_many_arguments)]
async fn deliver(
    ctx: &Arc<Ctx>,
    topic_key: &str,
    chat_id: i64,
    thread: Option<i32>,
    reply_to: i64,
    text: String,
    media: Vec<OutMedia>,
    mut notes: Vec<String>,
    mut typing: Option<tg::TypingGuard>,
) -> anyhow::Result<Option<i64>> {
    if typing.is_none() {
        typing = Some(tg::TypingGuard::start(ctx.tg.clone(), chat_id, thread));
    }
    let sent_id = tg::send_chunked(&ctx.tg, chat_id, thread, Some(reply_to), &text).await?;
    if !media.is_empty() {
        let caption = attach::caption_for(&text);
        let mut first = true;
        for mut m in media {
            m.caption = if first { caption.clone() } else { None };
            first = false;
            let name = m.name.clone().unwrap_or_else(|| "?".into());
            if let Err(e) = tg::send_media_retry(&ctx.tg, m).await {
                tracing::warn!("медиа «{name}» не ушло: {e:#}");
                let line = ctx.texts.get().chat.media_send_failed.clone();
                if !notes.contains(&line) {
                    notes.push(line);
                }
            }
        }
    }
    if !notes.is_empty() {
        let _ = ctx
            .tg
            .clone()
            .send(OutMsg {
                chat_id,
                thread,
                reply_to: Some(reply_to),
                text: notes.join("\n"),
                markdown: false,
            })
            .await;
    }
    if let Some(mid) = sent_id {
        // Ответ бота — в ту же ленту: история строится из messages.
        ctx.store.append_bot_reply(chat_id, topic_key, Some(mid), &text).await?;
        tracing::info!("ответ отправлен ({} симв.)", text.chars().count());
    }
    drop(typing);
    Ok(sent_id)
}

/// Чем конвейер наполнит ответ после скачивания вложения.
enum MediaFlow {
    Vision { part: serde_json::Value, kind: VisionKind },
    TextDoc(String),
    /// Честный отказ in-character (вес/формат) — порт «🐢/🐘/🗿»-веток Сыча.
    Reject(String),
    /// Скачивание упало — продолжим текстом (или заглушкой, если текста нет).
    Failed,
}

/// Порт логики media-ветки logic.js:494-560 c нашими улучшениями: лимит
/// проверяется по метаданным ДО скачивания, MIME-политика — в media::prepare.
/// Скачанные фото/видео/документы дополнительно ложатся в <data>/inbox/<chat_id>/
/// (контракт ATTACH §3) — путь уходит наружу даже при Reject/Failed исходе
/// ветки, навык получит его через SYCH_INBOX_FILE.
async fn prepare_media(
    ctx: &Arc<Ctx>,
    msg: &Message,
    t: &crate::texts::Texts,
) -> (MediaFlow, Option<PathBuf>) {
    let max_bytes = ctx.cfg.max_media_mb as u64 * 1024 * 1024;
    let over = |size: Option<u64>| size.is_some_and(|s| s > max_bytes);

    let (kind, file_id, size, mime, name, animated): (
        &str, String, Option<u64>, String, Option<String>, bool,
    ) = if let Some(v) = msg.video() {
        ("video", v.file.id.0.clone(), Some(v.file.size as u64), v.mime_type.as_ref().map(|m| m.to_string()).unwrap_or_default(), v.file_name.clone(), false)
    } else if let Some(st) = msg.sticker() {
        ("sticker", st.file.id.0.clone(), Some(st.file.size as u64), "image/webp".into(), None, st.flags.is_video || st.flags.is_animated)
    } else if let Some(d) = msg.document() {
        ("document", d.file.id.0.clone(), Some(d.file.size as u64), d.mime_type.as_ref().map(|m| m.to_string()).unwrap_or_default(), d.file_name.clone(), false)
    } else if let Some(ph) = msg.photo() {
        // Берём последний вариант — самый большой (так делал Сыч: [length-1]).
        match ph.last() {
            Some(p) => ("photo", p.file.id.0.clone(), Some(p.file.size as u64), "image/jpeg".into(), None, false),
            None => return (MediaFlow::Failed, None),
        }
    } else {
        return (MediaFlow::Failed, None);
    };

    if over(size) {
        return (MediaFlow::Reject(media::Reject::TooBig.persona_line(&t.chat)), None);
    }
    // Анимированный стикер: Сыч не качал вовсе — экономим трафик сразу.
    if kind == "sticker" && animated {
        tracing::debug!("анимированный стикер — картинку не тащим, эмодзи-подпись уже в тексте");
        return (MediaFlow::Failed, None);
    }
    let bytes = match ctx.tg.clone().fetch_file(file_id, max_bytes).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("скачивание не удалось: {e:#}");
            return (MediaFlow::Failed, None);
        }
    };
    // Входящий файл навыкам — сразу после скачивания, до MIME-вердикта: даже
    // «🗿 Эт че за формат?» не лишает exec-навык шанса разобрать файл руками.
    let saved = match kind {
        "photo" | "video" | "document" => save_inbox(ctx, msg, kind, name.as_deref(), &bytes),
        _ => None,
    };
    let flow = match media::prepare(kind, &mime, bytes.len() as u64, animated, name.as_deref(), &bytes, &t.chat) {
        Ok(Prepared::Vision { part, kind, .. }) => MediaFlow::Vision { part, kind },
        Ok(Prepared::TextDoc { name, text }) => {
            MediaFlow::TextDoc(crate::texts::render(
                &t.chat.doc_prefix,
                &[("name", &name), ("text", &text)],
            ))
        }
        Err(r) => MediaFlow::Reject(r.persona_line(&t.chat)),
    };
    (flow, saved)
}

/// Сохранить входящий файл в <data>/inbox/<chat_id>/{message_id}-{имя}: имя
/// санитизируется (только [A-Za-z0-9._-], без «..» и разделителей), размер уже
/// ограничен лимитом скачивания (SYCH_MAX_MEDIA_MB). Ошибка — warn и None:
/// без файла конвейер живёт как раньше.
fn save_inbox(
    ctx: &Ctx,
    msg: &Message,
    kind: &str,
    name: Option<&str>,
    bytes: &[u8],
) -> Option<PathBuf> {
    let dir = attach::inbox_dir(&ctx.cfg, msg.chat.id.0);
    if std::fs::create_dir_all(&dir).is_err() {
        tracing::warn!("inbox: каталог {} не создан", dir.display());
        return None;
    }
    let path = dir.join(inbox_file_name(i64::from(msg.id.0), kind, name));
    match std::fs::write(&path, bytes) {
        Ok(()) => {
            tracing::debug!("inbox: {} байт → {}", bytes.len(), path.display());
            Some(path)
        }
        Err(e) => {
            tracing::warn!("inbox: запись {} не удалась: {e}", path.display());
            None
        }
    }
}

/// Имя файла в inbox: id сообщения (уникальность и порядок) + оригинальное имя
/// без «опасных» символов; без имени — заголовок по виду медиа.
fn inbox_file_name(message_id: i64, kind: &str, name: Option<&str>) -> String {
    let mut cleaned: String = name
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    // Ведущие/хвостовые точки — пища для «..»; длина имени ограничена.
    cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.chars().count() > 64 {
        cleaned = cleaned.chars().take(64).collect();
    }
    if cleaned.is_empty() {
        cleaned = match kind {
            "photo" => "photo.jpg",
            "video" => "video.mp4",
            _ => "document.bin",
        }
        .to_string();
    }
    format!("{message_id}-{cleaned}")
}

fn hit_triples(hits: &[search::Hit]) -> Vec<(String, String, String)> {
    hits.iter().map(|h| (h.title.clone(), h.snippet.clone(), h.url.clone())).collect()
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
    let t = ctx.texts.get();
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
            reply(crate::texts::render(
                &t.chat.version_line,
                &[("version", env!("CARGO_PKG_VERSION"))],
            ))
            .await;
            Some(())
        }
        "/help" | "/start" => {
            reply(help_text(&t.chat)).await;
            Some(())
        }
        "/restart" => {
            // Порт logic.js:362-368: только админу, и только под systemd (у Сыча был
            // pm2). Вне systemd — вежливый отказ, никакой паники/ exec вслепую.
            let is_admin = ctx.cfg.admin_user_id.is_some()
                && msg.from.as_ref().map(|u| u.id.0 as i64) == ctx.cfg.admin_user_id;
            if !is_admin {
                tracing::info!("/restart от не-админа — игнор");
                return Some(()); // съели, чтобы не упало в общий ответ
            }
            let cmd = if ctx.cfg.restart_cmd.trim().is_empty() {
                format!("systemctl restart {}.service", ctx.cfg.systemd_unit)
            } else {
                ctx.cfg.restart_cmd.clone()
            };
            // Порядок «сначала слово, потом дело»: ack уходит ДО команды.
            // Замер живьём 23.12.2026 (цикл 14:22:02): spawn systemctl даёт
            // SIGTERM через ~1 мс, процесс мрёт через ~6 мс — reply,
            // отправленный после await, в ЛС не долетал никогда:
            // перезагрузка выглядела как молчание.
            match restart_flow(&cmd, in_systemd(), &t.chat, &reply).await {
                RestartFlow::Reloading => {}
                RestartFlow::FailedAfterAck(reason) | RestartFlow::Refused(reason) => {
                    reply(format!("🤝 {reason}")).await;
                }
            }
            Some(())
        }
        "/skills" => {
            // Дерево навыков со статусами ✓/✗ (спека «Навыки»); snapshot — с
            // hot-reload, свежий скан вложений виден сразу.
            let snap = ctx.skills.snapshot(&ctx.cfg.skills_path);
            reply(skills::render_tree(&snap, &t.skills)).await;
            Some(())
        }
        "/mute" => {
            let topic_key = topic_key_of(msg);
            let now_muted = ctx.store.toggle_mute(chat_id, &topic_key).await.ok()?;
            tracing::info!(topic_key, now_muted, "/mute переключён");
            reply(if now_muted { t.chat.mute_on.clone() } else { t.chat.mute_off.clone() })
            .await;
            Some(())
        }
        "/reset" => {
            if let Err(e) = ctx.store.reset_chat(chat_id).await {
                tracing::error!("/reset не прошёл: {e:#}");
            }
            reply(t.chat.reset_done.clone()).await;
            Some(())
        }
        _ => None,
    }
}

/// Результат ветки `/restart` — что сказать человеку после попытки.
#[derive(Debug)]
enum RestartFlow {
    /// «Перезагружаюсь...» ушёл, команда запущена — процесс сейчас меняется.
    Reloading,
    /// Ack ушёл, но команда подвела (spawn/отказ systemctl) — причину
    /// докладываем вторым сообщением.
    FailedAfterAck(String),
    /// Перезагрузку не обещали вовсе: вне systemd обещание было бы ложью —
    /// сразу честная причина одним сообщением.
    Refused(String),
}

/// `/restart` (M3): порядок «сначала слово, потом дело». Ack уходит в чат
/// ДО запуска команды рестарта — spawn systemctl снимает процесс за
/// миллисекунды, и ответ, отправленный ПОСЛЕ await команды, в ЛС не доходит
/// (замер живьём 23.12.2026: SIGTERM ≈1 мс после spawn, смерть ≈6 мс).
/// Вне systemd обещание не рассылаем — тот же вежливый отказ одной строкой,
/// никакой паники и exec вслепую.
///
/// Команда берётся из `SYCH_RESTART_CMD` целиком (словами через пробел) — иначе
/// у немодерируемого пользователя `systemctl restart <системный юнит>` натыкается
/// на polkit («Interactive authentication required»); для юнита в пользовательском
/// режиме нужно `systemctl --user restart …`. По умолчанию —
/// `systemctl restart <unit>.service`. Признак systemd приходит аргументом, а не
/// читается из env внутри — чтобы порядок «ack → команда» было чем крыть тест.
async fn restart_flow<F, Fut>(
    cmd: &str,
    under_systemd: bool,
    c: &crate::texts::Chat,
    ack: F,
) -> RestartFlow
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if !under_systemd {
        return RestartFlow::Refused(c.restart_no_systemd.clone());
    }
    ack(c.restart_reloading.clone()).await;
    match run_restart(cmd, true, c).await {
        Ok(()) => RestartFlow::Reloading,
        Err(reason) => RestartFlow::FailedAfterAck(reason),
    }
}

async fn run_restart(cmd: &str, under_systemd: bool, c: &crate::texts::Chat) -> Result<(), String> {
    use crate::texts::render as rend;
    if !under_systemd {
        return Err(c.restart_no_systemd.clone());
    }
    let mut words = cmd.split_whitespace();
    let prog = words.next().ok_or_else(|| c.restart_empty.clone())?.to_string();
    let args: Vec<String> = words.map(str::to_string).collect();
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new(&prog).args(&args).output()
    })
    .await
    .map_err(|e| rend(&c.restart_spawn, &[("err", &e.to_string())]))?
    .map_err(|e| rend(&c.restart_nostart, &[("err", &e.to_string())]))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(rend(&c.restart_refused, &[("err", &err)]))
    }
}

/// Признак, что ИМЭНО ЭТОТ процесс — systemd-юнит: systemd выдаёт каждому
/// юниту `INVOCATION_ID` (и `NOTIFY_SOCKET` у Type=notify). Проверяять наличие
/// `/run/systemd/system` — ловушка: сокет есть на любом современном хосте,
/// в том числе когда бота подняли через nohup (проверено живьём 18.12.2026).
fn in_systemd() -> bool {
    systemd_env_set(
        std::env::var_os("INVOCATION_ID").as_deref(),
        std::env::var_os("NOTIFY_SOCKET").as_deref(),
    )
}

/// Детект отдельно от окружения — чтобы крыть тестами (в CI-сессии переменные
/// systemd могут быть унаследованы от вызывающего процесса).
fn systemd_env_set(
    invocation: Option<&std::ffi::OsStr>,
    notify: Option<&std::ffi::OsStr>,
) -> bool {
    invocation.is_some() || notify.is_some()
}

/// Справка — дословный порт `logic.js:323-350` (текст — texts.toml, chat.help_guide).
fn help_text(c: &crate::texts::Chat) -> String {
    crate::texts::render(&c.help_guide, &[("ver", env!("CARGO_PKG_VERSION"))])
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

/// Критерий «отправитель — админ» для видимости навыков: один на весь ход
/// (нужен и media-ветке [21.5] при отказе файла, и сборке блока [22]).
fn is_admin_sender(ctx: &Ctx, msg: &Message) -> bool {
    matches!((ctx.cfg.admin_user_id, msg.from.as_ref()), (Some(admin), Some(u)) if u.id.0 as i64 == admin)
}

/// Есть ли чем обработать отказанный файл: матчится хотя бы один навык тем же
/// критерием, что и injection_block (снимок из кэша — дешёвый fingerprint).
fn skills_can_handle(ctx: &Ctx, text: &str, is_admin: bool) -> bool {
    let snap = ctx.skills.snapshot(&ctx.cfg.skills_path);
    !skills::matched(&snap, text, is_admin).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_names_are_sanitised_and_unique_per_message() {
        // Точка-точка-слэш и не-ASCII не должны пролезть в имя файла.
        assert_eq!(inbox_file_name(7, "document", Some("../../etc/passwd")), "7-_.._etc_passwd");
        assert_eq!(inbox_file_name(9, "photo", None), "9-photo.jpg");
        assert_eq!(inbox_file_name(9, "video", None), "9-video.mp4");
        // Одно лишь «...» — это не имя, берём заголовок по виду медиа.
        assert_eq!(inbox_file_name(3, "document", Some("...")), "3-document.bin");
        // Пробелы/кириллица — в подчёркивания, расширение живёт.
        assert_eq!(inbox_file_name(11, "document", Some("злой файл.mp4")), "11-_________.mp4");
        // Длинное имя режется, путь от имени не собирается.
        let long = "a".repeat(200);
        let name = inbox_file_name(1, "document", Some(&long));
        assert!(name.chars().count() <= "1-".chars().count() + 64);
    }

    /// Секция `[chat]` из боевого texts.toml — для тестов рестарта.
    fn chat() -> crate::texts::Chat {
        crate::texts::load(std::path::Path::new("config/texts.toml")).expect("texts").chat
    }

    #[test]
    fn pod_systemd_schitaem_sebya_tolko_po_peremennym() {
        // Пустое окружение — не сервис, даже если /run/systemd/system существует.
        assert!(!systemd_env_set(None, None));
        assert!(systemd_env_set(Some("inv".as_ref()), None));
        assert!(systemd_env_set(None, Some("/run/systemd/notify".as_ref())));
    }

    #[tokio::test]
    async fn vne_systemd_vezhliviy_otkaz_bez_ubitiya_processa() {
        let err = run_restart("systemctl restart sych-rs-test.service", false, &chat())
            .await
            .expect_err("вне systemd рестарт обязан отказывать");
        assert!(err.contains("не под systemd"), "{err}");
    }

    #[tokio::test]
    async fn otkaz_komandy_prevrashchaetsya_v_prichinu() {
        // Команда есть, но она падает → человек получает причину, паники нет.
        let err = run_restart("false", true, &chat()).await.expect_err("false обязан упасть");
        assert!(err.contains("отказал") || err.contains("не стартовал"), "{err}");
        // Пустая команда — тоже отказ, а не паника.
        assert!(run_restart("   ", true, &chat()).await.is_err());
    }

    /// Песочница под тесты рестарт-потока: уникальный каталог в temp-dir,
    /// без пробелов (команда рестарта режется словами через пробел).
    fn restart_scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sych-restart-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("песочница");
        dir
    }

    /// То, что конвейер обязан гарантировать живьём: ack «перезагружаюсь»
    /// уходит ДО спавна команды. Команда здесь — скрипт, который при старте
    /// смотрит, записан ли уже ack-файл; ack в тесте пишется с намеренной
    /// задержкой, так что при обратной очерёдности (spawn раньше ответа)
    /// скрипт гарантированно застаёт отсутствие файла и тест краснеет.
    #[tokio::test]
    async fn restart_flow_garantirovan_no_ack_uspevaet_do_spawna_komandy() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = restart_scratch("order");
        let ack_file = dir.join("ack-sent");
        let outcome = dir.join("outcome");
        let script = dir.join("restart-cmd.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ -f \"{}\" ]; then echo with-ack > \"{}\"; else echo no-ack > \"{}\"; fi\n",
                ack_file.display(),
                outcome.display(),
                outcome.display()
            ),
        )
        .expect("скрипт");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("+x");

        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let flow = {
            let (sent, ack_file) = (sent.clone(), ack_file.clone());
            restart_flow(&script.display().to_string(), true, &chat(), move |text: String| {
                let (sent, ack_file) = (sent.clone(), ack_file.clone());
                async move {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    std::fs::write(&ack_file, "ack").expect("ack-файл");
                    sent.lock().unwrap().push(text);
                }
            })
            .await
        };

        assert!(matches!(flow, RestartFlow::Reloading), "{flow:?}");
        assert_eq!(*sent.lock().unwrap(), vec![chat().restart_reloading.clone()]);
        assert_eq!(
            std::fs::read_to_string(&outcome).expect("вердикт скрипта").trim(),
            "with-ack",
            "команда рестарта обязана стартовать, только когда ack уже ушёл"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ack ушёл, а команда подвела (polkit, кривой бинарь) — человек видит
    /// и обещание, и его опровержение; процесс при этом живёт дальше.
    #[tokio::test]
    async fn restart_flow_esli_komanda_podvela_prichinu_dokladyvaem_vtorym() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let flow = {
            let sent = sent.clone();
            restart_flow("false", true, &chat(), move |text: String| {
                let sent = sent.clone();
                async move { sent.lock().unwrap().push(text) }
            })
            .await
        };
        match flow {
            RestartFlow::FailedAfterAck(reason) => {
                assert!(reason.contains("отказал") || reason.contains("не стартовал"), "{reason}");
            }
            other => panic!("ожидался отказ после ack, получил {other:?}"),
        }
        // Первым ушёл именно ack, вторым — уже причина (её шлёт вызывающий).
        assert_eq!(*sent.lock().unwrap(), vec![chat().restart_reloading.clone()]);
    }

    /// Вне systemd обещание «перезагружаюсь» — ложь: ни ack, ни команды,
    /// только честная причина (прежнее поведение M3 сохранено).
    #[tokio::test]
    async fn restart_flow_vne_systemd_ne_obeshchaet_perezagruzki() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let flow = {
            let sent = sent.clone();
            restart_flow("true", false, &chat(), move |text: String| {
                let sent = sent.clone();
                async move { sent.lock().unwrap().push(text) }
            })
            .await
        };
        match flow {
            RestartFlow::Refused(reason) => assert!(reason.contains("не под systemd"), "{reason}"),
            other => panic!("ожидался отказ без ack, получил {other:?}"),
        }
        assert!(sent.lock().unwrap().is_empty(), "обещание вне systemd недопустимо");
    }
}
