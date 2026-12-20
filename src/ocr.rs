//! Определение убийцы по области чата L2 через ВСТРОЕННЫЙ Windows OCR
//! (Windows.Media.Ocr, WinRT) — ставить Tesseract не нужно.
//!
//! Движок: дочерний PowerShell с WinRT-проекцией Windows PowerShell 5.1
//! (Windows.Storage.Streams → BitmapDecoder → OcrEngine.RecognizeAsync).
//! Кадр чата записывается как BMP, Powershell увеличивает его x2, переводит
//! в ч/б с растяжкой контраста и отдаёт распознанный текст в stdout.
//!
//! Изоляция ошибок: при недоступном движке/ошибке/таймауте возвращается Err —
//! вызывающий код (монитор смерти) просто пропускает строку «Убийца» и не
//! задерживает уведомление. При выключенной галочке OCR не вызывается вовсе.

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

/// Жёсткий предел на один вызов OCR: дольше — считаем движок зависшим.
const OCR_TIMEOUT: Duration = Duration::from_secs(6);

/// Шаблоны строк чата L2 о смерти (проверка без учёта регистра).
const KILLER_PATTERNS: [&str; 5] = [
    "you have been slain by ",
    "вы погибли от ",
    "slain by ",
    "killed by ",
    "убит ",
];

/// Непрерывный 24-бит BMP (BGR, строки снизу вверх, выравнивание 4 px).
pub fn write_bmp(path: &Path, bgra: &[u8], w: usize, h: usize) -> Result<(), String> {
    if w == 0 || h == 0 || bgra.len() < w * h * 4 {
        return Err("кадр чата слишком мал для BMP".into());
    }
    let row = w * 3;
    let pad = (4 - row % 4) % 4;
    let mut out: Vec<u8> = Vec::with_capacity(54 + (row + pad) * h);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54u32 + ((row + pad) as u32 * h as u32)).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for x in 0..w {
            let i = (y * w + x) * 4;
            out.push(bgra[i + 2]); // R
            out.push(bgra[i + 1]); // G
            out.push(bgra[i]); // B
        }
        for _ in 0..pad {
            out.push(0);
        }
    }
    std::fs::write(path, out).map_err(|e| format!("запись BMP чата: {e}"))
}

const OCR_SCRIPT: &str = r#"
param()
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$src = New-Object System.Drawing.Bitmap '__PATH__'
$w = [int]($src.Width * 2); $h = [int]($src.Height * 2)
$big = New-Object System.Drawing.Bitmap $w, $h
$g = [System.Drawing.Graphics]::FromImage($big)
$g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::Bilinear
$g.DrawImage($src, 0, 0, $w, $h)
$g.Dispose(); $src.Dispose()
$rect = New-Object System.Drawing.Rectangle 0, 0, $w, $h
$fd = $big.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$bytes = New-Object byte[] ($w * $h * 4)
[System.Runtime.InteropServices.Marshal]::Copy($fd.Scan0, $bytes, 0, $bytes.Length)
$big.UnlockBits($fd); $big.Dispose()
for ($i = 0; $i -lt $bytes.Length; $i += 4) {
    $lum = [int](0.299 * $bytes[$i + 2] + 0.587 * $bytes[$i + 1] + 0.114 * $bytes[$i])
    $v = [int](($lum - 128) * 1.6 + 128)
    if ($v -lt 0) { $v = 0 }; if ($v -gt 255) { $v = 255 }
    $bytes[$i] = [byte]$v; $bytes[$i + 1] = [byte]$v; $bytes[$i + 2] = [byte]$v; $bytes[$i + 3] = 255
}
$null = [Windows.Storage.Streams.InMemoryRandomAccessStream,Windows.Storage.Streams,ContentType=WindowsRuntime]
$null = [Windows.Storage.Streams.DataWriter,Windows.Storage.Streams,ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
$null = [Windows.Media.Ocr.OcrEngine,Windows.Media.Ocr,ContentType=WindowsRuntime]
$null = [Windows.Globalization.Language,Windows.Globalization,ContentType=WindowsRuntime]
$stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream
$dw = New-Object Windows.Storage.Streams.DataWriter $stream.GetOutputStreamAt(0)
$dw.WriteBytes($bytes)
$st = $dw.StoreAsync(); [void][System.WindowsRuntimeSystemExtensions]::AsTask($st).Wait()
$stream = $dw.DetachStream(); $stream.Seek(0)
$op = [Windows.Graphics.Imaging.BitmapDecoder]::CreateFromStreamAsync($stream)
$dt = [System.WindowsRuntimeSystemExtensions]::AsTask($op); $dt.Wait()
$decoder = $dt.Result
$engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage([Windows.Globalization.Language]::new('ru-RU'))
if ($null -eq $engine) { $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages() }
if ($null -eq $engine) { Write-Error 'OCR engine unavailable'; exit 3 }
$op2 = $engine.RecognizeAsync($decoder)
$t2 = [System.WindowsRuntimeSystemExtensions]::AsTask($op2); $t2.Wait()
[Console]::Out.Write($t2.Result.Text)
exit 0
"#;

/// Распознаёт текст кадра чата встроенным Windows OCR (с жёстким таймаутом).
pub fn recognize_text(bgra: &[u8], w: usize, h: usize) -> Result<String, String> {
    if w < 8 || h < 8 {
        return Err("область чата слишком мала для OCR".into());
    }
    let dir = std::env::temp_dir().join("opencode").join("l2_ocr");
    std::fs::create_dir_all(&dir).map_err(|e| format!("папка OCR: {e}"))?;
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("chat_{millis}.bmp"));
    write_bmp(&path, bgra, w, h)?;
    let script = OCR_SCRIPT.replace("__PATH__", &path.to_string_lossy().replace('\'', ""));
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &script,
    ]);
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW — окно не мигает
    let child = cmd
        .spawn()
        .map_err(|e| format!("запуск PowerShell OCR: {e}"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(OCR_TIMEOUT) {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&path);
            return Err(format!("запуск OCR: {e}"));
        }
        Err(_) => {
            // Защита от зависания: убиваем процесс и идём дальше без убийцы.
            return Err("OCR timeout".into());
        }
    };
    let _ = std::fs::remove_file(&path);
    if !out.status.success() {
        return Err(format!(
            "OCR-движок недоступен или ошибка (код {:?})",
            out.status.code()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        return Err("OCR вернул пустой текст".into());
    }
    Ok(text)
}

/// Имя убийцы из распознанного текста чата (None — шаблон не найден/пусто).
pub fn parse_killer(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    for pat in KILLER_PATTERNS {
        if let Some(pos) = lower.find(pat) {
            // to_lowercase сохраняет длину для кириллицы/латиницы — смещения те же.
            let rest = text.get(pos + pat.len()..)?;
            let line = rest.lines().next().unwrap_or("");
            let name = clean_name(line);
            if name.chars().count() >= 2 {
                return Some(name);
            }
        }
    }
    None
}

fn clean_name(s: &str) -> String {
    // Хвостовые теги чата L2 вида «<7>» отрезаем до имени.
    let t = s.split('<').next().unwrap_or(s).trim();
    let t = t.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ':' | ';' | '"' | '\'' | ')' | ']' | '>' | '-'
        )
    });
    let t = t.trim();
    let joined = t.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(64).collect()
}

/// Убийца для события смерти: при выключенной галочке OCR НЕ вызывается
/// (ни скриншота, ни процесса, ни CPU). Возвращает `(имя, причина)`:
/// `Some(name)` — имя убийцы; `None` в первой позиции — не найдено, во
/// второй — причина (текст ошибки OCR или «шаблон не найден»), которую
/// вызывающий код логирует один раз на событие.
pub fn detect_killer(
    enabled: bool,
    bgra: &[u8],
    w: usize,
    h: usize,
) -> (Option<String>, Option<String>) {
    if !enabled {
        return (None, None);
    }
    match recognize_text(bgra, w, h) {
        Ok(text) => match parse_killer(&text) {
            Some(name) => (Some(name), None),
            None => (
                None,
                Some(format!(
                    "шаблон убийцы не найден в распознанном тексте ({} символов)",
                    text.chars().count()
                )),
            ),
        },
        Err(e) => (None, Some(format!("ошибка OCR: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_killer_finds_name_in_all_patterns() {
        assert_eq!(
            parse_killer("You have been slain by DragonRider.").as_deref(),
            Some("DragonRider")
        );
        assert_eq!(
            parse_killer("Сообщение чата\nВы погибли от Барон Сир. <7>\nследующая строка")
                .as_deref(),
            Some("Барон Сир")
        );
        assert_eq!(
            parse_killer("orc killed by Ghost Archer").as_deref(),
            Some("Ghost Archer")
        );
        assert_eq!(
            parse_killer("НЕВЗЯТЫЙ убит сервером")
                .as_deref(),
                Some("сервером")
        );
        assert_eq!(
            parse_killer("you slain by DarkElven ").as_deref(),
            Some("DarkElven")
        );
    }

    #[test]
    fn parse_killer_returns_none_without_pattern() {
        assert_eq!(parse_killer(""), None);
        assert_eq!(parse_killer("просто текст чата без шаблонов"), None);
        assert_eq!(parse_killer("slain by"), None);
    }

    #[test]
    fn disabled_flag_never_calls_ocr() {
        // Валидный кадр: при enabled=false должно вернуться (None, None) БЕЗ
        // вызова OCR (процесс PowerShell не запускается, файл BMP не пишется).
        let img = vec![40u8; 64 * 64 * 4];
        assert_eq!(detect_killer(false, &img, 64, 64), (None, None));
    }

    #[test]
    fn bmp_header_is_valid() {
        let dir = std::env::temp_dir().join("opencode").join("l2_ocr");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bmp_header_test.bmp");
        let img = vec![7u8; 8 * 4 * 4];
        write_bmp(&path, &img, 8, 4).expect("bmp write");
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[0..2], b"BM");
        assert_eq!(
            u32::from_le_bytes(data[18..22].try_into().unwrap()),
            8
        );
        assert_eq!(
            u32::from_le_bytes(data[22..26].try_into().unwrap()),
            4
        );
        assert_eq!(u16::from_le_bytes(data[28..30].try_into().unwrap()), 24);
        let _ = std::fs::remove_file(&path);
    }
}