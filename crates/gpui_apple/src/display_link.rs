use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, ProtocolObject},
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{
    CAMetalDisplayLink, CAMetalDisplayLinkDelegate, CAMetalDisplayLinkUpdate, CAMetalLayer,
};
use std::{
    cell::Cell,
    ops::Range,
    time::{Duration, Instant},
};

struct MetalDisplayLinkDelegateIvars {
    callback: Box<dyn Fn(&CAMetalDisplayLinkUpdate)>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = MetalDisplayLinkDelegateIvars]
    struct MetalDisplayLinkDelegate;

    unsafe impl NSObjectProtocol for MetalDisplayLinkDelegate {}

    unsafe impl CAMetalDisplayLinkDelegate for MetalDisplayLinkDelegate {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn needs_update(&self, _link: &CAMetalDisplayLink, update: &CAMetalDisplayLinkUpdate) {
            // The callback may destroy its frame source, releasing our owner's retain.
            let delegate = self.retain();
            (delegate.ivars().callback)(update);
        }
    }
);

impl MetalDisplayLinkDelegate {
    fn new(
        main_thread: MainThreadMarker,
        callback: impl Fn(&CAMetalDisplayLinkUpdate) + 'static,
    ) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(MetalDisplayLinkDelegateIvars {
            callback: Box::new(callback),
        });
        // SAFETY: `NSObject`'s `init` is its designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// A main-run-loop source of Metal drawables on macOS 14+ and iOS/iPadOS 17+.
///
/// Callbacks run on the run loop the link is registered with:
/// <https://developer.apple.com/documentation/quartzcore/cametaldisplaylink>.
/// This wrapper uses the main run loop because GPUI renders on the foreground thread.
pub struct MetalFrameSource {
    link: Retained<CAMetalDisplayLink>,
    // The link holds its delegate weakly.
    _delegate: Retained<MetalDisplayLinkDelegate>,
    _main_thread: MainThreadMarker,
}

impl MetalFrameSource {
    /// Whether this system has `CAMetalDisplayLink` (macOS 14+, iOS/iPadOS 17+).
    pub fn is_available() -> bool {
        AnyClass::get(c"CAMetalDisplayLink").is_some()
    }

    /// Starts delivering updates for `layer`, or returns `None` where
    /// `CAMetalDisplayLink` is unavailable.
    pub fn new(
        layer: &CAMetalLayer,
        main_thread: MainThreadMarker,
        callback: impl Fn(&CAMetalDisplayLinkUpdate) + 'static,
    ) -> Option<Self> {
        if !Self::is_available() {
            return None;
        }
        let delegate = MetalDisplayLinkDelegate::new(main_thread, callback);
        let link = CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), layer);
        link.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // The default range follows the display and system power policy:
        // https://developer.apple.com/documentation/quartzcore/cametaldisplaylink/preferredframeraterange
        // SAFETY: the retained marker confines the source to the main thread,
        // and the main run loop outlives the source.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        Some(Self {
            link,
            _delegate: delegate,
            _main_thread: main_thread,
        })
    }

    /// A paused link delivers no updates and acquires no drawables.
    pub fn set_paused(&self, paused: bool) {
        self.link.setPaused(paused);
    }

    pub fn is_paused(&self) -> bool {
        self.link.isPaused()
    }
}

impl Drop for MetalFrameSource {
    fn drop(&mut self) {
        self.link.invalidate();
    }
}

/// When the frame a tick draws is due on screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameDeadline {
    /// The tick's refresh interval.
    pub interval: Duration,
    /// The tick's target time, when the display shows the next frame.
    pub due: Instant,
}

impl FrameDeadline {
    /// Computes a tick's deadline from display-link timestamps in seconds,
    /// given the current clock time `now` in the same domain and the
    /// `Instant` read with it. `None` if no positive interval is reported.
    pub fn new(
        timestamp: f64,
        target_timestamp: f64,
        duration: f64,
        now: f64,
        now_instant: Instant,
    ) -> Option<Self> {
        let interval = positive_seconds(target_timestamp - timestamp)
            .or_else(|| positive_seconds(duration))?;
        let left = positive_seconds(target_timestamp - now).unwrap_or_default();
        Some(Self {
            interval,
            due: now_instant + left,
        })
    }
}

/// Tracks whether a frame waited in `nextDrawable` long enough to indicate a
/// backed-up present queue, and schedules a single skipped tick so the queue
/// can drain.
#[derive(Default)]
pub struct PresentQueuePacing {
    /// Whether GPUI has presented since the last tick that wasn't skipped
    /// began.
    presented: Cell<bool>,
    /// The deadline of the tick that ran last.
    deadline: Cell<Option<FrameDeadline>>,
    /// Whether the next tick draws nothing, so the present queue drains.
    skip_tick: Cell<bool>,
}

impl PresentQueuePacing {
    /// Resets pacing state when the display link stops.
    pub fn stop(&self) {
        self.presented.set(false);
        self.deadline.set(None);
        self.skip_tick.set(false);
    }

    /// Starts a tick with its computed deadline and clears the presented flag.
    pub fn begin_frame(&self, deadline: Option<FrameDeadline>) {
        self.presented.set(false);
        self.deadline.set(deadline);
    }

    /// Records that GPUI presented a frame during the current tick.
    pub fn did_present(&self) {
        self.presented.set(true);
    }

    /// Whether this tick should draw nothing so the present queue can drain,
    /// leaving GPUI's frame request to the tick after it. Clears the skip.
    pub fn take_skip_tick(&self) -> bool {
        self.skip_tick.take()
    }

    /// Once the present queue holds a frame more than usual, only a refresh
    /// without a present can empty it, and a continuously redrawing window
    /// never has one: every frame blocks in `nextDrawable` until the tick's
    /// target time. So a frame that waited longer than half the time left
    /// until the target, and at least a quarter of a refresh, makes the next
    /// tick draw nothing.
    pub fn did_wait_for_drawable(&self, wait: Range<Instant>, gpu_time: Option<Duration>) {
        if !self.presented.get() {
            return;
        }
        let Some(deadline) = self.deadline.get() else {
            return;
        };
        // A GPU that needs more than a refresh per frame can't finish a frame
        // every refresh, so frames wait for drawables however short the queue
        // is, and skipping a tick would only drop a frame.
        if gpu_time.is_some_and(|gpu_time| gpu_time > deadline.interval) {
            return;
        }
        // A frame that finds every drawable in flight waits until the target
        // time, while one with a drawable to spare gets it within a fraction
        // of a millisecond. Counting at least half a refresh as left keeps a
        // frame whose CPU work ran up to or past the target from skipping a
        // tick after a short wait.
        let left = deadline.due.saturating_duration_since(wait.start);
        let threshold = left.max(deadline.interval / 2) / 2;
        if wait.end.saturating_duration_since(wait.start) > threshold {
            self.skip_tick.set(true);
        }
    }
}

fn positive_seconds(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|duration| !duration.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFRESH_120_HZ: Duration = Duration::from_nanos(8_333_333);

    #[derive(Debug, PartialEq)]
    enum Tick {
        Skipped,
        Ran,
    }

    /// A tick at 120 Hz, driven the way the macOS backend drives it. `frame`
    /// is when GPUI's frame asked for a drawable, from the tick's start, and
    /// how long it waited, in microseconds; `None` if GPUI drew nothing. The
    /// last frame that finished rendering took 0.5 ms on the GPU.
    fn tick(pacing: &PresentQueuePacing, frame: Option<(u64, u64)>) -> Tick {
        tick_after_gpu(pacing, frame, 500)
    }

    /// Like [`tick`], after a frame that took `gpu_us` on the GPU.
    fn tick_after_gpu(pacing: &PresentQueuePacing, frame: Option<(u64, u64)>, gpu_us: u64) -> Tick {
        if pacing.take_skip_tick() {
            return Tick::Skipped;
        }
        let start = Instant::now();
        pacing.begin_frame(Some(FrameDeadline {
            interval: REFRESH_120_HZ,
            due: start + REFRESH_120_HZ,
        }));
        if let Some((asked_us, wait_us)) = frame {
            pacing.did_present();
            let asked = start + Duration::from_micros(asked_us);
            pacing.did_wait_for_drawable(
                asked..asked + Duration::from_micros(wait_us),
                Some(Duration::from_micros(gpu_us)),
            );
        }
        Tick::Ran
    }

    #[test]
    fn a_frame_that_waits_for_a_drawable_skips_the_next_tick() {
        let pacing = PresentQueuePacing::default();

        assert_eq!(tick(&pacing, Some((500, 200))), Tick::Ran);
        // Less than half the 7.8 ms left until the target time.
        assert_eq!(tick(&pacing, Some((500, 3_000))), Tick::Ran);
        assert_eq!(
            tick(&pacing, Some((500, 200))),
            Tick::Ran,
            "the tick after a short wait draws"
        );
        // The present queue holds a frame more than usual, so every drawable
        // is in flight and the frame waits until the target time.
        assert_eq!(tick(&pacing, Some((500, 7_800))), Tick::Ran);
        assert_eq!(
            tick(&pacing, None),
            Tick::Skipped,
            "the tick after a wait until the target draws nothing, so the queue drains"
        );
        assert_eq!(
            tick(&pacing, Some((500, 200))),
            Tick::Ran,
            "the tick after it draws the pending frame"
        );
        assert_eq!(tick(&pacing, Some((500, 200))), Tick::Ran);
    }

    #[test]
    fn a_frame_with_long_cpu_work_skips_after_waiting_out_the_refresh() {
        let pacing = PresentQueuePacing::default();

        // Every drawable is in flight, so a frame that asks 6 ms into the
        // tick waits the 2.3 ms left until the target time.
        assert_eq!(tick(&pacing, Some((6_000, 2_300))), Tick::Ran);
        assert_eq!(tick(&pacing, None), Tick::Skipped);

        // A frame that asks for a drawable past the target time.
        assert_eq!(tick(&pacing, Some((9_000, 1_000))), Tick::Ran);
        assert_eq!(
            tick(&pacing, Some((500, 200))),
            Tick::Ran,
            "the tick after a frame late on the CPU and a short wait draws"
        );
    }

    #[test]
    fn a_gpu_bound_window_does_not_skip_ticks() {
        let pacing = PresentQueuePacing::default();

        // Each frame takes the GPU 9 ms, more than a refresh, so every frame
        // waits for a drawable with nothing queued ahead of it.
        let ticks: Vec<Tick> = (0..6)
            .map(|_| tick_after_gpu(&pacing, Some((500, 7_800)), 9_000))
            .collect();
        assert_eq!(
            ticks,
            [
                Tick::Ran,
                Tick::Ran,
                Tick::Ran,
                Tick::Ran,
                Tick::Ran,
                Tick::Ran
            ]
        );
    }

    #[test]
    fn a_fast_gpu_skips_after_every_long_wait() {
        let pacing = PresentQueuePacing::default();

        let ticks: Vec<Tick> = (0..6).map(|_| tick(&pacing, Some((500, 7_800)))).collect();
        assert_eq!(
            ticks,
            [
                Tick::Ran,
                Tick::Skipped,
                Tick::Ran,
                Tick::Skipped,
                Tick::Ran,
                Tick::Skipped
            ]
        );
    }

    #[test]
    fn a_tick_that_did_not_present_ignores_an_earlier_wait() {
        let pacing = PresentQueuePacing::default();
        let start = Instant::now();

        pacing.begin_frame(Some(FrameDeadline {
            interval: REFRESH_120_HZ,
            due: start + REFRESH_120_HZ,
        }));
        pacing.did_wait_for_drawable(start..start + Duration::from_millis(8), None);
        assert!(!pacing.take_skip_tick());
    }

    #[test]
    fn stopping_clears_a_pending_skip() {
        let pacing = PresentQueuePacing::default();

        assert_eq!(tick(&pacing, Some((500, 7_800))), Tick::Ran);
        pacing.stop();
        assert_eq!(
            tick(&pacing, Some((500, 200))),
            Tick::Ran,
            "a restarted link draws on its first tick"
        );
    }

    #[test]
    fn a_tick_deadline_comes_from_its_target_time() {
        let now = Instant::now();
        // Seconds exact in binary: a 7.8125 ms refresh at a reduced frame
        // rate, while `duration` reports the display's fastest, 3.90625 ms.
        assert_eq!(
            FrameDeadline::new(1.0, 1.0078125, 0.00390625, 1.001953125, now),
            Some(FrameDeadline {
                interval: Duration::from_nanos(7_812_500),
                due: now + Duration::from_nanos(5_859_375),
            })
        );
        assert_eq!(
            FrameDeadline::new(1.0, 1.0, 0.00390625, 1.0, now).map(|deadline| deadline.interval),
            Some(Duration::from_nanos(3_906_250)),
            "without a target time after the timestamp, `duration` gives the interval"
        );
        assert_eq!(
            FrameDeadline::new(1.0, 1.0078125, 0.00390625, 1.5, now).map(|deadline| deadline.due),
            Some(now),
            "a tick past its target time is due at once"
        );
        assert_eq!(
            FrameDeadline::new(0.0, 0.0, 0.0, 1.0, now),
            None,
            "a link that hasn't fired reports no interval"
        );

        let pacing = PresentQueuePacing::default();
        pacing.begin_frame(None);
        pacing.did_present();
        pacing.did_wait_for_drawable(now..now + Duration::from_millis(8), None);
        assert!(
            !pacing.take_skip_tick(),
            "without a deadline, a long wait doesn't skip a tick"
        );
    }
}
