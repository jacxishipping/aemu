use std::collections::BTreeSet;

use aemu_core::{
    DragRequest, LongPressRequest, MultiTouchRequest, SwipeRequest, TapRequest, TouchStroke,
};

use crate::error::{InputError, InputResult};
use crate::types::{DisplayBounds, GesturePlan, PointerAction, PointerSample};

/// Default press duration for a tap when [`TapRequest::duration_ms`] is `None`.
pub const DEFAULT_TAP_DURATION_MS: u32 = 50;

/// Default spacing between interpolated pointer move samples (~60 Hz).
pub const DEFAULT_SAMPLE_INTERVAL_MS: u32 = 16;

/// Default upper bound on samples in one [`GesturePlan`].
pub const DEFAULT_MAX_SAMPLES: usize = 1000;

/// Deterministic gesture planner bound to a display size.
///
/// # Timing model
///
/// * All `time_ms` values are relative to gesture start and are whole
///   milliseconds.
/// * Each pointer's events are emitted in time order; globally the plan is
///   sorted by `(time_ms, pointer_id, action)` with `Down < Move < Up`, so the
///   ordering is fully deterministic even when events share a timestamp.
/// * Path gestures (swipe, drag, multi-touch strokes) are sampled at
///   `sample_interval_ms` (default 16 ms). For a duration `D`, the number of
///   interpolation segments is `ceil(D / interval)`, giving `segments - 1`
///   intermediate move samples between the start and the final `Up` (or, for
///   drag, a further arrival `Move` at the end of the movement before the
///   release hold). Short gestures shorter than one interval therefore have
///   `Down` and `Up` only.
/// * Every required duration (`duration_ms` for swipe, long press and strokes,
///   and an explicit tap duration) must be at least `1` ms; zero is rejected
///   with [`InputError::InvalidDuration`]. `hold_ms` and `release_hold_ms` on a
///   drag may be zero.
/// * Sample counts are capped at `max_samples` (default 1000). When the ideal
///   sampling would exceed the cap, extra move samples are **throttled**
///   deterministically: moves are spaced more widely across the same path and
///   duration, and `Down`/`Up` (and drag's arrival `Move`) are always kept. If
///   even the mandatory samples do not fit (for example more than 500
///   multi-touch strokes), planning fails with [`InputError::TooManySamples`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GesturePlanner {
    bounds: DisplayBounds,
    sample_interval_ms: u32,
    max_samples: usize,
}

impl GesturePlanner {
    /// Create a planner with default sampling (16 ms interval, 1000 sample cap).
    ///
    /// Bounds are validated when a gesture is planned.
    pub const fn new(bounds: DisplayBounds) -> Self {
        Self {
            bounds,
            sample_interval_ms: DEFAULT_SAMPLE_INTERVAL_MS,
            max_samples: DEFAULT_MAX_SAMPLES,
        }
    }

    /// Override the sampling interval in milliseconds. Zero is clamped to 1.
    pub const fn with_sample_interval_ms(mut self, interval_ms: u32) -> Self {
        self.sample_interval_ms = if interval_ms == 0 { 1 } else { interval_ms };
        self
    }

    /// Override the maximum samples per plan. Values below 2 are clamped to 2
    /// because every gesture needs at least a down and an up sample.
    pub const fn with_max_samples(mut self, max_samples: usize) -> Self {
        self.max_samples = if max_samples < 2 { 2 } else { max_samples };
        self
    }

    pub const fn bounds(&self) -> DisplayBounds {
        self.bounds
    }

    pub const fn sample_interval_ms(&self) -> u32 {
        self.sample_interval_ms
    }

    pub const fn max_samples(&self) -> usize {
        self.max_samples
    }

    /// Plan a tap: `Down` at `t=0`, `Up` at `t=duration` (default 50 ms),
    /// stationary at `(x, y)` with pointer id `0`.
    pub fn plan_tap(&self, request: &TapRequest) -> InputResult<GesturePlan> {
        self.check_bounds()?;
        validate_coordinate(self.bounds, request.x, request.y, "tap point")?;
        let duration = request.duration_ms.unwrap_or(DEFAULT_TAP_DURATION_MS);
        if duration == 0 {
            return Err(InputError::InvalidDuration(
                "tap duration_ms must be at least 1 ms (use None for the default 50 ms)"
                    .to_string(),
            ));
        }
        self.require_samples(2)?;
        let samples = vec![
            sample(0, request.x, request.y, 0, PointerAction::Down),
            sample(
                0,
                request.x,
                request.y,
                u64::from(duration),
                PointerAction::Up,
            ),
        ];
        Ok(GesturePlan {
            duration_ms: u64::from(duration),
            samples,
            description: format!("tap at ({}, {}) for {}ms", request.x, request.y, duration),
        })
    }

    /// Plan a long press: stationary `Down` at `t=0` and `Up` at
    /// `t=duration_ms`, centered on `(x, y)` with pointer id `0`.
    pub fn plan_long_press(&self, request: &LongPressRequest) -> InputResult<GesturePlan> {
        self.check_bounds()?;
        validate_coordinate(self.bounds, request.x, request.y, "long press point")?;
        if request.duration_ms == 0 {
            return Err(InputError::InvalidDuration(
                "long press duration_ms must be at least 1 ms".to_string(),
            ));
        }
        self.require_samples(2)?;
        let duration = u64::from(request.duration_ms);
        let samples = vec![
            sample(0, request.x, request.y, 0, PointerAction::Down),
            sample(0, request.x, request.y, duration, PointerAction::Up),
        ];
        Ok(GesturePlan {
            duration_ms: duration,
            samples,
            description: format!(
                "long_press at ({}, {}) for {}ms",
                request.x, request.y, request.duration_ms
            ),
        })
    }

    /// Plan a swipe from `(from_x, from_y)` to `(to_x, to_y)`.
    ///
    /// If `waypoints` are present the path is `from -> waypoints... -> to`,
    /// interpolated by cumulative arc length so sample spacing follows the
    /// path at constant speed. Pointer id is `0`. `duration_ms` must be at
    /// least 1 ms.
    pub fn plan_swipe(&self, request: &SwipeRequest) -> InputResult<GesturePlan> {
        self.check_bounds()?;
        validate_coordinate(self.bounds, request.from_x, request.from_y, "swipe start")?;
        validate_coordinate(self.bounds, request.to_x, request.to_y, "swipe end")?;
        for (index, waypoint) in request.waypoints.iter().enumerate() {
            validate_coordinate(
                self.bounds,
                waypoint.x,
                waypoint.y,
                &format!("swipe waypoint {index}"),
            )?;
        }
        if request.duration_ms == 0 {
            return Err(InputError::InvalidDuration(
                "swipe duration_ms must be at least 1 ms".to_string(),
            ));
        }
        self.require_samples(2)?;

        let mut points = Vec::with_capacity(request.waypoints.len() + 2);
        points.push((request.from_x, request.from_y));
        for waypoint in &request.waypoints {
            points.push((waypoint.x, waypoint.y));
        }
        points.push((request.to_x, request.to_y));
        let polyline = Polyline::new(points);

        let duration = u64::from(request.duration_ms);
        let ideal_moves = self.ideal_steps(duration).saturating_sub(1);
        let move_budget = (self.max_samples - 2) as u64;
        let moves = ideal_moves.min(move_budget) as usize;
        let segments = (moves + 1) as u64;

        let mut samples = Vec::with_capacity(moves + 2);
        samples.push(sample(
            0,
            request.from_x,
            request.from_y,
            0,
            PointerAction::Down,
        ));
        for k in 1..=moves {
            let fraction = k as f64 / segments as f64;
            let (x, y) = polyline.position_at(fraction);
            let time_ms = scaled_offset(duration, k as u64, segments);
            samples.push(sample(0, x, y, time_ms, PointerAction::Move));
        }
        samples.push(sample(
            0,
            request.to_x,
            request.to_y,
            duration,
            PointerAction::Up,
        ));

        Ok(GesturePlan {
            duration_ms: duration,
            samples,
            description: format!(
                "swipe ({}, {}) -> ({}, {}) in {}ms{}",
                request.from_x,
                request.from_y,
                request.to_x,
                request.to_y,
                request.duration_ms,
                waypoint_suffix(request.waypoints.len())
            ),
        })
    }

    /// Plan a drag: `Down` at the start, optional `hold_ms` stationary, a
    /// linear move over `duration_ms` (with an arrival `Move` at the target),
    /// optional `release_hold_ms` stationary at the target, then `Up`.
    ///
    /// `duration_ms` must be at least 1 ms; the two holds may be zero. If
    /// `release_hold_ms` is zero the arrival `Move` and `Up` share a timestamp
    /// and are ordered `Move` before `Up`. Pointer id is `0`.
    pub fn plan_drag(&self, request: &DragRequest) -> InputResult<GesturePlan> {
        self.check_bounds()?;
        validate_coordinate(self.bounds, request.from_x, request.from_y, "drag start")?;
        validate_coordinate(self.bounds, request.to_x, request.to_y, "drag target")?;
        if request.duration_ms == 0 {
            return Err(InputError::InvalidDuration(
                "drag duration_ms must be at least 1 ms".to_string(),
            ));
        }
        // Mandatory: Down, arrival Move, Up.
        self.require_samples(3)?;

        let hold = u64::from(request.hold_ms);
        let duration = u64::from(request.duration_ms);
        let release_hold = u64::from(request.release_hold_ms);
        let arrival_time = hold + duration;
        let end_time = arrival_time + release_hold;

        let ideal_intermediate = self.ideal_steps(duration).saturating_sub(1);
        let intermediate_budget = (self.max_samples - 3) as u64;
        let intermediate = ideal_intermediate.min(intermediate_budget) as usize;
        let segments = (intermediate + 1) as u64;

        let mut samples = Vec::with_capacity(intermediate + 3);
        samples.push(sample(
            0,
            request.from_x,
            request.from_y,
            0,
            PointerAction::Down,
        ));
        for k in 1..=intermediate {
            let fraction = k as f64 / segments as f64;
            let x = interpolate(request.from_x, request.to_x, fraction);
            let y = interpolate(request.from_y, request.to_y, fraction);
            let time_ms = hold + scaled_offset(duration, k as u64, segments);
            samples.push(sample(0, x, y, time_ms, PointerAction::Move));
        }
        samples.push(sample(
            0,
            request.to_x,
            request.to_y,
            arrival_time,
            PointerAction::Move,
        ));
        samples.push(sample(
            0,
            request.to_x,
            request.to_y,
            end_time,
            PointerAction::Up,
        ));

        Ok(GesturePlan {
            duration_ms: end_time,
            samples,
            description: format!(
                "drag ({}, {}) -> ({}, {}) hold {}ms move {}ms release-hold {}ms",
                request.from_x,
                request.from_y,
                request.to_x,
                request.to_y,
                request.hold_ms,
                request.duration_ms,
                request.release_hold_ms
            ),
        })
    }

    /// Plan a multi-touch gesture composed of simultaneous strokes.
    ///
    /// Each stroke starts at its own `pointer_id`'s `Down` at
    /// `start_delay_ms`, follows its polyline over `duration_ms`, and emits
    /// `Up` at `start_delay_ms + duration_ms`. A stroke with one point is a
    /// stationary press/hold at that point (`Down` at start, `Up` at end, no
    /// intermediate moves). Pointer ids must be unique; a
    /// duplicate is rejected with [`InputError::DuplicatePointerId`]. The
    /// plan's `duration_ms` is the latest stroke end time.
    ///
    /// Sample throttling across strokes is deterministic: when the sum of
    /// ideal intermediate moves exceeds the remaining cap, each stroke gets
    /// `floor(ideal_i * budget / total_ideal)` moves, preserving relative
    /// sampling density.
    pub fn plan_multi_touch(&self, request: &MultiTouchRequest) -> InputResult<GesturePlan> {
        self.check_bounds()?;
        if request.strokes.is_empty() {
            return Err(InputError::InvalidStroke(
                "multi_touch requires at least one stroke".to_string(),
            ));
        }

        let mut seen_ids = BTreeSet::new();
        for stroke in &request.strokes {
            validate_stroke(self.bounds, stroke)?;
            if !seen_ids.insert(stroke.pointer_id) {
                return Err(InputError::DuplicatePointerId(stroke.pointer_id));
            }
        }

        let mandatory = request
            .strokes
            .len()
            .checked_mul(2)
            .ok_or(InputError::TooManySamples {
                required: usize::MAX,
                limit: self.max_samples,
            })?;
        self.require_samples(mandatory)?;
        let move_budget = (self.max_samples - mandatory) as u64;

        let ideal_moves: Vec<u64> = request
            .strokes
            .iter()
            .map(|stroke| {
                // A single-point stroke is a stationary hold: Down and Up only.
                if stroke.points.len() <= 1 {
                    0
                } else {
                    self.ideal_steps(u64::from(stroke.duration_ms))
                        .saturating_sub(1)
                }
            })
            .collect();
        let total_ideal = ideal_moves
            .iter()
            .fold(0u64, |acc, &moves| acc.saturating_add(moves));

        let allocated_moves: Vec<usize> = if total_ideal <= move_budget {
            ideal_moves.iter().map(|&moves| moves as usize).collect()
        } else {
            ideal_moves
                .iter()
                .map(|&moves| {
                    let scaled =
                        (u128::from(moves) * u128::from(move_budget)) / u128::from(total_ideal);
                    scaled as usize
                })
                .collect()
        };

        let total_allocated: usize = allocated_moves.iter().sum();
        let mut samples = Vec::with_capacity(mandatory + total_allocated);
        let mut end_time = 0u64;

        for (stroke, moves) in request.strokes.iter().zip(allocated_moves) {
            let start = u64::from(stroke.start_delay_ms);
            let duration = u64::from(stroke.duration_ms);
            let stroke_end = start + duration;
            end_time = end_time.max(stroke_end);

            let first = stroke.points[0];
            let last = stroke.points[stroke.points.len() - 1];
            samples.push(sample(
                stroke.pointer_id,
                first.x,
                first.y,
                start,
                PointerAction::Down,
            ));
            if moves > 0 {
                let polyline =
                    Polyline::new(stroke.points.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>());
                let segments = (moves + 1) as u64;
                for k in 1..=moves {
                    let fraction = k as f64 / segments as f64;
                    let (x, y) = polyline.position_at(fraction);
                    let time_ms = start + scaled_offset(duration, k as u64, segments);
                    samples.push(sample(
                        stroke.pointer_id,
                        x,
                        y,
                        time_ms,
                        PointerAction::Move,
                    ));
                }
            }
            samples.push(sample(
                stroke.pointer_id,
                last.x,
                last.y,
                stroke_end,
                PointerAction::Up,
            ));
        }

        sort_samples(&mut samples);

        Ok(GesturePlan {
            duration_ms: end_time,
            samples,
            description: format!(
                "multi_touch with {} stroke(s) over {}ms",
                request.strokes.len(),
                end_time
            ),
        })
    }

    fn check_bounds(&self) -> InputResult<()> {
        self.bounds.validate()
    }

    fn require_samples(&self, required: usize) -> InputResult<()> {
        if required > self.max_samples {
            return Err(InputError::TooManySamples {
                required,
                limit: self.max_samples,
            });
        }
        Ok(())
    }

    fn ideal_steps(&self, duration_ms: u64) -> u64 {
        duration_ms
            .div_ceil(u64::from(self.sample_interval_ms))
            .max(1)
    }
}

/// Validate a single coordinate pair against the inclusive display bounds.
///
/// Rejects NaN, infinities, negative coordinates, and coordinates strictly
/// greater than `width` or `height`.
pub fn validate_coordinate(
    bounds: DisplayBounds,
    x: f32,
    y: f32,
    context: &str,
) -> InputResult<()> {
    bounds.validate()?;
    if !x.is_finite() || !y.is_finite() {
        return Err(InputError::InvalidCoordinate(format!(
            "{context}: coordinates must be finite (got x={x}, y={y})"
        )));
    }
    let max_x = bounds.width as f32;
    let max_y = bounds.height as f32;
    if x < 0.0 || y < 0.0 || x > max_x || y > max_y {
        return Err(InputError::InvalidCoordinate(format!(
            "{context}: point ({x}, {y}) is outside display bounds 0..={max_x} x 0..={max_y} (right/bottom edges inclusive)"
        )));
    }
    Ok(())
}

fn validate_stroke(bounds: DisplayBounds, stroke: &TouchStroke) -> InputResult<()> {
    if stroke.points.is_empty() {
        return Err(InputError::InvalidStroke(format!(
            "stroke for pointer {} must contain at least one point",
            stroke.pointer_id
        )));
    }
    if stroke.duration_ms == 0 {
        return Err(InputError::InvalidDuration(format!(
            "stroke for pointer {} duration_ms must be at least 1 ms",
            stroke.pointer_id
        )));
    }
    for (index, point) in stroke.points.iter().enumerate() {
        validate_coordinate(
            bounds,
            point.x,
            point.y,
            &format!("stroke {} point {index}", stroke.pointer_id),
        )?;
    }
    Ok(())
}

fn sample(pointer_id: u32, x: f32, y: f32, time_ms: u64, action: PointerAction) -> PointerSample {
    PointerSample {
        pointer_id,
        x,
        y,
        time_ms,
        action,
    }
}

/// Deterministic global ordering: timestamp, then pointer id, then
/// `Down < Move < Up`.
fn sort_samples(samples: &mut [PointerSample]) {
    samples.sort_by_key(|s| (s.time_ms, s.pointer_id, s.action.order_rank()));
}

/// Integer time offset `duration_ms * index / segments`, computed in `u128`
/// to avoid overflow.
fn scaled_offset(duration_ms: u64, index: u64, segments: u64) -> u64 {
    if segments == 0 {
        return 0;
    }
    ((u128::from(duration_ms) * u128::from(index)) / u128::from(segments)) as u64
}

fn interpolate(from: f32, to: f32, fraction: f64) -> f32 {
    (f64::from(from) + (f64::from(to) - f64::from(from)) * fraction) as f32
}

fn waypoint_suffix(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!(" via {count} waypoint(s)")
    }
}

/// Piecewise-linear path with cumulative arc-length lookup.
struct Polyline {
    points: Vec<(f32, f32)>,
    cumulative: Vec<f64>,
    total: f64,
}

impl Polyline {
    fn new(points: Vec<(f32, f32)>) -> Self {
        let mut cumulative = Vec::with_capacity(points.len());
        let mut total = 0.0f64;
        if let Some(&(first_x, first_y)) = points.first() {
            cumulative.push(0.0);
            let mut prev_x = f64::from(first_x);
            let mut prev_y = f64::from(first_y);
            for &(x, y) in points.iter().skip(1) {
                let dx = f64::from(x) - prev_x;
                let dy = f64::from(y) - prev_y;
                total += (dx * dx + dy * dy).sqrt();
                cumulative.push(total);
                prev_x = f64::from(x);
                prev_y = f64::from(y);
            }
        }
        Self {
            points,
            cumulative,
            total,
        }
    }

    fn position_at(&self, fraction: f64) -> (f32, f32) {
        let first = match self.points.first() {
            Some(&p) => p,
            None => return (0.0, 0.0),
        };
        let last = self.points.last().copied().unwrap_or(first);
        if fraction <= 0.0 || self.total <= 0.0 {
            return first;
        }
        if fraction >= 1.0 {
            return last;
        }
        let target = self.total * fraction;
        // First index with cumulative length > target; the containing segment
        // starts one index earlier. Intermediate samples only use (0, 1).
        let upper = self.cumulative.partition_point(|&c| c <= target);
        let segment = upper.saturating_sub(1).min(self.points.len() - 1);
        let (x0, y0) = match self.points.get(segment).copied() {
            Some(p) => p,
            None => return last,
        };
        let (x1, y1) = self.points.get(segment + 1).copied().unwrap_or(last);
        let start_len = self.cumulative.get(segment).copied().unwrap_or(0.0);
        let end_len = self
            .cumulative
            .get(segment + 1)
            .copied()
            .unwrap_or(self.total);
        let segment_len = end_len - start_len;
        let local = if segment_len > 0.0 {
            ((target - start_len) / segment_len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let x = f64::from(x0) + (f64::from(x1) - f64::from(x0)) * local;
        let y = f64::from(y0) + (f64::from(y1) - f64::from(y0)) * local;
        (x as f32, y as f32)
    }
}
