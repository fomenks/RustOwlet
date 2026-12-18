//! Отчёт «сыч стата» — §8.3: счётчики `llm_calls` за сегодня по ролям.
//! Формат близок к сычовскому (`ai.js:81-87`), но по ролям вместо ключей:
//! ключ обычно один, а вот роль — полезная размерность.

use crate::store::DayStats;

/// Рендер для чата. Пустой день — честная заглушка, а не пустое сообщение.
/// Шаблон строки/итогов — `config/texts.toml` (секция `[chat]`, §3.30).
pub fn render(stats: &DayStats, c: &crate::texts::Chat) -> String {
    use crate::texts::render;
    if stats.calls == 0 {
        return c.stats_empty.clone();
    }
    let mut out = c.stats_header.clone();
    for r in &stats.by_role {
        let fails = if r.fail > 0 {
            render(&c.stats_fail, &[("n", &r.fail.to_string())])
        } else {
            String::new()
        };
        let tokens = if r.tokens > 0 {
            render(&c.stats_tokens, &[("n", &r.tokens.to_string())])
        } else {
            String::new()
        };
        out.push_str(&render(
            &c.stats_row,
            &[
                ("role", &r.role),
                ("ok", &r.ok.to_string()),
                ("fails", &fails),
                ("tokens", &tokens),
                ("ms", &r.avg_latency_ms.unwrap_or(0).to_string()),
            ],
        ));
    }
    out.push_str(&render(
        &c.stats_total,
        &[
            ("calls", &stats.calls.to_string()),
            ("failed", &stats.failed.to_string()),
            ("tokens", &stats.tokens.to_string()),
            ("ms", &stats.avg_latency_ms.unwrap_or(0).to_string()),
        ],
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{DayStats, RoleStats};

    /// Шаблонная секция `[chat]` из боевого texts.toml.
    fn chat() -> crate::texts::Chat {
        crate::texts::load(std::path::Path::new("config/texts.toml")).expect("texts").chat
    }

    #[test]
    fn renders_roles_and_totals() {
        let s = DayStats {
            day: 20261218,
            by_role: vec![
                RoleStats { role: "answer".into(), ok: 3, fail: 1, tokens: 4123, avg_latency_ms: Some(900) },
                RoleStats { role: "should_answer".into(), ok: 5, fail: 0, tokens: 15, avg_latency_ms: Some(120) },
            ],
            calls: 9,
            failed: 1,
            tokens: 4138,
            avg_latency_ms: Some(450),
        };
        let t = render(&s, &chat());
        assert!(t.contains("answer"));
        assert!(t.contains("🟢3 🔴1"));
        assert!(t.contains("4123т"));
        assert!(t.contains("9 вызовов, 1 сбоев"));
        // Успешная роль без сбоев не печатает красный блок.
        assert!(t.contains("`should_answer` — 🟢5"));
    }

    #[test]
    fn empty_day_has_stub() {
        let s = DayStats {
            day: 20261218,
            by_role: vec![],
            calls: 0,
            failed: 0,
            tokens: 0,
            avg_latency_ms: None,
        };
        assert!(render(&s, &chat()).contains("отдыхал"));
    }
}
