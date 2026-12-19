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

/// Ищет HUD в изображении `data` (BGRA, top-down).
/// `client_w` — полная ширина клиента L2, нужна для масштабно-независимых порогов.
///
/// Из всех подходящих кандидатов выбирается HUD, прижатый к левому верхнему
/// углу экрана: это свой HUD игрока. Полоски панели группы и рамки цели лежат
/// дальше от угла, поэтому не могут подменить свой HUD, когда игрок в группе.
pub fn detect_hud(data: &[u8], width: usize, height: usize, client_w: usize) -> Option<HudDetection> {
    pick_own_hud(&detect_candidates(data, width, height, client_w))
}

/// Все подходящие кандидаты HUD, отсортированные по близости к левому
/// верхнему углу (ближайшие первыми). Для диагностики и тестов на скриншотах.
pub fn detect_hud_all(data: &[u8], width: usize, height: usize, client_w: usize) -> Vec<HudDetection> {
    let mut cands = detect_candidates(data, width, height, client_w);
    cands.sort_by(|a, b| {
        corner_dist(a)
            .partial_cmp(&corner_dist(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    cands
}

/// Собирает все валидные кандидаты HUD: свой HUD, полоски панели группы,
/// рамку цели и прочие совпадения по структуре «MP снизу, HP и CP сверху».
fn detect_candidates(data: &[u8], width: usize, height: usize, client_w: usize) -> Vec<HudDetection> {
    if width < 120 || height < 60 || client_w < 320 || data.len() < width * height * 4 {
        return Vec::new();
    }

    // 1. Ищем синие полосы MP: строки с заметным количеством синих пикселей.
    let min_blue_row = (((client_w as f32) * 0.0125).round() as usize).max(6);
    let mut blue_rows = vec![0f32; height];
    for y in 0..height {
        let mut count = 0usize;
        let row_start = y * width * 4;
        let row = &data[row_start..row_start + width * 4];
        for x in 0..width {
            let i = x * 4;
            if is_blue(row[i + 2] as i32, row[i + 1] as i32, row[i] as i32) {
                count += 1;
            }
        }
        blue_rows[y] = count as f32;
    }

    let bands = group_rows(&blue_rows, 0, min_blue_row as f32, 1);
    let min_bar_w = ((client_w * 32) / 1000).max(24);
    let max_bar_w = (client_w * 16) / 100;
    let mut candidates: Vec<HudDetection> = Vec::new();

    for band in bands {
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
            for x in 0..width {
                let i = x * 4;
                if is_blue(row[i + 2] as i32, row[i + 1] as i32, row[i] as i32) {
                    col_counts[x] += 1;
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
        for x in 0..width {
            if col_counts[x] > 0 {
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
            let search_len = ((h * 5 + 1) / 2 + 4).min(band.start);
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
                let cp_search_len = ((h * 5 + 1) / 2 + 4).min(hp.start);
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
                    let (hp_percent, strong_fill_px, any_fill_px) = hp_fill_percent(
                        data, width, hp.start, hp.end, mp_x0, mp_x1,
                    );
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

/// Расстояние от верхнего левого края группы полосок (верх CP-полосы) до
/// левого верхнего угла клиента. Свой HUD игрока прижат к этому углу;
/// панель группы и рамка цели всегда дальше от него.
fn corner_dist(d: &HudDetection) -> f32 {
    let x = d.cp_rect.x0 as f32;
    let y = d.cp_rect.y0 as f32;
    (x * x + y * y).sqrt()
}

/// Выбирает свой HUD игрока: ближайший к левому верхнему углу кандидат.
/// Очки (уверенность в нахождении полосок) используются только для разбора
/// ничьих между кандидатами практически на одном расстоянии.
fn pick_own_hud(cands: &[HudDetection]) -> Option<HudDetection> {
    let mut best: Option<(f32, f32, HudDetection)> = None;
    for d in cands {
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
    fn put_px(data: &mut [u8], rw: usize, rh: usize, x: usize, y: usize, r: i32, g: i32, b: i32) {
        if x < rw && y < rh {
            let i = (y * rw + x) * 4;
            data[i] = b.clamp(0, 255) as u8;
            data[i + 1] = g.clamp(0, 255) as u8;
            data[i + 2] = r.clamp(0, 255) as u8;
            data[i + 3] = 255;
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
                let hp = if col < filled { (118, 22, 13) } else { (43, 24, 21) };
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
        for &(cw, ch) in &[(1280usize, 720usize), (1920, 1080), (2560, 1440), (3840, 2160)] {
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
        let img = image::open(path.trim()).expect("открыть скриншот").to_rgba8();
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
}
