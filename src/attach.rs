//! Контракт ATTACH (исходящие медиа, lead brief media-out): строки вида
//! `[[ATTACH:<путь>]]` или `[[ATTACH:<тип>=<путь>]]` (тип photo|video|audio|
//! voice|document|auto) приходят из недоверенных источников — stdout навыков и
//! вывод модели. Здесь маркеры вырезаются из текста, а файлы проходят полный
//! досмотр: canonicalize + allowlist-корни (каталог навыков, `data/inbox` и
//! `data/media-out`, доп. SYCH_MEDIA_OUT_DIRS) и стоп-лист файлов БД, размеры,
//! магик-байты и авто-типизация. Всё
//! отклонённое уходит в `rejected` с причиной и warning в лог; текст ответа при
//! этом остаётся чистым — маркеры наружу не уходят.
//!
//! Гифы наружу всегда едут документом: Bot API ботам анимации не доверяет.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use fancy_regex::Regex;

use crate::config::Config;
use crate::tg::MediaKind;

/// Не больше четырёх аттачей на один ответ (лид-бриф §2).
pub const MAX_ATTACHMENTS: usize = 4;
/// Лимит подписи к медиа в Bot API, знаков; длиннее — медиа уходит без caption.
pub const CAPTION_LIMIT: usize = 1024;
/// Фото тяжелей 10 МБ Bot API не принимает (отдельный от прочего медиа лимит).
pub const PHOTO_MAX_MB: u32 = 10;

/// Размерные лимиты: фото — жёсткие 10 МБ, прочее — knob SYCH_MEDIA_OUT_MAX_MB.
#[derive(Debug, Clone, Copy)]
pub struct MediaLimits {
    pub photo_bytes: u64,
    pub other_bytes: u64,
}

impl MediaLimits {
    pub fn from_cfg(cfg: &Config) -> Self {
        Self {
            photo_bytes: u64::from(PHOTO_MAX_MB) * 1024 * 1024,
            other_bytes: u64::from(cfg.media_out_max_mb) * 1024 * 1024,
        }
    }
}

/// Причина отказа — по ней вызывающий подбирает отказной текст из [chat].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// Файла нет / не читается.
    NotFound,
    /// Canonicalized-путь вне allowlist-корней (включая symlink-побеги).
    OutsideRoots,
    /// Не влезает в размерный лимит.
    TooLarge,
    /// Заявленный тип не совпал с содержимым.
    TypeMismatch,
    /// Тип содержимого не опознан вовсе (для typed-маркеров).
    BadFormat,
    /// Свыше MAX_ATTACHMENTS аттачей на ответ.
    TooMany,
}

impl RejectReason {
    /// Ключ отказного текста из секции [chat] файла texts.toml.
    pub fn text_key(self) -> &'static str {
        match self {
            RejectReason::NotFound | RejectReason::OutsideRoots => "media_denied_path",
            RejectReason::TooLarge => "media_too_large",
            RejectReason::TypeMismatch | RejectReason::BadFormat => "media_bad_type",
            RejectReason::TooMany => "media_too_many",
        }
    }
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RejectReason::NotFound => f.write_str("файл не найден или не читается"),
            RejectReason::OutsideRoots => f.write_str("путь вне allowlist-корней"),
            RejectReason::TooLarge => f.write_str("размер выше лимита"),
            RejectReason::TypeMismatch => f.write_str("содержимое не соответствует типу"),
            RejectReason::BadFormat => f.write_str("тип файла не опознан"),
            RejectReason::TooMany => f.write_str("слишком много аттачей на ответ"),
        }
    }
}

/// Опознанный по магик-байтам формат (свой детектор — новых крейтов не заводим).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sniff {
    Png,
    Jpeg,
    Gif,
    Webp,
    OggOpus,
    Mp3,
    Wav,
    Mp4,
    Pdf,
    Zip,
}

impl Sniff {
    /// Каким видом медиа этот формат является сам по себе (до гиф-политики).
    pub fn kind(self) -> MediaKind {
        match self {
            Sniff::Png | Sniff::Jpeg | Sniff::Gif | Sniff::Webp => MediaKind::Photo,
            Sniff::Mp4 => MediaKind::Video,
            Sniff::Mp3 | Sniff::Wav => MediaKind::Audio,
            Sniff::OggOpus => MediaKind::Voice,
            Sniff::Pdf | Sniff::Zip => MediaKind::Document,
        }
    }
}

/// Магик-байты: ровно список лида (png/jpeg/gif/webp/ogg-opus/mp3/wav/mp4-ftyp/
/// pdf/zip). OGG смотрим по контейнеру `OggS` — Opus внутри есть штатный вариант
/// голосовых, разбор пакетов глубже не заводим.
pub fn sniff_magic(bytes: &[u8]) -> Option<Sniff> {
    let b = bytes;
    if b.len() >= 8 && b[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(Sniff::Png);
    }
    if b.len() >= 3 && b[..3] == [0xFF, 0xD8, 0xFF] {
        return Some(Sniff::Jpeg);
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some(Sniff::Gif);
    }
    if b.len() >= 12 && b[..4] == *b"RIFF" && b[8..12] == *b"WEBP" {
        return Some(Sniff::Webp);
    }
    if b.len() >= 12 && b[..4] == *b"RIFF" && b[8..12] == *b"WAVE" {
        return Some(Sniff::Wav);
    }
    if b.starts_with(b"OggS") {
        return Some(Sniff::OggOpus);
    }
    if b.starts_with(b"ID3") {
        return Some(Sniff::Mp3);
    }
    // MPEG-синхрослово без ID3: 11 единичных бит, версия не нулевая.
    if b.len() >= 2 && b[0] == 0xFF && (b[1] & 0xE0) == 0xE0 && (b[1] & 0x18) != 0 {
        return Some(Sniff::Mp3);
    }
    if b.len() >= 8 && &b[4..8] == b"ftyp" {
        return Some(Sniff::Mp4);
    }
    if b.starts_with(b"%PDF-") {
        return Some(Sniff::Pdf);
    }
    if b.starts_with(b"PK\x03\x04") {
        return Some(Sniff::Zip);
    }
    None
}

/// Вид медиа по расширению — второй шаг после магик-байтов (лид-бриф §2).
/// Гиф значится фото: политическая замена на документ происходит позже.
pub fn kind_by_ext(path: &Path) -> Option<MediaKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" => MediaKind::Photo,
        "mp4" | "mov" | "m4v" => MediaKind::Video,
        "mp3" | "wav" => MediaKind::Audio,
        "ogg" | "oga" | "opus" => MediaKind::Voice,
        "pdf" | "zip" => MediaKind::Document,
        _ => return None,
    })
}

/// Итоговый вид медиа: auto — магик→расширение→document; typed — содержимое
/// обязано совпадать с заявленным (document пропускаем всегда). Гифы наружу —
/// документы: боты animation не аплоадят, но фото-политика на входе та же.
fn resolve_kind(
    hint: Option<MediaKind>,
    sniff: Option<Sniff>,
    ext: Option<MediaKind>,
) -> Result<MediaKind, RejectReason> {
    let kind = match hint {
        None => sniff.map(Sniff::kind).or(ext).unwrap_or(MediaKind::Document),
        Some(MediaKind::Document) => MediaKind::Document,
        Some(h) => {
            let native = sniff.map(Sniff::kind).or(ext).ok_or(RejectReason::BadFormat)?;
            if native != h {
                return Err(RejectReason::TypeMismatch);
            }
            h
        }
    };
    Ok(if sniff == Some(Sniff::Gif) { MediaKind::Document } else { kind })
}

/// Проверенный аттач: тип, канонический путь, имя для Bot API и байты.
#[derive(Debug, Clone)]
pub struct Attachment {
    pub kind: MediaKind,
    pub path: PathBuf,
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Отклонённый маркер (для отказной реплики и лога).
#[derive(Debug, Clone)]
pub struct Rejected {
    /// Сырой маркер целиком (в лог/для ответа).
    pub raw: String,
    pub reason: RejectReason,
}

/// Результат разбора текста: чистый текст (без маркеров), допущенные файлы,
/// отклонённые — с причинами.
#[derive(Debug)]
pub struct Extracted {
    pub text: String,
    pub media: Vec<Attachment>,
    pub rejected: Vec<Rejected>,
}

/// Allowlist-корни исходящего медиа (решение лида по F1, M6): каталог
/// навыков, `<data>/inbox` и `<data>/media-out` (дочки родителя db_path — сам
/// data-каталог корнем НЕ является: боевая БД должна быть недосягаема даже
/// точным маркером) и доп. SYCH_MEDIA_OUT_DIRS. Несуществующие корня выпадают
/// молча — файлов из них всё равно не достать.
pub fn media_roots(cfg: &Config) -> Vec<PathBuf> {
    let mut raw = vec![cfg.skills_path.clone(), inbox_root(cfg), media_out_dir(cfg)];
    for d in cfg.media_out_dirs.split(';') {
        if !d.trim().is_empty() {
            raw.push(PathBuf::from(d.trim()));
        }
    }
    raw.into_iter().filter_map(|p| std::fs::canonicalize(p).ok()).collect()
}

/// Файлы боевой БД, запрещённые к отправке НИКОГДА, даже если сами попали в
/// allowlist-корни через кривой SYCH_MEDIA_OUT_DIRS: канонический cfg.db_path
/// и sqlite-сайдкары `-wal`/`-shm`/`-journal` (страховка слоя media_roots —
/// экфильтрация переписки маркером недопустима). Несуществующих файлов в
/// списке не бывает: canonicalize их просто отсеивает.
pub fn db_files(cfg: &Config) -> Vec<PathBuf> {
    let mut cand = vec![cfg.db_path.clone()];
    if let Some(name) = cfg.db_path.file_name().and_then(|s| s.to_str()) {
        for suf in ["-wal", "-shm", "-journal"] {
            cand.push(cfg.db_path.with_file_name(format!("{name}{suf}")));
        }
    }
    cand.into_iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .filter(|p| p.is_file())
        .collect()
}

/// Один путь из маркера: canonicalize (symlink-побеги отсекаются на нём —
/// проверяем уже финальную мишень), allowlist, стоп-лист БД, размеры,
/// магик-байты, типизация.
pub fn load_and_validate(
    raw_path: &str,
    hint: Option<MediaKind>,
    roots: &[PathBuf],
    forbidden: &[PathBuf],
    limits: MediaLimits,
) -> Result<Attachment, RejectReason> {
    let canon = std::fs::canonicalize(raw_path.trim()).map_err(|_| RejectReason::NotFound)?;
    if !canon.is_file() {
        return Err(RejectReason::NotFound);
    }
    if !roots.iter().any(|r| canon.starts_with(r)) {
        return Err(RejectReason::OutsideRoots);
    }
    // Файлы базы — отказ и внутри корней (кривые доп. SYCH_MEDIA_OUT_DIRS не
    // должны открывать переписку); отказ тот же, что у чужих путей.
    if forbidden.contains(&canon) {
        return Err(RejectReason::OutsideRoots);
    }
    // Пред-проверка по большему из лимитов: гигабайты в память не тащим.
    let size = std::fs::metadata(&canon).map_err(|_| RejectReason::NotFound)?.len();
    if size > limits.other_bytes.max(limits.photo_bytes) {
        return Err(RejectReason::TooLarge);
    }
    let bytes = std::fs::read(&canon).map_err(|_| RejectReason::NotFound)?;
    let kind = resolve_kind(hint, sniff_magic(&bytes), kind_by_ext(&canon))?;
    let limit = if kind == MediaKind::Photo { limits.photo_bytes } else { limits.other_bytes };
    if bytes.len() as u64 > limit {
        return Err(RejectReason::TooLarge);
    }
    let name = canon.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Attachment { kind, path: canon, name, bytes })
}

fn attach_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Маркер с необязательным типом; съедаем окружающие пробелы строки и
        // перевод строки, чтобы после вырезки не оставалось пустых строк.
        Regex::new(
            r"(?im)[ \t]*\[\[ATTACH:(?:(photo|video|audio|voice|document|auto)=)?([^\r\n\]]+)\]\][ \t]*(?:\r?\n)?",
        )
        .expect("регулярка маркера компилируется")
    })
}

fn hint_of(ty: Option<&str>) -> Option<MediaKind> {
    match ty?.to_ascii_lowercase().as_str() {
        "photo" => Some(MediaKind::Photo),
        "video" => Some(MediaKind::Video),
        "audio" => Some(MediaKind::Audio),
        "voice" => Some(MediaKind::Voice),
        "document" => Some(MediaKind::Document),
        _ => None, // auto (и всё непонятное) — как без типа
    }
}

/// Вырезать маркеры из текста и досмотреть файлы. Сверх MAX_ATTACHMENTS (и всё
/// битое) уходит в `rejected` с warning-ом; чистый текст возвращается всегда —
/// ответ не роняется из-за битого аттача. `forbidden` — стоп-лист файлов БД
/// (`db_files`), он работает и внутри allowlist-корней.
pub fn extract(
    text: &str,
    roots: &[PathBuf],
    forbidden: &[PathBuf],
    limits: MediaLimits,
) -> Extracted {
    let re = attach_re();
    let mut clean = String::with_capacity(text.len());
    let mut media: Vec<Attachment> = Vec::new();
    let mut rejected: Vec<Rejected> = Vec::new();
    let mut last = 0usize;
    for cap in re.captures_iter(text) {
        let Ok(cap) = cap else { break };
        let whole = match cap.get(0) {
            Some(m) => m,
            None => break,
        };
        clean.push_str(&text[last..whole.start()]);
        last = whole.end();
        let raw = whole.as_str().trim().to_string();
        let hint = hint_of(cap.get(1).map(|m| m.as_str()));
        let path = cap.get(2).map(|m| m.as_str()).unwrap_or("").trim();
        if media.len() >= MAX_ATTACHMENTS {
            rejected.push(Rejected { raw, reason: RejectReason::TooMany });
            continue;
        }
        match load_and_validate(path, hint, roots, forbidden, limits) {
            Ok(a) => media.push(a),
            Err(reason) => {
                tracing::warn!("attach: «{path}» отклонён — {reason}");
                rejected.push(Rejected { raw, reason });
            }
        }
    }
    clean.push_str(&text[last..]);
    Extracted { text: clean.trim().to_string(), media, rejected }
}

/// Подпись к медиа по правилу лида: текст ≤1024 знаков — caption, иначе медиа
/// уходит без подписи (текст уже доставлен отдельно через send_chunked).
pub fn caption_for(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() || t.chars().count() > CAPTION_LIMIT {
        return None;
    }
    Some(t.to_string())
}

// ---------- Пути media-out, sweep и вспомогательные разборки (часть B) ----------

/// Каталог исходящих файлов навыков: `<data>/media-out` — один из двух
/// законных data-корней `media_roots` (второй — `inbox_root`).
pub fn media_out_dir(cfg: &Config) -> PathBuf {
    cfg.db_path
        .parent()
        .map(|p| p.join("media-out"))
        .unwrap_or_else(|| PathBuf::from("media-out"))
}

/// Корень входящих файлов: `<data>/inbox`, на один уровень — каталоги чатов.
pub fn inbox_root(cfg: &Config) -> PathBuf {
    cfg.db_path.parent().map(|p| p.join("inbox")).unwrap_or_else(|| PathBuf::from("inbox"))
}

/// Каталог входящих файлов чата: `<data>/inbox/<chat_id>`.
pub fn inbox_dir(cfg: &Config, chat_id: i64) -> PathBuf {
    inbox_root(cfg).join(chat_id.to_string())
}

/// Создать каталоги media-out/inbox (идемпотентно). Ошибка — warn: без песочницы
/// вывод навыков просто не примется attach-досмотром, бот не падает.
pub fn ensure_media_dirs(cfg: &Config) {
    for dir in [media_out_dir(cfg), inbox_root(cfg)] {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!("media-out: каталог «{}» не создан: {e}", dir.display());
        }
    }
}

/// Убрать файлы старше TTL по mtime (рекурсивно; каталоги не трогаем — гонки с
/// пишемщими навыками). Возвращает число удалённых файлов.
pub fn sweep_stale(dir: &Path, ttl: std::time::Duration) -> usize {
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(ttl) else {
        return 0; // TTL больше эпохи — чистить нечего
    };
    let mut removed = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| t < cutoff)
                .unwrap_or(false);
            if stale && std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// TTL-проход по media-out и inbox (knob SYCH_MEDIA_TMP_TTL_HOURS).
pub fn sweep_media_tmp(cfg: &Config) -> usize {
    let ttl = std::time::Duration::from_secs(cfg.media_tmp_ttl_hours.saturating_mul(3600));
    let mut n = 0usize;
    for d in [media_out_dir(cfg), inbox_root(cfg)] {
        n += sweep_stale(&d, ttl);
    }
    if n > 0 {
        tracing::info!("media-out: sweep убрал {n} устаревших файл(ов) (TTL {} ч)", cfg.media_tmp_ttl_hours);
    }
    n
}

/// Почасовой тикер sweep'а (лид-бриф §3): первый тик немедленный — старый
/// мусор, накопленный за простой, уходит сразу после старта.
pub async fn sweep_loop(cfg: Arc<Config>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
    loop {
        tick.tick().await;
        sweep_media_tmp(&cfg);
    }
}

/// Вырезать маркеры БЕЗ досмотра (SYCH_MEDIA_OUT=false): маркеры наружу и в
/// промпт не уходят, но и с диска ничего не читаем — файлы всё равно не шлются.
pub fn strip_markers(text: &str) -> String {
    if !text.contains("[[ATTACH") {
        return text.to_string();
    }
    attach_re().replace_all(text, "").to_string().trim().to_string()
}

/// Вид медиа для байтов в памяти (картинка из поиска, лид-бриф §1в): решает
/// магик, гиф — документ; без магика или сверх лимита — None (не докидываем).
pub fn bytes_as_media(bytes: &[u8], limits: MediaLimits) -> Option<MediaKind> {
    let sniff = sniff_magic(bytes)?;
    let kind = if sniff == Sniff::Gif { MediaKind::Document } else { sniff.kind() };
    let limit = if kind == MediaKind::Photo { limits.photo_bytes } else { limits.other_bytes };
    (bytes.len() as u64 <= limit).then_some(kind)
}

/// Допустить партию аттачей к ответу с общим потолком MAX_ATTACHMENTS
/// (stdout навыков + вывод модели складываются): лишнее — в rejected с TooMany.
pub fn cap_add(
    media: &mut Vec<Attachment>,
    rejected: &mut Vec<Rejected>,
    incoming: impl IntoIterator<Item = Attachment>,
) {
    for a in incoming {
        if media.len() >= MAX_ATTACHMENTS {
            tracing::warn!("attach: «{}» — сверх потолка аттачей на ответ, отклонён", a.name);
            rejected.push(Rejected { raw: a.name.clone(), reason: RejectReason::TooMany });
        } else {
            media.push(a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- фикстуры ----------

    fn png() -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend_from_slice(&[0u8; 24]);
        v
    }
    fn mp3() -> Vec<u8> {
        let mut v = b"ID3\x03\x00".to_vec();
        v.extend_from_slice(&[0u8; 30]);
        v
    }
    fn mp4() -> Vec<u8> {
        let mut v = vec![0u8; 4];
        v.extend_from_slice(b"ftypisom");
        v.extend_from_slice(&[0u8; 20]);
        v
    }
    fn ogg() -> Vec<u8> {
        let mut v = b"OggS".to_vec();
        v.extend_from_slice(&[0u8; 20]);
        v
    }
    fn gif() -> Vec<u8> {
        let mut v = b"GIF89a".to_vec();
        v.extend_from_slice(&[0u8; 20]);
        v
    }
    fn pdf() -> Vec<u8> {
        let mut v = b"%PDF-1.4\n".to_vec();
        v.extend_from_slice(&[0u8; 20]);
        v
    }

    /// Песочница: allowlist-корень + каталог «снаружи».
    struct Sand {
        root: PathBuf,
        outside: PathBuf,
    }
    fn sand(tag: &str) -> Sand {
        let base = std::env::temp_dir().join(format!("sych-attach-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        Sand {
            root: std::fs::canonicalize(root).unwrap(),
            outside: std::fs::canonicalize(outside).unwrap(),
        }
    }
    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }
    const NO_LIMITS: MediaLimits =
        MediaLimits { photo_bytes: 10 * 1024 * 1024, other_bytes: 50 * 1024 * 1024 };

    /// Досмотр без стоп-листа БД: обычные тесты его не проверяют.
    fn ex(text: &str, roots: &[PathBuf], limits: MediaLimits) -> Extracted {
        extract(text, roots, &[], limits)
    }

    // ---------- маркеры ----------

    #[test]
    fn markers_cut_and_typed() {
        let s = sand("markers");
        let photo = write(&s.root, "p.png", &png());
        let video = write(&s.root, "v.mp4", &mp4());
        let src = format!(
            "Держи кадр.\n[[ATTACH:{}]]\nВот видос:\n[[ATTACH:video={}]]  \nхвост",
            photo.display(),
            video.display()
        );
        let r = ex(&src, std::slice::from_ref(&s.root), NO_LIMITS);
        assert!(!r.text.contains("[[ATTACH"), "маркеры обязаны вырезаться: {:?}", r.text);
        assert!(r.text.contains("Держи кадр.") && r.text.contains("хвост"));
        assert!(r.rejected.is_empty(), "{:?}", r.rejected);
        assert_eq!(r.media.len(), 2);
        assert_eq!(r.media[0].kind, MediaKind::Photo);
        assert_eq!(r.media[1].kind, MediaKind::Video);
        assert_eq!(r.media[1].name, "v.mp4");
    }

    #[test]
    fn auto_hint_uses_magic() {
        let s = sand("autohint");
        let f = write(&s.root, "a.bin", &mp3());
        let src = format!("auto: [[ATTACH:auto={}]]", f.display());
        let r = ex(&src, std::slice::from_ref(&s.root), NO_LIMITS);
        assert!(r.rejected.is_empty());
        assert_eq!(r.media.len(), 1);
        assert_eq!(r.media[0].kind, MediaKind::Audio, "mp3 по магик-байтам — аудио");
        assert_eq!(r.text, "auto:", "маркер вырезан целиком");
    }

    // ---------- безопасность путей ----------

    #[test]
    #[cfg(unix)] // symlink — unix-only API, на Linux-хосте бота он и проверяется
    fn symlink_escape_denied() {
        let s = sand("symlink");
        let secret = write(&s.outside, "secret.png", &png());
        let link = s.root.join("escape.png");
        // В текущем std symlink живёт в os::unix (std::fs::symlink больше нет).
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let src = format!("[[ATTACH:{}]]", link.display());
        let r = ex(&src, std::slice::from_ref(&s.root), NO_LIMITS);
        assert!(r.media.is_empty(), "симлинк наружу не должен проходить");
        assert_eq!(r.rejected.len(), 1);
        assert_eq!(r.rejected[0].reason, RejectReason::OutsideRoots);
    }

    #[test]
    fn outside_and_missing_denied() {
        let s = sand("outside");
        let bad = write(&s.outside, "x.png", &png());
        let src = format!("[[ATTACH:{}]]\n[[ATTACH:{}/netu.png]]", bad.display(), s.root.display());
        let r = ex(&src, std::slice::from_ref(&s.root), NO_LIMITS);
        assert!(r.media.is_empty());
        assert_eq!(r.rejected[0].reason, RejectReason::OutsideRoots);
        assert_eq!(r.rejected[1].reason, RejectReason::NotFound);
        // Текст чист и без битых маркеров.
        assert!(!r.text.contains("[[ATTACH"));
    }

    // ---------- магик-байты и типизация ----------

    #[test]
    fn magic_detector_signatures() {
        assert_eq!(sniff_magic(&png()), Some(Sniff::Png));
        assert_eq!(sniff_magic(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 1]), Some(Sniff::Jpeg));
        assert_eq!(sniff_magic(&gif()), Some(Sniff::Gif));
        let mut webp = b"RIFF\x00\x00\x00\x00WEBPVP8 ".to_vec();
        webp.extend_from_slice(&[0u8; 8]);
        assert_eq!(sniff_magic(&webp), Some(Sniff::Webp));
        assert_eq!(sniff_magic(&ogg()), Some(Sniff::OggOpus));
        assert_eq!(sniff_magic(&mp3()), Some(Sniff::Mp3));
        assert_eq!(sniff_magic(&[0xFF, 0xFB, 0x90, 0x00]), Some(Sniff::Mp3));
        let mut wav = b"RIFF\x00\x00\x00\x00WAVEfmt ".to_vec();
        wav.extend_from_slice(&[0u8; 8]);
        assert_eq!(sniff_magic(&wav), Some(Sniff::Wav));
        assert_eq!(sniff_magic(&mp4()), Some(Sniff::Mp4));
        assert_eq!(sniff_magic(&pdf()), Some(Sniff::Pdf));
        assert_eq!(sniff_magic(&[b'P', b'K', 3, 4, 0, 0]), Some(Sniff::Zip));
        assert_eq!(sniff_magic(b"plain text, no magic"), None);
        assert_eq!(sniff_magic(&[]), None);
    }

    #[test]
    fn magic_beats_extension() {
        let s = sand("magicext");
        let f = write(&s.root, "list.txt", &png());
        let r = ex(&format!("[[ATTACH:{}]]", f.display()), std::slice::from_ref(&s.root), NO_LIMITS);
        assert_eq!(r.media.len(), 1);
        assert_eq!(r.media[0].kind, MediaKind::Photo, "магик важнее расширения");
    }

    #[test]
    fn typed_mismatch_denied_and_unknown_to_document() {
        let s = sand("mismatch");
        let pdf_f = write(&s.root, "doc.pdf.png", &pdf());
        let r = ex(
            &format!("[[ATTACH:photo={}]]", pdf_f.display()),
            std::slice::from_ref(&s.root),
            NO_LIMITS,
        );
        assert!(r.media.is_empty(), "pdf под видом фото — отказ");
        assert_eq!(r.rejected[0].reason, RejectReason::TypeMismatch);
        // Неопознанное содержимое без типа — уходит документом (auto fallback).
        let junk = write(&s.root, "junk", b"tot unknown content 12345");
        let r = ex(&format!("[[ATTACH:{}]]", junk.display()), std::slice::from_ref(&s.root), NO_LIMITS);
        assert_eq!(r.media.len(), 1);
        assert_eq!(r.media[0].kind, MediaKind::Document);
        // document= пропускает что угодно внутри корней.
        let r = ex(
            &format!("[[ATTACH:document={}]]", junk.display()),
            std::slice::from_ref(&s.root),
            NO_LIMITS,
        );
        assert_eq!(r.media[0].kind, MediaKind::Document);
    }

    #[test]
    fn gif_goes_as_document() {
        let s = sand("gif");
        let f = write(&s.root, "meme.gif", &gif());
        // auto → document.
        let r = ex(&format!("[[ATTACH:{}]]", f.display()), std::slice::from_ref(&s.root), NO_LIMITS);
        assert_eq!(r.media[0].kind, MediaKind::Document, "gif наружу — документ");
        // photo= — тоже document, но не отказ.
        let r = ex(
            &format!("[[ATTACH:photo={}]]", f.display()),
            std::slice::from_ref(&s.root),
            NO_LIMITS,
        );
        assert!(r.rejected.is_empty());
        assert_eq!(r.media[0].kind, MediaKind::Document);
    }

    #[test]
    fn size_limits_per_kind() {
        let s = sand("sizes");
        let p = write(&s.root, "p.png", &png()); // >8 байт
        let d = write(&s.root, "d.pdf", &pdf());
        let tight_photo = MediaLimits { photo_bytes: 8, other_bytes: 1024 * 1024 };
        let r = ex(
            &format!("[[ATTACH:photo={}]]", p.display()),
            std::slice::from_ref(&s.root),
            tight_photo,
        );
        assert_eq!(r.rejected[0].reason, RejectReason::TooLarge, "фото сверх своего лимита");
        let r = ex(
            &format!("[[ATTACH:document={}]]", p.display()),
            std::slice::from_ref(&s.root),
            tight_photo,
        );
        assert_eq!(r.media.len(), 1, "тот же файл документом влезает");
        let tight_other = MediaLimits { photo_bytes: 1024 * 1024, other_bytes: 16 };
        let r = ex(&format!("[[ATTACH:{}]]", d.display()), std::slice::from_ref(&s.root), tight_other);
        assert_eq!(r.rejected[0].reason, RejectReason::TooLarge, "документ сверх лимита прочего");
    }

    #[test]
    fn count_cap_four() {
        let s = sand("cap");
        let mut src = String::new();
        for i in 0..6 {
            let f = write(&s.root, &format!("f{i}.png"), &png());
            src.push_str(&format!("[[ATTACH:{}]]\n", f.display()));
        }
        let r = ex(&src, std::slice::from_ref(&s.root), NO_LIMITS);
        assert_eq!(r.media.len(), MAX_ATTACHMENTS);
        assert_eq!(r.rejected.len(), 2);
        assert!(r.rejected.iter().all(|x| x.reason == RejectReason::TooMany));
        assert!(!r.text.contains("[[ATTACH"));
    }

    // ---------- caption ----------

    #[test]
    fn caption_limit_1024_chars() {
        assert_eq!(caption_for("короткая подпись").as_deref(), Some("короткая подпись"));
        assert_eq!(caption_for("   "), None, "пустая — не подпись");
        let exactly = "ю".repeat(CAPTION_LIMIT);
        assert!(caption_for(&exactly).is_some(), "1024 знака — ещё влезает");
        let over = "ю".repeat(CAPTION_LIMIT + 1);
        assert_eq!(caption_for(&over), None, "1025 — уже нет");
    }

    // ---------- roots ----------

    #[test]
    fn roots_from_cfg() {
        let dir = std::env::temp_dir().join(format!("sych-attach-{}-roots", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data/inbox")).unwrap();
        std::fs::create_dir_all(dir.join("data/media-out")).unwrap();
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        std::fs::create_dir_all(dir.join("extra1")).unwrap();
        std::fs::create_dir_all(dir.join("extra2")).unwrap();
        let mut cfg = Config::test_value(dir.join("data/sych.db"));
        cfg.skills_path = dir.join("skills");
        cfg.media_out_dirs =
            format!("{};{}", dir.join("extra1").display(), dir.join("extra2").display());
        let roots = media_roots(&cfg);
        // Дочки data-каталога — корни, сам data-каталог — нет (в нём база).
        assert!(roots.contains(&std::fs::canonicalize(dir.join("data/inbox")).unwrap()));
        assert!(roots.contains(&std::fs::canonicalize(dir.join("data/media-out")).unwrap()));
        assert!(!roots.contains(&std::fs::canonicalize(dir.join("data")).unwrap()));
        assert!(roots.contains(&std::fs::canonicalize(dir.join("skills")).unwrap()));
        assert!(roots.contains(&std::fs::canonicalize(dir.join("extra2")).unwrap()));
        // Несуществующий корень выпадает, а не паникует.
        cfg.media_out_dirs = "/несуществующий/путь-сич".into();
        let roots = media_roots(&cfg);
        assert!(roots.iter().all(|r| r.exists()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Зонд F1 (FINDING verify-gate-m6): маркер на <data>/sych.db обязан быть
    /// отбит — и как auto, и как document=; inbox/media-out при этом живы;
    /// а кривой доп. корень, накрывший data/, не открывает ни базу, ни сайдкары.
    #[test]
    fn db_and_sidecars_never_attach() {
        let dir = std::env::temp_dir().join(format!("sych-attach-{}-dbexfil", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data/inbox")).unwrap();
        std::fs::create_dir_all(dir.join("data/media-out")).unwrap();
        let mut db_bytes = b"SQLite format 3\0".to_vec();
        db_bytes.extend_from_slice(&[0u8; 4096]); // заголовок боевой sqlite-базы
        std::fs::write(dir.join("data/sych.db"), &db_bytes).unwrap();
        for suf in ["-wal", "-shm", "-journal"] {
            std::fs::write(dir.join(format!("data/sych.db{suf}")), b"sidecar bytes").unwrap();
        }
        let cfg = Config::test_value(dir.join("data/sych.db"));
        let roots = media_roots(&cfg);
        let forb = db_files(&cfg);
        // Слой 1: data-каталог больше не корень — база отбитa по allowlist…
        let r = ex(&format!("[[ATTACH:{}]]", dir.join("data/sych.db").display()), &roots, NO_LIMITS);
        assert!(r.media.is_empty(), "боевая БД через родителя db_path не уходит");
        assert_eq!(r.rejected[0].reason, RejectReason::OutsideRoots);
        // …и typed document= её тоже не берёт.
        let r = extract(
            &format!("[[ATTACH:document={}]]", dir.join("data/sych.db").display()),
            &roots,
            &forb,
            NO_LIMITS,
        );
        assert!(r.media.is_empty());
        assert_eq!(r.rejected[0].reason, RejectReason::OutsideRoots);
        // Легитимные песочницы не пострадали: media-out и inbox проходят.
        let out = write(&dir.join("data/media-out"), "shot.png", &png());
        let inn = write(&dir.join("data/inbox"), "letter.pdf", &pdf());
        let r = ex(
            &format!("[[ATTACH:{}]]\n[[ATTACH:{}]]", out.display(), inn.display()),
            &roots,
            NO_LIMITS,
        );
        assert_eq!(r.media.len(), 2, "inbox/media-out — законные корни: {:?}", r.rejected);
        // Слой 2: кривой SYCH_MEDIA_OUT_DIRS накрыл data/ целиком — стоп-лист
        // режет базу и все сайдкары, остальные файлы того же корня живы.
        let mut cfg = cfg;
        cfg.media_out_dirs = dir.join("data").display().to_string();
        let roots2 = media_roots(&cfg);
        let forb2 = db_files(&cfg);
        assert!(roots2.contains(&std::fs::canonicalize(dir.join("data")).unwrap()));
        for name in ["sych.db", "sych.db-wal", "sych.db-shm", "sych.db-journal"] {
            let r = extract(
                &format!("[[ATTACH:{}]]", dir.join(format!("data/{name}")).display()),
                &roots2,
                &forb2,
                NO_LIMITS,
            );
            assert!(r.media.is_empty(), "{name} — отказ даже внутри доп. корня");
            assert_eq!(r.rejected[0].reason, RejectReason::OutsideRoots, "{name}");
        }
        let notes = write(&dir.join("data"), "notes.pdf", &pdf());
        let r = extract(&format!("[[ATTACH:{}]]", notes.display()), &roots2, &forb2, NO_LIMITS);
        assert_eq!(r.media.len(), 1, "стоп-лист точечный: обычный файл доп. корня проходит");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------- paths, sweep, strip, bytes ----------

    #[test]
    fn media_dirs_hang_off_data_dir() {
        let dir = std::env::temp_dir().join(format!("sych-attach-{}-dirs", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = Config::test_value(dir.join("data/sych.db"));
        assert_eq!(media_out_dir(&cfg), dir.join("data/media-out"));
        assert_eq!(inbox_root(&cfg), dir.join("data/inbox"));
        assert_eq!(inbox_dir(&cfg, -100220), dir.join("data/inbox/-100220"));
        ensure_media_dirs(&cfg);
        assert!(dir.join("data/media-out").is_dir());
        assert!(dir.join("data/inbox").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_removes_old_but_keeps_fresh() {
        let s = sand("sweep");
        std::fs::create_dir_all(s.root.join("777")).unwrap();
        write(&s.root, "out.png", &png());
        write(&s.root.join("777"), "in.pdf", &pdf());
        std::thread::sleep(std::time::Duration::from_millis(5));
        // TTL=0 — всё протухло: файлы летят, каталоги (в т.ч. чатов) не трогаем.
        assert_eq!(sweep_stale(&s.root, std::time::Duration::ZERO), 2);
        assert!(!s.root.join("out.png").exists());
        assert!(s.root.join("777").is_dir(), "каталоги sweep не удаляет");
        // TTL с запасом — свежее остаётся.
        write(&s.root, "fresh.png", &png());
        assert_eq!(sweep_stale(&s.root, std::time::Duration::from_secs(3600)), 0);
        assert!(s.root.join("fresh.png").exists());
    }

    #[test]
    fn strip_markers_cuts_without_validation() {
        let src = "есть кадр\n[[ATTACH:/нет/такого.png]]\nи typed [[ATTACH:video=/x/y.mp4]] хвост";
        let cut = strip_markers(src);
        assert!(!cut.contains("[[ATTACH"), "{cut}");
        assert!(cut.contains("есть кадр") && cut.contains("хвост"));
        // Без маркеров — текст не меняется вовсе (и дисковых ходов нет).
        assert_eq!(strip_markers("чистый текст"), "чистый текст");
    }

    #[test]
    fn bytes_as_media_rules() {
        let lim = NO_LIMITS;
        assert_eq!(bytes_as_media(&png(), lim), Some(MediaKind::Photo));
        assert_eq!(bytes_as_media(&mp4(), lim), Some(MediaKind::Video));
        assert_eq!(bytes_as_media(&gif(), lim), Some(MediaKind::Document), "гиф — документ");
        assert_eq!(bytes_as_media("не картинка вовсе".as_bytes(), lim), None, "без магика — не докидываем");
        // Фото сверх своего лимита — не докидываем (даже и неdocument'ом).
        let tight = MediaLimits { photo_bytes: 8, other_bytes: 1024 * 1024 };
        assert_eq!(bytes_as_media(&png(), tight), None);
    }

    #[test]
    fn cap_add_enforces_total_four() {
        let s = sand("capadd");
        let mk = |i: usize| Attachment {
            kind: MediaKind::Photo,
            path: s.root.clone(),
            name: format!("f{i}.png"),
            bytes: png(),
        };
        let mut media = vec![mk(0), mk(1), mk(2)];
        let mut rejected = Vec::new();
        // Первая партия добирается до потолка, вторая — вся в TooMany.
        cap_add(&mut media, &mut rejected, vec![mk(3), mk(4)]);
        assert_eq!(media.len(), MAX_ATTACHMENTS);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].reason, RejectReason::TooMany);
        assert_eq!(rejected[0].raw, "f4.png");
    }
}
