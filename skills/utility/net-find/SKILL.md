---
name: net-find
description: Найдёт картинку/файл в интернете и приложит к ответу.
trigger: \b(найди|покажи|скинь|пришли)\b[\s\S]{0,40}\b(картинк|фото|фотк|изображен|документ|файл|pdf|пдф)
owner: all
enabled: true
category: utility
exec: true
---
# Найди в интернете

«найди/покажи/скинь/пришли картинку|фото|файл|pdf|документ …» — блок ниже
вытащит из сообщения суть запроса (сырой текст лежит в SYCH_QUERY), по нему
первым делом DuckDuckGo-картинки (SYCH_DDG_BASE), не вышло — каталог
Викисклада (SYCH_FIND_BASE), и скачает первую находку.

Как отвечать:
- Строка «взял с … по запросу …» в выводе команд: файл приложится к твоему
  ответу САМ (контракт ATTACH, досмотр на стороне бота). Реплика — короткая,
  в характере («держи», «на, любуйся»). НЕ пересказывай путь, имя файла и
  URL — их не просили.
- «ничего не нашлось» — скажи честно, что не нашлось, и попроси уточнить
  (другие слова, поточнее предмет). Не выдумывай результат, не вставляй в
  ответ чужие ссылки и не прикидывайся, будто файл нашёлся: он либо
  приложится, либо его нет.
- Команда упала или вывод пустой — тот же порядок: честный отказ и просьба
  переформулировать, без «гугли сам».

Пример: «сыч найди картинку кота» → «держи кота» и приложенный файл.

```bash
q=$(printf '%s' "${SYCH_QUERY:-}" | tr -s '[:space:]' ' ' \
  | sed -E -e 's/[^[:space:]]*(картинк|изображен|фотограф|фотк|фото|скриншот|документ|файл|pdf|пдф)[^[:space:]]*//Ig' \
           -e 's/[^[:space:]]*(найди|покажи|скинь|пришли)[^[:space:]]*//Ig' \
           -e 's/[^[:space:]]*(интернете|инете|гугле)[^[:space:]]*//Ig' \
           -e 's/(^|[[:space:]])(сыч|sych|в|про|об|о|мне)($|[[:space:]])/ /gI' \
           -e 's/(^|[[:space:]])(сыч|sych|в|про|об|о|мне)($|[[:space:]])/ /gI' \
           -e 's/[[:space:]]{2,}/ /g' -e 's/^ //' -e 's/ $//')
if [ -z "$q" ]; then echo "ничего не нашлось: из сообщения не осталось слов для поиска"; exit 0; fi
url=""
if [ -n "${SYCH_DDG_BASE:-}" ]; then
  vqd=$(curl -4 -fs -G --max-time 5 "$SYCH_DDG_BASE/" --data-urlencode "q=$q" 2>/dev/null \
        | grep -o 'vqd="[^"]*"' | head -n1 | cut -d'"' -f2)
  if [ -n "$vqd" ]; then
    url=$(curl -4 -fs -G --max-time 5 "$SYCH_DDG_BASE/i.js" --data-urlencode "o=json" \
          --data-urlencode "vqd=$vqd" --data-urlencode "q=$q" 2>/dev/null \
          | grep -o '"image":[[:space:]]*"http[^"]*"' | head -n1 | cut -d'"' -f4)
  fi
fi
src="DDG"
if [ -z "$url" ]; then
  src="Викисклад"
  url=$(curl -4 -fs -G --max-time 8 "${SYCH_FIND_BASE:-https://commons.wikimedia.org/w/api.php}" \
        --data-urlencode action=query --data-urlencode generator=search \
        --data-urlencode gsrnamespace=6 --data-urlencode prop=imageinfo \
        --data-urlencode 'iiprop=url|mime|size' --data-urlencode format=json \
        --data-urlencode "gsrsearch=$q" 2>/dev/null \
        | grep -o '"url":[[:space:]]*"http[^"]*"' | head -n1 | cut -d'"' -f4)
fi
if [ -z "$url" ]; then echo "ничего не нашлось по запросу «$q»"; exit 0; fi
name=${url##*/}; name=${name%%\?*}
name=$(printf '%s' "$name" | tr -cd 'A-Za-z0-9._-' | cut -c1-80)
case "$name" in ''|.*|*.) name="nahodka";; esac
out="$SYCH_OUT_DIR/$name"
if ! curl -4 -fLs --proto-redir =https --max-time 10 --max-filesize 52428800 -o "$out" "$url"; then
  rm -f "$out"
  echo "ничего не нашлось: файл с $src не скачался (запрос «$q»)"
  exit 0
fi
echo "взял с $src по запросу «$q»: $name [[ATTACH:$out]]"
```
