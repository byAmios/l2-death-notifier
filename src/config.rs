//! Настройки Telegram: чтение config.json при запуске и сохранение по кнопке
//! «Сохранить». Никакие другие файлы программа не создаёт и не изменяет.

use std::path::{Path, PathBuf};

use crate::win;

/// Устаревшая ручная область сканирования: пиксели клиентской области окна L2
/// отсчитываются от левого верхнего угла клиента. Используется только для
/// совместимости со старыми config.json (ключ `"HpRegion"`); новые области
/// сохраняются в [`ScanRegion`] (ключ `"scan_region"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudRegion {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Ручная область сканирования, привязанная к окну игры: координаты — доли
/// (0..1) от текущего размера клиентской области. В отличие от пиксельных
/// координат, доли не «съезжают» при изменении размера окна или масштаба
/// Windows (125%/150%): монитор пересчитывает их в пиксели при каждом скане.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanRegion {
    /// Заголовок окна, на котором выбрана область (пустой = любое окно).
    pub window_title: String,
    /// Левый верхний угол области — доли ширины/высоты клиента.
    pub rel_x: f64,
    pub rel_y: f64,
    /// Размер области — доли ширины/высоты клиента.
    pub rel_w: f64,
    pub rel_h: f64,
}

impl ScanRegion {
    /// Собирает область из пикселей клиентской области (выделение в редакторе).
    pub fn from_px(
        client_w: i32,
        client_h: i32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        window_title: &str,
    ) -> ScanRegion {
        let client_w = client_w.max(1);
        let client_h = client_h.max(1);
        let left = x.clamp(0, client_w);
        let top = y.clamp(0, client_h);
        // Обрезаем ПРЯМОУГОЛЬНИК по всем четырём сторонам. Простое
        // ограничение начала координат теряет корректное пересечение,
        // когда исходная область начинается левее/выше окна клиента.
        let right = x.saturating_add(w).clamp(0, client_w);
        let bottom = y.saturating_add(h).clamp(0, client_h);
        let cw = client_w as f64;
        let ch = client_h as f64;
        let rel_x = left as f64 / cw;
        let rel_y = top as f64 / ch;
        let rel_w = (right - left).max(0) as f64 / cw;
        let rel_h = (bottom - top).max(0) as f64 / ch;
        ScanRegion {
            window_title: window_title.to_string(),
            rel_x,
            rel_y,
            rel_w,
            rel_h,
        }
    }

    /// Пересчитывает область в пиксели под данный размер клиента.
    pub fn to_px(&self, client_w: i32, client_h: i32) -> (i32, i32, i32, i32) {
        let cw = client_w.max(1) as f64;
        let ch = client_h.max(1) as f64;
        let x = (self.rel_x * cw).round() as i32;
        let y = (self.rel_y * ch).round() as i32;
        let w = (self.rel_w * cw).round() as i32;
        let h = (self.rel_h * ch).round() as i32;
        (x, y, w, h)
    }

    /// Структурная корректность долей из config (без знания размера окна).
    pub fn fractions_valid(&self) -> bool {
        let ok = |v: f64| v.is_finite() && (0.0..=1.0).contains(&v);
        ok(self.rel_x)
            && ok(self.rel_y)
            && ok(self.rel_w)
            && ok(self.rel_h)
            && self.rel_w > 0.0
            && self.rel_h > 0.0
            && self.rel_x + self.rel_w <= 1.0 + 1e-9
            && self.rel_y + self.rel_h <= 1.0 + 1e-9
    }
}

#[derive(Debug, Clone)]
pub struct StartupConfig {
    pub token: String,
    pub chat_id: String,
    /// Ручная область сканирования, привязанная к окну (ключ `"scan_region"`).
    pub scan_region: Option<ScanRegion>,
    /// Устаревшая область в пикселях (ключ `"HpRegion"` старых config.json).
    pub hp_region: Option<HudRegion>,
    /// Детектор окна «Переподключение» (ключ `"EnableDisconnectDetection"`,
    /// по умолчанию true).
    pub enable_disconnect_detection: bool,
    /// Минимальный интервал между тревогами в секундах (ключ
    /// `"MinAlertIntervalSec"`, по умолчанию 300): защита от спама сообщений.
    pub min_alert_interval_sec: u32,
    /// Определение убийцы по области чата (ключ `"EnableKillerOcr"`,
    /// по умолчанию false): при выключенном флаге OCR не вызывается вовсе.
    pub enable_killer_ocr: bool,
    /// Область чата для OCR убийцы (ключ `"ChatRegion"`): те же доли
    /// клиентской области, что и у `"scan_region"`.
    pub chat_region: Option<ScanRegion>,
    /// Предпочтительный язык OCR убийцы (ключ `"OcrLanguage"`, по умолчанию
    /// `"Авто"`): `"Авто"` — авторежим (ru* → be* → uk* → en* → любой),
    /// `"Русский"`/`"English"` — принудительная семья языков. Старые
    /// конфиги с тегами `"ru"`/`"en"` тоже читаются (нормализация в ocr.rs).
    pub ocr_language: String,
    /// Путь, откуда реально загружены настройки (для подписи в интерфейсе).
    pub source: Option<PathBuf>,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            token: String::new(),
            chat_id: String::new(),
            scan_region: None,
            hp_region: None,
            enable_disconnect_detection: true,
            min_alert_interval_sec: 300,
            enable_killer_ocr: false,
            chat_region: None,
            ocr_language: "Авто".to_string(),
            source: None,
        }
    }
}

/// Ищет config.json рядом с exe, затем в текущей рабочей папке.
/// Файл только читается: значения попадают в память и предзаполняют поля.
pub fn load_startup_config() -> StartupConfig {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("config.json"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.join("config.json");
        if !candidates.iter().any(|c| c == &p) {
            candidates.push(p);
        }
    }
    // Сначала выбираем конфиг с распознанными данными/настройками.
    // Пустые/default-only и неизвестные legacy-конфиги сохраняем как fallback:
    // они не перекрывают второй config.json с рабочими настройками, но
    // остаются источником для сохранения, если являются единственным файлом.
    let mut fallback_config = None;
    for path in candidates {
        if let Some(mut cfg) = read_config(&path) {
            cfg.source = Some(path);
            if has_recognized_config_data(&cfg) {
                return cfg;
            }
            if fallback_config.is_none() {
                fallback_config = Some(cfg);
            }
        }
    }
    fallback_config.unwrap_or_default()
}

/// Есть ли в файле распознанные пользовательские данные, которые нужно
/// предпочесть пустому/default-only или содержащему только legacy-поля конфигу.
fn has_recognized_config_data(cfg: &StartupConfig) -> bool {
    !cfg.token.is_empty()
        || !cfg.chat_id.is_empty()
        || cfg.scan_region.is_some()
        || cfg.hp_region.is_some()
        || cfg.chat_region.is_some()
        || !cfg.enable_disconnect_detection
        || cfg.min_alert_interval_sec != 300
        || cfg.enable_killer_ocr
        || cfg.ocr_language != "Авто"
}

/// Сохраняет токен и Chat ID в config.json.
///
/// Если настройки уже были прочитаны из существующего файла (`current_source`),
/// обновляется именно он (остальные ключи файла сохраняются без изменений).
/// Иначе создаётся (или обновляется) `config.json` рядом с exe.
///
/// Возвращает путь к сохранённому файлу или текст ошибки без секретов.
pub fn save_settings(
    token: &str,
    chat_id: &str,
    current_source: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = match current_source {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    write_config(&path, token.trim(), chat_id.trim())
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Сохраняет Telegram credentials и интервал уведомлений одной атомарной
/// заменой config.json. UI не должен оставлять частично обновлённые настройки,
/// если второй отдельный write завершился бы ошибкой.
pub fn save_settings_with_interval(
    token: &str,
    chat_id: &str,
    sec: u32,
    current_source: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = match current_source {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    write_settings_with_interval(&path, token.trim(), chat_id.trim(), Some(sec))
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Сохраняет минимальный интервал между тревогами (сек) в config.json, ключ
/// `"MinAlertIntervalSec"`, не трогая остальные ключи (BotToken, ChatId и прочее).
pub fn save_min_alert_interval(sec: u32, current_source: Option<&Path>) -> Result<PathBuf, String> {
    let path = match current_source {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    write_min_alert_interval(&path, sec)
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Записывает/обновляет ключ `MinAlertIntervalSec` в JSON-объекте, сохраняя
/// остальные ключи (запись атомарная, как и у прочих сохранений).
fn write_min_alert_interval(path: &Path, sec: u32) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
        match value {
            serde_json::Value::Object(map) => map,
            _ => return Err("ожидался JSON-объект в корне файла".to_string()),
        }
    } else {
        serde_json::Map::new()
    };
    root.insert(
        "MinAlertIntervalSec".to_string(),
        serde_json::Value::from(sec),
    );
    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    write_json_atomic(path, &text)?;
    Ok(())
}

/// Записывает/убирает ключ `EnableKillerOcr` в JSON-объект, сохраняя
/// остальные ключи (запись атомарная, как и у прочих сохранений).
fn write_enable_killer_ocr(path: &Path, enabled: bool) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
        match value {
            serde_json::Value::Object(map) => map,
            _ => return Err("ожидался JSON-объект в корне файла".to_string()),
        }
    } else {
        serde_json::Map::new()
    };
    root.insert(
        "EnableKillerOcr".to_string(),
        serde_json::Value::from(enabled),
    );
    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    write_json_atomic(path, &text)?;
    Ok(())
}

/// Сохраняет (или убирает, если `region == None`) ручную область сканирования HP
/// в config.json, не трогая остальные ключи (BotToken, ChatId и прочее).
pub fn save_hp_region(
    region: Option<&HudRegion>,
    current_source: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = match current_source {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    write_hp_region(&path, region)
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Сохраняет (или убирает, если `region == None`) ручную область сканирования
/// в ключ `"scan_region"` config.json, не трогая остальные ключи. При записи
/// устаревший ключ `"HpRegion"` автоматически удаляется (миграция).
pub fn save_scan_region(
    region: Option<&ScanRegion>,
    current_source: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = match current_source {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    write_scan_region(&path, region)
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Сохраняет (или убирает, если `region == None`) область чата для OCR
/// убийцы в ключ `"ChatRegion"` config.json, не трогая остальные ключи
/// (BotToken, ChatId, scan_region и прочее).
pub fn save_chat_region(
    region: Option<&ScanRegion>,
    source: Option<&str>,
) -> Result<PathBuf, String> {
    let path = match source {
        Some(p) => PathBuf::from(p),
        None => default_config_path()?,
    };
    write_chat_region(&path, region)
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Сохраняет (или убирает, если `enabled == false`) флаг определения убийцы
/// в ключ `"EnableKillerOcr"` config.json, не трогая остальные ключи
/// (BotToken, ChatId и прочее) — по образцу `save_min_alert_interval`.
pub fn save_enable_killer_ocr(
    enabled: bool,
    current_source: Option<&Path>,
) -> Result<PathBuf, String> {
    let path = match current_source {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    write_enable_killer_ocr(&path, enabled)
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Сохраняет предпочтительный язык OCR убийцы в ключ `"OcrLanguage"`
/// config.json, не трогая остальные ключи (BotToken, ChatId и прочее) —
/// по образцу `save_chat_region`.
pub fn save_ocr_language(lang: &str, source: Option<&str>) -> Result<PathBuf, String> {
    let path = match source {
        Some(p) => PathBuf::from(p),
        None => default_config_path()?,
    };
    write_ocr_language(&path, lang)
        .map_err(|e| format!("Не удалось сохранить {}: {e}", path.display()))?;
    Ok(path)
}

/// Путь по умолчанию для нового config.json — папка с исполняемым файлом.
fn default_config_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Не удалось определить папку программы: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "Не удалось определить папку программы.".to_string())?;
    Ok(dir.join("config.json"))
}

static NEXT_TEMP_FILE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Строит уникальное имя временного файла в той же папке, что и цель.
/// PID различает параллельные процессы/сеансы Windows, sequence — параллельные
/// записи внутри одного процесса.
fn atomic_temp_path(path: &Path, pid: u32, sequence: u64) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "не удалось определить папку config.json".to_string())?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    Ok(parent.join(format!("{name}.{pid}.{sequence}.tmp")))
}

/// Атомарная запись JSON: сначала уникальный временный файл в той же папке,
/// затем замена целевого файла. На Windows замена — `MoveFileExW` с
/// MOVEFILE_REPLACE_EXISTING (`std::fs::rename` не гарантирует перезапись
/// существующего файла); на прочих платформах — `std::fs::rename`.
/// Уникальные имена не позволяют двум процессам затереть промежуточный файл
/// друг друга; читатели видят либо старый, либо полностью записанный новый JSON.
fn write_json_atomic(path: &Path, text: &str) -> Result<(), String> {
    let sequence = NEXT_TEMP_FILE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = atomic_temp_path(path, std::process::id(), sequence)?;
    std::fs::write(&tmp, text).map_err(|e| format!("ошибка записи временного файла: {e}"))?;
    let replaced = if cfg!(windows) {
        win::move_file_exw_replace(&tmp, path)
    } else {
        std::fs::rename(&tmp, path).map_err(|e| format!("ошибка замены файла: {e}"))
    };
    match replaced {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!("ошибка записи: {e}"))
        }
    }
}

/// Записывает BotToken и ChatId в JSON-объект, сохраняя остальные ключи.
/// Повреждённый (нечитаемый) существующий файл не перезаписывается.
fn write_config(path: &Path, token: &str, chat_id: &str) -> Result<(), String> {
    write_settings_with_interval(path, token, chat_id, None)
}

fn write_settings_with_interval(
    path: &Path,
    token: &str,
    chat_id: &str,
    interval_sec: Option<u32>,
) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
        match value {
            serde_json::Value::Object(map) => map,
            _ => return Err("ожидался JSON-объект в корне файла".to_string()),
        }
    } else {
        serde_json::Map::new()
    };

    root.insert(
        "BotToken".to_string(),
        serde_json::Value::String(token.to_string()),
    );
    root.insert(
        "ChatId".to_string(),
        serde_json::Value::String(chat_id.to_string()),
    );
    if let Some(sec) = interval_sec {
        root.insert(
            "MinAlertIntervalSec".to_string(),
            serde_json::Value::from(sec),
        );
    }

    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    write_json_atomic(path, &text)?;
    Ok(())
}

/// Записывает/убирает ключ `HpRegion` в JSON-объект, сохраняя остальные ключи.
fn write_hp_region(path: &Path, region: Option<&HudRegion>) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
        match value {
            serde_json::Value::Object(map) => map,
            _ => return Err("ожидался JSON-объект в корне файла".to_string()),
        }
    } else {
        serde_json::Map::new()
    };

    match region {
        Some(r) => {
            let mut m = serde_json::Map::new();
            m.insert("X".to_string(), serde_json::Value::from(r.x));
            m.insert("Y".to_string(), serde_json::Value::from(r.y));
            m.insert("W".to_string(), serde_json::Value::from(r.w));
            m.insert("H".to_string(), serde_json::Value::from(r.h));
            root.insert("HpRegion".to_string(), serde_json::Value::Object(m));
        }
        None => {
            root.remove("HpRegion");
        }
    }

    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    write_json_atomic(path, &text)?;
    Ok(())
}

/// Записывает/убирает ключ `scan_region` (и устаревший `HpRegion`) в
/// JSON-объект, сохраняя остальные ключи.
fn write_scan_region(path: &Path, region: Option<&ScanRegion>) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
        match value {
            serde_json::Value::Object(map) => map,
            _ => return Err("ожидался JSON-объект в корне файла".to_string()),
        }
    } else {
        serde_json::Map::new()
    };

    match region {
        Some(r) => {
            let frac = |v: f64| -> serde_json::Value {
                serde_json::Number::from_f64(v)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::from(0.0))
            };
            let mut m = serde_json::Map::new();
            m.insert(
                "WindowTitle".to_string(),
                serde_json::Value::String(r.window_title.clone()),
            );
            m.insert("RelX".to_string(), frac(r.rel_x));
            m.insert("RelY".to_string(), frac(r.rel_y));
            m.insert("RelW".to_string(), frac(r.rel_w));
            m.insert("RelH".to_string(), frac(r.rel_h));
            root.insert("scan_region".to_string(), serde_json::Value::Object(m));
            // Миграция: новая область заменяет устаревший ключ.
            root.remove("HpRegion");
        }
        None => {
            root.remove("scan_region");
            root.remove("HpRegion");
        }
    }

    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    write_json_atomic(path, &text)?;
    Ok(())
}

/// Записывает/убирает ключ `ChatRegion` в JSON-объект, сохраняя остальные
/// ключи. Формат долей — тот же, что у `scan_region` (WindowTitle, RelX/Y/W/H).
fn write_chat_region(path: &Path, region: Option<&ScanRegion>) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
        match value {
            serde_json::Value::Object(map) => map,
            _ => return Err("ожидался JSON-объект в корне файла".to_string()),
        }
    } else {
        serde_json::Map::new()
    };

    match region {
        Some(r) => {
            let frac = |v: f64| -> serde_json::Value {
                serde_json::Number::from_f64(v)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::from(0.0))
            };
            let mut m = serde_json::Map::new();
            m.insert(
                "WindowTitle".to_string(),
                serde_json::Value::String(r.window_title.clone()),
            );
            m.insert("RelX".to_string(), frac(r.rel_x));
            m.insert("RelY".to_string(), frac(r.rel_y));
            m.insert("RelW".to_string(), frac(r.rel_w));
            m.insert("RelH".to_string(), frac(r.rel_h));
            root.insert("ChatRegion".to_string(), serde_json::Value::Object(m));
        }
        None => {
            root.remove("ChatRegion");
        }
    }

    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    write_json_atomic(path, &text)?;
    Ok(())
}

/// Записывает/обновляет ключ `OcrLanguage` в JSON-объект, сохраняя остальные
/// ключи (запись атомарная, как и у прочих сохранений).
fn write_ocr_language(path: &Path, lang: &str) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
        match value {
            serde_json::Value::Object(map) => map,
            _ => return Err("ожидался JSON-объект в корне файла".to_string()),
        }
    } else {
        serde_json::Map::new()
    };
    root.insert(
        "OcrLanguage".to_string(),
        serde_json::Value::String(lang.to_string()),
    );
    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    write_json_atomic(path, &text)?;
    Ok(())
}

/// Разбирает ключ `HpRegion` из JSON-значения config.json.
fn parse_hp_region(value: &serde_json::Value) -> Option<HudRegion> {
    let obj = value.get("HpRegion")?;
    // Старые конфиги — внешние данные: не используем `as i32`, поскольку
    // большие i64 значения иначе обрежутся и незаметно переместят область.
    let to_i32 = |key: &str| {
        obj.get(key)
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
    };
    let x = to_i32("X")?;
    let y = to_i32("Y")?;
    let w = to_i32("W")?;
    let h = to_i32("H")?;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some(HudRegion { x, y, w, h })
}

/// Разбирает ключ `scan_region` из JSON-значения config.json. Некорректные
/// доли (вне 0..1, NaN, нулевые размеры) — область не загружается.
fn parse_scan_region(value: &serde_json::Value) -> Option<ScanRegion> {
    let obj = value.get("scan_region")?;
    let rel = |key: &str| obj.get(key).and_then(|v| v.as_f64());
    let region = ScanRegion {
        window_title: obj
            .get("WindowTitle")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        rel_x: rel("RelX")?,
        rel_y: rel("RelY")?,
        rel_w: rel("RelW")?,
        rel_h: rel("RelH")?,
    };
    if !region.fractions_valid() {
        return None;
    }
    Some(region)
}

/// Разбирает ключ `ChatRegion` из JSON-значения config.json — формат долей
/// тот же, что у `scan_region`. Некорректные доли — область не загружается.
fn parse_chat_region(value: &serde_json::Value) -> Option<ScanRegion> {
    let obj = value.get("ChatRegion")?;
    let rel = |key: &str| obj.get(key).and_then(|v| v.as_f64());
    let region = ScanRegion {
        window_title: obj
            .get("WindowTitle")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        rel_x: rel("RelX")?,
        rel_y: rel("RelY")?,
        rel_w: rel("RelW")?,
        rel_h: rel("RelH")?,
    };
    if !region.fractions_valid() {
        return None;
    }
    Some(region)
}

fn read_config(path: &Path) -> Option<StartupConfig> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    // Загружаем любой корректный JSON-объект, даже если в нём пока нет
    // известных приложению ключей. Это сохраняет путь к исходному файлу:
    // последующие записи смогут сохранить неизвестные/legacy-поля, а не
    // создать новый config.json поверх существующего.
    if !value.is_object() {
        return None;
    }

    let token = value
        .get("BotToken")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let chat_id = match value.get("ChatId") {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let scan_region = parse_scan_region(&value);
    let chat_region = parse_chat_region(&value);
    let hp_region = parse_hp_region(&value);
    // Флаг детектора дисконнекта: отсутствует или не-bool — по умолчанию true.
    let enable_disconnect_detection = value
        .get("EnableDisconnectDetection")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    // Флаг OCR убийцы: отсутствует или не-bool — по умолчанию false.
    let enable_killer_ocr = value
        .get("EnableKillerOcr")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // Минимальный интервал между тревогами: отсутствует/не-целое — по умолчанию 300.
    let min_alert_interval_sec = value
        .get("MinAlertIntervalSec")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(300);
    // Язык OCR: отсутствует/пустой/не-строка — по умолчанию «Авто».
    let ocr_language = value
        .get("OcrLanguage")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("Авто")
        .to_string();

    let token = if token.starts_with("PUT_") {
        String::new()
    } else {
        token
    };
    let chat_id = if chat_id.starts_with("PUT_") {
        String::new()
    } else {
        chat_id
    };

    Some(StartupConfig {
        token,
        chat_id,
        scan_region,
        hp_region,
        enable_disconnect_detection,
        min_alert_interval_sec,
        enable_killer_ocr,
        chat_region,
        ocr_language,
        source: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("l2dn-config-test-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.json")
    }

    fn cleanup(path: &Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn unknown_only_config_is_fallback_but_not_preferred_over_known_settings() {
        let unknown = StartupConfig {
            source: Some(PathBuf::from("legacy.json")),
            ..StartupConfig::default()
        };
        assert!(
            !has_recognized_config_data(&unknown),
            "unknown-only config should remain a fallback"
        );

        let with_token = StartupConfig {
            token: "123:ABC".into(),
            ..StartupConfig::default()
        };
        assert!(has_recognized_config_data(&with_token));

        let with_custom_preference = StartupConfig {
            enable_killer_ocr: true,
            ..StartupConfig::default()
        };
        assert!(has_recognized_config_data(&with_custom_preference));

        let with_region = StartupConfig {
            scan_region: Some(ScanRegion {
                window_title: String::new(),
                rel_x: 0.1,
                rel_y: 0.1,
                rel_w: 0.2,
                rel_h: 0.2,
            }),
            ..StartupConfig::default()
        };
        assert!(has_recognized_config_data(&with_region));
    }

    #[test]
    fn alert_interval_config_rejects_u32_overflow_without_wrapping() {
        let path = temp_config("interval-overflow");
        std::fs::write(
            &path,
            r#"{"BotToken":"1:A","ChatId":"2","MinAlertIntervalSec":4294967296}"#,
        )
        .unwrap();
        let cfg = read_config(&path).expect("credentials keep config valid");
        assert_eq!(cfg.min_alert_interval_sec, 300);

        std::fs::write(
            &path,
            r#"{"BotToken":"1:A","ChatId":"2","MinAlertIntervalSec":4294967295}"#,
        )
        .unwrap();
        let cfg = read_config(&path).expect("maximum u32 interval is valid");
        assert_eq!(cfg.min_alert_interval_sec, u32::MAX);
        cleanup(&path);
    }

    #[test]
    fn hp_region_rejects_coordinates_and_sizes_outside_i32_range() {
        let invalid = [
            r#"{"HpRegion":{"X":2147483648,"Y":0,"W":200,"H":50}}"#,
            r#"{"HpRegion":{"X":-2147483649,"Y":0,"W":200,"H":50}}"#,
            r#"{"HpRegion":{"X":0,"Y":0,"W":4294967296,"H":50}}"#,
            r#"{"HpRegion":{"X":0,"Y":0,"W":200,"H":-2147483649}}"#,
        ];
        for json in invalid {
            let value: serde_json::Value = serde_json::from_str(json).unwrap();
            assert!(
                parse_hp_region(&value).is_none(),
                "accepted invalid region: {json}"
            );
        }

        let valid: serde_json::Value =
            serde_json::from_str(r#"{"HpRegion":{"X":2147483647,"Y":-2147483648,"W":200,"H":50}}"#)
                .unwrap();
        assert_eq!(
            parse_hp_region(&valid),
            Some(HudRegion {
                x: i32::MAX,
                y: i32::MIN,
                w: 200,
                h: 50,
            })
        );
    }

    #[test]
    fn atomic_temp_paths_are_unique_per_process_and_write() {
        let path = Path::new("config.json");
        let a = atomic_temp_path(path, 100, 1).unwrap();
        let b = atomic_temp_path(path, 100, 2).unwrap();
        let c = atomic_temp_path(path, 101, 1).unwrap();

        assert_ne!(
            a, b,
            "parallel writes in one process need distinct temp files"
        );
        assert_ne!(a, c, "different processes need distinct temp files");
        assert_ne!(b, c, "PID and sequence together identify a temp file");
        assert_eq!(
            a.file_name().unwrap().to_string_lossy(),
            "config.json.100.1.tmp"
        );
    }

    #[test]
    fn creates_new_config_file() {
        let path = temp_config("create");
        assert!(!path.exists());
        write_config(&path, "123456:TEST", "987654321").unwrap();
        assert!(path.exists());
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.token, "123456:TEST");
        assert_eq!(cfg.chat_id, "987654321");
        assert!(cfg.scan_region.is_none());
        assert!(cfg.hp_region.is_none());
        cleanup(&path);
    }

    #[test]
    fn settings_with_interval_are_saved_in_one_config_update() {
        let path = temp_config("settings-atomic");
        std::fs::write(
            &path,
            r#"{ "LegacySection": { "Keep": true }, "MinAlertIntervalSec": 300 }"#,
        )
        .unwrap();

        save_settings_with_interval("42:ABC", "-10077", 75, Some(&path))
            .expect("all settings should be saved together");

        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["BotToken"], "42:ABC");
        assert_eq!(value["ChatId"], "-10077");
        assert_eq!(value["MinAlertIntervalSec"], 75);
        assert_eq!(value["LegacySection"]["Keep"], true);

        let cfg = read_config(&path).expect("saved config should load");
        assert_eq!(cfg.token, "42:ABC");
        assert_eq!(cfg.chat_id, "-10077");
        assert_eq!(cfg.min_alert_interval_sec, 75);
        cleanup(&path);
    }

    #[test]
    fn updates_credentials_and_keeps_other_keys() {
        let path = temp_config("update");
        std::fs::write(
            &path,
            r#"{"Hud":{"HpLowPercent":15},"BotToken":"old","ChatId":"1","OcrLanguage":"ru","HpRegion":{"X":10,"Y":20,"W":200,"H":40}}"#,
        )
        .unwrap();
        write_config(&path, "999:NEW", "-100777").unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["Hud"]["HpLowPercent"], 15);
        assert_eq!(value["OcrLanguage"], "ru");
        assert_eq!(value["BotToken"], "999:NEW");
        assert_eq!(value["ChatId"], "-100777");
        // Ручная область должна пережить сохранение учётных данных.
        assert_eq!(value["HpRegion"]["X"], 10);
        assert_eq!(value["HpRegion"]["W"], 200);
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.token, "999:NEW");
        assert_eq!(cfg.chat_id, "-100777");
        assert_eq!(
            cfg.hp_region,
            Some(HudRegion {
                x: 10,
                y: 20,
                w: 200,
                h: 40
            })
        );
        assert!(cfg.scan_region.is_none());
        cleanup(&path);
    }

    #[test]
    fn writes_and_removes_hp_region() {
        let path = temp_config("region");
        // Без области: файла нет -> создаётся только с HpRegion, учётные данные не теряются.
        write_hp_region(
            &path,
            Some(&HudRegion {
                x: 5,
                y: 7,
                w: 300,
                h: 50,
            }),
        )
        .unwrap();
        let cfg = read_config(&path).unwrap();
        assert!(cfg.token.is_empty() && cfg.chat_id.is_empty());
        assert_eq!(
            cfg.hp_region,
            Some(HudRegion {
                x: 5,
                y: 7,
                w: 300,
                h: 50
            })
        );

        // Сохранение учётных данных не затирает область.
        write_config(&path, "42:QQ", "777").unwrap();
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.token, "42:QQ");
        assert_eq!(
            cfg.hp_region,
            Some(HudRegion {
                x: 5,
                y: 7,
                w: 300,
                h: 50
            })
        );

        // Сброс области (None) убирает ключ, но оставляет остальное.
        write_hp_region(&path, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("HpRegion").is_none());
        assert_eq!(value["BotToken"], "42:QQ");
        let cfg = read_config(&path).unwrap();
        assert!(cfg.hp_region.is_none());
        cleanup(&path);
    }

    #[test]
    fn writes_and_reads_scan_region_with_migration() {
        let path = temp_config("scan-region");
        // Старый конфиг с устаревшей областью: новая запись мигрирует его.
        std::fs::write(
            &path,
            r#"{"BotToken":"1:A","ChatId":"2","HpRegion":{"X":15,"Y":0,"W":308,"H":160}}"#,
        )
        .unwrap();
        let region = ScanRegion {
            window_title: "Lineage II".into(),
            rel_x: 0.05,
            rel_y: 0.02,
            rel_w: 0.4,
            rel_h: 0.3,
        };
        write_scan_region(&path, Some(&region)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        // Устаревший ключ удалён, учётные данные целы.
        assert!(value.get("HpRegion").is_none());
        assert_eq!(value["BotToken"], "1:A");
        assert_eq!(value["scan_region"]["WindowTitle"], "Lineage II");

        let cfg = read_config(&path).unwrap();
        let sr = cfg.scan_region.clone().expect("область должна загрузиться");
        assert_eq!(sr.window_title, "Lineage II");
        assert!((sr.rel_w - 0.4).abs() < 1e-9);

        // Доли → пиксели типового окна.
        let (x, y, w, h) = sr.to_px(1920, 1080);
        assert_eq!((x, y, w, h), (96, 22, 768, 324));

        // Сброс убирает оба ключа, остальное оставляет.
        write_scan_region(&path, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("scan_region").is_none());
        assert!(value.get("HpRegion").is_none());
        assert_eq!(value["BotToken"], "1:A");
        cleanup(&path);
    }

    #[test]
    fn invalid_scan_region_fractions_are_rejected_without_discarding_config() {
        let path = temp_config("scan-invalid");
        std::fs::write(
            &path,
            r#"{ "BotToken":"1:A", "ChatId":"2", "scan_region":{"WindowTitle":"x","RelX":0.5,"RelY":0.5,"RelW":0,"RelH":0.2} }"#,
        )
        .unwrap();
        // Некорректная область игнорируется, но сам корректный JSON-объект
        // остаётся загруженным, чтобы последующие записи не потеряли его ключи.
        let cfg = read_config(&path).expect("credentials keep config valid");
        assert_eq!(cfg.token, "1:A");
        assert!(cfg.scan_region.is_none());
        cleanup(&path);
    }

    #[test]
    fn empty_and_unknown_config_objects_are_loaded_and_preserved() {
        let path = temp_config("unknown-only");
        std::fs::write(
            &path,
            r#"{ "LegacySection": { "KeepThis": true }, "UnknownOption": 17 }"#,
        )
        .unwrap();

        let cfg = read_config(&path).expect("valid config object must keep its source");
        assert!(cfg.token.is_empty());
        assert!(cfg.chat_id.is_empty());
        assert!(cfg.scan_region.is_none());

        // Обновление известных полей не должно удалять неизвестные/legacy-поля.
        write_config(&path, "123:ABC", "456").unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["LegacySection"]["KeepThis"], true);
        assert_eq!(value["UnknownOption"], 17);

        std::fs::write(&path, "{}").unwrap();
        let empty = read_config(&path).expect("empty object must retain its source path");
        assert!(
            !has_recognized_config_data(&empty),
            "empty config must be only a fallback, not shadow populated config"
        );

        std::fs::write(
            &path,
            r#"{ "EnableDisconnectDetection": true, "MinAlertIntervalSec": 300, "EnableKillerOcr": false, "OcrLanguage": "Авто" }"#,
        )
        .unwrap();
        let defaults = read_config(&path).expect("default-only object must retain its source path");
        assert!(
            !has_recognized_config_data(&defaults),
            "known default values must not outrank a populated config"
        );
        cleanup(&path);
    }

    #[test]
    fn scan_region_from_px_clips_negative_origin_to_actual_intersection() {
        let region = ScanRegion::from_px(640, 480, -10, -5, 100, 50, "Lineage II");
        assert!(region.fractions_valid());
        assert_eq!(region.to_px(640, 480), (0, 0, 90, 45));
    }

    #[test]
    fn scan_region_rejects_bounds_past_right_and_bottom_edges() {
        let outside_right = ScanRegion {
            window_title: String::new(),
            rel_x: 0.8,
            rel_y: 0.1,
            rel_w: 0.3,
            rel_h: 0.2,
        };
        let outside_bottom = ScanRegion {
            window_title: String::new(),
            rel_x: 0.1,
            rel_y: 0.8,
            rel_w: 0.2,
            rel_h: 0.3,
        };
        assert!(!outside_right.fractions_valid());
        assert!(!outside_bottom.fractions_valid());
    }

    #[test]
    fn scan_region_from_px_clips_size_to_client_bounds() {
        let region = ScanRegion::from_px(640, 480, 600, 450, 100, 100, "Lineage II");
        assert!(region.fractions_valid());
        let (x, y, w, h) = region.to_px(640, 480);
        assert!(x >= 0 && y >= 0);
        assert!(x + w <= 640, "right edge must stay within client");
        assert!(y + h <= 480, "bottom edge must stay within client");
        assert_eq!((x, y, w, h), (600, 450, 40, 30));
    }

    #[test]
    fn killer_ocr_keys_default_when_missing_and_roundtrip() {
        let path = temp_config("ocr-keys");
        // Ключи отсутствуют: EnableKillerOcr = false, ChatRegion = None.
        std::fs::write(&path, r#"{"BotToken":"1:A","ChatId":"2"}"#).unwrap();
        let cfg = read_config(&path).unwrap();
        assert!(!cfg.enable_killer_ocr);
        assert!(cfg.chat_region.is_none());

        // Запись флага и области чата не трогает учётные данные.
        write_enable_killer_ocr(&path, true).unwrap();
        let region = ScanRegion {
            window_title: "Lineage II".into(),
            rel_x: 0.1,
            rel_y: 0.6,
            rel_w: 0.5,
            rel_h: 0.25,
        };
        write_chat_region(&path, Some(&region)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["EnableKillerOcr"], true);
        assert_eq!(value["ChatRegion"]["WindowTitle"], "Lineage II");
        assert_eq!(value["ChatRegion"]["RelW"], 0.5);
        assert_eq!(value["BotToken"], "1:A");
        let cfg = read_config(&path).unwrap();
        assert!(cfg.enable_killer_ocr);
        let cr = cfg
            .chat_region
            .clone()
            .expect("область чата должна загрузиться");
        assert_eq!(cr.window_title, "Lineage II");
        assert!((cr.rel_h - 0.25).abs() < 1e-9);

        // Сброс области (None) убирает ключ, остальное оставляет.
        write_chat_region(&path, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("ChatRegion").is_none());
        assert_eq!(value["BotToken"], "1:A");
        assert_eq!(value["EnableKillerOcr"], true);
        let cfg = read_config(&path).unwrap();
        assert!(cfg.chat_region.is_none());
        cleanup(&path);
    }

    #[test]
    fn ocr_language_default_and_roundtrip() {
        let path = temp_config("ocr-lang");
        // Ключ отсутствует: ocr_language по умолчанию «Авто».
        std::fs::write(&path, r#"{"BotToken":"1:A","ChatId":"2"}"#).unwrap();
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.ocr_language, "Авто");

        // Запись языка не трогает остальные ключи.
        write_ocr_language(&path, "Русский").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["OcrLanguage"], "Русский");
        assert_eq!(value["BotToken"], "1:A");
        assert_eq!(value["ChatId"], "2");
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.ocr_language, "Русский");

        // Старый конфиг с тегом «ru» тоже читается (обратная совместимость).
        std::fs::write(&path, r#"{"OcrLanguage":"ru","BotToken":"1:A"}"#).unwrap();
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.ocr_language, "ru");

        // Пустая строка — тоже «Авто».
        std::fs::write(&path, r#"{"OcrLanguage":"","BotToken":"1:A"}"#).unwrap();
        let cfg = read_config(&path).unwrap();
        assert_eq!(cfg.ocr_language, "Авто");
        cleanup(&path);
    }

    #[test]
    fn settings_only_config_is_loaded_without_credentials_or_regions() {
        let path = temp_config("settings-only");
        std::fs::write(
            &path,
            r#"{ "EnableDisconnectDetection": false, "MinAlertIntervalSec": 45, "EnableKillerOcr": true, "OcrLanguage": "Русский" }"#,
        )
        .unwrap();

        let cfg = read_config(&path).expect("meaningful settings must keep the config");
        assert!(cfg.token.is_empty());
        assert!(cfg.chat_id.is_empty());
        assert!(!cfg.enable_disconnect_detection);
        assert_eq!(cfg.min_alert_interval_sec, 45);
        assert!(cfg.enable_killer_ocr);
        assert_eq!(cfg.ocr_language, "Русский");
        assert!(cfg.scan_region.is_none());
        assert!(cfg.chat_region.is_none());
        assert!(cfg.hp_region.is_none());

        cleanup(&path);
    }

    #[test]
    fn broken_json_is_not_overwritten() {
        let path = temp_config("broken");
        let original = "{ not valid json";
        std::fs::write(&path, original).unwrap();
        let err = write_config(&path, "1:ABC", "2").unwrap_err();
        assert!(!err.contains("1:ABC"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        cleanup(&path);
    }
}
