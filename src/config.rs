//! Настройки Telegram: чтение config.json при запуске и сохранение по кнопке
//! «Сохранить». Никакие другие файлы программа не создаёт и не изменяет.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct StartupConfig {
    pub token: String,
    pub chat_id: String,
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
        if let Some((token, chat_id)) = read_config(&path) {
            return StartupConfig {
                token,
                chat_id,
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

fn read_config(path: &Path) -> Option<(String, String)> {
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

    let token = if token.starts_with("PUT_") { String::new() } else { token };
    let chat_id = if chat_id.starts_with("PUT_") { String::new() } else { chat_id };
    if token.is_empty() && chat_id.is_empty() {
        return None;
    }
    Some((token, chat_id))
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
        let (token, chat_id) = read_config(&path).unwrap();
        assert_eq!(token, "123456:TEST");
        assert_eq!(chat_id, "987654321");
        cleanup(&path);
    }

    #[test]
    fn updates_credentials_and_keeps_other_keys() {
        let path = temp_config("update");
        std::fs::write(
            &path,
            r#"{"Hud":{"HpLowPercent":15},"BotToken":"old","ChatId":"1","OcrLanguage":"ru"}"#,
        )
        .unwrap();
        write_config(&path, "999:NEW", "-100777").unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["Hud"]["HpLowPercent"], 15);
        assert_eq!(value["OcrLanguage"], "ru");
        assert_eq!(value["BotToken"], "999:NEW");
        assert_eq!(value["ChatId"], "-100777");
        let (token, chat_id) = read_config(&path).unwrap();
        assert_eq!(token, "999:NEW");
        assert_eq!(chat_id, "-100777");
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
