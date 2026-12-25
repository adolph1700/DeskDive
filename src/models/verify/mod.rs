//! Verification only submits visual evidence when the selected policy requires it.

use std::sync::Arc;

use futures::future::BoxFuture;

use super::{
    Check, Ctx, Decider, ModelError, OsPredicate, ProfileConfig, Verdict, Verify, decider,
    motor::cancellable,
};
use crate::{
    desktop::Rect,
    frame::{FrameGate, RoiComparison},
};

mod visual;
pub(super) use visual::Visual;

/// Targeted checks use local evidence first. Without a target region,
/// `os_then_vlx` also tries OS predicates before asking SystemOne.
pub fn build(
    profile: &ProfileConfig,
    api_key: Option<&str>,
) -> Result<Arc<dyn Verify>, ModelError> {
    policy(profile, api_key, None)
}

/// Override the action's target region in virtual desktop pixels.
/// A typed predicate still takes precedence over pixel changes.
pub fn build_with_roi(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    roi: Rect,
) -> Result<Arc<dyn Verify>, ModelError> {
    policy(profile, api_key, Some(roi))
}

pub(super) fn policy(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    roi: Option<Rect>,
) -> Result<Arc<dyn Verify>, ModelError> {
    match profile.adapter.as_str() {
        "os" => Ok(Arc::new(Os(roi))),
        _ => Ok(Arc::new(Visual {
            decider: decider::bind(profile, api_key, Default::default())?,
            os_first: profile.adapter == "os_then_vlx",
            roi,
        })),
    }
}

/// Prefer local predicates and region evidence before consulting the supplied decider.
pub fn build_with_decider(decider: Arc<dyn Decider>, roi: Option<Rect>) -> Arc<dyn Verify> {
    Arc::new(Visual {
        decider,
        os_first: true,
        roi,
    })
}

pub(crate) struct Os(pub Option<Rect>);

impl Verify for Os {
    fn assess(&self, ctx: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        let roi = self.0;
        Box::pin(async move { cancellable(&ctx, async { Ok(evaluate(&check, roi)) }).await })
    }

    fn supports_local_recheck(&self) -> bool {
        true
    }
}

fn verdict(matches: bool, yes: &str, no: &str) -> Verdict {
    if matches {
        Verdict::Confirmed { reason: yes.into() }
    } else {
        Verdict::Contradicted { reason: no.into() }
    }
}

fn unknown() -> Verdict {
    Verdict::Uncertain {
        reason: "Insufficient local evidence".into(),
    }
}

pub(super) fn evaluate(check: &Check, roi: Option<Rect>) -> Verdict {
    match &check.predicate {
        Some(OsPredicate::WindowTitleContains(needle)) => {
            let Some(window) = &check.after.active_window else {
                return unknown();
            };
            if window.title.is_empty() || needle.trim().is_empty() {
                return unknown();
            }
            verdict(
                window.title.to_lowercase().contains(&needle.to_lowercase()),
                "Window title matches",
                "Window title does not match",
            )
        }
        Some(OsPredicate::FocusChanged) => {
            let (Some(before), Some(after)) =
                (&check.before.active_window, &check.after.active_window)
            else {
                return unknown();
            };
            let window =
                (!before.id.is_empty() && !after.id.is_empty()).then(|| before.id != after.id);
            let app = before
                .app
                .as_ref()
                .zip(after.app.as_ref())
                .map(|(a, b)| a != b);
            if window.is_none() && app.is_none() {
                return unknown();
            }
            verdict(
                window == Some(true) || app == Some(true),
                "Focus changed",
                "Focus did not change",
            )
        }
        Some(OsPredicate::ClipboardMatches {
            expected_digest,
            actual_digest,
        }) => verdict(
            expected_digest == actual_digest,
            "Clipboard matches",
            "Clipboard does not match",
        ),
        None => pixel_change(check, roi),
    }
}

fn pixel_change(check: &Check, explicit: Option<Rect>) -> Verdict {
    let Some(roi) = explicit.or(check.target_roi) else {
        return unknown();
    };
    let mut gate = FrameGate::default();
    match gate.compare_roi(&check.before, &check.after, roi) {
        RoiComparison::MeaningfulChange => Verdict::Confirmed {
            reason: "Region changed".into(),
        },
        RoiComparison::Inconclusive => unknown(),
        RoiComparison::Unchanged | RoiComparison::CursorFlickerOnly if explicit.is_some() => {
            Verdict::Contradicted {
                reason: "Region did not change".into(),
            }
        }
        _ => {
            // A target is a hint about where to look, not an assertion that
            // the effect is visible there. Check the active window bounds first
            // so apps whose output appears away from the clicked control (such
            // as Calculator's display) still confirm without being invalidated
            // by background changes outside the window.
            if let (Some(before_win), Some(after_win)) =
                (&check.before.active_window, &check.after.active_window)
                && before_win.id == after_win.id
                && !after_win.id.is_empty()
                && let Some(window_bounds) = after_win.bounds
                && gate.compare_roi(&check.before, &check.after, window_bounds)
                    == RoiComparison::MeaningfulChange
            {
                return Verdict::Confirmed {
                    reason: "Active window changed".into(),
                };
            }
            // Compare without advancing the live gate.
            gate.observe(&check.before);
            gate.mark_sent(check.before.observation_id);
            let delta = gate.observe(&check.after);
            let reason = if delta.dirty_rect.is_some() {
                "Screen changed outside the target region"
            } else if delta.send_frame {
                "Window changed without a visible target change"
            } else {
                "No visible change at the target or elsewhere"
            };
            Verdict::Uncertain {
                reason: reason.into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_status_change_is_evidence_but_does_not_prove_the_expected_effect() {
        use crate::desktop::Observation;
        use image::{Rgba, RgbaImage};
        let before = Observation {
            observation_id: 1,
            captured_at: tokio::time::Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
            frame: Arc::new(RgbaImage::new(1280, 720)),
            monitors: vec![],
            active_window: None,
            pointer: None,
        };
        let mut after = before.clone();
        after.observation_id = 2;
        let roi = Rect {
            x: 90,
            y: 110,
            width: 160,
            height: 120,
        };
        for x in 1120..1250 {
            Arc::make_mut(&mut after.frame).put_pixel(x, 690, Rgba([255; 4]));
        }
        let check = Check {
            before,
            after,
            target_roi: Some(roi),
            expected_effect: "Build succeeded".into(),
            stop_condition: None,
            predicate: None,
        };
        assert!(
            matches!(evaluate(&check,None),Verdict::Uncertain{reason} if reason.contains("outside"))
        );
        assert!(matches!(
            evaluate(&check, Some(roi)),
            Verdict::Contradicted { .. }
        ));
    }

    #[test]
    fn a_dot_edit_confirms_but_a_caret_blink_does_not() {
        // Pixel verification trusts compare_roi for both an explicit region
        // and the implicit target region: a 4x4 dot appearing confirms the
        // change either way, while a caret blink contradicts an explicit
        // region and stays uncertain for a mere target hint.
        use crate::desktop::Observation;
        use image::{Rgba, RgbaImage};
        let roi = Rect {
            x: 10,
            y: 10,
            width: 160,
            height: 120,
        };
        let check_with = |blocks: &[(u32, u32, u32, u32)]| {
            let before = Observation {
                observation_id: 1,
                captured_at: tokio::time::Instant::now(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 200,
                    height: 200,
                },
                frame: Arc::new(RgbaImage::new(200, 200)),
                monitors: vec![],
                active_window: None,
                pointer: None,
            };
            let mut after = before.clone();
            after.observation_id = 2;
            for &(x, y, w, h) in blocks {
                for row in y..y + h {
                    for col in x..x + w {
                        Arc::make_mut(&mut after.frame).put_pixel(col, row, Rgba([255; 4]));
                    }
                }
            }
            Check {
                before,
                after,
                target_roi: Some(roi),
                expected_effect: "Status dot appears".into(),
                stop_condition: None,
                predicate: None,
            }
        };
        let dot = check_with(&[(50, 40, 4, 4)]);
        assert!(matches!(
            evaluate(&dot, Some(roi)),
            Verdict::Confirmed { .. }
        ));
        assert!(matches!(evaluate(&dot, None), Verdict::Confirmed { .. }));
        let caret = check_with(&[(50, 40, 2, 16)]);
        assert!(matches!(
            evaluate(&caret, Some(roi)),
            Verdict::Contradicted { .. }
        ));
        assert!(matches!(evaluate(&caret, None), Verdict::Uncertain { .. }));
    }

    #[test]
    fn active_window_change_away_from_click_confirms_but_background_does_not() {
        use crate::desktop::{Observation, WindowInfo};
        use image::{Rgba, RgbaImage};
        let win = WindowInfo {
            id: "calc-1".into(),
            title: "Calculator".into(),
            app: Some("Calculator".into()),
            editable: None,
            bounds: Some(Rect {
                x: 200,
                y: 100,
                width: 240,
                height: 400,
            }),
        };
        let roi = Rect {
            x: 210,
            y: 420,
            width: 48,
            height: 48,
        };
        let make_check = |px: u32, py: u32| {
            let before = Observation {
                observation_id: 1,
                captured_at: tokio::time::Instant::now(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                },
                frame: Arc::new(RgbaImage::new(800, 600)),
                monitors: vec![],
                active_window: Some(win.clone()),
                pointer: None,
            };
            let mut after = before.clone();
            after.observation_id = 2;
            for row in py..py + 8 {
                for col in px..px + 8 {
                    Arc::make_mut(&mut after.frame).put_pixel(col, row, Rgba([255; 4]));
                }
            }
            Check {
                before,
                after,
                target_roi: Some(roi),
                expected_effect: "Click button".into(),
                stop_condition: None,
                predicate: None,
            }
        };
        // Change inside Calculator's display (outside the button ROI) confirms.
        let display_change = make_check(320, 140);
        assert!(matches!(
            evaluate(&display_change, None),
            Verdict::Confirmed { .. }
        ));
        // Change only in a background window (outside Calculator bounds) stays uncertain.
        let bg_change = make_check(40, 40);
        assert!(matches!(
            evaluate(&bg_change, None),
            Verdict::Uncertain { .. }
        ));
    }
}
