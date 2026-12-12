use super::{font::fs, theme::ClippiTheme};
use crate::{
    core::types::{ClipboardItem, ContentType, FileData},
    state::app::AppState,
};
use gpui::{prelude::*, *};
use gpui_component::ActiveTheme;

const QUEUE_WIDTH: f32 = 420.;
const IMAGE_PREVIEW_WIDTH: f32 = 144.;
const IMAGE_PREVIEW_HEIGHT: f32 = 48.; // Three text lines.

fn fit_image_preview(width: u32, height: u32, bounds: Size<Pixels>) -> Size<Pixels> {
    let width = f64::from(width.max(1));
    let height = f64::from(height.max(1));
    let scale = (f64::from(f32::from(bounds.width)) / width)
        .min(f64::from(f32::from(bounds.height)) / height)
        .min(1.);
    size(px((width * scale) as f32).min(bounds.width), px((height * scale) as f32).min(bounds.height))
}

fn row_layout(item: &ClipboardItem, index: usize, settings: &crate::core::settings::AppSettings, window: &Window, cx: &App) -> (String, Pixels) {
    if item.content_type == ContentType::Image {
        return (String::new(), fs(IMAGE_PREVIEW_HEIGHT));
    }
    let preview = if item.content_type == ContentType::File {
        FileData::from_json(&item.file_data).files.iter().map(|file| file.name.clone()).collect::<Vec<_>>().join("、")
    } else {
        crate::core::secret::sensitive_preview_to_text_with_types(&item.full_text, &item.meta_type, &settings.privacy_protection_types)
    }.chars().take(200).collect::<String>();
    let mut style = TextStyle::default();
    style.font_family = cx.theme().font_family.clone();
    let number: SharedString = format!("{}.", index + 1).into();
    let number_width = window.text_system().shape_line(number.clone(), fs(12.), &[style.to_run(number.len())], None).width;
    let image_width = if item.content_type == ContentType::File { f32::from(fs(16.)) + 7. } else { 0. };
    let width = px(QUEUE_WIDTH - 18. - 10. - 7. - image_width) - number_width;
    let text: SharedString = preview.clone().into();
    let height = window.text_system().shape_text(text.clone(), fs(12.), &[style.to_run(text.len())], Some(width.max(px(1.))), Some(2))
        .map(|lines| lines.iter().map(|line| f32::from(line.size(fs(16.)).height)).sum::<f32>())
        .unwrap_or(f32::from(fs(16.)))
        .clamp(f32::from(fs(16.)), f32::from(fs(32.)));
    (preview, px(height))
}

pub(super) fn queue_height(state: &AppState, window: &Window, cx: &App) -> f32 {
    let header = 18. + f32::from(fs(16.));
    if state.continuous_copy.items.is_empty() { return header; }
    header + 6. + state.continuous_copy.items.iter().enumerate()
        .map(|(index, item)| f32::from(row_layout(item, index, &state.settings, window, cx).1))
        .sum::<f32>() + state.continuous_copy.items.len().saturating_sub(1) as f32 * 3.
}

pub struct CopyQueueView {
    pub state: Entity<AppState>,
    pub(crate) dragging: Option<usize>,
}
impl Render for CopyQueueView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let theme = ClippiTheme::from_settings(&state.settings, None);
        let queue = &state.continuous_copy;
        div()
            .size_full()
            .font_family(cx.theme().font_family.clone())
            .rounded(px(10.))
            .overflow_hidden()
            .bg(theme.surface)
            .border_1()
            .border_color(theme.divider)
            .p(px(8.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(fs(16.))
                    .line_height(fs(16.))
                    .flex_shrink_0()
                    .gap(px(8.))
                    .text_size(fs(12.))
                    .text_color(theme.text_1)
                    .child(format!(
                        "连续复制 · 已粘贴 {}/{}",
                        queue.pasted_count,
                        queue.items.len()
                    ))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("copy-queue-clear")
                            .cursor_pointer()
                            .child("清空")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |state, cx| {
                                    state.continuous_copy.clear();
                                    crate::platform::clipboard::set_continuous_capture(false);
                                    cx.notify();
                                });
                            })),
                    ),
            )
            .when(!queue.items.is_empty(), |root| root.child(
                div()
                    .id("copy-queue-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .children(queue.items.iter().enumerate().map(|(index, item)| {
                        let (preview, height) = row_layout(item, index, &state.settings, window, cx);
                        div()
                            .h(height)
                            .flex_shrink_0()
                            .flex()
                            .items_start()
                            .gap(px(7.))
                            .px(px(5.))
                            .rounded(px(5.))
                            .when(self.dragging == Some(index), |row| {
                                row.border_1().border_color(theme.accent).bg(theme.accent_soft)
                            })
                            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, _| {
                                this.dragging = Some(index);
                            }))
                            .on_mouse_up(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                                if let Some(from) = this.dragging.take() {
                                    this.state.update(cx, |state, cx| {
                                        if state.continuous_copy.move_item(from, index) { cx.notify(); }
                                    });
                                }
                            }))
                            .when(index == queue.cursor, |row| row.bg(theme.accent_soft))
                            .text_size(fs(12.))
                            .line_height(fs(16.))
                            .text_color(if index < queue.cursor {
                                theme.text_3
                            } else {
                                theme.text_1
                            })
                            .child(div().flex_shrink_0().child(format!("{}.", index + 1)))
                            .when(item.content_type == ContentType::Image, |row| {
                                let preview = super::clipboard_card::image_preview_path(item);
                                let bounds = size(fs(IMAGE_PREVIEW_WIDTH), fs(IMAGE_PREVIEW_HEIGHT));
                                let extent = fit_image_preview(item.image_width, item.image_height, bounds);
                                row.child(div().w(bounds.width).h(bounds.height).flex_shrink_0()
                                    .flex().items_center()
                                    .when_some(preview, |view, path| view.child(
                                        img(path).w(extent.width).h(extent.height).flex_shrink_0()
                                            .object_fit(ObjectFit::Contain))))
                            })
                            .when(item.content_type == ContentType::File, |row| {
                                let files = FileData::from_json(&item.file_data);
                                if let Some(file) = files.files.first() {
                                    let path = std::path::Path::new(&file.path);
                                    row.child(super::file_visual::icon(path, crate::core::file_shelf::classify(path, file.is_dir), &theme, f32::from(fs(16.))))
                                } else { row }
                            })
                            .when(item.content_type != ContentType::Image, |row| row.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .whitespace_normal()
                                    .line_height(fs(16.))
                                    .max_h(fs(32.))
                                    .overflow_hidden()
                                    .child(preview),
                            ))
                    })),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::fit_image_preview;
    use gpui::{px, size};

    #[test]
    fn complete_image_fits_thumbnail_for_landscape_portrait_and_long_screenshots() {
        let bounds = size(px(144.), px(48.));
        for (width, height) in [(1920, 1080), (1080, 1920), (40000, 2000), (2000, 40000)] {
            let extent = fit_image_preview(width, height, bounds);
            let w = f32::from(extent.width);
            let h = f32::from(extent.height);
            assert!(w > 0. && w <= 144. && h > 0. && h <= 48.);
            assert!((w / h - width as f32 / height as f32).abs() < 0.001);
        }
    }

    #[test]
    fn small_images_are_not_enlarged_and_invalid_dimensions_are_safe() {
        let bounds = size(px(144.), px(48.));
        assert_eq!(fit_image_preview(24, 16, bounds), size(px(24.), px(16.)));
        assert_eq!(fit_image_preview(0, 0, bounds), size(px(1.), px(1.)));
    }
}
