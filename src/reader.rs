//! M5 «читалка» (docs/06): скачивание страниц, извлечение основного текста и
//! fact-выжимка ролью «читатель». Плюс общий сетевой помощник [`fetch_body`] —
//! им же пользуется lane живых данных (open-meteo/cbr, src/sources/).
//!
//! Транспортный круг — зеркало SSRF-политики картинок M3 (media.rs):
//! схема http(s) → allowlist домена (тот же knob SYCH_SEARCH_DOMAINS_ALLOW) →
//! DNS-резолв: ЛЮБОЙ приватный адрес = отказ → соединение ПИНИМ к проверенному
//! IPv4 (на хосте нет IPv6-маршрута, а AAAA у половины интернета есть —
//! живая ловушка подтверждена 22.12.2026 на geocoding-api.open-meteo.com) →
//! без автосредиректов, каждый Location перепроверяется → content-type и
//! размер ≤ лимита.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use scraper::{ElementRef, Html, Node, Selector};

use crate::config::Config;
use crate::llm::{roles, Llm};
use crate::media;
use crate::search::{self, Hit};
use crate::store::Store;
use crate::texts;

/// UA — тот же «обычный браузер», что у DDG-цепочки (search.rs): с ним
/// антибот-заборы реже дают 403; честное имя бота для чтения чужих страниц
/// только провоцирует блок (обоснование — docs/03 §3.31).
pub const UA: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0";

/// Потолок суммарного текста страниц для ОДНОГО вызова «читателя».
const PAGES_CAP_CHARS: usize = 14_000;

/// Ответ «скачал и проверил»: тело + content-type (без charset) + финальный URL.
#[derive(Debug)]
pub struct Fetched {
    pub body: Vec<u8>,
    pub content_type: String,
    pub final_url: String,
}

/// Полный круг для одного GET (см. module docs). Redirect-цепочка ≤ 3 hops,
/// каждый hop — заново через SSRF-проверку и пин. `max_bytes` — потолок тела.
pub async fn fetch_body(
    raw: &str,
    allow_domains: &str,
    max_bytes: u64,
    timeout: Duration,
) -> Result<Fetched, String> {
    let mut url: reqwest::Url = raw.try_into().map_err(|e| format!("кривой URL: {e}"))?;
    for hop in 0..=3usize {
        media::ssrf_check_url(&url, allow_domains)?;
        let ip = resolve_public_ipv4_preferred(&url).await?;
        let port = url.port_or_known_default().unwrap_or(443);
        let client = reqwest::Client::builder()
            // Пин к ТОМУ самому адресу, который проверили: ответ DNS между
            // резолвом и соединением смениться не может (DNS-rebinding закрыт).
            .resolve(
                url.host_str().unwrap_or_default(),
                SocketAddr::new(ip, port),
            )
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .user_agent(UA)
            .build()
            .map_err(|e| format!("клиент: {e}"))?;
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "редирект без Location".to_string())?;
            url = url.join(loc).map_err(|e| format!("редирект: {e}"))?;
            tracing::debug!(to = %url, hop, "читалка: редирект — перепроверяю адрес");
            continue;
        }
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .to_lowercase();
        if let Some(len) = resp.content_length()
            && len > max_bytes
        {
            return Err(format!("тело {len} байт > лимита {max_bytes}"));
        }
        // Читаем чанками с потолком: враньё в Content-Length не прокатывает.
        let mut body: Vec<u8> = Vec::new();
        let mut stream = resp;
        while let Some(chunk) = stream.chunk().await.map_err(|e| format!("чтение: {e}"))? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > max_bytes {
                return Err(format!("тело > лимита {max_bytes}"));
            }
        }
        return Ok(Fetched { body, content_type: ct, final_url: url.to_string() });
    }
    Err("слишком длинная цепочка редиректов".into())
}

/// Резолв + conservative-проверка (любой приватный адрес = отказ, паритет
/// media::ssrf_check_host) + ВЫБОР IPv4 (v6 — только если v4 нет вовсе).
async fn resolve_public_ipv4_preferred(url: &reqwest::Url) -> Result<IpAddr, String> {
    let host = url.host_str().ok_or("в URL нет хоста")?;
    // Литерал уже проверен ssrf_check_url — используем как есть.
    if let Ok(ip) = host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>() {
        return Ok(ip);
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let hostp = (host.to_string(), port);
    let addrs: Vec<IpAddr> = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs as _;
        hostp.to_socket_addrs().map(|it| it.map(|a| a.ip()).collect()).unwrap_or_default()
    })
    .await
    .map_err(|e| format!("резолв {host}: {e}"))?;
    if addrs.is_empty() {
        return Err(format!("{host} не резолвится"));
    }
    if let Some(bad) = addrs.iter().find(|ip| media::is_forbidden_ip(**ip)) {
        return Err(format!("{host} резолвится в запрещённый {bad}"));
    }
    addrs
        .iter()
        .find(|ip| ip.is_ipv4())
        .copied()
        .or_else(|| addrs.first().copied())
        .ok_or_else(|| format!("{host}: пустой резолв"))
}

/// Безопасная по границам символов нарезка (UTF-8: срезы по байтам паникуют).
pub fn cut_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

// ============================ извлечение текста ============================

/// Кандидаты «основного контейнера» по убыванию надёжности (readability-приём;
/// свой — ради пары selector'ов новый крейт не заводим, таблица §2.2 закрыта).
const ROOT_SELECTORS: &[&str] = &[
    "article",
    "main",
    "[role=main]",
    ".article-content",
    ".post__body",
    ".post-content",
    ".entry-content",
    ".article",
    "#content",
    "body",
];

/// Блоки-источники текста (в порядке документа).
const TEXT_SELECTOR: &str = "p,h1,h2,h3,h4,li,blockquote,dd,figcaption";

/// Теги-шум: всё, что внутри них, в выжимку не попадает.
const NOISE_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "nav", "header", "footer", "form", "aside",
    "iframe", "svg", "button", "input", "textarea", "select", "video", "audio", "details",
];

/// Фрагменты class/id (нижним регистром), помечающие шумовые контейнеры.
const NOISE_CLASS_HINTS: &[&str] = &[
    "comment", "nav", "footer", "share", "related", "promo", "banner", "subscribe", "menu",
    "breadcrumb", "social", "sidebar",
];

/// Заголовок страницы (<title>).
pub fn page_title(html: &str) -> String {
    let doc = Html::parse_document(html);
    doc.select(&Selector::parse("title").unwrap())
        .next()
        .map(|e| clean_ws(&e.text().collect::<Vec<_>>().join(" ")))
        .unwrap_or_default()
}

/// Основной текст статьи: первый подходящий контейнер, текстовые блоки без
/// шума, склейка строками, потолок `max_chars`. Меньше 200 знаков — None
/// (страница нечитаемая → фолбэк на следующий результат выдачи).
pub fn extract_main_text(html: &str, max_chars: usize) -> Option<String> {
    let doc = Html::parse_document(html);
    for sel_src in ROOT_SELECTORS {
        let Ok(sel) = Selector::parse(sel_src) else { continue };
        let Some(root) = doc.select(&sel).next() else { continue };
        let mut body = collect_text(root);
        if body.chars().count() < 200 {
            // Страница без p/h/li-разметки (диваны-«стены текста»): берём сырой
            // текст контейнера — грязнее, чем блоки, лучше пустоты.
            body = root
                .text()
                .map(clean_ws)
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
        }
        if body.chars().count() >= 200 {
            return Some(cut_chars(&body, max_chars));
        }
    }
    None
}

fn collect_text(root: ElementRef<'_>) -> String {
    let sel = Selector::parse(TEXT_SELECTOR).expect("селектор статический");
    let mut out: Vec<String> = Vec::new();
    for el in root.select(&sel) {
        if is_noise(&el, root) {
            continue;
        }
        let text = clean_ws(&el.text().collect::<Vec<_>>().join(" "));
        // Короткие строки — менюшки и подписи кнопок, не текст статьи.
        if text.chars().count() < 25 {
            continue;
        }
        if out.last().is_some_and(|prev: &String| *prev == text) {
            continue; // дубли (десктоп/мобильная разметка)
        }
        out.push(text);
    }
    out.join("\n")
}

/// Блок сидит внутри шума? (тег-предок из NOISE_TAGS либо class/id с маркером).
/// Обход — СТРОГО внутри корня: классы самого <body>/<main> (у вики-скина Vector
/// там «vector-feature-main-menu…» — подстрока «menu») иначе помечали бы шумом
/// весь текст статьи сразу.
fn is_noise(el: &ElementRef<'_>, root: ElementRef<'_>) -> bool {
    el.ancestors()
        .take_while(|a| a.id() != root.id())
        .any(|a| match a.value() {
        Node::Element(em) => {
            if NOISE_TAGS.contains(&em.name()) {
                return true;
            }
            let attrs = format!(
                "{} {}",
                em.attr("class").unwrap_or_default(),
                em.attr("id").unwrap_or_default()
            )
            .to_lowercase();
            NOISE_CLASS_HINTS.iter().any(|h| attrs.contains(h))
        }
        _ => false,
    })
}

fn clean_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").trim().to_string()
}

// ============================ обогащение выдачи ============================

/// Результат обогащения выдачи выжимками.
pub struct ReadOutcome {
    /// Хиты для промпта: первым — синтетический «прочитано» с merged-выжимкой,
    /// дальше остальные (прочитанные и провальные — как были, со сниппетами).
    pub hits: Vec<Hit>,
    /// Страниц, давших текст живьём.
    pub read_live: usize,
    /// Выжимок, взятых из кэша страниц (повтор вопроса — без сети и LLM).
    pub cached: usize,
}

impl ReadOutcome {
    /// Был ли прочитан хоть один текст (иначе блок остаётся «сниппетным»).
    pub fn enriched(&self) -> bool {
        self.read_live + self.cached > 0
    }
}

/// Ключ кэша выжимки — от URL страницы (не от вопроса!): другая формулировка
/// того же вопроса переиспользует прочитанное. Префикс `reader:` с ключом
/// самого поиска не сталкивается (search::cache_key — lower+trim вопроса).
pub fn page_cache_key(url: &str) -> String {
    format!("reader:{}", url.split('#').next().unwrap_or(url))
}

/// Обогатить выдачу: до `cfg.read_max_pages` страниц → тексты → ОДИН вызов
/// роли «читатель» → merged-выжимка первым хитом. Цепочка фолбэков (docs/06):
/// битая/403/ботозащищённая страница → следующая; все страницы легли →
/// остаёмся на сниппетах (исходные хиты — поведение M2); «читатель» молчит →
/// тоже сниппеты. Кэш-значение merged кладём под каждую свежую страницу
/// (делить общий текст назад по страницам нельзя — честно: «прочитано N»).
pub async fn enrich(
    cfg: &Config,
    store: &Store,
    llm: &Arc<dyn Llm>,
    tx: &texts::Prompt,
    hits: Vec<Hit>,
    question: &str,
    chat_id: i64,
) -> ReadOutcome {
    let mut candidates = hits.into_iter();
    let mut cached_pages: Vec<(Hit, String)> = Vec::new();
    let mut live_pages: Vec<(Hit, String)> = Vec::new();
    let mut failed: Vec<Hit> = Vec::new();
    let mut tail: Vec<Hit> = Vec::new();

    for hit in candidates.by_ref() {
        if cached_pages.len() + live_pages.len() >= cfg.read_max_pages {
            tail.push(hit);
            continue;
        }
        let key = page_cache_key(&hit.url);
        let row = store.search_cache_row(&key).await.ok().flatten();
        // Свежая выжимка — сразу в дело, сеть и LLM не нужны.
        if let Some((json, _, ts)) = &row
            && chrono::Utc::now().timestamp() - ts <= search::CACHE_TTL_SEC
            && let Ok(digest) = serde_json::from_str::<String>(json)
        {
            tracing::debug!(url = %hit.url, "читалка: выжимка из кэша страницы");
            cached_pages.push((hit, digest));
            continue;
        }
        match fetch_page_text(&hit.url, cfg).await {
            Ok(text) => live_pages.push((hit, text)),
            Err(why) => {
                // Живьём легло — спасает stale-if-error (выжимка ≤ 24 ч).
                if let Some((json, _, ts)) = &row
                    && chrono::Utc::now().timestamp() - ts <= search::STALE_TTL_SEC
                    && let Ok(digest) = serde_json::from_str::<String>(json)
                {
                    tracing::warn!(url = %hit.url, "читалка: страница недоступна ({why}) — беру протухшую выжимку");
                    cached_pages.push((hit, digest));
                } else {
                    tracing::info!(url = %hit.url, "читалка: страница мимо ({why}) — беру следующую");
                    failed.push(hit);
                }
            }
        }
    }
    tail.extend(candidates);

    if cached_pages.is_empty() && live_pages.is_empty() {
        // Всё легло: фолбэк «только сниппеты» — хиты как были.
        let mut plain = failed;
        plain.extend(tail);
        return ReadOutcome { hits: plain, read_live: 0, cached: 0 };
    }

    let mut pages = String::new();
    for (h, digest) in &cached_pages {
        pages.push_str(&format!("--- {} ({}) [уже прочитано] ---\n{digest}\n\n", h.title, h.url));
    }
    for (h, text) in &live_pages {
        pages.push_str(&format!("--- {} ({}) ---\n{text}\n\n", h.title, h.url));
    }
    let pages = cut_chars(&pages, PAGES_CAP_CHARS);

    let Some(merged) = roles::reader(llm, tx, question, &pages, chat_id).await else {
        // «Читатель» подвёл — честный фолбэк на сниппеты (поведение M2).
        let mut plain: Vec<Hit> = cached_pages.into_iter().map(|(h, _)| h).collect();
        plain.extend(live_pages.into_iter().map(|(h, _)| h));
        plain.extend(failed);
        plain.extend(tail);
        return ReadOutcome { hits: plain, read_live: 0, cached: 0 };
    };

    // Кладём merged-выжимку под каждую свежую страницу: повтор (пусть и с
    // другой формулировкой вопроса) пропустит сеть и LLM по этой странице.
    let encoded = serde_json::to_string(&merged).unwrap_or_default();
    for (h, _) in &live_pages {
        store
            .search_cache_put(
                &page_cache_key(&h.url),
                &encoded,
                "reader",
                chrono::Utc::now().timestamp(),
            )
            .await;
    }

    let n_read = live_pages.len() + cached_pages.len();
    let first_url = live_pages
        .first()
        .map(|(h, _)| h.url.clone())
        .or_else(|| cached_pages.first().map(|(h, _)| h.url.clone()))
        .unwrap_or_default();
    let first_title = live_pages
        .first()
        .map(|(h, _)| h.title.clone())
        .or_else(|| cached_pages.first().map(|(h, _)| h.title.clone()))
        .unwrap_or_else(|| "страницы".into());
    let title = if n_read > 1 {
        format!("{first_title} + ещё {}", n_read - 1)
    } else {
        first_title
    };

    let mut out = vec![Hit { title, url: first_url, snippet: merged }];
    let (read_live, cached) = (live_pages.len(), cached_pages.len());
    out.extend(cached_pages.into_iter().map(|(h, _)| h));
    out.extend(live_pages.into_iter().map(|(h, _)| h));
    out.extend(failed);
    out.extend(tail);
    ReadOutcome { hits: out, read_live, cached }
}

async fn fetch_page_text(url: &str, cfg: &Config) -> Result<String, String> {
    let got = fetch_body(
        url,
        &cfg.search_domains_allow,
        cfg.read_max_bytes,
        Duration::from_secs(cfg.read_timeout_s),
    )
    .await?;
    if !got.content_type.contains("html") {
        return Err(format!("не html ({})", got.content_type));
    }
    let html = String::from_utf8_lossy(&got.body).to_string();
    extract_main_text(&html, cfg.read_max_chars).ok_or_else(|| "текста статьи не найдено".into())
}

// ============================ юниты (без сети) ============================

#[cfg(test)]
mod tests {
    use super::*;

    /// Фикстура «новостная страница»: шум (меню, реклама, комментарии) против
    /// статьи в <article>. Экстрактор обязан оставить только статью.
    const NEWS_HTML: &str = r#"<!doctype html><html><head><title>Кошки мурчат: разобрались — Новости Наука</title></head>
    <body>
      <nav class="main-menu"><a>Главная</a><a>Политика</a></nav>
      <div class="promo-banner">Только сегодня скидка 90% на подписку!</div>
      <article>
        <h1>Почему кошки мурчат</h1>
        <p>Мурлыкание кошек возникает при сокращении мышц гортани с частотой 26–60 Гц, примерно 140 циклов в секунду.</p>
        <p>По обзору 2025 года в Journal of Neurophysiology, мурчание связано не только с удовольствием, но и с самовосстановлением тканей.</p>
        <div class="comments"><p>Васян: а у меня кот просто орёт по будням в 5 утра и точка</p></div>
        <ul class="related-links"><li>Читайте также: собаки, которые воют</li></ul>
      </article>
      <footer><p>© 1998–2026 Издание, все права защищены</p></footer>
    </body></html>"#;

    #[test]
    fn ekstraktor_beret_statyu_i_otpivayet_shum() {
        let text = extract_main_text(NEWS_HTML, 6000).expect("статья обязана извлечься");
        assert!(text.contains("26–60 Гц"), "{text}");
        assert!(text.contains("140 циклов"), "{text}");
        assert!(text.contains("Journal of Neurophysiology"), "{text}");
        assert!(!text.contains("скидка 90%"), "реклама не в выжимке");
        assert!(!text.contains("орёт по будням"), "комменты не в выжимке");
        assert!(!text.contains("Главная"), "меню не в выжимке");
        assert!(!text.contains("© 1998"), "подвал не в выжимке");
        assert_eq!(page_title(NEWS_HTML), "Кошки мурчат: разобрались — Новости Наука");
    }

    #[test]
    fn korotkaya_stranica_est_nechitaemaya() {
        let html = "<html><body><p>Слишком короткий текст для статьи.</p></body></html>";
        assert!(extract_main_text(html, 6000).is_none());
    }

    #[test]
    fn potolok_znakov_soblyudaetsya() {
        let para = "<p>Длинное предложение про мурчание кошек и физику звука.</p>";
        let body = para.repeat(200); // ~12000 знаков в 200 абзацах
        let html = format!("<html><body><article>{}</article></body></html>", body);
        let text = extract_main_text(&html, 1000).unwrap();
        assert!(text.chars().count() <= 1000, "потолок обязан соблюдаться строго");
    }

    #[test]
    fn kresh_utf8_bez_paniki() {
        assert_eq!(cut_chars("привет", 3), "при");
        assert_eq!(cut_chars("привет", 99), "привет");
        assert_eq!(cut_chars("", 5), "");
    }

    #[test]
    fn klyuch_stranicy_bez_fragmenta() {
        assert_eq!(page_cache_key("https://a.ru/x?y=1#top"), "reader:https://a.ru/x?y=1");
    }
}

// ============================ живые доказательства (--ignored) ============================

#[cfg(test)]
mod live {
    use super::*;

    /// Читалка на вики-статью: извлечение основного текста живьём.
    #[tokio::test]
    #[ignore = "живая сеть; cargo test --lib reader::live -- --ignored --nocapture"]
    async fn live_reader_wiki_article() {
        let got = fetch_body(
            "https://ru.wikipedia.org/wiki/%D0%9C%D1%83%D1%80%D0%BB%D1%8B%D0%BA%D0%B0%D0%BD%D0%B8%D0%B5",
            "",
            3_000_000,
            Duration::from_secs(20),
        )
        .await
        .expect("вики обязана отдать страницу");
        let html = String::from_utf8_lossy(&got.body).to_string();
        let text = extract_main_text(&html, 6000).expect("текст статьи обязан извлечься");
        let head: String = text.chars().take(300).collect();
        println!("--- вики «{}»: {}\n{}…", page_title(&html), got.content_type, head);
        assert!(text.chars().count() > 2000, "на вики обязан быть большой текст");
    }

    /// Читалка на новости (lenta): типичная новостная вёрстка.
    #[tokio::test]
    #[ignore = "живая сеть"]
    async fn live_reader_news_page() {
        let got = fetch_body(
            "https://lenta.ru/news/2026/12/22/",
            "",
            3_000_000,
            Duration::from_secs(20),
        )
        .await;
        match got {
            Ok(g) => {
                let html = String::from_utf8_lossy(&g.body).to_string();
                match extract_main_text(&html, 4000) {
                    Some(t) => println!("--- lenta ({}): {}\n{}…", g.content_type, page_title(&html), &t[..t.floor_char_boundary(240)]),
                    None => println!("--- lenta: текст не извлечён (лента — лента новостей, ок)"),
                }
            }
            Err(e) => println!("--- lenta недоступна читателке: {e} — фолбэк на следующий результат"),
        }
    }

    /// Ботозащищённый домен: forbes отдаёт 403 — фолбэк-цепочка обязана
    /// увидеть ошибку и уйти на следующий результат (docs/06, пункт про 403).
    #[tokio::test]
    #[ignore = "живая сеть"]
    async fn live_reader_botoprotek_403_fails_clean() {
        let r = fetch_body("https://www.forbes.com/", "", 1_000_000, Duration::from_secs(20)).await;
        match r {
            Err(e) => {
                println!("--- forbes (bot UA) → отказ: {e}");
                assert!(e.contains("403") || e.contains("429") || e.contains("HTTP"), "{e}");
            }
            Ok(g) => println!("--- forbes пустил ({}) — проверка актуальности защиты", g.content_type),
        }
    }

    /// SSRF-блок читалки живьём: localhost обязан отбиваться ДО соединения.
    #[tokio::test]
    #[ignore = "не сеть, но держим рядом: cargo test --lib reader::live -- --ignored"]
    async fn live_reader_ssrf_localhost_razsuden() {
        for u in ["http://127.0.0.1/x.html", "http://[::1]/", "http://169.254.169.254/latest/meta-data/"] {
            let e = fetch_body(u, "", 1000, Duration::from_secs(5)).await.expect_err("литерал обязан отбиться");
            println!("--- {u} → {e}");
            assert!(e.contains("запрещённый") || e.contains("приватный"), "{e}");
        }
    }
}

/// Сквозное живое доказательство читалки с НАСТОЯЩИМ шлюзом: запрос → DDG →
/// чтение страниц → роль «читатель» → выжимка. Дорожит один LLM-вызов,
/// поэтому тоже под --ignored (docs/06, «сыч нагугли почему кошки мурчат»).
#[cfg(test)]
mod live_e2e {
    use super::*;
    use crate::llm::LlmClient;
    use crate::store::Store;
    use crate::texts::TextCache;

    #[tokio::test]
    #[ignore = "живые сеть и LLM; cargo test --lib reader::live_e2e -- --ignored --nocapture"]
    async fn live_e2e_chitalka_murchat() {
        let cfg = crate::config::Config::from_env().expect(".env");
        let dir = std::env::temp_dir().join(format!("sych-test-{}-e2ereader", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), cfg.tz).await.unwrap();
        let pins = crate::net::parse_pins(&cfg.ip_pins).expect("пини");
        let http = crate::net::build_client(&pins).expect("http-клиент как в бою");
        let llm: Arc<dyn crate::llm::Llm> = Arc::new(LlmClient::new(http.clone(), &cfg, store.clone()));
        let tx = TextCache::load(std::path::Path::new("config/texts.toml")).expect("texts");
        let tx = tx.get();

        let q = "почему кошки мурчат";
        let out = crate::search::search(&http, &store, &cfg, q).await;
        println!("--- ЗАПРОС «сыч нагугли {}» → выдача: {} ({})", q, out.source.as_str(), out.hits.len());
        for h in &out.hits {
            println!("    • {} [{}]", h.title, h.url);
        }
        let read = enrich(&cfg, &store, &llm, &tx.prompt, out.hits.clone(), q, 1).await;
        assert!(read.enriched(), "читалка обязана прочесть хотя бы одну страницу живьём");
        let first = &read.hits[0];
        println!("--- ПРОЧИТАНО: живьём {}, из кэша {}\n--- ИТОГ: {}", read.read_live, read.cached, first.title);
        println!("{}", first.snippet);
        assert!(first.snippet.chars().count() > 200, "выжимка обязана быть содержательной");
        assert!(first.title.contains(" + ещё"), "заголовок склейки прочитанного: {}", first.title);
        store.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }
}
