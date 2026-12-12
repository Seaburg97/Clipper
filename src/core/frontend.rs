//! --- Frontend management — window position modes and size constants. ---
//!
//! Framework-agnostic types and helpers used by the GPUI window implementation.

use crate::platform::monitor;

/// Default window size (width, height) in logical pixels.
pub const DEFAULT_WINDOW_WIDTH: f32 = 324.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 480.0;

/// Window minimum/maximum size range in logical pixels.
pub const MIN_WINDOW_WIDTH: f32 = 324.0;
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;
pub const MAX_WINDOW_WIDTH: f32 = 1164.0;
pub const MAX_WINDOW_HEIGHT: f32 = 1200.0;
const MIN_SIZE_RATIO: f32 = 0.05;

/// Content panel X offset from the window left edge (logical pixels).
pub const PANEL_OFFSET_X: f32 = 0.0;

/// Transparent inset around the content panel.
///
/// Windows and macOS let the app fill the whole window and hand the rounded
/// corners and the drop shadow to the window manager, so the panel sits flush
/// with the window and keeps no inset. Linux paints its own frame. The
/// constant stays so platform code keeps one source of truth for
/// where the panel starts.
pub const PANEL_MARGIN: f32 = 0.0;

/// True when the window manager draws the window's rounded corners and drop
/// shadow instead of the app.
///
/// On Windows the DWM frame is the only antialiased rounded edge that is not
/// composited through the transparent-window path, so the panel stays square and
/// skips its own stroke there. macOS uses the default `NSWindow` rounded frame
/// and shadow without a custom corner mask on the content layer. Linux keeps
/// the app-drawn frame because there is no cross-desktop frame API to lean on.
pub const SYSTEM_DRAWN_FRAME: bool = cfg!(any(target_os = "windows", target_os = "macos"));

/// Corner radius of the content panel and the overlays clipped to it.
pub const PANEL_RADIUS: f32 = 12.0;

/// Duration in milliseconds that the auto-hide suppression window lasts
/// after showing or focusing the window. Prevents immediate auto-hide.
pub const SUPPRESS_DURATION_MS: u64 = 600;

/// Convert a logical dimension to its fraction of the containing work area.
pub fn size_ratio(size: f32, extent: f32) -> Option<f32> {
    (size.is_finite() && size > 0.0 && extent.is_finite() && extent > 0.0)
        .then(|| (size / extent).clamp(MIN_SIZE_RATIO, 1.0))
}

/// Convert a legacy pixel dimension to a ratio; values at or below one are
/// already ratios and need no migration.
pub fn migrate_legacy_size_ratio(value: f32, extent: Option<f32>) -> Option<f32> {
    if !value.is_finite() || value <= 1.0 {
        return None;
    }
    size_ratio(value, extent?)
}

/// Resolve either a saved ratio (0..=1) or a legacy logical-pixel value.
pub fn resolve_saved_dimension(
    value: f32,
    default: f32,
    extent: Option<f32>,
    min: f32,
    max: f32,
) -> f32 {
    if !value.is_finite() || value <= 0.0 {
        return default;
    }
    let size = if value <= 1.0 {
        extent.map_or(default, |extent| value * extent)
    } else {
        value
    };
    size.clamp(min, max)
}

/// Window position mode.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PositionMode {
    /// Center on the monitor containing the cursor.
    Center,
    /// Align the content panel with the cursor, offset by PANEL_OFFSET_X.
    FollowMouse,
    /// Restore the last window position; fall back to Center if invalid.
    Remember,
}

impl PositionMode {
    pub fn from_str(s: &str) -> Self {
        match s {
            "follow" => Self::FollowMouse,
            "remember" => Self::Remember,
            _ => Self::Center,
        }
    }
}

/// Clamp a window rectangle to a monitor's work area so the window
/// stays fully visible on screen.
///
/// All parameters are in physical pixels (device pixels) on Windows,
/// logical points on macOS.
pub fn clamp_to_work_area(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    area: &monitor::MonitorRect,
) -> (i32, i32) {
    let max_x = (area.x + area.width - w).max(area.x);
    let max_y = (area.y + area.height - h).max(area.y);
    let x = x.max(area.x).min(max_x);
    let y = y.max(area.y).min(max_y);
    (x, y)
}

/// Compute effective window dimensions from settings.
///
/// Uses saved dimensions when > 0 (with DEFAULT minimum), otherwise returns
/// the DEFAULT dimensions. Returns `(width, height)` in logical pixels.
pub fn effective_window_size(settings: &crate::core::settings::AppSettings) -> (f32, f32) {
    let anchor = if PositionMode::from_str(&settings.window_position_mode) == PositionMode::Remember
        && (settings.saved_window_x, settings.saved_window_y) != (-1, -1)
    {
        (settings.saved_window_x, settings.saved_window_y)
    } else {
        monitor::get_cursor_pos().unwrap_or((0, 0))
    };
    let area = monitor::get_work_area_logical_size(anchor.0, anchor.1);
    let w = resolve_saved_dimension(
        settings.saved_window_width,
        DEFAULT_WINDOW_WIDTH,
        area.map(|size| size.0),
        MIN_WINDOW_WIDTH,
        MAX_WINDOW_WIDTH,
    );
    let h = resolve_saved_dimension(
        settings.saved_window_height,
        DEFAULT_WINDOW_HEIGHT,
        area.map(|size| size.1),
        MIN_WINDOW_HEIGHT,
        MAX_WINDOW_HEIGHT,
    );
    (w, h)
}

pub fn has_saved_window_geometry(settings: &crate::core::settings::AppSettings) -> bool {
    settings.saved_window_width > 0.0 && settings.saved_window_height > 0.0
}

/// Calculate the initial window position based on settings.
///
/// Returns `(x, y)` in **physical pixels** (Windows) or logical points (macOS),
/// suitable for `SetWindowPos` on Windows. Returns `None` if the monitor
/// layout is unavailable.
pub fn calculate_initial_position(
    settings: &crate::core::settings::AppSettings,
    (win_w, win_h): (f32, f32),
) -> Option<(i32, i32)> {
    let mode = PositionMode::from_str(&settings.window_position_mode);

    match mode {
        PositionMode::Center => {
            let (cx, cy) = monitor::get_cursor_pos()?;
            let scale = monitor::get_scale_factor(cx, cy);
            calc_center(
                (win_w * scale).round() as i32,
                (win_h * scale).round() as i32,
            )
        }
        PositionMode::FollowMouse => {
            let (cx, cy) = monitor::get_cursor_pos()?;
            let scale = monitor::get_scale_factor(cx, cy);
            calc_follow_mouse(
                (win_w * scale).round() as i32,
                (win_h * scale).round() as i32,
            )
        }
        PositionMode::Remember => {
            let (sx, sy) = (settings.saved_window_x, settings.saved_window_y);
            if has_saved_window_geometry(settings) && monitor::is_point_on_monitor(sx, sy) {
                let scale = monitor::get_scale_factor(sx, sy);
                calc_remember(
                    settings,
                    (win_w * scale).round() as i32,
                    (win_h * scale).round() as i32,
                )
            } else {
                let (cx, cy) = monitor::get_cursor_pos()?;
                let scale = monitor::get_scale_factor(cx, cy);
                calc_center(
                    (win_w * scale).round() as i32,
                    (win_h * scale).round() as i32,
                )
            }
        }
    }
}

fn calc_center(win_w: i32, win_h: i32) -> Option<(i32, i32)> {
    let (cx, cy) = monitor::get_cursor_pos()?;
    let area = monitor::get_monitor_work_area(cx, cy)?;
    let x = area.x + (area.width - win_w) / 2;
    let y = area.y + (area.height - win_h) / 2;
    Some((x, y))
}

fn calc_follow_mouse(win_w: i32, win_h: i32) -> Option<(i32, i32)> {
    let (cx, cy) = monitor::get_cursor_pos()?;
    let area = monitor::get_monitor_work_area(cx, cy)?;
    // Scale sidebar offset to physical pixels to match cursor coordinates
    let scale = monitor::get_scale_factor(cx, cy);
    let sidebar_offset = (PANEL_OFFSET_X * scale) as i32;
    Some(clamp_to_work_area(
        cx - sidebar_offset,
        cy,
        win_w,
        win_h,
        &area,
    ))
}

fn calc_remember(
    settings: &crate::core::settings::AppSettings,
    win_w: i32,
    win_h: i32,
) -> Option<(i32, i32)> {
    let (sx, sy) = (settings.saved_window_x, settings.saved_window_y);
    if !has_saved_window_geometry(settings) {
        return None;
    }
    // Windows geometry capture stores desktop coordinates in physical pixels.
    if !monitor::is_point_on_monitor(sx, sy) {
        return None;
    }
    let area = monitor::get_monitor_work_area(sx, sy)?;
    Some(clamp_to_work_area(sx, sy, win_w, win_h, &area))
}

#[cfg(test)]
mod tests {
    use super::{
        has_saved_window_geometry, migrate_legacy_size_ratio, resolve_saved_dimension, size_ratio,
    };
    use crate::core::settings::AppSettings;

    #[test]
    fn negative_coordinates_are_valid_when_window_size_was_saved() {
        let settings = AppSettings {
            saved_window_x: -1440,
            saved_window_y: 120,
            saved_window_width: 360.0,
            saved_window_height: 480.0,
            ..AppSettings::default()
        };

        assert!(has_saved_window_geometry(&settings));
    }

    #[test]
    fn saved_window_dimensions_round_trip_as_work_area_ratios() {
        let ratio = size_ratio(900.0, 1800.0).unwrap();
        assert_eq!(ratio, 0.5);
        assert_eq!(
            resolve_saved_dimension(ratio, 500.0, Some(1600.0), 300.0, 1800.0),
            800.0
        );
        assert_eq!(migrate_legacy_size_ratio(900.0, Some(1800.0)), Some(0.5));
        assert_eq!(migrate_legacy_size_ratio(0.5, Some(1800.0)), None);
    }
}
