use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self {
            x,
            y,
            w: w.max(0.0),
            h: h.max(0.0),
        }
    }

    pub fn from_ltrb(l: f64, t: f64, r: f64, b: f64) -> Self {
        Self::new(l, t, r - l, b - t)
    }

    pub fn right(&self) -> f64 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }

    pub fn center_y(&self) -> f64 {
        self.y + self.h * 0.5
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let l = self.x.min(other.x);
        let t = self.y.min(other.y);
        let r = self.right().max(other.right());
        let b = self.bottom().max(other.bottom());
        Rect::from_ltrb(l, t, r, b)
    }

    pub fn scaled(&self, sx: f64, sy: f64) -> Rect {
        Rect::new(self.x * sx, self.y * sy, self.w * sx, self.h * sy)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub name: String,
    pub physical_w: u32,
    pub physical_h: u32,
    pub logical_w: f64,
    pub logical_h: f64,
    pub scale: f64,
    pub transform: u32,
    pub x: i32,
    pub y: i32,
}

impl MonitorInfo {
    pub fn from_hyprland(
        name: String,
        width: u32,
        height: u32,
        scale: f64,
        transform: u32,
        x: i32,
        y: i32,
    ) -> Self {
        let safe_scale = if scale > 0.0 { scale } else { 1.0 };
        let (oriented_w, oriented_h) = if transform % 2 == 1 {
            (height, width)
        } else {
            (width, height)
        };
        Self {
            name,
            physical_w: oriented_w,
            physical_h: oriented_h,
            logical_w: oriented_w as f64 / safe_scale,
            logical_h: oriented_h as f64 / safe_scale,
            scale: safe_scale,
            transform,
            x,
            y,
        }
    }

    pub fn pixel_to_logical(&self, image_w: u32, image_h: u32) -> PixelToLogicalTransform {
        PixelToLogicalTransform::new(image_w, image_h, self.logical_w, self.logical_h)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelToLogicalTransform {
    pub scale_x: f64,
    pub scale_y: f64,
}

impl PixelToLogicalTransform {
    pub fn new(image_w: u32, image_h: u32, logical_w: f64, logical_h: f64) -> Self {
        let scale_x = if image_w > 0 {
            logical_w / image_w as f64
        } else {
            1.0
        };
        let scale_y = if image_h > 0 {
            logical_h / image_h as f64
        } else {
            1.0
        };
        Self { scale_x, scale_y }
    }

    pub fn map_rect(&self, r: &Rect) -> Rect {
        r.scaled(self.scale_x, self.scale_y)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowContext {
    pub app_class: Option<String>,
    pub window_title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HyprMonitor {
    name: String,
    width: u32,
    height: u32,
    scale: f64,
    #[serde(default)]
    transform: u32,
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
    #[serde(default)]
    focused: bool,
}

#[derive(Debug, Deserialize)]
struct HyprActiveWindow {
    #[serde(default)]
    class: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

pub fn query_focused_monitor() -> Result<MonitorInfo> {
    let output = Command::new("hyprctl")
        .args(["monitors", "-j"])
        .output()
        .context("failed to execute hyprctl monitors -j")?;
    if !output.status.success() {
        bail!(
            "hyprctl monitors -j failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let monitors: Vec<HyprMonitor> =
        serde_json::from_slice(&output.stdout).context("failed to parse hyprctl monitors JSON")?;
    let chosen = monitors
        .iter()
        .find(|m| m.focused)
        .or_else(|| monitors.first())
        .ok_or_else(|| anyhow!("no monitors reported by hyprctl"))?;
    Ok(MonitorInfo::from_hyprland(
        chosen.name.clone(),
        chosen.width,
        chosen.height,
        chosen.scale,
        chosen.transform,
        chosen.x,
        chosen.y,
    ))
}

pub fn query_active_window() -> WindowContext {
    let Ok(output) = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .output()
    else {
        return WindowContext::default();
    };
    if !output.status.success() {
        return WindowContext::default();
    }
    let Ok(win) = serde_json::from_slice::<HyprActiveWindow>(&output.stdout) else {
        return WindowContext::default();
    };
    WindowContext {
        app_class: win.class.filter(|s| !s.trim().is_empty()),
        window_title: win.title.filter(|s| !s.trim().is_empty()),
    }
}

pub fn capture_monitor_png(monitor_name: &str) -> Result<Vec<u8>> {
    let output = Command::new("grim")
        .args(["-o", monitor_name, "-t", "png", "-"])
        .output()
        .with_context(|| format!("failed to execute grim for monitor {monitor_name}"))?;
    if !output.status.success() {
        bail!(
            "grim failed for monitor {monitor_name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    if output.stdout.is_empty() {
        bail!("grim returned empty PNG for monitor {monitor_name}");
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidpi_2x_mapping() {
        let m = MonitorInfo::from_hyprland("eDP-1".into(), 3120, 2080, 2.0, 0, 0, 0);
        assert_eq!((m.logical_w, m.logical_h), (1560.0, 1040.0));
        let tx = m.pixel_to_logical(3120, 2080);
        let mapped = tx.map_rect(&Rect::new(200.0, 400.0, 600.0, 80.0));
        assert_eq!(mapped, Rect::new(100.0, 200.0, 300.0, 40.0));
    }

    #[test]
    fn fractional_scale_mapping() {
        let m = MonitorInfo::from_hyprland("DP-1".into(), 3840, 2160, 1.5, 0, 0, 0);
        assert!((m.logical_w - 2560.0).abs() < 1e-6);
        assert!((m.logical_h - 1440.0).abs() < 1e-6);
        let tx = m.pixel_to_logical(1920, 1080);
        let mapped = tx.map_rect(&Rect::new(192.0, 108.0, 384.0, 54.0));
        assert!((mapped.x - 256.0).abs() < 1e-6);
        assert!((mapped.y - 144.0).abs() < 1e-6);
        assert!((mapped.w - 512.0).abs() < 1e-6);
        assert!((mapped.h - 72.0).abs() < 1e-6);
    }

    #[test]
    fn rotated_monitor_swaps_dimensions() {
        let m = MonitorInfo::from_hyprland("DP-2".into(), 2560, 1440, 1.0, 1, 0, 0);
        assert_eq!((m.physical_w, m.physical_h), (1440, 2560));
        assert_eq!((m.logical_w, m.logical_h), (1440.0, 2560.0));
    }
}
