//! Автозапуск L2 Death Notifier при входе в Windows в свёрнутом режиме.
//!
//! Единственное, что здесь пишется, — строковое значение в
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. Оно создаётся или
//! удаляется только по действию пользователя (галочка в окне программы).
//! Другие ключи и значения реестра не затрагиваются.

#![allow(
    non_snake_case,
    clippy::missing_safety_doc,
    clippy::upper_case_acronyms
)]

use std::ffi::c_void;
use std::path::Path;
use std::ptr::null_mut;

type HKEY = *mut c_void;
type LSTATUS = i32;

/// Аргумент командной строки: стартовать сразу в трее, не показывая окно.
pub const STARTUP_ARG: &str = "--minimized";

const HKEY_CURRENT_USER: HKEY = 0x8000_0001u32 as i32 as isize as HKEY;
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "L2DeathNotifier";

const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const ERROR_SUCCESS: LSTATUS = 0;
const ERROR_FILE_NOT_FOUND: LSTATUS = 2;
const ERROR_INVALID_DATA: LSTATUS = 13;

/// Разумный предел для строки автозапуска (путь к exe + аргумент).
const MAX_VALUE_BYTES: u32 = 32 * 1024;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(
        hKey: HKEY,
        lpSubKey: *const u16,
        ulOptions: u32,
        samDesired: u32,
        phkResult: *mut HKEY,
    ) -> LSTATUS;
    fn RegCreateKeyExW(
        hKey: HKEY,
        lpSubKey: *const u16,
        reserved: u32,
        lpClass: *mut u16,
        options: u32,
        samDesired: u32,
        security_attributes: *const c_void,
        phkResult: *mut HKEY,
        disposition: *mut u32,
    ) -> LSTATUS;
    fn RegQueryValueExW(
        hKey: HKEY,
        lpValueName: *const u16,
        lpReserved: *mut u32,
        lpType: *mut u32,
        lpData: *mut u8,
        lpcbData: *mut u32,
    ) -> LSTATUS;
    fn RegSetValueExW(
        hKey: HKEY,
        lpValueName: *const u16,
        reserved: u32,
        dwType: u32,
        lpData: *const u8,
        cbData: u32,
    ) -> LSTATUS;
    fn RegDeleteValueW(hKey: HKEY, lpValueName: *const u16) -> LSTATUS;
    fn RegCloseKey(hKey: HKEY) -> LSTATUS;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Команда для реестра: путь к exe в кавычках (может содержать пробелы)
/// и аргумент `--minimized`, чтобы при входе в Windows окно не показывалось.
pub fn command_line_for(path: &Path) -> String {
    format!("\"{}\" {}", path.display(), STARTUP_ARG)
}

/// Команда автозапуска для текущего исполняемого файла.
pub fn command_line() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|_| "Не удалось определить путь к программе для автозапуска.".to_string())?;
    Ok(command_line_for(&exe))
}

fn normalize(s: &str) -> String {
    s.trim().to_lowercase()
}

/// Сравнение без учёта регистра (буквы диска и пути в Windows могут
/// отличаться регистром). Лишние пробелы по краям не считаются значимыми.
fn commands_match(stored: &str, expected: &str) -> bool {
    normalize(stored) == normalize(expected)
}

/// Читает строковое значение из ветки Run текущего пользователя.
/// Возвращает None, если значения нет, оно другого типа или прочитать не удалось.
fn query_value(name: &str) -> Option<String> {
    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(name);
    let mut key: HKEY = null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }

    let mut kind: u32 = 0;
    let mut size: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            key,
            value_name.as_ptr(),
            null_mut(),
            &mut kind,
            null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS
        || (kind != REG_SZ && kind != REG_EXPAND_SZ)
        || size == 0
        || size > MAX_VALUE_BYTES
        || !size.is_multiple_of(2)
    {
        unsafe { RegCloseKey(key) };
        return None;
    }

    let mut bytes = vec![0u8; size as usize];
    let mut read_size = size;
    let status = unsafe {
        RegQueryValueExW(
            key,
            value_name.as_ptr(),
            null_mut(),
            &mut kind,
            bytes.as_mut_ptr(),
            &mut read_size,
        )
    };
    unsafe { RegCloseKey(key) };
    if status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }

    // Реестр мог вернуть больше/меньше байт, чем ожидалось, — берём только целые UTF-16.
    let valid = (read_size as usize).min(bytes.len()) & !1usize;
    let mut units = Vec::with_capacity(valid / 2);
    for chunk in bytes[..valid].as_chunks::<2>().0 {
        let unit = u16::from_le_bytes([chunk[0], chunk[1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16(&units).ok()
}

/// Записывает строковое значение REG_SZ в ветку Run текущего пользователя.
fn write_value(name: &str, value: &str) -> Result<(), LSTATUS> {
    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(name);
    let mut key: HKEY = null_mut();
    // Run — стандартный ключ Windows, но в новых/очищенных профилях его
    // может ещё не быть. Создаём только этот подраздел и открываем его
    // с минимально необходимым правом записи значения.
    let mut disposition = 0u32;
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            null_mut(),
            0,
            KEY_SET_VALUE,
            null_mut(),
            &mut key,
            &mut disposition,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(status);
    }

    let data: Vec<u8> = value
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    let result = if data.len() > MAX_VALUE_BYTES as usize {
        Err(ERROR_INVALID_DATA)
    } else {
        let status = unsafe {
            RegSetValueExW(
                key,
                value_name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr(),
                data.len() as u32,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(status)
        }
    };
    unsafe { RegCloseKey(key) };
    result
}

/// Удаляет значение из ветки Run. Отсутствие ветки или значения — не ошибка.
fn delete_value(name: &str) -> Result<(), LSTATUS> {
    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(name);
    let mut key: HKEY = null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(status);
    }
    let status = unsafe { RegDeleteValueW(key, value_name.as_ptr()) };
    unsafe { RegCloseKey(key) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(status)
    }
}

/// Включён ли автозапуск именно для текущего расположения программы.
/// Если в реестре осталась старая команда (программу перенесли), вернёт false.
pub fn is_enabled() -> bool {
    let Ok(expected) = command_line() else {
        return false;
    };
    query_value(VALUE_NAME)
        .map(|stored| commands_match(&stored, &expected))
        .unwrap_or(false)
}

/// Включает автозапуск: записывает команду с `--minimized` в
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\L2DeathNotifier`.
pub fn enable() -> Result<(), String> {
    let command = command_line()?;
    write_value(VALUE_NAME, &command).map_err(|code| {
        format!("Не удалось включить автозапуск: ошибка реестра Windows (код {code}).")
    })
}

/// Отключает автозапуск: удаляет значение `L2DeathNotifier` из ветки Run.
/// Если значения уже нет — считается успехом.
pub fn disable() -> Result<(), String> {
    delete_value(VALUE_NAME).map_err(|code| {
        format!("Не удалось отключить автозапуск: ошибка реестра Windows (код {code}).")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Страховка: тестовое значение удаляется из реестра даже при падении проверки.
    struct TestValue {
        name: String,
    }

    impl TestValue {
        fn new() -> Self {
            let name = format!("L2DeathNotifierTest-{}", std::process::id());
            let _ = delete_value(&name);
            Self { name }
        }
    }

    impl Drop for TestValue {
        fn drop(&mut self) {
            let _ = delete_value(&self.name);
        }
    }

    #[test]
    fn command_line_quotes_path_and_adds_minimized_flag() {
        let path = Path::new(r"C:\Program Files\L2 Death Notifier\L2DeathNotifier.exe");
        assert_eq!(
            command_line_for(path),
            r#""C:\Program Files\L2 Death Notifier\L2DeathNotifier.exe" --minimized"#
        );
    }

    #[test]
    fn command_comparison_ignores_case_and_outer_spaces() {
        let expected = command_line_for(Path::new(r"C:\Tools\L2\L2DeathNotifier.exe"));
        let stored = r#"  "c:\tools\l2\l2deathnotifier.exe" --MINIMIZED  "#;
        assert!(commands_match(stored, &expected));
        assert!(!commands_match(
            r#""C:\Tools\L2\L2DeathNotifier.exe""#,
            &expected
        ));
        assert!(!commands_match(
            r#""C:\Other\L2DeathNotifier.exe" --minimized"#,
            &expected
        ));
    }

    #[test]
    fn registry_roundtrip_uses_only_test_value_name() {
        let test = TestValue::new();
        assert!(query_value(&test.name).is_none());

        let sample = r#""C:\Temp\L2 Death Notifier\L2DeathNotifier.exe" --minimized"#;
        write_value(&test.name, sample).expect("запись тестового значения REG_SZ");
        assert_eq!(query_value(&test.name).as_deref(), Some(sample));
        assert!(commands_match(
            &query_value(&test.name).unwrap(),
            &sample.to_uppercase()
        ));

        // Повторная запись перезаписывает значение.
        write_value(&test.name, sample).expect("перезапись тестового значения");
        assert_eq!(query_value(&test.name).as_deref(), Some(sample));

        delete_value(&test.name).expect("удаление тестового значения");
        assert!(query_value(&test.name).is_none());
        // Повторное удаление отсутствующего значения — успех.
        delete_value(&test.name).expect("повторное удаление не ошибка");
    }
}
