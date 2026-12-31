use std::collections::BTreeMap;

use aemu_core::{
    DragRequest, LongPressRequest, MultiTouchRequest, Point, SwipeRequest, TapRequest, TouchStroke,
};
use aemu_input::{
    DEFAULT_MAX_SAMPLES, DisplayBounds, GesturePlan, GesturePlanner, InputError, PointerAction,
    PointerSample,
};

const BOUNDS: DisplayBounds = DisplayBounds {
    width: 1080,
    height: 2400,
};

fn planner() -> GesturePlanner {
    GesturePlanner::new(BOUNDS)
}

fn assert_valid(plan: &GesturePlan, bounds: DisplayBounds) {
    plan.check_invariants(bounds)
        .unwrap_or_else(|err| panic!("plan invariant failed: {err}\nplan: {plan:#?}"));
    assert!(!plan.samples.is_empty());
    assert!(!plan.description.is_empty());
    assert_eq!(plan.duration_ms, plan.samples.last().unwrap().time_ms);
    // Global timestamp order is nondecreasing.
    for pair in plan.samples.windows(2) {
        assert!(pair[0].time_ms <= pair[1].time_ms);
    }
    // Every pointer is monotonically nondecreasing on its own.
    let mut last: BTreeMap<u32, u64> = BTreeMap::new();
    for s in &plan.samples {
        if let Some(prev) = last.insert(s.pointer_id, s.time_ms) {
            assert!(
                s.time_ms >= prev,
                "time went backwards for pointer {}",
                s.pointer_id
            );
        }
    }
}

fn actions(plan: &GesturePlan) -> Vec<PointerAction> {
    plan.samples.iter().map(|s| s.action).collect()
}

fn find(plan: &GesturePlan, pointer_id: u32, time_ms: u64, action: PointerAction) -> PointerSample {
    plan.samples
        .iter()
        .copied()
        .find(|s| s.pointer_id == pointer_id && s.time_ms == time_ms && s.action == action)
        .unwrap_or_else(|| {
            panic!("missing sample pointer={pointer_id} t={time_ms} action={action:?}\n{plan:#?}")
        })
}

// ---------------------------------------------------------------- tap

#[test]
fn tap_default_press_is_50ms() {
    let plan = planner()
        .plan_tap(&TapRequest {
            x: 540.0,
            y: 1200.0,
            duration_ms: None,
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.duration_ms, 50);
    assert_eq!(plan.samples.len(), 2);
    assert_eq!(
        plan.samples[0],
        PointerSample {
            pointer_id: 0,
            x: 540.0,
            y: 1200.0,
            time_ms: 0,
            action: PointerAction::Down,
        }
    );
    assert_eq!(
        plan.samples[1],
        PointerSample {
            pointer_id: 0,
            x: 540.0,
            y: 1200.0,
            time_ms: 50,
            action: PointerAction::Up,
        }
    );
    assert_eq!(actions(&plan), vec![PointerAction::Down, PointerAction::Up]);
}

#[test]
fn tap_explicit_duration() {
    let plan = planner()
        .plan_tap(&TapRequest {
            x: 1.5,
            y: 2.5,
            duration_ms: Some(120),
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.duration_ms, 120);
    assert_eq!(actions(&plan), vec![PointerAction::Down, PointerAction::Up]);
    assert_eq!(plan.samples[0].time_ms, 0);
    assert_eq!(plan.samples[1].time_ms, 120);
    assert!(plan.description.contains("tap"));
}

#[test]
fn tap_zero_duration_rejected() {
    let err = planner()
        .plan_tap(&TapRequest {
            x: 10.0,
            y: 10.0,
            duration_ms: Some(0),
        })
        .unwrap_err();
    assert!(matches!(err, InputError::InvalidDuration(_)), "got {err:?}");
}

#[test]
fn tap_coordinate_validation() {
    let p = planner();
    // NaN and infinities.
    for (x, y) in [
        (f32::NAN, 10.0),
        (10.0, f32::NAN),
        (f32::INFINITY, 10.0),
        (10.0, f32::NEG_INFINITY),
    ] {
        let err = p
            .plan_tap(&TapRequest {
                x,
                y,
                duration_ms: None,
            })
            .unwrap_err();
        assert!(
            matches!(err, InputError::InvalidCoordinate(_)),
            "got {err:?}"
        );
    }
    // Outside display.
    for (x, y) in [
        (-0.01, 10.0),
        (10.0, -0.01),
        (1080.01, 10.0),
        (10.0, 2400.01),
        (f32::MAX, 0.0),
    ] {
        let err = p
            .plan_tap(&TapRequest {
                x,
                y,
                duration_ms: None,
            })
            .unwrap_err();
        assert!(
            matches!(err, InputError::InvalidCoordinate(_)),
            "got {err:?}"
        );
    }
}

#[test]
fn bounds_are_inclusive_on_right_and_bottom_edges() {
    let p = planner();
    for (x, y) in [
        (0.0, 0.0),
        (1080.0, 0.0),
        (0.0, 2400.0),
        (1080.0, 2400.0),
        (1080.0, 1200.0),
        (540.0, 2400.0),
    ] {
        let plan = p
            .plan_tap(&TapRequest {
                x,
                y,
                duration_ms: Some(10),
            })
            .unwrap();
        assert_valid(&plan, BOUNDS);
        assert_eq!((plan.samples[0].x, plan.samples[0].y), (x, y));
    }
    // Just past the edges are rejected.
    assert!(
        p.plan_tap(&TapRequest {
            x: 1080.01,
            y: 0.0,
            duration_ms: None,
        })
        .is_err()
    );
    assert!(
        p.plan_tap(&TapRequest {
            x: 0.0,
            y: 2400.01,
            duration_ms: None,
        })
        .is_err()
    );
}

#[test]
fn zero_sized_display_bounds_rejected() {
    for bounds in [
        DisplayBounds {
            width: 0,
            height: 100,
        },
        DisplayBounds {
            width: 100,
            height: 0,
        },
        DisplayBounds {
            width: 0,
            height: 0,
        },
    ] {
        let err = GesturePlanner::new(bounds)
            .plan_tap(&TapRequest {
                x: 0.0,
                y: 0.0,
                duration_ms: None,
            })
            .unwrap_err();
        assert!(matches!(err, InputError::InvalidBounds(_)), "got {err:?}");
    }
}

// ---------------------------------------------------------------- swipe

#[test]
fn swipe_linear_interpolation_and_up_event() {
    let plan = planner()
        .plan_swipe(&SwipeRequest {
            from_x: 100.0,
            from_y: 200.0,
            to_x: 900.0,
            to_y: 2200.0,
            duration_ms: 160,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.duration_ms, 160);
    // 160 / 16 = 10 segments -> 9 move samples plus Down and Up = 11.
    assert_eq!(plan.samples.len(), 11);
    assert_eq!(plan.samples[0].action, PointerAction::Down);
    assert_eq!(plan.samples[0].time_ms, 0);
    assert_eq!((plan.samples[0].x, plan.samples[0].y), (100.0, 200.0));
    let last = plan.samples.last().unwrap();
    assert_eq!(last.action, PointerAction::Up);
    assert_eq!(last.time_ms, 160);
    assert_eq!((last.x, last.y), (900.0, 2200.0));

    for k in 1..=9u32 {
        let t = u64::from(k) * 16;
        let sample = find(&plan, 0, t, PointerAction::Move);
        let fraction = t as f64 / 160.0;
        let expected_x = 100.0 + 800.0 * fraction;
        let expected_y = 200.0 + 2000.0 * fraction;
        assert!(
            (f64::from(sample.x) - expected_x).abs() < 1e-3,
            "x at t={t}"
        );
        assert!(
            (f64::from(sample.y) - expected_y).abs() < 1e-3,
            "y at t={t}"
        );
    }
    assert!(plan.samples.iter().all(|s| s.pointer_id == 0));
}

#[test]
fn swipe_is_deterministic_across_runs() {
    let req = SwipeRequest {
        from_x: 12.5,
        from_y: 34.25,
        to_x: 700.75,
        to_y: 1500.0,
        duration_ms: 333,
        waypoints: vec![Point::new(300.0, 600.0), Point::new(500.0, 900.0)],
    };
    let p = planner();
    let a = p.plan_swipe(&req).unwrap();
    let b = p.plan_swipe(&req).unwrap();
    assert_eq!(a, b);
    assert_valid(&a, BOUNDS);
}

#[test]
fn swipe_with_waypoints_follows_polyline() {
    // Symmetric V: (0,0) -> (50,100) -> (100,0), each leg sqrt(12500).
    let plan = planner()
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 0.0,
            duration_ms: 160,
            waypoints: vec![Point::new(50.0, 100.0)],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    // Midpoint in arc length is the waypoint itself.
    let mid = find(&plan, 0, 80, PointerAction::Move);
    assert!((mid.x - 50.0).abs() < 1e-3, "x={}", mid.x);
    assert!((mid.y - 100.0).abs() < 1e-3, "y={}", mid.y);
    // At 2/10 of the duration the arc length is 40% of the first leg.
    let fifth = find(&plan, 0, 32, PointerAction::Move);
    assert!((fifth.x - 20.0).abs() < 1e-3, "x={}", fifth.x);
    assert!((fifth.y - 40.0).abs() < 1e-3, "y={}", fifth.y);
    // At 3/10 it is 60% of the first leg.
    let third = find(&plan, 0, 48, PointerAction::Move);
    assert!((third.x - 30.0).abs() < 1e-3, "x={}", third.x);
    assert!((third.y - 60.0).abs() < 1e-3, "y={}", third.y);
    // Path stays at or below y=0 outside the waypoint spike? y grows to 100.
    assert!(
        plan.samples
            .iter()
            .all(|s| s.y >= -1e-3 && s.y <= 100.0 + 1e-3)
    );
    assert!(plan.description.contains("waypoint"));
}

#[test]
fn swipe_waypoints_at_display_bounds_are_validated() {
    let p = planner();
    let ok = p
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 1080.0,
            to_y: 2400.0,
            duration_ms: 100,
            waypoints: vec![Point::new(1080.0, 0.0), Point::new(0.0, 2400.0)],
        })
        .unwrap();
    assert_valid(&ok, BOUNDS);

    let bad = p
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 100.0,
            duration_ms: 100,
            waypoints: vec![Point::new(50.0, 2400.5)],
        })
        .unwrap_err();
    assert!(
        matches!(bad, InputError::InvalidCoordinate(_)),
        "got {bad:?}"
    );
}

#[test]
fn swipe_very_short_duration_emits_down_and_up_only() {
    let plan = planner()
        .plan_swipe(&SwipeRequest {
            from_x: 10.0,
            from_y: 10.0,
            to_x: 20.0,
            to_y: 20.0,
            duration_ms: 5,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.samples.len(), 2);
    assert_eq!(actions(&plan), vec![PointerAction::Down, PointerAction::Up]);
    assert_eq!(plan.samples[1].time_ms, 5);
    assert_eq!(plan.duration_ms, 5);
}

#[test]
fn swipe_zero_duration_rejected() {
    let err = planner()
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 100.0,
            duration_ms: 0,
            waypoints: vec![],
        })
        .unwrap_err();
    assert!(matches!(err, InputError::InvalidDuration(_)), "got {err:?}");
}

#[test]
fn swipe_zero_length_path_is_allowed() {
    let plan = planner()
        .plan_swipe(&SwipeRequest {
            from_x: 42.0,
            from_y: 43.0,
            to_x: 42.0,
            to_y: 43.0,
            duration_ms: 64,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert!(plan.samples.iter().all(|s| s.x == 42.0 && s.y == 43.0));
}

#[test]
fn swipe_validates_start_and_end() {
    let p = planner();
    for (from_x, from_y, to_x, to_y) in [
        (f32::NAN, 0.0, 10.0, 10.0),
        (0.0, f32::INFINITY, 10.0, 10.0),
        (-1.0, 0.0, 10.0, 10.0),
        (0.0, 0.0, 1081.0, 10.0),
        (0.0, 0.0, 10.0, 2401.0),
    ] {
        let err = p
            .plan_swipe(&SwipeRequest {
                from_x,
                from_y,
                to_x,
                to_y,
                duration_ms: 100,
                waypoints: vec![],
            })
            .unwrap_err();
        assert!(
            matches!(err, InputError::InvalidCoordinate(_)),
            "got {err:?}"
        );
    }
}

// ---------------------------------------------------------------- long press

#[test]
fn long_press_holds_centered() {
    let plan = planner()
        .plan_long_press(&LongPressRequest {
            x: 321.5,
            y: 654.25,
            duration_ms: LongPressRequest::DEFAULT_DURATION_MS,
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.duration_ms, 800);
    assert_eq!(plan.samples.len(), 2);
    assert_eq!(actions(&plan), vec![PointerAction::Down, PointerAction::Up]);
    for s in &plan.samples {
        assert_eq!(s.pointer_id, 0);
        assert_eq!((s.x, s.y), (321.5, 654.25));
    }
    assert_eq!(plan.samples[0].time_ms, 0);
    assert_eq!(plan.samples[1].time_ms, 800);
    assert!(plan.description.contains("long_press"));
}

#[test]
fn long_press_zero_duration_and_bad_coordinates() {
    let p = planner();
    let err = p
        .plan_long_press(&LongPressRequest {
            x: 10.0,
            y: 10.0,
            duration_ms: 0,
        })
        .unwrap_err();
    assert!(matches!(err, InputError::InvalidDuration(_)), "got {err:?}");

    for (x, y) in [
        (f32::NAN, 0.0),
        (0.0, f32::NEG_INFINITY),
        (2000.0, 10.0),
        (10.0, -5.0),
    ] {
        let err = p
            .plan_long_press(&LongPressRequest {
                x,
                y,
                duration_ms: 800,
            })
            .unwrap_err();
        assert!(
            matches!(err, InputError::InvalidCoordinate(_)),
            "got {err:?}"
        );
    }
}

// ---------------------------------------------------------------- drag

#[test]
fn drag_holds_then_moves_then_holds_before_release() {
    let plan = planner()
        .plan_drag(&DragRequest {
            from_x: 10.0,
            from_y: 10.0,
            to_x: 110.0,
            to_y: 10.0,
            hold_ms: 100,
            duration_ms: 160,
            release_hold_ms: 50,
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);

    // 160 / 16 = 10 segments -> 9 intermediate moves + arrival move + Down + Up.
    assert_eq!(plan.samples.len(), 12);
    assert_eq!(plan.duration_ms, 310);
    assert_eq!(actions(&plan)[0], PointerAction::Down);
    assert_eq!(plan.samples[1].time_ms, 116); // hold 100 + first step of 10 segments
    assert!(plan.samples.windows(2).all(|w| w[0].time_ms < w[1].time_ms));

    // During the initial hold only the Down exists at the start point.
    let down = find(&plan, 0, 0, PointerAction::Down);
    assert_eq!((down.x, down.y), (10.0, 10.0));

    // Intermediate moves are linear in x and shifted by hold_ms.
    for k in 1..=9u32 {
        let t = 100 + u64::from(k) * 16;
        let s = find(&plan, 0, t, PointerAction::Move);
        let expected_x = 10.0 + 100.0 * (f64::from(k) / 10.0);
        assert!((f64::from(s.x) - expected_x).abs() < 1e-3, "x at t={t}");
        assert!((s.y - 10.0).abs() < 1e-4);
    }

    // Arrival move at hold + duration, still before release hold ends.
    let arrival = find(&plan, 0, 260, PointerAction::Move);
    assert_eq!((arrival.x, arrival.y), (110.0, 10.0));
    let up = find(&plan, 0, 310, PointerAction::Up);
    assert_eq!((up.x, up.y), (110.0, 10.0));
    assert_eq!(plan.samples.last().unwrap().action, PointerAction::Up);

    // No sample occurs strictly between arrival and release.
    assert!(
        plan.samples
            .iter()
            .all(|s| s.time_ms <= 260 || s.time_ms == 310)
    );
}

#[test]
fn drag_zero_release_hold_orders_move_before_up_at_same_time() {
    let plan = planner()
        .plan_drag(&DragRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 80.0,
            to_y: 0.0,
            hold_ms: 0,
            duration_ms: 80,
            release_hold_ms: 0,
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.duration_ms, 80);
    // Last two: arrival Move at 80 then Up at 80.
    let n = plan.samples.len();
    assert_eq!(
        (plan.samples[n - 2].action, plan.samples[n - 2].time_ms),
        (PointerAction::Move, 80)
    );
    assert_eq!(
        (plan.samples[n - 1].action, plan.samples[n - 1].time_ms),
        (PointerAction::Up, 80)
    );
    assert!(plan.samples[n - 2].action.order_rank() < plan.samples[n - 1].action.order_rank());
}

#[test]
fn drag_zero_holds_is_full_speed_move() {
    let plan = planner()
        .plan_drag(&DragRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 160.0,
            to_y: 0.0,
            hold_ms: 0,
            duration_ms: 160,
            release_hold_ms: 0,
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    // Down + 9 intermediate + arrival + Up = 12.
    assert_eq!(plan.samples.len(), 12);
    assert_eq!(plan.duration_ms, 160);
    for k in 1..=9u32 {
        let s = find(&plan, 0, u64::from(k) * 16, PointerAction::Move);
        assert!((s.x - 16.0 * k as f32).abs() < 1e-3);
    }
    let arrival = find(&plan, 0, 160, PointerAction::Move);
    assert_eq!(arrival.x, 160.0);
    let up = find(&plan, 0, 160, PointerAction::Up);
    assert_eq!(up.x, 160.0);
}

#[test]
fn drag_zero_duration_rejected_and_coordinates_validated() {
    let p = planner();
    let err = p
        .plan_drag(&DragRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 10.0,
            to_y: 10.0,
            hold_ms: 100,
            duration_ms: 0,
            release_hold_ms: 100,
        })
        .unwrap_err();
    assert!(matches!(err, InputError::InvalidDuration(_)), "got {err:?}");

    for (from_x, from_y, to_x, to_y) in [
        (f32::NAN, 0.0, 10.0, 10.0),
        (0.0, 0.0, f32::INFINITY, 10.0),
        (-5.0, 0.0, 10.0, 10.0),
        (0.0, 0.0, 10.0, 2400.5),
    ] {
        let err = p
            .plan_drag(&DragRequest {
                from_x,
                from_y,
                to_x,
                to_y,
                hold_ms: 0,
                duration_ms: 100,
                release_hold_ms: 0,
            })
            .unwrap_err();
        assert!(
            matches!(err, InputError::InvalidCoordinate(_)),
            "got {err:?}"
        );
    }
}

// ---------------------------------------------------------------- multi-touch

/// Two-finger pinch-out around y=1000: left finger moves left, right finger
/// moves right.
fn pinch_out() -> MultiTouchRequest {
    MultiTouchRequest {
        strokes: vec![
            TouchStroke {
                pointer_id: 1,
                points: vec![Point::new(400.0, 1000.0), Point::new(300.0, 1000.0)],
                start_delay_ms: 0,
                duration_ms: 112,
            },
            TouchStroke {
                pointer_id: 2,
                points: vec![Point::new(600.0, 1000.0), Point::new(700.0, 1000.0)],
                start_delay_ms: 0,
                duration_ms: 112,
            },
        ],
    }
}

#[test]
fn pinch_with_two_pointers() {
    let plan = planner().plan_multi_touch(&pinch_out()).unwrap();
    assert_valid(&plan, BOUNDS);

    // 112 / 16 = 7 segments -> 6 moves per pointer.
    // 2 pointers * (Down + 6 Moves + Up) = 16 samples.
    assert_eq!(plan.samples.len(), 16);
    assert_eq!(plan.duration_ms, 112);
    assert_eq!(plan.samples.last().unwrap().time_ms, 112);

    // Both pointers go down at t=0, ordered by pointer id (1 then 2).
    assert_eq!(plan.samples[0].time_ms, 0);
    assert_eq!(plan.samples[1].time_ms, 0);
    assert_eq!(plan.samples[0].pointer_id, 1);
    assert_eq!(plan.samples[0].action, PointerAction::Down);
    assert_eq!(plan.samples[1].pointer_id, 2);
    assert_eq!(plan.samples[1].action, PointerAction::Down);

    // Pointers spread apart symmetrically: distance grows from 200.
    let initial = (plan.samples[1].x - plan.samples[0].x).abs();
    assert!((initial - 200.0).abs() < 1e-6);
    let mut last_distance = initial;
    for t in [16u64, 32, 48, 64, 80, 96] {
        let left = find(&plan, 1, t, PointerAction::Move);
        let right = find(&plan, 2, t, PointerAction::Move);
        let distance = (right.x - left.x).abs();
        assert!(
            distance > last_distance,
            "distance should grow monotonically at t={t}: {distance} <= {last_distance}"
        );
        last_distance = distance;
        // Symmetry around x=500.
        assert!(
            ((left.x + right.x) - 1000.0).abs() < 1e-3,
            "asymmetry at t={t}"
        );
        assert_eq!(left.y, 1000.0);
        assert_eq!(right.y, 1000.0);
    }
    // End positions.
    let left_up = find(&plan, 1, 112, PointerAction::Up);
    let right_up = find(&plan, 2, 112, PointerAction::Up);
    assert_eq!(left_up.x, 300.0);
    assert_eq!(right_up.x, 700.0);
    assert_eq!((left_up.x, right_up.x), (300.0, 700.0));
    assert!(plan.description.contains("multi_touch"));
    assert!(plan.description.contains("2 stroke"));
}

#[test]
fn multi_touch_start_delays_and_duration_is_max_end() {
    let request = MultiTouchRequest {
        strokes: vec![
            TouchStroke {
                pointer_id: 7,
                points: vec![Point::new(10.0, 10.0), Point::new(50.0, 10.0)],
                start_delay_ms: 120,
                duration_ms: 80,
            },
            TouchStroke {
                pointer_id: 3,
                points: vec![Point::new(900.0, 1000.0), Point::new(800.0, 900.0)],
                start_delay_ms: 0,
                duration_ms: 40,
            },
        ],
    };
    let plan = planner().plan_multi_touch(&request).unwrap();
    assert_valid(&plan, BOUNDS);
    // Ends: pointer 3 at 40, pointer 7 at 120 + 80 = 200.
    assert_eq!(plan.duration_ms, 200);
    assert_eq!(plan.samples.last().unwrap().time_ms, 200);
    assert_eq!(plan.samples.last().unwrap().pointer_id, 7);
    assert_eq!(plan.samples.last().unwrap().action, PointerAction::Up);

    let down3 = find(&plan, 3, 0, PointerAction::Down);
    assert_eq!(down3.x, 900.0);
    let up3 = find(&plan, 3, 40, PointerAction::Up);
    assert_eq!(up3.x, 800.0);
    // Pointer 7 must not appear before its start delay.
    assert!(
        plan.samples
            .iter()
            .filter(|s| s.pointer_id == 7)
            .all(|s| s.time_ms >= 120)
    );
    let down7 = find(&plan, 7, 120, PointerAction::Down);
    assert_eq!(down7.x, 10.0);
    let up7 = find(&plan, 7, 200, PointerAction::Up);
    assert_eq!(up7.x, 50.0);
}

#[test]
fn multi_touch_equal_timestamps_have_stable_order() {
    let p = planner();
    let plan = p.plan_multi_touch(&pinch_out()).unwrap();
    // At every shared timestamp, pointer 1 precedes pointer 2 and runs
    // Down -> Move -> Up.
    for t in [0u64, 16, 32, 112] {
        let at_t: Vec<_> = plan.samples.iter().filter(|s| s.time_ms == t).collect();
        assert_eq!(at_t.len(), 2, "expected two samples at t={t}");
        assert_eq!(at_t[0].pointer_id, 1);
        assert_eq!(at_t[1].pointer_id, 2);
    }
    // Repeated planning produces the exact same ordering.
    for _ in 0..5 {
        let again = p.plan_multi_touch(&pinch_out()).unwrap();
        assert_eq!(plan, again);
    }
}

#[test]
fn multi_touch_stroke_with_waypoints_and_single_point_stroke() {
    let request = MultiTouchRequest {
        strokes: vec![
            // Arc-like stroke through a waypoint.
            TouchStroke {
                pointer_id: 0,
                points: vec![
                    Point::new(0.0, 0.0),
                    Point::new(50.0, 100.0),
                    Point::new(100.0, 0.0),
                ],
                start_delay_ms: 0,
                duration_ms: 160,
            },
            // Stationary hold: one point is a valid stationary stroke.
            TouchStroke {
                pointer_id: 4,
                points: vec![Point::new(500.0, 500.0)],
                start_delay_ms: 20,
                duration_ms: 60,
            },
        ],
    };
    let plan = planner().plan_multi_touch(&request).unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.duration_ms, 160);
    let mid = find(&plan, 0, 80, PointerAction::Move);
    assert!((mid.x - 50.0).abs() < 1e-3 && (mid.y - 100.0).abs() < 1e-3);

    // Stationary stroke: only Down at 20 and Up at 80 at the same point.
    let stationary: Vec<_> = plan.samples.iter().filter(|s| s.pointer_id == 4).collect();
    assert_eq!(stationary.len(), 2);
    assert_eq!(stationary[0].action, PointerAction::Down);
    assert_eq!(stationary[0].time_ms, 20);
    assert_eq!(stationary[1].action, PointerAction::Up);
    assert_eq!(stationary[1].time_ms, 80);
    assert!(stationary.iter().all(|s| s.x == 500.0 && s.y == 500.0));
}

#[test]
fn multi_touch_rejects_empty_strokes_and_empty_points() {
    let p = planner();
    let err = p
        .plan_multi_touch(&MultiTouchRequest { strokes: vec![] })
        .unwrap_err();
    assert!(matches!(err, InputError::InvalidStroke(_)), "got {err:?}");

    let err = p
        .plan_multi_touch(&MultiTouchRequest {
            strokes: vec![TouchStroke {
                pointer_id: 0,
                points: vec![],
                start_delay_ms: 0,
                duration_ms: 100,
            }],
        })
        .unwrap_err();
    assert!(matches!(err, InputError::InvalidStroke(_)), "got {err:?}");
}

#[test]
fn multi_touch_rejects_duplicate_pointer_ids() {
    let request = MultiTouchRequest {
        strokes: vec![
            TouchStroke {
                pointer_id: 5,
                points: vec![Point::new(0.0, 0.0), Point::new(10.0, 10.0)],
                start_delay_ms: 0,
                duration_ms: 50,
            },
            TouchStroke {
                pointer_id: 5,
                points: vec![Point::new(20.0, 20.0), Point::new(30.0, 30.0)],
                start_delay_ms: 10,
                duration_ms: 50,
            },
        ],
    };
    let err = planner().plan_multi_touch(&request).unwrap_err();
    assert_eq!(err, InputError::DuplicatePointerId(5));
}

#[test]
fn multi_touch_rejects_zero_duration_and_bad_points() {
    let p = planner();
    let err = p
        .plan_multi_touch(&MultiTouchRequest {
            strokes: vec![TouchStroke {
                pointer_id: 0,
                points: vec![Point::new(0.0, 0.0)],
                start_delay_ms: 0,
                duration_ms: 0,
            }],
        })
        .unwrap_err();
    assert!(matches!(err, InputError::InvalidDuration(_)), "got {err:?}");

    for (x, y) in [
        (f32::NAN, 0.0),
        (0.0, f32::NAN),
        (f32::INFINITY, 0.0),
        (0.0, f32::NEG_INFINITY),
        (-1.0, 0.0),
        (1081.0, 10.0),
        (10.0, 2401.0),
    ] {
        let err = p
            .plan_multi_touch(&MultiTouchRequest {
                strokes: vec![TouchStroke {
                    pointer_id: 0,
                    points: vec![Point::new(10.0, 10.0), Point::new(x, y)],
                    start_delay_ms: 0,
                    duration_ms: 100,
                }],
            })
            .unwrap_err();
        assert!(
            matches!(err, InputError::InvalidCoordinate(_)),
            "got {err:?}"
        );
    }
}

// ---------------------------------------------------------------- sample caps

#[test]
fn default_max_samples_is_1000_and_long_swipe_is_throttled() {
    assert_eq!(DEFAULT_MAX_SAMPLES, 1000);
    let plan = planner()
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 1080.0,
            to_y: 2400.0,
            // 60_000 / 16 = 3750 ideal segments; far beyond the 1000 cap.
            duration_ms: 60_000,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    // Down + 998 moves + Up = exactly 1000.
    assert_eq!(plan.samples.len(), 1000);
    assert_eq!(plan.duration_ms, 60_000);
    assert_eq!(actions(&plan)[0], PointerAction::Down);
    assert_eq!(plan.samples[999].action, PointerAction::Up);
    assert_eq!(plan.samples[999].time_ms, 60_000);
    // Throttled moves are still spread evenly over the full path and duration.
    let middle = plan.samples[500];
    assert_eq!(middle.action, PointerAction::Move);
    assert!(
        (f64::from(middle.x) - 540.0).abs() < 1.0,
        "middle x={}",
        middle.x
    );
    assert!(
        (f64::from(middle.y) - 1200.0).abs() < 2.0,
        "middle y={}",
        middle.y
    );
}

#[test]
fn custom_sample_cap_covers_all_gesture_types() {
    let p = planner().with_max_samples(10);
    assert_eq!(p.max_samples(), 10);

    // Swipe: 10 samples total.
    let swipe = p
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 0.0,
            duration_ms: 10_000,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&swipe, BOUNDS);
    assert_eq!(swipe.samples.len(), 10);
    assert_eq!(swipe.samples[0].action, PointerAction::Down);
    assert_eq!(swipe.samples[9].action, PointerAction::Up);
    assert_eq!(swipe.duration_ms, 10_000);

    // Drag: Down + 7 intermediate + arrival Move + Up = 10 samples.
    let drag = p
        .plan_drag(&DragRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 100.0,
            hold_ms: 10,
            duration_ms: 10_000,
            release_hold_ms: 5,
        })
        .unwrap();
    assert_valid(&drag, BOUNDS);
    assert_eq!(drag.samples.len(), 10);
    assert_eq!(drag.samples[0].action, PointerAction::Down);
    let n = drag.samples.len();
    assert_eq!(drag.samples[n - 2].action, PointerAction::Move);
    assert_eq!(drag.samples[n - 2].time_ms, 10_010);
    assert_eq!(drag.samples[n - 1].action, PointerAction::Up);
    assert_eq!(drag.samples[n - 1].time_ms, 10_015);

    // Multi-touch: two long strokes share the move budget of 10 - 4 = 6.
    let multi = p
        .plan_multi_touch(&MultiTouchRequest {
            strokes: vec![
                TouchStroke {
                    pointer_id: 1,
                    points: vec![Point::new(0.0, 0.0), Point::new(100.0, 0.0)],
                    start_delay_ms: 0,
                    duration_ms: 10_000,
                },
                TouchStroke {
                    pointer_id: 2,
                    points: vec![Point::new(200.0, 0.0), Point::new(300.0, 0.0)],
                    start_delay_ms: 0,
                    duration_ms: 10_000,
                },
            ],
        })
        .unwrap();
    assert_valid(&multi, BOUNDS);
    assert_eq!(multi.samples.len(), 10);
    assert_eq!(multi.duration_ms, 10_000);
    let count = |id: u32| multi.samples.iter().filter(|s| s.pointer_id == id).count();
    assert_eq!(count(1) + count(2), 10);
    assert!(count(1) >= 2 && count(2) >= 2);
}

#[test]
fn sample_cap_too_small_reports_required_and_limit() {
    // Swipe and tap need at least Down + Up.
    let p2 = planner().with_max_samples(2);
    let plan = p2
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 100.0,
            duration_ms: 5000,
            waypoints: vec![],
        })
        .unwrap();
    assert_eq!(plan.samples.len(), 2);
    assert_valid(&plan, BOUNDS);

    // Drag needs Down + arrival Move + Up = 3.
    let err = p2
        .plan_drag(&DragRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 100.0,
            hold_ms: 0,
            duration_ms: 5000,
            release_hold_ms: 0,
        })
        .unwrap_err();
    assert_eq!(
        err,
        InputError::TooManySamples {
            required: 3,
            limit: 2
        }
    );

    // Values below 2 are clamped to 2.
    assert_eq!(planner().with_max_samples(0).max_samples(), 2);
    assert_eq!(planner().with_max_samples(1).max_samples(), 2);

    // Multi-touch: 3 strokes need 6 mandatory samples.
    let err = planner()
        .with_max_samples(5)
        .plan_multi_touch(&MultiTouchRequest {
            strokes: vec![
                TouchStroke {
                    pointer_id: 1,
                    points: vec![Point::new(0.0, 0.0)],
                    start_delay_ms: 0,
                    duration_ms: 1,
                },
                TouchStroke {
                    pointer_id: 2,
                    points: vec![Point::new(0.0, 0.0)],
                    start_delay_ms: 0,
                    duration_ms: 1,
                },
                TouchStroke {
                    pointer_id: 3,
                    points: vec![Point::new(0.0, 0.0)],
                    start_delay_ms: 0,
                    duration_ms: 1,
                },
            ],
        })
        .unwrap_err();
    assert_eq!(
        err,
        InputError::TooManySamples {
            required: 6,
            limit: 5
        }
    );
}

#[test]
fn sampling_interval_override_and_zero_clamp() {
    let p = planner().with_sample_interval_ms(0);
    assert_eq!(p.sample_interval_ms(), 1);
    let plan = p
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 5.0,
            to_y: 0.0,
            duration_ms: 5,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    // 5 segments of 1ms: Down + 4 Moves + Up.
    assert_eq!(plan.samples.len(), 6);
    assert_eq!(find(&plan, 0, 1, PointerAction::Move).x, 1.0);
    assert_eq!(find(&plan, 0, 4, PointerAction::Move).x, 4.0);

    let sparse = planner().with_sample_interval_ms(50);
    let plan = sparse
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 100.0,
            to_y: 0.0,
            duration_ms: 100,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    // 100 / 50 = 2 segments -> 1 move at t=50.
    assert_eq!(plan.samples.len(), 3);
    assert_eq!(find(&plan, 0, 50, PointerAction::Move).x, 50.0);
}

#[test]
fn huge_duration_does_not_overflow() {
    let duration = u32::MAX;
    let plan = planner()
        .plan_swipe(&SwipeRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 1080.0,
            to_y: 2400.0,
            duration_ms: duration,
            waypoints: vec![],
        })
        .unwrap();
    assert_valid(&plan, BOUNDS);
    assert_eq!(plan.duration_ms, u64::from(duration));
    assert_eq!(plan.samples.len(), 1000);
    assert_eq!(plan.samples[999].time_ms, u64::from(duration));
    assert!(plan.samples[0].time_ms == 0);

    // All gesture variants survive u32::MAX durations.
    let drag = planner()
        .plan_drag(&DragRequest {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 1080.0,
            to_y: 0.0,
            hold_ms: duration,
            duration_ms: duration,
            release_hold_ms: duration,
        })
        .unwrap();
    assert_valid(&drag, BOUNDS);
    assert_eq!(drag.duration_ms, u64::from(duration) * 3);
    assert!(drag.samples.len() <= 1000);

    let tap = planner()
        .plan_tap(&TapRequest {
            x: 10.0,
            y: 10.0,
            duration_ms: Some(duration),
        })
        .unwrap();
    assert_valid(&tap, BOUNDS);
    assert_eq!(tap.duration_ms, u64::from(duration));

    let long = planner()
        .plan_long_press(&LongPressRequest {
            x: 10.0,
            y: 10.0,
            duration_ms: duration,
        })
        .unwrap();
    assert_valid(&long, BOUNDS);
    assert_eq!(long.duration_ms, u64::from(duration));

    let multi = planner()
        .plan_multi_touch(&MultiTouchRequest {
            strokes: vec![TouchStroke {
                pointer_id: 9,
                points: vec![Point::new(0.0, 0.0), Point::new(1080.0, 2400.0)],
                start_delay_ms: duration,
                duration_ms: duration,
            }],
        })
        .unwrap();
    assert_valid(&multi, BOUNDS);
    assert_eq!(multi.duration_ms, u64::from(duration) * 2);
    assert!(multi.samples.len() <= 1000);
}

#[test]
fn invariant_checker_detects_unsorted_plan() {
    let plan = GesturePlan {
        duration_ms: 10,
        samples: vec![
            PointerSample {
                pointer_id: 0,
                x: 1.0,
                y: 1.0,
                time_ms: 10,
                action: PointerAction::Up,
            },
            PointerSample {
                pointer_id: 0,
                x: 1.0,
                y: 1.0,
                time_ms: 0,
                action: PointerAction::Down,
            },
        ],
        description: "broken".to_string(),
    };
    assert!(plan.check_invariants(BOUNDS).is_err());
}
