//! Quartz places screens in points. The model, frame and HUD use backing pixels.
use super::objc::{Pool, class, msg};
use super::*;
use core_graphics::image::CGImage;
use core_graphics::{
    base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast},
    color_space::CGColorSpace,
    context::CGContext,
    display::{CFArray, CGDisplay, CGSize},
    window,
};
use foreign_types::ForeignType;
use std::ffi::{CStr, c_char, c_void};
use std::ptr::NonNull;
use std::sync::{
    Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(crate) struct Screen {
    pub(crate) points: CGRect,
    pub(crate) pixels: Rect,
    pub(crate) scale: f64,
    pub(crate) id: u32,
    primary: bool,
}

impl Screen {
    pub(crate) fn info(&self) -> MonitorInfo {
        MonitorInfo {
            id: self.id.to_string(),
            bounds: self.pixels,
            primary: self.primary,
            scale_factor: self.scale,
            work_area: None,
        }
    }

    pub(crate) fn to_point(self, x: i32, y: i32) -> CGPoint {
        CGPoint::new(
            self.points.origin.x + f64::from(x - self.pixels.x) / self.scale,
            self.points.origin.y + f64::from(y - self.pixels.y) / self.scale,
        )
    }

    pub(super) fn to_pixels(self, p: CGPoint) -> (i32, i32) {
        (
            self.pixels.x + ((p.x - self.points.origin.x) * self.scale).floor() as i32,
            self.pixels.y + ((p.y - self.points.origin.y) * self.scale).floor() as i32,
        )
    }
}

// Preserve adjacent display edges. Multiplying a global origin by the local
// scale would overlap a 1x screen immediately to the right of a Retina screen.
fn layout(screens: &mut [Screen], horizontal: bool) {
    let axis = |s: &Screen| {
        let r = s.points;
        if horizontal {
            (r.origin.x, r.size.width)
        } else {
            (r.origin.y, r.size.height)
        }
    };
    screens.sort_by(|a, b| axis(a).0.total_cmp(&axis(b).0));
    let mut offsets = Vec::new();
    let mut origin = 0;
    for s in &mut *screens {
        let (start, size) = axis(s);
        let shift = offsets
            .iter()
            .filter_map(|&(end, offset)| (end <= start).then_some(offset))
            .fold(0., f64::max);
        let pixel = (start + shift).round() as i32;
        if s.primary {
            origin = pixel;
        }
        if horizontal {
            s.pixels.x = pixel;
        } else {
            s.pixels.y = pixel;
        }
        offsets.push((start + size, shift + size * (s.scale - 1.)));
    }
    for s in screens {
        if horizontal {
            s.pixels.x -= origin;
        } else {
            s.pixels.y -= origin;
        }
    }
}

pub(crate) fn screens() -> Result<Vec<Screen>, DesktopError> {
    let mut screens = Vec::new();
    for id in CGDisplay::active_displays()
        .map_err(|e| DesktopError::Unavailable(format!("CGGetActiveDisplayList ({e})")))?
    {
        let d = CGDisplay::new(id);
        if d.mirrors_display() != 0 {
            continue;
        }
        let points = d.bounds();
        let mode = d
            .display_mode()
            .ok_or_else(|| DesktopError::Unavailable(format!("CGDisplayCopyDisplayMode ({id})")))?;
        let scale = mode.pixel_width() as f64 / mode.width() as f64;
        screens.push(Screen {
            id,
            primary: d.is_main(),
            points,
            scale,
            pixels: Rect {
                x: 0,
                y: 0,
                width: (points.size.width * scale).round() as u32,
                height: (points.size.height * scale).round() as u32,
            },
        });
    }
    if screens.is_empty() {
        return Err(DesktopError::Unavailable(
            "CGGetActiveDisplayList (empty)".into(),
        ));
    }
    layout(&mut screens, true);
    layout(&mut screens, false);
    screens.sort_by_key(|s| (!s.primary, s.id));
    Ok(screens)
}

#[repr(C)]
struct Screenshot {
    display: u32,
    width: u32,
    height: u32,
    image: Option<NonNull<core_graphics::sys::CGImage>>,
}

impl Screenshot {
    fn new(screen: &Screen) -> Self {
        Self {
            display: screen.id,
            width: screen.pixels.width,
            height: screen.pixels.height,
            image: None,
        }
    }

    fn take_image(&mut self) -> Option<CGImage> {
        // A successful bridge call transfers one retained reference.
        self.image
            .take()
            .map(|image| unsafe { CGImage::from_ptr(image.as_ptr()) })
    }
}

impl Drop for Screenshot {
    fn drop(&mut self) {
        drop(self.take_image());
    }
}

unsafe extern "C" {
    fn dd_observation_create() -> *mut c_void;
    fn dd_observation_release(owner: *mut c_void);
    fn dd_observation_retire(owner: *mut c_void);
    fn dd_observation_idle(owner: *mut c_void) -> bool;
    fn dd_observation_read(
        owner: *mut c_void,
        key: FilterCacheState,
        width: u32,
        height: u32,
        idle_secs: u64,
        rgba: *mut u8,
    ) -> i64;
    fn dd_has_screenshots() -> bool;
    fn dd_screenshots_idle() -> bool;
    fn dd_screenshots(
        screens: *mut Screenshot,
        count: usize,
        ids: *const u32,
        excluded_count: usize,
        generation: u64,
        failed_display: *mut u32,
    ) -> i64;
}

pub(super) fn captures_idle() -> bool {
    unsafe { dd_screenshots_idle() }
}

use super::filter::{FilterCacheState, active_ids};

#[unsafe(no_mangle)]
extern "C" fn dd_observation_fits(width: u32, height: u32, stride: usize) -> bool {
    filter::stream_fits(width, height, stride)
}

#[unsafe(no_mangle)]
extern "C" fn dd_observation_current(key: FilterCacheState) -> bool {
    HUD.lock()
        .is_ok_and(|hud| hud.snapshot() == Some((key.ids, key.generation)))
}

// The bridge serializes all state on its own queue. Rust owns one retained
// reference, and native callbacks keep their own references through shutdown.
struct NativeStream(NonNull<c_void>);
unsafe impl Send for NativeStream {}
unsafe impl Sync for NativeStream {}

impl Drop for NativeStream {
    fn drop(&mut self) {
        unsafe { dd_observation_release(self.0.as_ptr()) }
    }
}

// The HUD is process-wide. Invalidate even a warm producer between reads.
static STREAMS: Mutex<Vec<Weak<NativeStream>>> = Mutex::new(Vec::new());

pub(super) fn retire_streams() {
    STREAMS.lock().unwrap().retain(|weak| {
        let Some(owner) = weak.upgrade() else {
            return false;
        };
        unsafe { dd_observation_retire(owner.0.as_ptr()) };
        true
    });
}

#[derive(Default)]
pub(super) struct ObservationStream {
    idle_secs: AtomicU64,
    owner: OnceLock<Option<Arc<NativeStream>>>,
}

impl ObservationStream {
    pub(super) fn configure(&self, idle: std::time::Duration) {
        let seconds = idle.as_secs();
        if seconds != 0 {
            self.owner.get_or_init(|| {
                let owner = Arc::new(NativeStream(NonNull::new(unsafe {
                    dd_observation_create()
                })?));
                let mut streams = STREAMS.lock().unwrap();
                streams.retain(|s| s.strong_count() != 0);
                streams.push(Arc::downgrade(&owner));
                Some(owner)
            });
        }
        let previous = self.idle_secs.swap(seconds, Ordering::AcqRel);
        if previous != 0 && previous != seconds {
            self.retire();
        }
    }

    pub(super) fn retire(&self) {
        if let Some(Some(owner)) = self.owner.get() {
            unsafe { dd_observation_retire(owner.0.as_ptr()) }
        }
    }

    pub(super) fn idle(&self) -> bool {
        self.owner
            .get()
            .and_then(Option::as_ref)
            .is_none_or(|owner| unsafe { dd_observation_idle(owner.0.as_ptr()) })
    }

    fn read(
        &self,
        tile: Option<Screen>,
        ids: [u32; 3],
        generation: u64,
    ) -> Result<Option<RgbaImage>, DesktopError> {
        let Some(Some(owner)) = self.owner.get() else {
            return Ok(None);
        };
        // Serialize resident destinations across clones and retiring owners.
        // Hand-off never takes this lock. No pixels are cached between reads.
        static READER: Mutex<()> = Mutex::new(());
        let _reader = READER.lock().unwrap();
        let seconds = self.idle_secs.load(Ordering::Acquire);
        let (display, width, height) =
            tile.map_or((0, 0, 0), |s| (s.id, s.pixels.width, s.pixels.height));
        let key = FilterCacheState {
            display,
            ids,
            generation,
        };
        let mut frame = (seconds != 0 && filter::stream_fits(width, height, width as usize * 4))
            .then(|| RgbaImage::new(width, height));
        // Composites and over-budget sizes use Part A only after draining any
        // previous producer and checking the sticky user-stop decision.
        let status = unsafe {
            dd_observation_read(
                owner.0.as_ptr(),
                key,
                width,
                height,
                seconds,
                frame
                    .as_mut()
                    .map_or(std::ptr::null_mut(), |f| f.as_mut_ptr()),
            )
        };
        match status {
            0 => Ok(frame),
            i64::MIN => Err(DesktopError::Unavailable(
                "ScreenCaptureKit observation stopped by the user".into(),
            )),
            code => Err(DesktopError::Backend(format!(
                "ScreenCaptureKit stream (error {code})"
            ))),
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn dd_filter_covers(old: FilterCacheState, next: FilterCacheState) -> bool {
    old.covers(next)
}

#[unsafe(no_mangle)]
extern "C" fn dd_hud_window_retired(generation: u64, id: u32) -> bool {
    HUD.lock()
        .is_ok_and(|hud| hud.window_retired(generation, id))
}

#[unsafe(no_mangle)]
extern "C" fn dd_hud_filter_current(key: FilterCacheState) -> bool {
    HUD.lock()
        .is_ok_and(|hud| hud.post_capture_covered((key.ids, key.generation)))
}

fn screenshots(
    screens: &mut [Screenshot],
    ids: [u32; 3],
    generation: u64,
) -> Result<(), DesktopError> {
    let (ids, count) = active_ids(ids);
    let mut failed_display = 0;
    // The bridge copies its inputs and transfers images only when the batch succeeds.
    let status = unsafe {
        dd_screenshots(
            screens.as_mut_ptr(),
            screens.len(),
            ids.as_ptr(),
            count,
            generation,
            &mut failed_display,
        )
    };
    let message = match (status, failed_display) {
        (i64::MIN, _) => "ScreenCaptureKit: incomplete HUD window exclusion".into(),
        (0, 0) => return Ok(()),
        (status, 0) => format!("ScreenCaptureKit capture (error {status})"),
        (status, display) => format!("ScreenCaptureKit display {display} (error {status})"),
    };
    Err(DesktopError::Backend(message))
}

pub(crate) fn capture_capabilities() -> (bool, bool) {
    if !ScreenCaptureAccess.preflight() {
        return (false, false);
    }
    // Do not synchronously capture on the AppKit thread during HUD setup.
    if unsafe { dd_has_screenshots() } {
        return (true, true);
    }
    let sample = CGRect::new(&CGPoint::default(), &CGSize::new(1., 1.));
    let direct = CGDisplay::main().image_for_rect(sample).is_some();
    let filtered = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
        .and_then(|ids| {
            window::create_image_from_array(
                sample,
                ids.into_untyped(),
                window::kCGWindowImageBestResolution,
            )
        })
        .is_some();
    (direct, filtered)
}

pub(super) fn capture_scaled(
    screens: &[Screen],
    bounds: Rect,
    output: (u32, u32),
    stream: &ObservationStream,
) -> Result<RgbaImage, DesktopError> {
    let check_access = || require_permission(ScreenCaptureAccess.preflight(), "Screen Recording");
    check_access()?;
    let before =
        HUD.lock().unwrap().snapshot().ok_or_else(|| {
            DesktopError::Backend("HUD window IDs unavailable for capture".into())
        })?;
    let (excluded, generation) = before;
    let frame = capture_displays(screens, bounds, output, excluded, generation, stream).or_else(
        |error| {
            // Access can be revoked while the native batch is in flight.
            check_access()?;
            Err(error)
        },
    )?;
    if !HUD.lock().unwrap().post_capture_covered(before) {
        return Err(DesktopError::Backend(
            "HUD windows changed during capture".into(),
        ));
    }
    if frame.dimensions() == output {
        return Ok(frame);
    }
    // Quartz and composite desktops retain their native seams until composed.
    Ok(image::imageops::resize(
        &frame,
        output.0,
        output.1,
        image::imageops::FilterType::Triangle,
    ))
}

fn capture_displays(
    screens: &[Screen],
    bounds: Rect,
    output: (u32, u32),
    excluded: [u32; 3],
    generation: u64,
    stream: &ObservationStream,
) -> Result<RgbaImage, DesktopError> {
    let selected = screens
        .iter()
        .filter(|s| bounds.contains(s.pixels.x, s.pixels.y));
    let single = single_display(selected.clone(), bounds, output);
    if let Some(frame) = stream.read(single, excluded, generation)? {
        return Ok(frame);
    }
    if unsafe { dd_has_screenshots() } {
        // Only the bridge and bitmap context see the smaller tile. The driver
        // keeps the sampled displays, physical bounds and pointer coordinates.
        if output != (bounds.width, bounds.height)
            && let Some(tile) = single
        {
            let mut request = [Screenshot::new(&tile)];
            screenshots(&mut request, excluded, generation)?;
            return compose_screenshots(tile.pixels, std::iter::once(&tile), &mut request);
        }
        let mut targets = selected.clone().map(Screenshot::new);
        let mut first = targets.next();
        let mut batch;
        let requests = if let Some(second) = targets.next() {
            batch = Vec::with_capacity(screens.len());
            batch.extend(first);
            batch.push(second);
            batch.extend(targets);
            batch.as_mut_slice()
        } else {
            first.as_mut_slice()
        };
        screenshots(requests, excluded, generation)?;
        return compose_screenshots(bounds, selected, requests);
    }

    let windows = if excluded != [0; 3] {
        // Window IDs are stored as pointer-sized values, not CFNumbers.
        let mut ids = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
            .ok_or_else(|| DesktopError::Backend("CGWindowListCreate".into()))?
            .get_all_values();
        ids.retain(|id| !excluded.contains(&(*id as usize as u32)));
        Some(CFArray::from_copyable(&ids))
    } else {
        None
    };
    compose(
        bounds,
        selected.map(|s| {
            let image = if let Some(windows) = &windows {
                window::create_image_from_array(
                    s.points,
                    windows.to_untyped(),
                    window::kCGWindowImageBestResolution,
                )
            } else {
                CGDisplay::new(s.id).image()
            }
            .ok_or_else(|| DesktopError::Backend(format!("Quartz display capture ({})", s.id)))?;
            Ok((s.pixels, image))
        }),
    )
}

fn single_display<'a>(
    mut selected: impl Iterator<Item = &'a Screen>,
    bounds: Rect,
    (width, height): (u32, u32),
) -> Option<Screen> {
    let screen = *selected.next()?;
    (screen.pixels == bounds
        && selected.next().is_none()
        && width > 0
        && height > 0
        && width <= bounds.width
        && height <= bounds.height)
        .then_some(Screen {
            pixels: Rect {
                width,
                height,
                ..bounds
            },
            ..screen
        })
}

fn compose_screenshots<'a>(
    bounds: Rect,
    screens: impl Iterator<Item = &'a Screen>,
    requests: &mut [Screenshot],
) -> Result<RgbaImage, DesktopError> {
    compose(
        bounds,
        screens.zip(requests).map(|(screen, request)| {
            let image = request.take_image().ok_or_else(|| {
                DesktopError::Backend(format!("Missing ScreenCaptureKit display {}", screen.id))
            })?;
            if image.width() != screen.pixels.width as usize
                || image.height() != screen.pixels.height as usize
            {
                return Err(DesktopError::Backend(format!(
                    "ScreenCaptureKit display {} changed size during capture",
                    screen.id
                )));
            }
            Ok((screen.pixels, image))
        }),
    )
}

fn compose(
    bounds: Rect,
    images: impl IntoIterator<Item = Result<(Rect, CGImage), DesktopError>>,
) -> Result<RgbaImage, DesktopError> {
    let mut frame = RgbaImage::new(bounds.width, bounds.height);
    // The context borrows the frame allocation, and is dropped before the frame is returned.
    let context = CGContext::create_bitmap_context(
        Some(frame.as_mut_ptr().cast()),
        bounds.width as usize,
        bounds.height as usize,
        8,
        bounds.width as usize * 4,
        &CGColorSpace::create_device_rgb(),
        kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
    );
    for image in images {
        let (b, image) = image?;
        let offset = CGPoint::new(
            f64::from(b.x - bounds.x),
            f64::from(bounds.height) - f64::from(b.y - bounds.y) - f64::from(b.height),
        );
        context.draw_image(
            CGRect::new(&offset, &CGSize::new(b.width.into(), b.height.into())),
            &image,
        );
    }
    drop(context);
    Ok(frame)
}

unsafe extern "C" {
    fn CGRectMakeWithDictionaryRepresentation(value: CFRef, rect: *mut CGRect) -> bool;
    fn CGWindowLevelForKey(key: i32) -> i32;
}

// NSRunningApplication and its NSString are autoreleased. Copy the identifier
// while the calling thread's pool is still alive. Never substitute an owner name.
pub(super) fn bundle_id(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    unsafe {
        let app = msg!(class(c"NSRunningApplication"), c"runningApplicationWithProcessIdentifier:", objc::Id, i32 => pid);
        if app.is_null() || msg!(app, c"processIdentifier", i32) != pid {
            return None;
        }
        let bundle = msg!(app, c"bundleIdentifier", objc::Id);
        let text = msg!(bundle, c"UTF8String", *const c_char);
        if text.is_null() {
            return None;
        }
        let id = CStr::from_ptr(text).to_str().ok()?;
        (!id.trim().is_empty()).then(|| id.to_owned())
    }
}

fn window_rect(dict: CFRef) -> Option<CGRect> {
    unsafe {
        let value = CFDictionaryGetValue(dict, window::kCGWindowBounds.cast());
        let mut rect = CGRect::default();
        (!value.is_null()
            && CGRectMakeWithDictionaryRepresentation(value, &mut rect)
            && rect.origin.x.is_finite()
            && rect.origin.y.is_finite()
            && rect.size.width.is_finite()
            && rect.size.height.is_finite()
            && !rect.is_empty())
        .then_some(rect)
    }
}

/// `window_rect` also rejects zero-area bounds. Distinguish that case
/// (a surface that cannot be a hit target) from bounds that are
/// missing or undecodable, which must fail the whole scan closed.
fn window_rect_is_genuinely_empty(dict: CFRef) -> bool {
    unsafe {
        let value = CFDictionaryGetValue(dict, window::kCGWindowBounds.cast());
        if value.is_null() {
            return false;
        }
        let mut rect = CGRect::default();
        CGRectMakeWithDictionaryRepresentation(value, &mut rect)
            && rect.origin.x.is_finite()
            && rect.origin.y.is_finite()
            && rect.size.width.is_finite()
            && rect.size.height.is_finite()
            && (rect.size.width <= 0.0 || rect.size.height <= 0.0)
    }
}

fn window_alpha(dict: CFRef) -> f64 {
    unsafe {
        let alpha = CFDictionaryGetValue(dict, window::kCGWindowAlpha.cast());
        if alpha.is_null() {
            1.0
        } else {
            msg!(alpha, c"doubleValue", f64)
        }
    }
}

pub(super) fn pixel_bounds(screens: &[Screen], rect: CGRect) -> Option<Rect> {
    let (x, y) = (rect.origin.x, rect.origin.y);
    let (right, bottom) = (x + rect.size.width, y + rect.size.height);
    if !(x < right && y < bottom) {
        return None;
    }
    let (mut left_px, mut top_px) = (i32::MAX, i32::MAX);
    let (mut right_px, mut bottom_px) = (i32::MIN, i32::MIN);
    let mut covered = 0.;
    for screen in screens {
        let p = screen.points;
        let (x0, y0) = (x.max(p.origin.x), y.max(p.origin.y));
        let x1 = right.min(p.origin.x + p.size.width);
        let y1 = bottom.min(p.origin.y + p.size.height);
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        // Round the two local edges outwards so a fractional edge cannot
        // drop the last pixel on either side of a display boundary.
        let project = |a: f64, b: f64, origin: f64, base: i32, extent: u32| {
            let start = ((a - origin) * screen.scale).floor();
            let end = ((b - origin) * screen.scale).ceil();
            if !(0. <= start && start < end && end <= f64::from(extent)) {
                return None;
            }
            Some((
                base.checked_add_unsigned(start as u32)?,
                base.checked_add_unsigned(end as u32)?,
            ))
        };
        let b = screen.pixels;
        let (l, r) = project(x0, x1, p.origin.x, b.x, b.width)?;
        let (t, bottom) = project(y0, y1, p.origin.y, b.y, b.height)?;
        left_px = left_px.min(l);
        top_px = top_px.min(t);
        right_px = right_px.max(r);
        bottom_px = bottom_px.max(bottom);
        covered += (x1 - x0) * (y1 - y0);
    }
    // Never publish a clipped fragment as the whole window. Review falls
    // back to the capture when points are missing or multiply covered.
    if covered != (right - x) * (bottom - y) || covered == 0. {
        return None;
    }
    Some(Rect {
        x: left_px,
        y: top_px,
        width: right_px.abs_diff(left_px),
        height: bottom_px.abs_diff(top_px),
    })
}

fn window_coverage(
    apps: &[String],
    intersects: Option<bool>,
    identify: impl FnOnce() -> Option<String>,
) -> AppCoverage {
    if apps.is_empty() || intersects == Some(false) {
        return AppCoverage::Covered;
    }
    if intersects.is_none() {
        return AppCoverage::Uncertain;
    }
    match identify() {
        Some(id) if !id.trim().is_empty() => {
            if semantic::app_excluded(apps, || Some(id)) {
                AppCoverage::Excluded
            } else {
                AppCoverage::Covered
            }
        }
        _ => AppCoverage::Uncertain,
    }
}

pub(super) fn app_coverage(source: Rect, apps: &[String]) -> AppCoverage {
    if apps.is_empty() {
        return AppCoverage::Covered;
    }
    let _pool = Pool::new();
    let Ok(displays) = screens() else {
        return AppCoverage::Uncertain;
    };
    let virtual_bounds = CoordinateMapper::new(displays.iter().map(Screen::info).collect())
        .and_then(|m| m.bounds(None));
    if !(displays.iter().any(|s| s.pixels == source) || virtual_bounds.ok() == Some(source)) {
        return AppCoverage::Uncertain;
    }
    // Include untitled, floating and desktop windows. Test the whole display
    // in Quartz points, matching capture_displays' backing-pixel selection.
    let Some(list) = window::copy_window_info(window::kCGWindowListOptionOnScreenOnly, 0) else {
        return AppCoverage::Uncertain;
    };
    list_coverage(source, apps, &displays, &list)
}

fn list_coverage(
    source: Rect,
    apps: &[String],
    displays: &[Screen],
    list: &CFArray,
) -> AppCoverage {
    if list.is_empty() || !ScreenCaptureAccess.preflight() {
        return AppCoverage::Uncertain;
    }
    let mut coverage = AppCoverage::Covered;
    for dict in list {
        let intersects = window_rect(*dict).map(|rect| {
            displays
                .iter()
                .any(|s| source.contains(s.pixels.x, s.pixels.y) && s.points.is_intersects(&rect))
        });
        match window_coverage(apps, intersects, || unsafe {
            let owner = CFDictionaryGetValue(*dict, window::kCGWindowOwnerPID.cast());
            bundle_id(msg!(owner, c"intValue", i32))
        }) {
            AppCoverage::Excluded => return AppCoverage::Excluded,
            AppCoverage::Uncertain => coverage = AppCoverage::Uncertain,
            AppCoverage::Covered => {}
        }
    }
    coverage
}

// Ordinary capture samples Quartz ordering only. NSWorkspace may be stale on a
// capture worker, and AXFocusedApplication can hang even with a messaging timeout.
// AX focus confirmation for preflight uses a dedicated, deadline-bound probe.
// Recording separately polls Secure Event Input and AXSecureTextField in
// protected::is_protected_input_active.
pub(super) fn active_window(
    screens: &[Screen],
    apps: &[String],
) -> Option<(WindowInfo, WindowIdentity)> {
    front_window(screens, apps, None, true)
}

fn auxiliary_layer_zero(width: f64, height: f64) -> bool {
    width <= 0.0 || height <= 0.0
}

fn ax_focused_pid() -> Option<i32> {
    static SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    ax_focus_probe(&SLOT, || {
        let system = OwnedCF::system().ok()?;
        let (status, value) = system.copy_attribute(c"AXFocusedApplication").ok()?;
        let app = protected::ax_focused_application(status, value)
            .ok()?
            .element()
            .ok()?;
        app.pid().ok()
    })
}

/// A timed-out native query keeps the slot until it returns. A hung AX
/// server cannot strand preflight or accumulate more focus probes.
fn ax_focus_probe(
    slot: &'static tokio::sync::Mutex<()>,
    query: impl FnOnce() -> Option<i32> + Send + 'static,
) -> Option<i32> {
    let deadline = Instant::now() + crate::subprocess::STATELESS_TIMEOUT;
    let guard = slot.try_lock().ok()?;
    let (done, result) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("AX frontmost probe".into())
        .spawn(move || {
            let pid = query();
            drop(guard);
            let _ = done.send(pid);
        })
        .ok()?;
    let pid = result
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()??;
    (Instant::now() < deadline).then_some(pid)
}

// Quartz returns front-to-back dictionaries. Focus and the first window
// covering an anchor can belong to different applications.
pub(super) fn front_window(
    screens: &[Screen],
    apps: &[String],
    anchor: Option<CGPoint>,
    capture: bool,
) -> Option<(WindowInfo, WindowIdentity)> {
    let _pool = Pool::new();
    // An independent hit probe has no preflight list to borrow. Check the
    // entire hit display before applying any cursor or HUD exception.
    let list = if let Some(point) = anchor
        && !apps.is_empty()
    {
        let display = screens.iter().find(|s| s.points.contains(&point))?;
        let list = window::copy_window_info(window::kCGWindowListOptionOnScreenOnly, 0)?;
        if list_coverage(display.pixels, apps, screens, &list) != AppCoverage::Covered {
            return None;
        }
        list
    } else {
        window::copy_window_info(
            window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
            0,
        )?
    };
    window_in_list(&list, screens, apps, anchor, capture)
}

fn window_in_list(
    list: &CFArray,
    screens: &[Screen],
    apps: &[String],
    anchor: Option<CGPoint>,
    capture: bool,
) -> Option<(WindowInfo, WindowIdentity)> {
    let mut ax_confirmation = None;
    for dict in list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            let string = |key| {
                let s = value(key);
                if s.is_null() || CFGetTypeID(s) != CFStringGetTypeID() {
                    return None;
                }
                let text = msg!(s, c"UTF8String", *const c_char);
                if text.is_null() {
                    return None;
                }
                let text = CStr::from_ptr(text).to_str().ok()?;
                // Embedded NULs must not turn a prefix into an exact match.
                (text.len() == msg!(s, c"lengthOfBytesUsingEncoding:", usize, usize => 4))
                    .then_some(text)
            };
            let layer = value(window::kCGWindowLayer.cast());
            if layer.is_null() {
                return None;
            }
            let layer = msg!(layer, c"intValue", i32);
            if layer != 0 {
                if let Some(p) = anchor
                    && let Some(rect) = window_rect(*dict)
                    && rect.contains(&p)
                {
                    // A fully transparent display-only surface (for
                    // example the Accessibility hover-text window)
                    // cannot occlude the press. Translucent surfaces
                    // still can and are never skipped here.
                    if filter::is_fully_transparent(window_alpha(*dict)) {
                        continue;
                    }
                    let owner_name = string(window::kCGWindowOwnerName.cast());
                    let window_name = string(window::kCGWindowName.cast());
                    let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
                    let dock_level = CGWindowLevelForKey(7); // kCGDockWindowLevelKey
                    if filter::is_dock_backdrop(
                        layer,
                        dock_level,
                        layer == dock_level && bundle_id(pid).as_deref() == Some("com.apple.dock"),
                        screens.iter().any(|s| {
                            (s.points.origin.x - rect.origin.x).abs() < 1.0
                                && (s.points.origin.y - rect.origin.y).abs() < 1.0
                                && (s.points.size.width - rect.size.width).abs() < 1.0
                                && (s.points.size.height - rect.size.height).abs() < 1.0
                        }),
                    ) {
                        continue;
                    }
                    if filter::is_cursor(
                        layer,
                        CGWindowLevelForKey(19), // kCGCursorWindowLevelKey
                        owner_name,
                        window_name,
                    ) {
                        continue;
                    }
                    // Only the canvas is permanently mouse-transparent. A
                    // visible Pill or panel can still intercept the press.
                    let id = msg!(
                        value(window::kCGWindowNumber.cast()),
                        c"unsignedIntValue",
                        u32
                    );
                    if !filter::is_canvas(id, pid, HUD.lock().ok()?.snapshot()?.0[0]) {
                        return None;
                    }
                }
                continue;
            }
            let pid = msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32);
            let id = msg!(
                value(window::kCGWindowNumber.cast()),
                c"unsignedIntValue",
                u32
            );
            if pid <= 0 || id == 0 {
                return None;
            }
            // Only a genuinely empty surface cannot be the hit target.
            // A translucent but sized window still receives the press,
            // so opacity never skips a layer-zero candidate; bounds
            // that are missing or undecodable fail the scan closed.
            let Some(rect) = window_rect(*dict) else {
                if window_rect_is_genuinely_empty(*dict) {
                    continue;
                }
                tracing::warn!(
                    kind = "window_rect_unavailable",
                    layer,
                    pid,
                    id,
                    owner = ?string(window::kCGWindowOwnerName.cast()),
                    title = ?string(window::kCGWindowName.cast()),
                    "front_window_unavailable"
                );
                return None;
            };
            if auxiliary_layer_zero(rect.size.width, rect.size.height) {
                continue;
            }
            if anchor.is_some_and(|p| !rect.contains(&p)) {
                continue;
            }
            if !capture && anchor.is_none() {
                let workspace = msg!(class(c"NSWorkspace"), c"sharedWorkspace", objc::Id);
                let front = msg!(workspace, c"frontmostApplication", objc::Id);
                let ns_pid = msg!(front, c"processIdentifier", i32);
                if ns_pid != pid {
                    // NSWorkspace can report a stale frontmost app on a worker
                    // without a running AppKit event loop. Confirm through
                    // the single-slot AX probe before refusing; a busy,
                    // timed-out, or mismatched probe never accepts. One
                    // cached sample serves the whole scan.
                    let ax_pid = *ax_confirmation.get_or_insert_with(ax_focused_pid);
                    if ax_pid != Some(pid) {
                        tracing::warn!(
                            kind = "frontmost_mismatch",
                            window_pid = pid,
                            nsworkspace_pid = ns_pid,
                            ?ax_pid,
                            "front_window_unavailable"
                        );
                        return None;
                    }
                    tracing::warn!(
                        kind = "nsworkspace_stale",
                        window_pid = pid,
                        nsworkspace_pid = ns_pid,
                        "front_window_ax_confirmed"
                    );
                }
            }
            let identity = window_identity(pid, id);
            if semantic::app_excluded(apps, || identity.app.as_deref()) {
                return None;
            }
            let title = string(window::kCGWindowName.cast()).unwrap_or_default();
            let info = WindowInfo {
                editable: None,
                id: identity.id.clone(),
                title: if capture {
                    title.to_owned()
                } else {
                    String::new()
                },
                app: identity.app.clone(),
                bounds: pixel_bounds(screens, rect),
            };
            // The first eligible layer-zero window wins, titled or not:
            // an untitled modal or dialog still receives the press.
            return Some((info, identity));
        }
    }
    None
}

pub(super) fn preflight(driver: &MacDesktop, target: &TargetBinding) -> CheckResult {
    let Ok(displays) = screens() else {
        return CheckResult::Unavailable;
    };
    let Some(pin) = driver
        .core
        .metadata()
        .into_iter()
        .find(|m| m.observation_id == target.observation.observation_id.get())
    else {
        return CheckResult::Unavailable;
    };
    if !displays.iter().map(Screen::info).eq(pin.monitors) {
        return CheckResult::Changed;
    }
    let point = match target.anchor {
        Some((x, y)) => {
            let Some(display) = displays.iter().find(|s| s.pixels.contains(x, y)) else {
                return CheckResult::Changed;
            };
            Some(display.to_point(x, y))
        }
        None => None,
    };
    let _pool = Pool::new();
    let apps = driver.exclusions();
    let Some(list) = window::copy_window_info(window::kCGWindowListOptionOnScreenOnly, 0) else {
        return CheckResult::Unavailable;
    };
    // One ordering for all three passes. No hit-test exemptions or desktop
    // filtering may narrow the source used to prove exclusion.
    if !apps.is_empty() {
        match list_coverage(pin.bounds, apps, &displays, &list) {
            AppCoverage::Uncertain => return CheckResult::Unavailable,
            AppCoverage::Excluded => return CheckResult::Changed,
            AppCoverage::Covered => {}
        }
    }
    let Some((window, identity)) = window_in_list(&list, &displays, apps, None, false) else {
        return CheckResult::Unavailable;
    };
    let binding = driver.binding();
    let live = SurfaceEvidence {
        binding: binding.reference,
        topology_revision: target.evidence.topology_revision,
        layout_revision: target.evidence.layout_revision,
        source_revision: driver.source_revision(pin.observation_id),
        foreground: Some(identity),
        geometry: window.bounds.map(|outer_bounds| WindowGeometry {
            outer_bounds,
            visible_frame_bounds: None,
        }),
        hit: point.and_then(|point| {
            window_in_list(&list, &displays, apps, Some(point), false).map(|(_, hit)| hit)
        }),
    };
    let sampled = target.anchor.map(|anchor| viewport::ResolvedPoint {
        anchor,
        region: None,
    });
    target.check(binding.kind, None, &live, sampled.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(screens: &[Screen], bounds: Rect) -> Result<RgbaImage, DesktopError> {
        capture_scaled(
            screens,
            bounds,
            (bounds.width, bounds.height),
            &ObservationStream::default(),
        )
    }

    #[test]
    fn auxiliary_layer_zero_surfaces_are_skipped() {
        // A web view's drag-preview window starts with empty bounds
        // ahead of the real window in Quartz order. Once sized, a
        // translucent surface is a real hit candidate again: opacity
        // alone never skips it.
        assert!(auxiliary_layer_zero(0.0, 0.0));
        assert!(!auxiliary_layer_zero(280.0, 168.0));
        assert!(!auxiliary_layer_zero(1440.0, 900.0));
    }

    #[test]
    fn ax_focus_probe_times_out_and_retains_its_slot() {
        static SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let (release, wait) = std::sync::mpsc::channel();
        let result = ax_focus_probe(&SLOT, move || {
            let _ = wait.recv_timeout(std::time::Duration::from_secs(2));
            Some(123)
        });
        assert_eq!(result, None);
        assert_eq!(ax_focus_probe(&SLOT, || Some(456)), None);
        let _ = release.send(());
    }

    #[test]
    fn disabled_observation_has_no_native_owner() {
        let stream = ObservationStream::default();
        for _ in 0..2 {
            assert!(stream.owner.get().is_none());
            assert!(
                stream
                    .read(Some(fixture_screens()[0]), [0; 3], 0)
                    .unwrap()
                    .is_none()
            );
            stream.retire();
            assert!(stream.idle());
            stream.configure(std::time::Duration::ZERO);
        }
    }

    #[test]
    fn coverage_uses_native_ids_for_every_intersecting_window() {
        use AppCoverage::*;
        let apps = ["com.example.Private".to_string()];
        let no_probe = || panic!("unnecessary bundle ID lookup");
        assert_eq!(window_coverage(&[], None, no_probe), Covered);
        assert_eq!(window_coverage(&apps, Some(false), no_probe), Covered);
        assert_eq!(window_coverage(&apps, None, no_probe), Uncertain);
        for id in [None, Some(" "), Some("")] {
            assert_eq!(
                window_coverage(&apps, Some(true), || id.map(str::to_owned)),
                Uncertain
            );
        }
        for (id, expected) in [
            ("com.example.private", Excluded),
            ("com.example.Private2", Covered),
        ] {
            assert_eq!(
                window_coverage(&apps, Some(true), || Some(id.into())),
                expected
            );
        }
    }

    #[test]
    #[ignore = "requires Accessibility and open Finder and TextEdit windows, changes focus"]
    fn capture_worker_tracks_frontmost_application_changes() {
        let displays = screens().unwrap();
        let mut previous = None;
        let mut first = None;
        for name in ["Finder", "TextEdit", "Finder"] {
            assert!(
                std::process::Command::new("open")
                    .args(["-a", name])
                    .status()
                    .unwrap()
                    .success()
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let app = loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if let Some(app) = active_window(&displays, &[]).and_then(|(w, _)| w.app)
                    && previous.as_ref() != Some(&app)
                {
                    break app;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "stale focus after {name}"
                );
            };
            first.get_or_insert_with(|| app.clone());
            previous = Some(app);
        }
        assert_eq!(previous, first);
    }

    const FIXTURE_BOUNDS: Rect = Rect {
        x: -2,
        y: -1,
        width: 6,
        height: 4,
    };

    fn fixture_screens() -> [Screen; 2] {
        let left = Rect {
            width: 3,
            height: 2,
            ..FIXTURE_BOUNDS
        };
        let right = Rect {
            x: 0,
            y: 0,
            width: 3,
            height: 3,
        };
        [(1, left), (2, right)].map(|(id, pixels)| Screen {
            id,
            pixels,
            points: CGRect::default(),
            scale: 1.,
            primary: id == 1,
        })
    }

    #[repr(C)]
    #[derive(Default)]
    struct CaptureStats {
        lookups: u32,
        starts: u32,
        excluded: [u32; 2],
        completed: u32,
        late: u32,
        failure: u32,
        wait_timed_out: u32,
        cached_displays: u32,
        idle_before_late: u32,
        idle_after_late: u32,
        newer_status: i64,
        newest_status: i64,
    }

    #[repr(u32)]
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        Success,
        LateImage,
        LateSignal,
        DisplayError,
        HidePanel,
        MissingPanel,
        LateContent,
        Concurrent,
        HidePanelDuringLookup,
        RetiredPanel,
        UnrequestedDisplay,
        StaleCacheLookup,
        PartialLookupTimeout,
        WarmTimeout,
        WarmReverseTimeout,
        WarmDisplayTimeout,
        OlderTimeoutAfterReuse,
        OlderTimeoutAfterPartialReuse,
        RestoreAfterEviction,
        RestorePartialAfterEviction,
        SkipRestoreAfterHudChange,
        SkipRestoreAfterReplacement,
        SkipStalePublication,
        MissingDisplay,
        SkipRestoreAfterNewerFailure,
        AtDeadline,
        SingleDisplay,
        PartialSubmissionTimeout,
        LookupError,
        MissingContent,
        ImageWithError,
        ScaledDisplay,
    }

    #[link(name = "deskdive_capture_fixture", kind = "static")]
    unsafe extern "C" {
        fn dd_test_anchor_window(kind: u32) -> CFRef;
        fn dd_test_filter_orders_uses_by_batch() -> bool;
        fn dd_test_capture(
            screens: *mut Screenshot,
            images: *const *mut core_graphics::sys::CGImage,
            ids: *const u32,
            excluded_count: usize,
            scenario: Scenario,
            stats: *mut CaptureStats,
        ) -> i64;
    }

    #[test]
    fn only_cursor_passes_through_to_the_document_in_the_quartz_fixture() {
        let _pool = Pool::new();
        let document = OwnedCF(unsafe { dd_test_anchor_window(0) });
        for kind in 1..=5 {
            let overlay = OwnedCF(unsafe { dd_test_anchor_window(kind) });
            let list = CFArray::from_copyable(&[overlay.0, document.0]);
            let hit = window_in_list(&list, &[], &[], Some(CGPoint::new(5., 5.)), false);
            assert_eq!(
                hit.map(|(_, identity)| identity.id),
                (kind == 1).then(|| "100".to_owned()),
                "overlay {kind}"
            );
        }
    }

    fn fixture_capture(ids: [u32; 3], scenario: Scenario) -> (i64, CaptureStats, [Screenshot; 2]) {
        let tile = |screen: &Screen, red, blue| {
            let width = screen.pixels.width as usize;
            let height = screen.pixels.height as usize;
            let context = CGContext::create_bitmap_context(
                None,
                width,
                height,
                8,
                width * 4,
                &CGColorSpace::create_device_rgb(),
                kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
            );
            context.set_rgb_fill_color(red, 0., blue, 1.);
            context.fill_rect(CGRect::new(
                &CGPoint::default(),
                &CGSize::new(width as f64, height as f64),
            ));
            context.create_image().unwrap()
        };
        let mut displays = fixture_screens();
        if matches!(scenario, Scenario::ScaledDisplay) {
            displays[0].pixels.width = 2;
            displays[0].pixels.height = 1;
        }
        let images = [tile(&displays[0], 1., 0.), tile(&displays[1], 0., 1.)];
        capture_images(ids, scenario, images)
    }

    fn capture_images(
        ids: [u32; 3],
        scenario: Scenario,
        images: [CGImage; 2],
    ) -> (i64, CaptureStats, [Screenshot; 2]) {
        let screens = fixture_screens();
        let mut requests = screens.each_ref().map(Screenshot::new);
        if matches!(scenario, Scenario::ScaledDisplay) {
            let selected = single_display(screens[..1].iter(), screens[0].pixels, (2, 1)).unwrap();
            requests[0] = Screenshot::new(&selected);
        }
        let (ids, count) = active_ids(ids);
        let mut stats = CaptureStats::default();
        let status = unsafe {
            dd_test_capture(
                requests.as_mut_ptr(),
                images.each_ref().map(CGImage::as_ptr).as_ptr(),
                ids.as_ptr(),
                count,
                scenario,
                &mut stats,
            )
        };
        (status, stats, requests)
    }

    #[test]
    fn consecutive_batches_release_native_images_on_success_timeout_and_error() {
        use core_graphics::{base::kCGRenderingIntentDefault, data_provider::CGDataProvider};

        for (scenario, status, starts) in [
            (Scenario::Success, 0, 2),
            (Scenario::SingleDisplay, 0, 1),
            (Scenario::Concurrent, 0, 2),
            (Scenario::LateImage, 60, 2),
            (Scenario::DisplayError, 42, 2),
            (Scenario::ImageWithError, 42, 2),
            (Scenario::LateSignal, 0, 2),
        ] {
            // CGDataProvider releases its Arc when the last image reference is dropped.
            let pixels = Arc::new([0u8; 3 * 3 * 4]);
            let images = fixture_screens().map(|screen| {
                let width = screen.pixels.width as usize;
                CGImage::new(
                    width,
                    screen.pixels.height as usize,
                    8,
                    32,
                    width * 4,
                    &CGColorSpace::create_device_rgb(),
                    kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
                    &CGDataProvider::from_buffer(pixels.clone()),
                    false,
                    kCGRenderingIntentDefault,
                )
            });
            let (actual, stats, requests) = capture_images([0; 3], scenario, images);
            assert_eq!(actual, status);
            assert_eq!(
                (stats.lookups, stats.starts, stats.excluded),
                (1, starts, [0, 0])
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request.image.is_some())
                    .count(),
                if status == 0 { starts as usize } else { 0 },
                "{scenario:?}"
            );
            drop(requests);
            assert_eq!(Arc::strong_count(&pixels), 1);
        }
    }

    #[test]
    fn single_display_requires_one_origin_and_a_nonempty_target_within_bounds() {
        let mut displays = fixture_screens();
        let select = |screens: &[Screen], output| {
            let bounds = screens[0].pixels;
            let selected = screens
                .iter()
                .filter(|s| bounds.contains(s.pixels.x, s.pixels.y));
            single_display(selected, bounds, output)
        };
        // The left display initially contains the right display's origin.
        assert!(select(&displays, (2, 1)).is_none());
        displays[0].pixels.x = -3;
        let bounds = displays[0].pixels;
        let tile = select(&displays, (2, 1)).unwrap();
        assert_eq!(tile.id, displays[0].id);
        assert_eq!(
            tile.pixels,
            Rect {
                width: 2,
                height: 1,
                ..bounds
            }
        );
        assert!(select(&displays, (bounds.width, bounds.height)).is_some());
        for target in [
            (0, 1),
            (2, 0),
            (bounds.width + 1, 1),
            (2, bounds.height + 1),
        ] {
            assert!(select(&displays, target).is_none(), "{target:?}");
        }
    }

    #[test]
    fn scaled_one_shot_uses_only_the_requested_display_and_keeps_exclusions() {
        let displays = fixture_screens();
        let native = displays[0].pixels;
        let tile = single_display(displays[..1].iter(), native, (2, 1)).unwrap();
        assert_eq!(tile.id, displays[0].id);
        assert_eq!(
            tile.pixels,
            Rect {
                width: 2,
                height: 1,
                ..native
            }
        );
        assert!(single_display(displays.iter(), FIXTURE_BOUNDS, (2, 1)).is_none());
        assert!(single_display(displays[..1].iter(), tile.pixels, (2, 1)).is_none());
        let (status, stats, mut requests) = fixture_capture([1, 2, 0], Scenario::ScaledDisplay);
        assert_eq!((status, stats.starts, stats.excluded), (0, 1, [3, 0]));
        let result = compose_screenshots(tile.pixels, [&tile].into_iter(), &mut requests).unwrap();
        assert_eq!(result.dimensions(), (2, 1));
        assert_eq!(result.get_pixel(1, 0).0, [255, 0, 0, 255]);
        assert_eq!(displays[0].pixels.width, 3);
    }

    #[test]
    fn capture_fixture_rejects_resized_display_without_stretching_pixels() {
        let (status, _, mut requests) = fixture_capture([1, 2, 0], Scenario::Success);
        assert_eq!(status, 0);
        let mut displays = fixture_screens();
        displays[0].pixels.width += 1;
        assert!(matches!(
            compose_screenshots(FIXTURE_BOUNDS, displays.iter(), &mut requests),
            Err(DesktopError::Backend(message)) if message.contains("display 1 changed size")
        ));
    }

    #[test]
    fn capture_fixture_preserves_pixels_and_excludes_both_hud_windows() {
        let expected = RgbaImage::from_fn(6, 4, |x, y| {
            image::Rgba(if (2..5).contains(&x) && y >= 1 {
                [0, 0, 255, 255]
            } else if x < 3 && y < 2 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 0]
            })
        });
        for scenario in [
            Scenario::Success,
            Scenario::LateSignal,
            Scenario::Concurrent,
        ] {
            let (status, stats, mut requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 0);
            assert_eq!((stats.lookups, stats.starts, stats.completed), (1, 2, 2));
            let delayed = u32::from(matches!(scenario, Scenario::LateSignal));
            assert_eq!(
                (stats.wait_timed_out, stats.late),
                (delayed, delayed),
                "{scenario:?}"
            );
            assert_eq!(stats.excluded, [0b011; 2]);
            let frame =
                compose_screenshots(FIXTURE_BOUNDS, fixture_screens().iter(), &mut requests)
                    .unwrap();
            assert_eq!(frame, expected);
        }
    }

    #[test]
    fn cached_filters_cover_ordered_out_panel_and_hidden_hud() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::HidePanel);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (1, 6, [7; 2])
        );
    }

    #[test]
    fn fresh_filters_find_a_panel_ordered_out_during_lookup() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::HidePanelDuringLookup);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (1, 2, [7; 2])
        );
    }

    #[test]
    fn a_partial_cache_miss_can_skip_a_retired_panel() {
        let (status, stats, _) = fixture_capture([1, 2, 3], Scenario::RetiredPanel);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.excluded),
            (2, 4, [7, 3])
        );
    }

    #[test]
    fn cache_misses_only_build_filters_for_requested_displays() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::UnrequestedDisplay);
        assert_eq!(status, 0);
        assert_eq!((stats.lookups, stats.starts), (1, 2));
    }

    #[test]
    fn a_stale_lookup_keeps_newer_cached_filters() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::StaleCacheLookup);
        assert_eq!(status, 0);
        assert_eq!((stats.lookups, stats.starts), (2, 6));
    }

    #[test]
    fn a_lookup_failure_preserves_unused_cached_filters() {
        for (scenario, expected) in [
            (Scenario::PartialLookupTimeout, 60),
            (Scenario::LookupError, 43),
            (Scenario::MissingContent, 5),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), (expected, 0), "{scenario:?}");
            assert_eq!(
                (stats.lookups, stats.starts, stats.cached_displays),
                (2, 2, 0b01),
                "{scenario:?}"
            );
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn a_missing_display_on_a_partial_cache_hit_starts_no_capture() {
        const ENODEV: i64 = 19;
        let (status, stats, requests) = fixture_capture([1, 2, 0], Scenario::MissingDisplay);
        assert_eq!((status, stats.failure), (ENODEV, 2));
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (2, 2, 0b01)
        );
        assert!(requests.iter().all(|request| request.image.is_none()));
    }

    #[test]
    fn a_capture_timeout_evicts_only_the_pending_or_failed_display_filters() {
        for (scenario, failure, starts, cached) in [
            (Scenario::WarmTimeout, 0, 4, 0b01),
            (Scenario::WarmReverseTimeout, 0, 4, 0b10),
            (Scenario::WarmDisplayTimeout, 2, 4, 0b01),
            (Scenario::PartialSubmissionTimeout, 0, 3, 0b10),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), (60, failure), "{scenario:?}");
            assert_eq!((stats.lookups, stats.starts), (1, starts), "{scenario:?}");
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn an_older_timeout_keeps_filters_used_successfully_by_a_newer_capture() {
        for (scenario, newer_status, cached) in [
            (Scenario::OlderTimeoutAfterReuse, 0, 0b11),
            (Scenario::OlderTimeoutAfterPartialReuse, 60, 0b01),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 60, "{scenario:?}");
            assert_eq!(stats.newer_status, newer_status, "{scenario:?}");
            assert_eq!((stats.lookups, stats.starts), (1, 6), "{scenario:?}");
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn a_newer_capture_restores_only_evicted_filters_that_still_cover_the_hud() {
        for (scenario, newer_status, lookups, starts, cached) in [
            (Scenario::RestoreAfterEviction, 0, 1, 6, 0b11),
            (Scenario::RestorePartialAfterEviction, 60, 1, 6, 0b01),
            (Scenario::SkipRestoreAfterHudChange, 0, 1, 6, 0b00),
            (Scenario::SkipRestoreAfterReplacement, 0, 2, 10, 0b01),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!(status, 60, "{scenario:?}");
            assert_eq!(stats.newer_status, newer_status, "{scenario:?}");
            assert_eq!(
                (stats.lookups, stats.starts),
                (lookups, starts),
                "{scenario:?}"
            );
            assert_eq!(stats.cached_displays, cached, "{scenario:?}");
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn late_callbacks_do_not_replace_newer_filter_outcomes() {
        assert!(unsafe { dd_test_filter_orders_uses_by_batch() });
    }

    #[test]
    fn a_middle_batch_cannot_restore_an_evicted_filter_after_a_newer_failure() {
        let (status, stats, requests) =
            fixture_capture([1, 2, 0], Scenario::SkipRestoreAfterNewerFailure);
        assert_eq!(status, 60);
        assert_eq!((stats.newer_status, stats.newest_status), (0, 42));
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (1, 8, 0b01)
        );
        assert!(requests.iter().all(|request| request.image.is_none()));
    }

    #[test]
    fn a_cold_capture_skips_cache_publication_after_the_hud_changes() {
        let (status, stats, _) = fixture_capture([1, 2, 0], Scenario::SkipStalePublication);
        assert_eq!(status, 0);
        assert_eq!(
            (stats.lookups, stats.starts, stats.cached_displays),
            (1, 2, 0)
        );
    }

    #[test]
    fn newly_visible_panel_requires_a_fresh_complete_filter() {
        let (status, stats, requests) = fixture_capture([1, 2, 0], Scenario::MissingPanel);
        assert_eq!(status, i64::MIN);
        assert_eq!((stats.lookups, stats.starts), (2, 2));
        assert!(requests.iter().all(|r| r.image.is_none()));
    }

    #[test]
    fn capture_fixture_rejects_incomplete_hud_exclusion_before_capturing() {
        for ids in [[1, u32::MAX, 0], [u32::MAX, 2, 0], [1, 2, u32::MAX]] {
            let (status, stats, requests) = fixture_capture(ids, Scenario::Success);
            assert_eq!(status, i64::MIN);
            assert_eq!((stats.lookups, stats.starts), (1, 0));
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    fn handoff_capture_barrier_waits_for_late_content_and_images() {
        for scenario in [
            Scenario::LateContent,
            Scenario::LateImage,
            Scenario::PartialSubmissionTimeout,
        ] {
            let (status, stats, _) = fixture_capture([1, 2, 0], scenario);
            assert_ne!(status, 0, "{scenario:?}");
            assert_eq!(
                (stats.idle_before_late, stats.idle_after_late),
                (0, 1),
                "{scenario:?}"
            );
        }
    }

    #[test]
    fn capture_fixture_discards_partial_batches() {
        const ETIMEDOUT: i64 = 60;
        for (scenario, result, counts, wait_timed_out) in [
            (Scenario::LateImage, (ETIMEDOUT, 0), (2, 1, 1), 1),
            (Scenario::AtDeadline, (ETIMEDOUT, 0), (2, 2, 0), 0),
            (Scenario::DisplayError, (42, 2), (2, 2, 0), 0),
            (Scenario::LateContent, (ETIMEDOUT, 0), (0, 0, 1), 1),
        ] {
            let (status, stats, requests) = fixture_capture([1, 2, 0], scenario);
            assert_eq!((status, stats.failure), result, "{scenario:?}");
            assert_eq!(
                (stats.starts, stats.completed, stats.late),
                counts,
                "{scenario:?}"
            );
            assert_eq!(stats.wait_timed_out, wait_timed_out, "{scenario:?}");
            assert_eq!(stats.lookups, 1);
            assert!(requests.iter().all(|request| request.image.is_none()));
        }
    }

    #[test]
    #[ignore = "requires macOS 14+ and screen recording permission"]
    fn screen_capture_kit_consecutive_frames() {
        assert!(unsafe { dd_has_screenshots() });
        let displays = screens().unwrap();
        let bounds = displays[0].pixels;
        for _ in 0..8 {
            let started = std::time::Instant::now();
            let frame = capture(&displays, bounds).unwrap();
            assert_eq!(frame.dimensions(), (bounds.width, bounds.height));
            eprintln!("ScreenCaptureKit frame {:?}", started.elapsed());
        }
    }

    #[tokio::test]
    #[ignore = "requires macOS 14+ and Screen Recording permission"]
    async fn scaled_screen_capture_kit_preserves_display_metadata_and_one_id() {
        assert!(unsafe { dd_has_screenshots() });
        let desktop = MacDesktop::new().unwrap();
        let monitors = Driver::monitors(&desktop).unwrap();
        let display = &monitors[0];
        let frame = desktop
            .observe(CaptureRequest {
                monitor_id: Some(display.id.clone()),
                max_size: Some((801, 601)),
            })
            .await
            .unwrap();
        assert_eq!(frame.bounds, display.bounds);
        assert_eq!(frame.monitors, monitors);
        assert!(frame.frame.width() <= 801 && frame.frame.height() <= 601);
        let history = desktop.core.metadata();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].monitor_id.as_ref(), Some(&display.id));
        assert_eq!(history[0].observation_id, frame.observation_id);
        assert_eq!(history[0].frame_size, frame.frame.dimensions());
    }

    #[tokio::test]
    #[ignore = "requires Screen Recording and a logged-in macOS 12.3+ session"]
    async fn resident_observation_retires_across_clones_on_handoff() {
        let desktop = MacDesktop::new().unwrap();
        let display = Driver::monitors(&desktop).unwrap().remove(0);
        desktop.configure_macos_stream(10);
        let frame = desktop
            .observe(CaptureRequest {
                monitor_id: Some(display.id),
                max_size: Some((1024, 768)),
            })
            .await
            .unwrap();
        assert_eq!(frame.bounds, display.bounds);
        assert!(frame.frame.width() <= 1024 && frame.frame.height() <= 768);
        assert_eq!(desktop.core.metadata().len(), 1);
        let clone = desktop.clone();
        assert!(!clone.native_captures_idle());
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            clone.wait_passive_captures_idle(),
        )
        .await
        .unwrap();
        assert!(desktop.native_captures_idle());
    }

    #[test]
    #[ignore = "requires macOS 14+, screen recording permission and a visible window"]
    fn screen_capture_kit_requires_complete_hud_exclusion() {
        assert!(unsafe { dd_has_screenshots() });
        let display = screens().unwrap()[0];
        let grab = |ids| screenshots(&mut [Screenshot::new(&display)], ids, 0);
        // Pick an ID that ScreenCaptureKit actually exposes. The Quartz
        // list can also include system windows that aren't shareable.
        let windows = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
            .unwrap()
            .get_all_values();
        let visible = windows
            .into_iter()
            .map(|id| id as usize as u32)
            .filter(|&id| id != 0)
            .find(|&id| grab([id, 0, 0]).is_ok())
            .expect("a shareable window");
        grab([0, visible, 0]).unwrap();
        for ids in [
            [visible, u32::MAX, 0],
            [u32::MAX, visible, 0],
            [u32::MAX, u32::MAX - 1, 0],
        ] {
            assert!(matches!(grab(ids), Err(DesktopError::Backend(msg))
                if msg.contains("incomplete HUD window exclusion")));
        }
    }

    // Opt in on a Mac with two active displays and screen recording permission.
    // No pixels leave this process.
    #[test]
    #[ignore = "requires macOS 14+, screen recording permission and two displays"]
    fn screen_capture_kit_multiple_displays() {
        assert!(unsafe { dd_has_screenshots() });
        let displays = screens().unwrap();
        assert!(displays.len() >= 2);
        let mapper =
            crate::desktop::CoordinateMapper::new(displays.iter().map(Screen::info).collect())
                .unwrap();
        let desktop = mapper.bounds(None).unwrap();
        let combined = capture(&displays, desktop).unwrap();
        assert_eq!(combined.dimensions(), (desktop.width, desktop.height));
        for display in &displays {
            let b = display.pixels;
            let single = capture(&displays, b).unwrap();
            assert_eq!(single.dimensions(), (b.width, b.height));
            let offset = (b.x.abs_diff(desktop.x), b.y.abs_diff(desktop.y));
            // A transparent region means this screen was skipped in composition.
            for (frame, (x, y)) in [(&single, (0, 0)), (&combined, offset)] {
                assert_ne!(frame.get_pixel(x + b.width / 2, y + b.height / 2)[3], 0);
            }
        }
    }

    fn display(x: f64, y: f64, scale: f64) -> Screen {
        Screen {
            id: 0,
            primary: x == 0. && y == 0.,
            scale,
            points: CGRect::new(&CGPoint::new(x, y), &CGSize::new(1440., 900.)),
            pixels: Rect {
                x: 0,
                y: 0,
                width: (1440. * scale) as u32,
                height: (900. * scale) as u32,
            },
        }
    }

    #[test]
    fn spanning_bounds_use_each_backing_scale_and_require_complete_coverage() {
        let rect = |x, y, w, h| CGRect::new(&CGPoint::new(x, y), &CGSize::new(w, h));
        let pixels = |x, y, width, height| {
            Some(Rect {
                x,
                y,
                width,
                height,
            })
        };
        let mut screens = [display(-1440., 0., 2.), display(0., 0., 1.)];
        layout(&mut screens, true);
        let [left, right] = screens;
        let window = rect(-10.25, 10., 30.5, 20.);
        for pair in [[left, right], [right, left]] {
            assert_eq!(pixel_bounds(&pair, window), pixels(-21, 10, 42, 50));
            assert_eq!(
                pixel_bounds(&pair, rect(0., 0., 1., 1.)),
                pixels(0, 0, 1, 1)
            );
        }
        for other in [
            display(1., 0., 1.),
            display(-1., 0., 1.),
            display(0., 0., f64::NAN),
        ] {
            assert_eq!(pixel_bounds(&[left, other], window), None);
        }
    }

    #[test]
    fn backing_pixel_edges_survive_mixed_scales_and_negative_origins() {
        let mut screens = [
            display(-1440., 0., 2.),
            display(0., 0., 2.),
            display(1440., 0., 1.),
            display(0., -900., 1.),
        ];
        layout(&mut screens, true);
        layout(&mut screens, false);
        for screen in screens {
            let b = screen.pixels;
            let origin = screen.points.origin;
            assert_eq!(b.x, (origin.x * 2.) as i32);
            assert_eq!(b.y, origin.y as i32);
            let last = (b.x + b.width as i32 - 1, b.y + b.height as i32 - 1);
            assert_eq!(screen.to_pixels(screen.to_point(last.0, last.1)), last);
        }
    }
}
