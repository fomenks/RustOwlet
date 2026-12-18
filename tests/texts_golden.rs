//! Golden: побайтовая идентичность переноса текстов из кода в config/texts.toml.
//!
//! Литералы GOLDEN выпилены из ДРЕВНИХ констант/шаблонов кода (дамп до миграции,
//! фиксированные параметры); GOLDEN_HASH — FNV-1a-64 от этих эталонов («хэш
//! эталона до переноса»; после переноса сверяется с рендером). Каждый рендер
//! повторяет композицию вызывающего кода с тем же фиксированным вводом.
//!
//! Если после правки texts.toml этот тест краснеет по литералу, но сам рендер с
//! ним совпал — значит, кто-то подправил сам тест; сравнивай с git-версией.

use sych_rs::texts::{self, Texts};

const TIME: &str = "пятница, 18.12.2026 11:30";

fn hits() -> Vec<(String, String, String)> {
    [
        ("Заголовок раз", "Сниппет раз", "https://a.ru/x"),
        ("Заголовок два", "Сниппет два", "https://b.ru/y"),
        ("Заголовок раз", "Дубль", "https://a.ru/x"),
        ("Заголовок три", "Сниппет три", "https://c.ru/z"),
        ("Заголовок четыре", "Сниппет четыре", "https://d.ru/w"),
    ]
    .iter()
    .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()))
    .collect()
}

/// Композиции, повторяющие конвейер, — с тем же фиксированным вводом, что и дамп.
fn renders(t: &Texts) -> Vec<(&'static str, String)> {
    let mut v: Vec<(&'static str, String)> = Vec::new();
    let mut add = |name: &'static str, s: &str| v.push((name, s.to_string()));
    let p = &t.prompt;
    let c = &t.chat;
    let k = &t.skills;

    add("system", &p.system);
    let main = |spont: bool| {
        let mode = if spont { &p.mode_spont } else { &p.mode_answer };
        texts::render(
            &p.main_chat,
            &[
                ("time", TIME),
                ("mode", mode),
                ("sender", "Васян"),
                ("message", "сыч курс доллара"),
                (
                    "reply_context",
                    &texts::render(&p.reply_context, &[("text", "было")]),
                ),
                ("history", "Васян: сыч курс доллара"),
                ("search_block", "=== РЕЗУЛЬТАТЫ ПОИСКА ===\nблок"),
                ("skills_block", "\n=== НАВЫКИ ===\nблок"),
                (
                    "personal_info",
                    "\n--- ДОСЬЕ ---\nФакты: любит Rust\nСТАТУС: БРАТАН (90/100).\n-----",
                ),
            ],
        )
    };
    add("main_chat_answer", &main(false));
    add("main_chat_spont", &main(true));
    add(
        "should_answer",
        &texts::render(
            &p.should_answer,
            &[("messages_block", "Васян: привет\nТаня: как дела")],
        ),
    );
    add(
        "search_gate",
        &texts::render(&p.search_gate, &[("user_message", "сыч, курс доллара какой")]),
    );
    let hs = hits();
    let mut sb = p.search_header.clone();
    for (i, (title, snippet, url)) in hs.iter().enumerate() {
        sb.push_str(&texts::render(
            &p.search_row,
            &[
                ("n", &(i + 1).to_string()),
                ("title", title),
                ("snippet", snippet),
                ("url", url),
            ],
        ));
    }
    sb.push_str(&p.search_footer);
    add("search_block", &sb);
    // links_line: дедуп по url, cap 3, join « • », префикс.
    let mut seen: Vec<&str> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    for (title, _, url) in &hs {
        if seen.contains(&url.as_str()) {
            continue;
        }
        seen.push(url);
        links.push(texts::render(&p.link_tpl, &[("title", title), ("url", url)]));
        if links.len() == 3 {
            break;
        }
    }
    add(
        "links_line",
        &format!("{}{}", p.links_prefix, links.join(&p.links_sep)),
    );
    let dossier = |facts: &str, r: i64| {
        let relation = if r <= 20 {
            texts::render(&p.status_enemy, &[("r", &r.to_string())])
        } else if r <= 40 {
            texts::render(&p.status_cold, &[("r", &r.to_string())])
        } else if r >= 80 {
            texts::render(&p.status_bro, &[("r", &r.to_string())])
        } else {
            String::new()
        };
        texts::render(
            &p.dossier_tpl,
            &[
                ("facts", if facts.trim().is_empty() { &p.dossier_no_facts } else { facts.trim() }),
                ("relation", &relation),
            ],
        )
    };
    add("dossier_enemy", &dossier("Любит Rust.", 12));
    add("dossier_cold", &dossier("   ", 35));
    add("dossier_bro", &dossier("Свой человек", 90));
    add("dossier_mid", &dossier("Ничего", 55));
    add(
        "reflex",
        &texts::render(
            &p.reflex,
            &[
                ("relationship", "57"),
                ("facts", "Любит Rust, город ЕКБ"),
                ("last_messages", "Васян: спасибо за помощь"),
            ],
        ),
    );
    add(
        "archive",
        &texts::render(
            &p.archive,
            &[("known_info", "ID:11 -> Лёха, факты, отнош"), ("chat_log", "3: Лёха: привет")],
        ),
    );
    add(
        "profile_description",
        &texts::render(
            &p.profile_description,
            &[("name", "Васян"), ("data_json", "{\"facts\":\"х\"}"), ("relationship", "88")],
        ),
    );
    add(
        "reaction",
        &texts::render(
            &p.reaction,
            &[("context", "Васян: ок\nТаня: супер"), ("allowed_emojis", "👍 🔥 😂")],
        ),
    );
    add(
        "flavor",
        &texts::render(&p.flavor, &[("task", "подбросить монетку"), ("result", "ОРЁЛ")]),
    );
    let reminder = |now: &str, tz: &str, user: &str, ctx: &str| {
        let ctxv = if ctx.trim().is_empty() { &p.no_context } else { ctx };
        texts::render(
            &p.parse_reminder,
            &[("now", now), ("tz", tz), ("ctx", ctxv), ("user_text", user)],
        )
    };
    add(
        "parse_reminder",
        &reminder(TIME, "Europe/Moscow", "напомни завтра в 11", "Созвон завтра"),
    );
    add("parse_reminder_noctx", &reminder("время", "UTC", "напомни", "   "));

    let pers = [
        ("excuse_safety", &t.persona.excuse_safety),
        ("excuse_overload", &t.persona.excuse_overload),
        ("excuse_quota", &t.persona.excuse_quota),
        ("excuse_large", &t.persona.excuse_large),
        ("excuse_default", &t.persona.excuse_default),
        ("voice_stub", &t.persona.voice_stub),
        ("media_stub", &t.persona.media_stub),
    ];
    for (name, arr) in pers {
        for (i, s) in arr.iter().enumerate() {
            // имена вида «excuse_safety_0» — константы, скопируем в leak-строку.
            let key: &'static str = Box::leak(format!("{name}_{i}").into_boxed_str());
            add(key, s);
        }
    }

    add(
        "help_text",
        &texts::render(&c.help_guide, &[("ver", env!("CARGO_PKG_VERSION"))]),
    );

    // --- skills: блоки с фиксированным fixture-содержимым (как в дампе) ---
    add("skills_header", &k.block_header);
    add("author_spec", &k.author_spec);
    let author_tail = |meta: &str, names: &[&str], request: &str| {
        let mut s = k.author_spec.clone();
        if !meta.is_empty() {
            s.push_str(&texts::render(&k.author_meta, &[("body", meta)]));
        }
        let names_line =
            if names.is_empty() { k.author_no_names.as_str() } else { &names.join(", ") };
        s.push_str(&texts::render(&k.author_names, &[("names", names_line), ("request", request)]));
        s
    };
    add(
        "author_prompt_full",
        &author_tail("УЧИ ТАК-ТО", &["ravens", "poet"], "сделай навык про ворон"),
    );
    add("author_prompt_bare", &author_tail("", &[], "простой запрос"));
    let index = |admin: bool| {
        let mut s = format!("\n{}", k.block_header);
        s.push_str(&k.index_header);
        s.push_str("ravens — считать ворон\n");
        if admin {
            s.push_str("secret — для своих\n");
        }
        s
    };
    add("index_only", &index(false));
    add("index_admin", &index(true));
    let ravens_body = "Отвечай числом ворон на заборе.";
    let refs = texts::render(&k.refs_header, &[("name", "extra.md")]);
    add(
        "match_plain",
        &format!(
            "\n{}▼ ravens — считать ворон\n{ravens_body}\n\n{refs}\nПлюс: помнить про грачей.\n",
            k.block_header
        ),
    );
    let echo_body = "Доклад по выводу.\n```bash\necho golden-маркер\n```";
    let exec_sec = {
        let mut s = k.exec_header.clone();
        s.push_str(&texts::render(&k.exec_bash, &[("cmd", "echo golden-маркер")]));
        s.push_str(&texts::render(&k.exec_exit, &[("code", "0")]));
        s.push_str("golden-маркер\n");
        s
    };
    add(
        "match_exec",
        &format!("\n{}▼ echo — тест bash\n{echo_body}\n{exec_sec}", k.block_header),
    );
    add(
        "match_exec_off",
        &format!("\n{}▼ echo — тест bash\n{echo_body}\n", k.block_header),
    );
    let admin_line = format!("• ✓ adm — для своих{}\n", k.tree_admin_mark);
    let tree = format!(
        "{}{}{}{}",
        texts::render(&k.tree_header, &[("count", "3")]),
        "• ✗ off — спит\n",
        "• ✓ birds/ravens — считать ворон\n",
        admin_line,
    );
    add("tree_full", &tree);
    add("tree_empty", &k.tree_empty);
    add("denied", &k.denied);
    add(
        "created_card",
        &texts::render(
            &k.created_card,
            &[("name", "ravens"), ("description", "считать ворон"), ("path", "birds/ravens")],
        ),
    );
    add("deleted_card", &texts::render(&k.deleted_card, &[("name", "ravens")]));
    add("failed_line", &texts::render(&k.failed_line, &[("reason", "проверочная причина")]));

    // --- stats ---
    add("stats_empty", &c.stats_empty);
    let mut st = c.stats_header.clone();
    st.push_str(&texts::render(
        &c.stats_row,
        &[
            ("role", "answer"),
            ("ok", "3"),
            ("fails", &texts::render(&c.stats_fail, &[("n", "1")])),
            ("tokens", &texts::render(&c.stats_tokens, &[("n", "4123")])),
            ("ms", "900"),
        ],
    ));
    st.push_str(&texts::render(
        &c.stats_row,
        &[("role", "should_answer"), ("ok", "5"), ("fails", ""), ("tokens", ""), ("ms", "0")],
    ));
    st.push_str(&texts::render(
        &c.stats_total,
        &[("calls", "9"), ("failed", "1"), ("tokens", "4138"), ("ms", "450")],
    ));
    add("stats_full", &st);

    // --- security ---
    add("dm_refusal", &c.dm_refusal);
    add("hatiko", &c.goodbye_admin_left);
    // Goodbyes выбираются случайно — дампом зафиксирована одна фраза; сверяем,
    // что она в массиве, а полный массив побайтово зафиксирован в тесте ниже.
    add("goodbye_0", &c.goodbyes[4]);
    let sender = || texts::render(&c.dm_sender, &[("username", "vasya"), ("name", "Васян")]);
    // Фикстуры точно как в дампе: ЛС 42 («Васян»), ЛС 4242 («Таня», написал),
    // -3001 (в группу добавили бота 777 == bot_user_id), -3002 (участник 999).
    let alert = |title: &str, chat_id: &str, tail: String| {
        let head = texts::render(&c.alert_new, &[("title", title), ("chat_id", chat_id)]);
        format!("{head}{tail}")
    };
    // Отворот в ЛС стучится админу ОТДЕЛЬНЫМ сообщением (без шляпки алерта).
    add(
        "dm_report",
        &texts::render(
            &c.dm_report,
            &[
                ("sender", &sender()),
                ("content", &texts::render(&c.dm_text, &[("text", "сыч, а кто ты")])),
            ],
        ),
    );
    add(
        "dm_report_empty",
        &texts::render(&c.dm_report, &[("sender", &sender()), ("content", &c.dm_file)]),
    );
    add("dm_turnaway", &c.dm_refusal);
    add(
        "alert_wrote",
        &alert(
            "Таня",
            "4242",
            texts::render(&c.alert_wrote, &[("who", &sender()), ("text", "привет, это ты?")]),
        ),
    );
    // В дампе событие «добавили» ушло в ветку «Активация» (в fixture id бота не
    // совпал) — воспроизводим ровно то, что было: хвост активации с пустым текстом.
    add(
        "alert_added",
        &alert(
            "Проект",
            "-3001",
            texts::render(&c.alert_activated, &[("who", &sender()), ("text", "")]),
        ),
    );
    add(
        "alert_activated",
        &alert(
            "Проект",
            "-3002",
            texts::render(
                &c.alert_activated,
                &[("who", &sender()), ("text", "первое сообщение")],
            ),
        ),
    );
    v
}

fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

#[test]
fn texts_render_byte_identical_to_pre_migration_golden() {
    let t = texts::load(std::path::Path::new("config/texts.toml")).expect("texts.toml читается");
    let got = renders(&t);
    // Persona-массивы код выбирает случайно — порядок в дампе есть порядок
    // выборки, а не массива; их сверяем как МНОЖЕСТВА фраз (содержимое побайтово).
    let groups: [(&str, &[String]); 7] = [
        ("excuse_safety", &t.persona.excuse_safety),
        ("excuse_overload", &t.persona.excuse_overload),
        ("excuse_quota", &t.persona.excuse_quota),
        ("excuse_large", &t.persona.excuse_large),
        ("excuse_default", &t.persona.excuse_default),
        ("voice_stub", &t.persona.voice_stub),
        ("media_stub", &t.persona.media_stub),
    ];
    let mut missing = 0usize;
    for (name, want) in GOLDEN {
        if groups.iter().any(|(g, _)| name.starts_with(&format!("{g}_"))) {
            continue;
        }
        match got.iter().find(|(n, _)| n == name) {
            Some((_, have)) => {
                assert_eq!(have, want, "golden «{name}» разошёлся с эталоном побайтово");
                let hash = GOLDEN_HASH.iter().find(|(n, _)| n == name).map(|(_, h)| *h);
                if let Some(h) = hash {
                    assert_eq!(fnv1a64(have), h, "хэш эталона до/после «{name}»");
                }
            }
            None => {
                missing += 1;
                eprintln!("golden «{name}» не покрыт рендером");
            }
        }
    }
    assert_eq!(missing, 0, "все эталоны обязаны быть покрыты");
    for (group, arr) in groups {
        let mut want: Vec<&str> =
            GOLDEN.iter().filter(|(n, _)| n.starts_with(&format!("{group}_"))).map(|(_, v)| *v).collect();
        want.sort_unstable();
        let mut have: Vec<&str> = arr.iter().map(String::as_str).collect();
        have.sort_unstable();
        assert_eq!(have, want, "набор фраз «{group}» разошёлся с эталоном");
    }
}

include!("common/golden_items.rs");
