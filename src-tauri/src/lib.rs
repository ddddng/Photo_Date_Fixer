use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Datelike};
mod exif;
use filetime::{set_file_mtime, FileTime};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
};
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rule {
    id: String,
    name: String,
    precision: u8, // 4 second, 3 minute, 2 hour, 1 day, 0 month
    source: String, // filename, directory, directory_pair
    pattern: String,
    format: String,
    priority: i32, // smaller wins, ties with differing dates are conflicts
    enabled: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    rule_id: String,
    rule_name: String,
    source: String,
    precision: u8,
    priority: i32,
    date: String,
    epoch: Option<i64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileRow {
    id: usize,
    path: String,
    name: String,
    size: u64,
    original: String,
    modified_seconds: i64,
    modified_nanos: u32,
    status: String, // matched, conflict, unmatched, invalid
    selected: Option<Candidate>,
    candidates: Vec<Candidate>,
    warning: Option<String>,
    refined_from_mtime: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    preserve_precise_mtime: bool,
    #[serde(default)]
    overwrite_existing_exif: bool,
    #[serde(default = "default_parallel_workers")]
    parallel_workers: usize,
}

fn default_parallel_workers() -> usize { 4 }

impl Default for Settings {
    fn default() -> Self { Self { preserve_precise_mtime: true, overwrite_existing_exif: false, parallel_workers: default_parallel_workers() } }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    total: usize,
    matched: usize,
    conflict: usize,
    unmatched: usize,
    errors: usize,
    cancelled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    rows: Vec<FileRow>,
    total: usize,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResultCounts {
    all: usize,
    second: usize,
    minute: usize,
    hour: usize,
    day: usize,
    month: usize,
    unmatched: usize,
    conflict: usize,
    invalid: usize,
}

// Matched files use their winning precision. Conflicts and invalid timestamps
// remain visible within their highest-precision candidate group.
fn result_precision(row: &FileRow) -> Option<u8> {
    row.selected.as_ref().map(|c| c.precision)
        .or_else(|| row.candidates.iter().map(|c| c.precision).max())
}

fn row_matches(row: &FileRow, status: &str, precision: Option<u8>, needle: &str) -> bool {
    (status == "all" || row.status == status)
        && precision.is_none_or(|p| result_precision(row) == Some(p))
        && (needle.is_empty() || row.path.to_lowercase().contains(needle))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JournalItem {
    path: String,
    size: u64,
    before_seconds: i64,
    before_nanos: u32,
    target_seconds: i64,
    #[serde(default)]
    target_nanos: u32,
    #[serde(default)]
    backup_file: Option<String>,
    #[serde(default)]
    after_sha256: Option<String>,
    #[serde(default)]
    after_size: Option<u64>,
    status: String,
    error: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Journal {
    id: String,
    #[serde(default)]
    mode: String,
    status: String,
    items: Vec<JournalItem>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OperationResult {
    id: String,
    succeeded: usize,
    failed: usize,
    skipped: usize,
}

#[derive(Default)]
struct Runtime {
    files: Mutex<Vec<FileRow>>,
    root: Mutex<Option<PathBuf>>,
    rules: Mutex<Vec<Rule>>,
    settings: Mutex<Settings>,
    cancel: AtomicBool,
    operation_active: AtomicBool,
}

fn default_rules() -> Vec<Rule> {
    let data = [
        ("name-seconds-compact", "文件名：年月日_时分秒", 4, "filename", r"(?P<date>\d{8}_\d{6})", "%Y%m%d_%H%M%S", 10),
        ("name-seconds-dashed", "文件名：连字符日期时间", 4, "filename", r"(?P<date>\d{4}-\d{2}-\d{2}_\d{2}-\d{2}-\d{2})", "%Y-%m-%d_%H-%M-%S", 20),
        ("name-seconds-compact-hyphen", "文件名：年月日-时分秒（20991231-235959）", 4, "filename", r"(?P<date>\d{8}-\d{6})(?:[^\d]|$)", "%Y%m%d-%H%M%S", 15),
        ("name-minutes", "文件名：精确到分钟", 3, "filename", r"(?P<date>\d{8}_\d{4})(?:[^\d]|$)", "%Y%m%d_%H%M", 10),
        ("name-hours", "文件名：精确到小时", 2, "filename", r"(?P<date>\d{8}_\d{2})(?:[^\d]|$)", "%Y%m%d_%H", 10),
        ("name-days-dashed", "文件名：年月日", 1, "filename", r"(?P<date>\d{4}-\d{2}-\d{2})", "%Y-%m-%d", 10),
        ("name-days-compact", "文件名：八位日期", 1, "filename", r"(?P<date>\d{8})(?:[^\d]|$)", "%Y%m%d", 20),
        ("directory-days", "父目录：年月日", 1, "directory", r"^(?P<date>\d{4}-\d{2}-\d{2})$", "%Y-%m-%d", 30),
        ("directory-year-month", "相邻目录：年/月", 0, "directory_pair", r"^(?P<date>[0-9]{4}/[0-9]{1,2})$", "%Y/%m", 30),
    ];
    data.into_iter().map(|(id,name,precision,source,pattern,format,priority)| Rule {
        id: id.into(), name: name.into(), precision, source: source.into(),
        pattern: pattern.into(), format: format.into(), priority, enabled: true,
    }).collect()
}

fn parse_date(raw: &str, fmt: &str, precision: u8) -> Option<NaiveDateTime> {
    match precision {
        4 => NaiveDateTime::parse_from_str(raw, fmt).ok(),
        3 => NaiveDateTime::parse_from_str(&format!("{raw}:00"), &format!("{fmt}:%S")).ok(),
        2 => NaiveDateTime::parse_from_str(&format!("{raw}:00:00"), &format!("{fmt}:%M:%S")).ok(),
        1 => NaiveDate::parse_from_str(raw, fmt).ok()?.and_hms_opt(12, 0, 0),
        0 => NaiveDate::parse_from_str(&format!("{raw}/01"), &format!("{fmt}/%d")).ok()?.and_hms_opt(12, 0, 0),
        _ => None,
    }
}

fn epoch_local(date: NaiveDateTime) -> Option<i64> {
    Local.from_local_datetime(&date).single().map(|value| value.timestamp())
}

fn choose_candidates(candidates: &[Candidate]) -> (String, Option<Candidate>, Option<String>) {
    if candidates.is_empty() { return ("unmatched".into(), None, None); }
    let best_precision = candidates.iter().map(|c| c.precision).max().unwrap_or(0);
    let matching: Vec<&Candidate> = candidates.iter().filter(|c| c.precision == best_precision).collect();
    let best_priority = matching.iter().map(|c| c.priority).min().unwrap_or(0);
    let top: Vec<&Candidate> = matching.into_iter().filter(|c| c.priority == best_priority).collect();
    let distinct: HashSet<&str> = top.iter().map(|c| c.date.as_str()).collect();
    if distinct.len() > 1 {
        return ("conflict".into(), None, Some("同精度、同优先级的规则给出了不同日期".into()));
    }
    let chosen = (*top[0]).clone();
    if chosen.epoch.is_none() {
        return ("invalid".into(), None, Some("日期在当前时区无唯一有效时间点".into()));
    }
    ("matched".into(), Some(chosen), None)
}

// The original modification timestamp may be more precise than the winning
// rule. Only borrow its finer fields if the timestamp agrees at the rule's
// real precision. The winning rule/precision are kept for auditing.
fn refine_with_mtime(
    selection: Option<Candidate>, 
    seconds: i64,
    nanos: u32,
    enabled: bool,
) -> (Option<Candidate>, bool) {
    let Some(mut selected) = selection else { return (None, false) };
    if !enabled { return (Some(selected), false); }
    if selected.precision == 4 {
        // A file modification time may include sub-second precision even when
        // the best filename rule is only accurate to one second.
        let precise = selected.epoch == Some(seconds) && nanos > 0;
        return (Some(selected), precise);
    }
    let Some(original) = chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
        .map(|v| v.with_timezone(&Local).naive_local()) else { return (Some(selected), false); };
    let Ok(candidate) = NaiveDateTime::parse_from_str(&selected.date, "%Y-%m-%d %H:%M:%S") else {
        return (Some(selected), false);
    };
    let same = match selected.precision {
        0 => candidate.year() == original.year() && candidate.month() == original.month(),
        1 => candidate.date() == original.date(),
        2 => candidate.date() == original.date() && candidate.hour() == original.hour(),
        3 => candidate.date() == original.date() && candidate.hour() == original.hour() && candidate.minute() == original.minute(),
        _ => false,
    };
    if same && Some(seconds) != selected.epoch {
        selected.epoch = Some(seconds);
        selected.date = original.format("%Y-%m-%d %H:%M:%S").to_string();
        return (Some(selected), true);
    }
    (Some(selected), false)
}

fn get_candidates(path: &Path, root: &Path, compiled: &[(Rule, Regex)]) -> Vec<Candidate> {
    let mut out = Vec::new();
    let filename = path.file_stem().and_then(|v| v.to_str()).unwrap_or("");
    for (rule, re) in compiled {
        let strings: Vec<String> = if rule.source == "filename" {
            vec![filename.to_owned()]
        } else if rule.source == "directory" || rule.source == "directory_pair" {
            let mut names = Vec::new();
            let mut ancestor = path.parent();
            while let Some(dir) = ancestor {
                if !dir.starts_with(root) { break; }
                if let Some(name) = dir.file_name().and_then(|s| s.to_str()) {
                    if rule.source == "directory_pair" {
                        // Use actual adjacent path components, not substrings of a path.
                        // The selected root itself may be the month folder.
                        if let Some(parent) = dir.parent().and_then(Path::file_name).and_then(|s| s.to_str()) {
                            names.push(format!("{parent}/{name}"));
                        }
                    } else {
                        names.push(name.to_owned());
                    }
                }
                if dir == root { break; }
                ancestor = dir.parent();
            }
            names
        } else { continue };
        // For each rule, the nearest matching directory wins.
        for text in strings {
            if let Some(caps) = re.captures(&text) {
                if let Some(value) = caps.name("date").or_else(|| caps.get(1)) {
                    if let Some(dt) = parse_date(value.as_str(), &rule.format, rule.precision) {
                        out.push(Candidate {
                            rule_id: rule.id.clone(), rule_name: rule.name.clone(),
                            source: rule.source.clone(), precision: rule.precision, priority: rule.priority,
                            date: dt.format("%Y-%m-%d %H:%M:%S").to_string(),
                            epoch: epoch_local(dt),
                        });
                        break;
                    }
                }
            }
        }
    }
    out
}

fn compile_rules(rules: &[Rule]) -> Result<Vec<(Rule, Regex)>, String> {
    rules.iter().filter(|r| r.enabled).map(|rule| {
        if !(0..=4).contains(&rule.precision) { return Err(format!("规则 {} 的精度无效", rule.name)); }
        if !["filename", "directory", "directory_pair"].contains(&rule.source.as_str()) {
            return Err(format!("规则 {} 的来源无效", rule.name));
        }
        let compiled = Regex::new(&rule.pattern).map_err(|e| format!("规则 {}: {e}", rule.name))?;
        if !rule.pattern.contains("?P<date>") && compiled.captures_len() < 2 {
            return Err(format!("规则 {} 必须包含命名捕获组 (?P<date>...) 或普通捕获组", rule.name));
        }
        Ok((rule.clone(), compiled))
    }).collect()
}

fn media_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else { return false; };
    matches!(ext.to_ascii_lowercase().as_str(),
        "jpg"|"jpeg"|"png"|"heic"|"heif"|"dng"|"raw"|"cr2"|"cr3"|"nef"|"arw"|"webp"|"gif"|"tif"|"tiff"|
        "mp4"|"mov"|"m4v"|"avi"|"mkv"|"flv"|"3gp"|"mts"|"m2ts")
}

fn excluded(entry: &walkdir::DirEntry) -> bool {
    if entry.path_is_symlink() { return true; }
    let name = entry.file_name().to_string_lossy().to_lowercase();
    !["@eadir", "thumbs.db", "desktop.ini", ".ds_store"].contains(&name.as_str())
}

fn scan_sync(app: AppHandle, runtime: Arc<Runtime>, root: String) -> Result<Summary, String> {
    let root = PathBuf::from(root).canonicalize().map_err(|e| format!("无法访问目录: {e}"))?;
    if !root.is_dir() { return Err("请选择文件夹".into()); }
    let rules = runtime.rules.lock().map_err(|e| e.to_string())?.clone();
    let compiled = compile_rules(&rules)?;
    let preserve_mtime = runtime.settings.lock().map_err(|e| e.to_string())?.preserve_precise_mtime;
    runtime.cancel.store(false, Ordering::Relaxed);
    // Store results only in memory. No scanned path is ever sent to a remote service.
    runtime.files.lock().map_err(|e| e.to_string())?.clear();
    *runtime.root.lock().map_err(|e| e.to_string())? = Some(root.clone());
    let mut rows = Vec::new();
    let mut errors = 0;
    let mut cancelled = false;
    for entry in WalkDir::new(&root).follow_links(false).into_iter().filter_entry(excluded) {
        if runtime.cancel.load(Ordering::Relaxed) { cancelled = true; break; }
        let entry = match entry { Ok(e) => e, Err(_) => { errors += 1; continue; } };
        if !entry.file_type().is_file() || !media_extension(entry.path()) { continue; }
        let metadata = match entry.metadata() { Ok(m) => m, Err(_) => { errors += 1; continue; } };
        let stamp = FileTime::from_last_modification_time(&metadata);
        let original = chrono::DateTime::<chrono::Utc>::from_timestamp(stamp.unix_seconds(), stamp.nanoseconds())
            .map(|v| v.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default();
        let candidates = get_candidates(entry.path(), &root, &compiled);
        let (status, selected, warning) = choose_candidates(&candidates);
        let (selected, refined_from_mtime) = refine_with_mtime(selected, stamp.unix_seconds(), stamp.nanoseconds(), preserve_mtime);
        rows.push(FileRow {
            id: rows.len(), path: entry.path().to_string_lossy().into_owned(),
            name: entry.file_name().to_string_lossy().into_owned(),
            size: metadata.len(), original, modified_seconds: stamp.unix_seconds(),
            modified_nanos: stamp.nanoseconds(), status, selected, candidates, warning,
            refined_from_mtime,
        });
        if rows.len() % 100 == 0 {
            let _ = app.emit("scan-progress", rows.len());
        }
    }
    let summary = Summary {
        total: rows.len(),
        matched: rows.iter().filter(|r| r.status == "matched").count(),
        conflict: rows.iter().filter(|r| r.status == "conflict").count(),
        unmatched: rows.iter().filter(|r| r.status == "unmatched").count(),
        errors, cancelled,
    };
    *runtime.files.lock().map_err(|e| e.to_string())? = rows;
    Ok(summary)
}

fn local_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let path = app.path().app_local_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&path).map_err(|e| e.to_string())?;
    Ok(path)
}

fn atomic_json<T: Serialize>(file: &Path, value: &T) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let temp = file.with_extension("writing");
    fs::write(&temp, body).map_err(|e| e.to_string())?;
    fs::rename(&temp, file).map_err(|e| e.to_string())
}

fn journal_path(app: &AppHandle, id: &str) -> Result<PathBuf, String> {
    if !Uuid::parse_str(id).is_ok() { return Err("无效操作编号".into()); }
    let dir = local_dir(app)?.join("operations");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(format!("{id}.json")))
}

struct OperationGuard<'a>(&'a AtomicBool);
impl Drop for OperationGuard<'_> {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}
fn begin_operation(runtime: &Runtime) -> Result<OperationGuard<'_>, String> {
    runtime.operation_active.compare_exchange(
        false, true, Ordering::AcqRel, Ordering::Acquire,
    ).map_err(|_| "Another repair or undo operation is still running".to_owned())?;
    Ok(OperationGuard(&runtime.operation_active))
}

fn events_path(journal_file: &Path) -> PathBuf {
    journal_file.with_extension("events")
}

/// Replay compact per-file checkpoints if a batch was interrupted. Writing a
/// full journal JSON after every few files would cause quadratic disk I/O.
fn load_journal(journal_file: &Path) -> Result<Journal, String> {
    use std::io::{BufRead, BufReader};
    let mut journal: Journal = serde_json::from_slice(
        &fs::read(journal_file).map_err(|e| e.to_string())?
    ).map_err(|e| e.to_string())?;
    let path = events_path(journal_file);
    if !path.is_file() { return Ok(journal); }
    let reader = BufReader::new(fs::File::open(path).map_err(|e| e.to_string())?);
    for line in reader.lines() {
        let line = line.map_err(|e| e.to_string())?;
        if let Ok((index, item)) = serde_json::from_str::<(usize, JournalItem)>(&line) {
            if index < journal.items.len() { journal.items[index] = item; }
        }
    }
    Ok(journal)
}


#[tauri::command]
async fn start_scan(app: AppHandle, state: State<'_, Arc<Runtime>>, root: String) -> Result<Summary, String> {
    let runtime = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || scan_sync(app, runtime, root))
        .await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_scan(state: State<'_, Arc<Runtime>>) {
    state.cancel.store(true, Ordering::Relaxed);
}

#[tauri::command]
fn get_files(state: State<'_, Arc<Runtime>>, offset: usize, limit: usize, status: String, precision: Option<u8>, search: String) -> Result<Page, String> {
    if precision.is_some_and(|p| !(0..=4).contains(&p)) { return Err("不支持的日期精度".into()); }
    let files = state.files.lock().map_err(|e| e.to_string())?;
    let needle = search.to_lowercase();
    let filtered = files.iter().filter(|row| row_matches(row, &status, precision, &needle));
    let total = filtered.clone().count();
    let rows = filtered.skip(offset).take(limit.min(500)).cloned().collect();
    Ok(Page { rows, total })
}

#[tauri::command]
fn get_result_counts(state: State<'_, Arc<Runtime>>) -> Result<ResultCounts, String> {
    let files = state.files.lock().map_err(|e| e.to_string())?;
    let mut counts = ResultCounts { all: files.len(), ..ResultCounts::default() };
    for row in files.iter() {
        match result_precision(row) {
            Some(4) => counts.second += 1,
            Some(3) => counts.minute += 1,
            Some(2) => counts.hour += 1,
            Some(1) => counts.day += 1,
            Some(0) => counts.month += 1,
            _ => {},
        }
        match row.status.as_str() {
            "unmatched" => counts.unmatched += 1,
            "conflict" => counts.conflict += 1,
            "invalid" => counts.invalid += 1,
            _ => {},
        }
    }
    Ok(counts)
}

#[tauri::command]
fn get_settings(state: State<'_, Arc<Runtime>>) -> Result<Settings, String> {
    Ok(state.settings.lock().map_err(|e| e.to_string())?.clone())
}

#[tauri::command]
fn save_settings(app: AppHandle, state: State<'_, Arc<Runtime>>, settings: Settings) -> Result<(), String> {
    if !(1..=8).contains(&settings.parallel_workers) {
        return Err("Worker count must be between 1 and 8".into());
    }
    atomic_json(&local_dir(&app)?.join("settings.json"), &settings)?;
    *state.settings.lock().map_err(|e| e.to_string())? = settings;
    Ok(())
}

#[tauri::command]
fn get_rules(state: State<'_, Arc<Runtime>>) -> Result<Vec<Rule>, String> {
    Ok(state.rules.lock().map_err(|e| e.to_string())?.clone())
}

#[tauri::command]
fn save_rules(app: AppHandle, state: State<'_, Arc<Runtime>>, rules: Vec<Rule>) -> Result<(), String> {
    compile_rules(&rules)?;
    let mut ids = HashSet::new();
    for rule in &rules {
        if !ids.insert(rule.id.as_str()) { return Err("规则 ID 重复".into()); }
    }
    atomic_json(&local_dir(&app)?.join("rules.json"), &rules)?;
    *state.rules.lock().map_err(|e| e.to_string())? = rules;
    Ok(())
}

#[tauri::command]
fn rematch(state: State<'_, Arc<Runtime>>) -> Result<Summary, String> {
    let rules = state.rules.lock().map_err(|e| e.to_string())?.clone();
    let compiled = compile_rules(&rules)?;
    let preserve_mtime = state.settings.lock().map_err(|e| e.to_string())?.preserve_precise_mtime;
    let mut rows = state.files.lock().map_err(|e| e.to_string())?;
    let root = state.root.lock().map_err(|e| e.to_string())?.clone();
    for row in rows.iter_mut() {
        let path = Path::new(&row.path);
        let scan_root = root.as_deref().unwrap_or_else(|| path.parent().unwrap_or(path));
        row.candidates = get_candidates(path, scan_root, &compiled);
        let (status, selected, warning) = choose_candidates(&row.candidates);
        let (selected, refined) = refine_with_mtime(selected, row.modified_seconds, row.modified_nanos, preserve_mtime);
        row.status = status; row.selected = selected; row.warning = warning;
        row.refined_from_mtime = refined;
    }
    Ok(Summary {
        total: rows.len(), matched: rows.iter().filter(|r| r.status == "matched").count(),
        conflict: rows.iter().filter(|r| r.status == "conflict").count(),
        unmatched: rows.iter().filter(|r| r.status == "unmatched").count(),
        errors: 0, cancelled: false,
    })
}

/// Process a single file with an ExifTool session owned exclusively by one
/// worker. Original bytes are retained for undo, and the output is verified.
fn process_exif_item(
    item: &mut JournalItem,
    index: usize,
    backup_dir: &Path,
    overwrite_existing: bool,
    session: &mut exif::Session,
) -> Result<bool, String> {
    let file = Path::new(&item.path);
    if !exif::supports_embedded_exif(file) {
        item.error = Some("视频和当前媒体格式不支持 EXIF 拍摄时间写入".into());
        return Ok(false);
    }
    let meta = fs::symlink_metadata(file).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() { return Err("拒绝操作符号链接".into()); }
    if !meta.is_file() || meta.len() != item.size {
        return Err("文件大小已在扫描后改变".into());
    }
    let current = FileTime::from_last_modification_time(&meta);
    if current.unix_seconds() != item.before_seconds || current.nanoseconds() != item.before_nanos {
        return Err("原始文件时间已在扫描后改变，请重新扫描".into());
    }
    let existing = session.read_datetime_original(file)?;
    if existing.is_some() && !overwrite_existing {
        item.error = Some("已有 EXIF 拍摄时间；默认保留现有元数据".into());
        return Ok(false);
    }
    let before = FileTime::from_unix_time(item.before_seconds, item.before_nanos);
    let backup = backup_dir.join(format!("{index:08}.bak"));
    fs::copy(file, &backup).map_err(|e| format!("无法在本地保存原文件备份: {e}"))?;
    item.backup_file = Some(backup.to_string_lossy().into_owned());
    let target_date = chrono::DateTime::<chrono::Utc>::from_timestamp(item.target_seconds, item.target_nanos)
        .ok_or_else(|| "目标时间戳无效".to_owned())?
        .with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string();
    let writing = (|| -> Result<(), String> {
        session.write_datetime_original(file, &target_date, item.target_nanos)?;
        set_file_mtime(file, FileTime::from_unix_time(item.target_seconds, item.target_nanos))
            .map_err(|e| format!("无法更新文件修改时间: {e}"))?;
        let after_meta = fs::metadata(file).map_err(|e| e.to_string())?;
        let after = FileTime::from_last_modification_time(&after_meta);
        if after.unix_seconds() != item.target_seconds {
            return Err("文件系统未保存目标修改时间".into());
        }
        item.after_size = Some(after_meta.len());
        item.after_sha256 = Some(exif::sha256(file)?);
        Ok(())
    })();
    if let Err(error) = writing {
        // Keep the complete original backup if a rollback itself fails.
        let restored = fs::copy(&backup, file).and_then(|_| set_file_mtime(file, before));
        if let Err(restore_err) = restored {
            return Err(format!("{error}；自动恢复失败: {restore_err}；原始备份已保留"));
        }
        item.backup_file = None;
        item.after_size = None;
        item.after_sha256 = None;
        return Err(error);
    }
    Ok(true)
}

/// Each worker owns a persistent, hidden ExifTool session and processes
/// disjoint files. The coordinator is the only writer of the undo journal.
/// This removes the single-CPU / mostly-idle-disk bottleneck without dropping
/// backup and readback verification.
fn apply_changes_sync(
    app: AppHandle, runtime: Arc<Runtime>, ids: Vec<usize>,
    status: String, precision: Option<u8>, search: String,
) -> Result<OperationResult, String> {
    let _guard = begin_operation(&runtime)?;
    let executable = exif::locate(&app)?;
    let settings = runtime.settings.lock().map_err(|e| e.to_string())?.clone();
    let files = runtime.files.lock().map_err(|e| e.to_string())?;
    let filter: HashSet<usize> = ids.into_iter().collect();
    let needle = search.to_lowercase();
    let items: Vec<JournalItem> = files.iter().filter(|row| {
        row.status == "matched" &&
            (if filter.is_empty() {
                row_matches(row, &status, precision, &needle)
            } else {
                filter.contains(&row.id)
            })
    }).filter_map(|row| {
        let target = row.selected.as_ref()?.epoch?;
        Some(JournalItem {
            path: row.path.clone(), size: row.size,
            before_seconds: row.modified_seconds, before_nanos: row.modified_nanos,
            target_seconds: target,
            target_nanos: if row.refined_from_mtime { row.modified_nanos } else { 0 },
            backup_file: None, after_sha256: None, after_size: None,
            status: "pending".into(), error: None,
        })
    }).collect();
    drop(files);
    if items.is_empty() { return Err("没有可执行的匹配文件".into()); }
    let id = Uuid::new_v4().to_string();
    let journal_file = journal_path(&app, &id)?;
    let backup_dir = local_dir(&app)?.join("operations").join(&id);
    fs::create_dir_all(&backup_dir).map_err(|e| e.to_string())?;
    let mut journal = Journal { id: id.clone(), mode: "exif".into(), status: "running".into(), items };
    // Store the complete original-file backup path in the initial journal,
    // even if processing is interrupted before the first checkpoint.
    for (index, item) in journal.items.iter_mut().enumerate() {
        item.backup_file = Some(backup_dir.join(format!("{index:08}.bak")).to_string_lossy().into_owned());
    }
    atomic_json(&journal_file, &journal)?;
    let events_file = events_path(&journal_file);
    let mut events = std::io::BufWriter::new(
        fs::File::create(&events_file).map_err(|e| e.to_string())?
    );

    let total = journal.items.len();
    let workers = settings.parallel_workers.clamp(1, 8).min(total);
    let mut succeeded = 0;
    let mut failed = 0;
    let mut skipped = 0;

    std::thread::scope(|scope| -> Result<(), String> {
        use std::sync::mpsc;
        let (tasks_tx, tasks_rx) = mpsc::channel::<(usize, JournalItem)>();
        let (results_tx, results_rx) = mpsc::channel::<(usize, JournalItem)>();
        let tasks_rx = Arc::new(Mutex::new(tasks_rx));
        for _ in 0..workers {
            let queue = Arc::clone(&tasks_rx);
            let results = results_tx.clone();
            let backup_dir = backup_dir.clone();
            let binary = executable.clone();
            let overwrite = settings.overwrite_existing_exif;
            scope.spawn(move || {
                let mut session = exif::Session::new(&binary);
                loop {
                    let message = match queue.lock() {
                        Ok(rx) => rx.recv(),
                        Err(_) => break,
                    };
                    let Ok((index, mut item)) = message else { break };
                    let outcome = match session.as_mut() {
                        Ok(worker) => process_exif_item(&mut item, index, &backup_dir, overwrite, worker),
                        Err(error) => Err(error.clone()),
                    };
                    match outcome {
                        Ok(true) => item.status = "applied".into(),
                        Ok(false) => item.status = "skipped".into(),
                        Err(error) => { item.status = "failed".into(); item.error = Some(error); },
                    }
                    if results.send((index, item)).is_err() { break; }
                }
            });
        }
        drop(results_tx);
        for (index, item) in journal.items.iter().cloned().enumerate() {
            tasks_tx.send((index, item)).map_err(|e| format!("无法分发照片处理任务: {e}"))?;
        }
        drop(tasks_tx);
        for completed in 0..total {
            let (index, item) = results_rx.recv()
                .map_err(|e| format!("照片处理进程异常终止: {e}"))?;
            match item.status.as_str() {
                "applied" => succeeded += 1,
                "skipped" => skipped += 1,
                _ => failed += 1,
            }
            journal.items[index] = item;
            // Append only the completed item; never rewrite the whole batch
            // on each checkpoint. This keeps persistence near-linear in N.
            serde_json::to_writer(&mut events, &(index, &journal.items[index]))
                .map_err(|e| e.to_string())?;
            std::io::Write::write_all(&mut events, b"\n").map_err(|e| e.to_string())?;
            if (completed + 1) % 16 == 0 {
                std::io::Write::flush(&mut events).map_err(|e| e.to_string())?;
            }
            let _ = app.emit("operation-progress", completed + 1);
        }
        Ok(())
    })?;
    std::io::Write::flush(&mut events).map_err(|e| e.to_string())?;
    drop(events);
    journal.status = "completed".into();
    atomic_json(&journal_file, &journal)?;
    let _ = fs::remove_file(events_file);
    Ok(OperationResult { id, succeeded, failed, skipped })
}


#[tauri::command]
async fn apply_changes(app: AppHandle, state: State<'_, Arc<Runtime>>, ids: Vec<usize>, status: String, precision: Option<u8>, search: String) -> Result<OperationResult, String> {
    let runtime = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || apply_changes_sync(app, runtime, ids, status, precision, search))
        .await.map_err(|e| e.to_string())?
}

fn undo_sync(app: AppHandle, runtime: Arc<Runtime>, id: String) -> Result<OperationResult, String> {
    let _guard = begin_operation(&runtime)?;
    let journal_file = journal_path(&app, &id)?;
    let mut journal = load_journal(&journal_file)?;
    let mut succeeded = 0;
    let mut failed = 0;
    let mut skipped = 0;
    for index in 0..journal.items.len() {
        let item = &mut journal.items[index];
        if matches!(item.status.as_str(), "undone" | "failed" | "skipped" | "pending") {
            skipped += 1;
            continue;
        }
        let result = (|| -> Result<bool, String> {
            let file = Path::new(&item.path);
            let meta = fs::symlink_metadata(file).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() || !meta.is_file() { return Err("原路径不再是普通文件".into()); }
            if journal.mode == "exif" {
                let backup_str = item.backup_file.as_ref()
                    .ok_or_else(|| "没有完整原文件备份，无法自动撤销".to_owned())?;
                let backup = Path::new(backup_str);
                if !backup.is_file() { return Err("原始文件备份已丢失".into()); }
                let expected_hash = item.after_sha256.as_ref()
                    .ok_or_else(|| "写入过程可能被中断；备份仍然存在，需要人工核对".to_owned())?;
                let current_hash = exif::sha256(file)?;
                if current_hash != *expected_hash {
                    return Err("文件已被其他程序改动，拒绝覆盖，原始备份仍保留".into());
                }
                // Restore original bytes, metadata and original mtime.
                fs::copy(backup, file).map_err(|e| e.to_string())?;
                set_file_mtime(file, FileTime::from_unix_time(item.before_seconds, item.before_nanos))
                    .map_err(|e| e.to_string())?;
                let restored_hash = exif::sha256(file)?;
                let original_hash = exif::sha256(backup)?;
                if restored_hash != original_hash {
                    return Err("原文件恢复后校验失败，原始备份仍然保留".into());
                }
                return Ok(true);
            }
            // v0.1 journal compatibility: filesystem timestamp-only undo.
            if meta.len() != item.size { return Err("文件大小已改变".into()); }
            let current = FileTime::from_last_modification_time(&meta);
            if current.unix_seconds() == item.before_seconds && current.nanoseconds() == item.before_nanos {
                return Ok(false);
            }
            if current.unix_seconds() != item.target_seconds {
                return Err("文件已在操作之后发生变化，拒绝覆盖".into());
            }
            set_file_mtime(file, FileTime::from_unix_time(item.before_seconds, item.before_nanos))
                .map_err(|e| e.to_string())?;
            Ok(true)
        })();
        match result {
            Ok(true) => { item.status = "undone".into(); item.error = None; succeeded += 1; }
            Ok(false) => { item.status = "undone".into(); skipped += 1; }
            Err(error) => { item.error = Some(error); failed += 1; }
        }
        if (index + 1) % 100 == 0 { atomic_json(&journal_file, &journal)?; }
    }
    if failed == 0 { journal.status = "undone".into(); }
    atomic_json(&journal_file, &journal)?;
    let _ = fs::remove_file(events_path(&journal_file));
    Ok(OperationResult { id, succeeded, failed, skipped })
}


#[tauri::command]
async fn undo_operation(app: AppHandle, state: State<'_, Arc<Runtime>>, id: String) -> Result<OperationResult, String> {
    let runtime = Arc::clone(state.inner());
    tauri::async_runtime::spawn_blocking(move || undo_sync(app, runtime, id))
        .await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn get_operations(app: AppHandle) -> Result<Vec<Journal>, String> {
    let dir = local_dir(&app)?.join("operations");
    if !dir.exists() { return Ok(Vec::new()); }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") { continue; }
        if let Ok(journal) = load_journal(&path) { out.push(journal); }
    }
    out.sort_by(|a,b| b.id.cmp(&a.id));
    Ok(out)
}

#[tauri::command]
fn export_report(app: AppHandle, state: State<'_, Arc<Runtime>>, output: String, status: String, precision: Option<u8>, search: String) -> Result<usize, String> {
    let rows = state.files.lock().map_err(|e| e.to_string())?;
    if rows.is_empty() { return Err("没有扫描结果".into()); }
    let mut content = String::from("path,status,original,target,precision,rule\n");
    fn esc(s: &str) -> String { format!("\"{}\"", s.replace('"', "\"\"")) }
    let needle = search.to_lowercase();
    let filtered: Vec<&FileRow> = rows.iter().filter(|r| row_matches(r, &status, precision, &needle)).collect();
    if filtered.is_empty() { return Err("当前筛选没有可导出的文件".into()); }
    for row in filtered.iter() {
        let selected = row.selected.as_ref();
        let parts = [
            esc(&row.path), esc(&row.status), esc(&row.original),
            esc(selected.map(|x| x.date.as_str()).unwrap_or("")),
            selected.map(|x| x.precision.to_string()).unwrap_or_default(),
            esc(selected.map(|x| x.rule_name.as_str()).unwrap_or("")),
        ];
        content.push_str(&parts.join(","));
        content.push('\n');
    }
    // Explicit user-selected destination only; reports may contain private absolute paths.
    let _ = app; // reserved for a future explicit path permission layer
    fs::write(output, content).map_err(|e| e.to_string())?;
    Ok(filtered.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_settings_receive_four_parallel_workers() {
        let settings: Settings = serde_json::from_str(
            r#"{"preservePreciseMtime":true,"overwriteExistingExif":false}"#
        ).unwrap();
        assert_eq!(settings.parallel_workers, 4);
    }

    // A real ExifTool integration test with generated, non-personal PNG files.
    // It tests distinct sessions editing different files concurrently and
    // confirms every original-file backup is usable.
    #[test]
    fn parallel_exif_workers_write_and_restore_synthetic_photos() {
        let Ok(binary) = std::env::var("PHOTO_DATE_FIXER_TEST_EXIFTOOL") else { return };
        let png: &[u8] = &[137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,2,0,0,0,2,8,2,0,0,0,253,212,154,115,0,0,0,16,73,68,65,84,120,156,99,232,152,185,27,136,24,32,20,0,51,82,7,113,188,229,3,45,0,0,0,0,73,69,78,68,174,66,96,130];
        let root = tempfile::tempdir().unwrap();
        let backup_dir = root.path().join("backups");
        fs::create_dir_all(&backup_dir).unwrap();
        let target = Local.with_ymd_and_hms(2099, 12, 31, 23, 59, 59).single().unwrap().timestamp();
        let mut tasks = Vec::new();
        for index in 0..8 {
            let path = root.path().join(format!("synthetic-{index}.png"));
            fs::write(&path, png).unwrap();
            let meta = fs::metadata(&path).unwrap();
            let original = FileTime::from_last_modification_time(&meta);
            tasks.push((index, JournalItem {
                path: path.to_string_lossy().into_owned(),
                size: meta.len(),
                before_seconds: original.unix_seconds(),
                before_nanos: original.nanoseconds(),
                target_seconds: target,
                target_nanos: 0,
                backup_file: None,
                after_sha256: None,
                after_size: None,
                status: "pending".into(),
                error: None,
            }));
        }
        let mut finished = Vec::new();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for slice in tasks.chunks(2) {
                let group = slice.to_vec();
                let binary = binary.clone();
                let backup_dir = backup_dir.clone();
                handles.push(scope.spawn(move || {
                    let mut worker = exif::Session::new(Path::new(&binary)).unwrap();
                    group.into_iter().map(|(index, mut item)| {
                        assert!(process_exif_item(&mut item, index, &backup_dir, false, &mut worker).unwrap());
                        assert!(item.after_sha256.is_some());
                        (index, item)
                    }).collect::<Vec<_>>()
                }));
            }
            for handle in handles {
                finished.extend(handle.join().unwrap());
            }
        });
        assert_eq!(finished.len(), tasks.len());
        for (_, item) in finished {
            let photo = Path::new(&item.path);
            let backup = Path::new(item.backup_file.as_deref().unwrap());
            assert_eq!(fs::read(backup).unwrap(), png);
            assert_eq!(exif::sha256(photo).unwrap(), item.after_sha256.unwrap());
            fs::copy(backup, photo).unwrap();
            set_file_mtime(photo, FileTime::from_unix_time(item.before_seconds, item.before_nanos)).unwrap();
            assert_eq!(fs::read(photo).unwrap(), png);
        }
    }

    #[test]
    fn precision_filter_keeps_conflicts_and_excludes_unmatched() {
        let winning = Candidate { rule_id: "seconds".into(), rule_name: "seconds".into(),
            source: "filename".into(), precision: 4, priority: 10,
            date: "2020-01-11 14:30:25".into(), epoch: Some(1578753025) };
        let mut alternate = winning.clone();
        alternate.date = "2020-01-11 14:30:26".into();
        let mut row = FileRow {
            id: 0, path: "photos/example.jpg".into(), name: "example.jpg".into(), size: 10,
            original: "".into(), modified_seconds: 0, modified_nanos: 0,
            status: "conflict".into(), selected: None, candidates: vec![winning, alternate],
            warning: None,
            refined_from_mtime: false,
        };
        assert!(row_matches(&row, "all", Some(4), ""));
        assert!(row_matches(&row, "conflict", Some(4), "example"));
        assert!(!row_matches(&row, "matched", Some(4), ""));
        assert!(!row_matches(&row, "all", Some(1), ""));
        row.candidates[0].precision = 0;
        row.candidates[1].precision = 0;
        assert!(row_matches(&row, "conflict", Some(0), ""));
        assert!(!row_matches(&row, "all", Some(1), ""));
        row.status = "unmatched".into();
        row.candidates.clear();
        assert!(!row_matches(&row, "all", Some(0), ""));
        assert!(row_matches(&row, "unmatched", None, ""));
        assert!(!row_matches(&row, "all", Some(4), ""));
    }
    #[test]
    fn mtime_refines_day_hour_and_minute_only_on_exact_prefix() {
        let date = Local.with_ymd_and_hms(2022, 6, 20, 13, 42, 17).single().unwrap().timestamp();
        let rule_candidate = |precision, date_str: &str| Candidate {
            rule_id: "x".into(), rule_name: "x".into(), source: "directory".into(),
            precision, priority: 1, date: date_str.into(),
            epoch: Some(Local.with_ymd_and_hms(2022, 6, 20, 12, 0, 0).single().unwrap().timestamp()),
        };
        let (v, yes) = refine_with_mtime(Some(rule_candidate(1, "2022-06-20 12:00:00")), date, 0, true);
        assert!(yes);
        assert_eq!(v.unwrap().date, "2022-06-20 13:42:17");
        let (v, yes) = refine_with_mtime(Some(rule_candidate(2, "2022-06-20 13:00:00")), date, 0, true);
        assert!(yes);
        assert_eq!(v.unwrap().precision, 2);
        let (_, yes) = refine_with_mtime(Some(rule_candidate(3, "2022-06-20 13:41:00")), date, 0, true);
        assert!(!yes);
        let (_, yes) = refine_with_mtime(Some(rule_candidate(1, "2022-06-21 12:00:00")), date, 0, true);
        assert!(!yes);
        let (_, yes) = refine_with_mtime(Some(rule_candidate(1, "2022-06-20 12:00:00")), date, 0, false);
        assert!(!yes);
        let (v, yes) = refine_with_mtime(Some(Candidate {
            rule_id: "s".into(), rule_name: "s".into(), source: "filename".into(),
            precision: 4, priority: 1,
            date: "2022-06-20 13:42:17".into(), epoch: Some(date),
        }), date, 123_000_000, true);
        assert!(yes);
        assert_eq!(v.unwrap().epoch, Some(date));
    }
    #[test]
    fn year_month_directories_match_with_month_precision() {
        let compiled = compile_rules(&default_rules()).unwrap();
        for (path, root) in [
            ("Photos/2024/03/example.PNG", "Photos"),
            ("Photos/2024/3/example.jpg", "Photos/2024"),
            ("Photos/2024/03/example.png", "Photos/2024/03"),
            ("Photos/2024/03/album/example.png", "Photos"),
        ] {
            let values = get_candidates(Path::new(path), Path::new(root), &compiled);
            let (status, chosen, _) = choose_candidates(&values);
            assert_eq!(status, "matched");
            let chosen = chosen.unwrap();
            assert_eq!(chosen.precision, 0);
            assert_eq!(chosen.rule_id, "directory-year-month");
            assert_eq!(chosen.date, "2024-03-01 12:00:00");
        }
        for path in [
            "Photos/2024/00/example.png",
            "Photos/2024/13/example.png",
            "Photos/2024/album/03/example.png",
            "Photos/year2024/03/example.png",
        ] {
            assert!(get_candidates(Path::new(path), Path::new("Photos"), &compiled).is_empty());
        }
        let values = get_candidates(Path::new("Photos/2024/03/20240320_143025.jpg"), Path::new("Photos"), &compiled);
        let chosen = choose_candidates(&values).1.unwrap();
        assert_eq!(chosen.precision, 4);
        assert_eq!(chosen.date, "2024-03-20 14:30:25");
        let values = get_candidates(Path::new("Photos/2024/03/2024-03-21/example.jpg"), Path::new("Photos"), &compiled);
        assert_eq!(choose_candidates(&values).1.unwrap().precision, 1);
        let values = get_candidates(Path::new("Photos/2024/03/2025/04/example.jpg"), Path::new("Photos"), &compiled);
        assert_eq!(choose_candidates(&values).1.unwrap().date, "2025-04-01 12:00:00");
    }

    #[cfg(windows)]
    #[test]
    fn windows_year_month_path() {
        let compiled = compile_rules(&default_rules()).unwrap();
        let values = get_candidates(Path::new(r"\Photos\2024\03\example.PNG"), Path::new(r"\Photos"), &compiled);
        assert_eq!(choose_candidates(&values).1.unwrap().date, "2024-03-01 12:00:00");
    }

    #[test]
    fn month_precision_refines_only_within_same_month_and_year() {
        let compiled = compile_rules(&default_rules()).unwrap();
        let values = get_candidates(Path::new("Photos/2024/03/example.png"), Path::new("Photos"), &compiled);
        let selected = choose_candidates(&values).1;
        let stamp = |year, month, day| Local.with_ymd_and_hms(year, month, day, 13, 42, 17).single().unwrap().timestamp();
        let (value, refined) = refine_with_mtime(selected.clone(), stamp(2024, 3, 20), 0, true);
        assert!(refined);
        let value = value.unwrap();
        assert_eq!(value.precision, 0);
        assert_eq!(value.date, "2024-03-20 13:42:17");
        for (time, enabled) in [(stamp(2024, 4, 20), true), (stamp(2025, 3, 20), true), (stamp(2024, 3, 20), false)] {
            let (value, refined) = refine_with_mtime(selected.clone(), time, 0, enabled);
            assert!(!refined);
            assert_eq!(value.unwrap().date, "2024-03-01 12:00:00");
        }
    }

    #[test]
    fn compact_hyphenated_seconds_rule() {
        let compiled = compile_rules(&default_rules()).unwrap();
        let path = Path::new("Web/2099-12-31/20991231-235959.png");
        let values = get_candidates(path, Path::new("Web"), &compiled);
        let (status, chosen, _) = choose_candidates(&values);
        assert_eq!(status, "matched");
        let selected = chosen.expect("seconds match");
        assert_eq!(selected.date, "2099-12-31 23:59:59");
        assert_eq!(selected.precision, 4);
    }

    #[test]
    fn highest_precision_wins() {
        let rules = default_rules();
        let compiled = compile_rules(&rules).unwrap();
        let path = Path::new("Web/2020-01-11/IMG_20200111_143025.jpg");
        let candidates = get_candidates(path, Path::new("Web"), &compiled);
        let (status, chosen, _) = choose_candidates(&candidates);
        assert_eq!(status, "matched");
        assert_eq!(chosen.unwrap().date, "2020-01-11 14:30:25");
    }
    #[test]
    fn directory_fallback() {
        let compiled = compile_rules(&default_rules()).unwrap();
        let candidates = get_candidates(Path::new("Web/2020-01-11/random.jpg"), Path::new("Web"), &compiled);
        let (_, chosen, _) = choose_candidates(&candidates);
        assert_eq!(chosen.unwrap().precision, 1);
    }
    #[test]
    fn invalid_dates_rejected() {
        assert!(parse_date("20201399", "%Y%m%d", 1).is_none());
        assert!(parse_date("20200230", "%Y%m%d", 1).is_none());
    }
    #[test]
    fn equal_priority_conflict() {
        let a = Candidate { rule_id: "a".into(),rule_name: "a".into(),source:"filename".into(),precision:4,priority:1,date:"2020-01-11 14:30:25".into(),epoch:Some(1) };
        let mut b = a.clone(); b.date = "2020-01-12 14:30:25".into();
        assert_eq!(choose_candidates(&[a,b]).0, "conflict");
    }
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_os::init())
        .setup(|app| {
            let rules_path = local_dir(app.handle()).map_err(std::io::Error::other)?.join("rules.json");
            let mut rules = fs::read(&rules_path).ok().and_then(|data| serde_json::from_slice::<Vec<Rule>>(&data).ok()).unwrap_or_else(default_rules);
            // Existing installations keep their personalized rules, while newly
            // shipped built-ins are added exactly once by stable rule ID.
            for builtin in default_rules() {
                if !rules.iter().any(|rule| rule.id == builtin.id) {
                    rules.push(builtin);
                }
            }
            let settings = fs::read(local_dir(app.handle()).map_err(std::io::Error::other)?.join("settings.json"))
                .ok().and_then(|data| serde_json::from_slice::<Settings>(&data).ok()).unwrap_or_default();
            app.manage(Arc::new(Runtime { files: Mutex::new(Vec::new()), root: Mutex::new(None), rules: Mutex::new(rules), settings: Mutex::new(settings), cancel: AtomicBool::new(false), operation_active: AtomicBool::new(false) }));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_scan, cancel_scan, get_files, get_result_counts, get_rules, save_rules, get_settings, save_settings, rematch,
            apply_changes, undo_operation, get_operations, export_report,
        ])
        .run(tauri::generate_context!())
        .expect("failed to start Photo Date Fixer");
}
