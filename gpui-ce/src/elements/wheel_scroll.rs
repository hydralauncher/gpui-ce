use crate::{App, AppContext, EntityId, IsZero, Pixels, Point, Window, px};
use std::{cell::RefCell, rc::Rc, time::Instant};

const MS_PER_SECOND: f32 = 1000.;
const FRAME_MS: f32 = MS_PER_SECOND / 60.;
const MAX_FRAMES: f32 = 12.;
const MIN_FRAMES: f32 = 6.;
const FRAMES_AT_REST: f32 = 14.;
const PIXELS_PER_FRAME_LESS: f32 = 60.;
const VELOCITY_BOUND_FACTOR: f32 = 2.5;
const MIN_DISTANCE: f32 = 0.01;
const MIN_SPAN_MS: f32 = 1.;
const MAX_START_SLOPE: f32 = 3.;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Motion {
    from: f32,
    to: f32,
    velocity: f32,
    start: Instant,
    span_ms: f32,
}

impl Motion {
    fn towards(running: Option<Motion>, offset: f32, target: f32, now: Instant) -> Option<Motion> {
        let running = running.filter(|motion| motion.is_running(now));
        let here = running.map_or(offset, |motion| motion.position(now));
        let distance = target - here;
        if distance.abs() < MIN_DISTANCE {
            return None;
        }
        let speed = running.map_or(0., |motion| motion.speed(now));
        let keeps_direction = speed * distance > 0.;
        let mut span_ms = (FRAMES_AT_REST - distance.abs() / PIXELS_PER_FRAME_LESS)
            .clamp(MIN_FRAMES, MAX_FRAMES)
            * FRAME_MS;
        if keeps_direction {
            span_ms = span_ms.min(distance.abs() / speed.abs() * VELOCITY_BOUND_FACTOR);
        }
        let span_ms = span_ms.max(MIN_SPAN_MS);
        let fastest = MAX_START_SLOPE * distance.abs() / span_ms;
        Some(Motion {
            from: here,
            to: target,
            velocity: if keeps_direction {
                speed.clamp(-fastest, fastest)
            } else {
                0.
            },
            start: now,
            span_ms,
        })
    }

    fn progress(&self, now: Instant) -> f32 {
        (now.saturating_duration_since(self.start).as_secs_f32() * MS_PER_SECOND / self.span_ms)
            .min(1.)
    }

    fn is_running(&self, now: Instant) -> bool {
        self.progress(now) < 1.
    }

    fn position(&self, now: Instant) -> f32 {
        let t = self.progress(now);
        if t >= 1. {
            return self.to;
        }
        self.from
            + (self.to - self.from) * (3. * t * t - 2. * t * t * t)
            + self.velocity * self.span_ms * (t * t * t - 2. * t * t + t)
    }

    fn speed(&self, now: Instant) -> f32 {
        let t = self.progress(now);
        (self.to - self.from) * (6. * t - 6. * t * t) / self.span_ms
            + self.velocity * (3. * t * t - 4. * t + 1.)
    }
}

#[derive(Debug, Default)]
pub(crate) struct WheelScroll {
    pub(crate) max_offset: Point<Pixels>,
    motion: Point<Option<Motion>>,
    applied: Point<Pixels>,
    scheduled: bool,
}

impl WheelScroll {
    fn scroll_by(
        &mut self,
        offset: Point<Pixels>,
        delta: Point<Pixels>,
        now: Instant,
        snap: impl Fn(Pixels) -> Pixels,
    ) -> bool {
        if self.applied != offset {
            self.motion = Point::default();
        }
        self.applied = offset;
        let axis = |motion: Option<Motion>, offset: Pixels, delta: Pixels, max: Pixels| {
            if delta.is_zero() {
                return motion;
            }
            let target = motion.map_or(offset, |motion| px(motion.to)) + delta;
            let target = snap(target).clamp(-max, px(0.));
            Motion::towards(motion, f32::from(offset), f32::from(target), now)
        };
        self.motion = Point {
            x: axis(self.motion.x, offset.x, delta.x, self.max_offset.x),
            y: axis(self.motion.y, offset.y, delta.y, self.max_offset.y),
        };
        self.is_moving()
    }

    fn is_moving(&self) -> bool {
        self.motion.x.is_some() || self.motion.y.is_some()
    }

    fn step(
        &mut self,
        offset: Point<Pixels>,
        now: Instant,
        snap: impl Fn(Pixels) -> Pixels,
    ) -> Point<Pixels> {
        if self.applied != offset {
            self.motion = Point::default();
            return offset;
        }
        let axis = |motion: &mut Option<Motion>, offset: Pixels, max: Pixels| match *motion {
            Some(running) if running.is_running(now) => {
                snap(px(running.position(now))).clamp(-max, px(0.))
            }
            Some(finished) => {
                *motion = None;
                px(finished.to).clamp(-max, px(0.))
            }
            None => offset,
        };
        self.applied = Point {
            x: axis(&mut self.motion.x, offset.x, self.max_offset.x),
            y: axis(&mut self.motion.y, offset.y, self.max_offset.y),
        };
        self.applied
    }
}

pub(crate) fn scroll_smoothly(
    wheel: &Rc<RefCell<WheelScroll>>,
    offset: &Rc<RefCell<Point<Pixels>>>,
    delta: Point<Pixels>,
    view: Option<EntityId>,
    window: &mut Window,
    cx: &mut App,
) {
    let now = cx.background_executor().now();
    let mut state = wheel.borrow_mut();
    let moving = state.scroll_by(*offset.borrow(), delta, now, |value| {
        window.pixel_snap(value)
    });
    if moving && !state.scheduled {
        state.scheduled = true;
        drop(state);
        step_on_next_frame(wheel.clone(), offset.clone(), view, window);
    }
}

fn step_on_next_frame(
    wheel: Rc<RefCell<WheelScroll>>,
    offset: Rc<RefCell<Point<Pixels>>>,
    view: Option<EntityId>,
    window: &mut Window,
) {
    window.on_next_frame(move |window, cx| {
        let now = cx.background_executor().now();
        let old_offset = *offset.borrow();
        let (new_offset, moving) = {
            let mut state = wheel.borrow_mut();
            let new_offset = state.step(old_offset, now, |value| window.pixel_snap(value));
            state.scheduled = state.is_moving();
            (new_offset, state.scheduled)
        };
        if new_offset != old_offset {
            *offset.borrow_mut() = new_offset;
            match view {
                Some(view) => cx.notify(view),
                None => window.refresh(),
            }
        }
        if moving {
            step_on_next_frame(wheel, offset, view, window);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        self as gpui, Context, InteractiveElement, IntoElement, ParentElement, Render, ScrollDelta,
        ScrollHandle, ScrollWheelEvent, StatefulInteractiveElement, Styled, TestAppContext,
        VisualTestContext, div, point,
    };
    use std::time::Duration;

    struct Page(ScrollHandle);

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("page")
                .size(px(100.))
                .overflow_y_scroll()
                .track_scroll(&self.0)
                .child(div().h(px(1000.)).w(px(100.)))
        }
    }

    fn page(smooth: bool, cx: &mut TestAppContext) -> (ScrollHandle, &mut VisualTestContext) {
        cx.update(|cx| cx.set_smooth_wheel_scrolling(smooth));
        let handle = ScrollHandle::new();
        let (_, cx) = cx.add_window_view({
            let handle = handle.clone();
            move |_, _| Page(handle)
        });
        (handle, cx)
    }

    fn wheel(delta: ScrollDelta, cx: &mut VisualTestContext) {
        cx.simulate_event(ScrollWheelEvent {
            position: point(px(50.), px(50.)),
            delta,
            ..Default::default()
        });
    }

    fn lines(y: f32) -> ScrollDelta {
        ScrollDelta::Lines(point(0., y))
    }

    fn frames(count: usize, handle: &ScrollHandle, cx: &mut VisualTestContext) -> Vec<f32> {
        (0..count)
            .map(|_| {
                cx.executor().advance_clock(Duration::from_millis(16));
                cx.update(|window, cx| {
                    window.simulate_next_frame(cx);
                });
                cx.run_until_parked();
                f32::from(handle.offset().y)
            })
            .collect()
    }

    fn jump_of(notches: f32, cx: &mut TestAppContext) -> f32 {
        let (handle, cx) = page(false, cx);
        wheel(lines(notches), cx);
        f32::from(handle.offset().y)
    }

    #[gpui::test]
    fn a_notch_eases_over_the_distance_it_jumped(cx: &mut TestAppContext) {
        let jump = jump_of(-3., cx);
        assert!(jump < -20.);
        let (handle, cx) = page(true, cx);
        wheel(lines(-3.), cx);
        assert_eq!(handle.offset().y, px(0.));
        let seen = frames(16, &handle, cx);
        assert!(seen.windows(2).all(|pair| pair[1] <= pair[0]));
        assert!(seen.iter().filter(|y| **y < 0. && **y > jump + 1.).count() >= 6);
        assert!((seen[15] - jump).abs() <= 1.);
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 0);
    }

    #[gpui::test]
    fn notches_add_up_and_stop_at_the_end(cx: &mut TestAppContext) {
        let jump = jump_of(-9., cx);
        let (handle, cx) = page(true, cx);
        for _ in 0..3 {
            wheel(lines(-3.), cx);
            frames(2, &handle, cx);
        }
        let seen = frames(16, &handle, cx);
        assert!((seen[15] - jump).abs() <= 3.);
        wheel(lines(-300.), cx);
        assert_eq!(frames(16, &handle, cx)[15], -900.);
        wheel(lines(300.), cx);
        assert_eq!(frames(16, &handle, cx)[15], 0.);
    }

    #[gpui::test]
    fn another_scroll_takes_over(cx: &mut TestAppContext) {
        let (handle, cx) = page(true, cx);
        wheel(lines(-3.), cx);
        frames(3, &handle, cx);
        handle.set_offset(point(px(0.), px(-400.)));
        assert_eq!(frames(8, &handle, cx), vec![-400.; 8]);
    }

    #[gpui::test]
    fn a_trackpad_moves_at_once(cx: &mut TestAppContext) {
        let (handle, cx) = page(true, cx);
        wheel(ScrollDelta::Pixels(point(px(0.), px(-30.))), cx);
        assert_eq!(handle.offset().y, px(-30.));
    }
}
