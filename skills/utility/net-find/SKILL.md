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

«найди/покажи/скинь/пришли картинку|фото|файл|pdf …» — блок ниже
вытащит из сообщения суть запроса (сырой текст лежит в SYCH_QUERY), по нему
пройдёт цепочку безключевых источников (knob SYCH_FIND_SOURCES: DDG,
Openverse, Bing, Викисклад) — каждый со своим парсером выдач, старт цепочки
ротационный, чтобы не долбить один IP подряд. Первый успешный источник
качает находку.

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
# Цепочка безключевых источников (замер 23.12.2026): список из knob'а
# SYCH_FIND_SOURCES — разделители пробелы/запятые, неизвестные имена тихо
# мимо, дубли гасим; Викисклад — финальный гарант: дописываем в конец,
# даже если его вычеркнули из списка.
list=()
for s in $(printf '%s' "${SYCH_FIND_SOURCES:-ddg openverse bing commons}" | tr ',;' '  '); do
  case "$s" in
    ddg|openverse|bing|commons)
      case " ${list[*]} " in *" $s "*) ;; *) list+=("$s");; esac
      ;;
  esac
done
case " ${list[*]} " in *" commons "*) ;; *) list+=(commons);; esac
n=${#list[@]}
# Раскачка старта (ротация, чтоб соседние прогоны не долбили один IP подряд):
# счётчик-файл в песочнице вывода, старт = счётчик mod N, инкремент на каждый
# прогон; счётчик вместо shuf — детерминирован для тестов. Шуршит тихо:
# нет файла/прав — стартуем с первого источника.
rot="${SYCH_OUT_DIR:-}/rot"
c=""
[ -r "$rot" ] && c=$(tr -cd '0-9' < "$rot" 2>/dev/null)
c="${c:0:12}"; [ -n "$c" ] || c=0
start=$(( 10#$c % n ))
( printf '%s\n' $(( 10#$c + 1 )) > "$rot" ) 2>/dev/null
# SYCH_FIND_STUB — только тесты: непустой URL перетягивает все базы цепочки
# на локальную заглушку; в бою пусто. Таймауты жёсткие: поиск 4 с, Викисклад
# 6 с, скачка 8 с — мёртвый источник отваливается быстро, а вся цепочка
# влезает в SYCH_SKILL_EXEC_TIMEOUT=25 (docs/06).
stub="${SYCH_FIND_STUB:-}"; stub="${stub%/}"
ua='Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0'
i=0
while [ "$i" -lt "$n" ]; do
  case "${list[$(( (start + i) % n ))]}" in
    ddg)
      # DDG-картинки: vqd-токен со страницы + i.js; антибот 202/403 — осечка.
      label="DDG"
      b="${stub:-$SYCH_DDG_BASE}"
      urls=""
      if [ -n "$b" ]; then
        vqd=$(curl -4 -fs -G --max-time 4 "$b/" --data-urlencode "q=$q" 2>/dev/null \
              | grep -o 'vqd="[^"]*"' | head -n1 | cut -d'"' -f2)
        if [ -n "$vqd" ]; then
          urls=$(curl -4 -fs -G --max-time 4 "$b/i.js" --data-urlencode o=json \
                --data-urlencode "vqd=$vqd" --data-urlencode "q=$q" 2>/dev/null \
                | grep -o '"image":[[:space:]]*"http[^"]*"' | head -n3 | cut -d'"' -f4)
        fi
      fi
      ;;
    openverse)
      # Открытый каталог картинок: анонимный чистый JSON 200, прямой файл в
      # поле results[].url («thumbnail» парсер не зовёт — узор «url»:».
      label="Openverse"
      b="${stub:+$stub/ov/v1}"; [ -n "$b" ] || b="https://api.openverse.org/v1"
      urls=$(curl -4 -fs -G --max-time 4 "$b/images/?page_size=5" --data-urlencode "q=$q" 2>/dev/null \
             | grep -o '"url":[[:space:]]*"http[^"]*"' | head -n3 | cut -d'"' -f4)
      ;;
    bing)
      # Скрейп HTML-выдачи с браузерным UA: прямые ссылки записаны
      # JSON-сущностями murl&quot;:&quot;URL&quot;; сначала разворачиваем
      # сущности sed'ом, потом grep по murl": — decoy-поля не трогаем.
      label="Bing"
      b="${stub:+$stub/bing}"; [ -n "$b" ] || b="https://www.bing.com"
      urls=$(curl -4 -fs -G --max-time 4 -A "$ua" "$b/images/search" --data-urlencode form=HDRSC2 \
             --data-urlencode "q=$q" 2>/dev/null \
             | sed -e 's/&quot;/"/g' -e 's/&amp;/\&/g' \
             | grep -o 'murl":[[:space:]]*"http[^"]*"' | head -n3 | cut -d'"' -f3)
      ;;
    commons)
      label="Викисклад"
      b="${stub:+$stub/w/api.php}"; [ -n "$b" ] || b="${SYCH_FIND_BASE:-https://commons.wikimedia.org/w/api.php}"
      urls=$(curl -4 -fs -G --max-time 6 "$b" \
             --data-urlencode action=query --data-urlencode generator=search \
             --data-urlencode gsrnamespace=6 --data-urlencode prop=imageinfo \
             --data-urlencode 'iiprop=url|mime|size' --data-urlencode format=json \
             --data-urlencode "gsrsearch=$q" 2>/dev/null \
             | grep -o '"url":[[:space:]]*"http[^"]*"' | head -n3 | cut -d'"' -f4)
      ;;
  esac
  i=$(( i + 1 ))
  if [ -n "$urls" ]; then
    # На источнике пробуем до трёх прямых URL: первый дохлый/не картинка —
    # следующий, и только потом — следующий источник.
    mapfile -t cand <<< "$urls"
    for url in "${cand[@]}"; do
      [ -n "$url" ] || continue
      name=${url##*/}; name=${name%%\?*}
      name=$(printf '%s' "$name" | tr -cd 'A-Za-z0-9._-' | cut -c1-80)
      case "$name" in ''|.*|*.) name="nahodka";; esac
      out="$SYCH_OUT_DIR/$name"
      if ! curl -4 -fLs --proto-redir =https --max-time 8 --max-filesize 52428800 -o "$out" "$url"; then
        rm -f "$out"
        continue
      fi
      # Находка — только картинка (магик png/jpeg/gif/webp): html-заглушки
      # и мусор Attach-досмотру не предлагаются, уступают место следующему URL.
      case "$(head -c 12 "$out" | od -An -tx1 2>/dev/null | tr -d ' \n')" in
        89504e47*|ffd8ff*|47494638*|52494646*57454250)
          echo "взял с $label по запросу «$q»: $name [[ATTACH:$out]]"
          exit 0
          ;;
      esac
      rm -f "$out"
    done
  fi
done
echo "ничего не нашлось по запросу «$q»"
exit 0
```
