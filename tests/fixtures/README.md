# Фикстуры тестов медиа

Бинарные образцы для unit/live-тестов (`src/media.rs`, `tests/integration.rs`,
`tests/live_media.rs`). Лежат в репозитории специально: `/tmp` перезагрузка
стирает, а приёмка обязана воспроизводиться с чистого клона. Размер каждой —
килобайты, в git попадает как есть.

Форматы подобраны ровно под магик-байты детектора `attach::sniff_magic`:
PNG, MP4 (ftyp), MP3 (ID3), Ogg/Opus, PDF — то есть покрывают всю пятёрку
исходящих видов (фото/видео/аудио/голосовой/документ).

## Как перегенерировать

Медиа — тем же ffmpeg-бинарником, что и в Cat-O-Gen (read-only прогон, без
установки в систему), PDF — минимальные валидные байты с честным xref:

```sh
FF=/path/to/Cat-O-Gen/.venv/lib/python3.12/site-packages/imageio_ffmpeg/binaries/ffmpeg-linux-x86_64-v9.0.2

# фото: красный круг 64×64 на белом (тот же сюжет, что в протоколе §1)
"$FF" -f lavfi -i color=white:s=64x64 \
  -vf "geq=r=255:g='if(lte(hypot(X-32\,Y-32),24),0,255)':b='if(lte(hypot(X-32\,Y-32),24),0,255)':a=255" \
  -frames:v 1 red_circle.png

# видео: 1 с цветового тест-паттерна (vision-ветка узнаёт «телевизор»)
"$FF" -f lavfi -i testsrc=s=128x96:d=1 -c:v libx264 -pix_fmt yuv420p -t 1 probe.mp4

# аудио: 440 Гц, 1 с (mp3 — лимиты аудио-ветки не проверяются, важен магик)
"$FF" -f lavfi -i sine=frequency=440:duration=1 -c:a libmp3lame -b:a 48k tone.mp3

# голосовой: тот же тон в Ogg/Opus — единственном формате SendVoice
"$FF" -f lavfi -i sine=frequency=440:duration=1 -c:a libopus -b:a 24k voice.ogg
```

`tiny.pdf` — минимальный одностраничник (593 байта, корректный xref);
генерируется крохотным python-скриптом или вручную — важен `%PDF-`-магик и
то, что файл открывается просмотрщиком.
