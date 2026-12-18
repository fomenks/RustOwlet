//! Медиа-конвейер (архитектура §5.2, §3.3 карты): классификация вложений,
//! лимит 20 МБ, MIME-allowlist как у Сыча (logic.js:540-560), data-URL для
//! vision-частей: фото/стикер → image_url, видео → нестандартный video_url
//! LiteLLM (протокол §1c/§1e: видео как image_url — HTTP 400), текстовые
//! документы → конвейер текста.
//!
//! Голосовые/аудио — не сюда: ветка-заглушка в pipeline до M4.
//! Картинки по URL (SSRF-политика) — M3, по вехам §12.

use serde_json::{json, Value};

/// Потолок getFile у Telegram — 20 МБ; Сыч проверял его до скачивания
/// («видос жирный пиздец» / «файл тяжелый», logic.js:531,551).
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

/// Allowlist документов — дословный список из logic.js:542-547 (то, что «ест»
/// модель) + image/* отдельной строкой решения.
pub const DOCUMENT_MIME_ALLOWLIST: &[&str] = &[
    "application/pdf",
    "application/x-javascript",
    "text/javascript",
    "application/x-python",
    "text/x-python",
    "text/plain",
    "text/html",
    "text/css",
    "text/md",
    "text/csv",
    "text/xml",
    "text/rtf",
];

/// Что делает конвейер с вложением после скачивания.
#[derive(Debug, Clone, PartialEq)]
pub enum Prepared {
    /// vision-часть: часть content-массива + тип для ставок (фото/видео).
    Vision { part: Value, kind: VisionKind },
    /// Текстовый документ — содержимое идёт в текст сообщения (лимитировано).
    TextDoc { name: String, text: String },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VisionKind {
    Image,
    Video,
}

/// Причина честного отказа (сообщается in-character, не молчком).
#[derive(Debug, Clone, PartialEq)]
pub enum Reject {
    /// Больше 20 МБ — порт «🐢/🐘»-строчек Сыча.
    TooBig,
    /// Формат вне allowlist — «🗿 Эт че за формат?».
    BadFormat(String),
    /// PDF/двоичный документ: OpenAI-совместимый эндпоинт file-частей не
    /// принимает (протокол проверял только image_url/video_url) — docs/03.
    UnreadableDoc(String),
}

impl Reject {
    /// Persona-тексты — порт logic.js:532, 552, 556.
    pub fn persona_line(&self) -> String {
        match self {
            Reject::TooBig => "🐢 Братан, жирно (больше 20 МБ). Я не грузчик, таскать такое. Сожми или обрежь.".to_string(),
            Reject::BadFormat(m) => format!("🗿 Эт че за формат? `{m}` я не читаю. Давай PDF, текст или картинку."),
            Reject::UnreadableDoc(m) => format!("🗿 Формат `{m}` в этом API целиком не перевариваю — кинь текстом или картинкой."),
        }
    }
}

/// Сколько текста документа пускаем в промпт (остальное — многоточие):
/// промпт и так большой, а reasoning-модель на 50 КБ простыне глупеет.
pub const DOC_TEXT_CAP: usize = 8000;

/// Готовит содержимое файла к конвейеру. `mime` — из метаданных Telegram
/// (для фото их нет — там всегда image/jpeg по выбору размера, для стикеров —
/// image/webp, как делал Сыч). `animated` — анимированный/видео-стикер: их
/// Сыч пропускал (logic.js:501), пропускаем и мы — emoji-подпись остаётся.
pub fn prepare(
    kind: &str,
    mime: &str,
    file_size: u64,
    animated_sticker: bool,
    name: Option<&str>,
    bytes: &[u8],
) -> Result<Prepared, Reject> {
    match kind {
        "photo" => {
            check_size(file_size)?;
            Ok(vision_part(VisionKind::Image, "image/jpeg", bytes))
        }
        "sticker" => {
            check_size(file_size)?;
            if animated_sticker {
                // Подпись эмодзи добавлена в текст выше по конвейеру; картинку
                // не тащим — движок модели статичный webp не переваривает.
                return Err(Reject::BadFormat("анимированный стикер".into()));
            }
            Ok(vision_part(VisionKind::Image, "image/webp", bytes))
        }
        "video" => {
            check_size(file_size)?;
            let mime = if mime.is_empty() { "video/mp4" } else { mime };
            if mime != "video/mp4" {
                return Err(Reject::BadFormat(mime.to_string()));
            }
            Ok(vision_part(VisionKind::Video, mime, bytes))
        }
        "document" => {
            check_size(file_size)?;
            let is_text_like = mime.starts_with("text/")
                && mime != "text/rtf"
                && mime != "text/xml"
                && mime != "text/html";
            if mime.starts_with("image/") && mime != "image/svg+xml" {
                return Ok(vision_part(VisionKind::Image, mime, bytes));
            }
            if !DOCUMENT_MIME_ALLOWLIST.contains(&mime) {
                return Err(Reject::BadFormat(mime.to_string()));
            }
            if is_text_like {
                let full = String::from_utf8_lossy(bytes);
                let text = truncate_chars(&full, DOC_TEXT_CAP);
                return Ok(Prepared::TextDoc {
                    name: name.unwrap_or("документ").to_string(),
                    text,
                });
            }
            // PDF и «двуноемыслящие» форматы: эндпоинт file-частей не понимает
            // (протокол §1), честный отказ вместо гарантированного 400.
            Err(Reject::UnreadableDoc(mime.to_string()))
        }
        other => Err(Reject::BadFormat(other.to_string())),
    }
}

fn check_size(file_size: u64) -> Result<(), Reject> {
    if file_size > MAX_FILE_BYTES {
        return Err(Reject::TooBig);
    }
    Ok(())
}

fn vision_part(kind: VisionKind, mime: &str, bytes: &[u8]) -> Prepared {
    let url = data_url(mime, bytes);
    let part = match kind {
        VisionKind::Image => json!({"type": "image_url", "image_url": {"url": url}}),
        // LiteLLM-расширение (протокол §1e): как image_url — HTTP 400.
        VisionKind::Video => json!({"type": "video_url", "video_url": {"url": url}}),
    };
    Prepared::Vision { part, kind }
}

/// data-URL: `data:<mime>;base64,<payload>`. Base64 — свой код (60 строк),
/// crate `base64` в строгой таблице зависимостей §2.2 отсутствует.
pub fn data_url(mime: &str, bytes: &[u8]) -> String {
    let mut out = String::with_capacity(mime.len() + 14 + bytes.len().div_ceil(3) * 4);
    out.push_str("data:");
    out.push_str(mime);
    out.push_str(";base64,");
    encode_base64(bytes, &mut out);
    out
}

fn truncate_chars(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        return s.to_string();
    }
    let cut: String = s.chars().take(cap).collect();
    format!("{cut}…[обрезано]")
}

// ---------- base64 (стандартный алфавит, с выравниванием) ----------

/// Стандартный алфавит base64.
const B64_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_base64(input: &[u8], out: &mut String) {
    let chunks = input.chunks(3);
    for chunk in chunks {
        let b = [
            chunk.first().copied().unwrap_or(0) as u32,
            chunk.get(1).copied().unwrap_or(0) as u32,
            chunk.get(2).copied().unwrap_or(0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(B64_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(B64_ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::store::Store;

    #[test]
    fn base64_matches_python_vectors() {
        // Векторы из `base64.b64encode` (Python): '', 'f', 'fo', 'foo', 'foob',
        // 'fooba', 'foobar' + русская строка.
        let cases = [
            (&b""[..], ""),
            (&b"f"[..], "Zg=="),
            (&b"fo"[..], "Zm8="),
            (&b"foo"[..], "Zm9v"),
            (&b"foob"[..], "Zm9vYg=="),
            (&b"fooba"[..], "Zm9vYmE="),
            (&b"foobar"[..], "Zm9vYmFy"),
            ("сыч".as_bytes(), "0YHRi9GH"),
        ];
        for (input, want) in cases {
            let mut got = String::new();
            encode_base64(input, &mut got);
            assert_eq!(got, want, "вход: {input:?}");
        }
    }

    #[test]
    fn data_url_shape() {
        let url = data_url("image/png", b"f");
        assert_eq!(url, "data:image/png;base64,Zg==");
    }

    #[test]
    fn photo_becomes_image_url_part() {
        let p = prepare("photo", "image/jpeg", 1000, false, None, b"fo").unwrap();
        let Prepared::Vision { part, kind } = p else { panic!("ожидался vision") };
        assert_eq!(kind, VisionKind::Image);
        assert_eq!(part["type"], "image_url");
        assert_eq!(part["image_url"]["url"], "data:image/jpeg;base64,Zm8=");
    }

    #[test]
    fn video_becomes_video_url_part_with_mime_defaults() {
        let p = prepare("video", "", 5_000_000, false, None, b"foo").unwrap();
        let Prepared::Vision { part, kind } = p else { panic!("ожидался vision") };
        assert_eq!(kind, VisionKind::Video);
        assert_eq!(part["type"], "video_url");
        assert_eq!(part["video_url"]["url"], "data:video/mp4;base64,Zm9v");
        // webm-видео — не allowlist (Сыч брал mime как есть, но у нас только mp4 проверен).
        assert_eq!(
            prepare("video", "video/webm", 100, false, None, b"x"),
            Err(Reject::BadFormat("video/webm".into()))
        );
    }

    #[test]
    fn size_limit_rejects_before_any_work() {
        assert_eq!(
            prepare("video", "video/mp4", MAX_FILE_BYTES + 1, false, None, b"x"),
            Err(Reject::TooBig)
        );
        assert_eq!(
            prepare("document", "text/plain", MAX_FILE_BYTES + 1, false, None, b"x"),
            Err(Reject::TooBig)
        );
    }

    #[test]
    fn document_allowlist_ports_sych_list() {
        // Текст — в текстовый конвейер.
        let p = prepare("document", "text/plain", 50, false, Some("записки.txt"), "привет".as_bytes()).unwrap();
        let Prepared::TextDoc { name, text } = p else { panic!("ожидался текст") };
        assert_eq!(name, "записки.txt");
        assert_eq!(text, "привет");
        // PDF — в allowlist Сыча, но our API file-частей не ест: честный отказ.
        assert_eq!(
            prepare("document", "application/pdf", 50, false, None, b"%PDF"),
            Err(Reject::UnreadableDoc("application/pdf".into()))
        );
        // Вне списка — «эт че за формат».
        assert_eq!(
            prepare("document", "application/x-msdownload", 50, false, None, b"MZ"),
            Err(Reject::BadFormat("application/x-msdownload".into()))
        );
        // Картинка, присланная документом — всё ещё картинка.
        let p = prepare("document", "image/png", 50, false, None, b"fo").unwrap();
        assert!(matches!(p, Prepared::Vision { kind: VisionKind::Image, .. }));
    }

    #[test]
    fn animated_sticker_is_skipped_like_scythe() {
        assert_eq!(
            prepare("sticker", "image/webp", 50, true, None, b"x"),
            Err(Reject::BadFormat("анимированный стикер".into()))
        );
        let p = prepare("sticker", "image/webp", 50, false, None, b"fo").unwrap();
        let Prepared::Vision { part, .. } = p else { panic!("ожидался vision") };
        assert_eq!(part["image_url"]["url"], "data:image/webp;base64,Zm8=");
    }

    #[test]
    fn long_document_is_truncated() {
        let long = "а".repeat(DOC_TEXT_CAP + 1000);
        let p = prepare("document", "text/plain", 20_000, false, None, long.as_bytes()).unwrap();
        let Prepared::TextDoc { text, .. } = p else { panic!("ожидался текст") };
        assert!(text.chars().count() <= DOC_TEXT_CAP + "…[обрезано]".chars().count());
        assert!(text.ends_with("…[обрезано]"));
    }

    // ---------- живые vision-доказательства (протокол §1c/§1e) ----------

    /// Прогон: `set -a; . ./.env; set +a; cargo test --lib live_vision -- --ignored --nocapture`.
    /// Красный круг 64×64 и 1-секундное testsrc-видео из протокола §1.
    async fn real_llm_ctx() -> (Arc<dyn crate::llm::Llm>, crate::config::Config, Store) {
        let cfg = crate::config::Config::from_env().expect(".env должен быть загружен");
        let pins = crate::net::parse_pins(&cfg.ip_pins).unwrap();
        let http = crate::net::build_client(&pins).unwrap();
        let dir = std::env::temp_dir().join(format!("sych-test-{}-livevision", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), cfg.tz).await.unwrap();
        let llm: Arc<dyn crate::llm::Llm> =
            Arc::new(crate::llm::LlmClient::new(http.clone(), &cfg, store.clone()));
        (llm, cfg, store)
    }

    #[tokio::test]
    #[ignore = "живой LLM-вызов; прогонять вручную флагом --ignored"]
    async fn live_vision_photo_red_circle() {
        let (llm, cfg, store) = real_llm_ctx().await;
        let bytes = std::fs::read("/tmp/opencode/probe/red_circle.png").unwrap();
        let Prepared::Vision { part, .. } = prepare("photo", "image/png", bytes.len() as u64, false, None, &bytes).unwrap() else {
            panic!("png обязан стать vision-частью");
        };
        let ctx = crate::llm::roles::AnswerCtx {
            chat_id: -901,
            sender_name: "Тест",
            text: "Что на картинке? Одно короткое предложение.",
            reply_text: None,
            spontaneous: false,
            history_block: "",
            personal_info: "",
            search_block: "",
            parts: vec![part],
            budget: crate::llm::roles::AnswerBudget::Grounded,
        };
        let reply = crate::llm::roles::answer(&llm, &cfg, &ctx).await.unwrap();
        println!("--- vision/фото: {reply}");
        let lower = reply.to_lowercase();
        assert!(lower.contains("красн") || lower.contains("круг"), "модель обязана увидеть красный круг: {reply}");
        store.shutdown().await;
    }

    #[tokio::test]
    #[ignore = "живой LLM-вызов; прогонять вручную флагом --ignored"]
    async fn live_vision_video_probe() {
        let (llm, cfg, store) = real_llm_ctx().await;
        let bytes = std::fs::read("/tmp/opencode/probe/probe.mp4").unwrap();
        let Prepared::Vision { part, .. } = prepare("video", "video/mp4", bytes.len() as u64, false, None, &bytes).unwrap() else {
            panic!("mp4 обязан стать video_url-частью");
        };
        let ctx = crate::llm::roles::AnswerCtx {
            chat_id: -902,
            sender_name: "Тест",
            text: "Что в этом видео? Одно короткое предложение.",
            reply_text: None,
            spontaneous: false,
            history_block: "",
            personal_info: "",
            search_block: "",
            parts: vec![part],
            budget: crate::llm::roles::AnswerBudget::Video,
        };
        let reply = crate::llm::roles::answer(&llm, &cfg, &ctx).await.unwrap();
        println!("--- vision/видео: {reply}");
        assert!(!reply.trim().is_empty());
        store.shutdown().await;
    }
}
