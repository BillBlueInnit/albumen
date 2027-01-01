//! Moments in the viewer and the looks that are over before anybody can say what was wrong.
#![forbid(unsafe_code)]

use std::cell::Cell;
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model, ModelRc, Rgb8Pixel, VecModel};

use super::{advance, draw};
use crate::chrome;
use crate::format::UiLocale;
use crate::{
    AlbumLook, AppWindow, EditState, InfoLine, LookPicture, MetaState, MetadataFieldItem,
    MetadataSectionItem, Metrics, Theme, ViewerBackground, ViewerState,
};

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl platform::Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }

    fn duration_since_start(&self) -> std::time::Duration {
        super::CLOCK.with(Cell::get)
    }
}

/// Runs each test on its own thread so `platform::set_platform` works under `--test-threads=1`.
fn with_app(
    width: f32,
    height: f32,
    body: impl FnOnce(Rc<MinimalSoftwareWindow>, AppWindow) + Send + 'static,
) {
    let handle = std::thread::Builder::new()
        .name("moment".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            platform::set_platform(Box::new(Offscreen(window.clone()))).expect("software backend");
            let ui = AppWindow::new().expect("window");
            chrome::apply_desktop_style(&ui, UiLocale::En);
            let metrics = ui.global::<Metrics>();
            metrics.set_reduced_motion(false);
            metrics.set_software(true);
            ui.show().expect("show");
            window.set_size(LogicalSize::new(width, height));
            frames(&window, 4);
            body(window, ui);
        })
        .expect("spawn test thread");
    if let Err(payload) = handle.join() {
        std::panic::resume_unwind(payload);
    }
}

fn frames(window: &MinimalSoftwareWindow, count: usize) {
    for _ in 0..count {
        draw(window);
        advance(16);
    }
}

fn close_color(p: Rgb8Pixel, c: Rgb8Pixel, tol: u8) -> bool {
    p.r.abs_diff(c.r) <= tol && p.g.abs_diff(c.g) <= tol && p.b.abs_diff(c.b) <= tol
}

fn count_color_in_rect(
    frame: &slint::SharedPixelBuffer<Rgb8Pixel>,
    c: Rgb8Pixel,
    tol: u8,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
) -> usize {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let mut n = 0;
    for y in y0..y1.min(h) {
        let row = &frame.as_slice()[y * w..(y + 1) * w];
        for &p in &row[x0..x1.min(w)] {
            if close_color(p, c, tol) {
                n += 1;
            }
        }
    }
    n
}

fn solid_image(w: u32, h: u32, color: Rgb8Pixel) -> slint::Image {
    let mut pixels = slint::SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
    pixels.make_mut_slice().fill(color);
    slint::Image::from_rgb8(pixels)
}

fn luma(p: Rgb8Pixel) -> u32 {
    (u32::from(p.r) + u32::from(p.g) + u32::from(p.b)) / 3
}

fn press_at(window: &MinimalSoftwareWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    platform::update_timers_and_animations();
}

fn release_at(window: &MinimalSoftwareWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    platform::update_timers_and_animations();
}

const RED: Rgb8Pixel = Rgb8Pixel {
    r: 245,
    g: 20,
    b: 20,
};
const GREEN: Rgb8Pixel = Rgb8Pixel {
    r: 20,
    g: 220,
    b: 40,
};
const BLUE: Rgb8Pixel = Rgb8Pixel {
    r: 20,
    g: 40,
    b: 245,
};
const YELLOW: Rgb8Pixel = Rgb8Pixel {
    r: 245,
    g: 225,
    b: 20,
};
const MAGENTA: Rgb8Pixel = Rgb8Pixel {
    r: 245,
    g: 10,
    b: 245,
};

#[test]
fn a_look_into_an_album_starts_with_its_middle() {
    with_app(1200., 800., |window, ui| {
        let pics = vec![
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, RED),
                is_video: false,
            },
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, GREEN),
                is_video: false,
            },
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, BLUE),
                is_video: false,
            },
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, YELLOW),
                is_video: false,
            },
        ];
        let look = ui.global::<AlbumLook>();
        look.set_title("Trip".into());
        look.set_count("4 photos".into());
        look.set_columns(4);
        look.set_pictures(ModelRc::new(VecModel::from(pics)));
        look.set_source_x(100.);
        look.set_source_y(400.);
        look.set_source_w(120.);
        look.set_source_h(120.);
        look.set_open(true);
        let frame = draw(&window);
        let tile = (100, 400, 220, 520);
        let red = count_color_in_rect(&frame, RED, 20, tile);
        let green = count_color_in_rect(&frame, GREEN, 20, tile);
        let blue = count_color_in_rect(&frame, BLUE, 20, tile);
        let yellow = count_color_in_rect(&frame, YELLOW, 20, tile);
        // The center of a 4-column album lies across GREEN and BLUE, not RED/YELLOW.
        assert!(
            green > 0 && blue > 0 && red == 0 && yellow == 0,
            "at morph=0 software AlbumPeek should show center columns (green/blue), got R={red} G={green} B={blue} Y={yellow}"
        );
    });
}

#[test]
fn a_look_from_the_pane_starts_with_the_whole_row_of_pictures() {
    with_app(1200., 800., |window, ui| {
        let pics = vec![
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, RED),
                is_video: false,
            },
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, GREEN),
                is_video: false,
            },
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, BLUE),
                is_video: false,
            },
            LookPicture {
                has_image: true,
                image: solid_image(64, 64, YELLOW),
                is_video: false,
            },
        ];
        let look = ui.global::<AlbumLook>();
        look.set_title("Vacation Photos With A Long Title".into());
        look.set_count("4 photos".into());
        look.set_columns(4);
        look.set_pictures(ModelRc::new(VecModel::from(pics)));
        look.set_source_x(12.);
        look.set_source_y(220.);
        look.set_source_w(216.);
        look.set_source_h(33.);
        look.set_open(true);
        let f0 = draw(&window);
        let src = (12, 220, 228, 253);
        let (r0, g0, b0, y0) = (
            count_color_in_rect(&f0, RED, 20, src),
            count_color_in_rect(&f0, GREEN, 20, src),
            count_color_in_rect(&f0, BLUE, 20, src),
            count_color_in_rect(&f0, YELLOW, 20, src),
        );
        let total_r = count_color_in_rect(&f0, RED, 20, (0, 0, 1200, 800));
        let total_g = count_color_in_rect(&f0, GREEN, 20, (0, 0, 1200, 800));
        let total_b = count_color_in_rect(&f0, BLUE, 20, (0, 0, 1200, 800));
        let total_y = count_color_in_rect(&f0, YELLOW, 20, (0, 0, 1200, 800));
        assert_eq!(
            (r0, g0, b0, y0),
            (total_r, total_g, total_b, total_y),
            "pictures escaped sidebar item at morph=0"
        );
        assert!(
            r0.min(g0).min(b0).min(y0) * 2 > r0.max(g0).max(b0).max(y0),
            "all four next to each other: R={r0} G={g0} B={b0} Y={y0}"
        );
    });
}

#[test]
fn a_button_held_at_the_last_photo_does_nothing_more() {
    with_app(1000., 700., |window, ui| {
        let state = ui.global::<ViewerState>();
        state.set_image(solid_image(300, 200, MAGENTA));
        state.set_has_image(true);
        state.set_image_w(1000.);
        state.set_image_h(667.);
        state.set_has_prev(true);
        state.set_has_next(true);
        state.set_open(true);
        frames(&window, 40);

        let go_calls = Rc::new(Cell::new(0u32));
        let (calls, weak) = (go_calls.clone(), ui.as_weak());
        state.on_go(move |_| {
            calls.set(calls.get() + 1);
            weak.unwrap().global::<ViewerState>().set_has_next(false);
        });

        let (bx, by) = (1000. - 38., 350.);
        press_at(&window, bx, by);
        for _ in 0..40 {
            draw(&window);
            advance(16);
        }
        let calls_at_end = go_calls.get();
        assert_eq!(calls_at_end, 1, "should have reached last photo once");
        assert!(!state.get_has_next());

        for _ in 0..25 {
            draw(&window);
            advance(160);
        }
        let calls_later = go_calls.get();
        let bar_luma_later = luma(draw(&window).as_slice()[28 * 1000 + 28]);
        release_at(&window, bx, by);
        assert_eq!(
            calls_later, calls_at_end,
            "hurry timer kept calling ViewerState.go after has-next became false: {calls_at_end} -> {calls_later} (bar_luma_later={bar_luma_later})"
        );
    });
}

/// Count dark text pixels (`luma < 45`) strictly enclosed inside dark glass (`50..130`),
/// excluding the light backdrop outside the sliding panel.
fn count_dark_text_on_glass(
    frame: &slint::SharedPixelBuffer<Rgb8Pixel>,
    rect: (usize, usize, usize, usize),
) -> usize {
    let w = frame.width() as usize;
    let slice = frame.as_slice();
    let mut n = 0;
    for y in rect.1..rect.3 {
        for x in rect.0..rect.2 {
            if luma(slice[y * w + x]) < 45 {
                let neighbors_on_glass = [(x - 3, y), (x + 3, y), (x, y - 3), (x, y + 3)]
                    .into_iter()
                    .all(|(nx, ny)| (50..130).contains(&luma(slice[ny * w + nx])));
                if neighbors_on_glass {
                    n += 1;
                }
            }
        }
    }
    n
}

#[test]
fn the_info_panel_leaves_for_the_editor_without_a_flash_of_dark_text() {
    with_app(1200., 800., |window, ui| {
        let theme = ui.global::<Theme>();
        theme.set_prefers_dark(false);
        theme.set_viewer_background(ViewerBackground::FollowTheme);
        theme.set_high_contrast(false);
        let state = ui.global::<ViewerState>();
        state.set_image(solid_image(300, 200, MAGENTA));
        state.set_has_image(true);
        state.set_image_x(300.);
        state.set_image_y(300.);
        state.set_image_w(300.);
        state.set_image_h(200.);
        state.set_info_open(true);
        let meta = ui.global::<MetaState>();
        meta.set_has_target(true);
        meta.set_title("WWWWWWWWWWWWWWWW".into());
        meta.set_lines(ModelRc::new(VecModel::from(vec![
            InfoLine {
                icon: "info".into(),
                title: "WWWWWWWWWWWW".into(),
                note: "WWWWWWWW".into(),
            },
            InfoLine {
                icon: "info".into(),
                title: "MMMMMMMMMMMM".into(),
                note: "MMMMMMMM".into(),
            },
        ])));
        state.set_open(true);
        frames(&window, 60);
        assert!(theme.get_dark(), "viewer settled dark");

        let panel_rect = (860, 60, 1170, 260);
        let before = draw(&window);
        let dark_before = count_dark_text_on_glass(&before, panel_rect);
        let glass_before = (panel_rect.1..panel_rect.3)
            .flat_map(|y| (panel_rect.0..panel_rect.2).map(move |x| (x, y)))
            .filter(|&(x, y)| (50..130).contains(&luma(before.as_slice()[y * 1200 + x])))
            .count();
        assert_eq!(
            dark_before, 0,
            "expected no dark text on dark glass before edit, got {dark_before} (glass={glass_before})"
        );

        // Entering the editor sets Theme.on-backdrop=true -> Theme.dark=false on frame 0
        // while info-out takes 300ms to slide out over dark Theme.glass.
        ui.global::<EditState>().set_open(true);
        draw(&window);
        advance(32);
        let mid = draw(&window);
        let dark_mid = count_dark_text_on_glass(&mid, panel_rect);
        let white_on_glass_mid = (panel_rect.1..panel_rect.3)
            .flat_map(|y| (panel_rect.0..panel_rect.2).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let l = luma(mid.as_slice()[y * 1200 + x]);
                l > 180
                    && [(x - 3, y), (x + 3, y), (x, y - 3), (x, y + 3)]
                        .into_iter()
                        .all(|(nx, ny)| (50..130).contains(&luma(mid.as_slice()[ny * 1200 + nx])))
            })
            .count();
        assert_eq!(
            dark_mid,
            0,
            "sliding-out dark glass info panel flipped text to dark ink (on_backdrop={}, dark={}, dark_before={dark_before}, dark_mid={dark_mid}, white_on_glass_mid={white_on_glass_mid})",
            theme.get_on_backdrop(),
            theme.get_dark()
        );
    });
}

fn build_meta_layout(
    count: usize,
    cols: usize,
    collapsed_first: bool,
) -> (Vec<MetadataSectionItem>, Vec<MetadataFieldItem>, f32) {
    let cols = cols.max(1);
    let mut sections = Vec::new();
    let mut fields = Vec::new();
    let mut y = 6.0_f32;
    let first_count = 4.min(count);
    sections.push(MetadataSectionItem {
        key: "sec0".into(),
        label: "First".into(),
        count: first_count as i32,
        collapsed: collapsed_first,
        y,
    });
    y += 40.0;
    if !collapsed_first {
        for i in 0..first_count {
            fields.push(MetadataFieldItem {
                tag_id: format!("tag.{i}").into(),
                label: format!("Field {i}").into(),
                english_name: format!("Field{i}").into(),
                ifd_path: format!("IFD0:Field{i}").into(),
                category: "sec0".into(),
                value: format!("val{i}").into(),
                placeholder: "".into(),
                is_read_only: false,
                is_dirty: true,
                validation_error: "".into(),
                is_enum: false,
                column: (i % cols) as i32,
                y: y + (i / cols) as f32 * 62.0,
            });
        }
        y += first_count.div_ceil(cols) as f32 * 62.0 + 6.0;
    } else {
        y += 6.0;
    }
    if count > first_count {
        let rest = count - first_count;
        sections.push(MetadataSectionItem {
            key: "sec1".into(),
            label: "Second".into(),
            count: rest as i32,
            collapsed: false,
            y,
        });
        y += 40.0;
        for j in 0..rest {
            let i = first_count + j;
            fields.push(MetadataFieldItem {
                tag_id: format!("tag.{i}").into(),
                label: format!("Field {i}").into(),
                english_name: format!("Field{i}").into(),
                ifd_path: format!("IFD0:Field{i}").into(),
                category: "sec1".into(),
                value: format!("val{i}").into(),
                placeholder: "".into(),
                is_read_only: false,
                is_dirty: true,
                validation_error: "".into(),
                is_enum: false,
                column: (j % cols) as i32,
                y: y + (j / cols) as f32 * 62.0,
            });
        }
        y += rest.div_ceil(cols) as f32 * 62.0 + 6.0;
    }
    (sections, fields, y)
}

fn set_meta_layout(
    ui: &AppWindow,
    sections: Vec<MetadataSectionItem>,
    fields: Vec<MetadataFieldItem>,
    h: f32,
) {
    let meta = ui.global::<MetaState>();
    meta.set_fields_height(h);
    if let Some(m) = meta
        .get_sections()
        .as_any()
        .downcast_ref::<VecModel<MetadataSectionItem>>()
    {
        while m.row_count() > sections.len() {
            m.remove(m.row_count() - 1);
        }
        for (i, s) in sections.into_iter().enumerate() {
            if i == m.row_count() {
                m.push(s);
            } else {
                m.set_row_data(i, s);
            }
        }
    } else {
        meta.set_sections(ModelRc::new(VecModel::from(sections)));
    }
    if let Some(m) = meta
        .get_fields()
        .as_any()
        .downcast_ref::<VecModel<MetadataFieldItem>>()
    {
        while m.row_count() > fields.len() {
            m.remove(m.row_count() - 1);
        }
        for (i, f) in fields.into_iter().enumerate() {
            if i == m.row_count() {
                m.push(f);
            } else {
                m.set_row_data(i, f);
            }
        }
    } else {
        meta.set_fields(ModelRc::new(VecModel::from(fields)));
    }
}

fn count_accent_dots(
    frame: &slint::SharedPixelBuffer<Rgb8Pixel>,
    accent: Rgb8Pixel,
    rect: (usize, usize, usize, usize),
) -> Vec<(usize, usize)> {
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    let rw = rect.2.min(w).saturating_sub(rect.0);
    let rh = rect.3.min(h).saturating_sub(rect.1);
    let mut visited = vec![false; rw * rh];
    let mut dots = Vec::new();
    for dy in 0..rh {
        for dx in 0..rw {
            if visited[dy * rw + dx] {
                continue;
            }
            let p = frame.as_slice()[(rect.1 + dy) * w + (rect.0 + dx)];
            if !close_color(p, accent, 25) {
                continue;
            }
            let mut stack = vec![(dx, dy)];
            visited[dy * rw + dx] = true;
            let (mut min_x, mut min_y, mut max_x, mut max_y, mut area) = (dx, dy, dx, dy, 0usize);
            while let Some((cx, cy)) = stack.pop() {
                area += 1;
                min_x = min_x.min(cx);
                min_y = min_y.min(cy);
                max_x = max_x.max(cx);
                max_y = max_y.max(cy);
                for (nx, ny) in [
                    (cx.wrapping_sub(1), cy),
                    (cx + 1, cy),
                    (cx, cy.wrapping_sub(1)),
                    (cx, cy + 1),
                ] {
                    if nx < rw
                        && ny < rh
                        && !visited[ny * rw + nx]
                        && close_color(
                            frame.as_slice()[(rect.1 + ny) * w + (rect.0 + nx)],
                            accent,
                            25,
                        )
                    {
                        visited[ny * rw + nx] = true;
                        stack.push((nx, ny));
                    }
                }
            }
            if (8..=60).contains(&area) && (max_x - min_x) <= 8 && (max_y - min_y) <= 8 {
                dots.push((rect.0 + (min_x + max_x) / 2, rect.1 + (min_y + max_y) / 2));
            }
        }
    }
    dots
}

#[test]
fn closing_a_group_does_not_move_the_fields_although_columns_just_did() {
    with_app(1200., 800., |window, ui| {
        let theme = ui.global::<Theme>();
        theme.set_prefers_dark(false);
        let accent_c = theme.get_accent();
        let accent = Rgb8Pixel {
            r: accent_c.red(),
            g: accent_c.green(),
            b: accent_c.blue(),
        };

        let meta = ui.global::<MetaState>();
        let weak = ui.as_weak();
        let collapsed = Rc::new(Cell::new(false));
        let col_flag = collapsed.clone();
        meta.on_columns_changed(move |cols| {
            let ui = weak.unwrap();
            let (s, f, h) = build_meta_layout(30, cols.max(1) as usize, col_flag.get());
            set_meta_layout(&ui, s, f, h);
        });
        let (s, f, h) = build_meta_layout(30, 1, false);
        set_meta_layout(&ui, s, f, h);
        meta.set_has_target(true);
        meta.set_shows_all(true);
        ui.set_info_open(true);
        frames(&window, 6);

        meta.set_expanded(true);
        frames(&window, 6); // 96ms later, still within 500ms.
        let before = count_accent_dots(&draw(&window), accent, (0, 180, 1200, 800));
        let min_y_before = before
            .iter()
            .map(|d| d.1)
            .min()
            .expect("dots before collapse");

        collapsed.set(true);
        let (s, f, h) = build_meta_layout(30, 3, true);
        set_meta_layout(&ui, s, f, h);
        let after_0 = count_accent_dots(&draw(&window), accent, (0, 180, 1200, 800));
        advance(32);
        let after_32 = count_accent_dots(&draw(&window), accent, (0, 180, 1200, 800));
        advance(450);
        let settled = count_accent_dots(&draw(&window), accent, (0, 180, 1200, 800));
        let min_y_after0 = after_0.iter().map(|d| d.1).min().expect("dots after 0");
        let min_y_after32 = after_32.iter().map(|d| d.1).min().expect("dots after 32");
        let min_y_settled = settled.iter().map(|d| d.1).min().expect("dots settled");
        assert_eq!(
            min_y_after32, min_y_settled,
            "collapse within 500ms of column change glided rows (before={min_y_before}, t0={min_y_after0}, t32={min_y_after32}, settled={min_y_settled})"
        );
    });
}

#[test]
fn consecutive_resizes_keep_the_photo_inside_the_content_clip() {
    use crate::{AppView, GridState, Library, TileData};
    with_app(1080., 680., |window, ui| {
        ui.global::<Library>().invoke_open_view(AppView::Timeline);
        let grid = ui.global::<GridState>();
        grid.set_tile_size(120.);
        grid.set_item_count(1);
        grid.set_tiles(ModelRc::new(VecModel::from(vec![TileData {
            valid: true,
            item_index: 0,
            x: 52.,
            y: 120.,
            image: solid_image(120, 120, RED),
            has_image: true,
            ..Default::default()
        }])));
        frames(&window, 28);
        for (i, (width, height)) in [
            (1080, 680),
            (1240, 800),
            (1080, 680),
            (1010, 680),
            (1000, 670),
            (800, 590),
            (640, 480),
            (624, 480),
            (740, 590),
            (1030, 640),
            (1270, 840),
            (1080, 680),
        ]
        .into_iter()
        .enumerate()
        {
            window.set_size(LogicalSize::new(width as f32, height as f32));
            advance(16);
            let f = draw(&window);
            super::save(&f, window.size(), &format!("resize-clip-{i}"));
            let top = ui.get_content_top().floor() as usize;
            let side = ui.get_sidebar_width().floor() as usize;
            let red = |r| count_color_in_rect(&f, RED, 12, r);
            assert_eq!(red((0, 0, width, top)), 0, "header at frame {i}");
            assert_eq!(red((0, top, side, height)), 0, "navigation at frame {i}");
            assert_eq!(
                red((width - 16, top, width, height)),
                0,
                "right margin at frame {i}"
            );
            assert_eq!(
                red((0, height - 24, width, height)),
                0,
                "bottom at frame {i}"
            );
            assert!(
                red((side, top, width, height)) > 8_000,
                "photo at frame {i}"
            );
        }
    });
}

#[test]
fn sidebar_mosaic_fades_before_the_panel_returns_and_can_reverse() {
    with_app(1000., 650., |window, ui| {
        let look = ui.global::<AlbumLook>();
        look.set_columns(2);
        look.set_pictures(ModelRc::new(VecModel::from(
            [RED, GREEN, BLUE, YELLOW]
                .map(|c| LookPicture {
                    has_image: true,
                    image: solid_image(60, 60, c),
                    is_video: false,
                })
                .to_vec(),
        )));
        look.set_source_x(12.);
        look.set_source_y(220.);
        look.set_source_w(216.);
        look.set_source_h(33.);
        let pixels = |tag: &str| {
            let f = draw(&window);
            super::save(&f, window.size(), tag);
            count_color_in_rect(&f, RED, 20, (0, 0, 1000, 650))
        };
        for dark in [false, true] {
            ui.global::<Theme>().set_prefers_dark(dark);
            look.set_in_navigation(true);
            look.set_open(true);
            assert_eq!(pixels("sidebar-enter"), 0);
            frames(&window, 26);
            assert!(pixels("sidebar-expanded") > 1000);
            look.set_open(false);
            let mut counts = Vec::new();
            for i in 0..9 {
                counts.push(pixels(&format!("sidebar-return-{dark}-{i}")));
                advance(12);
            }
            assert!(
                counts[0] > 1000 && counts[6..].iter().all(|n| *n == 0),
                "{counts:?}"
            );
            look.set_open(true);
            frames(&window, 24);
            assert!(pixels("sidebar-reopened") > 1000);
            look.set_open(false);
            frames(&window, 28);
        }
        ui.global::<Metrics>().set_reduced_motion(true);
        look.set_open(true);
        frames(&window, 20);
        assert!(pixels("sidebar-reduced") > 1000);
    });
}

#[test]
fn video_shortcuts_separate_taps_holds_focus_loss_and_navigation() {
    use slint::platform::Key;
    with_app(960., 540., |window, ui| {
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let state = ui.global::<ViewerState>();
        state.set_open(true);
        state.set_is_video(true);
        state.set_has_next(true);
        state.set_has_prev(true);
        state.set_seekable(true);
        state.set_playback_started(true);
        let events = Rc::new(std::cell::RefCell::new(Vec::new()));
        let record = events.clone();
        state.on_go(move |n| record.borrow_mut().push(("go", n)));
        let record = events.clone();
        state.on_boost(move |held| record.borrow_mut().push(("boost", i32::from(held))));
        let record = events.clone();
        state.on_toggle_play(move || record.borrow_mut().push(("tap", 1)));
        state.set_speed_index(3);
        state.set_playing(false);
        frames(&window, 8);
        let down = |key: Key| window.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        let up = |key: Key| window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        let tap = |key: Key| {
            down(key);
            up(key);
        };
        tap(Key::RightArrow);
        down(Key::Shift);
        down(Key::LeftArrow);
        window.dispatch_event(WindowEvent::KeyPressRepeated {
            text: Key::LeftArrow.into(),
        });
        up(Key::LeftArrow);
        up(Key::Shift);
        tap(Key::Space);
        assert_eq!(
            events.take(),
            [("go", 1), ("go", -1), ("go", -1), ("tap", 1)]
        );
        down(Key::Space);
        frames(&window, 21);
        window.dispatch_event(WindowEvent::KeyPressRepeated {
            text: Key::Space.into(),
        });
        up(Key::Space);
        assert_eq!(events.take(), [("boost", 1), ("boost", 0)]);
        assert_eq!(state.get_speed_index(), 3);
        down(Key::Space);
        frames(&window, 22);
        window.dispatch_event(WindowEvent::WindowActiveChanged(false));
        frames(&window, 2);
        assert_eq!(events.take(), [("boost", 1), ("boost", 0)]);
        window.dispatch_event(WindowEvent::WindowActiveChanged(true));
        up(Key::Space);
        down(Key::Space);
        tap(Key::RightArrow);
        up(Key::Space);
        assert_eq!(events.take(), [("go", 1)]);
        state.set_is_video(false);
        state.set_is_live(true);
        frames(&window, 2);
        tap(Key::LeftArrow);
        assert_eq!(events.take(), [("go", -1)]);
    });
}
