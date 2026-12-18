//! Досье-контуры (архитектура §8): батч «Архивариус» (каждые 20 сообщений чата,
//! курсор в `dossier_state`) и рефлекс после каждого ответа (`role='reflex'`).
//!
//! Веха M2. В M1: счётчик `pending` уже копится в store (ingest), чтение профиля
//! в промпте даёт пустой personalInfo — диалог корректно работает без досье.

// TODO(M2): dossier-worker (semaphore 2), json::<ArchiveOut>(analyzeBatch A.4),
// транзакция «UPSERT профилей + движение курсора», clamp-правила уже в store
// (ProfilePatch::clamp), чтение «--- ДОСЬЕ ---» (ai.js:227-235) в pipeline.
