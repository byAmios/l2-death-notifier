//! Проверка детектора на реальных скриншотах (локально, если заданы переменные окружения).
//! L2_ALIVE_PNG — скриншот с живым персонажем, L2_DEAD_PNG — с мёртвым (HP 0).
//! Без этих переменных тесты ничего не проверяют и завершаются успешно.

use l2_death_notifier::detector::detect_hud;

fn load_region(path: &str, target_w: Option<u32>) -> Option<(Vec<u8>, usize, usize, usize)> {
    let img = image::open(path).ok()?.to_rgba8();
    let img = match target_w {
        Some(w) if img.width() != w => {
            let h = (img.height() as f64 * w as f64 / img.width() as f64).round() as u32;
            image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle)
        }
        _ => img,
    };
    let (w, h) = (img.width() as usize, img.height() as usize);
    // Захватываемая область: верхние 60% ширины и 50% высоты клиента.
    let rw = (w * 60 / 100).max(120);
    let rh = (h * 50 / 100).max(60);
    let mut bgra = Vec::with_capacity(rw * rh * 4);
    for y in 0..rh {
        for x in 0..rw {
            let p = img.get_pixel(x as u32, y as u32);
            bgra.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    Some((bgra, rw, rh, w))
}

#[test]
fn real_alive_screenshot() {
    let Ok(path) = std::env::var("L2_ALIVE_PNG") else {
        return;
    };
    for &scale in &[None, Some(2560u32), Some(1920), Some(1600), Some(1280)] {
        let (data, rw, rh, cw) = load_region(&path, scale).unwrap();
        let det = detect_hud(&data, rw, rh, cw)
            .unwrap_or_else(|| panic!("alive: HUD not found at width {cw}"));
        assert!(
            det.hp_percent > 90.0,
            "alive at width {cw}: expected full HP, got {:.1}% (bar {}x{}, score {:.2})",
            det.hp_percent,
            det.bar_width,
            det.bar_height,
            det.score
        );
        println!(
            "alive {cw}px: HP {:.1}% bar {}x{} score {:.2}",
            det.hp_percent, det.bar_width, det.bar_height, det.score
        );
    }
}

#[test]
fn real_dead_screenshot() {
    let Ok(path) = std::env::var("L2_DEAD_PNG") else {
        return;
    };
    for &scale in &[None, Some(2560u32), Some(1920), Some(1600), Some(1280)] {
        let (data, rw, rh, cw) = load_region(&path, scale).unwrap();
        let det = detect_hud(&data, rw, rh, cw)
            .unwrap_or_else(|| panic!("dead: HUD not found at width {cw}"));
        assert!(
            det.hp_percent < 1.0,
            "dead at width {cw}: expected 0% HP, got {:.1}% (bar {}x{}, score {:.2})",
            det.hp_percent,
            det.bar_width,
            det.bar_height,
            det.score
        );
        println!(
            "dead {cw}px: HP {:.1}% bar {}x{} score {:.2}",
            det.hp_percent, det.bar_width, det.bar_height, det.score
        );
    }
}
