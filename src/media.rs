//! Медиа-конвейер (архитектура §5.2, §3.3 карты): getFile→bytes, лимит 20 МБ,
//! MIME-allowlist, SSRF-политика для картинок-по-URL, image→data-URL,
//! video→нестандартный video_url LiteLLM.
//!
//! Веха M2. В M1 модуль — заглушка: медиа-сообщения пишутся в `messages`
//! (media_kind фиксируется) и участвуют в истории как подпись, но в LLM
//! content-партами не уходят. Голосовые при этом получают persona-заглушку
//! (ветка в pipeline, §1).

// TODO(M2): download(bot, file_id) c проверкой file_size; base64 data-URL;
// allowlist доменов SYCH_SEARCH_DOMAINS_ALLOW + отказ приватных диапазонов.
