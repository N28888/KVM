//! The arrangement window. Runs as its own process: input JSON on stdin, one JSON line per
//! action on stdout.
use crate::layout::{Display, Layout, LayoutSet, Os, Rect, snap};
use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Sense, Stroke, StrokeKind, Vec2};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

#[derive(Serialize, Deserialize)]
pub struct Input {
    pub mac: Vec<Display>,
    pub win: Vec<Display>,
    pub layouts: LayoutSet,
}

#[derive(Serialize, Deserialize)]
pub enum Output {
    Identify,
    Save(LayoutSet),
}

fn emit(o: &Output) {
    println!("{}", serde_json::to_string(o).unwrap());
    let _ = std::io::stdout().flush();
}

struct Editor {
    input: Input,
    whole: bool,
    /// Rects at the start of the drag, and how far the pointer went since.
    drag: Option<(usize, Vec<Rect>, Vec2)>,
    /// Plane point at the canvas centre, and pixels per plane unit; frozen while dragging.
    view: (Pos2, f32),
}

impl Editor {
    fn layout(&mut self) -> &mut Layout {
        self.input.layouts.active_mut()
    }

    fn problem(&self) -> Option<&'static str> {
        let l = self.input.layouts.active();
        if l.has_overlap() {
            Some("屏幕不能重叠")
        } else if !l.connected(Os::Mac) || !l.connected(Os::Win) {
            Some("同一台电脑的屏幕必须相连")
        } else {
            None
        }
    }

    fn fit(&mut self, size: Vec2) {
        let s = &self.input.layouts.active().screens;
        let b = s.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |b, p| {
            let r = p.rect;
            [b[0].min(r.x), b[1].min(r.y), b[2].max(r.right()), b[3].max(r.bottom())]
        });
        if s.is_empty() {
            return;
        }
        let zoom = (size.x as f64 / (b[2] - b[0])).min(size.y as f64 / (b[3] - b[1])) * 0.6;
        self.view = (Pos2::new(((b[0] + b[2]) / 2.0) as f32, ((b[1] + b[3]) / 2.0) as f32), zoom as f32);
    }

    fn drop_drag(&mut self) {
        let Some((i, start, _)) = self.drag.take() else { return };
        let whole = self.whole;
        let screens = &mut self.layout().screens;
        let os = screens[i].os;
        let moves = |j: usize, o: Os| if whole { o == os } else { j == i };
        let (mut moving, mut fixed) = (vec![], vec![]);
        for (j, p) in screens.iter().enumerate() {
            if moves(j, p.os) { moving.push(p.rect) } else { fixed.push(p.rect) }
        }
        match snap(&moving, &fixed) {
            Some((dx, dy)) => {
                for (j, p) in screens.iter_mut().enumerate() {
                    if moves(j, p.os) {
                        p.rect.x += dx;
                        p.rect.y += dy;
                    }
                }
            }
            None if fixed.is_empty() => {}
            None => screens.iter_mut().zip(start).for_each(|(p, r)| p.rect = r),
        }
    }

    fn canvas(&mut self, ui: &mut egui::Ui) {
        let size = ui.available_size() - Vec2::new(0.0, 44.0);
        let (area, bg) = ui.allocate_exact_size(size, Sense::hover());
        if self.drag.is_none() {
            self.fit(area.size());
        }
        let (centre, zoom) = self.view;
        let paint = ui.painter_at(area);
        paint.rect_filled(area, CornerRadius::same(8), ui.visuals().extreme_bg_color);
        for i in 0..self.input.layouts.active().screens.len() {
            let p = self.input.layouts.active().screens[i].clone();
            let min = area.center() + (Pos2::new(p.rect.x as f32, p.rect.y as f32) - centre) * zoom;
            let r = egui::Rect::from_min_size(min, Vec2::new(p.rect.w as f32, p.rect.h as f32) * zoom).shrink(1.0);
            let resp = ui.interact(r, bg.id.with(i), Sense::drag());
            if resp.drag_started() {
                self.drag = Some((i, self.input.layouts.active().screens.iter().map(|p| p.rect).collect(), Vec2::ZERO));
            }
            let whole = self.whole;
            if let Some((d, start, moved)) = self.drag.as_mut().filter(|d| d.0 == i && resp.dragged()) {
                *moved += resp.drag_delta();
                let (dx, dy, d) = ((moved.x / zoom) as f64, (moved.y / zoom) as f64, *d);
                let start = start.clone();
                let screens = &mut self.layout().screens;
                let os = screens[d].os;
                for (j, s) in screens.iter_mut().enumerate() {
                    if if whole { s.os == os } else { j == d } {
                        s.rect = Rect { x: start[j].x + dx, y: start[j].y + dy, ..start[j] };
                    }
                }
            }
            if resp.drag_stopped() {
                self.drop_drag();
            }
            let resp = resp.on_hover_cursor(egui::CursorIcon::Grab);
            let base = if p.os == Os::Mac { Color32::from_rgb(47, 125, 90) } else { Color32::from_rgb(40, 98, 176) };
            let fill = if resp.hovered() || resp.dragged() { base.gamma_multiply(1.25) } else { base };
            paint.rect_filled(r, CornerRadius::same(6), fill);
            paint.rect_stroke(r, CornerRadius::same(6), Stroke::new(1.0, Color32::from_white_alpha(90)), StrokeKind::Inside);
            let known = if p.os == Os::Mac { &self.input.mac } else { &self.input.win };
            // Same numbering as the identify overlay: the order each computer lists its screens.
            let (n, name) = known.iter().position(|d| d.id == p.id).map_or(("?".into(), "未连接"), |n| ((n + 1).to_string(), known[n].name.as_str()));
            let text = paint.with_clip_rect(r);
            let row = |dy: f32, s: String, size: f32| {
                text.text(r.center() + Vec2::new(0.0, dy), Align2::CENTER_CENTER, s, FontId::proportional(size), Color32::WHITE);
            };
            row(-18.0, format!("{} {n}", p.os.label()), 19.0);
            row(4.0, name.to_string(), 11.0);
            row(20.0, format!("{:.0}×{:.0}", p.rect.w, p.rect.h), 11.0);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("布局");
            let set = &mut self.input.layouts;
            let mut active = set.active;
            egui::ComboBox::from_id_salt("layouts").width(150.0).selected_text(set.active().name.clone()).show_ui(ui, |ui| {
                for (i, l) in set.list.iter().enumerate() {
                    ui.selectable_value(&mut active, i, &l.name);
                }
            });
            set.active = active;
            let name = ui.label("名称");
            ui.add(egui::TextEdit::singleline(&mut set.active_mut().name).desired_width(150.0)).labelled_by(name.id);
            if ui.button("另存为新布局").clicked() {
                let mut l = set.active().clone();
                l.name = format!("布局 {}", set.list.len() + 1);
                set.list.push(l);
                set.active = set.list.len() - 1;
            }
            if ui.add_enabled(set.list.len() > 1, egui::Button::new("删除")).clicked() {
                set.list.remove(set.active);
                set.active = set.active.min(set.list.len() - 1);
            }
        });
        ui.add_space(6.0);
        self.canvas(ui);
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.whole, "整体移动一台电脑的屏幕");
            if ui.button("识别屏幕").clicked() {
                emit(&Output::Identify);
            }
            let problem = self.problem();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let named = self.input.layouts.list.iter().all(|l| !l.name.trim().is_empty());
                if ui.add_enabled(problem.is_none() && named && self.drag.is_none(), egui::Button::new("保存")).clicked() {
                    emit(&Output::Save(self.input.layouts.clone()));
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("取消").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                let hint = if !named { Some("请填写布局名称") } else { problem };
                if let Some(p) = hint {
                    ui.colored_label(ui.visuals().warn_fg_color, p);
                } else if !self.input.layouts.active().linked() {
                    ui.colored_label(ui.visuals().warn_fg_color, "两台电脑的屏幕没有相接，无法穿越");
                }
            });
        });
    }
}

impl eframe::App for Editor {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        ui.painter().rect_filled(ui.max_rect(), CornerRadius::ZERO, ui.visuals().panel_fill);
        egui::Frame::central_panel(ui.style()).show(ui, |ui| Editor::ui(self, ui));
    }
}

/// egui ships no Chinese glyphs; borrow a system font.
fn fonts(ctx: &egui::Context) {
    let paths = [
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
    ];
    let Some(data) = paths.iter().find_map(|p| std::fs::read(p).ok()) else { return };
    let mut f = egui::FontDefinitions::default();
    f.font_data.insert("cjk".into(), std::sync::Arc::new(egui::FontData::from_owned(data)));
    for family in f.families.values_mut() {
        family.push("cjk".into());
    }
    ctx.set_fonts(f);
}

pub fn run() {
    let mut json = String::new();
    let _ = std::io::stdin().read_to_string(&mut json);
    let Ok(input) = serde_json::from_str::<Input>(&json) else { return };
    show("排列屏幕", [860.0, 560.0], |_| Box::new(Editor { input, whole: true, drag: None, view: (Pos2::ZERO, 0.1) }));
}

/// Opens one window with our icon and fonts, and blocks until it closes.
pub fn show(title: &str, size: [f32; 2], app: impl FnOnce(&egui::Context) -> Box<dyn eframe::App>) {
    let min = [size[0].min(680.0), size[1].min(400.0)];
    let icon = egui::IconData { rgba: crate::logo::tile(256, 0.5), width: 256, height: 256 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size(size).with_min_inner_size(min).with_icon(icon),
        centered: true,
        ..Default::default()
    };
    let r = eframe::run_native(
        title,
        options,
        Box::new(|cc| {
            fonts(&cc.egui_ctx);
            Ok(app(&cc.egui_ctx))
        }),
    );
    if let Err(e) = r {
        eprintln!("{title}: {e}");
    }
}
