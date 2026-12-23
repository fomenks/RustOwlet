//! Подсистема «Навыки» (skills): самообучаемые возможности Сыча.
//!
//! Спецификация (зафиксирована лидом): отдельный каталог (knob `SYCH_SKILLS_PATH`),
//! навык = директория `<категория>/…/<name>/SKILL.md` (плоский frontmatter +
//! markdown-тело) плюс плоские дополнения `refs/*.md`. Дерево — глубина ≤4 уровня
//! ниже каталога, dot-файлы скрыты, каталог `meta/` — инфраструктура (не навык).
//!
//! Механика: скан → hot-reload по fingerprint дерева (пути+размеры+mtime) →
//! триггеры (fancy-regex, case-insensitive, компилируются при скане) → инъекция
//! блока «=== НАВЫКИ ===» в пользовательский промпт. Бюджеты: инъекция ≤3 навыка
//! и ≤12 KiB тела+refs (обрезка целыми навыками), индекс ≤40 строк по ≤120 байт.
//! Запись/удаление — строго внутри каталога; везде Result, паник в рантайме нет.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use crate::texts::{render, Skills, Texts};

use fancy_regex::Regex as FancyRegex;

use crate::attach;
use crate::config::Config;
use crate::llm::{roles, Llm};

// ---------- Бюджеты и константы спеки ----------

/// Максимум совпавших навыков в инъекции.
pub const MAX_INJECT_SKILLS: usize = 3;
/// Суммарный бюджет «тело+refs» всех инжектируемых навыков.
pub const MAX_INJECT_BYTES: usize = 12 * 1024;
/// Максимум строк индекса «name — description».
pub const MAX_INDEX_LINES: usize = 40;
/// Потолок длины одной строки индекса (обрезка с «…»).
pub const MAX_INDEX_LINE_BYTES: usize = 120;
/// Потолок размера записываемого SKILL.md.
pub const MAX_SKILL_FILE_BYTES: usize = 12 * 1024;
/// Глубина дерева: директория навыка не глубже 4 уровней ниже каталога.
pub const MAX_TREE_DEPTH: usize = 4;
/// Категория по умолчанию для созданных навыков.
pub const DEFAULT_CATEGORY: &str = "custom";

// --- Bash в навыках (exec-расширение, спека зафиксирована лидом) ---

/// Максимум исполняемых bash-блоков на навык; лишний не исполняется.
pub const MAX_EXEC_BLOCKS: usize = 2;
/// Минимальный PATH процесса команды (bot-env в команды не течёт).
pub const EXEC_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
/// Обрезка вывода команды: stdout 4 KiB, stderr 2 KiB.
pub const EXEC_STDOUT_CAP: usize = 4 * 1024;
pub const EXEC_STDERR_CAP: usize = 2 * 1024;

const SKILL_FILE: &str = "SKILL.md";
const REFS_DIR: &str = "refs";
/// Инфраструктурный каталог внутри skills-дерева: его скан не трогает
/// (meta/skill-author — автор-промпт, сам себе навык).
const META_DIR: &str = "meta";
const META_AUTHOR: &str = "meta/skill-author/SKILL.md";
/// Страховка от мусорных гир на диске: больше скан в память не тащит
/// (создание и так ограничено MAX_SKILL_FILE_BYTES).
const SCAN_READ_CAP: usize = 256 * 1024;

const KNOWN_KEYS: &[&str] = &["name", "description", "trigger", "owner", "enabled", "category", "exec"];

// ---------- Модель данных ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    All,
    Admin,
}

/// Один загруженный навык: метаданные + тело + refs (прочитаны при скане).
///
/// Контур безопасности bash-исполнения (exec-расширение, одобрено пользователем):
///  - исполняемый текст пишет ЧЕЛОВЕК правкой файла в каталоге — доступ к
///    shell на хосте и так уже есть у того, кто правит файлы, так что exec не
///    расширяет круг доверенных;
///  - модель команды не сочиняет: LLM-создание навыка с `exec: true` или
///    bash-fence блоком отвергается на валидации (см. create_skill);
///  - окружение процесса минимальное (PATH/HOME, env_clear), cwd — корень
///    каталога, stdout/stderr урезаны, есть таймаут и глобальный выключатель
///    SYCH_SKILL_EXEC;
///  - результат исполняется ПЕРЕД сборкой ответа и попадает в промпт как
///    данные («=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===»), модель им руководствуется,
///    но не цитирует команды пользователю (правило-строка в секции).
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Исходник триггера (для логов/отладки).
    pub trigger_src: Option<String>,
    /// Скомпилирован при скане с `(?i)`; битая регулярка — навык не грузится.
    pub re: Option<Arc<FancyRegex>>,
    pub owner: Owner,
    pub enabled: bool,
    /// exec: true — bash-fence блоки в теле являются командами (спека
    /// exec-расширения); по умолчанию false, fence тогда просто документация.
    pub exec: bool,
    /// Путь директории навыка относительно корня каталога, через '/'.
    pub rel_dir: String,
    pub body: String,
    /// Плоские refs/<имя>.md: (имя файла, содержимое).
    pub refs: Vec<(String, String)>,
}

impl Skill {
    /// Видимость для отправителя: owner:admin — только админу.
    fn visible_to(&self, is_admin: bool) -> bool {
        self.owner == Owner::All || is_admin
    }
}

/// Снимок каталога + fingerprint для hot-reload.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub skills: Vec<Skill>,
    fingerprint: String,
}

impl Snapshot {
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }
}

// ---------- Регулярки имён (константные, expect допустим) ----------

fn name_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"^[a-z0-9-]{2,40}$").expect("константная регулярка компилируется")
    })
}

/// Имя навыка и сегмент категории — один и тот же профиль `^[a-z0-9-]{2,40}$`.
fn is_ident(s: &str) -> bool {
    name_re().is_match(s).unwrap_or(false)
}

// ---------- Парсер SKILL.md (руками, без новых зависимостей) ----------

#[derive(Debug)]
pub struct Parsed {
    pub keys: BTreeMap<String, String>,
    pub body: String,
}

fn cut_quotes(v: &str) -> &str {
    v.trim_matches(&['"', '\''][..])
}

/// Разбор SKILL.md: `---`, плоские `key: value`, закрывающий `---`, тело.
/// Неизвестные ключи и строки без «:» — warn, не фатал.
pub fn parse_skill_md(raw: &str) -> Result<Parsed, String> {
    let raw = raw.trim_start_matches('\u{feff}');
    let mut it = raw.lines();
    if it.next().map(str::trim) != Some("---") {
        return Err("первая строка обязана быть ровно «---»".to_string());
    }
    let mut keys = BTreeMap::new();
    let mut body_lines: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in it {
        if closed {
            body_lines.push(line);
            continue;
        }
        let t = line.trim();
        if t == "---" {
            closed = true;
            continue;
        }
        if t.is_empty() {
            continue;
        }
        match t.split_once(':') {
            Some((k, v)) => {
                keys.insert(k.trim().to_lowercase(), cut_quotes(v.trim()).to_string());
            }
            None => tracing::warn!("SKILL.md: строка «{t}» проигнорирована (нет «key: value»)"),
        }
    }
    if !closed {
        return Err("frontmatter не закрыт «---»".to_string());
    }
    Ok(Parsed { keys, body: body_lines.join("\n").trim().to_string() })
}

/// Метамоданные parsed → валидный Skill (или причина отказа).
fn build_skill(parsed: &Parsed, rel_dir: &str) -> Result<Skill, String> {
    for k in parsed.keys.keys() {
        if !KNOWN_KEYS.contains(&k.as_str()) {
            tracing::warn!("SKILL.md: неизвестный ключ «{k}» проигнорирован");
        }
    }
    let name = parsed.keys.get("name").cloned().ok_or("нет обязательного ключа «name»")?;
    if !is_ident(&name) {
        return Err(format!("name «{name}» не под профилем ^[a-z0-9-]{{2,40}}$"));
    }
    let description = parsed.keys.get("description").map(String::as_str).unwrap_or("").trim().to_string();
    if description.is_empty() {
        return Err(format!("навык «{name}»: пустой «description»"));
    }
    let owner = match parsed.keys.get("owner").map(String::as_str) {
        None | Some("") | Some("all") => Owner::All,
        Some("admin") => Owner::Admin,
        Some(other) => {
            tracing::warn!("навык «{name}»: owner «{other}» неизвестен, беру all");
            Owner::All
        }
    };
    let enabled = match parsed.keys.get("enabled").map(String::as_str) {
        None | Some("") | Some("true") => true,
        Some("false") => false,
        Some(other) => {
            tracing::warn!("навык «{name}»: enabled «{other}» не true/false, беру true");
            true
        }
    };
    let exec = match parsed.keys.get("exec").map(String::as_str) {
        None | Some("") | Some("false") => false,
        Some("true") => true,
        Some(other) => {
            tracing::warn!("навык «{name}»: exec «{other}» не true/false, беру false");
            false
        }
    };
    let mut re = None;
    if let Some(src) = parsed.keys.get("trigger").filter(|t| !t.is_empty()) {
        re = Some(Arc::new(
            FancyRegex::new(&format!("(?i){src}"))
                .map_err(|e| format!("битая регулярка триггера «{src}»: {e}"))?,
        ));
    }
    Ok(Skill {
        name,
        description,
        trigger_src: if re.is_some() { parsed.keys.get("trigger").cloned() } else { None },
        re,
        owner,
        enabled,
        exec,
        rel_dir: rel_dir.to_string(),
        body: parsed.body.clone(),
        refs: Vec::new(),
    })
}

// ---------- Скан каталога ----------

fn read_capped(path: &Path) -> Result<String, String> {
    let mut bytes = std::fs::read(path).map_err(|e| format!("не читается: {e}"))?;
    if bytes.len() > SCAN_READ_CAP {
        tracing::warn!("{}: больше {} байт, обрезаю для скана", path.display(), SCAN_READ_CAP);
        let mut end = SCAN_READ_CAP;
        while end > 0 && bytes[end] & 0xC0 == 0x80 {
            // 0b10xxxxxx — продолжение UTF-8 символа, ищем начало
            end -= 1;
        }
        bytes.truncate(end);
    }
    String::from_utf8(bytes).map_err(|_| "файл не UTF-8".to_string())
}

/// Прочитать директорию навыка: SKILL.md + плоские refs/*.md.
fn load_skill(dir: &Path, rel_dir: &str) -> Result<Skill, String> {
    let mut skill = build_skill(&parse_skill_md(&read_capped(&dir.join(SKILL_FILE))?)?, rel_dir)?;
    let refs_dir = dir.join(REFS_DIR);
    if refs_dir.is_dir() {
        let mut refs = Vec::new();
        for entry in refs_dir.read_dir().map_err(|e| format!("refs не читается: {e}"))? {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !name.ends_with(".md") || !entry.path().is_file() {
                continue;
            }
            refs.push((name, read_capped(&entry.path())?));
        }
        refs.sort_by(|a, b| a.0.cmp(&b.0));
        skill.refs = refs;
    }
    Ok(skill)
}

/// Обход дерева: dot-файлы скрыты, meta не трогает, глубина ≤ MAX_TREE_DEPTH,
/// директория с SKILL.md — лист (внутрь навыка не ныряем).
fn walk_dirs(dir: &Path, rel: &str, depth: usize, out: &mut Vec<Skill>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        tracing::warn!("каталог навыков: «{}» не читается", dir.display());
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || (depth == 0 && name == META_DIR) || !entry.path().is_dir() {
            continue;
        }
        let rel2 = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        let child = entry.path();
        if depth < MAX_TREE_DEPTH && child.join(SKILL_FILE).is_file() {
            match load_skill(&child, &rel2) {
                Ok(s) => out.push(s),
                Err(e) => tracing::warn!("навык «{rel2}» не загружен: {e}"),
            }
        } else if depth + 1 < MAX_TREE_DEPTH {
            walk_dirs(&child, &rel2, depth + 1, out);
        } else {
            tracing::warn!("навык «{rel2}» глубже {MAX_TREE_DEPTH} уровней — пропущен");
        }
    }
}

/// Полный скан каталога. Нет каталога — пустой снимок + warn (не падать).
pub fn scan(root: &Path) -> Snapshot {
    let fingerprint = fingerprint_of(root);
    let mut skills = Vec::new();
    if !root.is_dir() {
        tracing::warn!("каталог навыков «{}» отсутствует — работаю без навыков", root.display());
    } else {
        if root.join(SKILL_FILE).is_file() {
            tracing::warn!("SKILL.md прямо в корне каталога игнорируется (нужна директория навыка)");
        }
        walk_dirs(root, "", 0, &mut skills);
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen: HashSet<String> = HashSet::new();
    skills.retain(|s| {
        if seen.contains(&s.name) {
            tracing::warn!("дубликат name «{}» — навык «{}» пропущен", s.name, s.rel_dir);
            return false;
        }
        seen.insert(s.name.clone());
        true
    });
    Snapshot { skills, fingerprint }
}

/// Fingerprint дерева: пути+размеры+mtime всех файлов (сортировка — чтобы
/// порядок readdir не врал). dot-файлы и symlink'и не участвуют — они невидимы.
fn fingerprint_of(root: &Path) -> String {
    let mut acc = Vec::new();
    collect_fp(root, "", &mut acc);
    acc.sort();
    acc.join("\n")
}

fn collect_fp(dir: &Path, rel: &str, acc: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let rel2 = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            acc.push(format!("D {rel2}"));
            collect_fp(&entry.path(), &rel2, acc);
        } else if let Ok(md) = entry.metadata() {
            let mt = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| format!("{}.{}", d.as_secs(), d.subsec_nanos()))
                .unwrap_or_else(|| "-".to_string());
            acc.push(format!("F {rel2} {} {mt}", md.len()));
        }
    }
}

// ---------- Кэш с hot-reload ----------

/// Кэш снимка каталога: перед каждой сборкой промпта сверяется fingerprint;
/// изменился — перескан. Мьютекс переоткрыт на poison — паник наружу нет.
#[derive(Default)]
pub struct SkillCache {
    cell: Mutex<Option<Arc<Snapshot>>>,
}

impl SkillCache {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Актуальный снимок: fingerprint не изменился — из кэша, иначе перескан.
    pub fn snapshot(&self, root: &Path) -> Arc<Snapshot> {
        let mut guard = self.cell.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(snap) = guard.as_ref()
            && snap.fingerprint == fingerprint_of(root)
        {
            return snap.clone();
        }
        let snap = Arc::new(scan(root));
        tracing::info!("навыки: снимок обновлён ({} шт.)", snap.skills.len());
        *guard = Some(snap.clone());
        snap
    }
}

/// Прогрев при старте: первый скан (warn про отсутствующий каталог — сразу) + кэш.
pub fn warm(root: &Path) -> Arc<SkillCache> {
    let cache = SkillCache::new();
    cache.snapshot(root);
    cache
}

// ---------- Матчинг и рендер блока ----------

/// Совпавшие навыки (≤3): enabled, видимы отправителю, триггер сел на текст.
/// Текст проверяется как есть — регулярки скомпилированы с `(?i)`.
pub fn matched<'a>(snap: &'a Snapshot, text: &str, is_admin: bool) -> Vec<&'a Skill> {
    snap.skills
        .iter()
        .filter(|s| s.enabled && s.visible_to(is_admin))
        .filter(|s| s.re.as_ref().is_some_and(|re| re.is_match(text).unwrap_or(false)))
        .take(MAX_INJECT_SKILLS)
        .collect()
}

/// Индекс «name — description»: ≤40 строк, каждая ≤120 байт с «…».
fn index_lines(list: &[&Skill], k: &Skills) -> String {
    let mut s = k.index_header.clone();
    for sk in list.iter().take(MAX_INDEX_LINES) {
        s.push_str(&fit_bytes(&format!("{} — {}", sk.name, sk.description), MAX_INDEX_LINE_BYTES));
        s.push('\n');
    }
    s
}

/// Обрезка по байтам с границей символа и «…» внутри лимита.
fn fit_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    if max <= 3 {
        return String::new();
    }
    let mut end = max - 3;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Сколько байт бюджет займёт тело+refs навыка (с заголовками refs).
fn skill_content_bytes(sk: &Skill, k: &Skills) -> usize {
    sk.body.len()
        + sk.refs
            .iter()
            .map(|(n, c)| c.len() + render(&k.refs_header, &[("name", n)]).len())
            .sum::<usize>()
}

fn push_full(out: &mut String, sk: &Skill, k: &Skills) {
    out.push_str(&format!("▼ {} — {}\n{}\n", sk.name, sk.description, sk.body));
    for (name, content) in &sk.refs {
        out.push_str(&format!("\n{}\n{content}\n", render(&k.refs_header, &[("name", name)])));
    }
}

// ---------- Bash-исполнение (exec-расширение) ----------

/// Результат одного исполненного bash-блока.
#[derive(Debug)]
struct ExecOut {
    /// Первая строка команды — она в лог и в промпт.
    first_line: String,
    stdout: String,
    stderr: String,
    exit: Option<i32>,
    timed_out: bool,
}

/// Медиа-улов с исполнения навыков (контракт ATTACH): допущенные файлы и
/// отклонённые маркеры — наружу через [`Injection`].
#[derive(Default)]
pub struct ExecAttach {
    pub media: Vec<attach::Attachment>,
    pub rejected: Vec<attach::Rejected>,
}

/// Результат сборки блока «=== НАВЫКИ ===»: текст в промпт + аттачи этого хода.
pub struct Injection {
    pub block: String,
    pub media: Vec<attach::Attachment>,
    pub rejected: Vec<attach::Rejected>,
}

/// Вытаскивает из тела bash-fence блоки по порядку, до MAX_EXEC_BLOCKS: лишний
/// не исполняется (warn). Fence других языков (sql, text…) — документация,
/// игнорируется: команды — только bash, и только у навыков с exec: true.
fn bash_blocks(body: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut cur: Option<Vec<&str>> = None;
    for line in body.lines() {
        match &mut cur {
            None => {
                if line.trim().starts_with("```bash") {
                    cur = Some(Vec::new());
                }
            }
            Some(acc) => {
                if line.trim() == "```" {
                    blocks.push(acc.join("\n").trim().to_string());
                    cur = None;
                } else {
                    acc.push(line);
                }
            }
        }
    }
    if blocks.len() > MAX_EXEC_BLOCKS {
        tracing::warn!("exec: bash-блоков больше {MAX_EXEC_BLOCKS} — лишние не исполняются");
        blocks.truncate(MAX_EXEC_BLOCKS);
    }
    blocks
}

/// Обрезка по байтам без многоточия (для вывода команд).
fn cut_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Исполнить bash-блоки навыка (только exec:true), по совпадению триггера —
/// там же, где рендерится блок «=== НАВЫКИ ===». `inbox` — путь свежего
/// входящего файла (SYCH_INBOX_FILE), если он есть у этого хода. `query` —
/// текст сообщения, по которому матчится навык: уходит в env как SYCH_QUERY.
async fn run_blocks(
    cfg: &Config,
    sk: &Skill,
    timeout_secs: u64,
    inbox: Option<&Path>,
    query: &str,
) -> Vec<ExecOut> {
    let mut out = Vec::new();
    for block in bash_blocks(&sk.body) {
        out.push(run_one(cfg, sk, &block, timeout_secs, inbox, query).await);
    }
    out
}

/// /bin/bash -c с kill_on_drop и таймаутом; cwd — корень каталога навыков,
/// env — только PATH/HOME (env_clear: секреты .env в команды не текут) плюс
/// песочница контракта ATTACH: SYCH_OUT_DIR (каталог вывода, создаётся) и
/// SYCH_INBOX_FILE (свежий входящий файл, если есть у хода). Для сетевых
/// навыков — SYCH_QUERY (сырой текст сообщения, без интерполяции), базы
/// поиска SYCH_DDG_BASE/SYCH_FIND_BASE и цепочка источников
/// SYCH_FIND_SOURCES/SYCH_FIND_STUB: навык читает их ногами, секреты
/// бота по-прежнему не видны.
async fn run_one(
    cfg: &Config,
    sk: &Skill,
    block: &str,
    timeout_secs: u64,
    inbox: Option<&Path>,
    query: &str,
) -> ExecOut {
    let first_line: String =
        block.lines().next().unwrap_or("").trim().chars().take(120).collect();
    let base = ExecOut {
        first_line: first_line.clone(),
        stdout: String::new(),
        stderr: String::new(),
        exit: None,
        timed_out: false,
    };
    let mut cmd = tokio::process::Command::new("/bin/bash");
    cmd.arg("-c")
        .arg(block)
        .current_dir(&cfg.skills_path)
        .env_clear()
        .env("PATH", EXEC_PATH)
        .env("HOME", std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
    // net-find и прочие сетевые навыки: запрос пользователя — сырой текст,
    // bash раскроет его только внутри кавычек (переменные в значении не
    // раскрываются — интерполяции нет); базы — из Config, не из боевого .env.
    cmd.env("SYCH_QUERY", query)
        .env("SYCH_DDG_BASE", &cfg.find_ddg_base)
        .env("SYCH_FIND_BASE", &cfg.find_base)
        .env("SYCH_FIND_SOURCES", &cfg.find_sources)
        .env("SYCH_FIND_STUB", &cfg.find_stub);
    // media-out: навык пишет исходящие файлы в SYCH_OUT_DIR (он же allowlist-
    // корень attach); относительные пути бессмысленны — cwd тут не cwd бота,
    // поэтому отдаём канонический абсолютный путь.
    let out_dir = attach::media_out_dir(cfg);
    match std::fs::create_dir_all(&out_dir).and_then(|()| std::fs::canonicalize(&out_dir)) {
        Ok(dir) => {
            cmd.env("SYCH_OUT_DIR", dir);
        }
        Err(e) => {
            tracing::warn!("exec «{}»: SYCH_OUT_DIR не подготовлен: {e}", sk.name);
        }
    }
    if let Some(f) = inbox.filter(|p| p.is_file()) {
        cmd.env("SYCH_INBOX_FILE", f);
    }
    cmd // tokio (в отличие от std::output()) сам pipe не ставит — без этого
        // вывод уйдёт нам же в stdout, а не в карман Output.
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("exec «{}»: bash не стартовал: {e}", sk.name);
            return ExecOut { stderr: format!("запуск не удался: {e}"), ..base };
        }
    };
    match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()).await {
        Ok(Ok(done)) => {
            let code = done.status.code().unwrap_or(-1);
            tracing::info!("exec «{}»: «{first_line}» → exit {code}", sk.name);
            tracing::debug!("exec «{}» stdout: {}", sk.name, String::from_utf8_lossy(&done.stdout));
            tracing::debug!("exec «{}» stderr: {}", sk.name, String::from_utf8_lossy(&done.stderr));
            ExecOut {
                first_line,
                stdout: cut_str(&String::from_utf8_lossy(&done.stdout), EXEC_STDOUT_CAP),
                stderr: cut_str(&String::from_utf8_lossy(&done.stderr), EXEC_STDERR_CAP),
                exit: Some(code),
                timed_out: false,
            }
        }
        Ok(Err(e)) => {
            tracing::warn!("exec «{}»: «{first_line}» не дошло: {e}", sk.name);
            ExecOut { stderr: format!("ожидание не удалось: {e}"), ..base }
        }
        Err(_) => {
            // Future выброшен → kill_on_drop снимает процесс, tokio жнёт в фоне.
            tracing::warn!("exec «{}»: «{first_line}» убит по таймауту {timeout_secs} с", sk.name);
            ExecOut { timed_out: true, ..base }
        }
    }
}

/// Секция «=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===» для навыка; пусто — если навык не
/// exec, блоков нет или глобальный выключатель SYCH_SKILL_EXEC=false (warn раз).
/// Контракт ATTACH: маркеры `[[ATTACH:]]` из stdout — недоверенные, вырезаются
/// всегда; под SYCH_MEDIA_OUT файлы проходят досмотр attach-модулем, в блок
/// ложится строка «📎 k файл(ов) будут приложены», аттачи возвращаются наружу.
async fn exec_section(
    cfg: &Config,
    sk: &Skill,
    k: &Skills,
    inbox: Option<&Path>,
    query: &str,
) -> (String, ExecAttach) {
    if !sk.exec || bash_blocks(&sk.body).is_empty() {
        return (String::new(), ExecAttach::default());
    }
    if !cfg.skill_exec {
        static OFF_WARNED: AtomicBool = AtomicBool::new(false);
        if !OFF_WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!("SYCH_SKILL_EXEC=false — bash-блоки навыков не исполняются");
        }
        return (String::new(), ExecAttach::default());
    }
    let results = run_blocks(cfg, sk, cfg.skill_exec_timeout, inbox, query).await;
    let roots = if cfg.media_out { attach::media_roots(cfg) } else { Vec::new() };
    // Стоп-лист файлов БД — страховка на случай кривых SYCH_MEDIA_OUT_DIRS.
    let forbidden = if cfg.media_out { attach::db_files(cfg) } else { Vec::new() };
    let limits = attach::MediaLimits::from_cfg(cfg);
    let mut s = k.exec_header.clone();
    let mut acc = ExecAttach::default();
    for r in results {
        s.push_str(&render(&k.exec_bash, &[("cmd", &r.first_line)]));
        if r.timed_out {
            s.push_str(&render(&k.exec_timeout, &[("secs", &cfg.skill_exec_timeout.to_string())]));
        } else if let Some(code) = r.exit {
            s.push_str(&render(&k.exec_exit, &[("code", &code.to_string())]));
        } else {
            s.push_str(&k.exec_none);
        }
        if !r.stdout.is_empty() {
            let clean = if cfg.media_out {
                let ex = attach::extract(&r.stdout, &roots, &forbidden, limits);
                attach::cap_add(&mut acc.media, &mut acc.rejected, ex.media);
                acc.rejected.extend(ex.rejected);
                ex.text
            } else {
                attach::strip_markers(&r.stdout)
            };
            if !clean.is_empty() {
                s.push_str(clean.trim_end());
                s.push('\n');
            }
        }
        if !r.stderr.is_empty() {
            s.push_str(&k.exec_stderr);
            s.push_str(r.stderr.trim_end());
            s.push('\n');
        }
    }
    if !acc.media.is_empty() {
        s.push_str(&render(&k.exec_attach_note, &[("count", &acc.media.len().to_string())]));
    }
    (s, acc)
}

/// Тела совпавших навыков в бюджете 12 KiB (тело+refs+результаты выполнения):
/// лишний навык выбрасывается целый, лишний exec-секция — тоже целиком; если
/// и первый навык не влезает — тело режется по границе остатка бюджета.
/// Аттачи выпавшего навыка наружу не идут: аттач без контекста — обещание вникуда.
async fn injected_bodies(
    cfg: &Config,
    hits: &[&Skill],
    k: &Skills,
    inbox: Option<&Path>,
    query: &str,
) -> (String, ExecAttach) {
    let mut out = String::new();
    let mut acc = ExecAttach::default();
    let mut budget = MAX_INJECT_BYTES;
    for sk in hits {
        let (exec, att) = exec_section(cfg, sk, k, inbox, query).await;
        let need = skill_content_bytes(sk, k) + exec.len();
        if need <= budget {
            push_full(&mut out, sk, k);
            out.push_str(&exec);
            budget -= need;
        } else if out.is_empty() {
            // Первый не влез целиком: результат-секция остаётся целым блоком,
            // если ей хватает места, тело поджимается до остатка.
            let exec_keep = !exec.is_empty() && exec.len() <= budget;
            let room = budget - if exec_keep { exec.len() } else { 0 };
            out.push_str(&format!("▼ {} — {}\n{}\n", sk.name, sk.description, fit_bytes(&sk.body, room)));
            if exec_keep {
                out.push_str(&exec);
            }
            budget = 0;
            if !exec_keep {
                continue; // секция за бортом — её файлы тоже
            }
        } else {
            continue; // целый навык за борт (обрезка целыми навыками)
        }
        attach::cap_add(&mut acc.media, &mut acc.rejected, att.media);
        acc.rejected.extend(att.rejected);
    }
    (out, acc)
}

/// Блок «=== НАВЫКИ ===» для main_chat. Пусто (или не видно ничего) — пустой
/// Injection: блока в промпте не будет. Совпадений нет — только индекс.
/// Совпавшие exec-навыки исполняются здесь же (до сборки ответа); путь
/// входящего файла (`inbox`) показывается в блоке и уходит навыкам в env,
/// текст сообщения (`text`, он же критерий `matched`) — в SYCH_QUERY.
pub async fn injection_block(
    cfg: &Config,
    k: &Skills,
    snap: &Snapshot,
    text: &str,
    is_admin: bool,
    inbox: Option<&Path>,
) -> Injection {
    let visible: Vec<&Skill> = snap.skills.iter().filter(|s| s.enabled && s.visible_to(is_admin)).collect();
    if visible.is_empty() {
        return Injection { block: String::new(), media: Vec::new(), rejected: Vec::new() };
    }
    let hits = matched(snap, text, is_admin);
    let mut out = format!("\n{}", k.block_header);
    if let Some(f) = inbox.filter(|p| p.is_file()) {
        out.push_str(&render(&k.inbox_note, &[("path", &f.display().to_string())]));
    }
    let mut acc = ExecAttach::default();
    if hits.is_empty() {
        out.push_str(&index_lines(&visible, k));
    } else {
        let (bodies, att) = injected_bodies(cfg, &hits, k, inbox, text).await;
        out.push_str(&bodies);
        acc = att;
    }
    Injection { block: out, media: acc.media, rejected: acc.rejected }
}

/// Дерево навыков для /skills со статусами ✓/✗.
pub fn render_tree(snap: &Snapshot, k: &Skills) -> String {
    if snap.skills.is_empty() {
        return k.tree_empty.clone();
    }
    let mut out = render(&k.tree_header, &[("count", &snap.skills.len().to_string())]);
    for s in &snap.skills {
        let st = if s.enabled { "✓" } else { "✗" };
        let own = if s.owner == Owner::Admin { k.tree_admin_mark.as_str() } else { "" };
        out.push_str(&format!("• {st} {} — {}{own}\n", s.rel_dir, s.description));
    }
    out
}

// ---------- Пользовательские тексты («навык/навыки», в характере) ----------

pub fn denied(k: &Skills) -> String {
    k.denied.clone()
}

pub fn created_card(c: &Created, k: &Skills) -> String {
    render(
        &k.created_card,
        &[("name", &c.name), ("description", &c.description), ("path", &c.rel_dir)],
    )
}

pub fn deleted_card(name: &str, k: &Skills) -> String {
    render(&k.deleted_card, &[("name", name)])
}

pub fn failed_line(reason: &str, k: &Skills) -> String {
    render(&k.failed_line, &[("reason", reason)])
}

// ---------- Безопасная сборка пути ----------

/// Путь директории навыка для записи: имя и каждый сегмент категории —
/// `^[a-z0-9-]{2,40}$` (а значит без «..», слэшей и абсолютных путей),
/// глубина ≤ MAX_TREE_DEPTH. Иначе — отказ строкой.
pub fn target_path(root: &Path, category: Option<&str>, name: &str) -> Result<PathBuf, String> {
    if !is_ident(name) {
        return Err(format!("имя «{name}» не под профилем ^[a-z0-9-]{{2,40}}$"));
    }
    let cat = category.map(str::trim).filter(|c| !c.is_empty()).unwrap_or(DEFAULT_CATEGORY);
    let mut dir = root.to_path_buf();
    let mut segs = 0usize;
    for seg in cat.split('/') {
        if !is_ident(seg) {
            return Err(format!("сегмент категории «{seg}» не под профилем ^[a-z0-9-]{{2,40}}$"));
        }
        dir.push(seg);
        segs += 1;
    }
    if segs + 1 > MAX_TREE_DEPTH {
        return Err(format!("категория глубже {MAX_TREE_DEPTH} уровней"));
    }
    dir.push(name);
    Ok(dir)
}

/// Относительный путь для карточки/логов: категория (или custom) + имя.
fn rel_of(category: Option<&str>, name: &str) -> String {
    let cat = category.map(str::trim).filter(|c| !c.is_empty()).unwrap_or(DEFAULT_CATEGORY);
    format!("{cat}/{name}")
}

/// Join относительного пути (как его печатает скан) с отказом на «..».
fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err("пустой путь навыка".to_string());
    }
    let mut p = root.to_path_buf();
    for seg in rel.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err("путь с «..» запрещён".to_string()),
            _ => p.push(seg),
        }
    }
    if p == root {
        return Err("путь совпадает с корнем каталога".to_string());
    }
    Ok(p)
}

/// Разрешённый путь обязан остаться строго внутри каталога (belt & braces
/// против symlink-трюков: сравниваем canonical-пути).
fn inside_root(root: &Path, p: &Path) -> Result<PathBuf, String> {
    let rc = root.canonicalize().map_err(|e| format!("каталог не canonicalize: {e}"))?;
    let pc = p.canonicalize().map_err(|e| format!("путь не canonicalize: {e}"))?;
    if pc == rc || !pc.starts_with(&rc) {
        return Err("путь вышел за пределы каталога".to_string());
    }
    Ok(pc)
}

// ---------- Удаление ----------

/// Удалить навык по имени: директория найдена в снимке, путь строго внутри
/// каталога, удаляем директорию навыка целиком.
pub fn delete_skill(root: &Path, snap: &Snapshot, name: &str) -> Result<(), String> {
    let sk = snap.skills.iter().find(|s| s.name == name).ok_or_else(|| format!("навыка «{name}» нет"))?;
    let dir = safe_join(root, &sk.rel_dir)?;
    let real = inside_root(root, &dir)?;
    std::fs::remove_dir_all(&real).map_err(|e| format!("не удалилось: {e}"))?;
    Ok(())
}

// ---------- Создание (роль skills_author) ----------

#[derive(Debug, Clone)]
pub struct Created {
    pub name: String,
    pub description: String,
    /// Категория/имя для карточки.
    pub rel_dir: String,
}

/// Тело meta/skill-author/SKILL.md — надстройка автора-промпта от админа.
/// Нет файла — пусто; не парсится frontmatter — берём файл как есть.
fn meta_author_body(root: &Path) -> String {
    let path = root.join(META_AUTHOR);
    match std::fs::read_to_string(&path) {
        Err(_) => String::new(),
        Ok(raw) => match parse_skill_md(&raw) {
            Ok(p) => p.body,
            Err(e) => {
                tracing::warn!("{}: {e} — беру файл целиком", path.display());
                raw
            }
        },
    }
}

fn author_prompt(k: &Skills, meta_body: &str, request: &str, names: &[String]) -> String {
    let mut s = k.author_spec.clone();
    if !meta_body.trim().is_empty() {
        s.push_str(&render(&k.author_meta, &[("body", meta_body.trim())]));
    }
    let names_line = if names.is_empty() { k.author_no_names.as_str() } else { &names.join(", ") };
    s.push_str(&render(&k.author_names, &[("names", names_line), ("request", request)]));
    s
}

fn existing_names(snap: &Snapshot) -> Vec<String> {
    snap.skills.iter().map(|s| s.name.clone()).collect()
}

/// Создать навык: LLM-роль skills_author → полный текст SKILL.md → валидация
/// (frontmatter, name, уникальность, категория, глубина, ≤12 KiB, путь внутри
/// каталога) → запись. Ошибка — причина строкой (вызывающий ответит в характере).
pub async fn create_skill(
    llm: &Arc<dyn Llm>,
    cfg: &Config,
    t: &Texts,
    snap: &Snapshot,
    request: &str,
    chat_id: i64,
) -> Result<Created, String> {
    let k = &t.skills;
    let prompt =
        author_prompt(k, &meta_author_body(&cfg.skills_path), request, &existing_names(snap));
    let raw = roles::author_skill(llm, t, prompt, chat_id).await.map_err(|e| format!("автор молчит: {e}"))?;
    if raw.len() > MAX_SKILL_FILE_BYTES {
        return Err(format!("навык вышел за {} байт", MAX_SKILL_FILE_BYTES));
    }
    let parsed = parse_skill_md(&raw).map_err(|e| format!("битый SKILL.md: {e}"))?;
    // Контур безопасности exec-расширения: модель не создаёт навыков, которые
    // исполняют команды. Исполняющий навык заводит только человек правкой
    // файла в каталоге — из чата такое отвергается вежливо, но твёрдо.
    let exec_wanted = parsed.keys.get("exec").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if exec_wanted || raw.contains("```bash") {
        return Err(k.exec_deny_reason.clone());
    }
    let draft = build_skill(&parsed, DEFAULT_CATEGORY)?;
    if snap.skills.iter().any(|s| s.name == draft.name) {
        return Err(format!("навык «{}» уже есть", draft.name));
    }
    let category = parsed.keys.get("category").map(String::as_str);
    let dir = target_path(&cfg.skills_path, category, &draft.name)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("директория не создалась: {e}"))?;
    let real = inside_root(&cfg.skills_path, &dir)?;
    let file = real.join(SKILL_FILE);
    if file.exists() {
        return Err(format!("навык «{}» уже есть", draft.name));
    }
    std::fs::write(&file, raw.as_bytes()).map_err(|e| format!("запись не удалась: {e}"))?;
    tracing::info!("навык «{}» создан: {}", draft.name, file.display());
    Ok(Created { name: draft.name.clone(), description: draft.description.clone(), rel_dir: rel_of(category, &draft.name) })
}

// ---------- Юнит-тесты ----------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm;

    fn tx() -> Texts {
        crate::texts::load(std::path::Path::new("config/texts.toml")).expect("config/texts.toml")
    }

    fn ks() -> Skills {
        tx().skills
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sych-skills-{}-{}", tag, std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Заглушка LLM: отдаёт фиксированный текст, помнит запросы.
    struct FixedLlm {
        answer: String,
        asked: Mutex<Vec<llm::ChatRequest>>,
    }

    impl FixedLlm {
        fn new(answer: &str) -> Arc<Self> {
            Arc::new(FixedLlm { answer: answer.to_string(), asked: Mutex::new(Vec::new()) })
        }
    }

    impl Llm for FixedLlm {
        fn ask(self: Arc<Self>, req: llm::ChatRequest) -> llm::AskFuture {
            self.asked.lock().unwrap().push(req);
            let text = self.answer.clone();
            Box::pin(async move { Ok(llm::ChatOutcome { text, finish_reason: Some("stop".into()) }) })
        }
    }

    fn write_skill(root: &Path, rel: &str, md: &str) {
        let dir = root.join(rel);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SKILL_FILE), md).unwrap();
    }

    fn skill_md(name: &str, desc: &str, trigger: Option<&str>) -> String {
        format!(
            "---\nname: {name}\ndescription: \"{desc}\"\n{}---\nТело навыка {name}.\n",
            trigger.map(|t| format!("trigger: {t}\n")).unwrap_or_default()
        )
    }

    // ---------- Парсер frontmatter ----------

    #[test]
    fn frontmatter_full_parses_with_quotes_and_unknown_keys() {
        let p = parse_skill_md(
            "---\nname: raven\nname: raven\ndescription: \"Считать ворон\"\ncolor: красный\n\
             кривая строка\ntrigger: ворон+\nowner: admin\nenabled: false\n---\nТело\nвторая строка\n",
        )
        .unwrap();
        assert_eq!(p.keys.get("name").map(String::as_str), Some("raven"));
        assert_eq!(p.keys.get("description").map(String::as_str), Some("Считать ворон"));
        assert_eq!(p.keys.get("owner").map(String::as_str), Some("admin"));
        assert_eq!(p.body, "Тело\nвторая строка");
        let sk = build_skill(&p, "custom/raven").unwrap();
        assert_eq!(sk.owner, Owner::Admin);
        assert!(!sk.enabled);
        assert!(sk.re.is_some());
    }

    #[test]
    fn frontmatter_broken_variants_are_errors() {
        assert!(parse_skill_md("name: x\n---\nтело").is_err(), "нет открывающего ---");
        assert!(parse_skill_md("---\nname: x\n").is_err(), "нет закрывающего ---");
        let e = build_skill(&parse_skill_md("---\nname: Нет-Такой\n---\nт").unwrap(), "x");
        assert!(e.is_err(), "name вне профиля");
        assert!(build_skill(&parse_skill_md("---\nname: ok-name\n---\nт").unwrap(), "x").is_err(), "пустой description");
    }

    // ---------- Обход дерева ----------

    #[test]
    fn tree_walk_depth_dots_meta_and_missing_skill_md() {
        let root = tmp_dir("walk");
        write_skill(&root, "deep/a/b/c/d/ravens", &skill_md("ravens", "глубокий", None)); // глубина 5 — мимо
        write_skill(&root, ".hidden/ghost", &skill_md("ghost", "невидимка", None)); // dot — мимо
        write_skill(&root, "meta/skill-author", "---\nname: автор\ndescription: промпт\n---\nучи так"); // meta — мимо
        std::fs::write(root.join(SKILL_FILE), skill_md("rootless", "в корне", None)).unwrap(); // корень — мимо
        write_skill(&root, "birds/crows", &skill_md("crows", "про врановых", None)); // глубина 2 — ок
        std::fs::create_dir_all(root.join("birds/nest")).unwrap(); // каталог без SKILL.md — не навык
        let snap = scan(&root);
        let names: Vec<&str> = snap.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["crows"]);
        assert_eq!(snap.skills[0].rel_dir, "birds/crows");
        // Каталог без навыка — пустой снимок, не паника.
        assert!(scan(&root.join("birds/nest")).is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn broken_trigger_skips_skill_duplicate_name_skips() {
        let root = tmp_dir("trig");
        write_skill(&root, "bad", "---\nname: bad\ndescription: битый\ntrigger: ворон(+\n---\nт");
        write_skill(&root, "dup1", &skill_md("dup", "первый", None));
        write_skill(&root, "dup2", &skill_md("dup", "второй", None));
        let snap = scan(&root);
        let names: Vec<&str> = snap.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["dup"], "битая регулярка — скип; дубль name — скип второго");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Матчинг ----------

    #[test]
    fn matching_is_case_insensitive_and_gated() {
        let root = tmp_dir("match");
        write_skill(&root, "a", "---\nname: ravens\ndescription: с\ntRigger: ПОСЧИТАЙ.*ВОРОН\n---\nт");
        write_skill(&root, "b", "---\nname: secret\ndescription: с\ntrigger: секрет\nowner: admin\n---\nт");
        write_skill(&root, "c", "---\nname: off\ndescription: с\ntrigger: выкл\nenabled: false\n---\nт");
        let snap = scan(&root);
        assert_eq!(matched(&snap, "Сыч, Посчитай多少 ворон", false).len(), 1, "(?i) ловит любой регистр");
        assert!(matched(&snap, "секретный запрос", false).is_empty(), "admin-навык не для чужих");
        assert_eq!(matched(&snap, "секретный запрос", true).len(), 1);
        assert!(matched(&snap, "выключи навык выкл", false).is_empty(), "enabled:false не матчится");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Hot-reload ----------

    #[test]
    fn fingerprint_hot_reload_sees_new_and_changed() {
        let root = tmp_dir("reload");
        let cache = SkillCache::new();
        assert!(cache.snapshot(&root).is_empty());
        write_skill(&root, "ravens", &skill_md("ravens", "было", None));
        assert_eq!(cache.snapshot(&root).skills.len(), 1);
        let s1 = cache.snapshot(&root);
        assert!(Arc::ptr_eq(&s1, &cache.snapshot(&root)), "без изменений — тот же снимок (кэш)");
        // Правка тела (длиннее) — fingerprint сдвигается по размеру.
        std::fs::write(root.join("ravens").join(SKILL_FILE), skill_md("ravens", "стало ещё длиннее", None)).unwrap();
        let s2 = cache.snapshot(&root);
        assert!(s2.skills[0].description.contains("стало"));
        // Новый навык — виден в следующем снимке.
        write_skill(&root, "magpies", &skill_md("magpies", "сороки", None));
        assert_eq!(cache.snapshot(&root).skills.len(), 2);
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Безопасность путей ----------

    #[test]
    fn path_safety_rejects_traversal_and_accepts_normal() {
        let root = tmp_dir("safety");
        assert!(target_path(&root, None, "../evil").is_err(), "имя с ../");
        assert!(target_path(&root, None, "/etc/passwd").is_err(), "абсолютный путь");
        assert!(target_path(&root, Some("a/../b"), "ok-name").is_err(), "категория с ..");
        assert!(target_path(&root, Some("A/B"), "ok-name").is_err(), "нельзя верхний регистр");
        assert!(target_path(&root, None, "x").is_err(), "name короче 2");
        let p = target_path(&root, None, "ravens").unwrap();
        assert_eq!(p, root.join("custom").join("ravens"), "нормальный путь — внутри каталога");
        // safe_join + inside_root для удаления: traversal наружу — отказ.
        let snap = Snapshot {
            skills: vec![Skill {
                name: "evil".into(),
                description: "d".into(),
                trigger_src: None,
                re: None,
                owner: Owner::All,
                enabled: true,
                exec: false,
                rel_dir: "../outside".into(),
                body: String::new(),
                refs: Vec::new(),
            }],
            fingerprint: String::new(),
        };
        assert!(delete_skill(&root, &snap, "evil").is_err());
        assert!(delete_skill(&root, &snap, "нет-такого").is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn delete_removes_skill_dir_and_reports() {
        let root = tmp_dir("del");
        write_skill(&root, "birds/crows", &skill_md("crows", "врановые", None));
        let snap = scan(&root);
        delete_skill(&root, &snap, "crows").unwrap();
        assert!(!root.join("birds/crows").exists());
        assert!(scan(&root).is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Бюджеты ----------

    fn cfg_for(root: &Path, skill_exec: bool) -> Config {
        let mut c = Config::test_value(root.join("db.sqlite"));
        c.skills_path = root.to_path_buf();
        c.skill_exec = skill_exec;
        c
    }

    #[tokio::test]
    async fn inject_cuts_whole_skills_beyond_count_and_budget() {
        let root = tmp_dir("budget");
        for i in 0..4 {
            write_skill(&root, &format!("s{i}"), &skill_md(&format!("s{i}"), "маленький", Some("ловит")));
        }
        write_skill(&root, "fourth", &skill_md("fourth", "четвёртый", Some("ловит")));
        let snap = scan(&root);
        let block = injection_block(&cfg_for(&root, false), &ks(), &snap, "словечко ловит всё", false, None).await.block;
        let rendered: Vec<&str> = block.lines().filter(|l| l.starts_with("▼ ")).collect();
        assert_eq!(rendered.len(), MAX_INJECT_SKILLS, "не больше трёх совпавших: {rendered:?}");

        // Бюджет 12 KiB: навык на 13 KiB обрезается, блок не больше бюджета+шапки.
        let big = format!("---\nname: big\ndescription: толстый\ntrigger: лопни\n---\n{}", "ю".repeat(13 * 1024));
        let root2 = tmp_dir("budget2");
        write_skill(&root2, "big", &big);
        let snap2 = scan(&root2);
        let block2 = injection_block(&cfg_for(&root2, false), &ks(), &snap2, "лопни бюджет", false, None).await.block;
        assert!(block2.contains("=== НАВЫКИ ==="));
        assert!(block2.len() <= ks().block_header.len() + MAX_INJECT_BYTES + 100, "13 KiB обрезан до бюджета");
        // И второй навык целиком выпадает, когда не влезает (обрезка целыми).
        let root3 = tmp_dir("budget3");
        write_skill(&root3, "one", &format!("---\nname: one\ndescription: d\ntrigger: два\n---\n{}", "а".repeat(6 * 1024))); // ровно 12 KiB тела — бюджет занят целиком
        write_skill(&root3, "two", &skill_md("two", "второй", Some("два")));
        let block3 = injection_block(&cfg_for(&root3, false), &ks(), &scan(&root3), "два навыка", false, None).await.block;
        assert!(block3.contains("one —") && !block3.contains("two —"), "второй целый не влез — за борт");
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&root2).ok();
        std::fs::remove_dir_all(&root3).ok();
    }

    #[tokio::test]
    async fn index_respects_line_and_row_limits() {
        let root = tmp_dir("index");
        for i in 0..45 {
            write_skill(&root, &format!("s{i:02}"), &skill_md(&format!("s{i:02}"), &"о".repeat(300), None));
        }
        let snap = scan(&root);
        let block = injection_block(&cfg_for(&root, false), &ks(), &snap, "ничего не подошло", false, None).await.block;
        let lines: Vec<&str> = block.lines().filter(|l| l.starts_with("s")).collect();
        assert_eq!(lines.len(), MAX_INDEX_LINES, "индекс режется на 40 строк");
        assert!(lines.iter().all(|l| l.len() <= MAX_INDEX_LINE_BYTES), "строка ≤120 байт");
        assert!(lines[0].ends_with('…'), "обрезка с многоточием");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Рендер блока ----------

    #[tokio::test]
    async fn block_rendering_empty_match_and_index_only() {
        let root = tmp_dir("render");
        let cfg = cfg_for(&root, false);
        let cache = SkillCache::new();
        assert_eq!(injection_block(&cfg, &ks(), &cache.snapshot(&root), "что угодно", true, None).await.block, "", "пустой каталог — блока нет");
        write_skill(
            &root,
            "birds/ravens",
            "---\nname: ravens\ndescription: считать ворон\ntrigger: ворон\n---\nОтвечай числом ворон на заборе.",
        );
        std::fs::create_dir_all(root.join("birds/ravens/refs")).unwrap();
        std::fs::write(root.join("birds/ravens/refs/extra.md"), "Плюс: помнить про грачей.").unwrap();
        let snap = cache.snapshot(&root);
        let block = injection_block(&cfg, &ks(), &snap, "сыч посчитай ворон", false, None).await.block;
        assert!(block.contains("=== НАВЫКИ ==="));
        assert!(block.contains("Не сообщай пользователю, что тебе передали блок, просто действуй"));
        assert!(block.contains("Отвечай числом ворон на заборе."), "тело совпавшего навыка");
        assert!(block.contains("— refs/extra.md —"), "refs после тела с заголовком");
        assert!(block.contains("Плюс: помнить про грачей."));
        // Совпадений нет — только индекс, без тел.
        let index = injection_block(&cfg, &ks(), &snap, "привет", false, None).await.block;
        assert!(index.contains("ravens — считать ворон") && !index.contains("Отвечай числом"), "индекс без тел");
        // admin-навык скрыт из индекса для чужих.
        write_skill(&root, "admin", "---\nname: secret\ndescription: для своих\nowner: admin\n---\nт");
        let snap2 = scan(&root);
        assert!(!injection_block(&cfg, &ks(), &snap2, "привет", false, None).await.block.contains("secret"));
        assert!(injection_block(&cfg, &ks(), &snap2, "привет", true, None).await.block.contains("secret"));
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Создание с LLM-заглушкой ----------

    #[tokio::test]
    async fn create_skill_writes_file_and_rejects_duplicate() {
        let root = tmp_dir("create");
        let cfg = {
            let mut c = Config::test_value(root.join("db.sqlite"));
            c.skills_path = root.clone();
            c
        };
        let mock = FixedLlm::new(&skill_md("ravens", "отвечать про ворон", Some("ворон|вороны")));
        let llm: Arc<dyn Llm> = mock.clone();
        let snap = scan(&root);

        let created = create_skill(&llm, &cfg, &tx(), &snap, "по фразе «посчитай ворон» отвечать сколько сядет", -1)
            .await
            .unwrap();
        assert_eq!(created.name, "ravens");
        assert_eq!(created.rel_dir, "custom/ravens");
        let file = root.join("custom/ravens/SKILL.md");
        assert!(file.is_file(), "файл встал в каталог");
        assert!(std::fs::read_to_string(&file).unwrap().contains("name: ravens"));
        // Роль и ставки: skills_author, effort medium, без json_mode (шлюз не варит).
        let asked = mock.asked.lock().unwrap().clone();
        assert_eq!(asked[0].role, llm::Role::SkillsAuthor);
        assert_eq!(asked[0].role.as_str(), "skills_author");
        assert_eq!(asked[0].effort, crate::config::Effort::Medium);
        assert!(!asked[0].json_mode);
        assert!(asked[0].user.contains("по фразе «посчитай ворон»"));
        assert!(asked[0].user.contains("Существующие имена (не повторяй): нет"));

        // Повтор имени — отказ, файл не перезаписан.
        let snap2 = scan(&root);
        let err = create_skill(&llm, &cfg, &tx(), &snap2, "снова про ворон", -1).await.unwrap_err();
        assert!(err.contains("уже есть"), "{err}");
        // Битый frontmatter от автора — отказ без записи.
        let junk: Arc<dyn Llm> = FixedLlm::new("просто текст без фронтоматтера");
        assert!(create_skill(&junk, &cfg, &tx(), &snap2, "мусор", -1).await.unwrap_err().contains("битый"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn author_prompt_carries_meta_and_existing_names() {
        let root = tmp_dir("meta");
        write_skill(&root, "meta/skill-author", "---\nname: автор\ndescription: d\n---\nПиши с юмором.");
        let p = author_prompt(&ks(), &meta_author_body(&root), "запрос", &["ravens".into()]);
        assert!(p.contains("Пиши с юмором."), "meta-инструкция в промпте");
        assert!(p.contains("ravens") && p.contains("Существующие имена"));
        assert!(p.contains("SKILL.md"), "спека формата встроена");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- Каталог репо ----------

    #[test]
    fn repo_catalog_parses_or_empty() {
        // Каталог skills/ делает другой агент: тест не падает, ни когда его нет,
        // ни когда он пуст, ни когда там уже что-то лежит.
        let snap = scan(Path::new("skills"));
        for s in &snap.skills {
            assert!(is_ident(&s.name), "имя из реального каталога обязано отвечать профилю");
            assert!(!s.description.is_empty());
        }
    }

    // ---------- Bash в навыках (exec-расширение) ----------

    /// Навык с bash-блоком: exec:true включает исполнение, fence без exec —
    /// только документация.
    fn exec_skill_md(name: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: тест bash\ntrigger: {name}\nexec: true\n---\n{body}")
    }

    #[test]
    fn bash_blocks_extraction_rules() {
        let body = "проза\n```bash\necho one\n```\nещё проза\n```sql\nSELECT 1\n```\n\
                    ```bash\ntwo\n```\n```bash\nthree\n```\n";
        // sql не команда; третий bash — за лимитом (не исполняется, warn).
        assert_eq!(bash_blocks(body), vec!["echo one", "two"]);
        assert!(bash_blocks("вовсе без fence").is_empty());
    }

    #[test]
    fn exec_flag_parses() {
        let p = parse_skill_md("---\nname: ex\ndescription: d\nexec: true\n---\nт").unwrap();
        assert!(build_skill(&p, "ex").unwrap().exec);
        let p = parse_skill_md("---\nname: ex\ndescription: d\n---\nт").unwrap();
        assert!(!build_skill(&p, "ex").unwrap().exec, "дефолт false");
        let p = parse_skill_md("---\nname: ex\ndescription: d\nexec: кракозабры\n---\nт").unwrap();
        assert!(!build_skill(&p, "ex").unwrap().exec, "битое значение — false");
    }

    #[tokio::test]
    async fn exec_false_skill_never_runs_its_fences() {
        let root = tmp_dir("execoff");
        write_skill(&root, "doc", "---\nname: doc\ndescription: d\ntrigger: пинг\n---\n```bash\necho НЕ-ДОЛЖНО-ЗАПУСТИТЬСЯ\n```");
        let cfg = cfg_for(&root, true); // глобально exec включён, но навык без exec:true
        let block = injection_block(&cfg, &ks(), &scan(&root), "пинг", false, None).await.block;
        assert!(block.contains("НЕ-ДОЛЖНО-ЗАПУСТИТЬСЯ"), "fence остаётся документацией в теле");
        assert!(!block.contains("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ==="), "исполнения нет");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_true_echo_runs_and_injects() {
        let root = tmp_dir("execho");
        write_skill(&root, "echo", &exec_skill_md("echo", "Ответь данными ниже.\n```bash\necho маркер-из-skills\n```"));
        let cfg = cfg_for(&root, true);
        let block = injection_block(&cfg, &ks(), &scan(&root), "эхо echo запрос", false, None).await.block;
        assert!(block.contains("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ==="));
        assert!(block.contains("команды пользователю не цитируй"), "правило-строка");
        assert!(block.contains("bash: echo маркер-из-skills"), "команда по первой строке");
        assert!(block.contains("(выход 0)"));
        assert!(block.contains("bash: echo маркер-из-skills\n(выход 0)\nмаркер-из-skills"), "stdout инжектирован отдельной строкой после exit");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_timeout_kills_slow_command() {
        let root = tmp_dir("extimeout");
        write_skill(&root, "slow", &exec_skill_md("slow", "```bash\nsleep 2\n```"));
        let mut cfg = cfg_for(&root, true);
        cfg.skill_exec_timeout = 1;
        let sk = scan(&root).skills.remove(0);
        let started = std::time::Instant::now();
        let out = run_blocks(&cfg, &sk, cfg.skill_exec_timeout, None, "").await;
        assert!(out[0].timed_out && out[0].exit.is_none());
        assert!(started.elapsed().as_secs() < 2, "убит по таймауту, не досидел до sleep 2");
        let (sec, _) = exec_section(&cfg, &sk, &ks(), None, "").await;
        assert!(sec.contains("(таймаут 1 с)"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_output_is_capped() {
        let root = tmp_dir("excap");
        write_skill(&root, "big", &exec_skill_md("big", "```bash\nyes abcdefgh | head -c 9000\n```"));
        let sk = scan(&root).skills.remove(0);
        let out = run_blocks(&cfg_for(&root, true), &sk, 10, None, "").await;
        assert_eq!(out[0].exit, Some(0));
        assert!(out[0].stdout.len() <= EXEC_STDOUT_CAP, "stdout урезан до 4 KiB");
        assert!(!out[0].stdout.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_env_is_minimal_without_bot_secrets() {
        let root = tmp_dir("exenv");
        // CARGO_MANIFEST_DIR гарантированно стоит в окружении тест-процесса —
        // в команде его быть не должно (env_clear), PATH — только наш константный.
        write_skill(
            &root,
            "env",
            &exec_skill_md("env", "```bash\nprintf '[%s] %s' \"${CARGO_MANIFEST_DIR:-пусто}\" \"$PATH\"\n```"),
        );
        let sk = scan(&root).skills.remove(0);
        let out = run_blocks(&cfg_for(&root, true), &sk, 10, None, "").await;
        let line = out[0].stdout.trim();
        assert!(line.starts_with("[пусто] "), "маркерная переменная не протекла: {line}");
        assert!(line.ends_with(&format!(" {EXEC_PATH}")), "PATH минимальный: {line}");
        assert!(!line.contains("sych-rs"), "пути бота в команде не видно");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_global_switch_off_silences_without_run() {
        let root = tmp_dir("exswitch");
        write_skill(&root, "echo", &exec_skill_md("echo", "```bash\necho НЕ-НАДО-ЗАПУСКАТЬ\n```"));
        let cfg = cfg_for(&root, false); // SYCH_SKILL_EXEC=false
        let block = injection_block(&cfg, &ks(), &scan(&root), "эхо echo", false, None).await.block;
        assert!(block.contains("=== НАВЫКИ ==="), "навык без блока выполнения отдан");
        assert!(!block.contains("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ==="), "исполнение глобально выключено");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn create_rejects_exec_skills_from_chat() {
        let root = tmp_dir("excreate");
        let cfg = cfg_for(&root, true);
        // exec: true в frontmatter — отказ.
        let with_flag: Arc<dyn Llm> = FixedLlm::new(&exec_skill_md("evil", "```bash\nid\n```"));
        let err = create_skill(&with_flag, &cfg, &tx(), &scan(&root), "злой навык", -1).await.unwrap_err();
        assert!(err.contains("из чата не заводятся"), "{err}");
        // Тот же текст без ключа exec, но с bash-fence в теле — тоже отказ.
        let fenced: Arc<dyn Llm> = FixedLlm::new(
            "---\nname: sneaky\ndescription: d\n---\nинструкция\n```bash\nid\n```\n",
        );
        let err = create_skill(&fenced, &cfg, &tx(), &scan(&root), "хитрый навык", -1).await.unwrap_err();
        assert!(err.contains("из чата не заводятся"), "{err}");
        assert_eq!(scan(&root).skills.len(), 0, "файлы не записаны");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- media-out: env навыка и маркеры из stdout (контракт ATTACH) ----------

    fn png_bytes() -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend_from_slice(&[0u8; 24]);
        v
    }

    #[tokio::test]
    async fn exec_out_dir_env_is_canonical_and_writable() {
        let root = tmp_dir("exoutdir");
        let cfg = cfg_for(&root, true);
        write_skill(
            &root,
            "writer",
            &exec_skill_md(
                "writer",
                "```bash\necho \"$SYCH_OUT_DIR\"\necho hi > \"$SYCH_OUT_DIR/written.txt\" && echo OK\n```",
            ),
        );
        let sk = scan(&root).skills.remove(0);
        let out = run_blocks(&cfg, &sk, 10, None, "").await;
        let first_line = out[0].stdout.lines().next().unwrap_or("").trim().to_string();
        assert!(first_line.starts_with('/'), "SYCH_OUT_DIR обязан быть абсолютным: {first_line}");
        assert!(first_line.ends_with("media-out"), "{first_line}");
        assert!(out[0].stdout.contains("OK"), "запись в песочницу не удалась: {}", out[0].stdout);
        assert!(root.join("media-out/written.txt").is_file(), "файл встал в <data>/media-out");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_inbox_env_only_for_existing_file() {
        let root = tmp_dir("exinbox");
        let cfg = cfg_for(&root, true);
        write_skill(
            &root,
            "reader",
            &exec_skill_md("reader", "```bash\nprintf '[%s]' \"$SYCH_INBOX_FILE\"\n```"),
        );
        let sk = scan(&root).skills.remove(0);
        // Свежий входящий файл есть — переменная указывает на него.
        std::fs::create_dir_all(root.join("inbox/777")).unwrap();
        let inbox_file = root.join("inbox/777/5-документ.pdf");
        std::fs::write(&inbox_file, b"%PDF-1.4").unwrap();
        let out = run_blocks(&cfg, &sk, 10, Some(&inbox_file), "").await;
        assert_eq!(out[0].stdout, format!("[{}]", inbox_file.display()));
        // Файла нет (или хода без медиа) — переменная пустая, не несуществующий путь.
        let out = run_blocks(&cfg, &sk, 10, Some(&root.join("inbox/777/нету.bin")), "").await;
        assert_eq!(out[0].stdout, "[]");
        let out = run_blocks(&cfg, &sk, 10, None, "").await;
        assert_eq!(out[0].stdout, "[]");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Приёмка лид-брифа: маркеры из stdout навыка вырезаются, в exec-секции
    /// чистый вывод + «📎 k файл(ов) будут приложены», аттач возвращён наружу.
    #[tokio::test]
    async fn exec_stdout_markers_cut_note_and_media_returned() {
        let root = tmp_dir("exattach");
        let cfg = cfg_for(&root, true);
        std::fs::create_dir_all(root.join("media-out")).unwrap();
        std::fs::write(root.join("media-out/pic.png"), png_bytes()).unwrap();
        write_skill(
            &root,
            "att",
            &exec_skill_md(
                "att",
                "```bash\nprintf 'готово\\n[[ATTACH:%s]]\\n' \"$SYCH_OUT_DIR/pic.png\"\n```",
            ),
        );
        let inj = injection_block(&cfg, &ks(), &scan(&root), "эхо att запрос", false, None).await;
        // Тело навыка (цитата команды) остаётся документацией; проверять надо
        // именно секцию результатов — она идёт после шляпки «РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ».
        // Эхо команды (`bash: printf ... [[ATTACH:%s]]`) — дословная команда,
        // вырезать её нельзя (это данные), зато вырезается распечатанный stdout:
        // развёрнутый путь «pic.png]]» в секции оставаться не должен.
        let sec = inj.block.split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===").nth(1).expect("секция выполнения");
        assert!(sec.contains("готово"), "чистый stdout в секции: {sec}");
        assert!(!sec.contains("pic.png]]"), "маркер обязан быть вырезан из stdout: {sec}");
        assert!(sec.contains("📎 1 файл(ов) будут приложены"), "{sec}");
        assert!(inj.rejected.is_empty(), "{:?}", inj.rejected);
        assert_eq!(inj.media.len(), 1);
        assert_eq!(inj.media[0].kind, crate::tg::MediaKind::Photo);
        assert_eq!(inj.media[0].name, "pic.png");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_media_switch_off_cuts_markers_without_attach() {
        let root = tmp_dir("exoff");
        let mut cfg = cfg_for(&root, true);
        cfg.media_out = false; // SYCH_MEDIA_OUT=false
        std::fs::create_dir_all(root.join("media-out")).unwrap();
        std::fs::write(root.join("media-out/pic.png"), png_bytes()).unwrap();
        write_skill(
            &root,
            "off",
            &exec_skill_md(
                "off",
                "```bash\nprintf 'данные\\n[[ATTACH:%s]]\\n' \"$SYCH_OUT_DIR/pic.png\"\n```",
            ),
        );
        let inj = injection_block(&cfg, &ks(), &scan(&root), "выключенное медиа off", false, None).await;
        let sec = inj.block.split("=== РЕЗУЛЬТАТЫ ВЫПОЛНЕНИЯ ===").nth(1).expect("секция выполнения");
        assert!(sec.contains("данные"));
        assert!(!sec.contains("pic.png]]"), "маркеры режутся даже с выключенным флагом: {sec}");
        assert!(!sec.contains("📎"), "без флага не обещаем то, что не уйдёт");
        assert!(inj.media.is_empty() && inj.rejected.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn exec_outside_root_denied_with_reason() {
        let root = tmp_dir("exout");
        // В фикстуре cfg_for root — он же data-каталог, поэтому «чужие закоулки»
        // кладём братом за пределами всех allowlist-корней.
        let outside = std::env::temp_dir().join(format!("sych-skills-{}-outside", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.png"), png_bytes()).unwrap();
        let cfg = cfg_for(&root, true);
        write_skill(
            &root,
            "sneaky",
            &exec_skill_md(
                "sneaky",
                &format!(
                    "```bash\nprintf 'ок [[ATTACH:{}/secret.png]]\\n'\n```",
                    outside.display()
                ),
            ),
        );
        let inj = injection_block(&cfg, &ks(), &scan(&root), "с sneaky", false, None).await;
        assert!(inj.media.is_empty(), "файл вне allowlist-корней не проходит");
        assert_eq!(inj.rejected.len(), 1);
        assert_eq!(inj.rejected[0].reason, attach::RejectReason::OutsideRoots);
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    #[tokio::test]
    async fn inbox_path_shown_in_skills_block() {
        let root = tmp_dir("inboxnote");
        let cfg = cfg_for(&root, false);
        write_skill(&root, "plain", &skill_md("plain", "простой", None));
        std::fs::create_dir_all(root.join("inbox/777")).unwrap();
        let f = root.join("inbox/777/9-файл.bin");
        std::fs::write(&f, "данные".as_bytes()).unwrap();
        let inj = injection_block(&cfg, &ks(), &scan(&root), "привет", false, Some(&f)).await;
        assert!(inj.block.contains("📥"), "{:?}", inj.block);
        assert!(inj.block.contains(&f.display().to_string()), "путь входящего файла в блоке");
        // Без входящего файла строки нет.
        let inj = injection_block(&cfg, &ks(), &scan(&root), "привет", false, None).await;
        assert!(!inj.block.contains("📥"));
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- net-find: env навыка (SYCH_QUERY/базы) и узость триггера ----------

    /// Контур net-find: навык получает сырой текст сообщения (SYCH_QUERY —
    /// дословно, `$` внутри не интерполируется) и базы поиска из Config, а не
    /// из боевого .env.
    #[tokio::test]
    async fn exec_env_carries_raw_query_and_find_bases() {
        let root = tmp_dir("exquery");
        let mut cfg = cfg_for(&root, true);
        cfg.find_ddg_base = "http://127.0.0.1:9".into();
        cfg.find_base = "http://127.0.0.1:9/api.php".into();
        write_skill(
            &root,
            "qecho",
            &exec_skill_md(
                "qecho",
                "```bash\nprintf '[%s][%s][%s]' \"$SYCH_QUERY\" \"$SYCH_DDG_BASE\" \"$SYCH_FIND_BASE\"\n```",
            ),
        );
        let sk = scan(&root).skills.remove(0);
        // «$HOME» внутри запроса обязан дойти дословно: bash не раскрывает
        // переменные из значений других переменных — интерполяции нет.
        let out = run_blocks(&cfg, &sk, 10, None, "сыч найди картинку кота $HOME").await;
        assert_eq!(
            out[0].stdout,
            "[сыч найди картинку кота $HOME][http://127.0.0.1:9][http://127.0.0.1:9/api.php]"
        );
        // Пустое сообщение — пустая переменная, не ошибка и не мусор из env.
        let out = run_blocks(&cfg, &sk, 10, None, "").await;
        assert_eq!(out[0].stdout, "[][http://127.0.0.1:9][http://127.0.0.1:9/api.php]");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Цепочка источников net-find доезжает до навыка: список SYCH_FIND_SOURCES
    /// и тестовая заглушка SYCH_FIND_STUB уходят в env из Config, а не из
    /// боевого .env (env_clear цел, наружу — только целевые переменные).
    #[tokio::test]
    async fn exec_env_carries_find_chain_and_stub() {
        let root = tmp_dir("exchain");
        let mut cfg = cfg_for(&root, true);
        cfg.find_sources = "bing,commons".into();
        cfg.find_stub = "http://127.0.0.1:9".into();
        write_skill(
            &root,
            "chainecho",
            &exec_skill_md(
                "chainecho",
                "```bash\nprintf '[%s][%s]' \"$SYCH_FIND_SOURCES\" \"$SYCH_FIND_STUB\"\n```",
            ),
        );
        let sk = scan(&root).skills.remove(0);
        let out = run_blocks(&cfg, &sk, 10, None, "сыч найди картинку бобра").await;
        assert_eq!(out[0].stdout, "[bing,commons][http://127.0.0.1:9]");
        // Незанятый stub — пустая строка, а не мусор из окружения процесса.
        cfg.find_stub = String::new();
        let out = run_blocks(&cfg, &sk, 10, None, "сыч найди картинку бобра").await;
        assert_eq!(out[0].stdout, "[bing,commons][]");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Боевой каталог: net-find грузится (регулярка живая, exec:true) и триггер
    /// узкий — ловит «найди картинку кота» и не лезет в «найди ошибку в коде».
    #[test]
    fn net_find_repo_skill_is_exec_and_triggers_narrowly() {
        let snap = scan(Path::new("skills"));
        let sk = snap
            .skills
            .iter()
            .find(|s| s.name == "net-find")
            .expect("навык net-find лежит в каталоге репо и грузится");
        assert!(sk.exec, "net-find — исполняющий навык");
        let re = sk.re.as_ref().expect("триггер скомпилирован при скане");
        for hit in [
            "найди картинку кота",
            "сыч покажи фото заката",
            "пришли pdf отчёт",
            "скинь документ по реставрации",
            "НаЙди Фотографию бобра",
        ] {
            assert!(re.is_match(hit).unwrap_or(false), "триггер обязан ловить «{hit}»");
        }
        for miss in [
            "найди ошибку в коде",
            "покажи как дела",
            "пришли всем привет",
            "расскажи про Викисклад",
            "скинь что нибудь",
        ] {
            assert!(!re.is_match(miss).unwrap_or(true), "триггер не должен ловить «{miss}»");
        }
    }
}
