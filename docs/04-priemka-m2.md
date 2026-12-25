# Приёмка M2: поиск, досье, медиа — чек-лист живой проверки

Бот: боевой инстанс (токен — в `.env`, личность бота не фиксируется). База: `data/sych.db` (SQL — через `sqlite3 data/sych.db`).
Лог живого инстанса: `/tmp/opencode/m1-accept/bot.log`.
Пункты, требующие человека, помечены 👤 — их не проверить автоматически
(никто, кроме вас, не пишет боту в чат).

Перед проверкой: убедитесь, что бот собран из HEAD и работает:

```bash
cd ~/sych-rs && git log --oneline -1
tail -5 /tmp/opencode/m1-accept/bot.log
```

## 1. Поиск (§7, приёмка §12.M2.1)

- [ ] 👤 В чат: **«сыч нагугли курс доллара»** → ответ по свежим данным
  (ЦБ/курсы) и в конце строка `Нашел тут: [заголовок](ссылка) • …`. Ссылки —
  кликабельные, их ≤3.
- [ ] Кэш: сразу повторить тот же запрос — в ответе та же фактура, в логе за
  новый запрос сети нет:

  ```bash
  grep -a "свежий кэш" /tmp/opencode/m1-accept/bot.log | tail -3
  sqlite3 data/sych.db "SELECT substr(query,1,40), source, datetime(created_at,'unixepoch','localtime') FROM search_cache ORDER BY created_at DESC LIMIT 5;"
  ```

- [ ] Фолбэк Wikipedia: перезапустить бота с битым DDG (для проверки, потом
  вернуть как было):

  ```bash
  # остановить живой инстанс:
  kill -TERM $(cat /tmp/opencode/m1-accept/bot.pid); sleep 2
  # поднять с перебитым DDG:
  set -a; . ./.env; set +a
  SYCH_SEARCH_DDG_BASE=http://127.0.0.1:9/html nohup ./target/debug/sych-rs >> /tmp/opencode/m1-accept/bot.log 2>&1 &
  echo $! > /tmp/opencode/m1-accept/bot.pid
  ```

  👤 Спросить «сыч нагугли совы» — в логе `DDG не дал выдачу ... пробую
  Википедию`, ответ — по Википедии, либо честный «не гуглится» в характере.
  После проверки — вернуть нормальный инстанс (раздел «Финал» ниже).

## 2. Досье-батч «Архивариус» (§8.1, приёмка §12.M2.2)

- [ ] 👤 В тестовом топике — 20 сообщений от **двух** разных участников
  (с именами/фактами: «меня зовут Лёха», «я дизайнер»). Например по 10 реплик
  каждому; `pending` считается по всем принятым сообщениям чата.
- [ ] Через ≤1 мин (тик воркера) проверить запись:

  ```bash
  sqlite3 data/sych.db "SELECT user_id, real_name, substr(facts,1,60), attitude, relationship, updated_by FROM profiles ORDER BY chat_id, user_id;"
  sqlite3 data/sych.db "SELECT * FROM dossier_state;"
  grep -a "Архивариус" /tmp/opencode/m1-accept/bot.log | tail -3
  ```

  Ожидание: профили обоих участников, `real_name` из сообщений,
  `updated_by='batch'`, `pending` обнулён, `last_processed_id` двигнулся.

- [ ] 👤 «сыч кто я?» (от участника с профилем) — характеристика по досье,
  не «я тебя не знаю». «сыч расскажи про @юзернейм» — то же по другому
  участнику.

## 3. Рефлекс репутации (§8.2, приёмка §12.M2.3)

- [ ] 👤 Написать боту что-то язвительно-оскорбительное → `relationship`
  падает; следом вежливое «спасибо, ты прав» → растёт. Дельта за ответ — не
  больше ±20 (кламп в коде, видно по логу):

  ```bash
  grep -a "рефлекс" /tmp/opencode/m1-accept/bot.log | tail -6
  sqlite3 data/sych.db "SELECT user_id, relationship, updated_by FROM profiles;"
  ```

## 4. Медиа (фото/видео, приёмка §12.M2.4)

- [ ] 👤 Отправить фото `red_circle.png` (красный круг) с подписью «сыч, что
  тут?» → описание в характере (референс — автотест: «Красный круг на белом
  фоне»).
- [ ] 👤 Отправить видео `probe.mp4` (цветовой тест-паттерн) → описание;
  в `llm_calls` для ответа ставка 1500 токенов и effort low:

  ```bash
  sqlite3 data/sych.db "SELECT role, ok, finish_reason, completion_tokens, prompt_tokens FROM llm_calls ORDER BY id DESC LIMIT 8;"
  ```

- [ ] Файл >20 МБ или чужой формат (.exe-документ) → честный persona-отказ
  («🐢/🗿»), не молчание и не краш.
- [ ] `finish_reason='length'` не остаётся без повтора: пустой content при
  length ретраится с ×2 токенов — видно `grep -a "max_tokens ×2" bot.log`
  (появляется только при реальном срабатывании).

## 5. Несгораемая сумма фактов (приёмка §12.M2.5)

- [ ] Дождаться второго батча (ещё 20 сообщений) и сравнить `facts` до/после:

  ```bash
  sqlite3 data/sych.db "SELECT facts FROM profiles WHERE user_id=<id>;"   # до
  # ...20 сообщений позже...
  sqlite3 data/sych.db "SELECT facts FROM profiles WHERE user_id=<id>;"   # после
  ```

  Ожидание: старые факты остались (дописаны новые), а не перезаписаны.
- [ ] Рестарт бота посреди всего этого — курсы/досье/кэш целы (всё в SQLite):
  `sqlite3 data/sych.db "SELECT * FROM dossier_state;"` после SIGTERM/start.

## Экспорт/импорт на новой схеме

- [ ] `./target/sych-rs export --out /tmp/m2-check.json` (бот остановлен) —
  в дампе `profiles`, `dossier_state`, `search_cache` с данными; покрыто
  автотестом `export_import_round_trip_with_dossier_and_cache`.

## Финал: вернуть рабочий инстанс

```bash
cd ~/sych-rs
kill -TERM $(cat /tmp/opencode/m1-accept/bot.pid) 2>/dev/null; sleep 2
set -a; . ./.env; set +a
nohup ./target/debug/sych-rs >> /tmp/opencode/m1-accept/bot.log 2>&1 &
echo $! > /tmp/opencode/m1-accept/bot.pid
sleep 3 && tail -3 /tmp/opencode/m1-accept/bot.log   # «готов пояснять за жизнь»
```

## Что уже доказано автотестами (человека не требует)

`cargo test` — 89 зелёных, из них M2: разбор DDG-разметки и uddg-редиректов,
цепочка на HTTP-заглушке (битый DDG → Wikipedia; кэш без сети; stale-if-error),
dossier-контуры на временной БД (батч 2×10, курсор, clamp ±10/±20, несгораемая
сумма, updated_by), медиа-матрица (лимиты/MIME/base64-векторы), round-trip
дампа с новыми таблицами. Живые вызовы DDG/Wikipedia/vision — под
`--ignored` (их вывод в отчёте M2).
