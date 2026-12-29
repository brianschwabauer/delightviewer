//! Where the grade panel lives (`ui::gradepanel`), as data: docked in a
//! sidebar on the left or the right, or floating over the stage — and how
//! wide the sidebar is, where and how big the floating window was, and which
//! of the panel's sections are folded.
//!
//! delightvideo's `layout.rs` and `dock.rs`, reduced: there is one panel
//! here, so no tabs, no order among them and no workspaces. The layout is
//! per user, not per file, and is kept in `~/.config/delightviewer/layout.json`
//! beside `keymap.toml`. Sizes are egui points, so a saved layout means the
//! same at any display scale.
//!
//! A floating window keeps its distance from the stage's nearest corner
//! ([`Floating`]), so it stays by that corner as the window resizes, and is
//! kept inside the stage ([`clamp_inside`]).
//!
//! What is saved is where the panel *belongs*; what is drawn is where it fits
//! ([`Layout::shown`]). A window narrower than [`NARROW`] has no room for a
//! sidebar beside a picture worth looking at, so a docked panel floats there
//! instead, and goes back to its side when the window is wide again — the
//! saved place never moves for it. A window too small for the panel at all
//! shows no panel, and then nothing may act on it as if it were there.
//!
//! The geometry is here too, as plain functions of the window's rectangle,
//! so the parts that decide where things go can be tested without a frame.

use std::ffi::OsString;
use std::ops::RangeInclusive;
use std::path::PathBuf;

use egui::{Pos2, Rect, Vec2};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The saved layout's version.
pub const VERSION: u32 = 1;
/// A sidebar's width when nobody has dragged its edge, and the range a drag
/// keeps it in.
pub const SIDEBAR_W: f32 = 320.0;
pub const SIDEBAR: RangeInclusive<f32> = 240.0..=560.0;
/// The least of the window a docked sidebar leaves the picture: on a small
/// window the sidebar gives way, not the picture.
pub const STAGE_MIN: f32 = 240.0;
/// A floating window's first width, and the ranges its grip keeps it in. The
/// top of the height range means "as tall as the content", which is what a
/// window nobody has made shorter is.
pub const FLOAT_W: f32 = 320.0;
pub const FLOAT_WIDTH: RangeInclusive<f32> = 240.0..=720.0;
pub const FLOAT_HEIGHT: RangeInclusive<f32> = 120.0..=1400.0;
pub const FLOAT_FIT: f32 = 1400.0;
/// The drop strip at the stage's edge for a side the panel is not docked on.
pub const EDGE: f32 = 44.0;
/// A floating window's distance from the stage's edges when nothing better
/// is known, and the room it keeps above and below when it fits its content.
pub const MARGIN: f32 = 16.0;
/// A window narrower than this shows a docked panel floating
/// ([`Layout::shown`]).
pub const NARROW: f32 = 560.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Left,
    Right,
}

/// A corner of the stage, which a floating window keeps its distance from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// A floating window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Floating {
    pub corner: Corner,
    /// From the stage's `corner` to the window's nearest corner, inward.
    pub offset: [f32; 2],
    /// Its width, and the most height it takes ([`FLOAT_FIT`]: all its
    /// content wants).
    pub size: [f32; 2],
}

impl Default for Floating {
    fn default() -> Floating {
        Floating {
            corner: Corner::TopRight,
            offset: [MARGIN, MARGIN],
            size: [FLOAT_W, FLOAT_FIT],
        }
    }
}

/// Where the panel is.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    DockLeft,
    DockRight,
    Float(Floating),
}

impl Place {
    pub fn docked(self) -> Option<Side> {
        match self {
            Place::DockLeft => Some(Side::Left),
            Place::DockRight => Some(Side::Right),
            Place::Float(_) => None,
        }
    }

    pub fn dock(side: Side) -> Place {
        match side {
            Side::Left => Place::DockLeft,
            Side::Right => Place::DockRight,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Layout {
    pub version: u32,
    pub place: Place,
    pub sidebar_width: f32,
    /// The floating window as it last was: where a docked panel floats
    /// from takes its size from here.
    pub float: Floating,
    /// The folded sections, by title.
    pub collapsed: Vec<String>,
}

impl Default for Layout {
    /// Docked on the right: the grade is read against the picture, and the
    /// edit toolbar and the info bar already own the top.
    fn default() -> Layout {
        Layout {
            version: VERSION,
            place: Place::DockRight,
            sidebar_width: SIDEBAR_W,
            float: Floating::default(),
            collapsed: Vec::new(),
        }
    }
}

impl Layout {
    /// The saved layout; a missing or unreadable file gives the default
    /// (a layout is never worth an error).
    pub fn load() -> Layout {
        path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or_else(Layout::default, |t| Layout::from_json(&t))
    }

    /// A saved layout read back field by field: a field this version cannot
    /// read (a hand edit, a place from a later version) is that field's
    /// default, and the rest of the file still counts. Anything that is not
    /// a JSON object at all is the default.
    pub fn from_json(text: &str) -> Layout {
        let d = Layout::default();
        let Ok(serde_json::Value::Object(map)) = serde_json::from_str(text) else {
            return d;
        };
        fn field<T: DeserializeOwned>(
            map: &serde_json::Map<String, serde_json::Value>,
            key: &str,
            fallback: T,
        ) -> T {
            map.get(key)
                .and_then(|v| T::deserialize(v).ok())
                .unwrap_or(fallback)
        }
        let collapsed: Vec<serde_json::Value> = field(&map, "collapsed", Vec::new());
        let mut layout = Layout {
            version: VERSION,
            place: field(&map, "place", d.place),
            sidebar_width: field(&map, "sidebar_width", d.sidebar_width),
            float: field(&map, "float", d.float),
            collapsed: collapsed
                .into_iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        };
        layout.clamp();
        layout
    }

    /// The layout alone, as the file would carry it — what the tests read
    /// back; [`Layout::save`] writes it merged into the file instead.
    #[cfg(test)]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Best-effort save. The file is shared with the crop's aspect lock
    /// ([`CropAspect`]), so what is written is the file as it is with this
    /// layout's own fields put over it — never a file that has forgotten a
    /// key some other part of the app keeps there.
    pub fn save(&self) {
        let own = serde_json::to_value(self).unwrap_or_default();
        write_merged(own);
    }

    /// Every size inside its range and every offset a real, non-negative
    /// number — a hand-edited file, or a range that has changed since.
    pub fn clamp(&mut self) {
        self.sidebar_width = within(self.sidebar_width, &SIDEBAR, SIDEBAR_W);
        clamp_float(&mut self.float);
        if let Place::Float(f) = &mut self.place {
            clamp_float(f);
        }
        self.collapsed.dedup();
    }

    pub fn is_collapsed(&self, section: &str) -> bool {
        self.collapsed.iter().any(|s| s == section)
    }

    pub fn toggle_collapsed(&mut self, section: &str) {
        if self.is_collapsed(section) {
            self.collapsed.retain(|s| s != section);
        } else {
            self.collapsed.push(section.to_string());
        }
    }

    /// The layout as it is drawn in `window`, or `None` when the panel
    /// cannot be shown there at all — when it would come out narrower or
    /// shorter than a floating window can be made.
    ///
    /// The same as `self` except in a window narrower than [`NARROW`], where
    /// a docked panel floats by the top corner of the side it is docked on,
    /// a margin in from the window's edges, at the floating window's last
    /// size and never wider than the window less a margin each side. Only
    /// the drawing changes: `self.place` is still the dock.
    pub fn shown(&self, window: Rect) -> Option<Layout> {
        let mut shown = self.clone();
        if let Some(side) = self.place.docked().filter(|_| window.width() < NARROW) {
            shown.place = Place::Float(Floating {
                corner: match side {
                    Side::Left => Corner::TopLeft,
                    Side::Right => Corner::TopRight,
                },
                offset: [MARGIN, MARGIN],
                size: [
                    self.float.size[0].min(window.width() - 2.0 * MARGIN),
                    self.float.size[1],
                ],
            });
        }
        let r = shown.rect_in(window, FLOAT_FIT);
        (r.width() >= *FLOAT_WIDTH.start() && r.height() >= *FLOAT_HEIGHT.start()).then_some(shown)
    }

    /// The panel's rectangle in `window`, for content `fit` tall: the
    /// floating window, or the sidebar.
    pub fn rect_in(&self, window: Rect, fit: f32) -> Rect {
        match self.place {
            Place::Float(f) => open_rect(&f, window, fit),
            _ => self.sidebar(window).unwrap_or(Rect::NOTHING),
        }
    }

    /// The sidebar's width in `window`: its own, unless that would leave
    /// the picture less than [`STAGE_MIN`].
    pub fn sidebar_width_in(&self, window: Rect) -> f32 {
        self.sidebar_width.min(window.width() - STAGE_MIN).max(0.0)
    }

    /// The docked sidebar's rectangle, when the panel is docked.
    pub fn sidebar(&self, window: Rect) -> Option<Rect> {
        let w = self.sidebar_width_in(window);
        self.place
            .docked()
            .map(|side| sidebar_rect(side, window, w))
    }

    /// What is left of `window` for the picture and everything drawn over
    /// it — the whole window unless the panel is docked.
    pub fn stage(&self, window: Rect) -> Rect {
        let w = self.sidebar_width_in(window);
        match self.place.docked() {
            Some(Side::Left) => {
                Rect::from_min_max(Pos2::new(window.min.x + w, window.min.y), window.max)
            }
            Some(Side::Right) => {
                Rect::from_min_max(window.min, Pos2::new(window.max.x - w, window.max.y))
            }
            None => window,
        }
    }
}

/// The crop tool's aspect lock (`edit::crop::Aspect`), as `layout.json`
/// keeps it under `"crop"`: whether it is on, and the ratio as a width and a
/// height — none for the picture's own. It is the user's habit, not a fact
/// about any one picture, which is why it lives here and not in the edit.
///
/// On, at the original, when nothing is saved: a crop that keeps the
/// picture's shape is what a crop that only trims wants, and it is the
/// default a click on the lock is one step from undoing.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropAspect {
    pub locked: bool,
    pub ratio: Option<[f32; 2]>,
}

impl Default for CropAspect {
    fn default() -> CropAspect {
        CropAspect {
            locked: true,
            ratio: None,
        }
    }
}

impl CropAspect {
    /// The saved lock; the default with no file, or none worth reading.
    pub fn load() -> CropAspect {
        path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map_or_else(CropAspect::default, |t| CropAspect::from_json(&t))
    }

    /// The `"crop"` key of a whole `layout.json`, read field by field the
    /// way [`Layout::from_json`] reads its own: a field this version cannot
    /// read is that field's default. A ratio that is not two real, positive
    /// numbers is the original.
    pub fn from_json(text: &str) -> CropAspect {
        let d = CropAspect::default();
        let Ok(serde_json::Value::Object(map)) = serde_json::from_str(text) else {
            return d;
        };
        let Some(serde_json::Value::Object(crop)) = map.get("crop") else {
            return d;
        };
        let locked = crop
            .get("locked")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(d.locked);
        let ratio = crop
            .get("ratio")
            .and_then(|v| <[f32; 2]>::deserialize(v).ok())
            .filter(|[w, h]| w.is_finite() && h.is_finite() && *w > 0.0 && *h > 0.0);
        CropAspect { locked, ratio }
    }

    /// Best-effort save, into the same file as the panel's layout and
    /// leaving everything else in it as it is.
    pub fn save(&self) {
        let mut own = serde_json::Map::new();
        own.insert(
            "crop".to_string(),
            serde_json::to_value(self).unwrap_or_default(),
        );
        write_merged(serde_json::Value::Object(own));
    }
}

/// `own`'s keys put over whatever object `existing` holds — or over nothing,
/// when it holds none — as the pretty JSON the file is written in.
fn merged(existing: Option<&str>, own: serde_json::Value) -> String {
    let mut map = match existing.map(serde_json::from_str::<serde_json::Value>) {
        Some(Ok(serde_json::Value::Object(map))) => map,
        _ => serde_json::Map::new(),
    };
    if let serde_json::Value::Object(own) = own {
        for (k, v) in own {
            map.insert(k, v);
        }
    }
    serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap_or_default()
}

/// Write `own`'s keys into `layout.json`, keeping the rest of it.
fn write_merged(own: serde_json::Value) {
    let Some(path) = path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let existing = std::fs::read_to_string(&path).ok();
    if let Err(e) = std::fs::write(&path, merged(existing.as_deref(), own)) {
        log::warn!("{}: {e}", path.display());
    }
}

fn within(v: f32, r: &RangeInclusive<f32>, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(*r.start(), *r.end())
    } else {
        fallback
    }
}

fn clamp_float(f: &mut Floating) {
    f.size[0] = within(f.size[0], &FLOAT_WIDTH, FLOAT_W);
    f.size[1] = within(f.size[1], &FLOAT_HEIGHT, FLOAT_FIT);
    for o in &mut f.offset {
        *o = if o.is_finite() { o.max(0.0) } else { MARGIN };
    }
}

/// `~/.config/delightviewer/layout.json`, found the way `keymap.toml` is.
/// `None` when neither variable names an absolute directory — unset, empty
/// or relative — so a layout is neither read from nor written into whatever
/// directory the viewer was started in.
fn path() -> Option<PathBuf> {
    path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

/// [`path`], from the two variables' values.
fn path_from(xdg_config_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute(xdg_config_home).or_else(|| absolute(home).map(|h| h.join(".config")))?;
    Some(base.join("delightviewer").join("layout.json"))
}

pub fn sidebar_rect(side: Side, window: Rect, width: f32) -> Rect {
    match side {
        Side::Left => Rect::from_min_max(window.min, Pos2::new(window.min.x + width, window.max.y)),
        Side::Right => {
            Rect::from_min_max(Pos2::new(window.max.x - width, window.min.y), window.max)
        }
    }
}

/// A floating window's size in `stage`: its width, and the least of its own
/// height, what its content needs (`fit`) and the stage's height less a
/// margin above and below.
pub fn float_size(f: &Floating, stage: Rect, fit: f32) -> Vec2 {
    let h = f.size[1].min(fit).min(stage.height() - 2.0 * MARGIN);
    Vec2::new(f.size[0].min(stage.width()), h.max(0.0))
}

/// The window's rectangle: its corner's offset and its size, kept inside
/// the stage.
pub fn open_rect(f: &Floating, stage: Rect, fit: f32) -> Rect {
    let size = float_size(f, stage, fit);
    let [dx, dy] = f.offset;
    let x = match f.corner {
        Corner::TopLeft | Corner::BottomLeft => stage.min.x + dx,
        Corner::TopRight | Corner::BottomRight => stage.max.x - dx - size.x,
    };
    let y = match f.corner {
        Corner::TopLeft | Corner::TopRight => stage.min.y + dy,
        Corner::BottomLeft | Corner::BottomRight => stage.max.y - dy - size.y,
    };
    clamp_inside(Rect::from_min_size(Pos2::new(x, y), size), stage)
}

/// `rect` moved, and shrunk if it must be, to lie inside `area`.
pub fn clamp_inside(rect: Rect, area: Rect) -> Rect {
    let size = rect.size().min(area.size());
    let x = rect
        .min
        .x
        .clamp(area.min.x, (area.max.x - size.x).max(area.min.x));
    let y = rect
        .min
        .y
        .clamp(area.min.y, (area.max.y - size.y).max(area.min.y));
    Rect::from_min_size(Pos2::new(x, y), size)
}

/// `f` at the rectangle `rect`: anchored to the stage's corner nearest its
/// center. The size is `f`'s own — `rect` may be shorter than `f` allows
/// because its content is.
pub fn anchored(rect: Rect, stage: Rect, f: Floating) -> Floating {
    let left = rect.center().x < stage.center().x;
    let top = rect.center().y < stage.center().y;
    let corner = match (left, top) {
        (true, true) => Corner::TopLeft,
        (false, true) => Corner::TopRight,
        (true, false) => Corner::BottomLeft,
        (false, false) => Corner::BottomRight,
    };
    let dx = if left {
        rect.min.x - stage.min.x
    } else {
        stage.max.x - rect.max.x
    };
    let dy = if top {
        rect.min.y - stage.min.y
    } else {
        stage.max.y - rect.max.y
    };
    Floating {
        corner,
        offset: [dx.max(0.0), dy.max(0.0)],
        ..f
    }
}

/// Where a dragged panel would go now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    Dock(Side),
    /// A floating window at this rectangle.
    Float(Rect),
    /// Back where it came from: nothing changes.
    Stay,
}

/// The pointer's drop zone for `side`, with the panel at `from`: the
/// sidebar itself when the panel is docked there, else a strip at the
/// stage's edge on that side.
pub fn zone(side: Side, from: Place, window: Rect, sidebar_w: f32) -> Rect {
    if from.docked() == Some(side) {
        return sidebar_rect(side, window, sidebar_w);
    }
    sidebar_rect(side, window, EDGE.min(window.width() / 2.0))
}

/// Where a drop at `p` puts a panel that was at `from`: a dock when `p` is
/// in a side's zone (the side it is already on is no change), and anywhere
/// else floating at `float_at` — where the caller has worked out the window
/// would sit under the pointer.
pub fn target(p: Pos2, from: Place, window: Rect, sidebar_w: f32, float_at: Rect) -> Target {
    for side in [Side::Left, Side::Right] {
        if zone(side, from, window, sidebar_w).contains(p) {
            return if from.docked() == Some(side) {
                Target::Stay
            } else {
                Target::Dock(side)
            };
        }
    }
    Target::Float(float_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(875.0, 600.0))
    }

    /// The default is docked right, and a docked panel's width comes out
    /// of the picture's side, not from under it.
    #[test]
    fn a_docked_sidebar_takes_its_width_from_the_stage() {
        let mut l = Layout::default();
        assert_eq!(l.place, Place::DockRight);
        let stage = l.stage(window());
        assert_eq!(stage.width(), 875.0 - SIDEBAR_W);
        assert_eq!(stage.min.x, 0.0);
        let side = l.sidebar(window()).unwrap_or(Rect::NOTHING);
        assert_eq!(side.min.x, stage.max.x, "side by side, no overlap");
        l.place = Place::DockLeft;
        let stage = l.stage(window());
        assert_eq!(stage.min.x, SIDEBAR_W);
        assert_eq!(stage.max.x, 875.0);
        l.place = Place::Float(Floating::default());
        assert_eq!(l.stage(window()), window(), "floating takes nothing");
        assert_eq!(l.sidebar(window()), None);
        // A narrow window keeps STAGE_MIN of picture.
        l.place = Place::DockRight;
        l.sidebar_width = 560.0;
        let small = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0));
        assert_eq!(l.stage(small).width(), STAGE_MIN);
    }

    /// A window keeps its distance from the corner it is nearest, so a
    /// resize carries it along — and it is never outside the stage.
    #[test]
    fn a_floating_window_follows_its_corner_and_stays_inside() {
        let f = Floating {
            corner: Corner::BottomRight,
            offset: [20.0, 30.0],
            size: [320.0, 300.0],
        };
        let r = open_rect(&f, window(), 1000.0);
        assert_eq!(r.max, Pos2::new(855.0, 570.0));
        assert_eq!(r.size(), Vec2::new(320.0, 300.0));
        let bigger = Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 900.0));
        assert_eq!(open_rect(&f, bigger, 1000.0).max, Pos2::new(1180.0, 870.0));
        // Shorter content, a shorter window, still by its corner.
        assert_eq!(open_rect(&f, window(), 200.0).height(), 200.0);
        // Fit content stops short of the stage's margins.
        let fit = Floating {
            size: [320.0, FLOAT_FIT],
            ..f
        };
        assert_eq!(
            open_rect(&fit, window(), 5000.0).height(),
            600.0 - 2.0 * MARGIN
        );
        // An offset bigger than the stage is pulled back inside it.
        let far = Floating {
            corner: Corner::TopLeft,
            offset: [5000.0, 5000.0],
            ..f
        };
        let r = open_rect(&far, window(), 1000.0);
        assert!(window().contains_rect(r), "{r:?}");
        // And a rectangle bigger than the area shrinks to it.
        let huge = Rect::from_min_size(Pos2::new(-50.0, -50.0), Vec2::new(2000.0, 2000.0));
        assert_eq!(clamp_inside(huge, window()), window());
    }

    #[test]
    fn a_dropped_window_is_anchored_to_its_nearest_corner() {
        let f = Floating::default();
        let top_left = Rect::from_min_size(Pos2::new(40.0, 50.0), Vec2::new(320.0, 200.0));
        let a = anchored(top_left, window(), f);
        assert_eq!((a.corner, a.offset), (Corner::TopLeft, [40.0, 50.0]));
        let bottom_right = Rect::from_min_size(Pos2::new(500.0, 350.0), Vec2::new(320.0, 200.0));
        let a = anchored(bottom_right, window(), f);
        assert_eq!((a.corner, a.offset), (Corner::BottomRight, [55.0, 50.0]));
        // Anchored and opened again, it is where it was dropped.
        assert_eq!(open_rect(&a, window(), 200.0), bottom_right);
        assert_eq!(a.size, f.size, "the size is the window's own");
    }

    /// The edge strips dock, the side it is already docked on is no change,
    /// and anywhere else floats where it was let go.
    #[test]
    fn the_drop_target_follows_the_pointer() {
        let w = window();
        let at = Rect::from_min_size(Pos2::new(300.0, 100.0), Vec2::new(320.0, 300.0));
        let docked = Place::DockRight;
        assert_eq!(
            target(Pos2::new(10.0, 300.0), docked, w, 320.0, at),
            Target::Dock(Side::Left)
        );
        assert_eq!(
            target(Pos2::new(700.0, 300.0), docked, w, 320.0, at),
            Target::Stay
        );
        assert_eq!(
            target(Pos2::new(400.0, 300.0), docked, w, 320.0, at),
            Target::Float(at)
        );
        let floating = Place::Float(Floating::default());
        assert_eq!(
            target(Pos2::new(870.0, 10.0), floating, w, 320.0, at),
            Target::Dock(Side::Right)
        );
        assert_eq!(
            target(Pos2::new(5.0, 590.0), floating, w, 320.0, at),
            Target::Dock(Side::Left)
        );
        // Just inside the strip, and just outside it.
        assert_eq!(
            target(Pos2::new(EDGE - 1.0, 300.0), floating, w, 320.0, at),
            Target::Dock(Side::Left)
        );
        assert_eq!(
            target(Pos2::new(EDGE + 1.0, 300.0), floating, w, 320.0, at),
            Target::Float(at)
        );
        // Docked left, the right edge strip is the window's right edge.
        assert_eq!(
            target(Pos2::new(860.0, 300.0), Place::DockLeft, w, 320.0, at),
            Target::Dock(Side::Right)
        );
    }

    #[test]
    fn a_layout_round_trips_through_its_file() {
        let l = Layout {
            version: VERSION,
            place: Place::Float(Floating {
                corner: Corner::BottomLeft,
                offset: [12.0, 34.0],
                size: [400.0, 500.0],
            }),
            sidebar_width: 410.0,
            float: Floating {
                corner: Corner::TopLeft,
                offset: [1.0, 2.0],
                size: [300.0, FLOAT_FIT],
            },
            collapsed: vec!["colour".to_string()],
        };
        let text = l.to_json();
        assert!(text.contains("\"version\": 1"), "{text}");
        assert!(text.contains('\n'), "pretty");
        assert_eq!(Layout::from_json(&text), l);
        for place in [Place::DockLeft, Place::DockRight] {
            let l = Layout {
                place,
                ..Layout::default()
            };
            assert_eq!(Layout::from_json(&l.to_json()), l);
        }
    }

    /// Nothing in the file can stop the panel opening: a corrupt file is the
    /// default, a field this version cannot read is that field's default
    /// and the rest still counts, and numbers come back inside their ranges.
    #[test]
    fn a_bad_layout_file_falls_back_to_the_defaults() {
        let d = Layout::default();
        assert_eq!(Layout::from_json(""), d);
        assert_eq!(Layout::from_json("{ not json"), d);
        assert_eq!(Layout::from_json("[1, 2]"), d);
        assert_eq!(Layout::from_json("{}"), d);
        let l = Layout::from_json(
            r#"{ "version": 9, "place": "dock_top", "sidebar_width": 400,
                 "collapsed": ["light", 3, null], "future": true }"#,
        );
        assert_eq!(l.place, d.place, "an unknown place is the default place");
        assert_eq!(l.sidebar_width, 400.0, "…and the width still counts");
        assert_eq!(l.collapsed, vec!["light".to_string()]);
        assert_eq!(l.version, VERSION);
        let l = Layout::from_json(
            r#"{ "sidebar_width": 9000, "place": { "float": {
                 "corner": "top_left", "offset": [-5, 1e40], "size": [10, 99999] } } }"#,
        );
        assert_eq!(l.sidebar_width, *SIDEBAR.end());
        let Place::Float(f) = l.place else {
            panic!("the float was readable: {l:?}");
        };
        assert_eq!(f.offset[0], 0.0);
        assert_eq!(f.size, [*FLOAT_WIDTH.start(), *FLOAT_HEIGHT.end()]);
    }

    /// Narrower than NARROW, a docked panel is drawn floating — inside the
    /// window, a margin in from its edges, by the top of its own side —
    /// while the saved place stays the dock, and it is back on its side the
    /// moment the window is wide again. Too small for the panel at all, it
    /// is not shown.
    #[test]
    fn a_narrow_window_floats_a_docked_panel_without_moving_it() {
        let narrow = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 600.0));
        for (place, corner) in [
            (Place::DockRight, Corner::TopRight),
            (Place::DockLeft, Corner::TopLeft),
        ] {
            let l = Layout {
                place,
                float: Floating {
                    size: [FLOAT_WIDTH.end() - 1.0, FLOAT_FIT],
                    ..Floating::default()
                },
                ..Layout::default()
            };
            let shown = l.shown(narrow).expect("room for it");
            let Place::Float(f) = shown.place else {
                panic!("still docked in a narrow window: {shown:?}");
            };
            assert_eq!(f.corner, corner);
            assert_eq!(l.place, place, "the saved place is untouched");
            let r = shown.rect_in(narrow, 900.0);
            assert!(narrow.shrink(MARGIN).contains_rect(r), "{r:?}");
            assert_eq!(
                r.width(),
                420.0 - 2.0 * MARGIN,
                "no wider than the window less its margins"
            );
            assert_eq!(
                shown.stage(narrow),
                narrow,
                "floating takes nothing from the picture"
            );
            // Wide again: docked again.
            assert_eq!(l.shown(window()), Some(l.clone()));
            let just = Rect::from_min_size(Pos2::ZERO, Vec2::new(NARROW, 600.0));
            assert_eq!(
                l.shown(just).map(|s| s.place),
                Some(place),
                "NARROW itself docks"
            );
        }
        // A floating panel is shown where it is.
        let floating = Layout {
            place: Place::Float(Floating::default()),
            ..Layout::default()
        };
        assert_eq!(floating.shown(narrow), Some(floating.clone()));
        // Too small for any panel: none.
        let tiny = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 600.0));
        assert_eq!(Layout::default().shown(tiny), None);
        assert_eq!(floating.shown(tiny), None);
        let short = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 100.0));
        assert_eq!(Layout::default().shown(short), None);
        assert_eq!(floating.shown(short), None);
    }

    /// With no absolute home in the environment there is no layout file,
    /// rather than one in whatever directory the viewer started in.
    #[test]
    fn no_home_is_no_layout_file() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(path_from(None, None), None);
        assert_eq!(path_from(os(""), os("")), None);
        assert_eq!(path_from(None, os("home")), None);
        assert_eq!(
            path_from(os(""), os("/home/me")),
            Some(PathBuf::from("/home/me/.config/delightviewer/layout.json"))
        );
        assert_eq!(
            path_from(os("/etc/xdg"), None),
            Some(PathBuf::from("/etc/xdg/delightviewer/layout.json"))
        );
    }

    /// The crop's lock rides in the same file under its own key: it goes in
    /// and comes back out, the panel's layout written after it does not
    /// forget it, and it written after the layout does not forget the
    /// layout.
    #[test]
    fn the_crop_lock_round_trips_beside_the_layout() {
        let crop = CropAspect {
            locked: false,
            ratio: Some([4.0, 5.0]),
        };
        let mut own = serde_json::Map::new();
        own.insert(
            "crop".to_string(),
            serde_json::to_value(crop).unwrap_or_default(),
        );
        let layout = Layout {
            sidebar_width: 400.0,
            ..Layout::default()
        };
        // The lock first, then the layout over it…
        let text = merged(None, serde_json::Value::Object(own.clone()));
        assert_eq!(CropAspect::from_json(&text), crop);
        let text = merged(
            Some(&text),
            serde_json::to_value(&layout).unwrap_or_default(),
        );
        assert_eq!(
            CropAspect::from_json(&text),
            crop,
            "the layout's save kept it"
        );
        assert_eq!(Layout::from_json(&text), layout);
        // …and the other way about.
        let text = merged(None, serde_json::to_value(&layout).unwrap_or_default());
        let text = merged(Some(&text), serde_json::Value::Object(own));
        assert_eq!(Layout::from_json(&text), layout, "the lock's save kept it");
        assert_eq!(CropAspect::from_json(&text), crop);
        // A file that is not an object is started over.
        let text = merged(
            Some("[1, 2]"),
            serde_json::to_value(&layout).unwrap_or_default(),
        );
        assert_eq!(Layout::from_json(&text), layout);
    }

    /// Nothing in the file can stop the crop tool opening: no key, a broken
    /// file or a ratio that is not two positive numbers is the default —
    /// locked, at the original — field by field.
    #[test]
    fn a_bad_crop_lock_falls_back_to_locked_at_the_original() {
        let d = CropAspect::default();
        assert!(d.locked && d.ratio.is_none());
        for text in ["", "{ nope", "[]", "{}", r#"{ "crop": 3 }"#] {
            assert_eq!(CropAspect::from_json(text), d, "{text}");
        }
        let c = CropAspect::from_json(r#"{ "crop": { "locked": false, "ratio": [0, 5] } }"#);
        assert_eq!(
            c,
            CropAspect {
                locked: false,
                ratio: None
            }
        );
        let c = CropAspect::from_json(r#"{ "crop": { "locked": "yes", "ratio": [16, 9] } }"#);
        assert_eq!(
            c,
            CropAspect {
                locked: true,
                ratio: Some([16.0, 9.0])
            }
        );
        let c = CropAspect::from_json(r#"{ "crop": { "ratio": [-1, 2, 3] } }"#);
        assert_eq!(c, d);
    }

    #[test]
    fn a_section_folds_and_unfolds() {
        let mut l = Layout::default();
        assert!(!l.is_collapsed("light"));
        l.toggle_collapsed("light");
        assert!(l.is_collapsed("light"));
        l.toggle_collapsed("light");
        assert!(!l.is_collapsed("light") && l.collapsed.is_empty());
    }
}
