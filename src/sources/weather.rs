//! Погода: Open-Meteo без ключа (docs/06, требование «бесплатные сервисы»).
//! Геокодер (город → координаты) + прогноз (текущая + сегодня/завтра).
//! Точные числа за 1 сетевой вызов (геокодер обычно сидит в кэше ≤ 24 ч)
//! + 1 LLM-реплику (answer пересказывает блок в характере).

use std::sync::OnceLock;

use fancy_regex::Regex;
use serde_json::Value;

use super::{LiveFacts, LiveMiss, LookupCtx, LookupFuture, LiveSource, f64, fmt_temp, get_json};

/// Живой прогон: `cargo test --lib sources::weather::live -- --ignored`.
pub struct Weather;

impl LiveSource for Weather {
    fn name(&self) -> &'static str {
        "weather"
    }

    fn detect(&self, lower: &str) -> bool {
        weather_re().is_match(lower).unwrap_or(false)
    }

    fn lookup<'a>(&'a self, cx: LookupCtx<'a>) -> LookupFuture<'a> {
        Box::pin(async move {
            let city = match extract_city(cx.lower) {
                Some(c) => c,
                None if !cx.cfg.default_city.trim().is_empty() => {
                    cx.cfg.default_city.trim().to_string()
                }
                None => return Err(LiveMiss::Ask),
            };
            let geo = geocode(&cx, &city).await?;
            let point = geo.ok_or_else(|| {
                LiveMiss::Miss(format!("геокодер не знает город «{city}»"))
            })?;
            let forecast_url = format!(
                "{}/v1/forecast?latitude={}&longitude={}&current=temperature_2m,apparent_temperature,precipitation,weather_code,wind_speed_10m&daily=temperature_2m_max,temperature_2m_min,precipitation_probability_max&timezone={}&forecast_days=2",
                cx.cfg.meteo_base.trim_end_matches('/'),
                point.lat,
                point.lon,
                crate::search::urlencode(cx.cfg.tz.name()),
            );
            let fc = get_json(&forecast_url, cx.cfg)
                .await
                .map_err(LiveMiss::Miss)?;
            let facts = render_facts(&point, &fc, cx.cfg.tz.name());
            Ok(LiveFacts { triples: facts })
        })
    }
}

fn weather_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bпогод\w*\b|\bтемператур\w*\b|\bметео\b|\bмороз\w*\b")
            .expect("статика")
    })
}

fn prepositions_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?iu)^(?:в|во|на|для|около|у)\s+").expect("статика"))
}

/// Слова, которые городом быть не могут (обязательная чистка хвоста и начала).
const STOPWORDS: &[&str] = &[
    "какая", "какой", "какое", "как", "что", "где", "будет", "будет", "сейчас", "сегодня",
    "завтра", "послезавтра", "улице", "окне", "меня", "мне", "нам", "нас", "скажи", "покажи",
    "скинь", "сообщение", "интересует", "хочу", "знаешь", "на", "у",
];

/// Город из реплики: всё после слова-триггера, минус предлоги/стопслова,
/// максимум 3 слова (Санкт-Петербург, Нижний Новгород). Ничего не осталось —
/// None (затем дефолт или переспрос).
pub fn extract_city(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let m = weather_re().find(&lower).ok().flatten()?;
    let tail = &lower[m.end()..];
    let tail = prepositions_re().replace(tail.trim_start(), "");
    let mut words: Vec<&str> = Vec::new();
    for w in tail.split_whitespace() {
        let w = w.trim_matches(|c: char| !c.is_alphabetic() && c != '-');
        if w.is_empty() || STOPWORDS.contains(&w) {
            continue;
        }
        words.push(w);
        if words.len() == 3 {
            break;
        }
    }
    // Хвостовые стопслова («сочи сейчас» → «сочи»).
    while let Some(last) = words.last() {
        if STOPWORDS.contains(last) {
            words.pop();
        } else {
            break;
        }
    }
    if words.is_empty() {
        return None;
    }
    let city = words.join(" ");
    // Одна буква/цифра — не город.
    if city.chars().count() < 2 {
        return None;
    }
    Some(city)
}

/// Выбор города из выдачи геокодера (ловушка двойников проверена живьём
/// 22.12.2026: «ростов» первым отдаёт мелкий Ростов (Украина), «сочи» по
/// голому населению — Сочимилько). Ключ сортировки по убыванию веса:
/// 1) город-миллионник/крупный (≥100k) — подавляющая вероятность человека;
/// 2) ТОЧНОЕ совпадение имени (Сочимилько — не Сочи);
/// 3) страна = Россия (бот русскоязычный, TZ московский);
/// 4) население как последний арбитр.
fn pick_geopoint(results: &[Value], query: &str) -> Option<GeoPoint> {
    let q = query.trim().to_lowercase();
    let scored = results.iter().filter_map(|r| {
        let pop = r.get("population").and_then(Value::as_f64).unwrap_or(0.0);
        let name = r.get("name").and_then(Value::as_str)?.to_string();
        let country = r.get("country").and_then(Value::as_str).unwrap_or("").to_string();
        let key = (
            pop >= 100_000.0,
            name.to_lowercase() == q,
            country == "Россия",
            pop,
        );
        let p = GeoPoint {
            name,
            country,
            lat: r.get("latitude").and_then(Value::as_f64)?,
            lon: r.get("longitude").and_then(Value::as_f64)?,
        };
        Some((key, p))
    });
    Some(
        scored
            .max_by(|(a, _), (b, _)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))?
            .1,
    )
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct GeoPoint {
    name: String,
    country: String,
    lat: f64,
    lon: f64,
}

/// Геокодер с кэшем ≤ 24 ч (население — не погода, координаты не меняются):
/// ключ «geo:<город>» в той же search_cache (префикс с вопросами не спорит).
async fn geocode(cx: &LookupCtx<'_>, city: &str) -> Result<Option<GeoPoint>, LiveMiss> {
    let key = format!("geo:{}", city.to_lowercase());
    let now = chrono::Utc::now().timestamp();
    if let Ok(Some((json, _src, ts))) = cx.store.search_cache_row(&key).await
        && now - ts <= 24 * 3600
        && let Ok(p) = serde_json::from_str::<GeoPoint>(&json)
    {
        tracing::debug!(city, "живые данные: координаты из кэша");
        return Ok(Some(p));
    }
    let url = format!(
        "{}/v1/search?name={}&count=10&language=ru&format=json",
        cx.cfg.geocode_base.trim_end_matches('/'),
        crate::search::urlencode(city),
    );
    let v = get_json(&url, cx.cfg).await.map_err(LiveMiss::Miss)?;
    let Some(results) = v.get("results").and_then(Value::as_array) else {
        return Ok(None);
    };
    let Some(point) = pick_geopoint(results, city) else {
        return Ok(None);
    };
    cx.store
        .search_cache_put(
            &key,
            &serde_json::to_string(&point).unwrap_or_default(),
            "geocode",
            now,
        )
        .await;
    Ok(Some(point))
}

/// Расшифровка WMO-кодов погоды (таблица open-meteo docs — это данные
/// протокола, не реплики Сыча, поэтому не в texts.toml).
pub fn wmo_text(code: u64) -> &'static str {
    match code {
        0 => "ясно",
        1 => "в основном ясно",
        2 => "переменная облачность",
        3 => "пасмурно",
        45 | 48 => "туман",
        51 | 53 | 55 => "морось",
        56 | 57 => "ледяная морось",
        61 | 63 | 65 => "дождь",
        66 | 67 => "ледяной дождь",
        71 | 73 | 75 => "снег",
        77 => "снежная крупа",
        80..=82 => "ливень",
        85 | 86 => "снежный ливень",
        95 => "гроза",
        96 | 99 => "гроза с градом",
        _ => "непонятная погода",
    }
}

/// Факт-строки для live-блока: заголовок с источником и временем снимка,
/// «сейчас» + «сегодня/завтра» (спека: честность про актуальность в ответах).
fn render_facts(point: &GeoPoint, fc: &Value, tz: &str) -> Vec<(String, String, String)> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(cur) = fc.get("current") {
        let t = f64(cur, "temperature_2m");
        let feels = f64(cur, "apparent_temperature");
        let wind = f64(cur, "wind_speed_10m");
        let precip = f64(cur, "precipitation").unwrap_or(0.0);
        let code = f64(cur, "weather_code").unwrap_or(-1.0) as u64;
        let mut s = match t {
            Some(t) => format!("Сейчас: {}°C", fmt_temp(t)),
            None => "Сейчас: температура недоступна".to_string(),
        };
        if let Some(f) = feels {
            s.push_str(&format!(" (ощущается {})", fmt_temp(f)));
        }
        s.push_str(&format!(", {}", wmo_text(code)));
        if let Some(w) = wind {
            s.push_str(&format!(", ветер {:.0} км/ч", w));
        }
        if precip > 0.0 {
            s.push_str(&format!(", осадки {precip:.1} мм"));
        }
        lines.push(s);
        if let Some(time) = cur.get("time").and_then(Value::as_str) {
            lines.push(format!("(время снимка {time}, {tz})"));
        }
    }
    if let Some(d) = fc.get("daily") {
        let days = ["Сегодня", "Завтра"];
        let times = d.get("time").and_then(Value::as_array);
        for (i, day) in days.iter().enumerate().take(2) {
            let get = |key: &str| -> Option<f64> {
                d.get(key).and_then(Value::as_array).and_then(|a| a.get(i)).and_then(Value::as_f64)
            };
            let (Some(min), Some(max)) = (get("temperature_2m_min"), get("temperature_2m_max")) else {
                continue;
            };
            let date = times
                .and_then(|a| a.get(i))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut s = format!(
                "{}, {}: от {} до {}°C",
                day,
                date,
                fmt_temp(min),
                fmt_temp(max)
            );
            if let Some(p) = get("precipitation_probability_max") {
                s.push_str(&format!(", вероятность осадков {:.0}%", p));
            }
            lines.push(s);
        }
    }
    let where_ = if point.country.is_empty() || point.country == "Россия" {
        point.name.clone()
    } else {
        format!("{}, {}", point.name, point.country)
    };
    let title = format!("Погода: {where_} — по данным Open-Meteo");
    vec![(title, lines.join("\n"), "https://open-meteo.com/".into())]
}

// ============================ юниты (без сети) ============================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gorod_iz_typichnyh_replik() {
        assert_eq!(extract_city("сыч какая погода в сочи").as_deref(), Some("сочи"));
        assert_eq!(extract_city("погода в санкт-петербурге сейчас").as_deref(), Some("санкт-петербурге"));
        assert_eq!(extract_city("сыч, погода в нижнем новгороде?").as_deref(), Some("нижнем новгороде"));
        assert_eq!(extract_city("какая погода").as_deref(), None);
        assert_eq!(extract_city("погода").as_deref(), None);
        assert_eq!(extract_city("скинь погоду на завтра").as_deref(), None);
        assert_eq!(extract_city("температура в Москве").as_deref(), Some("москве"));
    }

    /// Реальные дампы геокодера от 22.12.2026 — двойники обязаны ломаться
    /// об эвристику, а не о пользователя.
    const SOCHI: &str = r#"[{"name":"Сочи","country":"Россия","population":327608,"latitude":43.59699,"longitude":39.72477},
      {"name":"Сочимилько","country":"Мексика","population":442178,"latitude":19.25465,"longitude":-99.10356},
      {"name":"Сочино","country":"Россия","latitude":55.04028,"longitude":68.05194}]"#;
    const ROSTOV: &str = r#"[{"name":"Ростов","country":"Украина","latitude":51.95915,"longitude":33.74392},
      {"name":"Ростов-на-Дону","country":"Россия","population":1130305,"latitude":47.21997,"longitude":39.70769},
      {"name":"Ростово","country":"Россия","latitude":56.38333,"longitude":33.3}]"#;
    const PARIS: &str = r#"[{"name":"Париж","country":"Россия","latitude":55.0,"longitude":35.0},
      {"name":"Париж","country":"Франция","population":2100000,"latitude":48.85,"longitude":2.35}]"#;

    fn dump(s: &str) -> Vec<Value> {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn dvoyniki_gorodov() {
        let sochi = pick_geopoint(&dump(SOCHI), "сочи").expect("сочи");
        assert_eq!((sochi.name.as_str(), sochi.country.as_str()), ("Сочи", "Россия"));
        let rostov = pick_geopoint(&dump(ROSTOV), "ростов").expect("ростов");
        assert_eq!(rostov.name, "Ростов-на-Дону");
        let paris = pick_geopoint(&dump(PARIS), "париж").expect("париж");
        assert_eq!(paris.country, "Франция", "миллионник бьёт деревню с тем же именем");
        assert!(pick_geopoint(&[], " nowhere").is_none());
    }

    #[test]
    fn wmo_kody() {
        assert_eq!(wmo_text(0), "ясно");
        assert_eq!(wmo_text(71), "снег");
        assert_eq!(wmo_text(96), "гроза с градом");
        assert_eq!(wmo_text(404), "непонятная погода");
    }

    /// Фикстура — живой дамп forecast'а (обрезан до разобранных полей).
    const FC: &str = r#"{
      "current": {"time":"2026-12-22T18:15","interval":900,"temperature_2m":2.8,
        "apparent_temperature":0.2,"precipitation":0.0,"weather_code":3,"wind_speed_10m":5.9},
      "daily": {"time":["2026-12-22","2026-12-23"],
        "temperature_2m_max":[2.9,2.3],"temperature_2m_min":[0.8,0.6],
        "precipitation_probability_max":[65,23]}
    }"#;

    #[test]
    fn fakta_renderuyutsya_polno() {
        let v: Value = serde_json::from_str(FC).unwrap();
        let point = GeoPoint {
            name: "Москва".into(),
            country: "Россия".into(),
            lat: 55.75,
            lon: 37.61,
        };
        let t = render_facts(&point, &v, "Europe/Moscow");
        assert_eq!(t.len(), 1);
        let (title, snippet, url) = &t[0];
        assert!(title.contains("Погода: Москва") && title.contains("Open-Meteo"), "{title}");
        assert!(snippet.contains("+2.8°C"), "{snippet}");
        assert!(snippet.contains("ощущается +0.2"), "{snippet}");
        assert!(snippet.contains("пасмурно"), "{snippet}");
        assert!(snippet.contains("Сегодня, 2026-12-22: от +0.8 до +2.9°C"), "{snippet}");
        assert!(snippet.contains("Завтра, 2026-12-23"), "{snippet}");
        assert!(snippet.contains("вероятность осадков 65%"), "{snippet}");
        assert_eq!(url, "https://open-meteo.com/");
    }

    #[test]
    fn negativ_i_null_dannyh_ne_panikuut() {
        let v: Value = serde_json::from_str(r#"{"current":{},"daily":{}}"#).unwrap();
        let point = GeoPoint { name: "Х".into(), country: "Страна".into(), lat: 0.0, lon: 0.0 };
        let t = render_facts(&point, &v, "UTC");
        // Пустые current/daily — честная строка «недоступно», паники нет.
        assert!(t[0].1.contains("температура недоступна"), "{}", t[0].1);
        assert!(t[0].0.contains("Х, Страна"));
    }

    #[test]
    fn detect_poznaet_weather_inentity() {
        let w = Weather;
        assert!(w.detect("сыч какая погода"));
        assert!(w.detect("погодка будет?"));
        assert!(w.detect("температура завтра"));
        assert!(!w.detect("курс доллара"));
        assert!(!w.detect("напомни позвонить"));
    }
}

// ============================ живые доказательства (--ignored) ============================

#[cfg(test)]
mod live {
    use super::*;
    use crate::store::Store;

    async fn ctx_store(tag: &str) -> (crate::config::Config, Store, std::path::PathBuf) {
        let cfg = crate::config::Config::from_env().expect(".env должен быть загружен");
        // Тег обязателен: параллельные live-тесты не должны толкаться в одной БД.
        let dir = std::env::temp_dir().join(format!("sych-test-{}-{}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("sych.db"), cfg.tz).await.unwrap();
        (cfg, store, dir)
    }

    /// Геокодер: Москва + «Ростов» (двойник: обязан выбраться Ростов-на-Дону).
    #[tokio::test]
    #[ignore = "живая сеть; cargo test --lib sources::weather::live -- --ignored --nocapture"]
    async fn live_geocode_dvoynik_rostov() {
        let (cfg, store, dir) = ctx_store("liveweather-geo").await;
        let http = reqwest::Client::new();
        let cx = LookupCtx { http: &http, store: &store, cfg: &cfg, lower: "погода в ростове" };
        let rostov = geocode(&cx, "ростов").await.unwrap().expect("ростов найден");
        println!("--- геокодер «ростов» → {} ({}) {:.2},{:.2}", rostov.name, rostov.country, rostov.lat, rostov.lon);
        assert!(rostov.name.contains("Ростов"), "{}", rostov.name);
        assert_eq!(rostov.country, "Россия", "двойник обязан разрешиться в крупный город РФ");
        let sochi = geocode(&cx, "сочи").await.unwrap().expect("сочи найден");
        println!("--- геокодер «сочи» → {} ({})", sochi.name, sochi.country);
        store.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Прогноз Сочи: live-факты с числами.
    #[tokio::test]
    #[ignore = "живая сеть"]
    async fn live_forecast_sochi() {
        let (cfg, store, dir) = ctx_store("liveweather-fc").await;
        let http = reqwest::Client::new();
        let cx = LookupCtx { http: &http, store: &store, cfg: &cfg, lower: "сыч какая погода в сочи" };
        let facts = Weather.lookup(cx).await.expect("Сочи обязан дать факты");
        let (title, snippet, url) = &facts.triples[0];
        println!("--- ЗАПРОС «сыч какая погода в сочи»\n--- {title}\n{snippet}\n(источник: {url})");
        assert!(snippet.contains("Сейчас:"), "{snippet}");
        store.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }
}
