//! Курсы валют: официальный фид ЦБ РФ (docs/06). XML `XML_daily.asp` —
//! стабильный годами формат без ключа. Фид в windows-1251, но нас интересуют
//! только ASCII-поля (CharCode/Nominal/Value) — кириллические имена берём из
//! своей таблицы по CharCode: windows-1251-декодер (новый крейт) не нужен,
//! таблица §2.2 остаётся закрытой (docs/03 §3.33).

use std::sync::OnceLock;

use fancy_regex::Regex;

use super::{LiveFacts, LiveMiss, LiveSource, LookupCtx, LookupFuture};

/// Живой прогон: `cargo test --lib sources::cbr::live -- --ignored`.
pub struct Cbr;

/// Что просили в реплике → CharCode фида.
const CURRENCY_PATTERNS: &[(&str, &str)] = &[
    (r"(?i)доллар|\$|\busd\b", "USD"),
    (r"(?i)\bевро\b|€|\beur\b", "EUR"),
    (r"(?i)юан|¥|\bcny\b", "CNY"),
    (r"(?i)фунт|\bgbp\b", "GBP"),
];

/// «Просто валюта/курс» без конкретной — показываем набор по умолчанию.
const DEFAULT_SET: &[&str] = &["USD", "EUR", "CNY"];

/// Русские имена по CharCode (см. module docs про кодировку фида).
fn ru_name(code: &str) -> String {
    match code {
        "USD" => "доллар США".into(),
        "EUR" => "евро".into(),
        "CNY" => "юань".into(),
        "GBP" => "фунт стерлингов".into(),
        other => other.to_string(),
    }
}

impl LiveSource for Cbr {
    fn name(&self) -> &'static str {
        "cbr"
    }

    fn detect(&self, lower: &str) -> bool {
        detect_re().is_match(lower).unwrap_or(false)
    }

    fn lookup<'a>(&'a self, cx: LookupCtx<'a>) -> LookupFuture<'a> {
        Box::pin(async move {
            let wanted = requested_currencies(cx.lower);
            if wanted.is_empty() {
                return Err(LiveMiss::Miss("не распознана ни одна валюта".into()));
            }
            let raw = crate::reader::fetch_body(
                &cx.cfg.cbr_url,
                &cx.cfg.search_domains_allow,
                2_000_000,
                std::time::Duration::from_secs(cx.cfg.read_timeout_s),
            )
            .await
            .map_err(LiveMiss::Miss)?;
            // Фид в windows-1251: гоним по ASCII-байтам, не-ASCII в именах
            // теряются — и ладно, имена у нас своя таблица.
            let xml = String::from_utf8_lossy(&raw.body).to_string();
            let Some(date) = feed_date(&xml) else {
                return Err(LiveMiss::Miss("в фиде нет даты".into()));
            };
            let mut lines: Vec<String> = Vec::new();
            for code in &wanted {
                match find_valute(&xml, code) {
                    Some((nominal, value)) => {
                        let unit = if nominal == 1 {
                            format!("1 {}", ru_name(code))
                        } else {
                            format!("{nominal} {}", ru_name(code))
                        };
                        lines.push(format!("{unit} = {value} ₽"));
                    }
                    None => tracing::debug!(code, "цб: валюты нет в фиде"),
                }
            }
            if lines.is_empty() {
                return Err(LiveMiss::Miss("запрошенных валют нет в фиде".into()));
            }
            let title = format!("Курсы ЦБ РФ на {date}");
            Ok(LiveFacts {
                triples: vec![(title, lines.join("\n"), "https://www.cbr.ru/currency_base/daily/".into())],
            })
        })
    }
}

fn detect_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bкурс[ауыем]?\b|\bдоллар|\bевро\b|\bюан|\bвалют|\bfx\b").expect("статика")
    })
}

/// Валюты, названные в реплике; «валют» без конкретики — дефолтный набор.
pub fn requested_currencies(lower: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for (pat, code) in CURRENCY_PATTERNS {
        let re = Regex::new(pat).expect("статика");
        if re.is_match(lower).unwrap_or(false) && !out.contains(code) {
            out.push(*code);
        }
    }
    if out.is_empty() && Regex::new(r"(?i)\bвалют|\bкурс[ауыем]?\b").unwrap().is_match(lower).unwrap_or(false) {
        return DEFAULT_SET.to_vec();
    }
    out
}

/// Атрибут Date фида — «на какую дату установлены курсы» (у ЦБ это завтра,
/// публикуется вечером; в ответе честно называем дату фида).
pub fn feed_date(xml: &str) -> Option<String> {
    let re = Regex::new(r#"Date="([^"]+)""#).unwrap();
    re.captures(xml).ok().flatten()?.get(1).map(|m| m.as_str().to_string())
}

/// Блок <Valute> с нужным CharCode → (Nominal, Value). Разбор сплитом по
/// тегам: XML-крейт ради четырёх ASCII-полей не заводим.
pub fn find_valute(xml: &str, code: &str) -> Option<(u32, String)> {
    for block in xml.split("<Valute").skip(1) {
        if tag(block, "CharCode")?.trim() != code {
            continue;
        }
        let nominal = tag(block, "Nominal")?.trim().parse().unwrap_or(1);
        let value = tag(block, "Value")?.trim().to_string();
        if value.is_empty() {
            return None;
        }
        return Some((nominal, value));
    }
    None
}

fn tag<'a>(block: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let rest = block.split(&open).nth(1)?;
    rest.split(&close).next()
}

// ============================ юниты (без сети) ============================

#[cfg(test)]
mod tests {
    use super::*;

    /// Фикстура — фрагмент реального фида от 22.12.2026 (ASCII-часть, имена
    /// не нужны: parser читает CharCode/Nominal/Value).
    const XML: &str = r#"<?xml version="1.0" encoding="windows-1251"?>
<ValCurs Date="23.12.2026" name="Foreign Currency Market">
<Valute ID="R01235"><NumCode>840</NumCode><CharCode>USD</CharCode><Nominal>1</Nominal><Name>US Dollar</Name><Value>78,4523</Value></Valute>
<Valute ID="R01239"><NumCode>978</NumCode><CharCode>EUR</CharCode><Nominal>1</Nominal><Name>Euro</Name><Value>91,2041</Value></Valute>
<Valute ID="R01244"><NumCode>156</NumCode><CharCode>CNY</CharCode><Nominal>10</Nominal><Name>Chinese Yuan</Name><Value>10,8337</Value></Valute>
</ValCurs>"#;

    #[test]
    fn data_fida_i_valyuty() {
        assert_eq!(feed_date(XML).as_deref(), Some("23.12.2026"));
        assert_eq!(find_valute(XML, "USD"), Some((1, "78,4523".to_string())));
        assert_eq!(find_valute(XML, "CNY"), Some((10, "10,8337".to_string())));
        assert_eq!(find_valute(XML, "GBP"), None);
    }

    #[test]
    fn valyuty_iz_repliki() {
        assert_eq!(requested_currencies("сыч курс доллара"), vec!["USD"]);
        assert_eq!(requested_currencies("доллар и евро почём?"), vec!["USD", "EUR"]);
        assert_eq!(requested_currencies("сыч, сколько юань"), vec!["CNY"]);
        // «курс» без конкретики — дефолтный набор; «курс молодого бойца» тоже
        // даст дефолт — фолбэк (поиск по фразе) перекрывает редкие промахи.
        assert_eq!(requested_currencies("курс валют"), vec!["USD", "EUR", "CNY"]);
        assert!(requested_currencies("как дела").is_empty());
    }

    #[test]
    fn detect_poznaet_valyutnye_intenty() {
        let c = Cbr;
        assert!(c.detect("курс доллара"));
        assert!(c.detect("сыч, курс евро?"));
        assert!(c.detect("почём юани"));
        assert!(!c.detect("какая погода"));
    }

    #[test]
    fn proмах_bez_valyuty_ne_panikuje() {
        // Детект может сказать «курс» и без валюты («курс молодого бойца») —
        // это штатный Miss/дефолт, смотрим поведение чистой функции без сети.
        let r = requested_currencies("университетский курс");
        assert!(r.is_empty() || r == vec!["USD", "EUR", "CNY"]);
    }
}

// ============================ живые доказательства (--ignored) ============================

#[cfg(test)]
mod live {
    use super::*;
    use crate::store::Store;

    /// Фид ЦБ живьём: дата и хотя бы доллар с числом.
    #[tokio::test]
    #[ignore = "живая сеть; cargo test --lib sources::cbr::live -- --ignored --nocapture"]
    async fn live_cbr_feed_usd() {
        let cfg = crate::config::Config::from_env().expect(".env должен быть загружен");
        let dir = std::env::temp_dir().join(format!("sych-test-{}-livecbr", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), cfg.tz).await.unwrap();
        let http = reqwest::Client::new();
        let cx = LookupCtx { http: &http, store: &store, cfg: &cfg, lower: "сыч курс доллара" };
        let facts = Cbr.lookup(cx).await.expect("ЦБ обязан отдать курс");
        let (title, snippet, url) = &facts.triples[0];
        println!("--- ЗАПРОС «сыч курс доллара»\n--- {title}\n{snippet}\n(источник: {url})");
        assert!(snippet.contains("₽"), "{snippet}");
        store.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }
}
