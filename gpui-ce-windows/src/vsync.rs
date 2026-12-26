use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::Thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gpui::FrameRequestSource;
use gpui_util::ResultExt;
use parking_lot::Mutex;
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
    System::Performance::QueryPerformanceFrequency,
};

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // On systems that run Windows XP or later, the function will always succeed and
    // will thus never return zero.
    unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
    frequency as u64
});

const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_millis(1);
const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_micros(16_666); // ~60Hz

const VSYNCS_AFTER_DEMAND: u32 = 3;
const IDLE_REDRAW_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(crate) struct FrameDemand {
    requested: AtomicBool,
    idle: AtomicBool,
    thread: Mutex<Option<Thread>>,
}

impl FrameDemand {
    pub(crate) fn attach_current_thread(&self) {
        *self.thread.lock() = Some(std::thread::current());
    }

    pub(crate) fn wake(&self) {
        self.requested.store(true, Ordering::SeqCst);
        if self.idle.swap(false, Ordering::SeqCst)
            && let Some(thread) = self.thread.lock().as_ref()
        {
            thread.unpark();
        }
    }

    fn take(&self) -> bool {
        self.requested.swap(false, Ordering::SeqCst)
    }

    fn sleep(&self) {
        self.idle.store(true, Ordering::SeqCst);
        if !self.requested.load(Ordering::SeqCst) {
            std::thread::park_timeout(IDLE_REDRAW_INTERVAL);
        }
        self.idle.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone)]
pub(crate) struct FrameRequester {
    pending: Arc<AtomicBool>,
    demand: Arc<FrameDemand>,
}

impl FrameRequester {
    pub(crate) fn new(demand: Arc<FrameDemand>) -> Self {
        Self {
            pending: Arc::new(AtomicBool::new(true)),
            demand,
        }
    }

    pub(crate) fn request(&self) {
        self.pending.store(true, Ordering::SeqCst);
        self.demand.wake();
    }

    pub(crate) fn begin_frame(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }
}

pub(crate) struct FramePacer {
    demand: Arc<FrameDemand>,
    vsyncs_left: u32,
}

impl FramePacer {
    pub(crate) fn new(demand: Arc<FrameDemand>) -> Self {
        demand.attach_current_thread();
        Self {
            demand,
            vsyncs_left: VSYNCS_AFTER_DEMAND,
        }
    }

    pub(crate) fn wait(
        &mut self,
        vsync_provider: &VSyncProvider,
        frame_pending: impl Fn() -> bool,
    ) -> FrameRequestSource {
        if self.demand.take() || frame_pending() {
            self.vsyncs_left = VSYNCS_AFTER_DEMAND;
        }
        if self.vsyncs_left > 0 {
            self.vsyncs_left -= 1;
            return vsync_provider.wait_for_vsync();
        }
        self.demand.sleep();
        if self.demand.take() {
            self.vsyncs_left = VSYNCS_AFTER_DEMAND;
            vsync_provider.wait_for_vsync_after_idle()
        } else {
            FrameRequestSource::LocalSchedule
        }
    }
}

pub(crate) struct VSyncProvider {
    interval: Duration,
    f: Box<dyn Fn() -> bool>,
}

impl VSyncProvider {
    pub(crate) fn new() -> Self {
        let interval = get_dwm_interval()
            .context("Failed to get DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        let f = Box::new(|| unsafe { DwmFlush().is_ok() });
        Self { interval, f }
    }

    pub(crate) fn wait_for_vsync(&self) -> FrameRequestSource {
        let vsync_start = Instant::now();
        let wait_succeeded = (self.f)();
        let elapsed = vsync_start.elapsed();
        // DwmFlush and DCompositionWaitForCompositorClock returns very early
        // instead of waiting until vblank when the monitor goes to sleep or is
        // unplugged (nothing to present due to desktop occlusion). We use 1ms as
        // a threshold for the duration of the wait functions and fallback to
        // Sleep() if it returns before that. This could happen during normal
        // operation for the first call after the vsync thread becomes non-idle,
        // but it shouldn't happen often.
        if !wait_succeeded || elapsed < VSYNC_INTERVAL_THRESHOLD {
            log::trace!("VSyncProvider::wait_for_vsync() took less time than expected");
            std::thread::sleep(self.interval);
            FrameRequestSource::LocalSchedule
        } else {
            FrameRequestSource::NativeCallback
        }
    }

    fn wait_for_vsync_after_idle(&self) -> FrameRequestSource {
        if (self.f)() {
            FrameRequestSource::NativeCallback
        } else {
            FrameRequestSource::LocalSchedule
        }
    }
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    let interval = retrieve_duration(timing_info.qpcRefreshPeriod, *QPC_TICKS_PER_SECOND);
    // Check for interval values that are impossibly low. A 29 microsecond
    // interval was seen (from a qpcRefreshPeriod of 60).
    if interval < VSYNC_INTERVAL_THRESHOLD {
        Ok(retrieve_duration(
            timing_info.rateRefresh.uiDenominator as u64,
            timing_info.rateRefresh.uiNumerator as u64,
        ))
    } else {
        Ok(interval)
    }
}

#[inline]
fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Duration {
    let ticks_per_microsecond = ticks_per_second / 1_000_000;
    Duration::from_micros(counts / ticks_per_microsecond)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn successful_compositor_wait_reports_native_callback() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                true
            }),
        };

        assert_eq!(
            provider.wait_for_vsync(),
            FrameRequestSource::NativeCallback
        );
    }

    #[test]
    fn failed_compositor_wait_reports_local_schedule_even_after_threshold() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                false
            }),
        };

        assert_eq!(provider.wait_for_vsync(), FrameRequestSource::LocalSchedule);
    }

    fn counting_provider() -> (VSyncProvider, Arc<AtomicU32>) {
        let vsyncs = Arc::new(AtomicU32::new(0));
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new({
                let vsyncs = vsyncs.clone();
                move || {
                    vsyncs.fetch_add(1, Ordering::SeqCst);
                    true
                }
            }),
        };
        (provider, vsyncs)
    }

    #[test]
    fn the_pacer_sleeps_once_no_frame_is_wanted() {
        let (provider, vsyncs) = counting_provider();
        let mut pacer = FramePacer::new(Arc::new(FrameDemand::default()));
        for _ in 0..VSYNCS_AFTER_DEMAND {
            pacer.wait(&provider, || false);
        }
        assert_eq!(vsyncs.load(Ordering::SeqCst), VSYNCS_AFTER_DEMAND);

        let started = Instant::now();
        pacer.wait(&provider, || false);
        assert!(started.elapsed() >= IDLE_REDRAW_INTERVAL / 2);
        assert_eq!(vsyncs.load(Ordering::SeqCst), VSYNCS_AFTER_DEMAND);
    }

    #[test]
    fn a_pending_frame_keeps_the_pacer_on_vsync() {
        let (provider, vsyncs) = counting_provider();
        let mut pacer = FramePacer::new(Arc::new(FrameDemand::default()));
        for _ in 0..VSYNCS_AFTER_DEMAND * 5 {
            pacer.wait(&provider, || true);
        }
        assert_eq!(vsyncs.load(Ordering::SeqCst), VSYNCS_AFTER_DEMAND * 5);
    }

    #[test]
    fn a_request_is_never_lost_to_sleep() {
        let demand = Arc::new(FrameDemand::default());
        let requester = FrameRequester::new(demand.clone());
        requester.begin_frame();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let (requester, stop) = (requester.clone(), stop.clone());
            move || {
                let (provider, _) = counting_provider();
                let mut pacer = FramePacer::new(demand);
                while !stop.load(Ordering::SeqCst) {
                    pacer.wait(&provider, || requester.is_pending());
                    requester.begin_frame();
                }
            }
        });
        let mut slowest = Duration::ZERO;
        for round in 0..300u64 {
            std::thread::sleep(Duration::from_micros(round * 37 % 3000));
            let asked = Instant::now();
            requester.request();
            while requester.is_pending() {
                std::thread::yield_now();
            }
            slowest = slowest.max(asked.elapsed());
        }
        stop.store(true, Ordering::SeqCst);
        requester.request();
        thread.join().unwrap();
        assert!(slowest < IDLE_REDRAW_INTERVAL / 2, "{slowest:?}");
    }
}
