//! Настройки Telegram: чтение config.json при запуске и сохранение по кнопке
//! «Сохранить». Никакие другие файлы программа не создаёт и не изменяет.

use std::path::{Path, PathBuf};

/// Ручная область сканирования HUD в пикселях клиентской области окна L2.
/// Если задана, монитор захватывает и анализирует только эту область (вместо
/// авто-поиска в левом верхнем углу). Координаты отсчитываются от левого
/// верхнего угла клиентской области окна.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HudRegion {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Debug, Clone, Default)]
pub struct StartupConfig {
    pub token: String,
    pub chat_id: String,
    /// Ручная область сканирования HP (None = авто-поиск полосок).
    pub hp_region: Option<HudRegion>,
    /// Путь, откуда реально загружены настройки (для подписи в интерфейсе).
    pub source: Option<PathBuf>,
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
    for path in candidates {
        if let Some((token, chat_id, hp_region)) = read_config(&path) {
            return StartupConfig {
                token,
                chat_id,
                hp_region,
                source: Some(path),
            };
        }
    }
    StartupConfig::default()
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

/// Путь по умолчанию для нового config.json — папка с исполняемым файлом.
fn default_config_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Не удалось определить папку программы: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "Не удалось определить папку программы.".to_string())?;
    Ok(dir.join("config.json"))
}

/// Записывает BotToken и ChatId в JSON-объект, сохраняя остальные ключи.
/// Повреждённый (нечитаемый) существующий файл не перезаписывается.
fn write_config(path: &Path, token: &str, chat_id: &str) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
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

    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .map_err(|e| format!("ошибка формирования JSON: {e}"))?;
    text.push('\n');
    std::fs::write(path, text).map_err(|e| format!("ошибка записи: {e}"))?;
    Ok(())
}

/// Записывает/убирает ключ `HpRegion` в JSON-объект, сохраняя остальные ключи.
fn write_hp_region(path: &Path, region: Option<&HudRegion>) -> Result<(), String> {
    let mut root = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|e| format!("ошибка чтения: {e}"))?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("файл повреждён (некорректный JSON): {e}"))?;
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
    std::fs::write(path, text).map_err(|e| format!("ошибка записи: {e}"))?;
    Ok(())
}

/// Разбирает ключ `HpRegion` из JSON-значения config.json.
fn parse_hp_region(value: &serde_json::Value) -> Option<HudRegion> {
    let obj = value.get("HpRegion")?;
    let x = obj.get("X").and_then(|v| v.as_i64())? as i32;
    let y = obj.get("Y").and_then(|v| v.as_i64())? as i32;
    let w = obj.get("W").and_then(|v| v.as_i64())? as i32;
    let h = obj.get("H").and_then(|v| v.as_i64())? as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some(HudRegion { x, y, w, h })
}

fn read_config(path: &Path) -> Option<(String, String, Option<HudRegion>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;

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
    let hp_region = parse_hp_region(&value);

    let token = if token.starts_with("PUT_") { String::new() } else { token };
    let chat_id = if chat_id.starts_with("PUT_") { String::new() } else { chat_id };
    if token.is_empty() && chat_id.is_empty() && hp_region.is_none() {
        return None;
    }
    Some((token, chat_id, hp_region))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "l2dn-config-test-{}-{}",
            std::process::id(),
            name
        ));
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
    fn creates_new_config_file() {
        let path = temp_config("create");
        assert!(!path.exists());
        write_config(&path, "123456:TEST", "987654321").unwrap();
        assert!(path.exists());
        let (token, chat_id, region) = read_config(&path).unwrap();
        assert_eq!(token, "123456:TEST");
        assert_eq!(chat_id, "987654321");
        assert!(region.is_none());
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
        let (token, chat_id, region) = read_config(&path).unwrap();
        assert_eq!(token, "999:NEW");
        assert_eq!(chat_id, "-100777");
        assert_eq!(region, Some(HudRegion { x: 10, y: 20, w: 200, h: 40 }));
        cleanup(&path);
    }

    #[test]
    fn writes_and_removes_hp_region() {
        let path = temp_config("region");
        // Без области: файла нет -> создаётся только с HpRegion, учётные данные не теряются.
        write_hp_region(&path, Some(&HudRegion { x: 5, y: 7, w: 300, h: 50 })).unwrap();
        let (token, chat_id, region) = read_config(&path).unwrap();
        assert!(token.is_empty() && chat_id.is_empty());
        assert_eq!(region, Some(HudRegion { x: 5, y: 7, w: 300, h: 50 }));

        // Сохранение учётных данных не затирает область.
        write_config(&path, "42:QQ", "777").unwrap();
        let (token, _, region) = read_config(&path).unwrap();
        assert_eq!(token, "42:QQ");
        assert_eq!(region, Some(HudRegion { x: 5, y: 7, w: 300, h: 50 }));

        // Сброс области (None) убирает ключ, но оставляет остальное.
        write_hp_region(&path, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("HpRegion").is_none());
        assert_eq!(value["BotToken"], "42:QQ");
        let (_, _, region) = read_config(&path).unwrap();
        assert!(region.is_none());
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
