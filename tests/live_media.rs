//! Живая приёмка контракта ATTACH (M6, `--ignored`): реальная отправка
//! фото/видео/аудио/голосового/документа в ЛС админа — теми же путями кода,
//! что идёт боевой ответ (`TgSenderImpl::send_media` + `send_media_retry`,
//! InputFile из памяти). Паттерн окружения — real_llm_ctx из src/media.rs:
//! секреты из `.env`, ничего не шьётся.
//!
//! Прогон:
//! ```text
//! set -a; . ./.env; set +a
//! cargo test --test live_media -- --ignored --nocapture
//! ```
//! id доставленных сообщений — в info-логе «медиа … доставлено …, message_id=…»
//! и в println-сводке; их вносят в протокол приёмки.

use std::sync::Arc;

use teloxide::Bot;

use sych_rs::config::Config;
use sych_rs::tg::{MediaKind, OutMedia, OutMsg, TgSender, TgSenderImpl, send_media_retry};

/// Фикстуры репо (tests/fixtures/) — те же файлы, что юзают unit/live-тесты
/// vision; /tmp не участвует, клон репозитория самодостаточен.
fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/").to_string() + name)
        .unwrap_or_else(|e| panic!("фикстура tests/fixtures/{name} обязана лежать в репо: {e}"))
}

fn admin_ctx() -> (Arc<TgSenderImpl>, i64) {
    let cfg = Config::from_env().expect(".env должен быть загружен: set -a; . ./.env; set +a");
    let admin = cfg
        .admin_user_id
        .expect("ADMIN_USER_ID из .env обязателен для live-приёмки медиа");
    // Тот же контур, что у боевого старта: IPv4-пин api.telegram.org (net.rs),
    // без него Telegram недостижим (протокол §2).
    let pins = sych_rs::net::parse_pins(&cfg.ip_pins).expect("разобрать SYCH_IP_PINS");
    let http = sych_rs::net::build_client(&pins).expect("построить HTTP-клиент");
    let tg = Arc::new(TgSenderImpl { bot: Bot::with_client(cfg.telegram_token.clone(), http) });
    (tg, admin)
}

/// Вся пятёрка видов одним прогоном: id в ЛС админа идут подряд, протокол
/// читается глазами. Сбой любого файла — красный тест с контекстом (файл, вид).
#[tokio::test]
#[ignore = "реальная отправка в ЛС админа; прогонять вручную флагом --ignored"]
async fn live_admin_dm_receives_all_media_kinds() {
    // Логи теста — в stdout: по «message_id=…» из info-строк пишется протокол.
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let (tg, admin) = admin_ctx();

    // Метка партии уходит текстом: её id возвращает send() и он точная граница
    // прогона в переписке (все медиа — реплаи на неё).
    let marker = tg
        .clone()
        .send(OutMsg {
            chat_id: admin,
            thread: None,
            reply_to: None,
            text: "🧪 live-приёмка ATTACH: ниже пять файлов — фото, видео, аудио, голос, документ".into(),
            markdown: false,
        })
        .await
        .expect("метка партии обязана уйти")
        .expect("Bot API возвращает id доставленного сообщения");
    println!("метка партии: message_id={marker}");

    let cases: [(&str, MediaKind, &str); 5] = [
        ("red_circle.png", MediaKind::Photo, "🧪 ATTACH-приёмка: фото"),
        ("probe.mp4", MediaKind::Video, "🧪 ATTACH-приёмка: видео"),
        ("tone.mp3", MediaKind::Audio, "🧪 ATTACH-приёмка: аудио"),
        ("voice.ogg", MediaKind::Voice, "🧪 ATTACH-приёмка: голосовое"),
        ("tiny.pdf", MediaKind::Document, "🧪 ATTACH-приёмка: документ"),
    ];
    let mut delivered = Vec::new();
    // Боевой тракт доставки — через трейт-объект, как в конвейере.
    let sender: Arc<dyn TgSender> = tg.clone();
    for (file, kind, caption) in cases {
        let bytes = fixture(file);
        let m = OutMedia {
            chat_id: admin,
            thread: None,
            reply_to: Some(marker),
            bytes,
            kind,
            caption: Some(caption.to_string()),
            name: Some(file.to_string()),
        };
        // Ровно боевой путь доставки: аудио/видео со страховкой «документом».
        send_media_retry(&sender, m)
            .await
            .unwrap_or_else(|e| panic!("{file} ({kind:?}) не доставлено: {e:#}"));
        delivered.push(file);
        println!("{file} ({kind:?}) → доставлено, id в info-логе выше");
    }
    println!("итоги: доставлены {delivered:?}");
}
