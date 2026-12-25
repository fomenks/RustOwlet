# Протокол проверки внешних API

Дата: 2026-12-18. Проверялись сервисы, от которых зависит бот, чтобы снять риски до начала кодирования. Секреты брались из `.env` (значения нигде не фиксируются). Тестовые артефакты: `/tmp/opencode/probe/` (`red_circle.png` — PNG 64×64, красный круг; `probe.mp4` — 1 с ffmpeg `testsrc`, 128×96, сгенерирован read-only прогоном статичного ffmpeg).

## Итог (сводка)

| Проверка | Результат |
|---|---|
| LLM: список моделей | ✅ да |
| LLM: текстовый запрос | ✅ да |
| LLM: vision (image_url, data:base64) | ✅ да |
| LLM: streaming (SSE) | ✅ да |
| LLM: видео как `image_url` | ❌ нет (HTTP 400) |
| LLM: видео как `video_url` | ✅ да (с ограничениями) |
| Telegram getMe напрямую по DNS | ❌ нет (таймаут: DNS отдаёт только IPv6, маршрута нет) |
| Telegram getMe по IPv4 с фиксацией IP | ✅ да, токен валиден |

## 1. OpenAI-совместимый API (`OPENAI_BASE_URL`, провайдер LiteLLM)

### a) `GET {base}/models`
HTTP 200. Доступна одна модель: **`qwen3.8-flash-next`** — ровно та, что указана в `LLM_MODEL`.

### b) Текстовый запрос (`POST /chat/completions`)
Запрос «Скажи одно слово: тест». Ответ: `тест`.
Usage: `prompt_tokens=59, completion_tokens=32 (в т.ч. reasoning_tokens=27), total=91`.
⚠️ Модель **резонинговая**: значительная часть `max_tokens` уходит на внутренние размышления — для ответов нужно закладывать запас (см. е)).

### c) Vision: PNG как `image_url` (`data:image/png;base64,...`)
**Поддерживается.** На вопрос «что изображено» модель ответила:
> Красный круг на белом фоне.

В usage присутствует `multimodal_tokens.image=64` — изображения учитываются штатно.

### d) Streaming (`stream: true`)
**Поддерживается.** Ответ пришёл SSE-потоком: 21 чанк `data: {...}` c дельтами `choices[0].delta.content`, завершающий `data: [DONE]`. Текст собран из потока корректно.

### e) Видео
- **Как `image_url` (`data:video/mp4;base64,...`)**: ❌ не поддерживается.
  `HTTP 400: litellm.BadRequestError: OpenAIException - Failed to load image: cannot identify image file`.
- **Как `video_url` (`data:video/mp4;base64,...`)**: ✅ **поддерживается** (расширение LiteLLM, не стандарт OpenAI).
  При `max_tokens: 80` ответ пришёл пустым (`finish_reason=length`, все 80 токенов ушли в reasoning) — это не отказ API, а дефицит лимита.
  При `max_tokens: 1000` (`finish_reason=stop`) модель корректно описала содержимое ролика:
  > На видео — статичное изображение: круг с вертикальными цветными полосами (тестовая телекарта/калибровка цвета) на чёрном фоне, под ним — горизонтальная полоса из цветных квадратов. Кадры между собой почти не меняются, движения нет.

  Usage: `completion_tokens=273 (reasoning=208)`, `multimodal_tokens.video=40`.

## 2. Telegram Bot API (`getMe`)

- **Напрямую по DNS**: ❌ соединение с `api.telegram.org` заканчивается таймаутом.
  Причина: DNS отдаёт для домена **только AAAA-запись** (`2001:67c:4e8:f004::9`), а IPv6-маршрута наружу на хосте нет. При этом TCP 443 на IPv4-адреса Telegram (`149.154.167.220` и др.) открыт.
- **С фиксацией IPv4** (`curl --resolve api.telegram.org:443:149.154.167.220`): ✅ HTTP-ответ получен, `ok: true`.
  - username, имя и id бота: не фиксируются (токен — в `.env`, личность бота — приватная информация)
  - `supports_inline_queries: false`

## Следствия для кода (Rust)

1. **LLM**: обычный OpenAI-совместимый клиент (chat/completions) подходит; поддерживает `image_url` (data-URL) для фото и стриминг SSE. Для видео — нестандартный тип контента `video_url` (LiteLLM); закладывать его опционально/осторожно.
2. **`max_tokens`**: модель резонинговая — ставить не меньше ~500–1000 на ответ, иначе `content` будет пустым при `finish_reason=length`. Проверять `finish_reason` в обработчике.
3. **Telegram**: из-за IPv6-only DNS в HTTP-клиенте (reqwest/teloxide) нужно **пинить IPv4** для `api.telegram.org` (`ClientBuilder::resolve` с адресом DC, напр. `149.154.167.220:443`), либо использовать прокси/резолвер. Иначе запросы к Bot API будут висеть.
4. Токен бота в `.env` валиден, бот активен.
