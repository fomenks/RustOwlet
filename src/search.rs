//! Поиск через DuckDuckGo вместо googleSearch-grounding (архитектура §7):
//! цепочка кэш → ddg-html → wiki-фолбэки, формат инжекции «=== РЕЗУЛЬТАТЫ ПОИСКА ===».
//!
//! Оба эндпоинта ходят через общий клиент из `net.rs` — то есть с IPv4-пинами
//! (`api.telegram.org`, `ru.wikipedia.org` по умолчанию, §7.2/§2.4). DDG-пин в
//! таблице не нужен: html.duckduckgo.com резолвится IPv4-адресом (проверено В.2),
//! а ловушку lite.duckduckgo.com (202 «как будто ОК») мы не трогаем вовсе.

use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::instrument;

use crate::config::Config;
use crate::store::Store;

/// Одна строка выдачи: заголовок, адрес, сниппет.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// TTL свежести кэша — 15 мин (§7.2: «курс доллара» должен быть свежим).
pub const CACHE_TTL_SEC: i64 = 15 * 60;
/// stale-if-error: при отказе всей цепочки отдаём протухшую запись до 24 ч.
pub const STALE_TTL_SEC: i64 = 24 * 3600;
/// Топ-5, порядок как в выдаче (§7.2).
pub const MAX_HITS: usize = 5;
/// Таймаут одного обращения (§7.2: wiki — 6 с, максимум 1 попытка).
const HTTP_TIMEOUT: Duration = Duration::from_secs(6);
/// Пауза между двумя попытками DDG.
const DDG_PAUSE: Duration = Duration::from_millis(250);
/// UA браузера — html.-эндпоинт отдаёт 200 и без него (проверено В.2), но
/// идентичность «обычного браузера» снижает шанс получить антибот-страницу.
const UA: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0";

/// Результат цепочки: откуда данные — нужно для лога и для «не гуглится».
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    Ddg,
    WikiSummary,
    WikiSearch,
    /// Свежий снимок из кэша (не старше 15 мин).
    CacheFresh,
    /// Протухший снимок, отданный потому что вся живая цепочка легла.
    CacheStale,
    /// Цепочка не дала ничего — вызывающий честно скажет «не гуглится».
    Nothing,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Ddg => "ddg",
            Source::WikiSummary => "wiki_summary",
            Source::WikiSearch => "wiki_search",
            Source::CacheFresh => "cache",
            Source::CacheStale => "cache_stale",
            Source::Nothing => "none",
        }
    }
    fn is_live(self) -> bool {
        matches!(self, Source::Ddg | Source::WikiSummary | Source::WikiSearch)
    }
}

#[derive(Debug, Clone)]
pub struct SearchOutcome {
    pub hits: Vec<Hit>,
    pub source: Source,
}

impl SearchOutcome {
    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }
}

/// Ключ кэша: lower(trim(query)) — как в архитектуре §7.2.
pub fn cache_key(query: &str) -> String {
    query.trim().to_lowercase()
}

/// Разбор выдачи `html.duckduckgo.com/html` (п. 7.2).
///
/// Блок результата — `div.result`; заголовок/ссылка — `a.result__a`; сниппет —
/// `.result__snippet`. Отбрасываем: рекламные `.result--ad`, результаты без href,
/// служебные домены duckduckgo.com и ссылки, из которых не удалось вытащить uddg.
/// Возвращаем не больше MAX_HITS, порядок — как в выдаче.
pub fn parse_ddg_html(html: &str) -> Vec<Hit> {
    let doc = scraper::Html::parse_fragment(html);
    // Селекторы дешевле держать один раз; `div.result--ad` тоже матчится на
    // `.result`, поэтому рекламу отсекаем по классам вручную.
    let sel_result = scraper::Selector::parse("div.result").expect("валидный селектор");
    let sel_link = scraper::Selector::parse("a.result__a").expect("валидный селектор");
    let sel_snippet = scraper::Selector::parse(".result__snippet").expect("валидный селектор");
    let blocks = doc.select(&sel_result);
    let mut hits = Vec::new();
    for block in blocks {
        if block.value().attr("class").is_some_and(|c| c.contains("result--ad")) {
            continue;
        }
        let Some(link) = block.select(&sel_link).next() else {
            continue;
        };
        let Some(href) = link.value().attr("href") else {
            continue;
        };
        let Some(url) = unwrap_ddg_url(href) else {
            continue;
        };
        if is_ddg_internal(&url) {
            continue;
        }
        let title = link.text().collect::<String>().trim().to_string();
        let snippet = block
            .select(&sel_snippet)
            .next()
            .map(|n| collapse_ws(&n.text().collect::<String>()))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        hits.push(Hit {
            title,
            url,
            snippet,
        });
        if hits.len() == MAX_HITS {
            break;
        }
    }
    hits
}

/// Разворачивание редиректа `//duckduckgo.com/l/?uddg=<percent-encoded>&rut=…`
/// в реальный адрес. Обычные (уже прямые) ссылки проходят как есть.
pub fn unwrap_ddg_url(href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    let query = match href.split_once("?") {
        Some((base, q)) if base.ends_with("/l") || base.ends_with("/l/") => q,
        _ => return Some(href.to_string()),
    };
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == "uddg" {
            let decoded = percent_decode(v);
            if decoded.is_empty() {
                return None;
            }
            return Some(decoded);
        }
    }
    None
}

/// Percent-decode без внешней зависимости (нужны только байты UTF-8; то, что
/// не распарсилось, оставляем как есть — хуже выдачи не будет).
fn percent_decode(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() + 1 && hex2(&bytes[i + 1..i + 3]).is_some() => {
                out.push(hex2(&bytes[i + 1..i + 3]).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex2(pair: &[u8]) -> Option<u8> {
    if pair.len() != 2 {
        return None;
    }
    let hi = (pair[0] as char).to_digit(16)?;
    let lo = (pair[1] as char).to_digit(16)?;
    Some((hi * 16 + lo) as u8)
}

/// Служебные адреса самой DuckDuckGo в выдаче бесполезны.
fn is_ddg_internal(url: &str) -> bool {
    let host = url
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
        .unwrap_or(url.split('/').next().unwrap_or(""));
    let host = host.split(':').next().unwrap_or(host).to_lowercase();
    host == "duckduckgo.com" || host.ends_with(".duckduckgo.com")
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Основной поиск: DDG html (×2 попытки, пауза 250 мс). Ошибки не паникуем —
/// цепочка должна уметь gracefully падать на фолбэки.
#[instrument(skip(http), fields(query = %query))]
pub async fn ddg_search(http: &reqwest::Client, base: &str, query: &str) -> Result<Vec<Hit>> {
    let url = format!("{base}/?q={}", urlencode(query));
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(DDG_PAUSE).await;
        }
        match http
            .get(&url)
            .timeout(HTTP_TIMEOUT)
            .header(reqwest::header::USER_AGENT, UA)
            .header(reqwest::header::ACCEPT_LANGUAGE, "ru")
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                // UTF-8 с потерями: DDG отдаёт windows-1251 редко, а crate encoding
                // в списке §2.2 нет.
                let body = resp.text().await.unwrap_or_default();
                if !status.is_success() {
                    last_err = Some(anyhow::anyhow!("DDG ответил HTTP {status}"));
                    continue;
                }
                let hits = parse_ddg_html(&body);
                if hits.is_empty() {
                    // Пустая выдача при 200 — это либо действительно пусто, либо
                    // антибот-страница. Пробуем ещё раз, потом фолбэк.
                    last_err = Some(anyhow::anyhow!(
                        "DDG вернул 200 без результатов ({} байт) — подозрение на антибот",
                        body.len()
                    ));
                    continue;
                }
                return Ok(hits);
            }
            Err(e) => {
                last_err = Some(anyhow::anyhow!("сетевой сбой DDG: {e}"));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("DDG: неизвестный отказ")))
}

/// Фолбэк-1: REST summary Википедии (`/api/rest_v1/page/summary/<заголовок>`).
/// Хорошо работает на «кто такой X». 404 → None (не ошибка, просто нет статьи).
pub async fn wiki_summary(http: &reqwest::Client, base: &str, title: &str) -> Result<Option<Hit>> {
    let url = format!(
        "{base}/api/rest_v1/page/summary/{}",
        urlencode(title.trim())
    );
    let resp = http
        .get(&url)
        .timeout(HTTP_TIMEOUT)
        .header(reqwest::header::USER_AGENT, UA)
        .send()
        .await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        anyhow::bail!("wiki summary HTTP {}", resp.status());
    }
    let body: serde_json::Value = resp.json().await?;
    Ok(summary_to_hit(&body, base, title))
}

/// Разбор REST-summary в Hit (вынесено — тестируется без сети).
pub fn summary_to_hit(body: &serde_json::Value, base: &str, title: &str) -> Option<Hit> {
    let extract = body.get("extract")?.as_str()?.trim();
    if extract.is_empty() {
        return None;
    }
    let page_title = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or(title)
        .to_string();
    Some(Hit {
        title: page_title.clone(),
        url: format!("{base}/wiki/{}", urlencode(&page_title)),
        snippet: collapse_ws(extract),
    })
}

/// Фолбэк-2: search API (`action=query&list=search`), берём первый результат.
/// Работает нестабильно (В.4) — потому ровно 1 попытка и таймаут 6 с.
pub async fn wiki_search_first(http: &reqwest::Client, base: &str, query: &str) -> Result<Option<Hit>> {
    let url = format!(
        "{base}/w/api.php?action=query&list=search&srlimit=1&format=json&srsearch={}",
        urlencode(query)
    );
    let resp = http
        .get(&url)
        .timeout(HTTP_TIMEOUT)
        .header(reqwest::header::USER_AGENT, UA)
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("wiki search HTTP {}", resp.status());
    }
    let body: serde_json::Value = resp.json().await?;
    let first = body
        .pointer("/query/search")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());
    let Some(first) = first else { return Ok(None) };
    let Some(title) = first.get("title").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let title = title.to_string();
    // snippet из API содержит HTML-теги — чистим их грубо.
    let snippet = collapse_ws(&strip_tags(first.get("snippet").and_then(|v| v.as_str()).unwrap_or("")));
    Ok(Some(Hit {
        title: title.clone(),
        url: format!("{base}/wiki/{}", urlencode(&title)),
        snippet,
    }))
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// Минимальный percent-encode (без crate): пробелы и всё, что ломает query.
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            c => out.push_str(&format!("%{c:02X}")),
        }
    }
    out
}

/// Полная цепочка §7.2: кэш → ddg-html → wiki summary → wiki search.
///
/// Кэш живёт в SQLite (`search_cache`) и переживает рестарт. При отказе всей
/// живой цепочки отдаём протухшую запись до 24 ч (stale-if-error).
pub async fn search(http: &reqwest::Client, store: &Store, cfg: &Config, query: &str) -> SearchOutcome {
    let key = cache_key(query);
    let cached = store.search_cache_row(&key).await.unwrap_or(None);
    let now = chrono::Utc::now().timestamp();
    if let Some((hits_json, source, ts)) = &cached
        && now - ts <= CACHE_TTL_SEC
            && let Ok(hits) = serde_json::from_str::<Vec<Hit>>(hits_json) {
                tracing::debug!(source = %source, age = now - ts, "поиск: свежий кэш");
                return SearchOutcome {
                    hits,
                    source: Source::CacheFresh,
                };
            }

    let mut outcome = SearchOutcome {
        hits: Vec::new(),
        source: Source::Nothing,
    };
    match ddg_search(http, &cfg.search_ddg_base, query).await {
        Ok(hits) => {
            outcome = SearchOutcome {
                hits,
                source: Source::Ddg,
            };
        }
        Err(e) => {
            tracing::warn!("DDG не дал выдачу ({e:#}), пробую Википедию");
            match wiki_summary(http, &cfg.search_wiki_base, query).await {
                Ok(Some(hit)) => {
                    outcome = SearchOutcome {
                        hits: vec![hit],
                        source: Source::WikiSummary,
                    };
                }
                Ok(None) => match wiki_search_first(http, &cfg.search_wiki_base, query).await {
                    Ok(Some(hit)) => {
                        outcome = SearchOutcome {
                            hits: vec![hit],
                            source: Source::WikiSearch,
                        };
                    }
                    Ok(None) => tracing::warn!("Википедия тоже молчит"),
                    Err(e) => tracing::warn!("wiki search упал: {e:#}"),
                },
                Err(e) => tracing::warn!("wiki summary упал: {e:#}"),
            }
        }
    }

    if outcome.source.is_live() && !outcome.hits.is_empty() {
        // Класть в кэш под тем же ключом, под которым читали (нижний регистр).
        store
            .search_cache_put(
                &key,
                &serde_json::to_string(&outcome.hits).unwrap_or_default(),
                outcome.source.as_str(),
                now,
            )
            .await;
        return outcome;
    }

    // Вся живая цепочка легла — отдаём stale, если он есть и не старше суток.
    if let Some((hits_json, source, ts)) = &cached
        && now - ts <= STALE_TTL_SEC
            && let Ok(hits) = serde_json::from_str::<Vec<Hit>>(hits_json) {
                tracing::warn!(source = %source, age = now - ts, "поиск: живых данных нет, отдаю протухший кэш");
                return SearchOutcome {
                    hits,
                    source: Source::CacheStale,
                };
            }
    outcome
}

/// Текст «не гуглится» in-character — вызывается, когда цепочка не дала ничего.
pub fn not_searchable(persona_line: &str) -> String {
    format!(
        "{persona_line}\n\n(Поиск не дал результатов: ни DuckDuckGo, ни Википедия. \
         Так что отвечаю по своим знаниям — и не ручаюсь за свежесть.)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Кусок реальной разметки html.duckduckgo.com (В.2): uddg-редиректы,
    /// ad-блок, результат без href, служебная ссылка duckduckgo.com.
    const SAMPLE: &str = r#"
    <div class="result results_links results_links_deep web-result">
      <h2 class="result__title">
        <a rel="noopener" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fcbr.ru%2Fcurrency%2F&rut=abc123">
          Официальные курсы валют | ЦБ РФ
        </a>
      </h2>
      <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fcbr.ru%2Fcurrency%2F">
        Центральный банк Российской Федерации установил с 18.12.2026
        следующие    курсы доллара и евро.
      </a>
    </div>
    <div class="result result--ad">
      <a class="result__a" href="https://ads.example/buy">Купи курс!</a>
    </div>
    <div class="result">
      <a class="result__a">без href вообще</a>
      <div class="result__snippet">не видно</div>
    </div>
    <div class="result">
      <a class="result__a" href="https://duckduckgo.com/anything">Служебная DDG</a>
    </div>
    <div class="result">
      <a class="result__a" href="https://www.investing.com/currencies/usd-rub">
        USD/RUB — Курс доллара
      </a>
      <div class="result__snippet">Актуальный  <b>курс</b>   доллара к рублю.</div>
    </div>
    "#;

    #[test]
    fn parse_ddg_html_ports_scythe_selectors() {
        let hits = parse_ddg_html(SAMPLE);
        // Два валидных результата: ЦБ РФ и Investing; ad/без-href/duckduckgo — отброшены.
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].url, "https://cbr.ru/currency/");
        assert_eq!(hits[0].title, "Официальные курсы валют | ЦБ РФ");
        assert_eq!(
            hits[0].snippet,
            "Центральный банк Российской Федерации установил с 18.12.2026 следующие курсы доллара и евро."
        );
        assert_eq!(hits[1].url, "https://www.investing.com/currencies/usd-rub");
        // Текст берётся из .result__snippet; теги внутри вычищаются, пробелы схлопываются.
        assert_eq!(hits[1].snippet, "Актуальный курс доллара к рублю.");
    }

    #[test]
    fn parse_respects_top_five_limit() {
        let one = "<div class=\"result\"><a class=\"result__a\" href=\"https://e.com/1\">t</a></div>";
        let many: String = (0..9).map(|i| one.replace("/1", &format!("/{i}"))).collect();
        assert_eq!(parse_ddg_html(&many).len(), MAX_HITS);
    }

    #[test]
    fn uddg_redirect_is_unwrapped() {
        assert_eq!(
            unwrap_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fru.wikipedia.org%2Fwiki%2F%D0%A1%D0%BE%D0%B2%D1%8B&rut=x").unwrap(),
            "https://ru.wikipedia.org/wiki/Совы"
        );
        assert_eq!(
            unwrap_ddg_url("https://example.com/page?a=1"),
            Some("https://example.com/page?a=1".into())
        );
        assert_eq!(unwrap_ddg_url(""), None);
        // Редирект без uddg — бесполезен.
        assert_eq!(unwrap_ddg_url("//duckduckgo.com/l/?rut=abc"), None);
        // Битый percent-encoding не должен ронять разбор.
        assert_eq!(unwrap_ddg_url("https://e.com/%zz").unwrap(), "https://e.com/%zz");
    }

    #[test]
    fn percent_encode_matches_curl_expectations() {
        assert_eq!(urlencode("курс доллара рубля"), "%D0%BA%D1%83%D1%80%D1%81+%D0%B4%D0%BE%D0%BB%D0%BB%D0%B0%D1%80%D0%B0+%D1%80%D1%83%D0%B1%D0%BB%D1%8F");
        assert_eq!(urlencode("Совы"), "%D0%A1%D0%BE%D0%B2%D1%8B");
    }

    #[test]
    fn cache_key_is_lowered_and_trimmed() {
        assert_eq!(cache_key("  Курс Доллара  "), "курс доллара");
    }

    #[test]
    fn summary_to_hit_uses_extract_and_title() {
        let body = serde_json::json!({
            "title": "Совы",
            "extract": "    Совы — отряд    птиц.  ",
        });
        let hit = summary_to_hit(&body, "https://ru.wikipedia.org", "совы").unwrap();
        assert_eq!(hit.title, "Совы");
        assert_eq!(hit.url, "https://ru.wikipedia.org/wiki/%D0%A1%D0%BE%D0%B2%D1%8B");
        assert_eq!(hit.snippet, "Совы — отряд птиц.");
        assert!(summary_to_hit(&serde_json::json!({"title":"x"}), "", "x").is_none());
    }

    #[test]
    fn strip_tags_removes_markup_only() {
        assert_eq!(strip_tags("Совы <i>ночные</i>   птицы"), "Совы ночные   птицы");
    }

    #[tokio::test]
    async fn ddg_search_fails_on_antibot_page() {
        // Ловушка lite.duckduckgo.com: HTTP 202 + антибот-тело (В.2). Даже если
        // кто-то подменит base на битый — мы должны ошибкой уйти на фолбэк.
        let (addr, _h) = spawn_stub(vec![(
            202,
            "<html><script>anomaly.js?sv=lite&cc=botnet</script><div class=\"anomaly-modal\"></div></html>",
        )])
        .await;
        let http = reqwest::Client::new();
        let res = ddg_search(&http, &format!("http://{addr}/html"), "курс доллара").await;
        assert!(res.is_err(), "202 без результатов обязан считаться отказом");
    }

    #[tokio::test]
    async fn chain_falls_back_to_wiki_when_ddg_broken() {
        // DDG отвечает 500 дважды (обе попытки), затем wiki-summary даёт JSON.
        let (addr, hits) = spawn_stub(vec![
            (500, "внутренняя ошибка заглушки"),
            (500, "внутренняя ошибка заглушки (повтор)"),
            (
                200,
                "{\"title\":\"Совы\",\"extract\":\"Совы — отряд птиц.\"}",
            ),
        ])
        .await;
        let cfg = test_cfg(&addr);
        let store = test_store("fallback").await;
        let http = reqwest::Client::new();
        let out = search(&http, &store, &cfg, "Совы").await;
        assert_eq!(out.source, Source::WikiSummary);
        assert_eq!(out.hits[0].title, "Совы");
        // 1) DDG дёрнут дважды (попытка + ретрай), 2) затем один wiki-summary.
        assert_eq!(*hits.lock().unwrap(), vec!["/html/?q=%D0%A1%D0%BE%D0%B2%D1%8B", "/html/?q=%D0%A1%D0%BE%D0%B2%D1%8B", "/api/rest_v1/page/summary/%D0%A1%D0%BE%D0%B2%D1%8B"]);
        drop_store(store, "fallback").await;
    }
    #[tokio::test]
    async fn second_query_is_served_from_cache_without_network() {
        // Отдаём один валидный DDG-ответ; повторный вызов не должен дёргать сеть.
        let (addr, hits) = spawn_stub(vec![(
            200,
            "<div class=\"result\"><a class=\"result__a\" href=\"https://e.ru/a\">Заголовок</a><div class=\"result__snippet\">сниппет</div></div>",
        )])
        .await;
        let cfg = test_cfg(&addr);
        let store = test_store("cachetest").await;
        let http = reqwest::Client::new();
        let first = search(&http, &store, &cfg, "тест кэш").await;
        assert_eq!(first.source, Source::Ddg);
        // Кладём в кэш асинхронно (fire-and-forget) — дождимся записи в БД.
        wait_cache(&store, "тест кэш").await;
        let second = search(&http, &store, &cfg, "ТЕСТ Кэш").await;
        assert_eq!(second.source, Source::CacheFresh, "повтор обязан сесть в кэш");
        assert_eq!(second.hits, first.hits);
        // Ровно один запрос в сеть, несмотря на два вызова.
        assert_eq!(hits.lock().unwrap().len(), 1);
        drop_store(store, "cachetest").await;
    }

    #[tokio::test]
    async fn stale_cache_is_served_when_live_chain_is_down() {
        let (addr, hits) = spawn_stub(vec![(200, "<div class=\"result\"><a class=\"result__a\" href=\"https://e.ru/a\">Первый</a></div>")])
            .await;
        let cfg = test_cfg(&addr);
        let store = test_store("stale").await;
        let http = reqwest::Client::new();
        search(&http, &store, &cfg, "протухни").await;
        wait_cache(&store, "протухни").await;
        // Помечаем запись как протухшую (TTL+1) — не трогая живую выдачу.
        store
            .search_cache_put(
                "протухни",
                &serde_json::to_string(&[Hit {
                    title: "Первый".into(),
                    url: "https://e.ru/a".into(),
                    snippet: String::new(),
                }])
                .unwrap(),
                "ddg",
                chrono::Utc::now().timestamp() - CACHE_TTL_SEC - 10,
            )
            .await;
        // Дождаться, пока «протухшая» перепись ляжет в БД (writer асинхронный).
        for _ in 0..100 {
            let stale = store
                .search_cache_row("протухни")
                .await
                .unwrap()
                .is_some_and(|(_, _, ts)| ts < chrono::Utc::now().timestamp() - CACHE_TTL_SEC);
            if stale {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let before = hits.lock().unwrap().len();
        let out = search(&http, &store, &cfg, "протухни").await;
        assert_eq!(out.source, Source::CacheStale);
        assert_eq!(out.hits[0].title, "Первый");
        // Живая цепочка всё-таки дёргалась (DDG ×2), но результат — из кэша.
        assert_eq!(
            hits.lock().unwrap().get(before),
            Some(&"/html/?q=%D0%BF%D1%80%D0%BE%D1%82%D1%83%D1%85%D0%BD%D0%B8".to_string())
        );
        drop_store(store, "stale").await;
    }

    fn test_cfg(addr: &str) -> Config {
        Config {
            telegram_token: "1:x".into(),
            openai_base_url: "http://127.0.0.1:1".into(),
            openai_api_keys: vec!["k".into()],
            llm_model: "m".into(),
            admin_user_id: None,
            tz: chrono_tz::Europe::Moscow,
            ip_pins: String::new(),
            db_path: std::env::temp_dir().join("sych-search-unused.db"),
            effort_answer: crate::config::Effort::None,
            effort_archive: crate::config::Effort::Low,
            p_prob: 0.0,
            p_react: 0.0,
            context_size: 30,
            buffer_size: 20,
            max_media_mb: 20,
            search_domains_allow: String::new(),
            search_ddg_base: format!("http://{addr}/html"),
            search_wiki_base: format!("http://{addr}"),
            reflex_every: 1,
        }
    }

    async fn test_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!(
            "sych-test-{}-search-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Store::open(&dir.join("sych.db"), chrono_tz::Europe::Moscow)
            .await
            .unwrap()
    }

    /// Останавливаем писателя и сносим временную базу теста.
    async fn drop_store(store: Store, tag: &str) {
        store.shutdown().await;
        let dir = std::env::temp_dir().join(format!(
            "sych-test-{}-search-{tag}",
            std::process::id()
        ));
        std::fs::remove_dir_all(dir).ok();
    }

    /// Ждём, пока fire-and-forget запись кэша дойдёт до БД (макс. 2 с).
    async fn wait_cache(store: &Store, key: &str) {
        for _ in 0..100 {
            if store.search_cache_row(key).await.unwrap().is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("запись кэша «{key}» так и не появилась");
    }

    /// Живая проверка §12.M2.1: реальный html.duckduckgo.com с этой машины.
    /// Гонять: `cargo test --lib live_ -- --ignored --nocapture` (сеть нужна).
    #[tokio::test]
    #[ignore = "бьёт в живую сеть; прогонять вручную флагом --ignored"]
    async fn live_ddg_real_issue() {
        let http = reqwest::Client::new();
        let hits = ddg_search(&http, "https://html.duckduckgo.com/html", "курс доллара к рублю ЦБ")
            .await
            .expect("живой DDG обязан ответить");
        println!("--- живая выдача DDG ({} шт.) ---", hits.len());
        for h in hits.iter().take(3) {
            println!("• {} — {}\n  {}", h.title, h.url, h.snippet.chars().take(120).collect::<String>());
        }
        assert!(!hits.is_empty());
    }

    /// Живая проверка фолбэка: ru.wikipedia.org REST-summary (пин IPv4 обязателен).
    #[tokio::test]
    #[ignore = "бьёт в живую сеть; прогонять вручную флагом --ignored"]
    async fn live_wiki_real_summary() {
        let pins = crate::net::parse_pins("ru.wikipedia.org=185.15.59.224").unwrap();
        let http = crate::net::build_client(&pins).unwrap();
        let hit = wiki_summary(&http, "https://ru.wikipedia.org", "Совы")
            .await
            .expect("wiki REST жив")
            .expect("статья «Совы» есть");
        println!("--- живой Википедийный фолбэк ---\n{} — {}\n{}", hit.title, hit.url, hit.snippet);
        assert!(hit.snippet.chars().count() > 30);
    }

    /// Однопоточная HTTP-заглушка: отдаёт ответы по порядку, пишет пути запросов.
    /// Считает только GET и не читает тело — этого хватает для цепочки поиска.
    async fn spawn_stub(replies: Vec<(u16, &str)>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let req_out = requests.clone();
        let bodies: Vec<(u16, String)> = replies.into_iter().map(|(s, b)| (s, b.to_string())).collect();
        std::thread::spawn(move || {
            let mut idx = 0usize;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or("").to_string();
                // Путь из «GET /path?query HTTP/1.1».
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                req_out.lock().unwrap().push(path);
                let (code, body) = bodies
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| (503, "заглушка исчерпала ответы".to_string()));
                idx += 1;
                let resp = format!(
                    "HTTP/1.1 {code} St\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (addr, requests)
    }
}
