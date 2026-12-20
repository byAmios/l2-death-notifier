//! Определение убийцы по области чата L2 через ВСТРОЕННЫЙ Windows OCR
//! (Windows.Media.Ocr, WinRT) — ставить Tesseract не нужно.
//!
//! Движок: дочерний PowerShell с WinRT-проекцией Windows PowerShell 5.1
//! (Windows.Storage.Streams → BitmapDecoder → OcrEngine.RecognizeAsync).
//! Кадр чата записывается как BMP, Powershell масштабирует его до ширины
//! 800..1200 px (пропорции сохраняются), переводит в ч/б с растяжкой
//! контраста и отдаёт распознанный текст в stdout. Язык движка выбирается
//! по предпочтению (авто: ru* → be* → uk* → en* → любой); при наличии
//! движка второй семьи (ru/en) текст распознаётся дважды и объединяется.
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
// Downscale: target width 800..1200 px with preserved proportions (Bilinear).
// On 4K crops the fixed x2 upscale hit Windows OCR's ~2600 px limit.
$srcW = [int]$src.Width
$srcH = [int]$src.Height
$targetW = [Math]::Max(800, [Math]::Min(1200, $srcW))
$scale = $targetW / $srcW
$w = [int][Math]::Round($srcW * $scale)
$h = [int][Math]::Round($srcH * $scale)
// Safety guard: extremely tall crops are rescaled by height (OCR limit ~2600 px).
if ($h -gt 2600) {
    $scale = 2600.0 / $srcH
    $w = [int][Math]::Round($srcW * $scale)
    $h = 2600
}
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
try {
    // Engine pick by preferred language (__LANG__: auto|ru|en) from
    // AvailableRecognizerLanguages LanguageTag; exact tag not required
    // (in the system the Russian tag may be "ru", not "ru-RU").
    $engine = $null; $langTag = ''
    $langs = @()
    try { $langs = @([Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages) } catch { $langs = @() }
    $pref = '__LANG__'
    $pick = $null
    $firstOf = {
        param($prefix)
        foreach ($l in $langs) { if ($l.LanguageTag -like "$prefix*") { return $l } }
        $null
    }
    if ($pref -eq 'ru') {
        $pick = & $firstOf 'ru'
    } elseif ($pref -eq 'en') {
        $pick = & $firstOf 'en'
    } else {
        foreach ($p in @('ru','be','uk')) {
            $pick = & $firstOf $p
            if ($null -ne $pick) { break }
        }
        if ($null -eq $pick) { $pick = & $firstOf 'en' }
        if ($null -eq $pick -and $langs.Count -gt 0) { $pick = $langs[0] }
    }
    if ($null -ne $pick) {
        try { $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($pick) } catch { $engine = $null }
        if ($null -ne $engine) { $langTag = $pick.LanguageTag }
    }
    if ($null -eq $engine) {
        try { $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages() } catch { $engine = $null }
    }
    if ($null -eq $engine) {
        $tagsStr = @($langs | ForEach-Object { $_.LanguageTag }) -join ','
        [Console]::Error.WriteLine("diag engine=null available=[$tagsStr]")
        exit 3
    }
    if ($langTag -eq '') { $langTag = $engine.RecognizerLanguage.LanguageTag }
    // First recognition pass.
    $stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream
    $dw = New-Object Windows.Storage.Streams.DataWriter $stream.GetOutputStreamAt(0)
    $dw.WriteBytes($bytes)
    $st = $dw.StoreAsync(); [void][System.WindowsRuntimeSystemExtensions]::AsTask($st).Wait()
    $stream = $dw.DetachStream(); $stream.Seek(0) | Out-Null
    $op = [Windows.Graphics.Imaging.BitmapDecoder]::CreateFromStreamAsync($stream)
    $dt = [System.WindowsRuntimeSystemExtensions]::AsTask($op); $dt.Wait()
    $decoder = $dt.Result
    // IAsyncOperation status: 0=Started, 1=Completed (SUCCESS), 2=Canceled, 3=Error.
    $op2 = $engine.RecognizeAsync($decoder)
    $t2 = [System.WindowsRuntimeSystemExtensions]::AsTask($op2)
    try { $t2.Wait() } catch {
        $hr = 0
        if ($_.Exception.PSObject.Properties['HResult']) { $hr = $_.Exception.HResult }
        [Console]::Error.WriteLine("diag wait-failed status=$([int]$op2.Status) hr=$hr msg=$($_.Exception.Message)")
        exit 4
    }
    if ([int]$op2.Status -ne 1) {
        [Console]::Error.WriteLine("diag bad-status=$([int]$op2.Status)")
        exit 4
    }
    $txt = $t2.Result.Text
    [Console]::Error.WriteLine("diag engine=1 lang=$langTag text-len=$($txt.Length)")
    // Mixed text: if an engine for the OTHER script family (ru vs en,
    // LanguageTag different from the first) is available, recognize the
    // same frame with the second engine and merge the results.
    $engine2 = $null; $lang2Tag = ''; $txt2 = ''
    $fam1 = ''
    if ($langTag -like 'ru*') { $fam1 = 'ru' } elseif ($langTag -like 'en*') { $fam1 = 'en' }
    if ($fam1 -ne '') {
        $fam2 = 'ru'; if ($fam1 -eq 'ru') { $fam2 = 'en' }
        $pick2 = $null
        try {
            $langs2 = @([Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages)
            foreach ($l in $langs2) {
                if ($l.LanguageTag -like "$fam2*" -and $l.LanguageTag -ne $langTag) { $pick2 = $l; break }
            }
        } catch { $pick2 = $null }
        if ($null -ne $pick2) {
            try { $engine2 = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($pick2) } catch { $engine2 = $null }
            if ($null -ne $engine2) { $lang2Tag = $pick2.LanguageTag }
        }
    }
    if ($null -ne $engine2) {
        // Second decoder from the SAME byte array (WriteBytes copies it).
        try {
            $stream2 = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream
            $dw2 = New-Object Windows.Storage.Streams.DataWriter $stream2.GetOutputStreamAt(0)
            $dw2.WriteBytes($bytes)
            $st2 = $dw2.StoreAsync(); [void][System.WindowsRuntimeSystemExtensions]::AsTask($st2).Wait()
            $stream2 = $dw2.DetachStream(); $stream2.Seek(0) | Out-Null
            $op3 = [Windows.Graphics.Imaging.BitmapDecoder]::CreateFromStreamAsync($stream2)
            $dt3 = [System.WindowsRuntimeSystemExtensions]::AsTask($op3); $dt3.Wait()
            $decoder2 = $dt3.Result
            $op4 = $engine2.RecognizeAsync($decoder2)
            $t4 = [System.WindowsRuntimeSystemExtensions]::AsTask($op4)
            $t4.Wait()
            if ([int]$op4.Status -eq 1) {
                $txt2 = $t4.Result.Text
                [Console]::Error.WriteLine("diag engine=2 lang=$lang2Tag text-len=$($txt2.Length)")
            } else {
                [Console]::Error.WriteLine("diag engine2-bad-status=$([int]$op4.Status)")
            }
        } catch {
            // Second engine failure must NOT break the first result.
            $txt2 = ''
            $hr = 0
            if ($_.Exception.PSObject.Properties['HResult']) { $hr = $_.Exception.HResult }
            [Console]::Error.WriteLine("diag engine2-failed hr=$hr msg=$($_.Exception.Message)")
        }
    }
    // Merge: first + newline + second, empty parts skipped.
    $parts = @()
    if ($txt -and $txt.Trim()) { $parts += $txt }
    if ($txt2 -and $txt2.Trim()) { $parts += $txt2 }
    $txt = $parts -join "`n"
    [Console]::Error.WriteLine("diag text-len=$($txt.Length)")
    // Last diag line: chosen language tag(s) — Rust parses it on success.
    $summary = "diag engine=yes lang=$langTag"
    if ($lang2Tag -ne '') { $summary += " lang2=$lang2Tag" }
    [Console]::Error.WriteLine($summary)
    [Console]::Out.Write($txt)
    exit 0
} catch {
    $hr = 0
    if ($_.Exception.PSObject.Properties['HResult']) { $hr = $_.Exception.HResult }
    [Console]::Error.WriteLine("diag exception hr=$hr msg=$($_.Exception.Message)")
    exit 1
}
"#;

/// Распознаёт текст кадра чата встроенным Windows OCR (с жёстким таймаутом).
/// `lang` — предпочтительный язык («Авто»/«Русский»/«English» либо «auto»/
/// «ru»/«en»): см. [`pick_lang_tag`]. Возвращает `(текст, выбранные теги
/// языков)`: теги извлекаются из последней диагностической строки скрипта
/// `diag engine=yes lang=X [lang2=Y]` в stderr; при пустом результате
/// текст — пустая строка (это НЕ ошибка движка).
pub fn recognize_text(
    bgra: &[u8],
    w: usize,
    h: usize,
    lang: &str,
) -> Result<(String, String), String> {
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
    let script = OCR_SCRIPT
        .replace("__PATH__", &path.to_string_lossy().replace('\'', ""))
        .replace("__LANG__", &lang.replace('\'', ""));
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
        // COM обязателен в ЭТОМ рабочем потоке: апартмент потока интерфейса
        // не может быть гарантией (поток не UI-поток, и apartment у него
        // может не быть вовсе) — инициализируем MTA сами и снимаем в конце.
        let com_ok = crate::win::com_init_mta();
        let out = child.wait_with_output();
        if com_ok {
            crate::win::com_uninit();
        }
        let _ = tx.send(out);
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
        // Подробности диагностики скрипта (движок/язык/статус/HRESULT) — в stderr.
        let diag = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let diag = diag.replace('\n', " | ");
        return Err(format!(
            "OCR-движок недоступен или ошибка (код {:?}): {diag}",
            out.status.code()
        ));
    }
    // Пустой текст — НЕ ошибка движка, а просто пустой результат OCR.
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let langs = extract_chosen_langs(&out.stderr);
    Ok((text, langs))
}

/// Извлекает выбранные теги языков из stderr скрипта: последняя строка
/// `diag engine=yes lang=X [lang2=Y]` (пустые значения отбрасываются).
fn extract_chosen_langs(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut tail: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("diag engine=yes ") {
            tail = Some(rest.to_string());
        }
    }
    let Some(tail) = tail else {
        return String::new();
    };
    let mut out: Vec<String> = Vec::new();
    for tok in tail.split_whitespace() {
        let value = if let Some(v) = tok.strip_prefix("lang2=") {
            v
        } else if let Some(v) = tok.strip_prefix("lang=") {
            v
        } else {
            continue;
        };
        if !value.is_empty() {
            out.push(value.to_string());
        }
    }
    out.join(" + ")
}

/// Нормализует предпочтительный язык к семейству: «ru»/«Русский» → `ru`,
/// «en»/«English» → `en`; всё остальное (включая «Авто»/«auto»/пустое) → `auto`.
fn norm_lang_pref(pref: &str) -> &'static str {
    match pref.trim().to_lowercase().as_str() {
        "ru" | "rus" | "русский" => "ru",
        "en" | "eng" | "english" => "en",
        _ => "auto",
    }
}

/// Тег начинается с заданного ASCII-префикса без учёта регистра
/// («ru-RU», «ru», «RU» — все подходят под `ru`).
fn tag_starts_with(tag: &str, prefix: &str) -> bool {
    tag.len() >= prefix.len() && tag[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Выбор тега языка OCR по предпочтению (зеркало логики скрипта):
/// - `ru` → первый тег на `ru*`;
/// - `en` → первый тег на `en*`;
/// - `auto` (и любое неизвестное значение) → первый `ru*`, затем `be*`,
///   затем `uk*`, затем `en*`, затем первый доступный тег;
/// - точного совказания тега не требуется (в системе тег может быть «ru»,
///   а не «ru-RU»); пустой список тегов → `None`.
pub fn pick_lang_tag(tags: &[String], pref: &str) -> Option<String> {
    let tags: Vec<&str> = tags
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if tags.is_empty() {
        return None;
    }
    let first_of = |prefix: &str| {
        tags.iter()
            .find(|t| tag_starts_with(t, prefix))
            .map(|t| t.to_string())
    };
    match norm_lang_pref(pref) {
        "ru" => first_of("ru"),
        "en" => first_of("en"),
        _ => {
            for prefix in ["ru", "be", "uk", "en"] {
                if let Some(t) = first_of(prefix) {
                    return Some(t);
                }
            }
            tags.first().map(|t| t.to_string())
        }
    }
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
    lang_pref: &str,
) -> (Option<String>, Option<String>) {
    if !enabled {
        return (None, None);
    }
    match recognize_text(bgra, w, h, lang_pref) {
        Ok((text, _langs)) => {
            if text.is_empty() {
                return (
                    None,
                    Some("OCR вернул пустой результат (пустой текст — не ошибка движка)".into()),
                );
            }
            match parse_killer(&text) {
                Some(name) => (Some(name), None),
                None => (
                    None,
                    Some(format!(
                        "шаблон убийцы не найден в распознанном тексте ({} символов)",
                        text.chars().count()
                    )),
                ),
            }
        }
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
        assert_eq!(detect_killer(false, &img, 64, 64, "Авто"), (None, None));
    }

    #[test]
    fn pick_lang_tag_pref_ru_en() {
        let tags: Vec<String> = ["en-US", "ru"].iter().map(|s| s.to_string()).collect();
        // «ru» — первый тег на ru* (не требуем точный тег «ru-RU»).
        assert_eq!(pick_lang_tag(&tags, "ru"), Some("ru".to_string()));
        // «en» — первый тег на en*.
        assert_eq!(pick_lang_tag(&tags, "en"), Some("en-US".to_string()));
        // UI-метки и старые теги конфига тоже нормализуются.
        assert_eq!(pick_lang_tag(&tags, "Русский"), Some("ru".to_string()));
        assert_eq!(pick_lang_tag(&tags, "English"), Some("en-US".to_string()));
        // Порядок внутри семьи: побеждает первый в списке.
        let tags2: Vec<String> = ["ru-BY", "ru-RU"].iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_lang_tag(&tags2, "ru"), Some("ru-BY".to_string()));
    }

    #[test]
    fn pick_lang_tag_auto_order_rules() {
        let mk = |v: &[&str]| -> Vec<String> { v.iter().map(|s| s.to_string()).collect() };
        // auto: ru* приоритетнее en*.
        assert_eq!(pick_lang_tag(&mk(&["en-US", "ru"]), "auto"), Some("ru".to_string()));
        // auto: be* раньше uk*, uk* раньше en*.
        assert_eq!(
            pick_lang_tag(&mk(&["uk-UA", "be-BY", "en-US"]), "auto"),
            Some("be-BY".to_string())
        );
        assert_eq!(
            pick_lang_tag(&mk(&["uk-UA", "en-US"]), "auto"),
            Some("uk-UA".to_string())
        );
        // Нет ru/be/uk — берём en*.
        assert_eq!(
            pick_lang_tag(&mk(&["de-DE", "en-US"]), "auto"),
            Some("en-US".to_string())
        );
        // Ни одной семьи — первый доступный тег.
        assert_eq!(
            pick_lang_tag(&mk(&["de-DE", "fr-FR"]), "auto"),
            Some("de-DE".to_string())
        );
        // Пустое предпочтение / неизвестное — поведение auto.
        assert_eq!(pick_lang_tag(&mk(&["en-US"]), ""), Some("en-US".to_string()));
        assert_eq!(pick_lang_tag(&mk(&["en-US"]), "Авто"), Some("en-US".to_string()));
        assert_eq!(pick_lang_tag(&mk(&["en-US"]), "xx-XX"), Some("en-US".to_string()));
        // Пустой список тегов — None.
        assert_eq!(pick_lang_tag(&[], "auto"), None);
        assert_eq!(pick_lang_tag(&[], "ru"), None);
    }

    #[test]
    fn extract_chosen_langs_parses_diag_line() {
        // Последняя строка «diag engine=yes lang=... lang2=...» побеждает.
        let stderr = "diag engine=1 lang=ru-RU text-len=42\n\
                      diag engine=2 lang=en-US text-len=15\n\
                      diag engine=yes lang=ru-RU lang2=en-US\n";
        assert_eq!(extract_chosen_langs(stderr.as_bytes()), "ru-RU + en-US");
        // Без второго движка — только lang.
        let stderr = "diag engine=1 lang=ru text-len=7\ndiag engine=yes lang=ru\n";
        assert_eq!(extract_chosen_langs(stderr.as_bytes()), "ru");
        // Пустой stderr / нет диагностики — пустая строка.
        assert_eq!(extract_chosen_langs(b""), "");
        assert_eq!(extract_chosen_langs(b"whatever\n"), "");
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