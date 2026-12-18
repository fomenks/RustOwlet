//! Единый HTTP-клиент со столом IPv4-пинов (архитектура §2.4, протокол §2).
//!
//! DNS `api.telegram.org` отдаёт только AAAA, IPv6-маршрута на хосте нет — любой
//! запрос без пина висит до таймаута. Поэтому весь исходящий HTTP идёт через
//! `build_client`: `ClientBuilder::resolve` фиксирует IPv4 для нужных хостов.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, bail};

/// Разбирает строку формата `host=ip[,ip][;host=ip…]` (значение SYCH_IP_PINS).
/// Из нескольких адресов хоста берётся первый — resolve всё равно перезаписывается.
/// Пустые сегменты молча пропускаются, битый IP — ошибка (fail-fast на старте).
pub fn parse_pins(raw: &str) -> anyhow::Result<Vec<(String, IpAddr)>> {
    let mut out = Vec::new();
    for seg in raw.split(';') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let (host, ips) = seg
            .split_once('=')
            .with_context(|| format!("SYCH_IP_PINS: сегмент «{seg}» без «=» (ждём host=ip)"))?;
        let host = host.trim();
        let first_ip = ips
            .split(',')
            .map(str::trim)
            .find(|s| !s.is_empty())
            .with_context(|| format!("SYCH_IP_PINS: для «{host}» не указан ни один IP"))?;
        let ip: IpAddr = first_ip
            .parse()
            .with_context(|| format!("SYCH_IP_PINS: «{first_ip}» для {host} — не IP-адрес"))?;
        if host.is_empty() {
            bail!("SYCH_IP_PINS: пустое имя хоста в «{seg}»");
        }
        out.push((host.to_string(), ip));
    }
    Ok(out)
}

/// Собирает reqwest::Client:connect timeout 10 с (общая политика §6.1),
/// pin на 443-й порт для каждого хоста из таблицы. Общего total-timeout нет —
/// он выставляется на запрос (answer 120 с, гейты 45 с).
pub fn build_client(pins: &[(String, IpAddr)]) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .tcp_nodelay(true);
    for (host, ip) in pins {
        let addr = SocketAddr::new(*ip, 443);
        builder = builder.resolve(host, addr);
        tracing::info!("пин {host}:443 → {ip}");
    }
    builder.build().context("не удалось собрать reqwest::Client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_table() {
        let pins = parse_pins(
            "api.telegram.org=149.154.167.220;ru.wikipedia.org=185.15.59.224",
        )
        .unwrap();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].0, "api.telegram.org");
        assert_eq!(pins[0].1.to_string(), "149.154.167.220");
    }

    #[test]
    fn skips_empty_segments_and_takes_first_ip() {
        let pins = parse_pins(";; a.ru=1.2.3.4,5.6.7.8 ;b.ru=9.9.9.9;;").unwrap();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].1.to_string(), "1.2.3.4");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_pins("a.ru=не-ип").is_err());
        assert!(parse_pins("без-равно").is_err());
        assert!(parse_pins("=1.2.3.4").is_err());
    }

    #[test]
    fn default_pins_parse() {
        assert!(parse_pins(crate::config::DEFAULT_IP_PINS).is_ok());
    }
}
