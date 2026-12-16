/**
 * element-rtpgccbwe:
 *
 * Implements the [Google Congestion Control algorithm](https://datatracker.ietf.org/doc/html/draft-ietf-rmcat-gcc-02).
 *
 * This element should always be placed right before a `rtpsession` and will only work
 * when [twcc](https://datatracker.ietf.org/doc/html/draft-holmer-rmcat-transport-wide-cc-extensions-01) is enabled
 * as the bandwidth estimation relies on it.
 *
 * This element implements the pacing as describe in the spec by running its
 * own streaming thread on its srcpad. It implements the mathematic as closely
 * to the specs as possible and sets the #rtpgccbwe:estimated-bitrate property
 * each time a new estimate is produced. User should connect to the
 * `rtpgccbwe::notify::estimated-bitrate` signal to make the encoders target
 * that new estimated bitrate (the overall target bitrate of the potentially
 * multiple encoders should match that target bitrate, the application is
 * responsible for determining what bitrate to give to each encode)
 *
 */
use gst::{glib, prelude::*, subclass::prelude::*};
use smallvec::SmallVec;
use std::sync::LazyLock;
use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    fmt::Debug,
    mem,
    sync::{Condvar, Mutex},
    time::Instant,
};
use time::Duration;

type Bitrate = u32;
type BufferList = SmallVec<[gst::Buffer; 10]>;

const DEFAULT_MIN_BITRATE: Bitrate = 1000;
const DEFAULT_ESTIMATED_BITRATE: Bitrate = 2_048_000;
const DEFAULT_MAX_BITRATE: Bitrate = 8_192_000;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "rtpgccbwe",
        gst::DebugColorFlags::empty(),
        Some("Google Congestion Controller based bandwidth estimator"),
    )
});

// Table1. Time limit in milliseconds  between packet bursts which  identifies a group
const BURST_TIME: Duration = Duration::milliseconds(5);

// The pacer leaks packets rather than retaining more than this much media.
const PACER_WINDOW: Duration = Duration::milliseconds(30);

// Table1. Initial value for the adaptive threshold
const INITIAL_DEL_VAR_TH: Duration = Duration::microseconds(12500);

// Table1. Time required to trigger an overuse signal
const OVERUSE_TIME_TH: Duration = Duration::milliseconds(10);

// from 5.5 "beta is typically chosen to be in the interval [0.8, 0.95], 0.85 is the RECOMMENDED value."
const BETA: f64 = 0.85;

// From "5.5 Rate control" It is RECOMMENDED to measure this average and
// standard deviation with an exponential moving average with the smoothing
// factor 0.5 (NOTE: the spec mentions 0.95 here but in the equations it is 0.5
// and other implementations use 0.5), as it is expected that this average
// covers multiple occasions at which we are in the Decrease state.
const MOVING_AVERAGE_SMOOTHING_FACTOR: f64 = 0.5;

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

// From 5.5 ""Close" is defined as three standard deviations around this average"
const STANDARD_DEVIATION_CLOSE_NUM: f64 = 3.;

// Minimal duration between 2 updates on the lost based rate controller
const LOSS_UPDATE_INTERVAL: Duration = Duration::milliseconds(200);
const LOSS_DECREASE_THRESHOLD: f64 = 0.1;
const LOSS_INCREASE_THRESHOLD: f64 = 0.02;
const LOSS_INCREASE_FACTOR: f64 = 1.05;

// Minimal duration between 2 updates on the lost based rate controller
const DELAY_UPDATE_INTERVAL: Duration = Duration::milliseconds(100);

// Active desktop capture has a minimum 15-fps tier; quiet refinement is spaced
// at 500 ms. Its preceding burst consumes part of that interval, so use 250 ms
// of actual sender silence to separate sparse bursts from active timing. The
// first new burst must not inherit pre-gap groups or a mostly idle rate window.
const SEND_IDLE_GAP: Duration = Duration::milliseconds(250);

const ROUND_TRIP_TIME_WINDOW_SIZE: usize = 100;

const fn ts2dur(t: gst::ClockTime) -> Duration {
    Duration::nanoseconds(t.nseconds() as i64)
}

#[derive(Debug)]
enum BandwidthEstimationOp {
    /// Don't update target bitrate
    Hold,
    /// Decrease target bitrate
    #[allow(unused)]
    Decrease(String /* reason */),
    #[allow(unused)]
    Increase(String /* reason */),
}

#[derive(Debug, Clone, Copy)]
enum ControllerType {
    // Running the "delay-based controller"
    Delay,
    // Running the "loss based controller"
    Loss,
}

#[derive(Debug, Clone, Copy)]
struct Packet {
    departure: Duration,
    arrival: Duration,
    size: usize,
    seqnum: u64,
}

fn human_kbits<T: Into<f64>>(bits: T) -> String {
    format!("{:.2}kb", (bits.into() / 1_000.))
}

impl Packet {
    fn from_structure(structure: &gst::StructureRef) -> Option<Self> {
        let lost = structure.get::<bool>("lost").unwrap();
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

        let seqnum = structure.get::<u32>("seqnum").unwrap() as u64;
        if lost {
            return Some(Packet {
                arrival: Duration::ZERO,
                departure: ts2dur(departure),
                size: structure.get::<u32>("size").unwrap() as usize,
                seqnum,
            });
        }

        let arrival = structure.get::<gst::ClockTime>("remote-ts").unwrap();

        Some(Packet {
            arrival: ts2dur(arrival),
            departure: ts2dur(departure),
            size: structure.get::<u32>("size").unwrap() as usize,
            seqnum,
        })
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

    last_received_packets: BTreeMap<u64, Packet>, // Order by seqnums, front is the newest, back is the oldest

    // Last loss update
    last_loss_update: Option<Instant>,
    // Moving average of the packet loss
    loss_average: f64,
    last_loss_departure: Option<Duration>,

    // Estimator fields
    estimator: Estimator,
    estimator_impl: Box<dyn EstimatorImpl>,

    // Timing observations have their own lifetime; TWCC sequence numbers and
    // the sender's bitrate budget continue across an application-limited gap.
    last_departure: Option<Duration>,
    measurement_start: Option<Duration>,
    measurement_generation: u64,
    delay_observation: u64,

    // Threshold fields
    threshold: Duration,
    last_threshold_update: Option<Instant>,
    num_deltas: i64,

    // Overuse related fields
    increasing_counter: u32,
    last_overuse_estimate: Duration,
    last_use_detector_update: Instant,
    increasing_duration: Duration,

    // round-trip-time estimations
    rtts: VecDeque<Duration>,
    clock: gst::Clock,

    // Current network usage state
    usage: NetworkUsage,

    twcc_extended_seqnum: u64,
}

// Monitors packet loss and network overuse through because of delay
impl Debug for Detector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Network Usage: {:?}. Effective bitrate: {}ps - Measure: {} Estimate: {} threshold {} - overuse_estimate {}",
            self.usage,
            human_kbits(self.effective_bitrate()),
            self.estimator_impl.measure(),
            self.estimator_impl.estimate(),
            self.threshold,
            self.last_overuse_estimate,
        )
    }
}

impl Detector {
    fn new(estimator: Estimator) -> Self {
        Detector {
            group: Default::default(),
            prev_group: Default::default(),

            /* Smallish value to hold PACKETS_RECEIVED_WINDOW packets */
            last_received_packets: BTreeMap::new(),

            last_loss_update: None,
            loss_average: 0.,
            last_loss_departure: None,

            estimator,
            estimator_impl: estimator.to_impl(),
            last_departure: None,
            measurement_start: None,
            measurement_generation: 0,
            delay_observation: 0,

            threshold: INITIAL_DEL_VAR_TH,
            last_threshold_update: None,
            num_deltas: 0,

            last_use_detector_update: Instant::now(),
            increasing_counter: 0,
            last_overuse_estimate: Duration::ZERO,
            increasing_duration: Duration::ZERO,

            rtts: Default::default(),
            clock: gst::SystemClock::obtain(),

            usage: NetworkUsage::Normal,

            twcc_extended_seqnum: 0,
        }
    }

    fn loss_ratio(&self) -> f64 {
        self.loss_average
    }

    fn update_last_received_packets(&mut self, packet: Packet) {
        self.last_received_packets.insert(packet.seqnum, packet);
        self.evict_old_received_packets();
    }

    fn evict_old_received_packets(&mut self) {
        let last_arrival = self.newest_packet_in_window_ts();
        while last_arrival > self.oldest_packet_in_window_ts()
            && last_arrival - self.oldest_packet_in_window_ts() > PACKETS_RECEIVED_WINDOW
        {
            let oldest_seqnum = *self.last_received_packets.iter().next().unwrap().0;
            self.last_received_packets.remove(&oldest_seqnum);
        }
        // In the case of a possible wraparound due to reference time exceeding 24 bits
        // remove values that are chronologically incorrect. This *shouldn't* happen, but
        // if the input data contains a wraparound, memory will start leaking otherwise.
        // Simply checking the size of the map won't work, as the data accumulated will then
        // be incorrect; the map has to be wiped when such data arrives.
        // The value of whole_days() is picked to simply be very high. If the timestamp jumps
        // 24 hours then an error must have occured. It could have been any very large number.
        while last_arrival < self.oldest_packet_in_window_ts()
            && (self.oldest_packet_in_window_ts() - last_arrival).whole_days() > 0
        {
            let oldest_seqnum = *self.last_received_packets.iter().next().unwrap().0;
            self.last_received_packets.remove(&oldest_seqnum);
        }
    }

    fn newest_packet_in_window_ts(&self) -> Duration {
        self.last_received_packets
            .iter()
            .next_back()
            .unwrap()
            .1
            .arrival
    }

    /// Returns the effective received bitrate during the last PACKETS_RECEIVED_WINDOW
    fn effective_bitrate(&self) -> Bitrate {
        if self.last_received_packets.is_empty() {
            return 0;
        }

        let duration = self
            .last_received_packets
            .iter()
            .next_back()
            .unwrap()
            .1
            .arrival
            - self.last_received_packets.iter().next().unwrap().1.arrival;
        let bits = self
            .last_received_packets
            .values()
            .map(|p| p.size as f64)
            .sum::<f64>()
            * 8.;

        (bits / (duration.whole_nanoseconds() as f64 / gst::ClockTime::SECOND.nseconds() as f64))
            as Bitrate
    }

    fn clean_feedback(&self) -> bool {
        // The receive-rate window omits lost packets. Wait until it can
        // represent offered load again, even if the loss average has decayed.
        self.loss_ratio() < LOSS_INCREASE_THRESHOLD
            && self.last_loss_departure.is_none_or(|loss| {
                self.last_departure
                    .is_some_and(|last| last - loss > PACKETS_RECEIVED_WINDOW)
                    && self
                        .last_received_packets
                        .first_key_value()
                        .is_some_and(|(_, p)| p.departure > loss)
            })
    }

    // Measure the same recent bytes on both clocks. A service drop can
    // stretch a short send into a full receive interval. An increase needs
    // a full interval on both clocks since the previous step.
    fn recent_delivery(&self, since: Option<Duration>) -> Option<DeliveryInterval> {
        let last = self.last_received_packets.last_key_value()?.1;
        if !self.clean_feedback() || self.last_departure != Some(last.departure) {
            return None;
        }
        let mut newer = last;
        let mut bytes = 0u64;
        let mut peak = last.arrival - last.departure;
        let mut baseline = peak;
        for packet in self.last_received_packets.values().rev() {
            if since.is_some_and(|start| packet.departure < start)
                || packet.departure > newer.departure
                || packet.arrival > newer.arrival
                || newer.seqnum - packet.seqnum > 1
                || newer.departure - packet.departure >= DELAY_UPDATE_INTERVAL
                || newer.arrival - packet.arrival >= DELAY_UPDATE_INTERVAL
            {
                return None;
            }
            let delay = packet.arrival - packet.departure;
            baseline = baseline.min(delay);
            peak = peak.max(delay);
            let sent = last.departure - packet.departure;
            let received = last.arrival - packet.arrival;
            if received >= DELAY_UPDATE_INTERVAL
                && (since.is_none() || sent >= DELAY_UPDATE_INTERVAL)
            {
                // The opening packet precedes the measured service interval.
                if sent <= BURST_TIME {
                    return None;
                }
                let bits = bytes as f64 * 8.;
                let growth = self
                    .last_completed_packet()
                    .filter(|p| p.departure > packet.departure && p.departure < last.departure)
                    .map_or(Duration::ZERO, |p| {
                        (p.arrival - p.departure).min(last.arrival - last.departure) - delay
                    });
                return Some(DeliveryInterval {
                    departure: last.departure,
                    sent_bps: bits / sent.as_seconds_f64(),
                    received_bps: bits / received.as_seconds_f64(),
                    baseline,
                    peak,
                    growth,
                });
            }
            bytes += packet.size as u64;
            newer = packet;
        }
        None
    }

    fn rising_queue_rate(&self, estimate: Bitrate) -> Option<Bitrate> {
        let interval = self.recent_delivery(None)?;
        // A single late closing packet cannot establish a capacity drop.
        if interval.growth <= PACER_WINDOW || interval.sent_bps < BETA * estimate as f64 {
            return None;
        }
        Some(interval.received_bps as Bitrate)
    }

    fn last_completed_packet(&self) -> Option<&Packet> {
        self.prev_group.as_ref()?.packets.last()
    }

    fn minimum_delay(&self) -> Option<Duration> {
        self.last_received_packets
            .values()
            .map(|p| p.arrival - p.departure)
            .min()
    }

    // Only the sender's rate can distinguish unused budget from a receiver
    // delivering less than a busy sender offered. Use the same packets on
    // both clocks. Absolute timestamps are never assumed to be synchronized.
    fn underused_window(
        &self,
        estimate: Bitrate,
        received: Bitrate,
        previous: Option<&DelayRecovery>,
    ) -> Option<DelayRecovery> {
        let first = self.last_received_packets.first_key_value()?.1;
        let last = self.last_received_packets.last_key_value()?.1;
        let sent_span = last.departure - first.departure;
        let received_span = last.arrival - first.arrival;
        if sent_span < DELAY_UPDATE_INTERVAL || received_span < DELAY_UPDATE_INTERVAL {
            return None;
        }
        let offered = received as f64 * (received_span / sent_span);
        if offered >= BETA * estimate as f64 {
            return None;
        }

        let baseline_delay = self.minimum_delay()?;
        // Keep the earlier baseline while the rate window slides forward.
        let baseline_delay =
            previous.map_or(baseline_delay, |p| p.baseline_delay.min(baseline_delay));
        Some(DelayRecovery {
            started: previous.map_or(last.departure, |p| p.started),
            departure: last.departure,
            ceiling: previous.map_or(estimate, |p| p.ceiling.max(estimate)),
            baseline_delay,
            service_limit: None,
        })
    }

    // Either a completed group or its closing packet can expose a backlog.
    fn deep_queue(&self, baseline: Duration) -> bool {
        let current = self.last_received_packets.last_key_value().map(|(_, p)| p);
        [current, self.last_completed_packet()]
            .into_iter()
            .flatten()
            .any(|p| p.arrival - p.departure - baseline > PACER_WINDOW)
    }

    fn oldest_packet_in_window_ts(&self) -> Duration {
        self.last_received_packets.iter().next().unwrap().1.arrival
    }

    fn update_rtts(&mut self, packets: &Vec<Packet>) {
        let mut rtt = Duration::nanoseconds(i64::MAX);
        let now = ts2dur(self.clock.time());
        for packet in packets {
            rtt = (now - packet.departure).min(rtt);
        }

        self.rtts.push_back(rtt);
        if self.rtts.len() > ROUND_TRIP_TIME_WINDOW_SIZE {
            self.rtts.pop_front();
        }
    }

    fn rtt(&self) -> Duration {
        Duration::nanoseconds(
            (self
                .rtts
                .iter()
                .map(|d| d.whole_nanoseconds() as f64)
                .sum::<f64>()
                / self.rtts.len() as f64) as i64,
        )
    }

    fn restart_timing(&mut self, departure: Duration) {
        let seqnum = self.twcc_extended_seqnum;
        let observation = self.delay_observation;
        let generation = self.measurement_generation.wrapping_add(1);
        let loss_average = self.loss_average;
        let last_loss_update = self.last_loss_update;
        let last_loss_departure = self.last_loss_departure;
        let clock = self.clock.clone();
        *self = Self::new(self.estimator);
        self.twcc_extended_seqnum = seqnum;
        self.delay_observation = observation;
        self.measurement_generation = generation;
        // Loss remains independent of the discarded delay history. In
        // particular, loss in this feedback batch must still reduce the rate.
        self.loss_average = loss_average;
        self.last_loss_update = last_loss_update;
        self.last_loss_departure = last_loss_departure;
        self.clock = clock;
        self.measurement_start = Some(departure);
    }

    // False means every packet belongs to an already retired timing interval.
    fn update(&mut self, packets: &mut Vec<Packet>) -> bool {
        let mut lost_packets = 0.;
        let mut n_packets = 0;
        for pkt in packets.iter_mut() {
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
            n_packets += 1;
            // We know feedbacks packets will arrive "soon" after the packets they are reported for or considered
            // lost so we can make the assumption that
            let mut seqnum = pkt.seqnum + (self.twcc_extended_seqnum & !0xffff_u64);

            if seqnum < self.twcc_extended_seqnum {
                let diff = self.twcc_extended_seqnum.overflowing_sub(seqnum).0;

                if diff > i16::MAX as u64 {
                    seqnum += 1 << 16;
                }
            } else {
                let diff = seqnum.overflowing_sub(self.twcc_extended_seqnum).0;

                if diff > i16::MAX as u64 {
                    if seqnum < 1 << 16 {
                        eprintln!(
                            "Cannot unwrap, any wrapping took place yet. Returning 0 without updating extended timestamp."
                        );
                    } else {
                        seqnum -= 1 << 16;
                    }
                }
            }

            self.twcc_extended_seqnum = u64::max(seqnum, self.twcc_extended_seqnum);

            pkt.seqnum = seqnum;

            if pkt.arrival.is_zero() {
                lost_packets += 1.;
                continue;
            }

            self.update_last_received_packets(*pkt);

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
                    self.overuse_filter();
                }
            } else {
                gst::debug!(
                    CAT,
                    "Ignoring packet departed at {:?} as we got feedback too late",
                    gst::ClockTime::from_nseconds(pkt.departure.whole_nanoseconds() as u64)
                );
            }
        }

        if n_packets == 0 {
            return false;
        }
        // A single report can straddle the gap. Its current loss remains
        // meaningful, but pre-gap packets cannot seed the new RTT window.
        packets.retain(|pkt| {
            self.measurement_start
                .is_none_or(|start| pkt.departure >= start)
        });
        self.update_rtts(packets);
        if lost_packets > 0. {
            self.last_loss_departure = self.last_departure;
        }
        self.compute_loss_average(lost_packets / n_packets as f64);
        true
    }

    fn compute_loss_average(&mut self, loss_fraction: f64) {
        let now = Instant::now();

        if let Some(ref last_update) = self.last_loss_update {
            self.loss_average = loss_fraction
                + (-Duration::try_from(now - *last_update)
                    .unwrap()
                    .whole_milliseconds() as f64)
                    .exp()
                    * (self.loss_average - loss_fraction);
        }

        self.last_loss_update = Some(now);
    }

    fn compare_threshold(&mut self) -> (NetworkUsage, Duration) {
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

        self.update_threshold(&amplified_estimate);

        (usage, amplified_estimate)
    }

    fn update_threshold(&mut self, estimate: &Duration) {
        const K_U: f64 = 0.01; // Table1. Coefficient for the adaptive threshold
        const K_D: f64 = 0.00018; // Table1. Coefficient for the adaptive threshold
        const MAX_TIME_DELTA: Duration = Duration::milliseconds(100);

        let now = Instant::now();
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
        let time_delta = Duration::try_from(now - self.last_threshold_update.unwrap())
            .unwrap()
            .min(MAX_TIME_DELTA);
        let d = abs_estimate - self.threshold;
        let add = k * d.whole_milliseconds() as f64 * time_delta.whole_milliseconds() as f64;

        self.threshold += Duration::nanoseconds((add * 100. * 1_000.) as i64);
        self.threshold = self.threshold.clamp(MIN_THRESHOLD, MAX_THRESHOLD);
        self.last_threshold_update = Some(now);
    }

    fn overuse_filter(&mut self) {
        self.delay_observation = self.delay_observation.wrapping_add(1);
        let (th_usage, amplified_estimate) = self.compare_threshold();

        let now = Instant::now();
        let delta = now - self.last_use_detector_update;
        self.last_use_detector_update = now;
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

#[derive(Default, Debug)]
struct ExponentialMovingAverage {
    average: Option<f64>,
    variance: f64,
    standard_dev: f64,
}

impl ExponentialMovingAverage {
    fn update<T: Into<f64>>(&mut self, value: T) {
        if let Some(avg) = self.average {
            let avg_diff = value.into() - avg;

            self.variance = (1. - MOVING_AVERAGE_SMOOTHING_FACTOR)
                * (self.variance + MOVING_AVERAGE_SMOOTHING_FACTOR * avg_diff * avg_diff);
            self.standard_dev = self.variance.sqrt();

            self.average = Some(avg + (MOVING_AVERAGE_SMOOTHING_FACTOR * avg_diff));
        } else {
            self.average = Some(value.into());
        }
    }

    fn estimate_is_close(&self, value: Bitrate) -> bool {
        self.average.is_some_and(|avg| {
            ((avg - STANDARD_DEVIATION_CLOSE_NUM * self.standard_dev)
                ..(avg + STANDARD_DEVIATION_CLOSE_NUM * self.standard_dev))
                .contains(&(value as f64))
        })
    }
}

struct DeliveryInterval {
    departure: Duration,
    sent_bps: f64,
    received_bps: f64,
    baseline: Duration,
    peak: Duration,
    growth: Duration,
}

struct DelayRecovery {
    started: Duration,
    departure: Duration,
    ceiling: Bitrate,
    baseline_delay: Duration,
    service_limit: Option<Bitrate>,
}

struct State {
    /// Note: The target bitrate applied is the min of
    /// target_bitrate_on_delay and target_bitrate_on_loss
    estimated_bitrate: Bitrate,

    /// Bitrate target based on delay factor for all video streams.
    /// Hasn't been tested with multiple video streams, but
    /// current design is simply to divide bitrate equally.
    target_bitrate_on_delay: Bitrate,

    /// Used in additive mode to track last control time, influences
    /// calculation of added value according to gcc section 5.5
    last_increase_on_delay: Option<Instant>,
    last_decrease_on_delay: Instant,
    last_delay_observation: u64,
    delay_recovery: Option<DelayRecovery>,
    loaded_probe: Option<DelayRecovery>,

    /// Bitrate target based on loss for all video streams.
    target_bitrate_on_loss: Bitrate,

    last_increase_on_loss: Instant,
    last_decrease_on_loss: Instant,

    /// Exponential moving average, updated when bitrate is
    /// decreased
    ema: ExponentialMovingAverage,

    last_control_op: BandwidthEstimationOp,

    min_bitrate: Bitrate,
    max_bitrate: Bitrate,

    estimator: Estimator,
    detector: Detector,

    // Implemented like a leaky bucket
    buffers: VecDeque<gst::Buffer>,
    // Signed bit balance at budget_updated. A rate change can settle the
    // balance but must not move the deadline of an outstanding burst.
    budget_offset: i64,
    budget_updated: Instant,
    next_burst: Option<Instant>,

    flow_return: Result<gst::FlowSuccess, gst::FlowError>,
}

impl Default for State {
    fn default() -> Self {
        let estimator = Estimator::default();
        Self {
            target_bitrate_on_delay: DEFAULT_ESTIMATED_BITRATE,
            target_bitrate_on_loss: DEFAULT_ESTIMATED_BITRATE,
            last_increase_on_loss: Instant::now(),
            last_decrease_on_loss: Instant::now(),
            ema: Default::default(),
            last_increase_on_delay: None,
            last_decrease_on_delay: Instant::now(),
            last_delay_observation: 0,
            delay_recovery: None,
            loaded_probe: None,
            min_bitrate: DEFAULT_MIN_BITRATE,
            max_bitrate: DEFAULT_MAX_BITRATE,
            estimator,
            detector: Detector::new(estimator),
            buffers: Default::default(),
            estimated_bitrate: DEFAULT_ESTIMATED_BITRATE,
            last_control_op: BandwidthEstimationOp::Increase("Initial increase".into()),
            flow_return: Err(gst::FlowError::Flushing),
            budget_offset: 0,
            budget_updated: Instant::now(),
            next_burst: None,
        }
    }
}

impl State {
    fn accrue_budget(&mut self, now: Instant) -> Duration {
        let elapsed = Duration::try_from(now - self.budget_updated).unwrap();
        self.budget_offset += (elapsed.whole_nanoseconds() as i64)
            .mul_div_round(
                self.estimated_bitrate as i64,
                gst::ClockTime::SECOND.nseconds() as i64,
            )
            .unwrap();
        self.budget_updated = now;
        elapsed
    }

    fn update_pacing_rate(&mut self, bitrate: Bitrate, now: Instant) {
        // While idle the sender does not wake to account for elapsed time.
        // Credit earned before this change belongs to the previous rate.
        self.accrue_budget(now);
        self.estimated_bitrate = bitrate;
    }

    // 4. sending engine implementing a "leaky bucket"
    fn create_buffer_list(&mut self, bwe: &super::BandwidthEstimator, now: Instant) -> BufferList {
        let elapsed = self.accrue_budget(now);
        let mut budget = self.budget_offset;
        let total_budget = budget;
        let mut remaining = self.buffers.iter().map(|b| b.size() as f64).sum::<f64>() * 8.;
        let total_size = remaining;

        let mut list_size = 0;
        let mut list = BufferList::new();

        let maximum_remaining_bits =
            PACER_WINDOW.whole_milliseconds() as f64 * self.estimated_bitrate as f64 / 1000.;
        let mut leaked = false;
        while (budget > 0 || remaining > maximum_remaining_bits) && !self.buffers.is_empty() {
            let buf = self.buffers.pop_back().unwrap();
            let n_bits = buf.size() * 8;

            leaked = budget <= 0 && remaining > maximum_remaining_bits;
            list_size += buf.size();
            list.push(buf);
            budget -= n_bits as i64;
            remaining -= n_bits as f64;
        }

        gst::trace!(
            CAT,
            obj = bwe,
            "{} bitrate: {}ps budget: {}/{} sending: {} Remaining: {}/{}",
            elapsed,
            human_kbits(self.estimated_bitrate),
            human_kbits(budget as f64),
            human_kbits(total_budget as f64),
            human_kbits(list_size as f64 * 8.),
            human_kbits(remaining),
            human_kbits(total_size)
        );

        self.budget_offset = if !leaked { budget } else { 0 };
        self.next_burst = (self.budget_offset <= 0).then(|| now + BURST_TIME.unsigned_abs());

        list
    }

    fn delay_decrease(&mut self, received: Bitrate) -> Option<Bitrate> {
        let normal = (self.estimated_bitrate as f64 * 0.95).min(BETA * received as f64);
        let limited = BETA * self.estimated_bitrate as f64;
        let window = if normal < limited
            && self.detector.clean_feedback()
            && self.target_bitrate_on_delay <= self.target_bitrate_on_loss
        {
            self.detector.underused_window(
                self.estimated_bitrate,
                received,
                self.delay_recovery.as_ref(),
            )
        } else {
            None
        };

        // Even a lightly loaded sender can outrun a slow link. A deep queue
        // still needs the full cut. Only subsequent fresh load may probe the
        // lost headroom. A new cut on a fully loaded path retires that bound.
        let (recovery, mut probe) = match window {
            Some(mut w) if self.detector.deep_queue(w.baseline_delay) => {
                w.ceiling = self.estimated_bitrate;
                w.started = w.departure;
                (None, Some(w))
            }
            _ => (window, None),
        };
        // Reports can arrive over 100 ms apart but describe less than one
        // new interval of sent traffic. Age the completed observation, not
        // the next packet that closed it. Deep queues bypass this guard.
        if recovery.is_some()
            && let Some(previous) = &self.delay_recovery
            && let Some(completed) = self.detector.last_completed_packet()
            && completed.departure - previous.departure < DELAY_UPDATE_INTERVAL
        {
            return None;
        }
        // A one-second average can include traffic sent before a sharp
        // change. Lower the ordinary target only for a loaded sender and
        // sustained growth beyond the pacer window.
        let service = self
            .detector
            .rising_queue_rate(self.estimated_bitrate)
            .filter(|rate| *rate < received);
        // Consecutive cuts can still describe the original undrained
        // backlog. Once we have probed, the next congestion signal retires
        // that ceiling. A new measured collapse starts at the current rate.
        if recovery.is_none()
            && self.detector.clean_feedback()
            && self.target_bitrate_on_delay <= self.target_bitrate_on_loss
            && let Some(last) = self.detector.last_departure
        {
            if let Some(mut pending) = self.loaded_probe.take()
                && pending.started == pending.departure
            {
                pending.started = last;
                pending.departure = last;
                probe = Some(pending);
            } else if probe.is_none()
                && service.is_some()
                && let Some(baseline) = self.detector.minimum_delay()
            {
                probe = Some(DelayRecovery {
                    started: last,
                    departure: last,
                    ceiling: self.estimated_bitrate,
                    baseline_delay: baseline,
                    service_limit: None,
                });
            }
            // The one-second window may still show sparse traffic when
            // the newest loaded interval already proves a service drop.
            if let Some(bound) = probe.as_mut() {
                bound.service_limit = service.or(bound.service_limit);
            }
        }
        self.delay_recovery = recovery;
        self.loaded_probe = probe;
        let target = if self.delay_recovery.is_some() {
            limited
        } else if let Some(rate) = service {
            normal.min(BETA * rate as f64)
        } else {
            normal
        };
        Some(target as Bitrate)
    }

    // Require a full interval of newly sent packets near the earlier
    // baseline. A single fast packet or a plateau above that baseline is
    // insufficient. Allow the same timing spread as one GCC packet group.
    fn recovery_rate(&self) -> Option<Bitrate> {
        let recovery = self.delay_recovery.as_ref()?;
        let last = self.detector.last_received_packets.last_key_value()?.1;
        if last.departure - recovery.departure <= DELAY_UPDATE_INTERVAL
            || recovery.ceiling <= self.target_bitrate_on_delay
            || recovery.ceiling > self.target_bitrate_on_loss
        {
            return None;
        }
        for packet in self.detector.last_received_packets.values().rev() {
            if packet.departure <= recovery.departure
                || packet.arrival - packet.departure - recovery.baseline_delay > BURST_TIME
            {
                return None;
            }
            if last.departure - packet.departure >= DELAY_UPDATE_INTERVAL {
                let next = (self.target_bitrate_on_delay as f64 * LOSS_INCREASE_FACTOR) as Bitrate;
                return Some(next.min(recovery.ceiling));
            }
        }
        None
    }

    fn loaded_probe_rate(&mut self) -> Option<Bitrate> {
        let probe = self.loaded_probe.as_mut()?;
        let target = self.target_bitrate_on_delay;
        let ceiling = probe.ceiling.min(self.target_bitrate_on_loss);
        if self.detector.usage != NetworkUsage::Normal || target >= ceiling {
            return None;
        }
        let interval = self.detector.recent_delivery(Some(probe.departure))?;
        probe.baseline_delay = probe.baseline_delay.min(interval.baseline);
        // A drained queue after a genuine service collapse can still be
        // at capacity. Wait for actual delivery above that measured limit.
        if interval.peak - probe.baseline_delay > BURST_TIME
            || interval.sent_bps.min(interval.received_bps) < BETA * target as f64
            || probe
                .service_limit
                .is_some_and(|rate| interval.received_bps < rate as f64 * LOSS_INCREASE_FACTOR)
        {
            return None;
        }
        probe.service_limit = None;
        probe.departure = interval.departure;
        Some(((target as f64 * LOSS_INCREASE_FACTOR) as Bitrate).min(ceiling))
    }

    fn compute_increased_rate(&mut self, bwe: &super::BandwidthEstimator) -> Option<Bitrate> {
        let now = Instant::now();
        let target_bitrate = self.target_bitrate_on_delay as f64;
        let effective_bitrate = self.detector.effective_bitrate();
        let time_since_last_update_ms = match self.last_increase_on_delay {
            None => 0.,
            Some(prev) => {
                if now - prev < DELAY_UPDATE_INTERVAL {
                    return None;
                }

                Duration::try_from(now - prev).unwrap().whole_milliseconds() as f64
            }
        };

        if effective_bitrate as f64 - target_bitrate > 5. * target_bitrate / 100. {
            gst::info!(
                CAT,
                "Effective rate {} >> target bitrate {} - we should avoid that \
                 as much as possible fine tuning the encoder",
                human_kbits(effective_bitrate),
                human_kbits(target_bitrate)
            );
        }

        self.last_increase_on_delay = Some(now);
        if let Some(rate) = self.recovery_rate() {
            self.last_control_op =
                BandwidthEstimationOp::Increase("Queue drained after a limited cut".into());
            return Some(rate);
        }
        if let Some(rate) = self.loaded_probe_rate() {
            self.last_control_op =
                BandwidthEstimationOp::Increase("Fresh demand after a delay cut".into());
            return Some(rate);
        }
        if self.ema.estimate_is_close(effective_bitrate) {
            let bits_per_frame = target_bitrate / 30.;
            let packets_per_frame = f64::ceil(bits_per_frame / (1200. * 8.));
            let avg_packet_size_bits = bits_per_frame / packets_per_frame;

            let rtt_ms = self.detector.rtt().whole_milliseconds() as f64;
            let response_time_ms = 100. + rtt_ms;
            let alpha = 0.5 * f64::min(time_since_last_update_ms / response_time_ms, 1.0);
            let threshold_on_effective_bitrate = 1.5 * effective_bitrate as f64;
            let increase = f64::max(
                1000.0f64,
                f64::min(
                    alpha * avg_packet_size_bits,
                    // Stuffing should ensure that the effective bitrate is not
                    // < target bitrate, still, make sure to always increase
                    // the bitrate by a minimum amount of 160.bits
                    f64::max(
                        threshold_on_effective_bitrate - self.target_bitrate_on_delay as f64,
                        160.0,
                    ),
                ),
            );

            /* Additive increase */
            self.last_control_op =
                BandwidthEstimationOp::Increase(format!("Additive ({})", human_kbits(increase)));
            Some((self.target_bitrate_on_delay as f64 + increase) as Bitrate)
        } else {
            let eta = 1.08_f64.powf(f64::min(time_since_last_update_ms / 1000., 1.0));
            let rate = eta * self.target_bitrate_on_delay as f64;

            self.ema = Default::default();

            assert!(
                rate >= self.target_bitrate_on_delay as f64,
                "Increase: {rate} - {eta}"
            );

            // Maximum increase to 1.5 * received rate
            let received_max = 1.5 * effective_bitrate as f64;

            if rate > received_max && received_max > self.target_bitrate_on_delay as f64 {
                gst::log!(
                    CAT,
                    obj = bwe,
                    "Increasing == received_max rate: {}ps - effective bitrate: {}ps",
                    human_kbits(received_max),
                    human_kbits(effective_bitrate),
                );

                self.last_control_op = BandwidthEstimationOp::Increase(format!(
                    "Using 1.5*effective_rate({})",
                    human_kbits(effective_bitrate)
                ));
                Some(received_max as Bitrate)
            } else if rate < self.target_bitrate_on_delay as f64 {
                gst::log!(
                    CAT,
                    obj = bwe,
                    "Rate < target, returning {}ps - effective bitrate: {}ps",
                    human_kbits(self.target_bitrate_on_delay),
                    human_kbits(effective_bitrate),
                );

                None
            } else {
                gst::log!(
                    CAT,
                    obj = bwe,
                    "Increase mult {eta}x{}ps={}ps - effective bitrate: {}ps",
                    human_kbits(self.target_bitrate_on_delay),
                    human_kbits(rate),
                    human_kbits(effective_bitrate),
                );

                self.last_control_op =
                    BandwidthEstimationOp::Increase(format!("Multiplicative x{eta}"));
                Some(rate as Bitrate)
            }
        }
    }

    fn set_bitrate(
        &mut self,
        bwe: &super::BandwidthEstimator,
        bitrate: Bitrate,
        controller_type: ControllerType,
    ) -> bool {
        let prev_bitrate = Bitrate::min(self.target_bitrate_on_delay, self.target_bitrate_on_loss);

        // Ensure min_bitrate <= max_bitrate to avoid panic in clamp()
        let (min_bitrate, max_bitrate) = if self.min_bitrate <= self.max_bitrate {
            (self.min_bitrate, self.max_bitrate)
        } else {
            gst::error!(
                CAT,
                obj = bwe,
                "min_bitrate ({}) > max_bitrate ({}), using max_bitrate for both to avoid panic",
                self.min_bitrate,
                self.max_bitrate
            );
            (self.max_bitrate, self.max_bitrate)
        };

        match controller_type {
            ControllerType::Loss => {
                self.target_bitrate_on_loss = bitrate.clamp(min_bitrate, max_bitrate)
            }

            ControllerType::Delay => {
                self.target_bitrate_on_delay = bitrate.clamp(min_bitrate, max_bitrate)
            }
        }

        let target_bitrate =
            Bitrate::min(self.target_bitrate_on_delay, self.target_bitrate_on_loss)
                .clamp(min_bitrate, max_bitrate);

        if target_bitrate == prev_bitrate {
            return false;
        }

        gst::info!(
            CAT,
            obj = bwe,
            "{controller_type:?}: {}ps => {}ps ({:?}) - effective bitrate: {}ps",
            human_kbits(prev_bitrate),
            human_kbits(target_bitrate),
            self.last_control_op,
            human_kbits(self.detector.effective_bitrate()),
        );

        self.update_pacing_rate(target_bitrate, Instant::now());

        true
    }

    fn loss_control(&mut self, bwe: &super::BandwidthEstimator) -> bool {
        let loss_ratio = self.detector.loss_ratio();
        let now = Instant::now();

        if loss_ratio > LOSS_DECREASE_THRESHOLD
            && (now - self.last_decrease_on_loss) > LOSS_UPDATE_INTERVAL
        {
            let factor = 1. - (0.5 * loss_ratio);

            self.last_control_op =
                BandwidthEstimationOp::Decrease(format!("High loss detected ({loss_ratio:2}"));
            self.last_decrease_on_loss = now;

            self.set_bitrate(
                bwe,
                (self.target_bitrate_on_loss as f64 * factor) as Bitrate,
                ControllerType::Loss,
            )
        } else if loss_ratio < LOSS_INCREASE_THRESHOLD
            && (now - self.last_increase_on_loss) > LOSS_UPDATE_INTERVAL
        {
            self.last_control_op = BandwidthEstimationOp::Increase("Low loss".into());
            self.last_increase_on_loss = now;

            self.set_bitrate(
                bwe,
                (self.target_bitrate_on_loss as f64 * LOSS_INCREASE_FACTOR) as Bitrate,
                ControllerType::Loss,
            )
        } else {
            false
        }
    }

    fn feedback(&mut self, bwe: &super::BandwidthEstimator, packets: &mut Vec<Packet>) -> bool {
        let generation = self.detector.measurement_generation;
        if !self.detector.update(packets) {
            return false;
        }
        if self.detector.measurement_generation != generation {
            // Restarting the detector already discarded every packet a
            // loaded probe could use. Retain its bounds across a pause so
            // an elevated plateau cannot become the new baseline.
            self.delay_recovery = None;
            self.ema = Default::default();
            self.last_control_op = BandwidthEstimationOp::Hold;
            self.last_increase_on_delay = Some(Instant::now());
        }
        if self.loaded_probe.as_ref().is_some_and(|probe| {
            !self.detector.clean_feedback()
                || self.target_bitrate_on_delay >= self.target_bitrate_on_loss.min(probe.ceiling)
        }) {
            self.loaded_probe = None;
        }
        if let Some(recovery) = &self.delay_recovery
            && (!self.detector.clean_feedback()
                || self
                    .detector
                    .last_departure
                    .is_some_and(|t| t - recovery.started > PACKETS_RECEIVED_WINDOW))
        {
            self.delay_recovery = None;
        }
        let delay_changed = self.delay_control(bwe);
        let loss_changed = self.loss_control(bwe);
        delay_changed || loss_changed
    }

    fn delay_control(&mut self, bwe: &super::BandwidthEstimator) -> bool {
        // TWCC reports can contain no completed delay observation (a small
        // burst, reordered packets, or only loss). Reusing an old Over state
        // would repeatedly cut the budget using the sparse offered bitrate.
        if self.last_delay_observation == self.detector.delay_observation {
            return false;
        }
        self.last_delay_observation = self.detector.delay_observation;
        match self.detector.usage {
            NetworkUsage::Normal => match self.last_control_op {
                BandwidthEstimationOp::Increase(..) | BandwidthEstimationOp::Hold => {
                    if let Some(bitrate) = self.compute_increased_rate(bwe) {
                        return self.set_bitrate(bwe, bitrate, ControllerType::Delay);
                    }
                }
                _ => (),
            },
            NetworkUsage::Over => {
                let now = Instant::now();
                if now - self.last_decrease_on_delay > DELAY_UPDATE_INTERVAL {
                    let effective_bitrate = self.detector.effective_bitrate();
                    let Some(target) = self.delay_decrease(effective_bitrate) else {
                        self.last_control_op = BandwidthEstimationOp::Hold;
                        return false;
                    };
                    self.last_control_op = BandwidthEstimationOp::Decrease(format!(
                        "Over use detected {:#?}",
                        self.detector
                    ));
                    self.ema.update(effective_bitrate);
                    self.last_decrease_on_delay = now;

                    return self.set_bitrate(bwe, target, ControllerType::Delay);
                }
            }
            NetworkUsage::Under => {
                if let BandwidthEstimationOp::Increase(..) = self.last_control_op
                    && let Some(bitrate) = self.compute_increased_rate(bwe)
                {
                    return self.set_bitrate(bwe, bitrate, ControllerType::Delay);
                }
            }
        }

        self.last_control_op = BandwidthEstimationOp::Hold;

        false
    }
}

pub struct BandwidthEstimator {
    state: Mutex<State>,
    ready: Condvar,

    srcpad: gst::Pad,
    sinkpad: gst::Pad,
}

impl BandwidthEstimator {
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

            let list = {
                let imp = bwe.imp();
                let mut state = imp.state.lock().unwrap();
                loop {
                    if state.flow_return.is_err() {
                        drop(state);
                        return pause();
                    }
                    if state.buffers.is_empty() {
                        state = imp.ready.wait(state).unwrap();
                        continue;
                    }
                    // Keep the original burst spacing after exhausting credit.
                    // Neither arrivals nor spurious wakes extend the wait.
                    let now = Instant::now();
                    if let Some(deadline) = state.next_burst
                        && deadline > now
                    {
                        state = imp.ready.wait_timeout(state, deadline - now).unwrap().0;
                        continue;
                    }
                    break state.create_buffer_list(&bwe, now);
                }
            };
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
                        state.buffers.push_front(buffer);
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
                                let mut packets = varray
                                    .iter()
                                    .filter_map(|s| {
                                        Packet::from_structure(&s.get::<gst::Structure>().unwrap())
                                    })
                                    .collect::<Vec<Packet>>();

                                // The list of packets could be empty once parsed
                                if !packets.is_empty() {
                                    let mut logged_bitrates = None;

                                    let bitrate_changed = {
                                        let mut state = this.state.lock().unwrap();

                                        let bitrate_changed = state.feedback(&bwe, &mut packets);

                                        if bitrate_changed {
                                            // So we don't have to hold the state mutex while logging.
                                            logged_bitrates = Some((
                                                state.target_bitrate_on_delay,
                                                state.target_bitrate_on_loss,
                                            ));
                                        }

                                        bitrate_changed
                                    };

                                    if let Some(bitrates) = logged_bitrates {
                                        gst::log!(
                                            CAT,
                                            obj = bwe,
                                            "target bitrate on delay: {}ps - target bitrate on loss: {}ps",
                                            human_kbits(bitrates.0),
                                            human_kbits(bitrates.1),
                                        );
                                    }

                                    if bitrate_changed {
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
                    .blurb("Currently estimated bitrate. Can be set before starting
                     the element to configure the starting bitrate, in which case the
                     encoder should also use it as target bitrate")
                    .minimum(1)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_MIN_BITRATE)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("min-bitrate")
                    .nick("Minimal Bitrate")
                    .blurb("Minimal bitrate to use (in bit/sec) when computing it through the bandwidth estimation algorithm")
                    .minimum(1)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_MIN_BITRATE)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("max-bitrate")
                    .nick("Maximum Bitrate")
                    .blurb("Maximum bitrate to use (in bit/sec) when computing it through the bandwidth estimation algorithm")
                    .minimum(1)
                    .maximum(u32::MAX)
                    .default_value(DEFAULT_MAX_BITRATE)
                    .mutable_ready()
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
        match pspec.name() {
            "min-bitrate" => {
                let mut state = self.state.lock().unwrap();
                state.min_bitrate = value.get::<u32>().expect("type checked upstream");
            }
            "max-bitrate" => {
                let mut state = self.state.lock().unwrap();
                state.max_bitrate = value.get::<u32>().expect("type checked upstream");
            }
            "estimated-bitrate" => {
                let mut state = self.state.lock().unwrap();
                let bitrate = value.get::<u32>().expect("type checked upstream");
                state.target_bitrate_on_delay = bitrate;
                state.target_bitrate_on_loss = bitrate;
                state.update_pacing_rate(bitrate, Instant::now());
                state.delay_recovery = None;
                state.loaded_probe = None;
            }
            "estimator" => {
                let mut state = self.state.lock().unwrap();
                state.estimator = value.get().unwrap();
                state.delay_recovery = None;
                state.loaded_probe = None;
                state.detector.estimator = state.estimator;
                state.detector.estimator_impl = state.estimator.to_impl()
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "min-bitrate" => {
                let state = self.state.lock().unwrap();
                state.min_bitrate.to_value()
            }
            "max-bitrate" => {
                let state = self.state.lock().unwrap();
                state.max_bitrate.to_value()
            }
            "estimated-bitrate" => {
                let state = self.state.lock().unwrap();
                state.estimated_bitrate.to_value()
            }
            "estimator" => {
                let state = self.state.lock().unwrap();
                state.estimator.to_value()
            }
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
mod tests {
    use super::{Detector, Estimator, Packet};
    use time::Duration;
    #[test]
    fn test_detector_ensure_no_leak() {
        gst::init().unwrap();
        let mut detector = Detector::new(Estimator::LinearRegression);
        for i in 0..100_i64 {
            let pkt = Packet {
                departure: Duration::ZERO,
                // Maximum i24 value.
                arrival: Duration::new((1 << 23) - 1 - (100 - i), 0),
                size: 0,
                seqnum: i as u64,
            };
            detector.update_last_received_packets(pkt);
        }

        for i in 0..100_i64 {
            let pkt = Packet {
                departure: Duration::ZERO,
                // Minimum i24 value.
                arrival: Duration::new(-(1 << 23) + i, 0),
                size: 0,
                seqnum: 100 + i as u64,
            };
            detector.update_last_received_packets(pkt);
        }
        // the actual number of packets should be 2, but it depends on the window size,
        // so just ensure it is lower than 10, as it will be 100 if it is failing.
        assert!(detector.last_received_packets.len() < 10);
    }
}

#[cfg(test)]
mod desktop_idle_tests {
    use super::*;

    fn configured() -> (State, super::super::BandwidthEstimator) {
        gst::init().unwrap();
        let bwe = glib::Object::new::<super::super::BandwidthEstimator>();
        let mut state = State::default();
        state.min_bitrate = 300_000;
        state.max_bitrate = 28_000_000;
        state.estimated_bitrate = 4_000_000;
        state.target_bitrate_on_delay = 4_000_000;
        state.target_bitrate_on_loss = 4_000_000;
        (state, bwe)
    }

    #[test]
    fn idle_sender_releases_packets_in_order_and_stops() {
        let (_, bwe) = configured();
        let mut harness = gst_check::Harness::with_element(&bwe, Some("sink"), Some("src"));
        harness.play();
        harness.set_src_caps(gst::Caps::builder("application/x-rtp").build());
        for size in [1_000, 1_100, 1_200] {
            harness.push(gst::Buffer::with_size(size).unwrap()).unwrap();
        }
        for size in [1_000, 1_100, 1_200] {
            assert_eq!(harness.pull().unwrap().size(), size);
        }
        assert!(harness.push_event(gst::event::FlushStart::new()));
        assert!(harness.push_event(gst::event::FlushStop::new(true)));
        let segment = gst::FormattedSegment::<gst::format::Time>::new();
        assert!(harness.push_event(gst::event::Segment::new(&segment)));
        harness.push(gst::Buffer::with_size(400).unwrap()).unwrap();
        assert_eq!(harness.pull().unwrap().size(), 400);
        bwe.set_state(gst::State::Null).unwrap();
        let state = bwe.imp().state.lock().unwrap();
        assert_eq!(state.flow_return, Err(gst::FlowError::Flushing));
        assert!(state.buffers.is_empty());
    }

    #[test]
    fn idle_credit_is_earned_at_the_rate_in_effect() {
        let (mut state, bwe) = configured();
        let start = state.budget_updated;
        state.update_pacing_rate(1_000_000, start);
        let now = start + Duration::milliseconds(120).unsigned_abs();
        state.update_pacing_rate(8_000_000, now);
        assert_eq!(state.budget_offset, 120_000);

        for _ in 0..60 {
            state
                .buffers
                .push_front(gst::Buffer::with_size(1_100).unwrap());
        }
        // After the earned credit runs out, leak just enough to retain
        // at most 30 ms at the new rate (240,000 bits).
        assert_eq!(state.create_buffer_list(&bwe, now).len(), 33);
        assert_eq!(state.buffers.len(), 27);
        assert_eq!(state.budget_offset, 0);

        let later = now + Duration::milliseconds(120).unsigned_abs();
        state.update_pacing_rate(1_000_000, later);
        assert_eq!(state.budget_offset, 960_000);
        assert_eq!(state.create_buffer_list(&bwe, later).len(), 27);
        assert!(state.next_burst.is_none());
    }

    #[test]
    fn rate_change_preserves_debt_and_the_pending_burst_deadline() {
        let (mut state, bwe) = configured();
        let now = state.budget_updated + Duration::milliseconds(1).unsigned_abs();
        for size in [1_000, 1_100, 1_200] {
            state
                .buffers
                .push_front(gst::Buffer::with_size(size).unwrap());
        }
        let first = state.create_buffer_list(&bwe, now);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].size(), 1_000);
        assert_eq!(state.budget_offset, -4_000);

        let deadline = now + BURST_TIME.unsigned_abs();
        assert_eq!(state.next_burst, Some(deadline));
        state.update_pacing_rate(2_000_000, now + Duration::microseconds(500).unsigned_abs());
        assert_eq!(state.budget_offset, -2_000);
        assert_eq!(state.next_burst, Some(deadline));
        let second = state.create_buffer_list(&bwe, deadline);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].size(), 1_100);
        assert_eq!(state.budget_offset, -1_800);
        assert_eq!(state.buffers.len(), 1);
    }

    fn packet(seqnum: u64, departure: i64, arrival: i64, size: usize) -> Packet {
        Packet {
            seqnum,
            departure: Duration::milliseconds(departure),
            arrival: Duration::milliseconds(arrival),
            size,
        }
    }

    struct OveruseEstimate;
    impl EstimatorImpl for OveruseEstimate {
        fn update(&mut self, _: &PacketGroup, _: &PacketGroup) {}
        fn estimate(&self) -> Duration {
            Duration::milliseconds(20)
        }
        fn measure(&self) -> Duration {
            Duration::milliseconds(20)
        }
    }

    fn fresh_overuse(state: &mut State) {
        state.detector.estimator_impl = Box::new(OveruseEstimate);
        for _ in 0..3 {
            state.detector.last_use_detector_update =
                Instant::now() - std::time::Duration::from_millis(20);
            state.detector.overuse_filter();
        }
        assert_eq!(state.detector.usage, NetworkUsage::Over);
        state.last_decrease_on_delay = Instant::now() - std::time::Duration::from_millis(200);
    }

    fn received_rate(state: &mut State, bytes: usize, interval: i64) {
        state.detector.last_received_packets.clear();
        state
            .detector
            .update_last_received_packets(packet(1, 1000, 1002, bytes));
        state.detector.update_last_received_packets(packet(
            2,
            1000 + interval,
            1002 + interval,
            bytes,
        ));
    }

    // The delay detector receives the same 30 fps traffic as the standalone
    // ramp probes. Age its wall-clock sample without sleeping in the test.
    fn ramp_frame(frame: i64, packets: i64, bytes: usize, peak_ms: i64) -> Vec<Packet> {
        let delay = if (66..75).contains(&frame) {
            Duration::nanoseconds((frame - 65) * peak_ms * 1_000_000 / 9)
        } else {
            Duration::ZERO
        };
        (0..packets)
            .map(|index| {
                let departure =
                    Duration::milliseconds(1000 + 33 * frame) + Duration::microseconds(50 * index);
                Packet {
                    seqnum: (1 + frame * packets + index) as u64,
                    departure,
                    arrival: departure + Duration::milliseconds(2) + delay,
                    size: bytes,
                }
            })
            .collect()
    }

    fn ramp_cut(
        packets: i64,
        bytes: usize,
        prior: Bitrate,
        peak_ms: i64,
        final_frame: i64,
    ) -> (State, super::super::BandwidthEstimator) {
        ramp_cut_with_closer(packets, bytes, prior, peak_ms, final_frame, 0)
    }

    fn ramp_cut_with_closer(
        packets: i64,
        bytes: usize,
        prior: Bitrate,
        peak_ms: i64,
        final_frame: i64,
        closing_delay_ms: i64,
    ) -> (State, super::super::BandwidthEstimator) {
        let (mut state, bwe) = configured();
        state.estimated_bitrate = prior;
        state.target_bitrate_on_delay = prior;
        state.target_bitrate_on_loss = prior;
        for frame in 0..final_frame {
            state.detector.last_use_detector_update =
                Instant::now() - std::time::Duration::from_millis(33);
            assert!(
                state
                    .detector
                    .update(&mut ramp_frame(frame, packets, bytes, peak_ms))
            );
        }
        state.detector.last_use_detector_update =
            Instant::now() - std::time::Duration::from_millis(33);
        state.last_decrease_on_delay = Instant::now() - std::time::Duration::from_millis(200);
        let mut closing = ramp_frame(final_frame, packets, bytes, peak_ms);
        for packet in &mut closing {
            packet.arrival += Duration::milliseconds(closing_delay_ms);
        }
        assert!(state.feedback(&bwe, &mut closing));
        assert_eq!(state.detector.usage, NetworkUsage::Over);
        (state, bwe)
    }

    #[test]
    fn falling_service_needs_a_loaded_and_contiguous_receiver_interval() {
        for case in ["loaded", "one late packet", "missing", "sparse", "loss"] {
            let (mut state, _) = configured();
            state.estimated_bitrate = 1_600_000;
            state.target_bitrate_on_delay = state.estimated_bitrate;
            let mut packets: Vec<_> = (0..80)
                .map(|index| {
                    let departure = 1000 + 5 * index;
                    let excess = if case == "one late packet" && index < 79 {
                        0
                    } else {
                        (index - 74).max(0) * 15
                    };
                    let bytes = if case == "sparse" { 100 } else { 1000 };
                    packet(index as u64 + 1, departure, departure + 2 + excess, bytes)
                })
                .collect();
            if case == "missing" {
                packets.remove(76);
            }
            if case == "loss" {
                packets[76].arrival = Duration::ZERO;
            }
            assert!(state.detector.update(&mut packets));
            let bound = state.detector.rising_queue_rate(state.estimated_bitrate);
            if case == "loaded" {
                assert_eq!(bound, Some(400_000));
                let received = state.detector.effective_bitrate();
                assert!(received > 1_000_000);
                assert_eq!(state.delay_decrease(received), Some(340_000));
            } else {
                assert!(bound.is_none(), "{case}");
            }
        }
    }

    #[test]
    fn a_recent_service_drop_binds_even_after_a_quiet_send_window() {
        for earlier_bytes in [500, 1000] {
            let (mut state, bwe) = configured();
            state.estimated_bitrate = 1_600_000;
            state.target_bitrate_on_delay = state.estimated_bitrate;
            let mut packets: Vec<_> = (0..80)
                .map(|index| {
                    let departure = 1000 + 5 * index;
                    let excess = (index - 74).max(0) * 15;
                    let bytes = if index < 75 { earlier_bytes } else { 1000 };
                    packet(index as u64 + 1, departure, departure + 2 + excess, bytes)
                })
                .collect();
            assert!(state.detector.update(&mut packets));
            let received = state.detector.effective_bitrate();
            assert_eq!(
                state
                    .detector
                    .underused_window(state.estimated_bitrate, received, None)
                    .is_some(),
                earlier_bytes == 500
            );
            assert_eq!(state.delay_decrease(received), Some(340_000));
            state.set_bitrate(&bwe, 340_000, ControllerType::Delay);

            // Resume after idle. The sender fills its target and the queue
            // drains, but the first interval still delivers only 400 kb/s.
            for (start, bytes, next) in [(0, 250, None), (25, 300, Some(357_000))] {
                let mut fresh: Vec<_> = (start..start + 25)
                    .map(|index| {
                        let departure = 2000 + 5 * index;
                        packet(index as u64 + 81, departure, departure + 2, bytes)
                    })
                    .collect();
                state.last_increase_on_delay = Some(Instant::now());
                state.feedback(&bwe, &mut fresh);
                assert_eq!(state.loaded_probe_rate(), next);
                assert!(state.loaded_probe_rate().is_none());
            }
            // A new loaded cut retires the spent ceiling.
            let received = state.detector.effective_bitrate();
            assert!(state.delay_decrease(received).is_some());
            assert!(state.loaded_probe.is_none());
        }
    }

    #[test]
    fn retired_feedback_and_explicit_resets_cannot_spend_a_probe() {
        let (mut state, bwe) = ramp_cut_with_closer(2, 800, 3_000_000, 33, 75, 22);
        let cut = state.estimated_bitrate;
        let mut current = ramp_frame(90, 2, 750, 0);
        state.feedback(&bwe, &mut current);
        let observation = state.detector.delay_observation;
        state.last_increase_on_delay = Some(Instant::now() - std::time::Duration::from_millis(200));
        assert!(!state.feedback(&bwe, &mut current));
        assert!(!state.feedback(&bwe, &mut ramp_frame(76, 2, 750, 0)));
        assert_eq!(state.detector.delay_observation, observation);
        assert_eq!(state.estimated_bitrate, cut);
        assert!(state.loaded_probe.is_some());
        *bwe.imp().state.lock().unwrap() = state;
        bwe.set_property("estimated-bitrate", 1_000_000u32);
        assert!(bwe.imp().state.lock().unwrap().loaded_probe.is_none());
        let (state, _) = ramp_cut_with_closer(2, 800, 3_000_000, 33, 75, 22);
        *bwe.imp().state.lock().unwrap() = state;
        bwe.set_property("estimator", Estimator::Kalman);
        assert!(bwe.imp().state.lock().unwrap().loaded_probe.is_none());
    }

    #[test]
    fn full_cut_needs_fresh_load_and_a_drained_queue_before_probing() {
        for first in [76, 90] {
            for (bytes, plateau, probe) in
                [(750, false, true), (200, false, false), (750, true, false)]
            {
                let (mut state, bwe) = ramp_cut_with_closer(2, 800, 3_000_000, 33, 75, 22);
                let cut = state.estimated_bitrate;
                let received = state.detector.effective_bitrate();
                assert_eq!(cut, (BETA * received as f64) as Bitrate);
                assert!(state.delay_recovery.is_none());
                for step in 0..=4 {
                    let mut packets = ramp_frame(first + step, 2, bytes, 0);
                    let delay = if plateau {
                        22
                    } else {
                        [3, 1, 0, 0, 0][step as usize]
                    };
                    for packet in &mut packets {
                        packet.arrival += Duration::milliseconds(delay);
                    }
                    let age = if step == 4 { 132 } else { 0 };
                    state.last_increase_on_delay =
                        Some(Instant::now() - std::time::Duration::from_millis(age));
                    state.feedback(&bwe, &mut packets);
                    if step < 4 {
                        assert_eq!(state.estimated_bitrate, cut);
                    }
                }
                let raised = (cut as f64 * LOSS_INCREASE_FACTOR) as Bitrate;
                assert_eq!(state.estimated_bitrate == raised, probe);
                assert!(!state.delay_control(&bwe));
                assert!(state.loaded_probe_rate().is_none());
            }
        }
    }

    #[test]
    fn loss_cancels_the_loaded_probe_after_a_full_cut() {
        let (mut state, bwe) = ramp_cut_with_closer(2, 800, 3_000_000, 33, 75, 22);
        assert!(state.loaded_probe.is_some());
        let mut packets = ramp_frame(76, 2, 750, 0);
        packets[0].arrival = Duration::ZERO;
        state.feedback(&bwe, &mut packets);
        assert!(state.loaded_probe.is_none());
    }

    #[test]
    fn a_late_report_cannot_reuse_packets_for_another_probe() {
        let (mut state, bwe) = ramp_cut_with_closer(2, 800, 3_000_000, 33, 75, 22);
        for frame in 90..=94 {
            state.last_increase_on_delay = Some(Instant::now());
            state.feedback(&bwe, &mut ramp_frame(frame, 2, 750, 0));
        }
        let raised = state.loaded_probe_rate().unwrap();
        assert!(raised > state.estimated_bitrate);
        for frame in 95..=97 {
            state.last_increase_on_delay = Some(Instant::now());
            state.feedback(&bwe, &mut ramp_frame(frame, 2, 750, 0));
            assert!(state.loaded_probe_rate().is_none());
        }
        state.last_increase_on_delay = Some(Instant::now());
        state.feedback(&bwe, &mut ramp_frame(98, 2, 750, 0));
        assert_eq!(state.loaded_probe_rate(), Some(raised));
    }

    #[test]
    fn short_delay_ramp_does_not_replace_the_budget_with_desktop_demand() {
        for (packets, bytes, prior) in [(2, 540, 4_761_358), (14, 850, 4_749_425)] {
            let (mut state, bwe) = ramp_cut(packets, bytes, prior, 12, 74);
            let cut = state.estimated_bitrate;
            assert!(cut < prior);
            assert!(cut >= (BETA * prior as f64) as Bitrate, "{prior} -> {cut}");
            assert!(!state.delay_control(&bwe));

            for frame in 75..96 {
                state.detector.last_use_detector_update =
                    Instant::now() - std::time::Duration::from_millis(33);
                if frame % 4 == 2 {
                    state.last_increase_on_delay =
                        Some(Instant::now() - std::time::Duration::from_millis(132));
                }
                let mut next = ramp_frame(frame, packets, bytes, 0);
                for packet in &mut next {
                    packet.arrival += if packets == 2 {
                        Duration::microseconds(1)
                    } else {
                        Duration::milliseconds(1 + frame % 2)
                    };
                }
                state.feedback(&bwe, &mut next);
            }
            assert!(state.estimated_bitrate >= prior);
        }
    }

    #[test]
    fn late_feedback_does_not_double_charge_one_short_ramp() {
        for extra_delay in [None, Some(0), Some(50)] {
            let (mut state, bwe) = ramp_cut(14, 850, 4_749_425, 20, 71);
            let cut = state.estimated_bitrate;
            // The next 99 ms of traffic take over 100 ms to reach the sender.
            state.last_decrease_on_delay = Instant::now() - std::time::Duration::from_millis(105);
            let mut next: Vec<_> = (72..75)
                .flat_map(|frame| ramp_frame(frame, 14, 850, 20))
                .collect();
            if let Some(extra_ms) = extra_delay {
                let mut packet = ramp_frame(75, 14, 850, 20)[0];
                packet.arrival += Duration::milliseconds(extra_ms);
                next.push(packet);
            }
            state.feedback(&bwe, &mut next);
            assert_eq!(state.detector.usage, NetworkUsage::Over);
            if extra_delay == Some(50) {
                // The latest packet already exposes a serious backlog.
                let received = state.detector.effective_bitrate();
                assert_eq!(state.estimated_bitrate, (BETA * received as f64) as Bitrate);
            } else {
                assert_eq!(state.estimated_bitrate, cut);
            }
        }
    }

    #[test]
    fn persistent_shallow_queue_growth_still_reaches_the_receive_rate() {
        let (mut state, bwe) = ramp_cut(2, 540, 4_000_000, 12, 74);
        // Keep adding 1.33 ms per frame. Fresh shallow observations still
        // reduce the estimate. The queue exceeds the pacer window at frame 88.
        for frame in 75..90 {
            let mut packets = ramp_frame(frame, 2, 540, 0);
            for packet in &mut packets {
                packet.arrival += Duration::nanoseconds((frame - 65) * 12_000_000 / 9);
            }
            state.detector.last_use_detector_update =
                Instant::now() - std::time::Duration::from_millis(33);
            if frame % 5 == 4 {
                state.last_decrease_on_delay =
                    Instant::now() - std::time::Duration::from_millis(165);
            }
            let before = state.estimated_bitrate;
            state.feedback(&bwe, &mut packets);
            if frame == 79 || frame == 84 {
                assert!(state.estimated_bitrate < before);
                assert!(state.estimated_bitrate >= (BETA * before as f64) as Bitrate);
            }
        }
        assert_eq!(state.estimated_bitrate, state.min_bitrate);
        assert!(state.recovery_rate().is_none());
    }

    #[test]
    fn a_plateau_or_slow_drain_neither_collapses_nor_restores_the_estimate() {
        for drain_us in [0, 250] {
            let (mut state, bwe) = ramp_cut(2, 540, 4_000_000, 12, 74);
            for frame in 75..108 {
                let mut packets = ramp_frame(frame, 2, 540, 0);
                for packet in &mut packets {
                    packet.arrival += Duration::microseconds(12_000 - (frame - 74) * drain_us);
                }
                if frame % 5 == 4 {
                    state.last_decrease_on_delay =
                        Instant::now() - std::time::Duration::from_millis(165);
                }
                if frame % 4 == 2 {
                    state.last_increase_on_delay =
                        Some(Instant::now() - std::time::Duration::from_millis(132));
                }
                let before = state.estimated_bitrate;
                state.feedback(&bwe, &mut packets);
                assert!(state.recovery_rate().is_none());
                assert!(state.estimated_bitrate >= (BETA * before as f64) as Bitrate);
                assert!(state.estimated_bitrate < 4_000_000);
            }
            assert!(state.delay_recovery.is_none());
        }
    }

    #[test]
    fn idle_or_loss_cannot_spend_recovery_credit() {
        let (mut state, bwe) = ramp_cut(2, 540, 4_000_000, 12, 74);
        let reduced = state.estimated_bitrate;
        state.feedback(&bwe, &mut ramp_frame(90, 2, 540, 0));
        assert_eq!(state.estimated_bitrate, reduced);
        assert_eq!(state.detector.measurement_generation, 1);
        assert!(state.delay_recovery.is_none());

        let (mut state, bwe) = ramp_cut(2, 540, 4_000_000, 12, 74);
        state.last_decrease_on_loss = Instant::now() - std::time::Duration::from_millis(300);
        state.detector.last_loss_update =
            Some(Instant::now() - std::time::Duration::from_millis(300));
        let mut lost = ramp_frame(75, 2, 540, 0);
        lost[0].arrival = Duration::ZERO;
        assert!(state.feedback(&bwe, &mut lost));
        assert_eq!(state.estimated_bitrate, 3_000_000);
        for frame in 76..90 {
            state.feedback(&bwe, &mut ramp_frame(frame, 2, 540, 0));
            assert!(state.recovery_rate().is_none());
        }
    }

    #[test]
    fn a_clean_report_cannot_hide_recent_loss_in_the_receive_window() {
        let (mut state, bwe) = configured();
        state.target_bitrate_on_loss = 8_000_000;
        // The sender offers 4 Mbit/s. Losing 40% for half the window makes
        // that look like unused capacity even after the loss average decays.
        let mut first: Vec<_> = (0..250)
            .map(|i| {
                packet(
                    i + 1,
                    1000 + 20 * (i / 10) as i64,
                    1002 + 20 * (i / 10) as i64,
                    1000,
                )
            })
            .collect();
        for packet in &mut first {
            if packet.seqnum % 5 < 2 {
                packet.arrival = Duration::ZERO;
            }
        }
        state.feedback(&bwe, &mut first);
        state.detector.last_loss_update =
            Some(Instant::now() - std::time::Duration::from_millis(100));
        let mut second = (250..500)
            .map(|i| {
                packet(
                    i + 1,
                    1000 + 20 * (i / 10) as i64,
                    1002 + 20 * (i / 10) as i64,
                    1000,
                )
            })
            .collect();
        state.feedback(&bwe, &mut second);
        let received = state.detector.effective_bitrate();
        assert!(received < (BETA * state.estimated_bitrate as f64) as Bitrate);
        assert!(state.detector.loss_ratio() < LOSS_INCREASE_THRESHOLD);
        fresh_overuse(&mut state);
        assert!(state.delay_control(&bwe));
        assert_eq!(state.estimated_bitrate, (BETA * received as f64) as Bitrate);
    }

    #[test]
    fn sender_load_or_a_growing_queue_still_requires_an_immediate_cut() {
        // The first sender fills the estimate even though the receiver sees
        // less. The second offers little but accumulates 200 ms of delay.
        for (sent_ms, received_ms) in [(100, 125), (200, 400)] {
            let (mut state, bwe) = configured();
            let mut packets = (0..50)
                .map(|index| {
                    let group = index / 25;
                    packet(
                        index as u64 + 1,
                        1000 + group * sent_ms,
                        1002 + group * received_ms,
                        1000,
                    )
                })
                .collect();
            state.feedback(&bwe, &mut packets);
            fresh_overuse(&mut state);
            let received = state.detector.effective_bitrate();
            assert!(state.delay_control(&bwe));
            assert_eq!(state.estimated_bitrate, (BETA * received as f64) as Bitrate);
        }
    }

    // This case also compiles against the unmodified upstream module. The
    // second assertion fails there: an already consumed Over observation cuts
    // the rate again when only the sparse received-byte window has changed.
    #[test]
    fn stale_overuse_cannot_cut_again_for_sparse_traffic() {
        let (mut state, bwe) = configured();
        received_rate(&mut state, 12_000, 100);
        fresh_overuse(&mut state);
        assert!(state.delay_control(&bwe));
        let proven = state.estimated_bitrate;
        assert!(proven > state.min_bitrate);

        received_rate(&mut state, 1_200, 600);
        state.last_decrease_on_delay = Instant::now() - std::time::Duration::from_millis(200);
        assert!(!state.delay_control(&bwe));
        assert_eq!(state.estimated_bitrate, proven);
    }

    #[test]
    fn new_delay_observations_still_reduce_a_congested_path() {
        let (mut state, bwe) = configured();
        received_rate(&mut state, 12_000, 100);
        fresh_overuse(&mut state);
        assert!(state.delay_control(&bwe));
        let first = state.estimated_bitrate;

        received_rate(&mut state, 8_000, 100);
        fresh_overuse(&mut state);
        assert!(state.delay_control(&bwe));
        assert!(state.estimated_bitrate < first);
    }

    #[test]
    fn idle_gap_restarts_observations_without_resetting_budget_or_pacer() {
        let (mut state, bwe) = configured();
        // Continue a stream approaching rollover, rather than starting with
        // an ambiguous initial 16-bit sequence number.
        state.detector.twcc_extended_seqnum = 65_533;
        state.feedback(&bwe, &mut vec![packet(65_534, 1_000, 1_002, 1_200)]);
        fresh_overuse(&mut state);
        state.last_delay_observation = state.detector.delay_observation;
        state.ema.update(100_000u32);
        state.budget_offset = -123;
        state
            .buffers
            .push_back(gst::Buffer::with_size(1_200).unwrap());

        state.feedback(&bwe, &mut vec![packet(0, 1_500, 1_502, 1_200)]);
        assert_eq!(state.estimated_bitrate, 4_000_000);
        assert_eq!(state.target_bitrate_on_delay, 4_000_000);
        assert_eq!(state.budget_offset, -123);
        assert_eq!(state.buffers.len(), 1);
        assert_eq!(state.detector.twcc_extended_seqnum, 65_536);
        assert_eq!(state.detector.usage, NetworkUsage::Normal);
        assert_eq!(state.detector.num_deltas, 0);
        assert_eq!(state.detector.last_received_packets.len(), 1);
        assert_eq!(
            state.detector.measurement_start,
            Some(Duration::milliseconds(1_500))
        );
        assert!(state.ema.average.is_none());
    }

    #[test]
    fn cutoff_rejects_late_feedback_without_corrupting_sequence_wrap() {
        let (mut state, bwe) = configured();
        // Continue a stream approaching rollover, rather than starting with
        // an ambiguous initial 16-bit sequence number.
        state.detector.twcc_extended_seqnum = 65_533;
        state.feedback(&bwe, &mut vec![packet(65_534, 1_000, 1_002, 1_200)]);
        state.feedback(&bwe, &mut vec![packet(0, 1_500, 1_502, 1_200)]);
        let generation = state.detector.measurement_generation;
        let rtts = state.detector.rtts.len();
        state.last_decrease_on_loss = Instant::now() - std::time::Duration::from_millis(300);
        assert!(!state.feedback(&bwe, &mut vec![packet(65_535, 1_001, 0, 1_200)]));
        assert_eq!(state.estimated_bitrate, 4_000_000);
        assert_eq!(state.detector.measurement_generation, generation);
        assert_eq!(state.detector.twcc_extended_seqnum, 65_536);
        assert_eq!(state.detector.rtts.len(), rtts);

        state.feedback(&bwe, &mut vec![packet(1, 1_501, 1_503, 1_200)]);
        assert_eq!(state.detector.twcc_extended_seqnum, 65_537);
        assert_eq!(state.detector.last_received_packets.len(), 2);
    }

    #[test]
    fn only_a_full_250_ms_sender_gap_restarts_timing() {
        gst::init().unwrap();
        let mut detector = Detector::new(Estimator::Kalman);
        assert!(detector.update(&mut vec![packet(1, 1_000, 1_002, 1_200)]));
        assert!(detector.update(&mut vec![packet(2, 1_249, 1_251, 1_200)]));
        assert_eq!(detector.measurement_generation, 0);
        assert!(detector.update(&mut vec![packet(3, 1_499, 1_501, 1_200)]));
        assert_eq!(detector.measurement_generation, 1);
        assert_eq!(detector.last_received_packets.len(), 1);
    }

    #[test]
    fn current_loss_still_reduces_the_budget_across_an_idle_gap() {
        let (mut state, bwe) = configured();
        state.feedback(&bwe, &mut vec![packet(1, 1_000, 1_002, 1_200)]);
        state.detector.last_loss_update = Some(Instant::now() - std::time::Duration::from_secs(1));
        state.last_decrease_on_loss = Instant::now() - std::time::Duration::from_millis(300);
        assert!(state.feedback(&bwe, &mut vec![packet(2, 1_500, 0, 1_200)]));
        assert_eq!(state.detector.measurement_generation, 1);
        assert_eq!(state.target_bitrate_on_delay, 4_000_000);
        assert_eq!(state.estimated_bitrate, 2_000_000);
    }

    #[test]
    fn one_feedback_batch_can_straddle_idle_without_dropping_its_loss() {
        let (mut state, bwe) = configured();
        state.feedback(&bwe, &mut vec![packet(1, 1_000, 1_002, 1_200)]);
        state.detector.last_loss_update = Some(Instant::now() - std::time::Duration::from_secs(1));
        state.last_decrease_on_loss = Instant::now() - std::time::Duration::from_millis(300);
        assert!(state.feedback(
            &bwe,
            &mut vec![packet(2, 1_001, 0, 1_200), packet(3, 1_501, 1_503, 1_200),]
        ));
        assert_eq!(state.detector.measurement_generation, 1);
        assert_eq!(state.detector.last_received_packets.len(), 1);
        assert_eq!(state.estimated_bitrate, 3_000_000);
        state.detector.last_loss_update =
            Some(Instant::now() - std::time::Duration::from_millis(100));
        state.feedback(&bwe, &mut vec![packet(4, 1_600, 1_602, 1_200)]);
        assert!(!state.detector.clean_feedback());
        state.feedback(&bwe, &mut vec![packet(5, 2_601, 2_603, 1_200)]);
        assert!(state.detector.clean_feedback());
    }

    #[test]
    fn sparse_loss_free_bursts_keep_the_budget_after_idle() {
        let (mut state, bwe) = configured();
        state.feedback(&bwe, &mut vec![packet(1, 1_000, 1_002, 1_200)]);
        fresh_overuse(&mut state);
        state.last_delay_observation = state.detector.delay_observation;
        for i in 0..10 {
            state.feedback(
                &bwe,
                &mut vec![packet(
                    2 + i,
                    3_100 + i as i64 * 600,
                    3_102 + i as i64 * 600,
                    1_200,
                )],
            );
            assert_eq!(state.estimated_bitrate, 4_000_000);
        }
        assert_eq!(state.detector.measurement_generation, 10);
    }
    #[test]
    fn refinement_tail_keeps_proven_rate_without_a_long_initial_pause() {
        let (mut state, bwe) = configured();
        state.feedback(&bwe, &mut vec![packet(1, 1_000, 1_002, 1_200)]);
        received_rate(&mut state, 12_000, 100);
        fresh_overuse(&mut state);
        assert!(state.delay_control(&bwe));
        let proven = state.estimated_bitrate;
        assert!(proven > state.min_bitrate);
        // A 500-ms refinement tick is not 500 ms of wire silence. Model the
        // previous burst consuming 100 ms before the next sparse update.
        for i in 0..10 {
            state.feedback(
                &bwe,
                &mut vec![packet(
                    3 + i,
                    1_400 + i as i64 * 400,
                    1_402 + i as i64 * 400,
                    1_200,
                )],
            );
            assert_eq!(state.estimated_bitrate, proven);
        }
        assert_eq!(state.detector.measurement_generation, 10);
    }
}
