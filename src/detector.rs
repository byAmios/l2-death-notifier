//! Автоматический поиск полосок CP / HP / MP в верхней левой части клиента L2.
//!
//! Детектор не зависит от разрешения и масштаба интерфейса: он ищет три
//! горизонтальные цветные полосы (оранжевая CP, красная/тёмно-бордовая HP,
//! синяя MP), выстроенные друг под другом и совпадающие по ширине.
//! Доля HP считается по правой границе красной заливки внутри найденной полосы.

/// Прямоугольник полосы в координатах переданного изображения (включительно).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl BarRect {
    pub fn width(&self) -> i32 {
        self.x1 - self.x0 + 1
    }

    pub fn height(&self) -> i32 {
        self.y1 - self.y0 + 1
    }

    pub fn center(&self) -> (i32, i32) {
        ((self.x0 + self.x1) / 2, (self.y0 + self.y1) / 2)
    }
}

/// Результат поиска HUD.
#[derive(Clone, Copy, Debug)]
pub struct HudDetection {
    /// Заполнение HP в процентах, 0..=100.
    pub hp_percent: f32,
    /// Ширина полосы в пикселях.
    pub bar_width: i32,
    /// Высота полосы MP в пикселях (стабильный масштаб HUD).
    pub bar_height: i32,
    pub hp_rect: BarRect,
    pub cp_rect: BarRect,
    pub mp_rect: BarRect,
    /// Насколько уверенно найдены все три полосы (для отладки).
    pub score: f32,
}

/// Проверяет, что BGRA-буфер содержит хотя бы один полный кадр
/// заданного размера. checked_mul не даёт переполнить длину на некорректном вводе.
fn has_valid_bgra_len(data: &[u8], width: usize, height: usize) -> bool {
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .is_some_and(|required| data.len() >= required)
}

#[derive(Clone, Copy)]
struct Group {
    start: usize,
    end: usize,
    mean: f32,
}

#[inline]
fn pixel(data: &[u8], width: usize, x: usize, y: usize) -> (i32, i32, i32) {
    let i = (y * width + x) * 4;
    // DIB / PNG BGRA: [B, G, R, A]
    (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32)
}

#[inline]
fn is_blue(r: i32, g: i32, b: i32) -> bool {
    b >= 75 && b - r >= 45 && b - g >= 12 && g <= 140 && r <= 80
}

#[inline]
fn is_orange(r: i32, g: i32, b: i32) -> bool {
    r >= 80 && g >= 42 && b <= 75 && r - g >= 18 && g - b >= 28 && r - b >= 55
}

#[inline]
fn is_red(r: i32, g: i32, b: i32) -> bool {
    // Яркая красная заливка HP. Оранжевый CP сюда не попадает из-за g*100 < r*55.
    r >= 85 && g * 100 < r * 55 && r - g >= 38 && r - b >= 35 && b <= 100
}

#[inline]
fn is_dark_red(r: i32, g: i32, b: i32) -> bool {
    // Пустая часть HP-полосы: тёмно-бордовый фон на тёмном фоне окна.
    (28..=85).contains(&r)
        && (12..=62).contains(&g)
        && (8..=55).contains(&b)
        && (7..=38).contains(&(r - g))
        && (-6..=20).contains(&(g - b))
        && (10..=48).contains(&(r - b))
}

#[inline]
fn is_hp_any(r: i32, g: i32, b: i32) -> bool {
    is_red(r, g, b) || is_dark_red(r, g, b)
}

#[inline]
fn is_green(r: i32, g: i32, b: i32) -> bool {
    // Зелёная заливка VP-полоски кастомного HUD: g заметно выше r и b.
    g >= 90 && g - r >= 25 && g - b >= 25
}

#[inline]
fn is_bar_blue(r: i32, g: i32, b: i32) -> bool {
    // Насыщенный синий заливки MP-полоски: ярче и насыщеннее фона полупрозрачной
    // панели, который принимает цвет локации и проходит is_blue.
    b >= 100 && b - r >= 60 && b - g >= 40 && r <= 90
}

#[inline]
fn is_track(r: i32, g: i32, b: i32) -> bool {
    // Тёмный незаполненный «жёлоб» (track) полоски кастомного HUD: серый,
    // нейтральный, без синего сдвига. Отличает пустую часть полоски от
    // полупрозрачного фона панели, который принимает цвет мира (в синих
    // локациях фон панели синий и проходит is_blue, но здесь он светлее).
    let mx = r.max(g).max(b);
    mx < 78 && (b - r) < 28
}

/// Группирует подряд идущие строки, где значение >= threshold.
/// Допускает пропуск до `bridge` строк между попаданиями (например, строка с текстом).
fn group_rows(values: &[f32], base: usize, threshold: f32, bridge: usize) -> Vec<Group> {
    let mut groups = Vec::new();
    let n = values.len();
    let mut start: Option<usize> = None;
    let mut last = 0usize;

    for i in 0..n {
        if values[i] >= threshold {
            if start.is_none() {
                start = Some(i);
            }
            last = i;
        } else if let Some(s) = start {
            let look_end = (i + bridge).min(n - 1);
            let mut has_next = false;
            for &v in &values[(i + 1)..=look_end] {
                if v >= threshold {
                    has_next = true;
                    break;
                }
            }
            if !has_next {
                let mean = values[s..=last].iter().sum::<f32>() / (last - s + 1) as f32;
                groups.push(Group {
                    start: base + s,
                    end: base + last,
                    mean,
                });
                start = None;
            }
        }
    }
    if let Some(s) = start {
        let mean = values[s..=last].iter().sum::<f32>() / (last - s + 1) as f32;
        groups.push(Group {
            start: base + s,
            end: base + last,
            mean,
        });
    }
    groups
}

/// Построчные счётчики пикселей трёх цветовых предикатов, посчитанные за
/// один проход по кадру (вместо отдельных проходов в каждом детекторе).
struct RowCounters {
    /// Количество пикселей `is_blue` в строке.
    blue: Vec<f32>,
    /// Количество пикселей `is_bar_blue` в строке.
    bar_blue: Vec<f32>,
    /// Количество пикселей `is_red` в строке.
    red: Vec<f32>,
}

/// Один проход по BGRA-кадру: одновременно считает построчные счётчики
/// `is_blue`, `is_bar_blue` и `is_red`. Значения совпадают с раздельными
/// проходами (те же предикаты и приведение `count as f32`).
fn row_counters(data: &[u8], width: usize, height: usize) -> RowCounters {
    let mut blue = vec![0f32; height];
    let mut bar_blue = vec![0f32; height];
    let mut red = vec![0f32; height];
    for y in 0..height {
        let mut n_blue = 0usize;
        let mut n_bar_blue = 0usize;
        let mut n_red = 0usize;
        let row_start = y * width * 4;
        let row = &data[row_start..row_start + width * 4];
        for x in 0..width {
            let i = x * 4;
            let r = row[i + 2] as i32;
            let g = row[i + 1] as i32;
            let b = row[i] as i32;
            if is_blue(r, g, b) {
                n_blue += 1;
            }
            if is_bar_blue(r, g, b) {
                n_bar_blue += 1;
            }
            if is_red(r, g, b) {
                n_red += 1;
            }
        }
        blue[y] = n_blue as f32;
        bar_blue[y] = n_bar_blue as f32;
        red[y] = n_red as f32;
    }
    RowCounters {
        blue,
        bar_blue,
        red,
    }
}

/// Ищет HUD в изображении `data` (BGRA, top-down).
/// `client_w` — полная ширина клиента L2, нужна для масштабно-независимых порогов.
///
/// Из всех подходящих кандидатов выбирается HUD, прижатый к левому верхнему
/// углу экрана: это свой HUD игрока. Полоски панели группы и рамки цели лежат
/// дальше от угла, поэтому не могут подменить свой HUD, когда игрок в группе.
pub fn detect_hud(
    data: &[u8],
    width: usize,
    height: usize,
    client_w: usize,
) -> Option<HudDetection> {
    if width < 120 || height < 60 || client_w < 320 || !has_valid_bgra_len(data, width, height) {
        return None;
    }
    // Построчные счётчики считаем один раз на кадр для всех детекторов.
    let counters = row_counters(data, width, height);
    let mut cands = detect_candidates(data, &counters, width, client_w);
    // Второй детектор (якорь на красную заливку HP) покрывает кастомные
    // полупрозрачные HUD, где основной (синяя MP) ломается в синих локациях.
    // Кандидаты объединяются, а pick_own_hud выбирает ближайший к левому
    // верхнему углу — свой HUD прижат к углу, панель группы дальше.
    cands.extend(detect_candidates_custom(
        data, &counters, width, height, client_w,
    ));
    pick_own_hud(&cands, client_w)
}

/// Все подходящие кандидаты HUD, отсортированные по близости к левому
/// верхнему углу (ближайшие первыми). Для диагностики и тестов на скриншотах.
pub fn detect_hud_all(
    data: &[u8],
    width: usize,
    height: usize,
    client_w: usize,
) -> Vec<HudDetection> {
    if width < 120 || height < 60 || client_w < 320 || !has_valid_bgra_len(data, width, height) {
        return Vec::new();
    }
    let counters = row_counters(data, width, height);
    let mut cands = detect_candidates(data, &counters, width, client_w);
    cands.extend(detect_candidates_custom(
        data, &counters, width, height, client_w,
    ));
    cands.sort_by(|a, b| {
        corner_dist(a)
            .partial_cmp(&corner_dist(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    cands
}

/// Собирает все валидные кандидаты HUD: свой HUD, полоски панели группы,
/// рамку цели и прочие совпадения по структуре «MP снизу, HP и CP сверху».
fn detect_candidates(
    data: &[u8],
    counters: &RowCounters,
    width: usize,
    client_w: usize,
) -> Vec<HudDetection> {
    // 1. Ищем синие полосы MP: строки с заметным количеством синих пикселей.
    let min_blue_row = (((client_w as f32) * 0.0125).round() as usize).max(6);
    let blue_rows = &counters.blue;

    let bands = group_rows(blue_rows, 0, min_blue_row as f32, 1);
    let min_bar_w = ((client_w * 32) / 1000).max(24);
    let max_bar_w = (client_w * 16) / 100;
    let mut candidates: Vec<HudDetection> = Vec::new();

    for band in bands.iter() {
        let band_h = band.end - band.start + 1;
        if band_h < 3 {
            continue;
        }

        // Считаем синие пиксели по столбцам внутри полосы.
        let mut col_counts = vec![0u32; width];
        let mut total_blue = 0u32;
        for y in band.start..=band.end {
            let row_start = y * width * 4;
            let row = &data[row_start..row_start + width * 4];
            for (x, count) in col_counts.iter_mut().enumerate() {
                let i = x * 4;
                if is_blue(row[i + 2] as i32, row[i + 1] as i32, row[i] as i32) {
                    *count += 1;
                    total_blue += 1;
                }
            }
        }

        // Склеиваем столбцы, разделённые текстом/бликами, в горизонтальные полосы.
        // Зазор между «MP» и цифрами растёт с разрешением, поэтому допуск привязан к ширине клиента.
        let gap_limit = (band_h / 2).max(2).max(client_w / 170);
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut run_start: Option<usize> = None;
        let mut run_last = 0usize;
        for (x, &count) in col_counts.iter().enumerate() {
            if count > 0 {
                if run_start.is_none() {
                    run_start = Some(x);
                }
                run_last = x;
            } else if let Some(s) = run_start {
                let look_end = (x + gap_limit).min(width - 1);
                let mut has_next = false;
                for &c in &col_counts[(x + 1)..=look_end] {
                    if c > 0 {
                        has_next = true;
                        break;
                    }
                }
                if !has_next {
                    runs.push((s, run_last));
                    run_start = None;
                }
            }
        }
        if let Some(s) = run_start {
            runs.push((s, run_last));
        }

        // Края склеенной полосы могут захватить одиночные синие пиксели фона —
        // подрезаем столбцы, где синий цвет встречается лишь в единичных строках.
        let edge_min = ((band_h / 6).max(1)) as u32;
        for run in runs.iter_mut() {
            while run.0 < run.1 && col_counts[run.0] < edge_min {
                run.0 += 1;
            }
            while run.1 > run.0 && col_counts[run.1] < edge_min {
                run.1 -= 1;
            }
        }

        for (mp_x0, mp_x1) in runs {
            let mp_w = mp_x1 - mp_x0 + 1;
            if mp_w < min_bar_w || mp_w > max_bar_w {
                continue;
            }
            let aspect = mp_w as f32 / band_h as f32;
            if !(6.0..=36.0).contains(&aspect) {
                continue;
            }
            let area = (mp_w * band_h) as f32;
            let density = total_blue as f32 / area;
            if density < 0.18 {
                continue;
            }

            let h = band_h;
            let span = mp_w as f32;

            // 2. Ищем HP-полосу выше MP: строки с высокой долей красного или тёмно-бордового.
            let search_len = (h * 5).div_ceil(2).saturating_add(4).min(band.start);
            if search_len < 3 {
                continue;
            }
            let hp_base = band.start - search_len;
            let mut hp_cov = vec![0f32; search_len];
            for y in hp_base..band.start {
                let mut count = 0usize;
                for x in mp_x0..=mp_x1 {
                    let (r, g, b) = pixel(data, width, x, y);
                    if is_hp_any(r, g, b) {
                        count += 1;
                    }
                }
                hp_cov[y - hp_base] = count as f32 / span;
            }
            let hp_groups = group_rows(&hp_cov, hp_base, 0.27, 1);
            for hp in hp_groups {
                let hp_h = hp.end - hp.start + 1;
                let hp_hf = hp_h as f32;
                if hp_h < 3 || hp_hf < 0.45 * h as f32 || hp_hf > 1.9 * h as f32 {
                    continue;
                }
                if hp.mean < 0.42 || hp.end >= band.start {
                    continue;
                }
                let gap_hp_mp = band.start - hp.end - 1;
                if gap_hp_mp > ((h as f32 * 0.9).round() as usize + 3) {
                    continue;
                }
                let mp_center = (band.start + band.end) as f32 / 2.0;
                let hp_center = (hp.start + hp.end) as f32 / 2.0;
                let d_hp_mp = mp_center - hp_center;
                if d_hp_mp < 0.6 * h as f32 || d_hp_mp > 2.0 * h as f32 {
                    continue;
                }

                // 3. Ищем CP-полосу (оранжевую) выше HP.
                let cp_search_len = (h * 5).div_ceil(2).saturating_add(4).min(hp.start);
                if cp_search_len < 3 {
                    continue;
                }
                let cp_base = hp.start - cp_search_len;
                let mut cp_cov = vec![0f32; cp_search_len];
                for y in cp_base..hp.start {
                    let mut count = 0usize;
                    for x in mp_x0..=mp_x1 {
                        let (r, g, b) = pixel(data, width, x, y);
                        if is_orange(r, g, b) {
                            count += 1;
                        }
                    }
                    cp_cov[y - cp_base] = count as f32 / span;
                }
                let cp_groups = group_rows(&cp_cov, cp_base, 0.27, 1);
                for cp in cp_groups {
                    let cp_h = cp.end - cp.start + 1;
                    let cp_hf = cp_h as f32;
                    if cp_h < 3 || cp_hf < 0.45 * h as f32 || cp_hf > 1.9 * h as f32 {
                        continue;
                    }
                    if cp.mean < 0.42 || cp.end >= hp.start {
                        continue;
                    }
                    let gap_cp_hp = hp.start - cp.end - 1;
                    if gap_cp_hp > ((h as f32 * 0.9).round() as usize + 3) {
                        continue;
                    }
                    let cp_center = (cp.start + cp.end) as f32 / 2.0;
                    let d_cp_hp = hp_center - cp_center;
                    if d_cp_hp < 0.6 * h as f32 || d_cp_hp > 2.0 * h as f32 {
                        continue;
                    }

                    // 4. Вычисляем заполнение HP по правой границе красной заливки.
                    let (hp_percent, strong_fill_px, any_fill_px) =
                        hp_fill_percent(data, width, hp.start, hp.end, mp_x0, mp_x1);
                    let _ = strong_fill_px;
                    let _ = any_fill_px;

                    let width_bonus = 1.0f32;
                    let score = density + hp.mean + cp.mean + 0.15 * width_bonus
                        - 0.05 * ((hp_hf + cp_hf) / (2.0 * h as f32) - 1.0).abs();

                    let det = HudDetection {
                        hp_percent,
                        bar_width: mp_w as i32,
                        bar_height: band_h as i32,
                        hp_rect: BarRect {
                            x0: mp_x0 as i32,
                            y0: hp.start as i32,
                            x1: mp_x1 as i32,
                            y1: hp.end as i32,
                        },
                        cp_rect: BarRect {
                            x0: mp_x0 as i32,
                            y0: cp.start as i32,
                            x1: mp_x1 as i32,
                            y1: cp.end as i32,
                        },
                        mp_rect: BarRect {
                            x0: mp_x0 as i32,
                            y0: band.start as i32,
                            x1: mp_x1 as i32,
                            y1: band.end as i32,
                        },
                        score,
                    };
                    candidates.push(det);
                }
            }
        }
    }

    candidates
}

/// Сканирует вправо от `x_start` по строкам `y0..=y1`, ища правый край тёмного
/// «жёлоба» (track) полоски. Цифровой текст поверх track рвёт его на фрагменты,
/// поэтому зазоры до `gap_limit` столбцов мостятся. Возвращает правый столбец
/// track в пределах `x_end`.
fn scan_channel_right(
    data: &[u8],
    width: usize,
    y0: usize,
    y1: usize,
    x_start: usize,
    gap_limit: usize,
    x_end: usize,
) -> Option<usize> {
    let mut right: Option<usize> = None;
    let mut gap = 0usize;
    let x_end = x_end.min(width - 1);
    if x_start >= x_end {
        return None;
    }
    for x in (x_start + 1)..=x_end {
        let mut track_count = 0usize;
        for y in y0..=y1 {
            let (r, g, b) = pixel(data, width, x, y);
            if is_track(r, g, b) {
                track_count += 1;
            }
        }
        if track_count > 0 {
            right = Some(x);
            gap = 0;
        } else {
            gap += 1;
            if gap > gap_limit {
                break;
            }
        }
    }
    right
}

/// Непрерывно сканирует вправо от `x_start` по строкам `y0..=y1`, ища правый край
/// заливки цвета `pred`. Зазоры до `gap_limit` (текст, швы сегментов) мостятся,
/// поэтому правый край не «убегает» в одноцветный мир за пределы полоски.
#[allow(clippy::too_many_arguments)] // Границы, цветовой предикат и допуск задают один скан.
fn scan_color_right(
    data: &[u8],
    width: usize,
    y0: usize,
    y1: usize,
    x_start: usize,
    gap_limit: usize,
    x_end: usize,
    pred: fn(i32, i32, i32) -> bool,
) -> Option<usize> {
    let mut right: Option<usize> = None;
    let mut gap = 0usize;
    let x_end = x_end.min(width - 1);
    if x_start >= x_end {
        return None;
    }
    for x in (x_start + 1)..=x_end {
        let mut hit = 0usize;
        for y in y0..=y1 {
            let (r, g, b) = pixel(data, width, x, y);
            if pred(r, g, b) {
                hit += 1;
            }
        }
        if hit > 0 {
            right = Some(x);
            gap = 0;
        } else {
            gap += 1;
            if gap > gap_limit {
                break;
            }
        }
    }
    right
}

/// Возвращает y-полосу пикселей, удовлетворяющих `pred`, в пределах `x0..=x1` и
/// `y0..=y1`, ближайшую к `near_y`. None, если полос нет.
#[allow(clippy::too_many_arguments)] // Все границы области поиска нужны независимому проходу.
fn nearest_band(
    data: &[u8],
    width: usize,
    y0: usize,
    y1: usize,
    x0: usize,
    x1: usize,
    near_y: usize,
    min_row: f32,
    pred: fn(i32, i32, i32) -> bool,
) -> Option<Group> {
    if y1 < y0 || x1 < x0 {
        return None;
    }
    let mut counts = vec![0f32; y1 - y0 + 1];
    for y in y0..=y1 {
        let mut count = 0usize;
        let row_start = y * width * 4;
        let row = &data[row_start..row_start + width * 4];
        for x in x0..=x1 {
            let i = x * 4;
            if pred(row[i + 2] as i32, row[i + 1] as i32, row[i] as i32) {
                count += 1;
            }
        }
        counts[y - y0] = count as f32;
    }
    let groups = group_rows(&counts, y0, min_row, 1);
    groups
        .into_iter()
        .min_by_key(|g| ((g.start + g.end) / 2).abs_diff(near_y))
}

/// Столбцовый счётчик пикселей, проходящих `is_red`, в строках `y0..=y1`.
fn col_red_over(data: &[u8], width: usize, y0: usize, y1: usize) -> Vec<u32> {
    let mut col_red = vec![0u32; width];
    for y in y0..=y1 {
        let row_start = y * width * 4;
        let row = &data[row_start..row_start + width * 4];
        for (x, count) in col_red.iter_mut().enumerate() {
            let i = x * 4;
            if is_red(row[i + 2] as i32, row[i + 1] as i32, row[i] as i32) {
                *count += 1;
            }
        }
    }
    col_red
}

/// Непрерывные красные отрезки по столбцам: зазоры до `gap_contig` столбцов
/// мостятся (подпись «HP», декоративные швы), остальное — границы отрезков.
fn red_runs(col_red: &[u32], width: usize, gap_contig: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut run_start: Option<usize> = None;
    let mut run_last = 0usize;
    for x in 0..width {
        if col_red[x] > 0 {
            if run_start.is_none() {
                run_start = Some(x);
            }
            run_last = x;
        } else if let Some(s) = run_start {
            let look_end = (x + gap_contig).min(width - 1);
            let has_next = col_red[(x + 1)..=look_end].iter().any(|&c| c > 0);
            if !has_next {
                runs.push((s, run_last));
                run_start = None;
            }
        }
    }
    if let Some(s) = run_start {
        runs.push((s, run_last));
    }
    runs
}

/// Альтернативный детектор для кастомных/полупрозрачных HUD приватных серверов.
///
/// Основной детектор якорится на синюю MP-полосу, но у полупрозрачной панели фон
/// принимает цвет локации: в синих зонах фон панели сливается с MP-полоской в
/// широкую полосу, и структура «MP снизу, HP/CP сверху» ломается. Этот детектор
/// якорится на красную заливку HP (красного в игровых мирах мало, цвет локации
/// не важен), а полную ширину полоски находит по тёмному «жёлобу» (track) справа
/// от заливки. Заполнение = ширина заливки / ширина канала.
fn detect_candidates_custom(
    data: &[u8],
    counters: &RowCounters,
    width: usize,
    height: usize,
    client_w: usize,
) -> Vec<HudDetection> {
    let min_bar_w = ((client_w * 32) / 1000).max(24);
    let max_bar_w = (client_w * 16) / 100;

    // 1. Строки с красной заливкой HP — якорь детектора. «Мягкий» красный
    //    (верхняя подсветка заливки) считается позже в x-диапазоне якоря.
    //    Готовый построчный счётчик is_red приходит из общего прохода.
    let min_red_row = (((client_w as f32) * 0.002).round() as usize).max(4);
    let bands = group_rows(&counters.red, 0, min_red_row as f32, 2);

    let mut candidates: Vec<HudDetection> = Vec::new();
    for band in bands {
        // Отрезки заливки в сырой полосе: самый широкий — якорь.
        let raw_start = band.start;
        let raw_end = band.end;
        let col_red_raw = col_red_over(data, width, raw_start, raw_end);
        let gap_contig0 = ((band.end - band.start + 1) * 2).max(12);
        let runs0 = red_runs(&col_red_raw, width, gap_contig0);
        if runs0.is_empty() {
            continue;
        }
        // Расширяем полосу на яркую подсветку заливки (верх полоски баров),
        // но только в x-диапазоне якоря: подсветка соседних по ширине объектов
        // (мир, инвентарь) не должна протягивать полосу на сотни строк.
        let (ax0, ax1) = runs0
            .iter()
            .max_by_key(|&(a, b)| b - a)
            .copied()
            .unwrap_or((0, 0));
        // Уточняем полосу по красным СТРОГО внутри x-диапазона якоря: мировые
        // красные и иконки инвентаря рядом по ширине не должны растягивать
        // полосу на чужие строки.
        let mut tight_rows = vec![0f32; height];
        for (y, row_count) in tight_rows.iter_mut().enumerate() {
            let row_start = y * width * 4;
            let row = &data[row_start..row_start + width * 4];
            let mut n = 0usize;
            for x in ax0..=ax1 {
                let i = x * 4;
                let (r, g, b) = (row[i + 2] as i32, row[i + 1] as i32, row[i] as i32);
                if is_red(r, g, b) {
                    n += 1;
                }
            }
            *row_count = n as f32;
        }
        let raw_center = (band.start + band.end) / 2;
        let Some(tight) = group_rows(&tight_rows, 0, min_red_row as f32, 2)
            .into_iter()
            .min_by_key(|g| ((g.start + g.end) / 2).abs_diff(raw_center))
        else {
            continue;
        };
        let band = Group {
            start: tight.start,
            end: tight.end,
            mean: tight.mean,
        };
        let loose_in = |y: usize| -> usize {
            let row_start = y * width * 4;
            let row = &data[row_start..row_start + width * 4];
            let mut n = 0usize;
            for x in ax0..=ax1 {
                let i = x * 4;
                let (r, g, b) = (row[i + 2] as i32, row[i + 1] as i32, row[i] as i32);
                if r >= 85 && r - g >= 30 && r - b >= 25 {
                    n += 1;
                }
            }
            n
        };
        let mut bs = band.start;
        let mut miss = 0usize;
        while bs > 0 && miss <= 2 {
            if loose_in(bs - 1) >= min_red_row {
                bs -= 1;
                miss = 0;
            } else {
                miss += 1;
            }
        }
        let mut be = band.end;
        let mut miss = 0usize;
        while be + 1 < height && miss <= 2 {
            if loose_in(be + 1) >= min_red_row {
                be += 1;
                miss = 0;
            } else {
                miss += 1;
            }
        }
        let band = Group {
            start: bs,
            end: be,
            mean: band.mean,
        };
        let band_h = band.end - band.start + 1;
        if band_h < 3 {
            continue;
        }
        // Кэш в рамках band: если уточнённая полоса совпала с сырой по
        // y-диапазону, столбцовый счётчик уже посчитан выше — не повторяем
        // проход по тем же строкам и тому же x-диапазону.
        let col_red = if band.start == raw_start && band.end == raw_end {
            col_red_raw
        } else {
            col_red_over(data, width, band.start, band.end)
        };
        let gap_contig = (band_h * 2).max(12);
        let runs = red_runs(&col_red, width, gap_contig);

        for (fill_x0, fill_x1) in runs {
            let fill_w = fill_x1 - fill_x0 + 1;
            if fill_w < (min_bar_w / 5).max(6) || fill_w > max_bar_w {
                continue;
            }

            // 3. Полная ширина канала. Если HP не полон, тёмный track справа от
            //    заливки даёт правый край. Если HP полон (100%), track отсутствует и
            //    скан убегает в мир за краем панели — ширину тогда берут соседние
            //    полоски: CP/MP/VP делят тот же канал, что и HP.
            let gap_limit = (band_h / 2).max(4).max(client_w / 150);
            let x_cap = (fill_x0 + max_bar_w).min(width - 1);
            let win_x0 = fill_x0.saturating_sub(8);
            let cp_win = nearest_band(
                data,
                width,
                band.start.saturating_sub(band_h * 3),
                band.start.saturating_sub(1),
                win_x0,
                x_cap,
                band.start,
                4.0,
                is_orange,
            );
            let mp_win = nearest_band(
                data,
                width,
                band.end + 1,
                (band.end + 1 + band_h * 3).min(height - 1),
                win_x0,
                x_cap,
                band.end,
                4.0,
                is_bar_blue,
            );
            let vp_near = mp_win.map_or(band.end + band_h, |g| g.end);
            let vp_win = nearest_band(
                data,
                width,
                (vp_near + 1).min(height - 1),
                (vp_near + 1 + band_h * 3).min(height - 1),
                win_x0,
                x_cap,
                vp_near,
                4.0,
                is_green,
            );
            let mut comp_rights: Vec<usize> = Vec::new();
            for (win, pred) in [
                (cp_win, is_orange as fn(i32, i32, i32) -> bool),
                (mp_win, is_bar_blue as fn(i32, i32, i32) -> bool),
                (vp_win, is_green as fn(i32, i32, i32) -> bool),
            ] {
                if let Some(g) = win {
                    // Правый край заливки соседней полоски (зазоры текста и швов
                    // мостятся), затем track справа от него — правый край канала.
                    let cr =
                        scan_color_right(data, width, g.start, g.end, fill_x0, 12, x_cap, pred)
                            .unwrap_or(fill_x0);
                    let right =
                        scan_channel_right(data, width, g.start, g.end, cr, 6, x_cap).unwrap_or(cr);
                    if right > fill_x1 {
                        comp_rights.push(right);
                    }
                }
            }
            let own =
                scan_channel_right(data, width, band.start, band.end, fill_x1, gap_limit, x_cap);
            let mut channel_right = fill_x1;
            for c in comp_rights {
                channel_right = channel_right.max(c);
            }
            if channel_right == fill_x1 {
                // Соседних расширений канала нет — верим собственному скану track;
                // если и его нет, ширина канала неизвестна и кандидат отклоняется.
                match own {
                    Some(o) => channel_right = o,
                    None => continue,
                }
            }
            let channel_w = channel_right - fill_x0 + 1;
            if channel_w < min_bar_w || channel_w > max_bar_w {
                continue;
            }
            let aspect = channel_w as f32 / band_h as f32;
            if !(4.0..=40.0).contains(&aspect) {
                continue;
            }

            let hp_percent = (fill_w as f32 / channel_w as f32 * 100.0).clamp(0.0, 100.0);

            // 4. MP снизу и CP сверху в пределах канала — для mp_rect/cp_rect и
            //    проверки структуры. Внутри x-диапазона канала синего фона панели нет.
            let x0 = fill_x0;
            let x1 = channel_right;
            let (mp_y0, mp_y1r) = match mp_win {
                Some(g) => (g.start, g.end),
                None => (
                    (band.end + 1).min(height - 1),
                    (band.end + 1 + band_h).min(height - 1),
                ),
            };
            let (cp_y0r, cp_y1r) = match cp_win {
                Some(g) => (g.start, g.end),
                None => (
                    band.start.saturating_sub(band_h),
                    band.start.saturating_sub(1),
                ),
            };

            let score = 1.0 + aspect.clamp(0.0, 20.0) / 20.0;
            candidates.push(HudDetection {
                hp_percent,
                bar_width: channel_w as i32,
                bar_height: band_h as i32,
                hp_rect: BarRect {
                    x0: fill_x0 as i32,
                    y0: band.start as i32,
                    x1: channel_right as i32,
                    y1: band.end as i32,
                },
                cp_rect: BarRect {
                    x0: x0 as i32,
                    y0: cp_y0r as i32,
                    x1: x1 as i32,
                    y1: cp_y1r as i32,
                },
                mp_rect: BarRect {
                    x0: x0 as i32,
                    y0: mp_y0 as i32,
                    x1: x1 as i32,
                    y1: mp_y1r as i32,
                },
                score,
            });
        }
    }
    // Якорь HP=0 запускается всегда: при смерти красной заливки нет, и ложные
    // кандидаты мира не должны маскировать пустой канал. Дедупликация не нужна:
    // pick_own_hud выбирает по близости к углу, а ничьи выигрывает кандидат с
    // красной заливкой (у zero-кандидатов score занижен).
    candidates.extend(detect_zero_hp(data, counters, width, client_w));
    candidates
}

/// Якорь для случая HP = 0: красной заливки уже нет, но тёмный канал (track)
/// остаётся. Якорь — полоска MP снизу (насыщенная синь: полупрозрачный фон
/// панели принимает цвет мира и is_bar_blue не проходит). Тёмная полоса непосредственно
/// над MP и есть пустой канал HP. CP якорем не служит: при ударе игрока сначала
/// снимается CP, и к моменту смерти оранжевой полоски может не быть вовсе.
/// Остаточная заливка (несколько пикселей при 1–2% HP) берётся красным отрезком
/// внутри полосы track.
fn detect_zero_hp(
    data: &[u8],
    counters: &RowCounters,
    width: usize,
    client_w: usize,
) -> Vec<HudDetection> {
    let min_bar_w = ((client_w * 32) / 1000).max(24);
    let max_bar_w = (client_w * 16) / 100;

    // 1. Построчный счётчик насыщенной сини (MP) из общего прохода по кадру.
    let mut out: Vec<HudDetection> = Vec::new();
    // 2. Каждая полоса MP сверху вниз: пробуем стек «тёмный канал над MP».
    for mp in group_rows(&counters.bar_blue, 0, 4.0, 1) {
        if mp.start < 4 {
            continue;
        }
        // 3. Тёмные track-строки над MP. Окно сверху ограничено высотой самой
        //    MP-полосы (×2): полоски HUD одной высоты, а тёмный мир над картой
        //    не должен сливаться с каналом в гигантскую полосу.
        let mp_h = mp.end - mp.start + 1;
        let gap_y0 = mp.start.saturating_sub(mp_h * 2);
        let gap_y1 = mp.start - 1;
        let mut track_rows = vec![0f32; gap_y1 - gap_y0 + 1];
        for (i, y) in (gap_y0..=gap_y1).enumerate() {
            let mut count = 0usize;
            let row_start = y * width * 4;
            let row = &data[row_start..row_start + width * 4];
            for x in 0..width {
                let idx = x * 4;
                if is_track(row[idx + 2] as i32, row[idx + 1] as i32, row[idx] as i32) {
                    count += 1;
                }
            }
            track_rows[i] = count as f32;
        }
        let bands = group_rows(&track_rows, gap_y0, (min_bar_w / 2) as f32, 1);
        // Полоса непосредственно над MP (зазор ≤ 5 строк — рамка/разделитель).
        let Some(tb) = bands
            .iter()
            .rev()
            .find(|b| mp.start.saturating_sub(b.end) <= 5)
            .copied()
        else {
            continue;
        };
        let tb_h = tb.end - tb.start + 1;
        if tb_h < 3 {
            continue;
        }
        // 4. Левый край канала: столбец должен быть тёмным хотя бы в половине
        //    строк полосы — редкие пиксели мира вдоль края панели не растягивают
        //    канал.
        let need = (tb_h / 2).max(2);
        let mut tb_x0 = usize::MAX;
        for x in 0..width {
            let mut count = 0usize;
            for y in tb.start..=tb.end {
                let idx = (y * width + x) * 4;
                if is_track(data[idx + 2] as i32, data[idx + 1] as i32, data[idx] as i32) {
                    count += 1;
                }
            }
            if count >= need {
                tb_x0 = x;
                break;
            }
        }
        if tb_x0 == usize::MAX {
            continue;
        }
        // 5. Правый край канала по непрерывному track.
        let gap_limit = (tb_h / 2).max(4).max(client_w / 150);
        let x_cap = (tb_x0 + max_bar_w).min(width - 1);
        let Some(channel_right) =
            scan_channel_right(data, width, tb.start, tb.end, tb_x0, gap_limit, x_cap)
        else {
            continue;
        };
        let channel_w = channel_right - tb_x0 + 1;
        if channel_w < min_bar_w || channel_w > max_bar_w {
            continue;
        }
        let aspect = channel_w as f32 / tb_h as f32;
        if !(4.0..=40.0).contains(&aspect) {
            continue;
        }
        // 5b. Выравнивание по X: заливка MP должна лежать в диапазоне канала,
        // иначе насыщенная синь — это мир или соседний виджет, а не полоска
        // этого же HUD (ложный якорь на логотипе/элементах мира).
        let mp_need = (mp_h / 2).max(2);
        let mut mp_x0 = usize::MAX;
        let mut mp_x1 = 0usize;
        for x in 0..width {
            let mut count = 0usize;
            for y in mp.start..=mp.end {
                let idx = (y * width + x) * 4;
                if is_bar_blue(data[idx + 2] as i32, data[idx + 1] as i32, data[idx] as i32) {
                    count += 1;
                }
            }
            if count >= mp_need {
                if mp_x0 == usize::MAX {
                    mp_x0 = x;
                }
                mp_x1 = x;
            }
        }
        if mp_x0 == usize::MAX || mp_x1 < tb_x0 || mp_x0 > channel_right {
            continue;
        }
        // 5c. Левое выравнивание: заливка MP должна начинаться там же, где и
        // канал — полоски HUD (CP/HP/MP/VP) выровнены по левому краю. Иначе
        // насыщенная синь начинается правее канала: это иконка бафа или элемент
        // мира справа, а не полоска MP этого же HUD (ложный якорь при полном HP).
        let tol = (channel_w / 4).max(8);
        if mp_x0.abs_diff(tb_x0) > tol {
            continue;
        }
        // 6. Остаточная заливка: самый длинный красный отрезок внутри канала
        // (пиксели мира за его пределами не считаем).
        let gap_contig = (tb_h * 2).max(12);
        let mut fill_w = 0usize;
        let mut run = 0usize;
        let mut miss = 0usize;
        for x in tb_x0..=channel_right {
            let mut cnt = 0usize;
            for y in tb.start..=tb.end {
                let idx = (y * width + x) * 4;
                if is_red(data[idx + 2] as i32, data[idx + 1] as i32, data[idx] as i32) {
                    cnt += 1;
                }
            }
            if cnt > 0 {
                run += 1;
                miss = 0;
                fill_w = fill_w.max(run);
            } else {
                miss += 1;
                if miss > gap_contig {
                    run = 0;
                }
            }
        }
        let hp_percent = (fill_w as f32 / channel_w as f32 * 100.0).clamp(0.0, 100.0);
        // Якорь — страховка на смерть и крайне низкое HP. Если в канале ещё
        // заметная заливка (>8%), это живой кадр: им займётся красный детектор,
        // а этот кандидат только мешал бы, выбиваясь ближе к углу.
        if hp_percent > 8.0 {
            continue;
        }
        // CP над каналом, если оранжевая полоска ещё есть (монстр снимает сразу
        // HP, и CP часто полон). Ищем полоску, ближайшую к каналу, а не к верху
        // кадра — иначе оранжевый текст имени/уровня подменит настоящую CP.
        let (cp_y0, cp_y1) = match nearest_band(
            data,
            width,
            0,
            tb.start,
            0,
            width - 1,
            tb.start,
            4.0,
            is_orange,
        ) {
            Some(cp) => (cp.start, cp.end),
            None => (tb.start.saturating_sub(tb_h), tb.start.saturating_sub(1)),
        };
        // score занижен: при равной близости к углу ничью выигрывает кандидат с
        // красной заливкой (у него score ≥ 1.0), а zero-кандидат — страховка на
        // случай смерти, когда красной заливки нет вовсе.
        let score = 0.5;
        out.push(HudDetection {
            hp_percent,
            bar_width: channel_w as i32,
            bar_height: tb_h as i32,
            hp_rect: BarRect {
                x0: tb_x0 as i32,
                y0: tb.start as i32,
                x1: channel_right as i32,
                y1: tb.end as i32,
            },
            cp_rect: BarRect {
                x0: tb_x0 as i32,
                y0: cp_y0 as i32,
                x1: channel_right as i32,
                y1: cp_y1 as i32,
            },
            mp_rect: BarRect {
                x0: tb_x0 as i32,
                y0: mp.start as i32,
                x1: channel_right as i32,
                y1: mp.end as i32,
            },
            score,
        });
    }
    out
}

/// Расстояние от верхнего левого края группы полосок (верх CP-полосы) до
/// левого верхнего угла клиента. Свой HUD игрока прижат к этому углу;
/// панель группы и рамка цели всегда дальше от него.
fn corner_dist(d: &HudDetection) -> f32 {
    let x = d.cp_rect.x0 as f32;
    let y = d.cp_rect.y0 as f32;
    (x * x + y * y).sqrt()
}

/// Выбирает собственный HUD, а не компактные полоски участников группы.
///
/// У персонажа основная панель заметно шире строк группы. Сначала отсекаем
/// узкие кандидаты (менее 5% ширины клиента), затем среди полноразмерных
/// панелей выбираем ближайшую к левому верхнему углу. Без этого одна HP-полоса
/// участника группы могла попасть в custom-детектор: он допускал отсутствие
/// соседних CP/MP и достраивал их прямоугольники условно.
fn pick_own_hud(cands: &[HudDetection], client_w: usize) -> Option<HudDetection> {
    let min_player_bar_width = client_w.div_ceil(20).max(24) as i32;
    let mut best: Option<(f32, f32, HudDetection)> = None;
    for d in cands.iter().filter(|d| d.bar_width >= min_player_bar_width) {
        let dist = corner_dist(d);
        let take = match best {
            None => true,
            Some((bdist, bscore, _)) => {
                if (dist - bdist).abs() < 2.0 {
                    d.score > bscore
                } else {
                    dist < bdist
                }
            }
        };
        if take {
            best = Some((dist, d.score, *d));
        }
    }
    best.map(|(_, _, d)| d)
}

/// Возвращает (процент заполнения HP, заполнено пикселей, правый красный пиксель).
fn hp_fill_percent(
    data: &[u8],
    width: usize,
    hp_y0: usize,
    hp_y1: usize,
    x0: usize,
    x1: usize,
) -> (f32, usize, usize) {
    let span = x1 - x0 + 1;
    let rows = hp_y1 - hp_y0 + 1;
    let mut counts = vec![0u32; span];
    for y in hp_y0..=hp_y1 {
        for x in x0..=x1 {
            let (r, g, b) = pixel(data, width, x, y);
            if is_red(r, g, b) {
                counts[x - x0] += 1;
            }
        }
    }
    // Столбец считается «красным», если красный виден хотя бы в пятой части строк полосы
    // (текст поверх полосы может закрывать часть строк).
    let strong_need = ((rows / 5).max(1)) as u32;
    let mut right_any: Option<usize> = None;
    let mut right_strong: Option<usize> = None;
    for (i, &c) in counts.iter().enumerate() {
        if c > 0 {
            right_any = Some(i);
        }
        if c >= strong_need {
            right_strong = Some(i);
        }
    }
    let right = right_strong.or(right_any);
    match right {
        Some(i) => {
            let filled = i + 1;
            let pct = (filled as f32 / span as f32 * 100.0).clamp(0.0, 100.0);
            (pct, filled, right_any.map_or(0, |v| v + 1))
        }
        None => (0.0, 0, 0),
    }
}

/// Симулирует HP = 0% на копии кадра в памяти (реальный экран не трогает).
///
/// Находит полосу HP тем же детектором (`detect_hud`) и закрашивает красную
/// заливку цветом пустой полосы: самым частым тёмно-бордовым цветом
/// (`is_dark_red`) внутри полосы, а если sampling нечего взять — (43, 24, 21),
/// цветом пустой полосы из реального L2. После закраски детектор запускается
/// повторно: полоса должна распознаться как пустая (HP ≈ 0%).
///
/// Возвращает детекцию на изменённом кадре. Ошибки: детектор не нашёл HUD на
/// исходном кадре или не распознал полосу после симуляции. Порог тревоги
/// проверяет вызывающий код (порог живёт в мониторе, не здесь).
pub fn simulate_death_hp_zero(
    data: &mut [u8],
    width: usize,
    height: usize,
    client_w: usize,
) -> Result<HudDetection, String> {
    let det = detect_hud(data, width, height, client_w)
        .ok_or("детектор не нашёл HUD в области сканирования (полосы не видны)")?;
    let rect = det.hp_rect;
    let x0 = (rect.x0.max(0) as usize).min(width.saturating_sub(1));
    let x1 = (rect.x1 as usize).min(width.saturating_sub(1));
    let y0 = (rect.y0.max(0) as usize).min(height.saturating_sub(1));
    let y1 = (rect.y1 as usize).min(height.saturating_sub(1));

    // 1. Цвет пустой полосы: самый частый тёмно-бордовый пиксель внутри её
    //   RECT (пустая часть заливки уже есть на кадре при HP < 100%).
    let mut empty_colors: Vec<((i32, i32, i32), usize)> = Vec::new();
    for y in y0..=y1 {
        for x in x0..=x1 {
            let i = (y * width + x) * 4;
            let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
            if is_dark_red(r, g, b) {
                match empty_colors.iter_mut().find(|(c, _)| *c == (r, g, b)) {
                    Some(&mut (_, ref mut n)) => *n += 1,
                    None => empty_colors.push(((r, g, b), 1)),
                }
            }
        }
    }
    let fill_color = empty_colors
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(c, _)| c)
        .unwrap_or((43, 24, 21));

    // 2. Закраска красной заливки (и «тёплой» подсветки сверху) цветом пустой
    //    полосы. Условие `g*100 < r*60` отсекает оранжевую CP-полоску.
    for y in y0..=y1 {
        for x in x0..=x1 {
            let i = (y * width + x) * 4;
            let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
            let soft = r >= 85 && r - g >= 30 && r - b >= 25 && g * 100 < r * 60;
            if is_red(r, g, b) || soft {
                data[i] = fill_color.2 as u8; // B
                data[i + 1] = fill_color.1 as u8; // G
                data[i + 2] = fill_color.0 as u8; // R
            }
        }
    }

    // 3. Проверка: детектор на изменённом кадре должен найти полосу.
    let det2 = detect_hud(data, width, height, client_w)
        .ok_or("детектор не распознал полосу после симуляции HP 0%")?;
    Ok(det2)
}

/// Непрерывные отрезки, где `pred` истинна: `(x0, x1)` включительно.
fn color_runs(counts: &[usize], pred: impl Fn(&usize) -> bool) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut start: Option<usize> = None;
    for (x, c) in counts.iter().enumerate() {
        if pred(c) {
            if start.is_none() {
                start = Some(x);
            }
        } else if let Some(s) = start.take() {
            runs.push((s, x - 1));
        }
    }
    if let Some(s) = start {
        runs.push((s, counts.len() - 1));
    }
    runs
}

/// Тёмный фон диалога «Переподключение»: полосы под рядом кнопок (дно диалога)
/// и над ним (тело диалога) в x-диапазоне кнопок преимущественно тёмные.
/// Отсекает ложные срабатывания на ярком игровом фоне.
fn dialog_background_dark(
    data: &[u8],
    width: usize,
    height: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> bool {
    if x1 <= x0 {
        return false;
    }
    let x1 = x1.min(width.saturating_sub(1));
    let strip = |ya: usize, yb: usize| -> f32 {
        let ya = ya.min(height);
        let yb = yb.min(height);
        if yb <= ya {
            return 0.0;
        }
        let mut dark = 0usize;
        let mut total = 0usize;
        for y in ya..yb {
            for x in x0..=x1 {
                let i = (y * width + x) * 4;
                let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
                total += 1;
                if r.max(g).max(b) <= 75 {
                    dark += 1;
                }
            }
        }
        if total == 0 {
            0.0
        } else {
            dark as f32 / total as f32
        }
    };
    let below = strip(y1 + 1, y1 + 1 + 14);
    let above = strip(y0.saturating_sub(14), y0);
    below >= 0.5 && above >= 0.3
}

/// Светлый текст на кнопке: доля пикселей с яркостью (r+g+b)/3 >= 125 внутри
/// прямоугольника кнопки хотя бы 2%. На однотонной кнопке надписи нет — отбраковка.
/// Порог 125 вместо 140: у реальной бордовой «Выход» L2 светлые надписи дают
/// лишь ~2.3% пикселей с luma ≥ 130 (замер на живом кадре 4K), порог 140
/// отбраковывал настоящий диалог.
fn button_has_text(data: &[u8], width: usize, x0: usize, x1: usize, y0: usize, y1: usize) -> bool {
    if x1 <= x0 || y1 <= y0 {
        return false;
    }
    let x1 = x1.min(width.saturating_sub(1));
    let mut bright = 0usize;
    let mut total = 0usize;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let i = (y * width + x) * 4;
            let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
            total += 1;
            if (r + g + b) / 3 >= 125 {
                bright += 1;
            }
        }
    }
    total > 0 && (bright as f32 / total as f32) >= 0.02
}

/// Доля светлых пикселей внутри прямоугольника кнопки — для диагностики.
fn button_text_share(data: &[u8], width: usize, x0: usize, x1: usize, y0: usize, y1: usize) -> f32 {
    let x1 = x1.min(width.saturating_sub(1));
    let mut bright = 0usize;
    let mut total = 0usize;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let i = (y * width + x) * 4;
            let (r, g, b) = (data[i + 2] as i32, data[i + 1] as i32, data[i] as i32);
            total += 1;
            if (r + g + b) / 3 >= 125 {
                bright += 1;
            }
        }
    }
    if total == 0 {
        0.0
    } else {
        bright as f32 / total as f32
    }
}

/// Эффективные ворота детектора дисконнекта: масштабируются от высоты
/// центрального кропа (референс 4K 2294×1123 — реальный диалог: кнопки ~189 px,
/// полоса ~48 px, зазор 21-22 px). На меньших кропах (1080p, 720p, маленькое
/// окно) всё уменьшается пропорционально, защита от ложных срабатываний
/// остаётся: максимальная ширина абсолютная (400), aspect, тёмный фон и
/// доля света в % не зависят от разрешения.
#[derive(Debug, Clone, Copy)]
pub struct DisconnectGates {
    pub min_btn_w: usize,
    pub max_btn_w: usize,
    pub band_min_h: usize,
    pub band_max_h: usize,
    pub min_green_row: usize,
    pub min_red_row: usize,
}

impl DisconnectGates {
    pub fn for_crop(crop_h: usize) -> DisconnectGates {
        let min_btn_w = (crop_h / 40).max(12);
        DisconnectGates {
            min_btn_w,
            max_btn_w: 400,
            band_min_h: 4,
            band_max_h: (crop_h / 12).max(12),
            min_green_row: (min_btn_w / 2).max(6),
            min_red_row: (min_btn_w / 2).max(4),
        }
    }

    /// Максимальный зазор между кнопками: пропорционален высоте полосы
    /// (у реального диалога зазор ≈ 0.44 высоты полосы).
    pub fn gap_max(&self, band_h: usize) -> usize {
        (band_h * 3 / 5).max(4)
    }
}

/// Итоги анализа кадра детектором дисконнекта — для диагностики теста:
/// размер кропа, счётчики цветов, есть ли строка с обоими цветами, прошёл ли
/// кандидат зазор/ширина/aspect, есть ли тёмный фон и светлый текст.
#[derive(Debug, Clone)]
pub struct DisconnectReport {
    pub crop: (usize, usize),
    pub green_px: usize,
    pub red_px: usize,
    /// Первая полоса строк, где в одной строке есть и зелёный, и красный цвет.
    pub band: Option<(usize, usize)>,
    /// Высота первой полосы (динамические ворота — см. `DisconnectGates`).
    pub band_h: Option<usize>,
    /// Первый кандидат-пара: зелёный отрезок слева, красный справа.
    pub green_run: Option<(usize, usize)>,
    pub red_run: Option<(usize, usize)>,
    pub widths_ok: Option<bool>,
    pub aspect_ok: Option<bool>,
    pub gap_ok: Option<bool>,
    /// Фактический зазор между кандидатами (px), если красный справа.
    pub gap_px: Option<usize>,
    /// Доли светлого текста на зелёной/красной кнопке (0..1).
    pub text_share: Option<(f32, f32)>,
    pub dark_bg: bool,
    pub text_ok: bool,
    pub detected: bool,
}

impl DisconnectReport {
    /// Краткая диагностика для UI и лога теста (несколько строк).
    pub fn summary(&self) -> String {
        let flag = |b: Option<bool>| match b {
            Some(true) => "да",
            Some(false) => "нет",
            None => "— (кандидат не найден)",
        };
        let gates = DisconnectGates::for_crop(self.crop.1);
        let gap_max = gates.gap_max(self.band_h.unwrap_or(0));
        let band_line = match (self.band, self.band_h) {
            (Some((y0, y1)), Some(h)) => format!(
                "есть (строки {y0}..{y1}, высота {h} px, нужно {}..{})",
                gates.band_min_h, gates.band_max_h
            ),
            (Some((y0, y1)), None) => format!("есть (строки {y0}..{y1})"),
            (None, _) => "нет".to_string(),
        };
        let runs_line = match (self.green_run, self.red_run) {
            (Some((gx0, gx1)), Some((rx0, rx1))) => format!(
                "зелёный отрезок {gx0}..{gx1} (ширина {} px), красный {rx0}..{rx1} (ширина {} px)",
                gx1 - gx0 + 1,
                rx1 - rx0 + 1
            ),
            _ => "кандидаты не найдены".to_string(),
        };
        let gap_line = match self.gap_px {
            Some(g) => format!("{} px (порог ≤ {})", g, gap_max),
            None => "— (красный не справа)".to_string(),
        };
        let text_line = match self.text_share {
            Some((gs, rs)) => format!(
                "зелёная {:.1}%, красная {:.1}% (порог ≥ 2%)",
                gs * 100.0,
                rs * 100.0
            ),
            None => "— (кандидат не найден)".to_string(),
        };
        format!(
            "кроп {}×{} px; зелёных px: {}, красных px: {}\nстрока с обоими цветами: {}\n{}\nширина кнопки {}..{}: {}; aspect ≥ 2.0: {}; зазор: {}\nдоля светлого текста: {}\nтёмный фон вокруг кнопок: {}; светлый текст на кнопках: {}",
            self.crop.0,
            self.crop.1,
            self.green_px,
            self.red_px,
            band_line,
            runs_line,
            gates.min_btn_w,
            gates.max_btn_w,
            flag(self.widths_ok),
            flag(self.aspect_ok),
            gap_line,
            text_line,
            if self.dark_bg { "да" } else { "нет" },
            if self.text_ok { "да" } else { "нет" },
        )
    }
}

/// Детектор окна «Переподключение» Lineage II (дисконнект).
///
/// Ищет узнаваемую раскладку диалога: тёмный фон, две кнопки в одну строку —
/// приглушённая оливково-зелёная «Переподключение» слева и тёмно-бордовая
/// «Выход» справа, светлый текст на кнопках, тёмный фон диалога вокруг.
/// Детектор чисто цветовой и геометрический: не зависит от разрешения/DPI,
/// работает без внешних шаблонов и OCR. Пороги выставлены с запасом под
/// тусклые реальные цвета L2 — не теряем тусклые кнопки.
///
/// Ложные срабатывания отсекаются: полоски HUD — вертикальный стек (в одной
/// строке их нет), яркие полосы без тёмного фона, кнопки без светлого текста.
/// Возвращает `true`, если окно переподключения распознано.
pub fn detect_disconnect(data: &[u8], width: usize, height: usize) -> bool {
    analyze_disconnect(data, width, height).detected
}

/// Полный анализ кадра: те же ворота, что и в `detect_disconnect`, плюс
/// сборка диагностики для первого кандидата-пары (отчёт теста дисконнекта).
pub fn analyze_disconnect(data: &[u8], width: usize, height: usize) -> DisconnectReport {
    let mut rep = DisconnectReport {
        crop: (width, height),
        green_px: 0,
        red_px: 0,
        band: None,
        band_h: None,
        green_run: None,
        red_run: None,
        widths_ok: None,
        aspect_ok: None,
        gap_ok: None,
        gap_px: None,
        text_share: None,
        dark_bg: false,
        text_ok: false,
        detected: false,
    };
    if width < 160 || height < 80 || !has_valid_bgra_len(data, width, height) {
        return rep;
    }
    let gates = DisconnectGates::for_crop(height);
    // Пороги с запасом под тусклые реальные цвета L2: оливково-зелёная кнопка
    // «Переподключение» и бордовая «Выход» могут быть темнее и менее
    // насыщенными, чем идеальные — мягкие границы (g 45..195, r 55..215) и
    // малые различия (g ≥ r+5, r ≥ g+15); ограничители g/b ≤ 125 отсеивают
    // яркие красные элементы интерфейса.
    let green_btn = |r: i32, g: i32, b: i32| (45..=195).contains(&g) && g >= r + 5 && g >= b + 10;
    let red_btn = |r: i32, g: i32, b: i32| {
        (55..=215).contains(&r) && r >= g + 15 && r >= b + 15 && g <= 125 && b <= 125
    };

    // 1. Построчные счётчики зелёных и красных пикселей.
    let mut row_green = vec![0usize; height];
    let mut row_red = vec![0usize; height];
    for y in 0..height {
        let row_start = y * width * 4;
        let row = &data[row_start..row_start + width * 4];
        for x in 0..width {
            let i = x * 4;
            let (r, g, b) = (row[i + 2] as i32, row[i + 1] as i32, row[i] as i32);
            if green_btn(r, g, b) {
                row_green[y] += 1;
                rep.green_px += 1;
            }
            if red_btn(r, g, b) {
                row_red[y] += 1;
                rep.red_px += 1;
            }
        }
    }

    // 2. Полосы строк, где в одной строке есть и зелёная, и красная кнопка.
    // Пороги строк пропорциональны минимальной ширине кнопки (масштаб кропа).
    let min_green = gates.min_green_row;
    let min_red = gates.min_red_row;
    let mut bands: Vec<(usize, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for y in 0..height {
        let both = row_green[y] >= min_green && row_red[y] >= min_red;
        if both {
            if start.is_none() {
                start = Some(y);
            }
        } else if let Some(s) = start.take() {
            bands.push((s, y - 1));
        }
    }
    if let Some(s) = start {
        bands.push((s, height - 1));
    }
    rep.band = bands.first().copied();

    // 3. Для каждой полосы: зелёный отрезок слева + красный справа в одну строку.
    for (y0, y1) in bands {
        let band_h = y1 - y0 + 1;
        if rep.band == Some((y0, y1)) {
            rep.band_h = Some(band_h);
        }
        if band_h < gates.band_min_h || band_h > gates.band_max_h {
            continue;
        }
        let mut col_green = vec![0usize; width];
        let mut col_red = vec![0usize; width];
        for y in y0..=y1 {
            let row_start = y * width * 4;
            let row = &data[row_start..row_start + width * 4];
            for x in 0..width {
                let i = x * 4;
                let (r, g, b) = (row[i + 2] as i32, row[i + 1] as i32, row[i] as i32);
                if green_btn(r, g, b) {
                    col_green[x] += 1;
                }
                if red_btn(r, g, b) {
                    col_red[x] += 1;
                }
            }
        }
        let need = (band_h / 3).max(2);
        let g_runs = color_runs(&col_green, |c| *c >= need);
        let r_runs = color_runs(&col_red, |c| *c >= need);
        for &(gx0, gx1) in &g_runs {
            let gw = gx1 - gx0 + 1;
            if gw < gates.min_btn_w || gw > gates.max_btn_w || (gw as f32 / band_h as f32) < 2.0 {
                continue;
            }
            for &(rx0, rx1) in &r_runs {
                let rw = rx1 - rx0 + 1;
                // Диагностика первого кандидата — даже если он не прошёл ворота.
                if rep.green_run.is_none() {
                    rep.green_run = Some((gx0, gx1));
                    rep.red_run = Some((rx0, rx1));
                    rep.widths_ok = Some(
                        gw >= gates.min_btn_w
                            && gw <= gates.max_btn_w
                            && rw >= gates.min_btn_w
                            && rw <= gates.max_btn_w,
                    );
                    rep.aspect_ok = Some(
                        (gw as f32 / band_h as f32) >= 2.0 && (rw as f32 / band_h as f32) >= 2.0,
                    );
                    rep.gap_ok = Some(rx0 > gx1 && rx0 - gx1 - 1 <= gates.gap_max(band_h));
                    if rx0 > gx1 {
                        rep.gap_px = Some(rx0 - gx1 - 1);
                        rep.dark_bg = dialog_background_dark(data, width, height, gx0, rx1, y0, y1);
                        rep.text_share = Some((
                            button_text_share(data, width, gx0, gx1, y0, y1),
                            button_text_share(data, width, rx0, rx1, y0, y1),
                        ));
                        rep.text_ok =
                            rep.text_share.unwrap().0 >= 0.02 && rep.text_share.unwrap().1 >= 0.02;
                    }
                }
                if rw < gates.min_btn_w || rw > gates.max_btn_w || (rw as f32 / band_h as f32) < 2.0
                {
                    continue;
                }
                // Зазор пропорционален высоте полосы кнопок (у реального
                // диалога L2 зазор ≈ 0.44 полосы: на 4K 21-22 px при полосе
                // 48 px). На меньших кропах зазор уменьшается пропорционально.
                if rx0 <= gx1 || rx0 - gx1 - 1 > gates.gap_max(band_h) {
                    continue;
                }
                if dialog_background_dark(data, width, height, gx0, rx1, y0, y1)
                    && button_has_text(data, width, gx0, gx1, y0, y1)
                    && button_has_text(data, width, rx0, rx1, y0, y1)
                {
                    rep.detected = true;
                    return rep;
                }
            }
        }
    }
    rep
}

/// Рисует на копии кадра имитацию окна «Переподключение» — для кнопки
/// «Тест дисконнекта». Реальный экран и окно игры не трогаются: работа идёт
/// на переданном буфере (копии кадра центра клиентской области).
///
/// Цвета — реалистичные приглушённые цвета L2 (оливково-зелёная «Переподключение»
/// и тёмно-бордовая «Выход»), чуть в стороне от порогов `detect_disconnect`:
/// тест проверяет запас по допуску, а не идеальное совпадение. Геометрия
/// ПРОПОРЦИОНАЛЬНАЯ: диалог занимает ~30% ширины и ~20% высоты кропа, кнопки
/// и зазор масштабируются вместе с кропом — имитация соответствует реальному
/// диалогу на 4K, 1080p, 720p и маленьких окнах, поэтому детектор (с
/// масштабируемыми воротами `DisconnectGates`) распознаёт её на любом размере.
pub fn simulate_disconnect_dialog(
    data: &mut [u8],
    width: usize,
    height: usize,
) -> Result<(), String> {
    if width < 200 || height < 120 || !has_valid_bgra_len(data, width, height) {
        return Err("кадр центра клиента слишком мал для имитации окна переподключения".into());
    }
    let mut put = |x: usize, y: usize, r: i32, g: i32, b: i32| {
        if x < width && y < height {
            let i = (y * width + x) * 4;
            data[i] = b.clamp(0, 255) as u8;
            data[i + 1] = g.clamp(0, 255) as u8;
            data[i + 2] = r.clamp(0, 255) as u8;
            data[i + 3] = 255;
        }
    };
    let mut fill = |x0: usize, y0: usize, w: usize, h: usize, r: i32, g: i32, b: i32| {
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                put(x, y, r, g, b);
            }
        }
    };

    // Тёмный диалог по центру кадра (RGB ~25..40 — как настоящий диалог L2),
    // размер пропорционален кропу.
    let dw = (width * 30 / 100).clamp(120, width.saturating_sub(8));
    let dh = (height * 20 / 100).clamp(40, height.saturating_sub(8));
    let dx = (width - dw) / 2;
    let dy = (height - dh) / 2;
    fill(dx, dy, dw, dh, 32, 34, 40);

    // Кнопки внизу диалога, в одну строку: приглушённая оливково-зелёная слева,
    // приглушённая тёмно-бордовая справа. Всё в воротах детектора при любом
    // размере кропа: ширина/высота/зазор пропорциональны диалогу.
    let btn_h = (dh / 6).clamp(8, 40);
    let bottom = (dh / 3).clamp(10, 30); // тёмное дно диалога под кнопками
    let gap = (btn_h * 2 / 5).max(4);
    let margin = (dw / 8).clamp(6, 48);
    let btn_w = ((dw - 2 * margin - gap) / 2).clamp(20, 380);
    let by = dy + dh - btn_h - bottom;

    fill(dx + margin, by, btn_w, btn_h, 95, 115, 55); // «Переподключение» — оливковый
    fill(dx + margin + btn_w + gap, by, btn_w, btn_h, 120, 45, 45); // «Выход» — бордовый

    // Светлый текст на кнопках (надписи, RGB ~210, luma ≥ 125) и строка
    // текста диалога сверху.
    let text_w = (btn_w * 3 / 5).max(12);
    for bx in [dx + margin, dx + margin + btn_w + gap] {
        let ty = by + btn_h / 2 - 3;
        fill(bx + (btn_w - text_w) / 2, ty, text_w, 2, 210, 210, 210);
        fill(
            bx + (btn_w - text_w) / 2,
            (ty + 5).min(by + btn_h - 1),
            text_w,
            2,
            210,
            210,
            210,
        );
    }
    // Строка текста диалога над кнопками (редкая, чтобы фон сверху оставался тёмным).
    let line_w = (dw * 2 / 3).max(40);
    let ly = dy + (dh / 6).clamp(8, 20);
    fill(dx + (dw - line_w) / 2, ly, line_w, 2, 185, 185, 190);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Тёмный «игровой» фон с лёгким градиентом и шумом.
    fn dark_background(rw: usize, rh: usize) -> Vec<u8> {
        let mut data = vec![0u8; rw * rh * 4];
        for y in 0..rh {
            for x in 0..rw {
                let n = ((x * 37 + y * 17) % 11) as i32;
                let r = 12 + n / 3;
                let g = 20 + (y * 10 / rh.max(1)) as i32 + n / 2;
                let b = 28 + (x * 8 / rw.max(1)) as i32 + n / 2;
                let i = (y * rw + x) * 4;
                data[i] = b as u8;
                data[i + 1] = g as u8;
                data[i + 2] = r as u8;
                data[i + 3] = 255;
            }
        }
        data
    }

    #[inline]
    #[allow(clippy::too_many_arguments)] // Один пиксель: цвет и позиция — параметры операции.
    fn put_px(data: &mut [u8], rw: usize, rh: usize, x: usize, y: usize, r: i32, g: i32, b: i32) {
        if x < rw && y < rh {
            let i = (y * rw + x) * 4;
            data[i] = b.clamp(0, 255) as u8;
            data[i + 1] = g.clamp(0, 255) as u8;
            data[i + 2] = r.clamp(0, 255) as u8;
            data[i + 3] = 255;
        }
    }

    /// Залитая прямоугольная область (x0..=x1, y0..=y1) — для тестов кнопок.
    #[allow(clippy::too_many_arguments)] // Тестовый помощник для заливки цветного прямоугольника.
    fn fill_rect(
        data: &mut [u8],
        rw: usize,
        rh: usize,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
        r: i32,
        g: i32,
        b: i32,
    ) {
        for y in y0..=y1 {
            for x in x0..=x1 {
                put_px(data, rw, rh, x, y, r, g, b);
            }
        }
    }

    /// Упрощённая группа полосок (CP сверху, HP, MP) без рамки и текста —
    /// для тестов конкуренции своего HUD с полосками панели группы.
    /// Цвета совпадают с настоящими: оранжевая CP, красная/тёмно-бордовая HP,
    /// синяя MP. `fill` — доля красной заливки HP (0..1).
    #[allow(clippy::too_many_arguments)]
    fn draw_simple_bars(
        data: &mut [u8],
        rw: usize,
        rh: usize,
        x0: usize,
        y_cp: usize,
        bar_w: usize,
        bar_h: usize,
        step: usize,
        fill: f32,
    ) {
        for row in 0..bar_h {
            for col in 0..bar_w {
                // CP — оранжевая.
                put_px(data, rw, rh, x0 + col, y_cp + row, 135, 82, 1);
                // HP — красная заливка слева, тёмно-бордовый фон справа.
                let filled = (fill.clamp(0.0, 1.0) * bar_w as f32).round() as usize;
                let hp = if col < filled {
                    (118, 22, 13)
                } else {
                    (43, 24, 21)
                };
                put_px(data, rw, rh, x0 + col, y_cp + step + row, hp.0, hp.1, hp.2);
                // MP — синяя.
                put_px(data, rw, rh, x0 + col, y_cp + 2 * step + row, 4, 50, 132);
            }
        }
    }

    /// Рисует синтетический HUD, пропорциональный разрешению клиента.
    fn synthetic_hud(
        client_w: usize,
        client_h: usize,
        hud_x: usize,
        hud_y: usize,
        fill: f32,
    ) -> (Vec<u8>, usize, usize) {
        let rw = (client_w * 60 / 100).max(120);
        let rh = (client_h * 50 / 100).max(60);
        let mut data = dark_background(rw, rh);

        let s = client_w as f32 / 3811.0;
        let bar_w = ((267.0 * s).round() as usize).max(30);
        let bar_h = ((15.0 * s).round() as usize).clamp(4, 22);
        let step = ((21.5 * s).round() as usize).max(bar_h + 2);
        let x0 = hud_x.min(rw.saturating_sub(bar_w + 2));
        let y_cp = hud_y.min(rh.saturating_sub(2 * step + bar_h + 2));
        let y_hp = y_cp + step;
        let y_mp = y_hp + step;

        let put = |data: &mut [u8], x: usize, y: usize, r: i32, g: i32, b: i32| {
            if x < rw && y < rh {
                let i = (y * rw + x) * 4;
                data[i] = b.clamp(0, 255) as u8;
                data[i + 1] = g.clamp(0, 255) as u8;
                data[i + 2] = r.clamp(0, 255) as u8;
                data[i + 3] = 255;
            }
        };

        // Рамка окна HUD.
        for y in (y_cp.saturating_sub(4))..(y_mp + bar_h + 4).min(rh) {
            for x in (x0.saturating_sub(4))..(x0 + bar_w + 4).min(rw) {
                let border = x < x0 || x >= x0 + bar_w || y < y_cp || y >= y_mp + bar_h;
                if border {
                    put(&mut data, x, y, 24, 28, 32);
                }
            }
        }

        for row in 0..bar_h {
            let t = row as f32 / (bar_h - 1).max(1) as f32;
            for col in 0..bar_w {
                // CP: оранжевая.
                let (r, g, b) = if t < 0.25 {
                    (110 + 40 * t as i32, 70 + 25 * t as i32, 10)
                } else if t > 0.8 {
                    (160, 100, 0)
                } else {
                    (135, 82, 1)
                };
                put(&mut data, x0 + col, y_cp + row, r, g, b);

                // HP: красная заливка слева, тёмно-бордовый фон справа.
                let filled_cols = (fill.clamp(0.0, 1.0) * bar_w as f32).round() as usize;
                let (r, g, b) = if col < filled_cols {
                    if t < 0.3 {
                        (100 + 25 * t as i32, 22, 14)
                    } else if t > 0.75 {
                        (150, 33, 22)
                    } else {
                        (118, 22, 13)
                    }
                } else if t < 0.2 {
                    (52, 30, 26)
                } else {
                    (43, 24, 21)
                };
                put(&mut data, x0 + col, y_hp + row, r, g, b);

                // MP: синяя.
                let (r, g, b) = if t < 0.25 {
                    (9, 46, 110)
                } else if t > 0.8 {
                    (5, 62, 154)
                } else {
                    (4, 50, 132)
                };
                put(&mut data, x0 + col, y_mp + row, r, g, b);
            }
        }

        // Имитация текста поверх полос (серые штрихи).
        let stripe_w = (bar_w / 90).max(1);
        for (bar_y, fracs) in [
            (y_cp, &[0.08, 0.16, 0.30, 0.45, 0.62, 0.80][..]),
            (y_hp, &[0.08, 0.17, 0.32, 0.44, 0.58, 0.74, 0.88][..]),
            (y_mp, &[0.08, 0.18, 0.31, 0.47, 0.60, 0.76, 0.90][..]),
        ] {
            for &f in fracs {
                let sx = x0 + (f * bar_w as f32) as usize;
                for row in (bar_h / 5)..(bar_h - bar_h / 5).max(bar_h / 5 + 1) {
                    for k in 0..stripe_w {
                        put(&mut data, sx + k, bar_y + row, 150, 150, 150);
                    }
                }
            }
        }
        (data, rw, rh)
    }

    #[test]
    fn finds_hud_at_many_resolutions_and_fills() {
        for &(cw, ch) in &[
            (1280usize, 720usize),
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
        ] {
            for &fill in &[0.0f32, 0.05, 0.10, 0.14, 0.16, 0.5, 1.0] {
                for &(hx, hy) in &[(8usize, 8usize), (24, 16), (60, 30)] {
                    let (data, rw, rh) = synthetic_hud(cw, ch, hx, hy, fill);
                    let det = detect_hud(&data, rw, rh, cw).unwrap_or_else(|| {
                        panic!("HUD not found at {cw}x{ch}, fill={fill}, pos=({hx},{hy})")
                    });
                    let tolerance = 100.0 / det.bar_width as f32 + 0.5;
                    assert!(
                        (det.hp_percent - fill * 100.0).abs() <= tolerance,
                        "fill mismatch at {cw}x{ch}, fill={fill}: got {:.2}% (bar w={} h={})",
                        det.hp_percent,
                        det.bar_width,
                        det.bar_height
                    );
                    assert!(det.hp_rect.y1 < det.mp_rect.y0);
                    assert!(det.cp_rect.y1 < det.hp_rect.y0);
                }
            }
        }
    }

    #[test]
    fn simulated_death_frame_is_recognized_as_zero_hp() {
        // Реалистичный живой кадр: заливка 84.8%.
        let (cw, ch) = (1920usize, 1080usize);
        let (mut data, rw, rh) = synthetic_hud(cw, ch, 8, 8, 0.848);
        let det0 = detect_hud(&data, rw, rh, cw).expect("HUD должен находиться на живом кадре");
        let tolerance = 100.0 / det0.bar_width as f32 + 0.5;
        assert!(
            (det0.hp_percent - 84.8).abs() <= tolerance,
            "живой кадр: ожидалось ~84.8%, получено {:.2}%",
            det0.hp_percent
        );

        // Симуляция смерти на копии в памяти: детектор сам должен
        // распознать пустую полосу (без force-флагов).
        let det = simulate_death_hp_zero(&mut data, rw, rh, cw)
            .expect("симуляция должна удасться на кадре с найденным HUD");
        assert!(
            det.hp_percent < 15.0,
            "после симуляции детектор должен видеть смерть: {:.2}%",
            det.hp_percent
        );
    }

    #[test]
    fn simulated_disconnect_dialog_is_detected() {
        // Кадр области сканирования (как при кнопке «Тест дисконнекта»):
        // имитация окна переподключения должна распознаваться детектором сама.
        let (w, h) = (400usize, 200usize);
        let mut data = dark_background(w, h);
        simulate_disconnect_dialog(&mut data, w, h).expect("имитация должна рисоваться");
        assert!(
            detect_disconnect(&data, w, h),
            "детектор должен распознать имитацию окна переподключения"
        );
    }

    #[test]
    fn malformed_bgra_dimensions_are_rejected_without_panics() {
        assert!(detect_hud(&[], usize::MAX, usize::MAX, usize::MAX).is_none());
        assert!(detect_hud_all(&[], usize::MAX, usize::MAX, usize::MAX).is_empty());
        assert!(!analyze_disconnect(&[], usize::MAX, usize::MAX).detected);
        let mut tiny = vec![0u8; 4];
        assert!(simulate_disconnect_dialog(&mut tiny, usize::MAX, usize::MAX).is_err());
    }

    #[test]
    fn plain_frame_has_no_disconnect() {
        let (w, h) = (400usize, 200usize);
        let data = dark_background(w, h);
        assert!(!detect_disconnect(&data, w, h));
    }

    #[test]
    fn stacked_hud_bars_are_not_disconnect() {
        // Вертикальный стек полосок (как HUD): зелёная VP над красной HP — это
        // не две кнопки в одну строку, дисконнект распознаваться не должен.
        let (w, h) = (400usize, 200usize);
        let mut data = dark_background(w, h);
        for x in 40..240 {
            for y in 40..56 {
                put_px(&mut data, w, h, x, y, 58, 138, 58);
            }
            for y in 70..86 {
                put_px(&mut data, w, h, x, y, 120, 40, 35);
            }
        }
        assert!(
            !detect_disconnect(&data, w, h),
            "вертикальный стек полосок не должен считаться дисконнектом"
        );
    }

    #[test]
    fn buttons_without_dark_background_are_not_disconnect() {
        // Кнопки в одну строку, но на ярком фоне: тёмный фон диалога отсутствует.
        let (w, h) = (400usize, 200usize);
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                data[i] = 150; // B
                data[i + 1] = 160; // G
                data[i + 2] = 170; // R — яркий фон
                data[i + 3] = 255;
            }
        }
        for x in 40..160 {
            for y in 94..106 {
                put_px(&mut data, w, h, x, y, 58, 138, 58);
            }
        }
        for x in 167..288 {
            for y in 94..106 {
                put_px(&mut data, w, h, x, y, 120, 40, 35);
            }
        }
        for x in 60..140 {
            put_px(&mut data, w, h, x, 99, 205, 205, 205);
            put_px(&mut data, w, h, x, 100, 205, 205, 205);
        }
        for x in 200..280 {
            put_px(&mut data, w, h, x, 99, 205, 205, 205);
            put_px(&mut data, w, h, x, 100, 205, 205, 205);
        }
        assert!(
            !detect_disconnect(&data, w, h),
            "яркий фон не должен считаться тёмным диалогом"
        );
    }

    #[test]
    fn dull_realistic_l2_buttons_are_detected() {
        // Реалистичные тусклые цвета L2: оливково-зелёная «Переподключение» и
        // бордовая «Выход» — чуть в стороне от порогов детектора (не идеальные
        // (0,200,0)/(200,0,0)). Тест проверяет запас по допуску порогов.
        let (w, h) = (400usize, 200usize);
        let mut data = dark_background(w, h);
        for x in 40..160 {
            for y in 94..106 {
                put_px(&mut data, w, h, x, y, 94, 108, 60); // оливково-зелёная
            }
        }
        for x in 167..288 {
            for y in 94..106 {
                put_px(&mut data, w, h, x, y, 122, 58, 55); // бордовая
            }
        }
        for x in 60..140 {
            put_px(&mut data, w, h, x, 99, 205, 205, 205);
            put_px(&mut data, w, h, x, 100, 205, 205, 205);
        }
        for x in 200..280 {
            put_px(&mut data, w, h, x, 99, 205, 205, 205);
            put_px(&mut data, w, h, x, 100, 205, 205, 205);
        }
        assert!(
            detect_disconnect(&data, w, h),
            "детектор должен ловить реалистичные тусклые цвета кнопок L2"
        );
    }

    #[test]
    fn simulated_disconnect_dialog_is_detected_on_large_crop() {
        // Регрессия 4K: имитация нарисована ПРОПОРЦИОНАЛЬНО кропу, а ворота
        // детектора масштабируются от высоты кропа (DisconnectGates) — на
        // большом кропе 4K имитация всё равно проходит без force-флага.
        let (w, h) = (2304usize, 1296usize); // ~центральный кроп 4K-клиента
        let mut data = dark_background(w, h);
        simulate_disconnect_dialog(&mut data, w, h).expect("имитация должна рисоваться");
        assert!(
            detect_disconnect(&data, w, h),
            "детектор должен распознавать имитацию на большом кропе (регрессия 4K)"
        );
    }

    #[test]
    fn hud_bars_without_text_are_not_disconnect() {
        // Яркие полоски HUD в центре кропа без диалога: тёмный фон вокруг
        // есть, кандидаты по ширине/зазору проходят, но светлого текста на
        // кнопках нет — отбраковка по вороту текста.
        let (w, h) = (400usize, 200usize);
        let mut data = dark_background(w, h);
        for x in 100..220 {
            for y in 94..106 {
                put_px(&mut data, w, h, x, y, 95, 115, 55);
            }
        }
        for x in 227..294 {
            for y in 94..106 {
                put_px(&mut data, w, h, x, y, 120, 45, 45);
            }
        }
        assert!(
            !detect_disconnect(&data, w, h),
            "полоски без светлого текста не должны считаться диалогом дисконнекта"
        );
    }

    #[test]
    fn real_l2_disconnect_buttons_are_detected() {
        // Регрессия под РЕАЛЬНЫЙ диалог «Переподключение» L2 (замер живого
        // кадра 4K, клиент 3823×2042): оливковая кнопка ~(36,48,29), бордовая
        // ~(71,33,33), фон диалога ~(20,17,14), светлые надписи luma ~125-140.
        // Геометрия пропорциональна кропу 1080p (1152×594): при 4K-замере
        // кнопки 189 px при полосе 48 px и кропе 1123 px — здесь те же доли:
        // кнопки ~95 px, полоса ~25 px, зазор ~10 px.
        let (w, h) = (1152usize, 594usize);
        let mut data = dark_background(w, h);
        fill_rect(&mut data, w, h, 200, 100, 294, 124, 36, 48, 29); // «Переподключение»
        fill_rect(&mut data, w, h, 305, 100, 399, 124, 71, 33, 33); // «Выход»
                                                                    // Светлые надписи на кнопках (luma ~138/140, доля ~9% — ворота ≥ 2%).
        fill_rect(&mut data, w, h, 220, 110, 274, 111, 150, 145, 120);
        fill_rect(&mut data, w, h, 220, 114, 274, 115, 150, 145, 120);
        fill_rect(&mut data, w, h, 325, 110, 379, 111, 160, 140, 120);
        fill_rect(&mut data, w, h, 325, 114, 379, 115, 160, 140, 120);
        assert!(
            detect_disconnect(&data, w, h),
            "детектор должен распознавать реальные тусклые кнопки L2 (регрессия калибровки)"
        );
    }

    #[test]
    fn disconnect_detected_on_4k_reference_crop() {
        // Кроп центра 4K-клиента (2294×1123 — реальный замер живого окна):
        // пропорциональная имитация должна распознаваться.
        let (w, h) = (2294usize, 1123usize);
        let mut data = dark_background(w, h);
        simulate_disconnect_dialog(&mut data, w, h).expect("имитация должна рисоваться");
        assert!(
            detect_disconnect(&data, w, h),
            "4K-референс кроп должен проходить"
        );
    }

    #[test]
    fn disconnect_detected_on_720p_crop() {
        // Кроп центра 1280×720 клиента: диалог и кнопки уменьшены
        // пропорционально, ворота масштабируются от высоты кропа.
        let (w, h) = (768usize, 396usize);
        let mut data = dark_background(w, h);
        simulate_disconnect_dialog(&mut data, w, h).expect("имитация должна рисоваться");
        assert!(detect_disconnect(&data, w, h), "720p-кроп должен проходить");
    }

    #[test]
    fn disconnect_detected_on_small_crop() {
        // Маленький кроп 400×300 с маленьким диалогом (кнопки ~43 px):
        // физически соответствует интерфейсу — должен проходить.
        let (w, h) = (400usize, 300usize);
        let mut data = dark_background(w, h);
        simulate_disconnect_dialog(&mut data, w, h).expect("имитация должна рисоваться");
        assert!(
            detect_disconnect(&data, w, h),
            "маленький кроп должен проходить"
        );
    }

    #[test]
    fn clean_1080p_frame_has_no_disconnect() {
        // Чистый игровой кадр 1080p без диалога: шумные цвета, но ни полосы
        // «зелёный+красный в строке», ни кнопок — детектор молчит.
        let (w, h) = (1152usize, 594usize);
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                data[i] = (30 + (x % 29)) as u8;
                data[i + 1] = (40 + (y % 23)) as u8;
                data[i + 2] = (25 + ((x + y) % 19)) as u8;
                data[i + 3] = 255;
            }
        }
        assert!(
            !detect_disconnect(&data, w, h),
            "чистый кадр 1080p без диалога — false"
        );
    }

    #[test]
    fn plain_background_has_no_hud() {
        let (w, h) = (800usize, 450usize);
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                data[i] = (20 + (x % 13)) as u8;
                data[i + 1] = (30 + (y % 17)) as u8;
                data[i + 2] = (15 + ((x + y) % 11)) as u8;
                data[i + 3] = 255;
            }
        }
        assert!(detect_hud(&data, w, h, 1920).is_none());
    }

    /// Профиль строк цветных пикселей для отладки: где именно полосы HUD.
    /// L2_DIAG_PROFILE — путь к скриншоту; печатает счётчики по строкам 0..300.
    #[test]
    fn diag_row_profile() {
        let Ok(path) = std::env::var("L2_DIAG_PROFILE") else {
            return;
        };
        let img = image::open(path.trim())
            .expect("открыть скриншот")
            .to_rgba8();
        let (w, h) = (img.width() as usize, img.height() as usize);
        let xlimit = 800.min(w);
        println!("изображение {w}x{h}, строки 0..300, x 0..{xlimit}");
        for y in 0..300.min(h) {
            let (mut blue, mut red, mut orange, mut darkred) = (0u32, 0u32, 0u32, 0u32);
            for x in 0..xlimit {
                let p = img.get_pixel(x as u32, y as u32);
                let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
                if is_blue(r, g, b) {
                    blue += 1;
                }
                if is_red(r, g, b) {
                    red += 1;
                }
                if is_orange(r, g, b) {
                    orange += 1;
                }
                if is_dark_red(r, g, b) {
                    darkred += 1;
                }
            }
            if blue + red + orange + darkred > 0 {
                println!("y={y:3} blue={blue:4} red={red:4} orange={orange:4} darkred={darkred:4}");
            }
        }
    }
    /// В группе детектор раньше мог выбрать полоски живых членов группы вместо
    /// своего мёртвого HUD: у полосок группы нет текста поверх, их «уверенность»
    /// выше, и они выигрывали по очкам. Свой HUD прижат к левому верхнему углу —
    /// он и должен выбираться независимо от того, кто жив в группе.
    #[test]
    fn group_party_bars_do_not_override_own_dead_hud() {
        let (cw, ch) = (3811usize, 2037usize);
        let rw = cw * 60 / 100;
        let rh = ch * 50 / 100;
        let mut data = dark_background(rw, rh);
        // Свой HUD в углу, персонаж мёртв (HP 0%).
        draw_simple_bars(&mut data, rw, rh, 8, 8, 267, 15, 21, 0.0);
        // Член группы пониже, жив (HP 100%), полоски меньше.
        draw_simple_bars(&mut data, rw, rh, 58, 346, 134, 8, 11, 1.0);

        let cands = detect_hud_all(&data, rw, rh, cw);
        assert!(
            cands.len() >= 2,
            "должно быть минимум два кандидата (свой HUD и полоска группы), найдено {}",
            cands.len()
        );
        let det = detect_hud(&data, rw, rh, cw).expect("HUD должен находиться");
        assert!(
            det.hp_percent < 1.0,
            "должен выбираться свой мёртвый HUD (0%), а не живая полоска группы: {:.1}%",
            det.hp_percent
        );
        assert!(
            det.mp_rect.y0 < 200,
            "выбрана не своя полоска MP (y={})",
            det.mp_rect.y0
        );
    }

    /// Зеркальный случай: повреждённый член группы не должен подменять свой
    /// полный HUD и вызывать ложную тревогу о смерти.
    #[test]
    fn group_party_low_hp_does_not_override_own_full_hud() {
        let (cw, ch) = (3811usize, 2037usize);
        let rw = cw * 60 / 100;
        let rh = ch * 50 / 100;
        let mut data = dark_background(rw, rh);
        // Свой HUD в углу, персонаж жив (HP 100%).
        draw_simple_bars(&mut data, rw, rh, 8, 8, 267, 15, 21, 1.0);
        // Член группы пониже, повреждён (HP ~10%).
        draw_simple_bars(&mut data, rw, rh, 58, 346, 134, 8, 11, 0.1);

        let det = detect_hud(&data, rw, rh, cw).expect("HUD должен находиться");
        assert!(
            det.hp_percent > 90.0,
            "должен выбираться свой полный HUD, а не повреждённая полоска группы: {:.1}%",
            det.hp_percent
        );
        assert!(
            det.mp_rect.y0 < 200,
            "выбрана не своя полоска MP (y={})",
            det.mp_rect.y0
        );
    }

    /// Даже если участник группы расположен ближе к углу, его компактная
    /// полоска не должна подменять более широкую панель собственного персонажа.
    #[test]
    fn closer_party_member_does_not_override_wider_own_hud() {
        let (cw, ch) = (3811usize, 2037usize);
        let rw = cw * 60 / 100;
        let rh = ch * 50 / 100;
        let mut data = dark_background(rw, rh);

        // Свой HUD ниже и правее, но полноразмерный; HP почти полный.
        draw_simple_bars(&mut data, rw, rh, 8, 220, 267, 15, 21, 1.0);
        // Полоска участника группы ближе к углу, заметно уже и повреждена.
        draw_simple_bars(&mut data, rw, rh, 8, 8, 134, 8, 11, 0.1);

        let cands = detect_hud_all(&data, rw, rh, cw);
        assert!(
            cands.len() >= 2,
            "ожидались кандидаты собственного HUD и участника группы, найдено {}",
            cands.len()
        );
        let det = detect_hud(&data, rw, rh, cw).expect("полноразмерный HUD должен находиться");
        assert!(
            det.bar_width >= 190,
            "должна выбираться широкая панель игрока, выбрана ширина {}",
            det.bar_width
        );
        assert!(
            det.hp_percent > 90.0,
            "HP должен соответствовать своему персонажу, получено {:.1}%",
            det.hp_percent
        );
        assert!(
            det.mp_rect.y0 >= 200,
            "выбрана верхняя полоска группы вместо своего HUD (MP y={})",
            det.mp_rect.y0
        );
    }

    /// Одна компактная HP-панель не является достаточным основанием считать,
    /// что найден собственный HUD: лучше показать «HUD не найден», чем следить
    /// за здоровьем участника группы.
    #[test]
    fn compact_party_bar_alone_is_not_accepted_as_player_hud() {
        let (cw, ch) = (3811usize, 2037usize);
        let rw = cw * 60 / 100;
        let rh = ch * 50 / 100;
        let mut data = dark_background(rw, rh);
        draw_simple_bars(&mut data, rw, rh, 8, 8, 134, 8, 11, 0.4);

        assert!(
            detect_hud(&data, rw, rh, cw).is_none(),
            "компактная полоска группы не должна считаться HUD игрока"
        );
    }

    /// Реалистичный случай панели группы: только компактная HP-полоса,
    /// без CP и MP. Custom-детектор может распознать её как локальный кандидат,
    /// но выбор собственного HUD обязан её отфильтровать по ширине.
    #[test]
    fn single_compact_party_hp_bar_is_not_accepted_as_player_hud() {
        let (cw, ch) = (3811usize, 2037usize);
        let rw = cw * 60 / 100;
        let rh = ch * 50 / 100;
        let mut data = dark_background(rw, rh);

        // Нейтральный фон не проходит is_track за пределами полоски.
        for px in data.as_chunks_mut::<4>().0.iter_mut() {
            px[0] = 90;
            px[1] = 90;
            px[2] = 90;
            px[3] = 255;
        }

        // Одна HP-полоса участника группы: 134 px шириной, 8 px высотой,
        // заполнение 40%, тёмный track справа.
        fill_rect(&mut data, rw, rh, 8, 8, 141, 15, 43, 24, 21);
        fill_rect(&mut data, rw, rh, 8, 8, 61, 15, 118, 22, 13);

        let cands = detect_hud_all(&data, rw, rh, cw);
        assert!(
            cands.iter().any(|d| d.bar_width < 191),
            "ожидался компактный кандидат от одиночной HP-полоски группы"
        );
        assert!(
            detect_hud(&data, rw, rh, cw).is_none(),
            "одна компактная HP-полоса не должна приниматься за HUD игрока"
        );
    }

    /// HP = 0: красной заливки нет и якоря на красный отрезок тоже нет —
    /// срабатывает якорь «CP сверху — тёмный track — MP снизу».
    #[test]
    fn zero_hp_detected_via_track_anchor() {
        let (cw, ch) = (1920usize, 1080usize);
        let rw = cw * 60 / 100;
        let rh = ch * 50 / 100;
        let mut data = dark_background(rw, rh);
        // Нейтральный фон, НЕ проходящий is_track: иначе скан канала убежит
        // за панель в тёмный бэкграунд.
        for px in data.as_chunks_mut::<4>().0.iter_mut() {
            px[0] = 90;
            px[1] = 90;
            px[2] = 90;
            px[3] = 255;
        }
        let bar_w = 135usize;
        let bar_h = 8usize;
        let x0 = 8usize;
        let y_cp = 8usize;
        let step = bar_h + 3;
        let y_hp = y_cp + step;
        let y_mp = y_hp + step;
        // Панель вокруг полосок: цвет, не проходящий ни один предикат track,
        // чтобы строки зазора не слились с фоном.
        for y in (y_cp - 4)..(y_mp + bar_h + 4) {
            for x in (x0 - 4)..(x0 + bar_w + 4) {
                let i = (y * rw + x) * 4;
                data[i] = 120; // B
                data[i + 1] = 90; // G
                data[i + 2] = 60; // R
                data[i + 3] = 255;
            }
        }
        for row in 0..bar_h {
            for col in 0..bar_w {
                let i = ((y_cp + row) * rw + x0 + col) * 4;
                data[i] = 0; // CP золото
                data[i + 1] = 100;
                data[i + 2] = 160;
                let i = ((y_hp + row) * rw + x0 + col) * 4;
                data[i] = 43; // HP = 0: нейтральный серый track
                data[i + 1] = 43;
                data[i + 2] = 43;
                let i = ((y_mp + row) * rw + x0 + col) * 4;
                data[i] = 154; // MP насыщенная синь
                data[i + 1] = 62;
                data[i + 2] = 5;
            }
        }

        let det = detect_hud(&data, rw, rh, cw).expect("HUD при HP=0 должен находиться");
        assert!(
            det.hp_percent < 15.0,
            "HP=0 не должно превышать порог тревоги: {:.1}%",
            det.hp_percent
        );
        assert_eq!(
            det.bar_width as usize, bar_w,
            "ширина канала должна совпадать с шириной полоски"
        );
    }

    /// CP — не якорь: при ударе игрока сначала снимается CP, и к моменту смерти
    /// оранжевой полоски может не быть вовсе (монстры бьют сразу по HP). Якорь —
    /// MP (насыщенная синь) и тёмный канал над ней.
    #[test]
    fn zero_hp_detected_without_cp_anchor() {
        let (cw, ch) = (1920usize, 1080usize);
        let rw = cw * 60 / 100;
        let rh = ch * 50 / 100;
        let mut data = dark_background(rw, rh);
        // Нейтральный фон, НЕ проходящий is_track.
        for px in data.as_chunks_mut::<4>().0.iter_mut() {
            px[0] = 90;
            px[1] = 90;
            px[2] = 90;
            px[3] = 255;
        }
        let bar_w = 135usize;
        let bar_h = 8usize;
        let x0 = 8usize;
        let y_cp = 8usize;
        let step = bar_h + 3;
        let y_hp = y_cp + step;
        let y_mp = y_hp + step;
        // Панель вокруг полосок: цвет, не проходящий ни один предикат.
        for y in (y_cp - 4)..(y_mp + bar_h + 4) {
            for x in (x0 - 4)..(x0 + bar_w + 4) {
                let i = (y * rw + x) * 4;
                data[i] = 120; // B
                data[i + 1] = 90; // G
                data[i + 2] = 60; // R
                data[i + 3] = 255;
            }
        }
        for row in 0..bar_h {
            for col in 0..bar_w {
                // CP пуста: тёмно-серая, НЕ проходит is_orange (player её снял).
                let i = ((y_cp + row) * rw + x0 + col) * 4;
                data[i] = 50;
                data[i + 1] = 50;
                data[i + 2] = 50;
                let i = ((y_hp + row) * rw + x0 + col) * 4;
                data[i] = 43; // HP = 0: нейтральный серый track
                data[i + 1] = 43;
                data[i + 2] = 43;
                let i = ((y_mp + row) * rw + x0 + col) * 4;
                data[i] = 154; // MP насыщенная синь
                data[i + 1] = 62;
                data[i + 2] = 5;
            }
        }

        let det = detect_hud(&data, rw, rh, cw).expect("HUD при HP=0 без CP должен находиться");
        assert!(
            det.hp_percent < 15.0,
            "HP=0 без CP-якоря не должно превышать порог тревоги: {:.1}%",
            det.hp_percent
        );
        assert_eq!(
            det.bar_width as usize, bar_w,
            "ширина канала должна совпадать с шириной полоски"
        );
    }

    /// Диагностика на реальных скриншотах: печатает всех кандидатов и выбран
    /// результат. Переменная L2_DIAG_IMAGES — список путей через ';'.
    #[test]
    fn diag_real_screenshots() {
        let Ok(paths) = std::env::var("L2_DIAG_IMAGES") else {
            return;
        };
        for path in paths.split(';').filter(|p| !p.trim().is_empty()) {
            let path = path.trim();
            println!("\n=== {path} ===");
            let img = match image::open(path) {
                Ok(i) => i.to_rgba8(),
                Err(e) => {
                    println!("  не открылось: {e}");
                    continue;
                }
            };
            let (w, h) = (img.width() as usize, img.height() as usize);
            // Та же зона, что снимает монитор: верхние 60% ширины и 50% высоты.
            let rw = (w * 60 / 100).max(120);
            let rh = (h * 50 / 100).max(60);
            let mut bgra = vec![0u8; rw * rh * 4];
            for y in 0..rh {
                for x in 0..rw {
                    let p = img.get_pixel(x as u32, y as u32);
                    let i = (y * rw + x) * 4;
                    bgra[i] = p[2];
                    bgra[i + 1] = p[1];
                    bgra[i + 2] = p[0];
                    bgra[i + 3] = p[3];
                }
            }
            println!("  изображение {w}x{h}, зона {rw}x{rh}, client_w={w}");
            let cands = detect_hud_all(&bgra, rw, rh, w);
            for (n, d) in cands.iter().enumerate() {
                println!(
                    "  кандидат #{n}: score={:.3} hp={:.1}% bar={}x{} угол=({}, {}) dist={:.1} cp_y={}..{} hp_y={}..{} mp_y={}..{}",
                    d.score,
                    d.hp_percent,
                    d.bar_width,
                    d.bar_height,
                    d.cp_rect.x0,
                    d.cp_rect.y0,
                    corner_dist(d),
                    d.cp_rect.y0,
                    d.cp_rect.y1,
                    d.hp_rect.y0,
                    d.hp_rect.y1,
                    d.mp_rect.y0,
                    d.mp_rect.y1,
                );
            }
            match detect_hud(&bgra, rw, rh, w) {
                Some(d) => println!(
                    "  => ВЫБРАНО: hp={:.1}% bar={}x{} dist={:.1}",
                    d.hp_percent,
                    d.bar_width,
                    d.bar_height,
                    corner_dist(&d)
                ),
                None => println!("  => ничего не выбрано"),
            }
        }
    }

    /// Объединённый проход построчных счётчиков должен давать ровно те же
    /// значения, что и три раздельных прохода по тем же предикатам.
    #[test]
    fn combined_row_counters_match_separate_passes() {
        let (w, h) = (97usize, 43usize);
        let mut data = vec![0u8; w * h * 4];
        // Детерминированный «шум» BGRA, чтобы покрыть разные сочетания каналов.
        let mut seed = 0x9e37_79b9u32;
        for i in 0..w * h {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let px = seed.to_le_bytes();
            data[i * 4] = px[0];
            data[i * 4 + 1] = px[1];
            data[i * 4 + 2] = px[2];
            data[i * 4 + 3] = 255;
        }
        // Явные образцы: только is_blue, is_bar_blue и is_red.
        put_px(&mut data, w, h, 0, 0, 50, 60, 100);
        put_px(&mut data, w, h, 1, 0, 5, 30, 130);
        put_px(&mut data, w, h, 2, 0, 118, 22, 13);
        put_px(&mut data, w, h, 3, 0, 43, 24, 21);

        let merged = row_counters(&data, w, h);

        // Раздельные проходы — эталон (как было до объединения).
        let mut blue = Vec::with_capacity(h);
        let mut bar_blue = Vec::with_capacity(h);
        let mut red = Vec::with_capacity(h);
        for y in 0..h {
            let mut nb = 0usize;
            let mut nbb = 0usize;
            let mut nr = 0usize;
            for x in 0..w {
                let (r, g, b) = pixel(&data, w, x, y);
                if is_blue(r, g, b) {
                    nb += 1;
                }
                if is_bar_blue(r, g, b) {
                    nbb += 1;
                }
                if is_red(r, g, b) {
                    nr += 1;
                }
            }
            blue.push(nb as f32);
            bar_blue.push(nbb as f32);
            red.push(nr as f32);
        }

        assert_eq!(merged.blue, blue);
        assert_eq!(merged.bar_blue, bar_blue);
        assert_eq!(merged.red, red);
        assert!(merged.blue.iter().sum::<f32>() > 0.0);
        assert!(merged.bar_blue.iter().sum::<f32>() > 0.0);
        assert!(merged.red.iter().sum::<f32>() > 0.0);
    }
}
