use super::InputSource;

// Hit testing only. The exclusion pass must see even the real cursor.
pub fn is_cursor(layer: i32, cursor_level: i32, owner: Option<&str>, title: Option<&str>) -> bool {
    layer == cursor_level && owner == Some("Window Server") && title == Some("Cursor")
}

// Only the registered Canvas is permanently transparent to mouse input.
pub fn is_canvas(id: u32, pid: i32, canvas: u32) -> bool {
    id != 0 && id == canvas && pid as u32 == std::process::id()
}

/// The Dock keeps a full-screen transparent backdrop at its window
/// level covering the whole display; it cannot occlude a press. The
/// caller proves native Dock identity (bundle identifier, never a
/// localized owner or title) and the exact screen fit.
pub fn is_dock_backdrop(
    layer: i32,
    dock_level: i32,
    native_dock: bool,
    exact_screen_fit: bool,
) -> bool {
    layer == dock_level && native_dock && exact_screen_fit
}

/// A surface at exactly zero alpha displays nothing and cannot be
/// the press target. Translucent (0 < alpha < 1) surfaces can, so
/// they are never exempted by opacity.
pub fn is_fully_transparent(alpha: f64) -> bool {
    alpha <= 0.0
}

pub fn bundle_id_matches(requested: &str, native: &str) -> bool {
    requested == native && valid_bundle_id(requested)
}

pub fn valid_bundle_id(id: &str) -> bool {
    id.split('.').all(|part| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

// Also passed by value to the capture bridge. Zero denotes an ordered-out surface.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FilterCacheState {
    pub generation: u64,
    pub display: u32,
    pub ids: [u32; 3],
}
impl FilterCacheState {
    pub fn covers(self, next: Self) -> bool {
        self.display == next.display
            && self.generation == next.generation
            && covers_ids(self.ids, next.ids)
    }
}

pub fn covers_ids(old: [u32; 3], next: [u32; 3]) -> bool {
    old == next || next.into_iter().all(|id| id == 0 || old.contains(&id))
}

pub fn active_ids(mut ids: [u32; 3]) -> ([u32; 3], usize) {
    ids.sort_unstable();
    let hidden = ids.partition_point(|&id| id == 0);
    ids.rotate_left(hidden);
    (ids, ids.len() - hidden)
}

// A read has one packed RGBA destination. Count even the borrowed BGRA
// surface for the duration of the copy, including its row padding.
pub fn stream_fits(width: u32, height: u32, stride: usize) -> bool {
    const PIXEL_LIMIT: usize = 33_554_432;
    let Some(row) = (width as usize).checked_mul(4) else {
        return false;
    };
    row != 0
        && height != 0
        && stride >= row
        && stride
            .checked_add(row)
            .is_some_and(|bytes| bytes <= PIXEL_LIMIT / height as usize)
}

// A visible window can have no interactive region (TrayOnly).
pub fn valid_hud(ids: [u32; 3], pill_surface: bool, panel: bool) -> bool {
    ids[0] != 0 && pill_surface == (ids[1] != 0) && panel == (ids[2] != 0)
}

pub fn event_source(pid: i64, data: i64, marker: i64) -> InputSource {
    if data == marker {
        InputSource::Synthetic
    } else if pid == 0 {
        InputSource::Physical
    } else {
        InputSource::ExternalInjected
    }
}

pub fn on_overlay(ids: [u32; 3], target: i64, inside: bool) -> bool {
    if target == 0 {
        inside
    } else {
        target == i64::from(ids[1]) || target == i64::from(ids[2])
    }
}

pub enum Hit {
    Outside,
    Panel,
    Pill,
    TrustedPill,
}

// This only exempts a click from takeover. AppKit authenticates the decision.
pub fn button_on_overlay(
    source: InputSource,
    ids: [u32; 3],
    target: i64,
    recipient: i64,
    hit: Hit,
) -> bool {
    let own = i64::from(std::process::id());
    if source != InputSource::Physical || (recipient != 0 && recipient != own) {
        return false;
    }
    let inside = match hit {
        Hit::Pill | Hit::TrustedPill => ids[1] != 0,
        Hit::Panel => ids[2] != 0,
        Hit::Outside => false,
    };
    // The annotated window can disagree with the recipient on a trusted click.
    on_overlay(ids, target, inside)
        || (recipient == own && inside && matches!(hit, Hit::TrustedPill))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_backdrop_requires_native_dock_layer_and_exact_display_fit() {
        assert!(is_dock_backdrop(20, 20, true, true));
        assert!(!is_dock_backdrop(20, 20, true, false));
        assert!(!is_dock_backdrop(0, 20, true, true));
        assert!(!is_dock_backdrop(20, 20, false, true));
        assert!(is_fully_transparent(0.0));
        assert!(!is_fully_transparent(0.51));
        assert!(!is_fully_transparent(1.0));
    }
}
