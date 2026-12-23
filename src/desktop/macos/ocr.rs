use serde::Serialize;
use std::{
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crate::desktop::Observation;

static CONFIRMATION_OCR: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
static CONFIRMATION_OCR_READY: AtomicBool = AtomicBool::new(false);

#[derive(Default, Serialize)]
pub(crate) struct Transcript {
    pub(crate) lines: Vec<Line>,
    pub(crate) truncated: bool,
    #[serde(skip)]
    bytes: usize,
}

#[derive(Serialize)]
pub(crate) struct Line {
    pub(crate) text: String,
    pub(crate) confidence: f32,
    pub(crate) bounds_normalized: [f64; 4],
}

type TextLineCallback =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, f32, f64, f64, f64, f64) -> bool;

unsafe extern "C" {
    fn dd_recognize_text(
        jpeg: *const u8,
        length: usize,
        accurate: bool,
        context: *mut c_void,
        line: TextLineCallback,
    ) -> bool;
    fn dd_recognize_window_rgba(
        rgba: *const u8,
        length: usize,
        width: usize,
        height: usize,
        left: usize,
        top: usize,
        crop_width: usize,
        crop_height: usize,
        context: *mut c_void,
        line: TextLineCallback,
    ) -> bool;
}

unsafe extern "C" fn append(
    context: *mut c_void,
    utf8: *const u8,
    len: usize,
    confidence: f32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> bool {
    // The native call is synchronous; neither pointer escapes the callback.
    let result = unsafe { &mut *context.cast::<Transcript>() };
    if result.lines.len() >= 128 || len > 16_384 - result.bytes {
        result.truncated = true;
        return false;
    }
    let text = unsafe { std::slice::from_raw_parts(utf8, len) };
    result.lines.push(Line {
        text: String::from_utf8_lossy(text).into_owned(),
        confidence,
        bounds_normalized: [x, y, width, height],
    });
    result.bytes += len;
    true
}

pub(crate) fn recognize(jpeg: &[u8]) -> Result<Transcript, &'static str> {
    recognize_with_accuracy(jpeg, false)
}

fn recognize_with_accuracy(jpeg: &[u8], accurate: bool) -> Result<Transcript, &'static str> {
    let mut result = Transcript::default();
    let ok = unsafe {
        dd_recognize_text(
            jpeg.as_ptr(),
            jpeg.len(),
            accurate,
            (&raw mut result).cast(),
            append,
        )
    };
    ok.then_some(result).ok_or("Local text recognition failed")
}

fn window_pixels(observation: &Observation) -> Option<[usize; 4]> {
    let window = observation.active_window.as_ref()?.bounds?;
    let bounds = observation.bounds;
    let left = u32::try_from(i64::from(window.x) - i64::from(bounds.x)).ok()?;
    let top = u32::try_from(i64::from(window.y) - i64::from(bounds.y)).ok()?;
    let right = left.checked_add(window.width)?;
    let bottom = top.checked_add(window.height)?;
    if right > bounds.width || bottom > bounds.height || window.width == 0 || window.height == 0 {
        return None;
    }
    let frame = &observation.frame;
    let scale_x = f64::from(frame.width()) / f64::from(bounds.width);
    let scale_y = f64::from(frame.height()) / f64::from(bounds.height);
    let x = (f64::from(left) * scale_x).floor() as u32;
    let y = (f64::from(top) * scale_y).floor() as u32;
    let width = ((f64::from(right) * scale_x).ceil() as u32).min(frame.width()) - x;
    let height = ((f64::from(bottom) * scale_y).ceil() as u32).min(frame.height()) - y;
    (width != 0 && height != 0).then_some([x as usize, y as usize, width as usize, height as usize])
}

/// Inspect pixels in the focused window only. A failed or truncated read
/// cannot establish that the expected line was absent before the click.
pub(crate) async fn window_contains_line(
    observation: &Observation,
    expected: &str,
    minimum_confidence: f32,
) -> Result<bool, &'static str> {
    let [x, y, width, height] = window_pixels(observation)
        .ok_or("The focused window is not fully visible in the capture")?;
    let frame = observation.frame.clone();
    let expected = expected.trim().to_lowercase();
    // Native static text in the same window is deterministic evidence when
    // the tree is readable; pixel OCR remains the fallback for surfaces
    // that do not expose their text.
    if let Some(found) = super::native_control::window_text_is_visible(observation, &expected).await
    {
        if std::env::var_os("DESKDIVE_CONFIRMATION_OCR_TRACE").is_some() {
            eprintln!("confirmation-ocr: native text in window = {found}");
        }
        return Ok(found);
    }
    let permit = CONFIRMATION_OCR
        .try_acquire()
        .map_err(|_| "Local text recognition is busy")?;
    // Vision initializes its Accurate recognizer on the first request in each
    // process. Allow bounded startup time without extending steady-state reads.
    let budget = Duration::from_millis(if CONFIRMATION_OCR_READY.load(Ordering::Relaxed) {
        900
    } else {
        2500
    });
    let trace = std::env::var_os("DESKDIVE_CONFIRMATION_OCR_TRACE").is_some();
    let queued = Instant::now();
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let started = Instant::now();
        if trace {
            eprintln!(
                "confirmation-ocr: started after {} ms; budget={} ms",
                started.duration_since(queued).as_millis(),
                budget.as_millis(),
            );
        }
        let raw = frame.as_raw();
        let mut transcript = Transcript::default();
        let ok = unsafe {
            dd_recognize_window_rgba(
                raw.as_ptr(),
                raw.len(),
                frame.width() as usize,
                frame.height() as usize,
                x,
                y,
                width,
                height,
                (&raw mut transcript).cast(),
                append,
            )
        };
        if trace {
            eprintln!(
                "confirmation-ocr: queued_ms={} recognition_ms={} window={}x{} ok={} lines={}",
                started.duration_since(queued).as_millis(),
                started.elapsed().as_millis(),
                width,
                height,
                ok,
                transcript.lines.len(),
            );
        }
        if !ok {
            return Err("Local text recognition failed");
        }
        CONFIRMATION_OCR_READY.store(true, Ordering::Relaxed);
        let found = transcript.lines.iter().any(|line| {
            line.confidence >= minimum_confidence && line.text.trim().to_lowercase() == expected
        });
        if found {
            Ok(true)
        } else if transcript.truncated || transcript.lines.is_empty() {
            Err("Local text recognition returned incomplete evidence")
        } else {
            Ok(false)
        }
    });
    tokio::time::timeout(budget, worker)
        .await
        .map_err(|_| "Local text recognition timed out")?
        .map_err(|_| "Local text recognition worker stopped")?
}
