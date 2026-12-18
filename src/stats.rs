//! Отчёт «сыч стата» — §8.3: счётчики `llm_calls` за сегодня по ролям.
//! Формат близок к сычовскому (`ai.js:81-87`), но по ролям вместо ключей:
//! ключ обычно один, а вот роль — полезная размерность.

use crate::store::DayStats;

/// Рендер для чата. Пустой день — честная заглушка, а не пустое сообщение.
pub fn render(stats: &DayStats) -> String {
    if stats.calls == 0 {
        return "_За сегодня ещё ни одного вызова — я отдыхал._".to_string();
    }
    let mut out = String::from("📊 **Вызовы LLM за сегодня:**\n");
    for r in &stats.by_role {
        let fails = if r.fail > 0 {
            format!(" 🔴{}", r.fail)
        } else {
            String::new()
        };
        let tokens = if r.tokens > 0 {
            format!(" • {}т", r.tokens)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "• `{}` — 🟢{}{}{}⏱{}мс\n",
            r.role,
            r.ok,
            fails,
            tokens,
            r.avg_latency_ms.unwrap_or(0),
        ));
    }
    out.push_str(&format!(
        "\n**Итого:** {} вызовов, {} сбоев, {} токенов, в среднем {}мс",
        stats.calls,
        stats.failed,
        stats.tokens,
        stats.avg_latency_ms.unwrap_or(0),
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{DayStats, RoleStats};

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
        let t = render(&s);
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
        assert!(render(&s).contains("отдыхал"));
    }
}
