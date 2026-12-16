//! Smart Zoom: picks the moments of a recording worth zooming into.
//!
//! A zoom is wanted where the user clicked (a burst of clicks is one moment) or where the pointer
//! rested on something for a while. Everything else stays at full view, so the video is not zoomed
//! all the time. Times here are *source* times of the recording; the editor maps them onto the
//! edited timeline.

use snapshotty_core::Point;
use snapshotty_db::{MouseSample, RecordedClick, RecordedClickPhase};

/// A moment to zoom into, in recording (source) time.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartZoomMoment {
    pub start: f64,
    pub duration: f64,
    /// Where to look, normalized `0..=1` from the top-left.
    pub center: Point,
}

/// Tuning for [`plan_smart_zoom`].
#[derive(Debug, Clone, Copy)]
pub struct SmartZoomOptions {
    /// Clicks closer together than this belong to one moment.
    pub click_gap: f64,
    /// Seconds the zoom starts before the first click, so the view is already there.
    pub lead_in: f64,
    /// Seconds the zoom stays after the last click.
    pub hold_after: f64,
    /// The pointer must stay within this normalized distance to count as resting.
    pub dwell_radius: f64,
    /// Seconds of resting that make a moment.
    pub dwell_time: f64,
    pub min_duration: f64,
    pub max_duration: f64,
    /// Moments closer than this are merged into one.
    pub merge_gap: f64,
    /// At most this fraction of the recording is zoomed.
    pub max_coverage: f64,
}

impl Default for SmartZoomOptions {
    fn default() -> Self {
        Self {
            click_gap: 2.5,
            lead_in: 0.6,
            hold_after: 1.6,
            dwell_radius: 0.05,
            dwell_time: 1.5,
            min_duration: 1.8,
            max_duration: 8.0,
            merge_gap: 0.8,
            max_coverage: 0.6,
        }
    }
}

pub fn plan_smart_zoom(
    clicks: &[RecordedClick],
    samples: &[MouseSample],
    recording_duration: f64,
    opts: SmartZoomOptions,
) -> Vec<SmartZoomMoment> {
    let mut moments = click_moments(clicks, recording_duration, &opts);
    for dwell in dwell_moments(samples, recording_duration, &opts) {
        // A resting pointer right after a click is the click's own moment.
        if !moments
            .iter()
            .any(|m| dwell.start < m.start + m.duration && m.start < dwell.start + dwell.duration)
        {
            moments.push(dwell);
        }
    }
    moments.sort_by(|a, b| a.start.total_cmp(&b.start));
    let merged = merge_close(moments, &opts);
    limit_coverage(merged, recording_duration, &opts)
}

fn click_moments(
    clicks: &[RecordedClick],
    recording_duration: f64,
    opts: &SmartZoomOptions,
) -> Vec<SmartZoomMoment> {
    let mut downs: Vec<&RecordedClick> = clicks
        .iter()
        .filter(|c| c.phase == RecordedClickPhase::Down)
        .collect();
    downs.sort_by(|a, b| a.time.total_cmp(&b.time));

    let mut out = Vec::new();
    let mut i = 0;
    while i < downs.len() {
        let first = downs[i];
        let mut last = first;
        let mut j = i + 1;
        while j < downs.len() && downs[j].time - last.time <= opts.click_gap {
            last = downs[j];
            j += 1;
        }
        let start = (first.time - opts.lead_in).max(0.0);
        let end = (last.time + opts.hold_after).min(recording_duration.max(start));
        out.push(SmartZoomMoment {
            start,
            duration: (end - start).clamp(opts.min_duration, opts.max_duration),
            center: first.normalized_point().clamped_unit(),
        });
        i = j;
    }
    out
}

fn dwell_moments(
    samples: &[MouseSample],
    recording_duration: f64,
    opts: &SmartZoomOptions,
) -> Vec<SmartZoomMoment> {
    let mut out = Vec::new();
    let inside: Vec<&MouseSample> = samples.iter().filter(|s| s.is_inside_capture).collect();
    let mut i = 0;
    while i < inside.len() {
        let anchor = inside[i];
        let mut j = i + 1;
        while j < inside.len()
            && inside[j]
                .normalized_point()
                .distance_to(anchor.normalized_point())
                <= opts.dwell_radius
        {
            j += 1;
        }
        let rested = inside[j - 1].time - anchor.time;
        if rested >= opts.dwell_time {
            let start = (anchor.time - opts.lead_in).max(0.0);
            let end = (inside[j - 1].time + opts.hold_after).min(recording_duration.max(start));
            out.push(SmartZoomMoment {
                start,
                duration: (end - start).clamp(opts.min_duration, opts.max_duration),
                center: anchor.normalized_point().clamped_unit(),
            });
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn merge_close(moments: Vec<SmartZoomMoment>, opts: &SmartZoomOptions) -> Vec<SmartZoomMoment> {
    let mut out: Vec<SmartZoomMoment> = Vec::new();
    for m in moments {
        match out.last_mut() {
            Some(prev) if m.start - (prev.start + prev.duration) < opts.merge_gap => {
                let end = (m.start + m.duration).max(prev.start + prev.duration);
                prev.duration = (end - prev.start).min(opts.max_duration.max(prev.duration));
            }
            _ => out.push(m),
        }
    }
    out
}

fn limit_coverage(
    moments: Vec<SmartZoomMoment>,
    recording_duration: f64,
    opts: &SmartZoomOptions,
) -> Vec<SmartZoomMoment> {
    let budget = recording_duration * opts.max_coverage;
    let mut used = 0.0;
    moments
        .into_iter()
        .take_while(|m| {
            used += m.duration;
            used <= budget || used == m.duration
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapshotty_db::RecordedClickButton;

    fn click(time: f64, x: f64, y: f64) -> RecordedClick {
        RecordedClick {
            time,
            button: RecordedClickButton::Left,
            phase: RecordedClickPhase::Down,
            normalized_x: x,
            normalized_y: y,
        }
    }

    fn at(time: f64, x: f64, y: f64) -> MouseSample {
        MouseSample {
            time,
            normalized_x: x,
            normalized_y: y,
            is_inside_capture: true,
        }
    }

    #[test]
    fn two_click_bursts_make_two_zooms_and_the_rest_stays_wide() {
        let clicks = [
            click(10.0, 0.2, 0.3),
            click(11.0, 0.22, 0.3),
            click(12.0, 0.25, 0.32),
            click(40.0, 0.8, 0.7),
        ];
        let plan = plan_smart_zoom(&clicks, &[], 60.0, SmartZoomOptions::default());
        assert_eq!(plan.len(), 2, "{plan:?}");
        assert!(
            (plan[0].start - 9.4).abs() < 1e-9,
            "starts a little before the click"
        );
        assert_eq!(
            plan[0].center,
            Point::new(0.2, 0.3),
            "looks at the first click"
        );
        assert!(
            plan[0].duration >= 3.0,
            "covers the whole burst: {}",
            plan[0].duration
        );
        assert!((plan[1].start - 39.4).abs() < 1e-9);
        let zoomed: f64 = plan.iter().map(|m| m.duration).sum();
        assert!(zoomed < 60.0 * 0.3, "most of the video stays unzoomed");
    }

    #[test]
    fn a_pointer_resting_on_something_is_a_moment_but_a_moving_one_is_not() {
        let resting: Vec<MouseSample> = (0..40).map(|i| at(f64::from(i) * 0.1, 0.5, 0.5)).collect();
        let plan = plan_smart_zoom(&[], &resting, 30.0, SmartZoomOptions::default());
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].center, Point::new(0.5, 0.5));

        let moving: Vec<MouseSample> = (0..40)
            .map(|i| at(f64::from(i) * 0.1, f64::from(i) * 0.02, 0.5))
            .collect();
        assert!(plan_smart_zoom(&[], &moving, 30.0, SmartZoomOptions::default()).is_empty());
    }

    #[test]
    fn a_dwell_right_after_a_click_belongs_to_the_click() {
        let clicks = [click(5.0, 0.4, 0.4)];
        let resting: Vec<MouseSample> = (0..30)
            .map(|i| at(5.0 + f64::from(i) * 0.1, 0.4, 0.4))
            .collect();
        let plan = plan_smart_zoom(&clicks, &resting, 30.0, SmartZoomOptions::default());
        assert_eq!(plan.len(), 1, "{plan:?}");
    }

    #[test]
    fn nearby_moments_merge_and_the_video_is_never_mostly_zoomed() {
        let close = [click(10.0, 0.2, 0.2), click(12.8, 0.8, 0.8)];
        let merged = plan_smart_zoom(&close, &[], 60.0, SmartZoomOptions::default());
        assert_eq!(
            merged.len(),
            1,
            "gap shorter than the merge gap: {merged:?}"
        );

        // Clicks all over a short clip: the budget keeps most of it wide.
        let many: Vec<RecordedClick> = (0..10)
            .map(|i| click(f64::from(i) * 6.0 + 2.0, 0.5, 0.5))
            .collect();
        let plan = plan_smart_zoom(&many, &[], 60.0, SmartZoomOptions::default());
        let zoomed: f64 = plan.iter().map(|m| m.duration).sum();
        assert!(zoomed <= 60.0 * 0.6 + 1e-9, "zoomed {zoomed}s of 60");
    }

    #[test]
    fn up_events_and_no_telemetry_give_nothing() {
        let mut up = click(3.0, 0.5, 0.5);
        up.phase = RecordedClickPhase::Up;
        assert!(plan_smart_zoom(&[up], &[], 10.0, SmartZoomOptions::default()).is_empty());
        assert!(plan_smart_zoom(&[], &[], 10.0, SmartZoomOptions::default()).is_empty());
    }
}
