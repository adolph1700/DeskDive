//! Resolve a named control to a point; input goes through the normal driver.

use std::{
    ffi::CStr,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use tokio::sync::Semaphore;

use super::{
    AXIsProcessTrusted, AXUIElementCopyElementAtPosition, AXUIElementCreateSystemWide, CFGetTypeID,
    CFRef, CGPoint, OwnedCF, screens,
};
use crate::desktop::{DesktopError, NormPoint, Observation};
use crate::models::{NativeMenuSelection, ScopedNativeLabel};

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(value: CFRef) -> CFRef;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(array: CFRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFRef, index: isize) -> CFRef;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(value: CFRef) -> u8;
}

const MAX_NODES: usize = 256;
const LOOKUP_BUDGET: Duration = Duration::from_millis(500);
const LABEL_SETTLE_DELAY: Duration = Duration::from_millis(50);
const SELECTION_BUDGET: Duration = Duration::from_millis(1200);
const SELECTION_SAMPLE_INTERVAL: Duration = Duration::from_millis(45);
static LOOKUP: Semaphore = Semaphore::const_new(1);

#[derive(Clone)]
pub(super) struct MenuClick {
    window_id: u32,
    label: String,
    popup: Arc<OnceLock<Option<(i32, u32)>>>,
}

tokio::task_local! {
    static MENU_CLICK: MenuClick;
}

pub(crate) fn menu_option(query: &str) -> Option<NativeMenuSelection> {
    let selection: NativeMenuSelection =
        serde_json::from_str(query.strip_prefix("menu_option:")?).ok()?;
    (!selection.field.trim().is_empty() && !selection.option.trim().is_empty()).then_some(selection)
}

pub(crate) fn field_focus(query: &str) -> Option<&str> {
    query
        .strip_prefix("field_focus:")
        .map(str::trim)
        .filter(|label| !label.is_empty())
}

pub(crate) fn text_confirmation(query: &str) -> Option<crate::models::NativeTextConfirmation> {
    use crate::models::NativeTextConfirmation;
    let confirmation: NativeTextConfirmation =
        serde_json::from_str(query.strip_prefix(NativeTextConfirmation::QUERY_PREFIX)?).ok()?;
    confirmation.is_valid().then_some(confirmation)
}

pub(crate) fn with_menu_option<T>(
    observation: &Observation,
    option: &str,
    action: impl Future<Output = T>,
) -> Option<impl Future<Output = T>> {
    let window_id = observation.active_window.as_ref()?.id.parse().ok()?;
    Some(MENU_CLICK.scope(
        MenuClick {
            window_id,
            label: option.to_lowercase(),
            popup: Arc::default(),
        },
        action,
    ))
}

pub(super) fn has_menu_click() -> bool {
    MENU_CLICK.try_with(|_| ()).is_ok()
}

pub(super) fn menu_click() -> Option<MenuClick> {
    MENU_CLICK.try_with(Clone::clone).ok()
}

pub(crate) fn inherit_menu_context<T>(task: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let menu = menu_click();
    move || match menu {
        Some(menu) => MENU_CLICK.sync_scope(menu, task),
        None => task(),
    }
}

impl MenuClick {
    pub(super) fn matches_window(
        &self,
        window_id: u32,
        pid: i32,
        popup: Option<(i32, u32)>,
    ) -> bool {
        self.window_id == window_id
            && popup.is_none_or(|(owner, _)| owner == pid)
            && *self.popup.get_or_init(|| popup) == popup
    }
}

pub(super) async fn validate_menu_click(point: CGPoint) -> Result<(), DesktopError> {
    let Some(expected) = menu_click() else {
        return Ok(());
    };
    let unavailable =
        || DesktopError::Unavailable("The named menu option is no longer under the pointer".into());
    let permit = LOOKUP.try_acquire().map_err(|_| unavailable())?;
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        menu_option_at(point, &expected)
    });
    match tokio::time::timeout(LOOKUP_BUDGET, worker).await {
        Ok(Ok(Some(()))) => Ok(()),
        _ => Err(unavailable()),
    }
}

fn menu_option_at(point: CGPoint, expected: &MenuClick) -> Option<()> {
    let system = system_element()?;
    let (_, before) = system.foreground().ok()?;
    if before.window_id != expected.window_id {
        return None;
    }
    let mut element = element_at(&system, point)?;
    for _ in 0..8 {
        if element.pid().ok()? != before.pid {
            return None;
        }
        if element.string(c"AXRole").ok()?.as_deref() == Some("AXMenuItem") {
            let (_, after) = system.foreground().ok()?;
            return (before == after && enabled(&element) && is_named(&element, &expected.label))
                .then_some(());
        }
        element = element.required_element(c"AXParent").ok()?;
    }
    None
}

pub(crate) async fn locate(observation: &Observation, query: &str) -> Option<NormPoint> {
    let scoped = query
        .strip_prefix("label_in:")
        .map(serde_json::from_str::<ScopedNativeLabel>)
        .transpose()
        .ok()?;
    let option = menu_option(query);
    let field = field_focus(query);
    let confirmation = text_confirmation(query);
    let roles = if option.is_some() {
        ControlRole::MenuOption
    } else if field.is_some() {
        ControlRole::TextField
    } else {
        ControlRole::Any
    };
    let (label, within) = match scoped {
        Some(scope) => (scope.label, Some(scope.within)),
        None => (
            match option {
                Some(selection) => selection.option,
                None => match confirmation {
                    Some(confirmation) => confirmation.label,
                    None => field.or_else(|| query.strip_prefix("label:"))?.into(),
                },
            },
            None,
        ),
    };
    let window = observation.active_window.as_ref()?;
    let window_id = window.id.parse().ok()?;
    let window_bounds = window.bounds?;
    let bounds = observation.bounds;
    let permit = LOOKUP.try_acquire().ok()?;
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let label = label.trim().to_lowercase();
        let within = within.map(|text| text.trim().to_lowercase());
        let expires = Instant::now() + LOOKUP_BUDGET;
        let mut found = find_label(window_id, &label, within.as_deref(), roles, expires)?;
        // A saved or selected value can be visible before the rest of a form
        // finishes laying out, and a web view's AX tree can still be
        // incomplete on the first traversal. Retry only a complete lookup
        // with no hittable result until the budget runs out, never one that
        // was ambiguous or lost its window.
        while matches!(found, LabelLookup::Missing)
            && !matches!(roles, ControlRole::MenuOption)
            && expires.saturating_duration_since(Instant::now()) > LABEL_SETTLE_DELAY
        {
            std::thread::sleep(LABEL_SETTLE_DELAY);
            found = find_label(window_id, &label, within.as_deref(), roles, expires)?;
        }
        let (_, point) = found.control()?;
        let (x, y) = screens()
            .ok()?
            .into_iter()
            .find(|screen| screen.points.contains(&point))?
            .to_pixels(point);
        if !window_bounds.contains(x, y) {
            return None;
        }
        NormPoint::from_pixel(bounds, x, y).ok()
    });
    tokio::time::timeout(LOOKUP_BUDGET, worker)
        .await
        .ok()?
        .ok()?
}

pub(crate) async fn text_focus_confirmed(
    before: &Observation,
    after: &Observation,
    field: &str,
) -> bool {
    let Some(window_id) = same_observed_window(before, after) else {
        return false;
    };
    let field = field.to_lowercase();
    let Ok(permit) = LOOKUP.try_acquire() else {
        return false;
    };
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let system = system_element()?;
        let (app, initial) = system.foreground().ok()?;
        if initial.window_id != window_id {
            return None;
        }
        let focused = app.focused_control(&initial).ok()??;
        if !matches!(
            focused.string(c"AXRole").ok()?.as_deref(),
            Some("AXTextField" | "AXTextArea")
        ) || !is_named(&focused, &field)
            || system.focused_control(&initial).ok()?? != focused
        {
            return None;
        }
        let (_, final_window) = system.foreground().ok()?;
        (initial == final_window).then_some(())
    });
    matches!(
        tokio::time::timeout(LOOKUP_BUDGET, worker).await,
        Ok(Ok(Some(())))
    )
}

pub(crate) fn same_observed_window(before: &Observation, after: &Observation) -> Option<u32> {
    let before_window = before.active_window.as_ref()?;
    let after_window = after.active_window.as_ref()?;
    if after_window.id != before_window.id
        || after_window.app != before_window.app
        || after_window.bounds != before_window.bounds
        || before.bounds != after.bounds
        || before.monitors != after.monitors
    {
        return None;
    }
    before_window.id.parse().ok()
}

pub(crate) async fn selection_confirmed(
    before: &Observation,
    after: &Observation,
    selection: NativeMenuSelection,
) -> bool {
    let trace = std::env::var_os("DESKDIVE_NATIVE_SELECTION_TRACE").is_some();
    let Some(window_id) = same_observed_window(before, after) else {
        if trace {
            eprintln!("native-selection: the observed window or display scope changed");
        }
        return false;
    };
    let Ok(permit) = LOOKUP.try_acquire() else {
        if trace {
            eprintln!("native-selection: lookup busy");
        }
        return false;
    };
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let field = selection.field.trim().to_lowercase();
        let option = selection.option.trim().to_lowercase();
        let started = Instant::now();
        while started.elapsed() < SELECTION_BUDGET {
            let focused = focused_popup_value(window_id, &field, &option, trace);
            let exact = if focused.is_none() {
                let expires = (Instant::now() + LOOKUP_BUDGET).min(started + SELECTION_BUDGET);
                find_label(window_id, &field, None, ControlRole::Popup, expires)
                    .and_then(LabelLookup::control)
                    .map(|(control, _)| has_selected_value(&control, &option, trace))
            } else {
                None
            };
            if trace {
                eprintln!(
                    "native-selection: elapsed_ms={} focused={focused:?} exact={exact:?}",
                    started.elapsed().as_millis()
                );
            }
            if focused == Some(true) || exact == Some(true) {
                return true;
            }
            std::thread::sleep(SELECTION_SAMPLE_INTERVAL);
        }
        false
    });
    let result = tokio::time::timeout(SELECTION_BUDGET, worker).await;
    if trace {
        eprintln!("native-selection: result={result:?}");
    }
    matches!(result, Ok(Ok(true)))
}

fn focused_popup_value(window_id: u32, field: &str, option: &str, trace: bool) -> Option<bool> {
    let system = system_element()?;
    let (app, before) = system.foreground().ok()?;
    let focused = app.focused_control(&before).ok()??;
    if before.window_id != window_id
        || focused.string(c"AXRole").ok()?.as_deref() != Some("AXPopUpButton")
        || !is_named(&focused, field)
        || system.focused_control(&before).ok()?? != focused
    {
        return None;
    }
    let selected = has_selected_value(&focused, option, trace);
    let (_, after) = system.foreground().ok()?;
    (before == after).then_some(selected)
}

const MAX_TEXT_NODES: usize = 4096;
const TEXT_SCAN_BUDGET: Duration = Duration::from_millis(700);

/// Whether the exact line is visible as static text in the observed window.
///
/// `Some` is returned only when a complete scan of that window's native
/// tree observed at least one static text element and the foreground window
/// did not change during the scan. Anything else is `None`, leaving the
/// caller to fall back to pixel recognition or fail closed.
pub(crate) async fn window_text_is_visible(
    observation: &Observation,
    expected: &str,
) -> Option<bool> {
    let window_id: u32 = observation.active_window.as_ref()?.id.parse().ok()?;
    let expected = expected.trim().to_lowercase();
    if expected.is_empty() {
        return None;
    }
    let permit = LOOKUP.try_acquire().ok()?;
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        scan_window_text(window_id, &expected, Instant::now() + TEXT_SCAN_BUDGET)
    });
    tokio::time::timeout(TEXT_SCAN_BUDGET + Duration::from_millis(100), worker)
        .await
        .ok()?
        .ok()?
}

fn scan_window_text(window_id: u32, expected: &str, expires: Instant) -> Option<bool> {
    let system = system_element()?;
    let (_, before) = system.foreground().ok()?;
    if before.window_id != window_id {
        return None;
    }
    let mut nodes: Vec<Node> = Vec::new();
    add_children(&before.window, None, &mut nodes, MAX_TEXT_NODES)?;
    let mut visited = 0usize;
    let mut seen_static = 0usize;
    let mut found = false;
    while let Some((node, _row)) = nodes.pop() {
        if Instant::now() >= expires || node.pid().ok()? != before.pid {
            return None;
        }
        visited += 1;
        let remaining = MAX_TEXT_NODES - visited - nodes.len();
        let role = node.string(c"AXRole").ok()??;
        add_children(&node, None, &mut nodes, remaining)?;
        if role == "AXStaticText"
            && let Some(value) = node.string(c"AXValue").ok().flatten()
        {
            seen_static += 1;
            if matches_label(&value, expected) {
                found = true;
            }
        }
    }
    let (_, after) = system.foreground().ok()?;
    if before != after || seen_static == 0 {
        return None;
    }
    Some(found)
}

fn has_selected_value(control: &OwnedCF, option: &str, trace: bool) -> bool {
    let expanded = control
        .attribute(c"AXExpanded")
        .ok()
        .flatten()
        .is_some_and(|value| unsafe {
            CFGetTypeID(value.0) == CFBooleanGetTypeID() && CFBooleanGetValue(value.0) != 0
        });
    let value = control.string(c"AXValue").ok().flatten();
    let matches = value
        .as_ref()
        .is_some_and(|value| matches_label(value, option));
    if trace {
        eprintln!(
            "native-selection: value_present={} matches={matches} expanded={expanded}",
            value.is_some()
        );
    }
    !expanded && matches
}

#[derive(Clone, Copy)]
enum ControlRole {
    Any,
    MenuOption,
    Popup,
    TextField,
}

fn system_element() -> Option<OwnedCF> {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return None;
    }
    let raw = unsafe { AXUIElementCreateSystemWide() };
    if raw.is_null() {
        return None;
    }
    OwnedCF(raw).element().ok()
}

enum LabelLookup {
    Missing,
    Found(OwnedCF, CGPoint),
}

impl LabelLookup {
    fn control(self) -> Option<(OwnedCF, CGPoint)> {
        match self {
            Self::Missing => None,
            Self::Found(control, point) => Some((control, point)),
        }
    }
}

fn find_label(
    window_id: u32,
    label: &str,
    within: Option<&str>,
    roles: ControlRole,
    expires: Instant,
) -> Option<LabelLookup> {
    if label.is_empty() || within == Some("") {
        return None;
    }
    let system = system_element()?;
    let (_, foreground) = system.foreground().ok()?;
    if foreground.window_id != window_id {
        return None;
    }
    let mut nodes = Vec::new();
    add_children(&foreground.window, None, &mut nodes, MAX_NODES)?;
    let mut visited = 0;
    let mut candidates = Vec::new();
    let mut anchors = Vec::new();
    while let Some((node, enclosing_row)) = nodes.pop() {
        if Instant::now() >= expires || node.pid().ok()? != foreground.pid {
            return None;
        }
        visited += 1;
        let remaining = MAX_NODES - visited - nodes.len();
        let role = node.string(c"AXRole").ok()??;
        if within.is_some() && role == "AXRow" {
            let row = Rc::new(node);
            add_children(&row, Some(&row), &mut nodes, remaining)?;
            continue;
        }
        add_children(&node, enclosing_row.as_ref(), &mut nodes, remaining)?;
        if let (Some(anchor), Some(row)) = (within, enclosing_row.as_ref())
            && role == "AXStaticText"
            && node
                .string(c"AXValue")
                .ok()
                .flatten()
                .is_some_and(|text| matches_label(&text, anchor))
            && control_center(&node).is_some_and(|point| hit_is_control(&system, row, point))
        {
            anchors.push(row.clone());
        }
        let supports_click = matches!(
            role.as_str(),
            "AXButton"
                | "AXCheckBox"
                | "AXRadioButton"
                | "AXPopUpButton"
                | "AXMenuItem"
                | "AXLink"
                | "AXDisclosureTriangle"
        );
        let supports_focus = matches!(role.as_str(), "AXTextField" | "AXTextArea") && {
            let subrole = node.string(c"AXSubrole");
            super::protected::check_roles(
                Some(&role),
                subrole
                    .as_ref()
                    .map(|value| value.as_deref())
                    .map_err(|err| *err),
            )
            .is_ok()
        };
        let supported = match roles {
            ControlRole::Any => supports_click || supports_focus,
            ControlRole::MenuOption => role == "AXMenuItem",
            ControlRole::Popup => role == "AXPopUpButton",
            ControlRole::TextField => supports_focus,
        };
        if supported
            && is_named(&node, label)
            && enabled(&node)
            && let Some(point) = hit_point(&system, &node, &role)
        {
            if within.is_none() && !candidates.is_empty() {
                return None;
            }
            candidates.push((enclosing_row, (node, point)));
        }
    }
    let (_, after) = system.foreground().ok()?;
    if after != foreground || Instant::now() >= expires {
        return None;
    }
    if within.is_none() && candidates.is_empty() {
        return Some(LabelLookup::Missing);
    }
    // A scoped lookup on a not-yet-settled tree finds neither the anchor
    // row nor its candidates. Report Missing so locate()'s settle-retry
    // fires; a present-but-ambiguous anchor or result stays a hard None.
    let scoped_missing = within.is_some() && (anchors.is_empty() || candidates.is_empty());
    let (control, point) = match choose_control(candidates, anchors, within.is_some()) {
        Some(found) => found,
        None if scoped_missing => return Some(LabelLookup::Missing),
        None => return None,
    };
    hit_is_control(&system, &control, point).then_some(LabelLookup::Found(control, point))
}

fn choose_control<R: PartialEq, T>(
    candidates: Vec<(Option<R>, T)>,
    anchors: Vec<R>,
    scoped: bool,
) -> Option<T> {
    let row = if scoped {
        let [row] = anchors.as_slice() else {
            return None;
        };
        Some(row)
    } else {
        None
    };
    let mut matches = candidates
        .into_iter()
        .filter(|(scope, _)| scope.as_ref() == row);
    let (_, control) = matches.next()?;
    matches.next().is_none().then_some(control)
}

type Node = (OwnedCF, Option<Rc<OwnedCF>>);

fn add_children(
    parent: &OwnedCF,
    row: Option<&Rc<OwnedCF>>,
    nodes: &mut Vec<Node>,
    remaining: usize,
) -> Option<()> {
    let (status, children) = parent.copy_attribute(c"AXChildren").ok()?;
    match (status, children) {
        (-25205 | -25212, None) => Some(()),
        (0, Some(children)) if unsafe { CFGetTypeID(children.0) == CFArrayGetTypeID() } => {
            let count = usize::try_from(unsafe { CFArrayGetCount(children.0) }).ok()?;
            if count > remaining {
                return None;
            }
            for index in (0..count).rev() {
                let element = unsafe { CFArrayGetValueAtIndex(children.0, index as isize) };
                if element.is_null() {
                    return None;
                }
                nodes.push((
                    OwnedCF(unsafe { CFRetain(element) }).element().ok()?,
                    row.cloned(),
                ));
            }
            Some(())
        }
        _ => None,
    }
}

fn control_center(control: &OwnedCF) -> Option<CGPoint> {
    let frame = control.frame(|| true).ok()?;
    Some(CGPoint::new(
        frame.origin.x + frame.size.width * 0.5,
        frame.origin.y + frame.size.height * 0.5,
    ))
}

fn hit_point(system: &OwnedCF, control: &OwnedCF, role: &str) -> Option<CGPoint> {
    let frame = control.frame(|| true).ok()?;
    let center = CGPoint::new(
        frame.origin.x + frame.size.width * 0.5,
        frame.origin.y + frame.size.height * 0.5,
    );
    if hit_is_control(system, control, center) {
        return Some(center);
    }
    // Some web controls use the full label row as their AX frame even though
    // hit testing only identifies the checkbox or radio button near an edge.
    if matches!(role, "AXCheckBox" | "AXRadioButton") {
        let inset = (frame.size.width / 4.).min(8.);
        let left = CGPoint::new(frame.origin.x + inset, center.y);
        let right = CGPoint::new(frame.origin.x + frame.size.width - inset, center.y);
        return [left, right]
            .into_iter()
            .find(|point| hit_is_control(system, control, *point));
    }
    None
}

fn matches_label(text: &str, label: &str) -> bool {
    text.trim().to_lowercase() == label
}

fn is_named(element: &OwnedCF, label: &str) -> bool {
    if [c"AXTitle", c"AXDescription"]
        .into_iter()
        .any(|key: &CStr| {
            element
                .string(key)
                .ok()
                .flatten()
                .is_some_and(|name| matches_label(&name, label))
        })
    {
        return true;
    }
    let Some(title) = element.required_element(c"AXTitleUIElement").ok() else {
        return false;
    };
    title.string(c"AXRole").ok().flatten().as_deref() == Some("AXStaticText")
        && title
            .string(c"AXValue")
            .ok()
            .flatten()
            .is_some_and(|name| matches_label(&name, label))
}

fn enabled(element: &OwnedCF) -> bool {
    element
        .attribute(c"AXEnabled")
        .ok()
        .flatten()
        .is_some_and(|value| unsafe {
            CFGetTypeID(value.0) == CFBooleanGetTypeID() && CFBooleanGetValue(value.0) != 0
        })
}

fn element_at(system: &OwnedCF, point: CGPoint) -> Option<OwnedCF> {
    let mut raw = std::ptr::null();
    let status = unsafe {
        AXUIElementCopyElementAtPosition(system.0, point.x as f32, point.y as f32, &mut raw)
    };
    if raw.is_null() {
        return None;
    }
    let owned = OwnedCF(raw);
    if status != 0 {
        return None;
    }
    owned.element().ok()
}

fn hit_is_control(system: &OwnedCF, control: &OwnedCF, point: CGPoint) -> bool {
    let Some(mut hit) = element_at(system, point) else {
        return false;
    };
    for _ in 0..8 {
        if hit == *control {
            return true;
        }
        let Ok(parent) = hit.required_element(c"AXParent") else {
            return false;
        };
        hit = parent;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_click_requires_the_same_foreground_and_popup_at_the_effect_edge() {
        let menu = MenuClick {
            window_id: 12,
            label: "high".into(),
            popup: Arc::default(),
        };
        assert!(!menu.matches_window(13, 7, Some((7, 19))));
        assert!(!menu.matches_window(12, 7, Some((8, 19))));
        assert!(menu.matches_window(12, 7, Some((7, 19))));
        assert!(menu.matches_window(12, 7, Some((7, 19))));
        assert!(!menu.matches_window(12, 7, Some((7, 20))));
        assert!(!menu.matches_window(12, 7, None));
    }

    #[test]
    fn row_target_does_not_fall_through_to_a_nearby_control() {
        let controls = || vec![(Some(1), "first"), (Some(2), "second")];
        assert_eq!(choose_control(controls(), vec![2], true), Some("second"));
        assert_eq!(choose_control(controls(), vec![], true), None);
        assert_eq!(choose_control(controls(), vec![2, 2], true), None);
        assert_eq!(choose_control(controls(), vec![3], true), None);
        assert_eq!(
            choose_control(vec![(Some(2), "first"), (Some(2), "second")], vec![2], true),
            None
        );
    }
}
