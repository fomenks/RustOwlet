//! M5 lane «живые данные» (docs/06): точные числа за 1 сетевой вызов +
//! 1 LLM-реплику, без чтения страниц. Реестр «интент → обработчик» — вектор
//! [`LiveSource`]: детект дешёвый (regex по нижнему регистру), разбор — у
//! самого источника. Новый источник = новый модуль + строка в [`builtin`],
//! конвейер править не нужно.
//!
//! Почему enum-реестр через Box, а не if-цепочка: требование лида; плюс
//! порядок проверки = порядок в векторе (детерминированный приоритет), и
//! маршрутизация кроется юнитами без конвейера.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;

use crate::config::Config;
use crate::reader;
use crate::store::Store;

pub mod cbr;
pub mod weather;

/// Тройки (title, snippet, url) для live_block — тот же формат, что у поиска.
pub struct LiveFacts {
    pub triples: Vec<(String, String, String)>,
}

/// Причина, по которой источник не дал данных.
#[derive(Debug)]
pub enum LiveMiss {
    /// Не из чего собрать запрос (например, погода без города и без дефолта)
    /// — конвейер задаст вежливый встречный вопрос в характере.
    Ask,
    /// Источник промахнулся (не нашёл город/валюту) или упал — конвейер
    /// честно уходит в обычный поиск по вопросу.
    Miss(String),
}

pub type LookupFuture<'a> =
    Pin<Box<dyn Future<Output = Result<LiveFacts, LiveMiss>> + Send + 'a>>;

/// Контекст lookup'а: транспорт, кэш (геокодер) и конфиг (базы, город).
pub struct LookupCtx<'a> {
    pub http: &'a reqwest::Client,
    pub store: &'a Store,
    pub cfg: &'a Config,
    /// Текст реплики без триггера-обращения, нижний регистр.
    pub lower: &'a str,
}

/// Источник живых данных: детект интента + асинхронный разбор в числа.
/// Метод lookup — Box-будущее по образцу llm::AskFuture: trait-объекты в
/// реестре без нового крейта async-trait (таблица §2.2 закрыта).
pub trait LiveSource: Send + Sync {
    fn name(&self) -> &'static str;
    /// Дешёвый тест «это про меня?» по тексту нижнего регистра.
    fn detect(&self, lower: &str) -> bool;
    fn lookup<'a>(&'a self, cx: LookupCtx<'a>) -> LookupFuture<'a>;
}

/// Боевой реестр. Порядок — приоритет: погода раньше валют («погода в Ростове,
/// там доллар по 90?» — про погоду).
pub fn builtin() -> Vec<Arc<dyn LiveSource>> {
    vec![Arc::new(weather::Weather), Arc::new(cbr::Cbr)]
}

/// Реестр в арке — для поля Ctx (конвейер клонирует арку, а не пересобирает вектор).
pub fn builtin_arc() -> Arc<Vec<Arc<dyn LiveSource>>> {
    Arc::new(builtin())
}

/// Итог прохода по реестру.
pub enum LiveOutcome {
    Facts { source: &'static str, triples: Vec<(String, String, String)> },
    /// Стоит задать встречный вопрос (текст — texts.chat.live_ask_city).
    Ask,
    /// Ни один источник не взялся (или промахнулся) — дорожка обычная.
    Nothing,
}

/// Пройтись реестр: первый detектнувший источник получает выстрел. Его промах
/// НЕ передаёт управление следующему источнику: два «живых» интента в одной
/// реплике — редкость, а молчаливый подставной ответ хуже честного поиска.
pub async fn lookup_live(sources: &[Arc<dyn LiveSource>], cx: LookupCtx<'_>) -> LiveOutcome {
    for s in sources {
        if !s.detect(cx.lower) {
            continue;
        }
        tracing::debug!(source = s.name(), "живые данные: интент распознан");
        return match s.lookup(cx).await {
            Ok(f) => LiveOutcome::Facts { source: s.name(), triples: f.triples },
            Err(LiveMiss::Ask) => LiveOutcome::Ask,
            Err(LiveMiss::Miss(why)) => {
                tracing::info!(source = s.name(), "живые данные: мимо ({why}) — ухожу в поиск");
                LiveOutcome::Nothing
            }
        };
    }
    LiveOutcome::Nothing
}

/// GET JSON через общий SSRF-круг читалки (пинованный IPv4, ретрай не нужен —
/// у источника свой шанс, фолбэк — обычный поиск).
pub(crate) async fn get_json(url: &str, cfg: &Config) -> Result<Value, String> {
    let got = reader::fetch_body(
        url,
        &cfg.search_domains_allow,
        2_000_000,
        std::time::Duration::from_secs(cfg.read_timeout_s),
    )
    .await?;
    if !got.content_type.contains("json") {
        return Err(format!("не json ({})", got.content_type));
    }
    serde_json::from_slice(&got.body).map_err(|e| format!("битый json: {e}"))
}

/// Числа из JSON мягко: open-meteo сыплет null'ами, когда данных нет.
pub(crate) fn f64(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(Value::as_f64)
}

/// Температура со знаком и без хвостовых нулей: +2, −7.5, 0.
pub(crate) fn fmt_temp(t: f64) -> String {
    let rounded = (t * 10.0).round() / 10.0;
    let body = if rounded.abs().fract() < 0.05 {
        format!("{}", rounded.round() as i32)
    } else {
        format!("{rounded:.1}")
    };
    if rounded > 0.0 {
        format!("+{body}")
    } else {
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_temperatury_s_znakom_bez_nuley() {
        assert_eq!(fmt_temp(2.0), "+2");
        assert_eq!(fmt_temp(2.4), "+2.4");
        assert_eq!(fmt_temp(-7.46), "−7.5".replace('−', "-"));
        assert_eq!(fmt_temp(0.0), "0");
        assert_eq!(fmt_temp(-0.3), "-0.3");
    }

    /// Реестр на месте и в порядке приоритета.
    #[test]
    fn reestr_soderzhit_pogodu_i_cbr_v_poryadke() {
        let v = builtin();
        let names: Vec<&str> = v.iter().map(|s| s.name()).collect();
        assert_eq!(names, vec!["weather", "cbr"]);
    }
}
