/**
 * element-rtpgccbwe:
 *
 * Implements the [Google Congestion Control algorithm](https://datatracker.ietf.org/doc/html/draft-ietf-rmcat-gcc-02).
 *
 * This element should always be placed right before a `rtpsession` and will only work
 * This element should always be placed right before a `rtpsession` and will only work
 * when [twcc](https://datatracker.ietf.org/doc/html/draft-holmer-rmcat-transport-wide-cc-extensions-01) is enabled
 * as the bandwidth estimation relies on it.
 *
 * A growing queue is recognized as the spec describes. The value itself is measured on the
 * packets of each picture: their first ones leave without a gap and show at once what the
 * line carries, so light traffic neither lowers the value nor lets it drift upwards.
 *
 * The element paces the packets on its own streaming thread. The first packets of a picture
 * leave at once and the rest at the estimated bitrate. A transport that spaces the packets
 * itself, such as TCP, gets the whole picture (#rtpgccbwe:paced-by-transport).
 *
 * Nothing is known about a new line. The first packets leave, and the rest waits for their
 * report. Until then #rtpgccbwe:estimated-bitrate is 0. Setting it to 0 opens the line
 * again, for example after the connection moved to another pair of addresses.
 *
 * User should connect to the `rtpgccbwe::notify::estimated-bitrate` signal to make the
 * encoders target that new estimated bitrate (the overall target bitrate of the potentially
 * multiple encoders should match that target bitrate, the application is
 * responsible for determining what bitrate to give to each encode)
 *
 */
use gst::{glib, prelude::*, subclass::prelude::*};
use smallvec::SmallVec;
use std::sync::LazyLock;
use std::{
    collections::VecDeque,
    mem,
    sync::{Condvar, Mutex, MutexGuard},
};
use time::Duration;

type Bitrate = u32;
type BufferList = SmallVec<[gst::Buffer; 10]>;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpgccbwe",
        gst::DebugColorFlags::empty(),
        Some("Google Congestion Controller based bandwidth estimator"),
    )
});

// Table1. Time limit in milliseconds  between packet bursts which  identifies a group
const BURST_TIME: Duration = Duration::milliseconds(5);

// Table1. Initial value for the adaptive threshold
const INITIAL_DEL_VAR_TH: Duration = Duration::microseconds(12500);

// Table1. Time required to trigger an overuse signal
const OVERUSE_TIME_TH: Duration = Duration::milliseconds(10);

// from 5.5 "beta is typically chosen to be in the interval [0.8, 0.95], 0.85 is the RECOMMENDED value."
const BETA: f64 = 0.85;

// `N(i)` is the number of packets received the past T seconds and `L(j)` is
// the payload size of packet j.  A window between 0.5 and 1 second is
// RECOMMENDED.
const PACKETS_RECEIVED_WINDOW: Duration = Duration::milliseconds(1000); // ms

// from "5.4 Over-use detector" ->
// Moreover, del_var_th(i) SHOULD NOT be updated if this condition
// holds:
//
// ```
// |m(i)| - del_var_th(i) > 15
// ```
const MAX_M_MINUS_DEL_VAR_TH: Duration = Duration::milliseconds(15);

// from 5.4 "It is also RECOMMENDED to clamp del_var_th(i) to the range [6, 600]"
const MIN_THRESHOLD: Duration = Duration::milliseconds(6);
const MAX_THRESHOLD: Duration = Duration::milliseconds(600);

// Minimal duration between 2 decisions on the loss
const LOSS_UPDATE_INTERVAL: Duration = Duration::milliseconds(200);
const LOSS_DECREASE_THRESHOLD: f64 = 0.1;

// The traffic of this time on both clocks shows how busy the line is
const DELAY_UPDATE_INTERVAL: Duration = Duration::milliseconds(100);

// Active desktop capture has a minimum 15-fps tier; quiet refinement is spaced
// at 500 ms. Its preceding burst consumes part of that interval, so use 250 ms
// of actual sender silence to separate sparse bursts from active timing. The
// first new burst must not inherit pre-gap groups or a mostly idle rate window.
const SEND_IDLE_GAP: Duration = Duration::milliseconds(250);

const fn ts2dur(t: gst::ClockTime) -> Duration {
    Duration::nanoseconds(t.nseconds() as i64)
}

#[derive(Debug, Clone, Copy)]
struct Packet {
    departure: Duration,
    arrival: Duration, // zero when it was lost
    size: usize,
}

impl Packet {
    fn from_structure(structure: &gst::StructureRef) -> Option<Self> {
        let departure = match structure.get::<gst::ClockTime>("local-ts") {
            Err(e) => {
                gst::fixme!(
                    CAT,
                    "Got packet feedback without local-ts: {:?} - what does that mean?",
                    e
                );
                return None;
            }
            Ok(ts) => ts,
        };
        let arrival = if structure.get::<bool>("lost").unwrap() {
            Duration::ZERO
        } else {
            ts2dur(structure.get::<gst::ClockTime>("remote-ts").unwrap())
        };

        Some(Packet {
            arrival,
            departure: ts2dur(departure),
            size: structure.get::<u32>("size").unwrap() as usize,
        })
    }

    fn arrived(&self) -> Option<Duration> {
        (!self.arrival.is_zero()).then_some(self.arrival)
    }
}

#[derive(Clone)]
struct PacketGroup {
    packets: Vec<Packet>,
    departure: Duration,       // ms
    arrival: Option<Duration>, // ms
}

impl Default for PacketGroup {
    fn default() -> Self {
        Self {
            packets: Default::default(),
            departure: Duration::ZERO,
            arrival: None,
        }
    }
}

impl PacketGroup {
    fn add(&mut self, packet: Packet) {
        if self.departure.is_zero() {
            self.departure = packet.departure;
        }

        self.arrival = Some(
            self.arrival
                .map_or_else(|| packet.arrival, |v| Duration::max(v, packet.arrival)),
        );
        self.packets.push(packet);
    }

    /// Returns the delta between self.arrival_time and @prev_group.arrival_time in ms
    // t(i) - t(i-1)
    fn inter_arrival_time(&self, prev_group: &Self) -> Duration {
        // Should never be called if we haven't gotten feedback for all
        // contained packets
        self.arrival.unwrap() - prev_group.arrival.unwrap()
    }

    fn inter_arrival_time_pkt(&self, next_pkt: &Packet) -> Duration {
        // Should never be called if we haven't gotten feedback for all
        // contained packets
        next_pkt.arrival - self.arrival.unwrap()
    }

    /// Returns the delta between self.departure_time and @prev_group.departure_time in ms
    // T(i) - T(i-1)
    fn inter_departure_time(&self, prev_group: &Self) -> Duration {
        // Should never be called if we haven't gotten feedback for all
        // contained packets
        self.departure - prev_group.departure
    }

    fn inter_departure_time_pkt(&self, next_pkt: &Packet) -> Duration {
        // Should never be called if we haven't gotten feedback for all
        // contained packets
        next_pkt.departure - self.departure
    }

    /// Returns the delta between intern arrival time and inter departure time in ms
    fn inter_delay_variation(&self, prev_group: &Self) -> Duration {
        // Should never be called if we haven't gotten feedback for all
        // contained packets
        self.inter_arrival_time(prev_group) - self.inter_departure_time(prev_group)
    }

    fn inter_delay_variation_pkt(&self, next_pkt: &Packet) -> Duration {
        // Should never be called if we haven't gotten feedback for all
        // contained packets
        self.inter_arrival_time_pkt(next_pkt) - self.inter_departure_time_pkt(next_pkt)
    }
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum NetworkUsage {
    Normal,
    Over,
    Under,
}

/// Simple abstraction over an estimator that allows different estimator
/// implementations, and allows them to be changed at runtime.
trait EstimatorImpl: Send {
    /// Update the estimator.
    fn update(&mut self, prev_group: &PacketGroup, group: &PacketGroup);

    /// Get the estimate that will be compared against the dynamic delay
    /// threshold of GCC. Note that this value will be multiplied by a dynamic
    /// factor before being compared against the threshold.
    fn estimate(&self) -> Duration;

    /// Get the most recent measurement used as input to the estimator.
    /// Typically this will be the most recent inter-group delay variation.
    fn measure(&self) -> Duration;
}

mod kalman_estimator;
use kalman_estimator::KalmanEstimator;

mod linear_regression_estimator;
use linear_regression_estimator::LinearRegressionEstimator;

/// An enum will all known estimators. The active estimator can be changed at
/// runtime through the "estimator" property.
#[derive(Debug, Default, Copy, Clone, glib::Enum)]
#[repr(i32)]
#[enum_type(name = "GstRtpGCCBwEEstimator")]
pub enum Estimator {
    #[default]
    #[enum_value(name = "Use Kalman filter")]
    Kalman = 0,
    #[enum_value(name = "Use linear regression slope")]
    LinearRegression = 1,
}

impl Estimator {
    fn to_impl(self) -> Box<dyn EstimatorImpl> {
        match self {
            Estimator::Kalman => Box::<KalmanEstimator>::default(),
            Estimator::LinearRegression => Box::<LinearRegressionEstimator>::default(),
        }
    }
}

struct Detector {
    group: PacketGroup,              // Packet group that is being filled
    prev_group: Option<PacketGroup>, // Group that is ready to be used once "group" is filled

    // Estimator fields
    estimator: Estimator,
    estimator_impl: Box<dyn EstimatorImpl>,

    // A pause of the sender retires the timing observations before it.
    last_departure: Option<Duration>,
    measurement_start: Option<Duration>,
    delay_observation: u64,

    // Threshold fields
    threshold: Duration,
    last_threshold_update: Option<Duration>,
    num_deltas: i64,

    // Overuse related fields
    increasing_counter: u32,
    last_overuse_estimate: Duration,
    last_use_detector_update: Option<Duration>,
    increasing_duration: Duration,

    // Current network usage state
    usage: NetworkUsage,
}

// Monitors network overuse through delay
impl Detector {
    fn new(estimator: Estimator) -> Self {
        Detector {
            group: Default::default(),
            prev_group: Default::default(),

            estimator,
            estimator_impl: estimator.to_impl(),

            last_departure: None,
            measurement_start: None,
            delay_observation: 0,

            threshold: INITIAL_DEL_VAR_TH,
            last_threshold_update: None,
            num_deltas: 0,

            last_use_detector_update: None,
            increasing_counter: 0,
            last_overuse_estimate: Duration::ZERO,
            increasing_duration: Duration::ZERO,

            usage: NetworkUsage::Normal,
        }
    }

    fn set_estimator(&mut self, estimator: Estimator) {
        self.estimator = estimator;
        self.estimator_impl = estimator.to_impl();
    }

    fn restart_timing(&mut self, departure: Duration) {
        *self = Self {
            delay_observation: self.delay_observation,
            measurement_start: Some(departure),
            ..Self::new(self.estimator)
        };
    }

    /// `now` is when the report arrived. True when it completed an observation, false when
    /// it says nothing new about the delay (a small burst, reordered packets, or only loss).
    fn update(&mut self, now: Duration, packets: &[Packet]) -> bool {
        let observation = self.delay_observation;
        for pkt in packets {
            if self
                .measurement_start
                .is_some_and(|start| pkt.departure < start)
            {
                continue;
            }
            if self
                .last_departure
                .is_some_and(|last| pkt.departure - last >= SEND_IDLE_GAP)
            {
                self.restart_timing(pkt.departure);
            }
            self.last_departure = Some(
                self.last_departure
                    .map_or(pkt.departure, |last| last.max(pkt.departure)),
            );

            if pkt.arrived().is_none() {
                continue;
            }

            if self.group.arrival.is_none() {
                self.group.add(*pkt);

                continue;
            }

            if pkt.arrival < self.group.arrival.unwrap() {
                // ignore out of order arrivals
                continue;
            }

            if pkt.departure >= self.group.departure {
                if self.group.inter_departure_time_pkt(pkt) < BURST_TIME {
                    self.group.add(*pkt);
                    continue;
                }

                // 5.2 Pre-filtering
                //
                // A Packet which has an inter-arrival time less than burst_time and
                // an inter-group delay variation d(i) less than 0 is considered
                // being part of the current group of packets.
                if self.group.inter_arrival_time_pkt(pkt) < BURST_TIME
                    && self.group.inter_delay_variation_pkt(pkt) < Duration::ZERO
                {
                    self.group.add(*pkt);
                    continue;
                }

                let group = mem::take(&mut self.group);
                gst::trace!(
                    CAT,
                    "Packet group done: {:?}",
                    gst::ClockTime::from_nseconds(group.departure.whole_nanoseconds() as u64)
                );
                if let Some(prev_group) = self.prev_group.replace(group.clone()) {
                    // 5.3 Arrival-time filter
                    self.estimator_impl.update(&prev_group, &group);
                    // 5.4 Over-use detector
                    self.overuse_filter(now);
                }
            } else {
                gst::debug!(
                    CAT,
                    "Ignoring packet departed at {:?} as we got feedback too late",
                    gst::ClockTime::from_nseconds(pkt.departure.whole_nanoseconds() as u64)
                );
            }
        }
        self.delay_observation != observation
    }

    fn compare_threshold(&mut self, now: Duration) -> (NetworkUsage, Duration) {
        // FIXME: It is unclear where that factor is coming from but all
        // implementations we found have it (libwebrtc, pion, jitsi...), and the
        // algorithm does not work without it.
        const MAX_DELTAS: i64 = 60;

        self.num_deltas += 1;
        if self.num_deltas < 2 {
            return (NetworkUsage::Normal, self.estimator_impl.estimate());
        }

        let amplified_estimate = Duration::nanoseconds(
            self.estimator_impl.estimate().whole_nanoseconds() as i64
                * i64::min(self.num_deltas, MAX_DELTAS),
        );
        let usage = if amplified_estimate > self.threshold {
            NetworkUsage::Over
        } else if amplified_estimate.whole_nanoseconds() < -self.threshold.whole_nanoseconds() {
            NetworkUsage::Under
        } else {
            NetworkUsage::Normal
        };

        self.update_threshold(now, &amplified_estimate);

        (usage, amplified_estimate)
    }

    fn update_threshold(&mut self, now: Duration, estimate: &Duration) {
        const K_U: f64 = 0.01; // Table1. Coefficient for the adaptive threshold
        const K_D: f64 = 0.00018; // Table1. Coefficient for the adaptive threshold
        const MAX_TIME_DELTA: Duration = Duration::milliseconds(100);

        if self.last_threshold_update.is_none() {
            self.last_threshold_update = Some(now);
        }

        let abs_estimate = estimate.abs();
        if abs_estimate > self.threshold + MAX_M_MINUS_DEL_VAR_TH {
            self.last_threshold_update = Some(now);
            return;
        }

        let k = if abs_estimate < self.threshold {
            K_D
        } else {
            K_U
        };
        let time_delta = (now - self.last_threshold_update.unwrap()).min(MAX_TIME_DELTA);
        let d = abs_estimate - self.threshold;
        let add = k * d.whole_milliseconds() as f64 * time_delta.whole_milliseconds() as f64;

        self.threshold += Duration::nanoseconds((add * 100. * 1_000.) as i64);
        self.threshold = self.threshold.clamp(MIN_THRESHOLD, MAX_THRESHOLD);
        self.last_threshold_update = Some(now);
    }

    fn overuse_filter(&mut self, now: Duration) {
        self.delay_observation = self.delay_observation.wrapping_add(1);
        let (th_usage, amplified_estimate) = self.compare_threshold(now);

        let delta = now - self.last_use_detector_update.replace(now).unwrap_or(now);
        match th_usage {
            NetworkUsage::Over => {
                self.increasing_duration += delta;
                self.increasing_counter += 1;

                if self.increasing_duration > OVERUSE_TIME_TH
                    && self.increasing_counter > 1
                    && amplified_estimate > self.last_overuse_estimate
                {
                    self.usage = NetworkUsage::Over;
                }
            }
            NetworkUsage::Under | NetworkUsage::Normal => {
                self.increasing_duration = Duration::ZERO;
                self.increasing_counter = 0;

                self.usage = th_usage;
            }
        }
        gst::log!(
            CAT,
            "{:?} - measure: {} - estimate: {} - amp_est: {} - th: {} - inc_dur: {} - inc_cnt: {}",
            th_usage,
            self.estimator_impl.measure(),
            self.estimator_impl.estimate(),
            amplified_estimate,
            self.threshold,
            self.increasing_duration,
            self.increasing_counter,
        );
        self.last_overuse_estimate = amplified_estimate;
    }
}

mod line;
use line::Line;

/// The marker bit of the RTP header is set in the last packet of a picture.
fn ends_picture(buffer: &gst::Buffer) -> bool {
    let mut byte = [0];
    buffer.copy_to_slice(1, &mut byte).is_ok() && byte[0] & 0x80 != 0
}

struct State {
    line: Line,
    paced_by_transport: bool,

    // Packets that have not left yet, the next one first
    buffers: VecDeque<gst::Buffer>,
    // How many packets of the picture that is leaving have left
    packets_of_picture: usize,
    // When the line will have taken what left of this picture. None: not known, or the
    // picture has not begun. A pause between pictures earns nothing.
    free_at: Option<Duration>,

    flow_return: Result<gst::FlowSuccess, gst::FlowError>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            line: Line::new(Estimator::default()),
            paced_by_transport: false,
            buffers: Default::default(),
            packets_of_picture: 0,
            free_at: None,
            flow_return: Err(gst::FlowError::Flushing),
        }
    }
}

impl State {
    /// Takes the packets of one picture that may leave now.
    fn leaving(&mut self, now: Duration) -> BufferList {
        let mut list = BufferList::new();
        while self.next_departure(now).is_some_and(|at| at <= now)
            && let Some(buffer) = self.buffers.pop_front()
        {
            let size = buffer.size();
            let ends = ends_picture(&buffer);
            self.line
                .leaves(now, size, self.packets_of_picture == 0, ends);
            list.push(buffer);
            if ends {
                self.packets_of_picture = 0;
                self.free_at = None;
                break;
            }
            self.packets_of_picture += 1;
            self.free_at = self
                .line
                .time_for(size)
                .map(|time| self.free_at.unwrap_or(now) + time);
        }
        list
    }

    /// Logs a change of the value. The application may show every line of this level.
    fn change(
        &mut self,
        bwe: &super::BandwidthEstimator,
        action: impl FnOnce(&mut Line) -> bool,
    ) -> bool {
        let before = self.line.rate();
        let changed = action(&mut self.line);
        if changed {
            gst::info!(
                CAT,
                obj = bwe,
                "{}: {before} => {} b/s",
                self.line.reason,
                self.line.rate()
            );
        }
        changed
    }

    /// When the first waiting packet may leave. None: only after a report.
    fn next_departure(&self, now: Duration) -> Option<Duration> {
        if !self.line.admits() {
            return None;
        }
        if self.paced_by_transport || self.packets_of_picture < line::FRONT {
            return Some(now);
        }
        Some(self.free_at.unwrap_or(now))
    }

    /// When something is due although nothing comes in.
    fn wake_at(&self, now: Duration) -> Option<Duration> {
        let departure = (!self.buffers.is_empty())
            .then(|| self.next_departure(now))
            .flatten();
        [departure, self.line.due()].into_iter().flatten().min()
    }
}

pub struct BandwidthEstimator {
    state: Mutex<State>,
    ready: Condvar,
    // The reports give the departures in this clock.
    clock: gst::Clock,

    srcpad: gst::Pad,
    sinkpad: gst::Pad,
}

impl BandwidthEstimator {
    fn now(&self) -> Duration {
        ts2dur(self.clock.time())
    }

    fn push_list(&self, list: BufferList) -> Result<gst::FlowSuccess, gst::FlowError> {
        let mut res = Ok(gst::FlowSuccess::Ok);
        for buf in list {
            res = self.srcpad.push(buf);
            if res.is_err() {
                break;
            }
        }

        if res.is_err() {
            let mut state = self.state.lock().unwrap();
            if state.flow_return.is_ok() {
                state.flow_return = res;
            }
        }

        res
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, now: Duration) -> MutexGuard<'a, State> {
        match state.wake_at(now) {
            Some(at) => {
                let time = (at - now).max(Duration::ZERO).unsigned_abs();
                self.ready.wait_timeout(state, time).unwrap().0
            }
            None => self.ready.wait(state).unwrap(),
        }
    }

    fn start_task(&self, bwe: &super::BandwidthEstimator) -> Result<(), glib::BoolError> {
        let weak_bwe = bwe.downgrade();
        let weak_pad = self.srcpad.downgrade();

        self.srcpad.start_task(move || {
            let pause = || {
                if let Some(pad) = weak_pad.upgrade() {
                    let _ = pad.pause_task();
                }
            };
            let bwe = weak_bwe
                .upgrade()
                .expect("bwe destroyed while its srcpad task is still running?");

            let (list, changed) = {
                let imp = bwe.imp();
                let mut state = imp.state.lock().unwrap();
                loop {
                    if state.flow_return.is_err() {
                        drop(state);
                        return pause();
                    }
                    let now = imp.now();
                    let changed = state.change(&bwe, |line| line.overdue(now));
                    let list = state.leaving(now);
                    if changed || !list.is_empty() {
                        break (list, changed);
                    }
                    state = imp.wait(state, now);
                }
            };
            if changed {
                bwe.notify("estimated-bitrate");
            }
            if !list.is_empty()
                && let Err(err) = bwe.imp().push_list(list)
            {
                if err != gst::FlowError::Flushing {
                    gst::error!(CAT, obj = bwe, "pause task, reason: {err:?}");
                }
                pause()
            }
        })?;

        Ok(())
    }

    fn src_activatemode(
        &self,
        _pad: &gst::Pad,
        bwe: &super::BandwidthEstimator,
        mode: gst::PadMode,
        active: bool,
    ) -> Result<(), gst::LoggableError> {
        if let gst::PadMode::Push = mode {
            if active {
                self.state.lock().unwrap().flow_return = Ok(gst::FlowSuccess::Ok);
                self.start_task(bwe)?;
            } else {
                self.state.lock().unwrap().flow_return = Err(gst::FlowError::Flushing);
                self.ready.notify_one();
                self.srcpad.stop_task()?;
                let buffers = mem::take(&mut self.state.lock().unwrap().buffers);
                drop(buffers);
            }

            Ok(())
        } else {
            Err(gst::LoggableError::new(
                *CAT,
                glib::bool_error!("Unsupported pad mode {mode:?}"),
            ))
        }
    }
}

#[glib::object_subclass]
impl ObjectSubclass for BandwidthEstimator {
    const NAME: &'static str = "GstRtpGCCBwE";
    type Type = super::BandwidthEstimator;
    type ParentType = gst::Element;

    fn with_class(klass: &Self::Class) -> Self {
        let templ = klass.pad_template("sink").unwrap();
        let sinkpad = gst::Pad::builder_from_template(&templ)
            .chain_function(|_pad, parent, buffer| {
                BandwidthEstimator::catch_panic_pad_function(
                    parent,
                    || Err(gst::FlowError::Error),
                    |this| {
                        let mut state = this.state.lock().unwrap();
                        let result = state.flow_return?;
                        let wake = state.buffers.is_empty();
                        state.buffers.push_back(buffer);
                        drop(state);
                        if wake {
                            this.ready.notify_one();
                        }
                        Ok(result)
                    },
                )
            })
            .flags(gst::PadFlags::PROXY_CAPS | gst::PadFlags::PROXY_ALLOCATION)
            .build();

        let templ = klass.pad_template("src").unwrap();
        let srcpad = gst::Pad::builder_from_template(&templ)
            .event_function(|pad, parent, event| {
                BandwidthEstimator::catch_panic_pad_function(
                    parent,
                    || false,
                    |this| {
                        let bwe = this.obj();

                        if let Some(structure) = event.structure()
                            && structure.name() == "RTPTWCCPackets" {
                                let varray = structure.get::<glib::ValueArray>("packets").unwrap();
                                let packets = varray
                                    .iter()
                                    .filter_map(|s| {
                                        Packet::from_structure(&s.get::<gst::Structure>().unwrap())
                                    })
                                    .collect::<Vec<Packet>>();

                                // The list of packets could be empty once parsed
                                if !packets.is_empty() {
                                    let changed = this
                                        .state
                                        .lock()
                                        .unwrap()
                                        .change(&bwe, |line| line.report(this.now(), &packets));
                                    // The opening and the wait for a report go on from here.
                                    this.ready.notify_one();

                                    if changed {
                                        bwe.notify("estimated-bitrate")
                                    }
                                }
                            }

                        gst::Pad::event_default(pad, parent, event)
                    },
                )
            })
            .activatemode_function(|pad, parent, mode, active| {
                BandwidthEstimator::catch_panic_pad_function(
                    parent,
                    || {
                        Err(gst::loggable_error!(
                            CAT,
                            "Panic activating src pad with mode"
                        ))
                    },
                    |this| this.src_activatemode(pad, &this.obj(), mode, active),
                )
            })
            .flags(gst::PadFlags::PROXY_CAPS | gst::PadFlags::PROXY_ALLOCATION)
            .build();

        Self {
            state: Default::default(),
            ready: Condvar::new(),
            clock: gst::SystemClock::obtain(),
            srcpad,
            sinkpad,
        }
    }
}

impl ObjectImpl for BandwidthEstimator {
    fn constructed(&self) {
        self.parent_constructed();

        let obj = self.obj();
        obj.add_pad(&self.sinkpad).unwrap();
        obj.add_pad(&self.srcpad).unwrap();
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                /*
                 *  gcc:estimated-bitrate:
                 *
                 * Currently computed network bitrate, should be used
                 * to set encoders bitrate.
                 */
                glib::ParamSpecUInt::builder("estimated-bitrate")
                    .nick("Estimated Bitrate")
                    .blurb("Currently estimated bitrate, 0 while the line is unknown. Setting 0 opens the line again")
                    .default_value(0)
                    .mutable_playing()
                    .build(),
                /*
                 *  gcc:paced-by-transport:
                 *
                 * A transport such as TCP spaces the packets itself. It gets each
                 * picture as a whole.
                 */
                glib::ParamSpecBoolean::builder("paced-by-transport")
                    .nick("Paced By Transport")
                    .blurb("Whether the transport spaces the packets itself, so that a picture leaves as a whole")
                    .default_value(false)
                    .mutable_playing()
                    .build(),
                /*
                 *  gcc:waiting-bytes:
                 *
                 * What came in and has not left yet. A new picture would wait behind it.
                 */
                glib::ParamSpecUInt::builder("waiting-bytes")
                    .nick("Waiting Bytes")
                    .blurb("Bytes that came in and have not left yet")
                    .read_only()
                    .build(),
                glib::ParamSpecEnum::builder_with_default("estimator", Estimator::default())
                    .nick("Estimator")
                    .blurb("How to calculate the delay estimate that will be compared against the dynamic delay threshold.")
                    .mutable_ready()
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut state = self.state.lock().unwrap();
        match pspec.name() {
            "estimated-bitrate" => {
                let bitrate = value.get::<Bitrate>().expect("type checked upstream");
                state.line.set_rate((bitrate > 0).then_some(bitrate as f64));
                state.free_at = None;
            }
            "paced-by-transport" => {
                state.paced_by_transport = value.get().expect("type checked upstream");
            }
            "estimator" => {
                state
                    .line
                    .detector
                    .set_estimator(value.get().expect("type checked upstream"));
            }
            _ => unimplemented!(),
        }
        self.ready.notify_one();
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let state = self.state.lock().unwrap();
        match pspec.name() {
            "estimated-bitrate" => state.line.rate().to_value(),
            "paced-by-transport" => state.paced_by_transport.to_value(),
            "waiting-bytes" => {
                let bytes = state.buffers.iter().map(|buffer| buffer.size()).sum::<usize>();
                (bytes as u32).to_value()
            }
            "estimator" => state.line.detector.estimator.to_value(),
            _ => unimplemented!(),
        }
    }
}

impl GstObjectImpl for BandwidthEstimator {}

impl ElementImpl for BandwidthEstimator {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static ELEMENT_METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Google Congestion Control bandwidth estimator",
                "Network/WebRTC/RTP/Filter",
                "Estimates current network bandwidth using the Google Congestion Control algorithm \
                 notifying about it through the 'bitrate' property",
                "Thibault Saunier <tsaunier@igalia.com>",
            )
        });

        Some(&*ELEMENT_METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst::Caps::builder_full()
                .structure(gst::Structure::builder("application/x-rtp").build())
                .build();

            let sinkpad_template = gst::PadTemplate::new(
                "sink",
                gst::PadDirection::Sink,
                gst::PadPresence::Always,
                &caps,
            )
            .unwrap();

            let srcpad_template = gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &caps,
            )
            .unwrap();

            vec![sinkpad_template, srcpad_template]
        });

        PAD_TEMPLATES.as_ref()
    }
}

#[cfg(test)]
mod tests;
