use std::collections::VecDeque;

use image::RgbaImage;

/// A sequenced, timestamped capture frame stored in [`ScrollingCaptureFrameRing`].
#[derive(Debug, Clone)]
pub struct TimestampedFrame {
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub image: RgbaImage,
}

impl TimestampedFrame {
    pub fn new(sequence: u64, timestamp_ms: u64, image: RgbaImage) -> Self {
        Self {
            sequence,
            timestamp_ms,
            image,
        }
    }

    pub fn pixel_width(&self) -> u32 {
        self.image.width()
    }

    pub fn pixel_height(&self) -> u32 {
        self.image.height()
    }
}

/// Bounded frame history shared by preview and commit lanes.
///
/// Default capacity is 8 frames. Pushing past capacity evicts the oldest frame.
#[derive(Debug, Clone)]
pub struct ScrollingCaptureFrameRing {
    capacity: usize,
    frames: VecDeque<TimestampedFrame>,
    last_committed_sequence: Option<u64>,
}

impl Default for ScrollingCaptureFrameRing {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CAPACITY)
    }
}

impl ScrollingCaptureFrameRing {
    pub const DEFAULT_CAPACITY: usize = 8;

    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            frames: VecDeque::with_capacity(cap),
            last_committed_sequence: None,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn latest(&self) -> Option<&TimestampedFrame> {
        self.frames.back()
    }

    pub fn last_committed_sequence(&self) -> Option<u64> {
        self.last_committed_sequence
    }

    pub fn frames(&self) -> &VecDeque<TimestampedFrame> {
        &self.frames
    }

    /// Appends a frame, evicting the oldest if capacity is exceeded.
    pub fn push(&mut self, frame: TimestampedFrame) -> &TimestampedFrame {
        if self.frames.len() >= self.capacity {
            let overflow = self.frames.len() + 1 - self.capacity;
            for _ in 0..overflow {
                self.frames.pop_front();
            }
        }
        self.frames.push_back(frame);
        self.frames.back().expect("just pushed frame")
    }

    /// Returns the newest frame with `sequence > seq`.
    pub fn newest_after(&self, seq: u64) -> Option<&TimestampedFrame> {
        self.frames.iter().rev().find(|f| f.sequence > seq)
    }

    /// Returns the newest frame after an optional committed sequence number.
    pub fn newest_after_opt(&self, seq: Option<u64>) -> Option<&TimestampedFrame> {
        match seq {
            Some(s) => self.newest_after(s),
            None => self.latest(),
        }
    }

    /// Returns the newest frame captured strictly after `timestamp_ms` and
    /// optionally after `after_sequence`.
    pub fn newest_captured_after(
        &self,
        timestamp_ms: u64,
        after_sequence: Option<u64>,
    ) -> Option<&TimestampedFrame> {
        self.frames.iter().rev().find(|f| {
            f.timestamp_ms > timestamp_ms && after_sequence.is_none_or(|seq| f.sequence > seq)
        })
    }

    /// Records the highest committed sequence number monotonically.
    pub fn mark_committed(&mut self, seq: u64) {
        self.last_committed_sequence = Some(
            self.last_committed_sequence
                .map_or(seq, |prev| prev.max(seq)),
        );
    }

    /// Clears all buffered frames and resets committed sequence tracking.
    pub fn reset(&mut self) {
        self.frames.clear();
        self.last_committed_sequence = None;
    }
}

/// Coalesced commit request submitted to [`ScrollingCaptureCommitScheduler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRequest {
    pub sequence: u64,
    pub reason: String,
    pub expected_signed_delta_pixels: Option<i32>,
    pub requested_at_ms: u64,
}

/// Coalesces stitch-lane commit requests so only the latest pending request runs.
#[derive(Debug, Default, Clone)]
pub struct ScrollingCaptureCommitScheduler {
    current_request: Option<CommitRequest>,
    pending_request: Option<CommitRequest>,
    next_sequence: u64,
    coalesced_count: u64,
}

impl ScrollingCaptureCommitScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_running(&self) -> bool {
        self.current_request.is_some()
    }

    pub fn has_pending_work(&self) -> bool {
        self.current_request.is_some() || self.pending_request.is_some()
    }

    pub fn active_request_count(&self) -> usize {
        usize::from(self.current_request.is_some()) + usize::from(self.pending_request.is_some())
    }

    pub fn coalesced_count(&self) -> u64 {
        self.coalesced_count
    }

    pub fn current_request(&self) -> Option<&CommitRequest> {
        self.current_request.as_ref()
    }

    pub fn pending_request(&self) -> Option<&CommitRequest> {
        self.pending_request.as_ref()
    }

    /// Schedules a commit request. If a pending request has not started yet,
    /// it is replaced by the new request and `coalesced_count` is incremented.
    pub fn schedule(
        &mut self,
        reason: impl Into<String>,
        expected_signed_delta_pixels: Option<i32>,
        requested_at_ms: u64,
    ) -> CommitRequest {
        self.next_sequence += 1;
        let request = CommitRequest {
            sequence: self.next_sequence,
            reason: reason.into(),
            expected_signed_delta_pixels,
            requested_at_ms,
        };
        if self.pending_request.is_some() {
            self.coalesced_count += 1;
        }
        self.pending_request = Some(request.clone());
        request
    }

    /// Transitions the pending request into the active running slot if idle.
    pub fn begin_next(&mut self) -> Option<CommitRequest> {
        if self.current_request.is_some() {
            return None;
        }
        let next = self.pending_request.take()?;
        self.current_request = Some(next.clone());
        Some(next)
    }

    /// Marks the active commit request as completed.
    pub fn finish_current(&mut self) -> Option<CommitRequest> {
        self.current_request.take()
    }

    pub fn discard_pending(&mut self) {
        self.pending_request = None;
    }

    pub fn cancel(&mut self) {
        self.current_request = None;
        self.pending_request = None;
    }
}

/// Samples the whole viewport on a 64x64 grid so freshly delivered animation
/// frames are not mistaken for a settled page.
#[derive(Debug, Clone, Default)]
pub struct FrameStability {
    previous_pixels: Option<Vec<u8>>,
    last_changed_ms: Option<u64>,
}

impl FrameStability {
    pub const QUIET_INTERVAL_MS: u64 = 100;
    const SAMPLE_GRID: usize = 64;

    pub fn new() -> Self {
        Self::default()
    }

    /// Observes a frame at `timestamp_ms` and returns `true` once the viewport
    /// has remained quiet for at least [`Self::QUIET_INTERVAL_MS`].
    pub fn observe(&mut self, image: &RgbaImage, timestamp_ms: u64) -> bool {
        let w = image.width() as usize;
        let h = image.height() as usize;
        if w == 0 || h == 0 {
            return false;
        }

        let size = Self::SAMPLE_GRID;
        let mut pixels = Vec::with_capacity(size * size);
        let raw = image.as_raw();

        for gy in 0..size {
            let sy = (gy * h) / size;
            for gx in 0..size {
                let sx = (gx * w) / size;
                let idx = (sy * w + sx) * 4;
                let luma = (u32::from(raw[idx]) * 299
                    + u32::from(raw[idx + 1]) * 587
                    + u32::from(raw[idx + 2]) * 114)
                    / 1000;
                pixels.push(luma as u8);
            }
        }

        if let Some(prev) = &self.previous_pixels {
            let diff_sum: u64 = pixels
                .iter()
                .zip(prev.iter())
                .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                .sum();
            if (diff_sum as f64) / (pixels.len() as f64) > 0.5 {
                self.last_changed_ms = Some(timestamp_ms);
            }
        } else {
            self.last_changed_ms = Some(timestamp_ms);
        }

        self.previous_pixels = Some(pixels);
        let last_changed = self.last_changed_ms.unwrap_or(timestamp_ms);
        timestamp_ms.saturating_sub(last_changed) >= Self::QUIET_INTERVAL_MS
    }

    pub fn reset(&mut self) {
        self.previous_pixels = None;
        self.last_changed_ms = None;
    }
}
