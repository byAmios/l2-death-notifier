//! Определение убийцы по области чата L2 через ВСТРОЕННЫЙ Windows OCR
//! (Windows.Media.Ocr, WinRT) с fallback на Tesseract.
//!
//! Движок: дочерний PowerShell с WinRT-проекцией Windows PowerShell 5.1
//! (Windows.Storage.Streams → BitmapDecoder → OcrEngine.RecognizeAsync).
//! Кадр чата записывается как BMP, Powershell масштабирует его до ширины
//! 800..1200 px (пропорции сохраняются), переводит в ч/б с растяжкой
//! контраста и отдаёт распознанный текст в stdout.
//!
//! Порядок создания движка (зеркалится в [`pick_lang_tag`]):
//! СНАЧАЛА AvailableRecognizerLanguages → сбор тегов; затем кандидаты по
//! предпочтению (auto: ru* → be* → uk* → en* → любой; ru: ru* первыми,
//! затем остальные; en: en* первыми, затем остальные); для каждого
//! кандидата — явное [Windows.Globalization.Language]::new($tag) +
//! TryCreateFromLanguage; null/исключение → HRESULT в stderr-диагностику и
//! СЛЕДУЮЩИЙ кандидат; только если ВСЕ кандидаты не сработали —
//! TryCreateFromUserProfileLanguages (последняя надежда), и лишь затем
//! выход с кодом 3. При наличии движка второй семьи (ru/en) текст
//! распознаётся дважды и объединяется.
//!
//! Если Windows OCR полностью недоступен (движок не создан / исключение /
//! таймаут) и Tesseract установлен — распознавание повторяется через
//! Tesseract ([`recognize_via_tesseract`]); результат помечается fallback'ом
//! для UI («Использован fallback: Tesseract»).
//!
//! Карта кодов выхода скрипта (согласована с разбором в [`recognize_text`]):
//! 0 — успех (текст в stdout, итоговая строка `diag engine=yes lang=…`);
//! 1 — необработанное исключение (`diag exception hr=…`). Это код ВЫХОДА,
//!     а НЕ AsyncStatus.Completed: Completed=1 проверяется отдельно для
//!     RecognizeAsync внутри скрипта и успехом процесса НЕ является;
//! 3 — движок не создан ни на одном языке (все кандидаты + профильный
//!     fallback не сработали);
//! 4 — ошибка состояния/ожидания RecognizeAsync (status≠1,
//!     `diag wait-failed` / `diag bad-status`).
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
# Диагностика окружения: версия PowerShell и апартмент потока (STA/MTA).
# WinRT инициализируется в ЭТОМ дочернем процессе сам (UI-поток приложения
# к нему отношения не имеет); апартмент виден в отчёте теста OCR.
[Console]::Error.WriteLine("diag ps=$($PSVersionTable.PSVersion) apartment=$([System.Threading.Thread]::CurrentThread.ApartmentState)")
try {
    Add-Type -AssemblyName System.Drawing
    # WinRT-мост AsTask живёт в System.Runtime.WindowsRuntime; в Windows
    # PowerShell 5.1 его нужно загрузить явно, иначе [System.WindowsRuntimeSystemExtensions]
    # не находится (и весь OCR падает с исключением).
    Add-Type -AssemblyName System.Runtime.WindowsRuntime
    $src = New-Object System.Drawing.Bitmap '__PATH__'
    # Downscale: target width 800..1200 px with preserved proportions (Bilinear).
    # On 4K crops the fixed x2 upscale hit Windows OCR's ~2600 px limit.
    $srcW = [int]$src.Width
    $srcH = [int]$src.Height
    $targetW = [Math]::Max(800, [Math]::Min(1200, $srcW))
    $scale = $targetW / $srcW
    $w = [int][Math]::Round($srcW * $scale)
    $h = [int][Math]::Round($srcH * $scale)
    # Safety guard: extremely tall crops are rescaled by height (OCR limit ~2600 px).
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
    $big.UnlockBits($fd)
    for ($i = 0; $i -lt $bytes.Length; $i += 4) {
        $lum = [int](0.299 * $bytes[$i + 2] + 0.587 * $bytes[$i + 1] + 0.114 * $bytes[$i])
        $v = [int](($lum - 128) * 1.6 + 128)
        if ($v -lt 0) { $v = 0 }; if ($v -gt 255) { $v = 255 }
        $bytes[$i] = [byte]$v; $bytes[$i + 1] = [byte]$v; $bytes[$i + 2] = [byte]$v; $bytes[$i + 3] = 255
    }
    # $bytes — сырые пиксели (BGRA), а BitmapDecoder ждёт ЗАКОДИРОВАННЫЙ файл
    # (иначе WINCODEC_ERR_COMPONENTNOTFOUND 0x88982F50). Пишем обработанные
    # пиксели назад в bitmap и кодируем в PNG в памяти.
    $fdw = $big.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::WriteOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    [System.Runtime.InteropServices.Marshal]::Copy($bytes, 0, $fdw.Scan0, $bytes.Length)
    $big.UnlockBits($fdw)
    $ms = New-Object System.IO.MemoryStream
    $big.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bytes = $ms.ToArray()
    $ms.Dispose(); $big.Dispose()
    $null = [Windows.Storage.Streams.InMemoryRandomAccessStream,Windows.Storage.Streams,ContentType=WindowsRuntime]
    $null = [Windows.Storage.Streams.DataWriter,Windows.Storage.Streams,ContentType=WindowsRuntime]
    $null = [Windows.Graphics.Imaging.BitmapDecoder,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
    $null = [Windows.Graphics.Imaging.SoftwareBitmap,Windows.Graphics.Imaging,ContentType=WindowsRuntime]
    $null = [Windows.Media.Ocr.OcrEngine,Windows.Media.Ocr,ContentType=WindowsRuntime]
    $null = [Windows.Globalization.Language,Windows.Globalization,ContentType=WindowsRuntime]
    # PS 5.1 не умеет напрямую AsTask для IAsyncOperation<T> — берём generic
    # overload рефлексией и ждём .NET Task (он же даёт честный TaskStatus).
    $asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
        $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
    })[0]
    if ($null -eq $asTaskGeneric) { throw 'AsTask(IAsyncOperation<T>) не найден в System.Runtime.WindowsRuntime' }
    function Await-Op {
        param($op, $type)
        $m = $asTaskGeneric.MakeGenericMethod($type)
        $t = $m.Invoke($null, @($op))
        if (-not $t.Wait(4500)) { throw "timeout ожидания WinRT-операции ($type)" }
        return $t
    }
    function Invoke-OcrPass {
        param($engine, $bytes, $label)
        $stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream
        $dw = New-Object Windows.Storage.Streams.DataWriter $stream.GetOutputStreamAt(0)
        $dw.WriteBytes($bytes)
        [void](Await-Op ($dw.StoreAsync()) ([uint32]))
        # DetachStream() отдаёт OutputStreamOverStream БЕЗ Seek — позицию
        # перематываем на самом InMemoryRandomAccessStream (он остаётся живым).
        $stream.Seek(0) | Out-Null
        $dec = (Await-Op ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])).Result
        $sb = (Await-Op ($dec.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])).Result
        $op = $engine.RecognizeAsync($sb)
        try { $task = Await-Op $op ([Windows.Media.Ocr.OcrResult]) } catch {
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            [Console]::Error.WriteLine(("diag wait-failed status=$([int]$op.Status) hr=0x{0:x8} msg=$($ex.Message)" -f $hr))
            exit 4
        }
        # AsyncStatus: 0=Started, 1=Completed (успех), 2=Canceled, 3=Error.
        # Публичное $op.Status в PS 5.1 после ожидания «залипает» в 0, поэтому
        # успех определяем по .NET Task: RanToCompletion = успех; Canceled/Error
        # приходят исключением из Wait (HRESULT — в diag wait-failed выше).
        if ($task.Status.ToString() -ne 'RanToCompletion') {
            [Console]::Error.WriteLine("diag bad-status task=$($task.Status)")
            exit 4
        }
        $txtOut = $task.Result.Text
        $sb.Dispose()
        [Console]::Error.WriteLine("diag engine=$label status=1(Completed) lang=$($engine.RecognizerLanguage.LanguageTag) text-len=$($txtOut.Length)")
        return $txtOut
    }
    # 1) Available languages FIRST: collect LanguageTags before any engine
    #    creation; exact tag not required (Russian may be "ru", not "ru-RU").
    #    Diag line for the UI: "diag langs=[ru, en-US]".
    $langs = @()
    try { $langs = @([Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages) } catch { $langs = @() }
    $tags = @($langs | ForEach-Object { $_.LanguageTag } | Where-Object { $_ })
    $tagsStr = $tags -join ', '
    [Console]::Error.WriteLine("diag langs=[$tagsStr]")
    # 2) Candidate order per preference (__LANG__: auto|ru|en), mirrors Rust
    #    pick_lang_tag: auto -> ru*, be*, uk*, en*, then any;
    #    ru -> ru* tags first, then others; en -> en* first, then others.
    $pref = '__LANG__'
    $cands = New-Object System.Collections.Generic.List[string]
    $addTag = {
        param($t)
        if ($t -and -not $cands.Contains($t)) { $cands.Add($t) | Out-Null }
    }
    if ($pref -eq 'ru' -or $pref -eq 'en') {
        foreach ($t in $tags) { if ($t -like "$pref*") { & $addTag $t } }
        foreach ($t in $tags) { if ($t -notlike "$pref*") { & $addTag $t } }
    } else {
        foreach ($p in @('ru','be','uk','en')) {
            foreach ($t in $tags) { if ($t -like "$p*") { & $addTag $t } }
        }
        foreach ($t in $tags) { & $addTag $t }
    }
    # 3) Try EACH candidate explicitly: Language::new(tag) +
    #    TryCreateFromLanguage. null OR exception -> HRESULT to stderr diag,
    #    then the NEXT candidate. Exit codes: 1 = exception (outer catch),
    #    3 = no engine at all, 4 = bad AsyncStatus of RecognizeAsync.
    $engine = $null; $langTag = ''; $pickTag = '-'; $hrOut = 'none'
    foreach ($tag in $cands) {
        try {
            $lang = [Windows.Globalization.Language]::new($tag)
            $eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($lang)
            if ($null -ne $eng) {
                $engine = $eng; $pickTag = $tag
                break
            }
            [Console]::Error.WriteLine("diag try tag=$tag created=no hr=none msg=TryCreateFromLanguage null")
        } catch {
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            $hrOut = '0x{0:x8}' -f $hr
            [Console]::Error.WriteLine("diag try tag=$tag created=no hr=$hrOut msg=$($ex.Message)")
        }
    }
    # 4) ONLY if ALL candidates failed: TryCreateFromUserProfileLanguages as
    #    the last resort (and only then).
    if ($null -eq $engine) {
        try {
            $eng = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
            if ($null -ne $eng) {
                $engine = $eng
                $pickTag = $eng.RecognizerLanguage.LanguageTag
                [Console]::Error.WriteLine("diag profile-fallback created=yes")
            } else {
                [Console]::Error.WriteLine("diag profile-fallback created=no")
            }
        } catch {
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            $hrOut = '0x{0:x8}' -f $hr
            [Console]::Error.WriteLine("diag profile-fallback created=no hr=$hrOut msg=$($ex.Message)")
        }
    }
    # 5) Still null -> exit 3 (no engine / no languages).
    if ($null -eq $engine) {
        [Console]::Error.WriteLine("diag pick=- created=no hr=$hrOut")
        [Console]::Error.WriteLine("diag engine=null available=[$tagsStr]")
        exit 3
    }
    [Console]::Error.WriteLine("diag pick=$pickTag created=yes")
    $langTag = $pickTag
    if ($langTag -eq '') { $langTag = $engine.RecognizerLanguage.LanguageTag }
    # First recognition pass.
    $txt = Invoke-OcrPass $engine $bytes 1
    # Mixed text: if an engine for the OTHER script family (ru vs en,
    # LanguageTag different from the first) is available, recognize the
    # same frame with the second engine and merge the results.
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
        try {
            $txt2 = Invoke-OcrPass $engine2 $bytes 2
        } catch {
            # Second engine failure must NOT break the first result.
            $txt2 = ''
            $ex = $_.Exception
            while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
            $hr = 0
            if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
            [Console]::Error.WriteLine(("diag engine2-failed hr=0x{0:x8} msg=$($ex.Message)" -f $hr))
        }
    }
    # Merge: first + newline + second, empty parts skipped.
    $parts = @()
    if ($txt -and $txt.Trim()) { $parts += $txt }
    if ($txt2 -and $txt2.Trim()) { $parts += $txt2 }
    $txt = $parts -join "`n"
    [Console]::Error.WriteLine("diag text-len=$($txt.Length)")
    # Last diag line: chosen language tag(s) — Rust parses it on success.
    $summary = "diag engine=yes lang=$langTag available=[$tagsStr]"
    if ($lang2Tag -ne '') { $summary += " lang2=$lang2Tag" }
    [Console]::Error.WriteLine($summary)
    [Console]::Out.Write($txt)
    exit 0
} catch {
    $ex = $_.Exception
    while ($null -ne $ex.InnerException) { $ex = $ex.InnerException }
    $hr = 0
    if ($ex.PSObject.Properties['HResult']) { $hr = $ex.HResult }
    [Console]::Error.WriteLine(("diag exception hr=0x{0:x8} msg=$($ex.Message)" -f $hr))
    exit 1
}
"#;
/// Распознаёт текст кадра чата встроенным Windows OCR (с жёстким таймаутом).
/// `lang` — предпочтительный язык («Авто»/«Русский»/«English» либо «auto»/
/// «ru»/«en»): см. [`pick_lang_tag`]. Возвращает `(текст, выбранные теги
/// языков)`: теги извлекаются из последней диагностической строки скрипта
/// `diag engine=yes lang=X [lang2=Y]` в stderr; при пустом результате
/// текст — пустая строка (это НЕ ошибка движка).
///
/// Если Windows OCR недоступен (движок не создан, исключение, таймаут), но
/// установлен Tesseract — распознавание повторяется через него, а второй
/// элемент результата содержит явное предупреждение
/// «Tesseract (FALLBACK: Windows OCR недоступен)». Если и fallback не
/// сработал — Err с диагностикой (HRESULT, доступные языки, строки `diag`).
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
    // В скрипт уходит нормализованное предпочтение: auto | ru | en.
    let script = OCR_SCRIPT
        .replace("__PATH__", &path.to_string_lossy().replace('\'', ""))
        .replace("__LANG__", norm_lang_pref(lang));
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &script,
    ]);
    let windows_res = run_with_timeout(cmd, OCR_TIMEOUT).and_then(|out| {
        if out.status.success() {
            // Пустой текст — НЕ ошибка движка, а просто пустой результат OCR.
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let langs = extract_chosen_langs(&out.stderr);
            Ok((text, langs))
        } else {
            Err(format_ocr_error(
                out.status.code(),
                &String::from_utf8_lossy(&out.stderr),
            ))
        }
    });
    match windows_res {
        Ok((text, langs)) => {
            let _ = std::fs::remove_file(&path);
            Ok((text, langs))
        }
        Err(win_err) => {
            // Fallback: Tesseract CLI, если он установлен. Ошибка Windows OCR
            // (нет движка/языка, таймаут) не должна ломать смерть/Telegram.
            let fallback = if tesseract_path().is_some() {
                recognize_via_tesseract(&path, lang)
            } else {
                Err("tesseract.exe не установлен".into())
            };
            let _ = std::fs::remove_file(&path);
            match fallback {
                Ok(text) => Ok((
                    text,
                    "Tesseract (FALLBACK: Windows OCR недоступен)".to_string(),
                )),
                Err(t_err) => Err(format!("{win_err} | fallback Tesseract: {t_err}")),
            }
        }
    }
}

/// Запускает процесс с жёстким таймаутом в отдельном потоке, который сам
/// инициализирует COM/WinRT (MTA) и снимает инициализацию в конце.
fn run_with_timeout(
    mut cmd: std::process::Command,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW — окно не мигает
    let child = cmd
        .spawn()
        .map_err(|e| format!("запуск процесса OCR: {e}"))?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // COM/WinRT: рабочий поток инициализирует MTA сам и снимает в конце;
        // на апартмент UI-потока не полагаемся.
        let com_ok = crate::win::com_init_mta();
        let out = child.wait_with_output();
        if com_ok {
            crate::win::com_uninit();
        }
        let _ = tx.send(out);
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(o)) => Ok(o),
        Ok(Err(e)) => Err(format!("ожидание процесса OCR: {e}")),
        Err(_) => Err("OCR timeout (движок не ответил вовремя)".into()),
    }
}

/// Доступные языки OCR из диагностики скрипта: строка `diag langs=[...]`.
fn extract_available_langs(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("diag langs=[") {
            if let Some(end) = rest.find(']') {
                let inner = rest[..end].trim();
                if !inner.is_empty() {
                    return Some(inner.to_string());
                }
            }
        }
    }
    None
}

/// Доступные языки OCR из текста ошибки (для строки «Язык: …» в UI).
pub fn available_langs_from_error(err: &str) -> String {
    for marker in ["Доступные языки OCR: [", "доступные языки OCR: ["] {
        if let Some(pos) = err.find(marker) {
            let rest = &err[pos + marker.len()..];
            if let Some(end) = rest.find(']') {
                return rest[..end].to_string();
            }
        }
    }
    String::new()
}

/// HRESULT из диагностики скрипта (первое `hr=0x…`).
fn extract_hr(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if let Some(pos) = line.find("hr=0x") {
            let rest = &line[pos + 3..];
            let hr: String = rest
                .chars()
                .take_while(|c| c.is_ascii_hexdigit() || *c == 'x')
                .collect();
            if hr.len() > 2 {
                return Some(hr);
            }
        }
    }
    None
}

/// Понятное сообщение об ошибке Windows OCR по stderr скрипта: при
/// не созданном движке — с HRESULT, списком доступных языков и подсказкой
/// про администратора/регистрацию Windows.Media.Ocr.
fn format_ocr_error(code: Option<i32>, stderr: &str) -> String {
    let diag_flat = stderr.trim().replace('\n', " | ");
    let avail = extract_available_langs(stderr);
    let no_engine = code == Some(3) || stderr.contains("diag engine=null");
    if no_engine {
        let mut s = String::from("Не удалось создать OcrEngine");
        if let Some(hr) = extract_hr(stderr) {
            s.push_str(&format!(" (HRESULT: {hr})"));
        }
        if let Some(a) = &avail {
            s.push_str(&format!(". Доступные языки OCR: [{a}]"));
        }
        s.push_str(
            ". Windows OCR недоступен в этом приложении. Попробуйте запустить от имени администратора или проверьте регистрацию компонента Windows.Media.Ocr.",
        );
        if !diag_flat.is_empty() {
            s.push_str(&format!(" Диагностика: {diag_flat}"));
        }
        return s;
    }
    let mut s = format!("OCR-движок недоступен или ошибка (код {:?})", code);
    if let Some(a) = &avail {
        s.push_str(&format!("; доступные языки OCR: [{a}]"));
    }
    if !diag_flat.is_empty() {
        s.push_str(&format!(": {diag_flat}"));
    }
    s
}

/// Ищет tesseract.exe: сначала в PATH, затем в стандартных папках установки.
fn tesseract_path() -> Option<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.push(std::path::PathBuf::from(r"C:\Program Files\Tesseract-OCR"));
    dirs.push(std::path::PathBuf::from(
        r"C:\Program Files (x86)\Tesseract-OCR",
    ));
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let base = std::path::Path::new(&local);
        dirs.push(base.join("Programs").join("Tesseract-OCR"));
        dirs.push(base.join("Tesseract-OCR"));
    }
    find_exe_in_dirs(&dirs, "tesseract.exe")
}

/// Первый существующий `<dir>/<exe>` среди каталогов (тестируемо без PATH).
fn find_exe_in_dirs(dirs: &[std::path::PathBuf], exe: &str) -> Option<std::path::PathBuf> {
    dirs.iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

/// Fallback-распознавание через Tesseract CLI (если Windows OCR недоступен).
fn recognize_via_tesseract(bmp: &Path, lang_pref: &str) -> Result<String, String> {
    let exe = tesseract_path().ok_or_else(|| "tesseract.exe не найден".to_string())?;
    let langs = match norm_lang_pref(lang_pref) {
        "en" => "eng+rus",
        _ => "rus+eng",
    };
    let path_s = bmp.to_string_lossy().to_string();
    let run = |extra: &[&str]| -> Result<String, String> {
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg(&path_s).arg("stdout");
        for a in extra {
            cmd.arg(a);
        }
        let out = run_with_timeout(cmd, OCR_TIMEOUT)?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    match run(&["-l", langs]) {
        Ok(t) => Ok(t),
        Err(e1) => match run(&[]) {
            Ok(t) => Ok(t),
            Err(e2) => Err(format!("{e1}; без -l: {e2}")),
        },
    }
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
    fn format_ocr_error_engine_null_lists_langs_and_hr() {
        let stderr = "diag ps=5.1 apartment=STA\ndiag langs=[en-US, ru]\n\
                      diag try tag=ru created=no hr=0x80070005 msg=access denied\n\
                      diag pick=- created=no hr=0x80070005\n\
                      diag engine=null available=[en-US, ru]\n";
        let msg = format_ocr_error(Some(3), stderr);
        assert!(msg.contains("Не удалось создать OcrEngine"));
        assert!(msg.contains("HRESULT: 0x80070005"));
        assert!(msg.contains("Доступные языки OCR: [en-US, ru]"));
        assert!(msg.contains("Windows OCR недоступен в этом приложении"));
        assert!(msg.contains("Windows.Media.Ocr"));
        assert_eq!(available_langs_from_error(&msg), "en-US, ru");
    }

    #[test]
    fn format_ocr_error_other_failure_keeps_diag() {
        let stderr = "diag langs=[en-US, ru]\ndiag wait-failed status=0 hr=0x80004005 msg=boom\n";
        let msg = format_ocr_error(Some(4), stderr);
        assert!(msg.contains("код Some(4)"));
        assert!(msg.contains("доступные языки OCR: [en-US, ru]"));
        assert!(msg.contains("diag wait-failed"));
        assert!(!msg.contains("Не удалось создать OcrEngine"));
        assert_eq!(available_langs_from_error(&msg), "en-US, ru");
    }

    #[test]
    fn extract_available_langs_and_hr() {
        let stderr = "diag langs=[ru]\ndiag exception hr=0x8007007e msg=x\n";
        assert_eq!(extract_available_langs(stderr), Some("ru".to_string()));
        assert_eq!(extract_hr(stderr), Some("0x8007007e".to_string()));
        assert_eq!(extract_available_langs("diag langs=[]\n"), None);
        assert_eq!(extract_hr("no hr here\n"), None);
    }

    #[test]
    fn tesseract_exe_detection() {
        let dir = std::env::temp_dir().join("opencode").join("l2_ocr_tess_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("tesseract.exe");
        assert_eq!(find_exe_in_dirs(&[dir.clone()], "tesseract.exe"), None);
        std::fs::write(&exe, b"stub").unwrap();
        assert_eq!(
            find_exe_in_dirs(&[dir.clone()], "tesseract.exe"),
            Some(exe.clone())
        );
        let _ = std::fs::remove_dir_all(&dir);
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