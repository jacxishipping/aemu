//! Core public types shared by planners and key/text helpers.

use std::fmt;

/// Display size in logical pixels.
///
/// Coordinate validation treats display bounds as **inclusive** on the far
/// edges: valid points satisfy `0 <= x <= width` and `0 <= y <= height`. This
/// matches Android's coordinate model where the right/bottom edge pixel sits at
/// index `width - 1` / `height - 1`, while permitting an injection point exactly
/// at the edge of the panel. Both dimensions must be non-zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayBounds {
    pub width: u32,
    pub height: u32,
}

impl DisplayBounds {
    /// Construct bounds; does not validate (use [`DisplayBounds::validate`]).
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Reject zero-sized displays.
    pub fn validate(&self) -> crate::InputResult<()> {
        if self.width == 0 || self.height == 0 {
            return Err(crate::InputError::InvalidBounds(format!(
                "display bounds must have non-zero width and height (got {}x{})",
                self.width, self.height
            )));
        }
        Ok(())
    }
}

impl fmt::Display for DisplayBounds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// Phase of a single pointer event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PointerAction {
    /// Pointer touched down.
    Down,
    /// Pointer moved while down.
    Move,
    /// Pointer lifted.
    Up,
}

impl PointerAction {
    /// Deterministic tie-break rank used when sorting samples with equal
    /// timestamps and pointer ids: `Down < Move < Up`.
    pub const fn order_rank(self) -> u8 {
        match self {
            PointerAction::Down => 0,
            PointerAction::Move => 1,
            PointerAction::Up => 2,
        }
    }
}

impl fmt::Display for PointerAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            PointerAction::Down => "DOWN",
            PointerAction::Move => "MOVE",
            PointerAction::Up => "UP",
        };
        f.write_str(s)
    }
}

/// One pointer sample in a gesture plan. `time_ms` is relative to gesture
/// start and is monotonically nondecreasing in the plan's stored order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerSample {
    pub pointer_id: u32,
    pub x: f32,
    pub y: f32,
    pub time_ms: u64,
    pub action: PointerAction,
}

/// A fully resolved, deterministic gesture ready to be injected.
///
/// `samples` are globally sorted by `(time_ms, pointer_id, action)` with
/// `Down < Move < Up`; `duration_ms` equals the latest sample timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct GesturePlan {
    pub duration_ms: u64,
    pub samples: Vec<PointerSample>,
    pub description: String,
}

impl GesturePlan {
    /// Verify the plan's internal invariants: non-empty, globally sorted with
    /// deterministic ties, per-pointer monotonic timestamps, valid coordinates
    /// within `bounds`, `duration_ms` equal to the final timestamp, and
    /// times/flows consistent per pointer (`Down` first, `Up` last).
    pub fn check_invariants(&self, bounds: DisplayBounds) -> Result<(), String> {
        if self.samples.is_empty() {
            return Err("plan has no samples".to_string());
        }
        let mut prev_key: Option<(u64, u32, u8)> = None;
        let mut last_time_by_pointer: std::collections::BTreeMap<u32, u64> =
            std::collections::BTreeMap::new();
        let mut down_seen: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let mut up_seen: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();

        for s in &self.samples {
            let key = (s.time_ms, s.pointer_id, s.action.order_rank());
            if let Some(prev) = prev_key
                && key < prev
            {
                return Err(format!(
                    "samples out of deterministic order at t={} pointer={}",
                    s.time_ms, s.pointer_id
                ));
            }
            prev_key = Some(key);

            if let Some(&last) = last_time_by_pointer.get(&s.pointer_id)
                && s.time_ms < last
            {
                return Err(format!(
                    "pointer {} time went backwards: {} < {}",
                    s.pointer_id, s.time_ms, last
                ));
            }
            last_time_by_pointer.insert(s.pointer_id, s.time_ms);

            if !s.x.is_finite() || !s.y.is_finite() {
                return Err(format!("non-finite coordinate at t={}", s.time_ms));
            }
            if s.x < 0.0 || s.y < 0.0 || s.x > bounds.width as f32 || s.y > bounds.height as f32 {
                return Err(format!(
                    "coordinate ({}, {}) outside display bounds {}",
                    s.x, s.y, bounds
                ));
            }

            match s.action {
                PointerAction::Down => {
                    if !down_seen.insert(s.pointer_id) || up_seen.contains(&s.pointer_id) {
                        return Err(format!("pointer {} has duplicate/late Down", s.pointer_id));
                    }
                }
                PointerAction::Move => {
                    if !down_seen.contains(&s.pointer_id) || up_seen.contains(&s.pointer_id) {
                        return Err(format!("pointer {} Move outside Down..Up", s.pointer_id));
                    }
                }
                PointerAction::Up => {
                    if !down_seen.contains(&s.pointer_id) || !up_seen.insert(s.pointer_id) {
                        return Err(format!(
                            "pointer {} Up without matching Down/duplicate Up",
                            s.pointer_id
                        ));
                    }
                }
            }
        }

        let last_ts = self.samples.last().map(|s| s.time_ms).unwrap_or_default();
        if self.duration_ms != last_ts {
            return Err(format!(
                "duration_ms {} does not match last sample time {}",
                self.duration_ms, last_ts
            ));
        }

        // Every pointer that went down must also have gone up.
        for id in &down_seen {
            if !up_seen.contains(id) {
                return Err(format!("pointer {id} never received Up"));
            }
        }
        Ok(())
    }
}
