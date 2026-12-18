//! Извлечение JSON из ответов модели — усиленный порт паттерна Сыча
//! (`ai.js:332-372`): снять ```` ``` ````-обёртки, срез от первого `{` до последнего `}`.

/// Возвращает подстроку «самый внешний JSON-объект» или None, если фигурных скобок нет.
/// Работает и с ```json-фенсами, и с «вот ответ: {...} вот и всё» вокруг.
pub fn extract_json(text: &str) -> Option<&str> {
    // Фенс иногда прилетает без закрывающих/backtick-ов — режем обе границы мягко.
    let mut cleaned = text.trim();
    if let Some(rest) = cleaned.strip_prefix("```") {
        cleaned = rest;
        // необязательная языковая метка json/JSON на той же строке
        if let Some(nl) = cleaned.find('\n') {
            let head = cleaned[..nl].trim();
            if head.eq_ignore_ascii_case("json") {
                cleaned = &cleaned[nl + 1..];
            }
        }
    }
    if let Some(stripped) = cleaned.trim_end().strip_suffix("```") {
        cleaned = stripped;
    }
    let start = cleaned.find('{')?;
    let end = cleaned.rfind('}')?;
    if end < start {
        return None;
    }
    Some(&cleaned[start..=end])
}

#[cfg(test)]
mod tests {
    use super::extract_json;
    use serde_json::Value;

    #[test]
    fn plain_object() {
        assert_eq!(extract_json(r#"{"a":1}"#), Some(r#"{"a":1}"#));
    }

    #[test]
    fn fenced_with_lang() {
        let t = "```json\n{\"relationship\": 42, \"facts\": \"нет\"}\n```";
        let got = extract_json(t).unwrap();
        let v: Value = serde_json::from_str(got).unwrap();
        assert_eq!(v["relationship"], 42);
    }

    #[test]
    fn prose_around_object() {
        let t = "Держи ответ: {\"targetTime\":\"2026-12-19T11:00:00\"} — как-то так.";
        let v: Value = serde_json::from_str(extract_json(t).unwrap()).unwrap();
        assert_eq!(v["targetTime"], "2026-12-19T11:00:00");
    }

    #[test]
    fn nested_and_multiple_objects_take_widest_slice() {
        // Как в ai.js: от первой { до последней } (модель иногда плюёт два объекта —
        // парсер вызывающего решит, валидно ли).
        let t = "nope {\"a\": {\"b\": 1}} done";
        assert_eq!(extract_json(t), Some("{\"a\": {\"b\": 1}}"));
    }

    #[test]
    fn garbage_is_none() {
        assert_eq!(extract_json("никакого json"), None);
        assert_eq!(extract_json("} только закрыть {"), None);
        assert_eq!(extract_json(""), None);
    }

    #[test]
    fn unclosed_fence_still_parses() {
        let t = "```json\n{\"ok\": true}\n";
        assert_eq!(extract_json(t), Some("{\"ok\": true}"));
    }
}
