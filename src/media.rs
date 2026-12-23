//! Медиа-конвейер (архитектура §5.2, §3.3 карты): классификация вложений,
//! лимит 20 МБ, MIME-allowlist как у Сыча (logic.js:540-560), data-URL для
//! vision-частей: фото/стикер → image_url, видео → нестандартный video_url
//! LiteLLM (протокол §1c/§1e: видео как image_url — HTTP 400), текстовые
//! документы → конвейер текста.
//!
//! Голосовые/аудио — не сюда: ветка-заглушка в pipeline до M4.
//! Картинки по URL (SSRF-политика) — M3, по вехам §12.

use serde_json::{json, Value};
use crate::texts::{render, Chat};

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
    /// vision-часть: часть content-массива + тип для ставок (фото/видео) +
    /// сырые байты (контракт ATTACH §1в: фото из поиска докидывается к ответу
    /// отдельным аттачем, vision при этом остаётся).
    Vision { part: Value, kind: VisionKind, bytes: Vec<u8> },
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
    /// Persona-тексты — порт logic.js:532, 552, 556 (реплики — texts.toml, §3.30).
    pub fn persona_line(&self, c: &Chat) -> String {
        match self {
            Reject::TooBig => c.media_too_big.clone(),
            Reject::BadFormat(m) => render(&c.media_bad_format, &[("mime", m)]),
            Reject::UnreadableDoc(m) => render(&c.media_unreadable, &[("mime", m)]),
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
    c: &Chat,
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
                let text = truncate_chars(&full, DOC_TEXT_CAP, &c.doc_cut);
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
    Prepared::Vision { part, kind, bytes: bytes.to_vec() }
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

fn truncate_chars(s: &str, cap: usize, marker: &str) -> String {
    if s.chars().count() <= cap {
        return s.to_string();
    }
    let cut: String = s.chars().take(cap).collect();
    format!("{cut}{marker}")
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

// ---------- Картинки по URL: SSRF-политика (M3, §13.10) ----------

/// Порт regex Сыча logic.js:576: /https?:\/\/[^\s]+?\.(jpg|jpeg|png|webp|gif|bmp)/i
/// (ленивая — хвост вида `?x=1` в матч не попадает). Возвращает первую ссылку-картинку.
pub fn extract_image_url(text: &str) -> Option<String> {
    static RE: std::sync::OnceLock<fancy_regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        fancy_regex::Regex::new(r"(?i)https?://[^\s]+?\.(jpg|jpeg|png|webp|gif|bmp)")
            .expect("регулярка из константы")
    });
    re.find(text).ok().flatten().map(|m| m.as_str().to_string())
}

/// Адреса, в которые бот не ходит никогда (SSRF: metadata-облака, соседние
/// сервисы, сам хост). Проверяется и сам хост, и каждый редирект.
pub fn is_forbidden_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr as I;
    match ip {
        I::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                // 0.0.0.0/8 «эта сеть» + carrier-grade NAT 100.64.0.0/10 —
                // в std отдельных предикатов нет.
                || o[0] == 0
                // CGNAT 100.64.0.0/10: второй октет 64..=127, то есть старшие
                // два бита ровно «01».
                || (o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000)
        }
        I::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            // ::ffff:a.b.c.d — IPv4-мэппинг: решаем по вложенному v4.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(I::V4(v4));
            }
            let s = v6.segments();
            // fc00::/7 (ULA) и fe80::/10 (link-local) — вручную, std-API нет.
            (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Host в allowlist доменов (пустой allowlist = «домены не ограничены», но
/// IP-политика всё равно действует). Совпадение точное или по поддомену.
fn domain_allowed(host: &str, allow: &str) -> bool {
    let allow = allow.trim();
    if allow.is_empty() {
        return true;
    }
    let host = host.trim_start_matches('[').trim_end_matches(']').to_lowercase();
    allow.split(',').map(str::trim).filter(|d| !d.is_empty()).any(|d| {
        let d = d.trim_start_matches('.').to_lowercase();
        host == d || host.ends_with(&format!(".{d}"))
    })
}

/// Первичная проверка URL (схема/домен/IP-литерал). Отдельная функция — чтобы
/// политику можно было крыть юнитами без сети.
pub fn ssrf_check_url(url: &reqwest::Url, allow_domains: &str) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("схема {} не http(s)", url.scheme()));
    }
    let host = url.host_str().ok_or("в URL нет хоста")?;
    if !domain_allowed(host, allow_domains) {
        return Err(format!("домен {host} не в SYCH_SEARCH_DOMAINS_ALLOW"));
    }
    // url crate отдаёт IPv6-литерал в скобках («[::1]») — снимаем, иначе parse не сработает.
    if let Ok(ip) = host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>()
        && is_forbidden_ip(ip)
    {
        return Err(format!("{ip} — приватный/служебный адрес"));
    }
    Ok(())
}

/// Все адрес(а) хоста публичные? Резолвим стандартным механизмом (без new-крейтов):
/// любой приватный ответ DNS — отказ (conservative: split-horizon не проходим).
pub async fn ssrf_check_host(url: &reqwest::Url) -> Result<(), String> {
    let host = url.host_str().ok_or("в URL нет хоста")?;
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok()
    {
        return Ok(()); // литерал уже проверен в ssrf_check_url
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let hostp = (host.to_string(), port);
    let addrs: Vec<std::net::IpAddr> = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs as _;
        match hostp.to_socket_addrs() {
            Ok(it) => it.map(|a| a.ip()).collect(),
            Err(_) => Vec::new(),
        }
    })
    .await
    .map_err(|e| format!("резолв {host}: {e}"))?;
    if addrs.is_empty() {
        return Err(format!("{host} не резолвится"));
    }
    if let Some(bad) = addrs.iter().find(|ip| is_forbidden_ip(**ip)) {
        return Err(format!("{host} резолвится в запрещённый {bad}"));
    }
    Ok(())
}

/// Картинка по URL → vision-часть. Полный круг проверок (§13.10):
/// http(s) → allowlist домена → резолв в публичные адреса → запрос БЕЗ
/// автосредиректов и перепроверка каждого Location → content-type image/* →
/// тело ≤ лимита. Ошибка — человекочитаемая строка для лога, конвейер
/// продолжает отвечать текстом.
pub async fn fetch_url_image(allow_domains: &str, max_bytes: u64, raw: &str, c: &Chat) -> Result<Prepared, String> {
    let mut url: reqwest::Url = raw.try_into().map_err(|e| format!("кривой URL: {e}"))?;
    for hop in 0..=3usize {
        ssrf_check_url(&url, allow_domains)?;
        ssrf_check_host(&url).await?;
        // Клиент на каждый hop: redirect Policy::none, чтобы редирект не утащил
        // в loopback «внутри» одного запроса.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) sych-rs")
            .build()
            .map_err(|e| e.to_string())?;
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| format!("запрос не дошёл: {e}"))?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("редирект без Location")?;
            url = url.join(loc).map_err(|e| format!("кривой Location: {e}"))?;
            tracing::debug!("картинка-URL: редирект {hop} → {url}");
            continue;
        }
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .split(';')
            .next()
            .unwrap_or("image/jpeg")
            .to_string();
        if !ctype.starts_with("image/") {
            return Err(format!("это не картинка ({ctype})"));
        }
        if let Some(len) = resp.content_length()
            && len > max_bytes
        {
            return Err(format!("{} байт — больше лимита {max_bytes}", len));
        }
        // Тело читаем посчётно: response.chunk() без внешних крейтов, счётчик
        // отсекает жадный ответ ровно на лимите (second gate после content-length).
        let mut body: Vec<u8> = Vec::new();
        let mut resp = resp;
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("тело оборвалось: {e}"))? {
            if body.len() + chunk.len() > max_bytes as usize {
                return Err("тело больше лимита (по факту скачивания)".into());
            }
            body.extend_from_slice(&chunk);
        }
        if body.is_empty() {
            return Err("пустое тело".into());
        }
        // kind «document»+image/* mime = «картинка-документ»: тот же vision-путь
        // с фактическим mime (png/webp/gif эндпоинт принимает как есть).
        return prepare("document", &ctype, body.len() as u64, false, None, &body, c)
            .map_err(|r| r.persona_line(c));
    }
    Err("слишком много редиректов".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tx() -> crate::texts::Texts {
        crate::texts::load(std::path::Path::new("config/texts.toml")).expect("texts")
    }

    fn chat() -> Chat {
        tx().chat
    }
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
        let p = prepare("photo", "image/jpeg", 1000, false, None, b"fo", &chat()).unwrap();
        let Prepared::Vision { part, kind, .. } = p else { panic!("ожидался vision") };
        assert_eq!(kind, VisionKind::Image);
        assert_eq!(part["type"], "image_url");
        assert_eq!(part["image_url"]["url"], "data:image/jpeg;base64,Zm8=");
    }

    #[test]
    fn video_becomes_video_url_part_with_mime_defaults() {
        let p = prepare("video", "", 5_000_000, false, None, b"foo", &chat()).unwrap();
        let Prepared::Vision { part, kind, .. } = p else { panic!("ожидался vision") };
        assert_eq!(kind, VisionKind::Video);
        assert_eq!(part["type"], "video_url");
        assert_eq!(part["video_url"]["url"], "data:video/mp4;base64,Zm9v");
        // webm-видео — не allowlist (Сыч брал mime как есть, но у нас только mp4 проверен).
        assert_eq!(
            prepare("video", "video/webm", 100, false, None, b"x", &chat()),
            Err(Reject::BadFormat("video/webm".into()))
        );
    }

    #[test]
    fn size_limit_rejects_before_any_work() {
        assert_eq!(
            prepare("video", "video/mp4", MAX_FILE_BYTES + 1, false, None, b"x", &chat()),
            Err(Reject::TooBig)
        );
        assert_eq!(
            prepare("document", "text/plain", MAX_FILE_BYTES + 1, false, None, b"x", &chat()),
            Err(Reject::TooBig)
        );
    }

    #[test]
    fn document_allowlist_ports_sych_list() {
        // Текст — в текстовый конвейер.
        let p = prepare("document", "text/plain", 50, false, Some("записки.txt"), "привет".as_bytes(), &chat()).unwrap();
        let Prepared::TextDoc { name, text } = p else { panic!("ожидался текст") };
        assert_eq!(name, "записки.txt");
        assert_eq!(text, "привет");
        // PDF — в allowlist Сыча, но our API file-частей не ест: честный отказ.
        assert_eq!(
            prepare("document", "application/pdf", 50, false, None, b"%PDF", &chat()),
            Err(Reject::UnreadableDoc("application/pdf".into()))
        );
        // Вне списка — «эт че за формат».
        assert_eq!(
            prepare("document", "application/x-msdownload", 50, false, None, b"MZ", &chat()),
            Err(Reject::BadFormat("application/x-msdownload".into()))
        );
        // Картинка, присланная документом — всё ещё картинка.
        let p = prepare("document", "image/png", 50, false, None, b"fo", &chat()).unwrap();
        assert!(matches!(p, Prepared::Vision { kind: VisionKind::Image, .. }));
    }

    #[test]
    fn animated_sticker_is_skipped_like_scythe() {
        assert_eq!(
            prepare("sticker", "image/webp", 50, true, None, b"x", &chat()),
            Err(Reject::BadFormat("анимированный стикер".into()))
        );
        let p = prepare("sticker", "image/webp", 50, false, None, b"fo", &chat()).unwrap();
        let Prepared::Vision { part, .. } = p else { panic!("ожидался vision") };
        assert_eq!(part["image_url"]["url"], "data:image/webp;base64,Zm8=");
    }

    #[test]
    fn long_document_is_truncated() {
        let long = "а".repeat(DOC_TEXT_CAP + 1000);
        let p = prepare("document", "text/plain", 20_000, false, None, long.as_bytes(), &chat()).unwrap();
        let Prepared::TextDoc { text, .. } = p else { panic!("ожидался текст") };
        assert!(text.chars().count() <= DOC_TEXT_CAP + "…[обрезано]".chars().count());
        assert!(text.ends_with("…[обрезано]"));
    }

    #[test]
    fn ssrf_ip_policy_table() {
        // Приёмка M3: 127.0.0.1, 10.x, 169.254.169.254, ::1 и вся остальная
        // внутренняя адресация обязаны быть отбиты.
        let forbidden = [
            "127.0.0.1", "127.5.5.5", "::1", "10.0.0.5", "10.255.255.255", "172.16.3.4",
            "192.168.0.1", "169.254.169.254", "0.0.0.0", "100.64.0.1", "100.127.9.9",
            "224.0.0.1", "fe80::1", "fc00::1", "fd12:3456::7890", "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ];
        for a in forbidden {
            let ip: std::net::IpAddr = a.parse().unwrap();
            assert!(is_forbidden_ip(ip), "{a} обязан быть запрещён");
        }
        let allowed = [
            "8.8.8.8", "1.1.1.1", "149.154.167.220", "185.15.59.224",
            "2606:2800:220:1de:21c0:d972:1f2:2a", "2001:4860:4860::8888",
        ];
        for a in allowed {
            let ip: std::net::IpAddr = a.parse().unwrap();
            assert!(!is_forbidden_ip(ip), "{a} обязан быть разрешён");
        }
    }

    #[test]
    fn ssrf_url_checks() {
        let deny = ["http://127.0.0.1/a.png", "http://[::1]/a.png", "http://10.1.2.3/a.jpg",
                    "http://169.254.169.254/latest/meta-data.png", "ftp://example.com/a.png"];
        for u in deny {
            let url: reqwest::Url = u.parse().unwrap();
            assert!(ssrf_check_url(&url, "").is_err(), "обязан отбит: {u}");
        }
        let ok: reqwest::Url = "http://8.8.8.8/a.png".parse().unwrap();
        assert!(ssrf_check_url(&ok, "").is_ok(), "публичный IP-литерал проходит");

        // Allowlist доменов (SYCH_SEARCH_DOMAINS_ALLOW), поддомены включительно.
        let sub: reqwest::Url = "https://cdn.example.com/a.png".parse().unwrap();
        assert!(ssrf_check_url(&sub, "example.com").is_ok());
        let evil: reqwest::Url = "https://evil.com/a.png".parse().unwrap();
        assert!(ssrf_check_url(&evil, "example.com").is_err());
        let fake: reqwest::Url = "https://notexample.com/a.png".parse().unwrap();
        assert!(ssrf_check_url(&fake, "example.com").is_err(), "хвост-подстрока не прокатывает");
    }

    #[tokio::test]
    async fn ssrf_host_resolution_rejects_localhost_name() {
        // «localhost» резолвится в ::1/127.0.0.1 — политика обязана смотреть на
        // адрес после резолва, а не только на литералы.
        let url: reqwest::Url = "http://localhost:9/x.png".parse().unwrap();
        ssrf_check_url(&url, "").unwrap(); // сам хост — не литерал, тут чисто
        let err = ssrf_check_host(&url).await.expect_err("localhost в приват — отказ");
        assert!(err.contains("запрещ") || err.contains("не резолвится"), "{err}");
    }

    #[test]
    fn extract_image_url_ports_js_regex() {
        assert_eq!(
            extract_image_url("вот https://x.com/a.PNG?y=1 смотри").as_deref(),
            Some("https://x.com/a.PNG"),
            "ленивая регулярка: query в матч не входит"
        );
        assert_eq!(
            extract_image_url("https://a.b/img.jpeg").as_deref(),
            Some("https://a.b/img.jpeg")
        );
        // Паритет с JS: регулярка без якоря, «.gif» матчится и внутри «.gifz» —
        // берётся префикс (у Сыча ровно так же, logic.js:574).
        assert_eq!(
            extract_image_url("https://a.b/x.gifz").as_deref(),
            Some("https://a.b/x.gif")
        );
        assert!(extract_image_url("текст без ссылок").is_none());
    }

    // ---------- живые vision-доказательства (протокол §1c/§1e) ----------

    /// Фикстуры репо (tests/fixtures/) — бинарники в git, рецепт перегенерации
    /// в tests/fixtures/README.md: /tmp не используем, перезагрузка машины
    /// стирает артефакты, а live-доказательства должны переживать её сами.
    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name),
        )
        .unwrap_or_else(|e| panic!("фикстура tests/fixtures/{name} обязана лежать в репо: {e}"))
    }

    /// Прогон: `set -a; . ./.env; set +a; cargo test --lib live_vision -- --ignored --nocapture`.
    async fn real_llm_ctx(tag: &str) -> (Arc<dyn crate::llm::Llm>, crate::config::Config, Store) {
        let cfg = crate::config::Config::from_env().expect(".env должен быть загружен");
        let pins = crate::net::parse_pins(&cfg.ip_pins).unwrap();
        let http = crate::net::build_client(&pins).unwrap();
        // тег: параллельные live-тесты не делят одну БД (миграции не спорят).
        let dir = std::env::temp_dir().join(format!("sych-test-{}-live-{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), cfg.tz).await.unwrap();
        let llm: Arc<dyn crate::llm::Llm> =
            Arc::new(crate::llm::LlmClient::new(http.clone(), &cfg, store.clone()));
        (llm, cfg, store)
    }

    #[tokio::test]
    #[ignore = "живой LLM-вызов; прогонять вручную флагом --ignored"]
    async fn live_vision_photo_red_circle() {
        let (llm, cfg, store) = real_llm_ctx("vision-photo").await;
        let bytes = fixture("red_circle.png");
        let Prepared::Vision { part, .. } = prepare("photo", "image/png", bytes.len() as u64, false, None, &bytes, &chat()).unwrap() else {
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
            skills_block: "",
            parts: vec![part],
            budget: crate::llm::roles::AnswerBudget::Grounded,
        };
        let reply = crate::llm::roles::answer(&llm, &cfg, &tx(), &ctx).await.unwrap();
        println!("--- vision/фото: {reply}");
        let lower = reply.to_lowercase();
        assert!(lower.contains("красн") || lower.contains("круг"), "модель обязана увидеть красный круг: {reply}");
        store.shutdown().await;
    }

    #[tokio::test]
    #[ignore = "живой LLM-вызов; прогонять вручную флагом --ignored"]
    async fn live_vision_video_probe() {
        let (llm, cfg, store) = real_llm_ctx("vision-video").await;
        let bytes = fixture("probe.mp4");
        let Prepared::Vision { part, .. } = prepare("video", "video/mp4", bytes.len() as u64, false, None, &bytes, &chat()).unwrap() else {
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
            skills_block: "",
            parts: vec![part],
            budget: crate::llm::roles::AnswerBudget::Video,
        };
        let reply = crate::llm::roles::answer(&llm, &cfg, &tx(), &ctx).await.unwrap();
        println!("--- vision/видео: {reply}");
        assert!(!reply.trim().is_empty());
        store.shutdown().await;
    }
}
