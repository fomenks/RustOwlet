//! Библиотека sych-rs: модули бота. Бинарь (`src/main.rs`) — тонкий bootstrap;
//! вся логика доступна тестам через этот lib-крюк.

pub mod attach;
pub mod config;
pub mod dossier;
pub mod llm;
pub mod media;
pub mod net;
pub mod persona;
pub mod pipeline;
pub mod reader;
pub mod reminders;
pub mod search;
pub mod skills;
pub mod sources;
pub mod stats;
pub mod store;
pub mod texts;
pub mod tg;
pub mod triggers;
