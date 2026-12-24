// SPDX-License-Identifier: MPL-2.0

//! What the line carries, learned from the pictures that cross it.
//!
//! All packets of one picture are one group. Its first packets, ten at most, are its front
//! and leave without a gap, so they show the line even when the whole picture is small or
//! the sender spaces the rest. What a group carried is its bytes after the first packet
//! divided by the longest of three times: from its first to its last departure, from its
//! first to its last arrival, and from its first departure to its last arrival without the
//! shortest transit seen lately. A sender that spaces itself, a line that delivers in lumps
//! and a carrier that hands over everything at once each hide the line in one of them. The
//! measured variation of the transit is added, so the result is a lower bound.
//!
//! A line may let a burst through faster than it carries traffic for long. So one report
//! raises the value only a step above what arrived in the newest round trip. When two cuts
//! in a row have found the same, that is what the line sustains, and proofs lead no higher
//! until more has passed above it than any burst that ended in a queue.
//!
//! The packets of one picture queue behind each other on every line. Whether a queue grows
//! shows from picture to picture, in the first packet of each.
//!
//! Time comes from the caller and is that of the reports' departures.

use super::{
    BETA, Detector, Estimator, LOSS_DECREASE_THRESHOLD, LOSS_UPDATE_INTERVAL, NetworkUsage,
    PACKETS_RECEIVED_WINDOW, Packet,
};
use std::collections::VecDeque;
use time::Duration;

/// RFC 6928, section 2: what may be sent into a line that nothing is known about.
pub(super) const FRONT: usize = 10;

/// draft-ietf-ccwg-bbr, 2.16.1: how long the shortest transit counts. The clocks of two
/// computers drift apart, so an old one says nothing.
const TRANSIT_WINDOW: Duration = Duration::seconds(10);

/// draft-holmer-rmcat-transport-wide-cc-extensions: the unit of the arrival times.
const ARRIVAL_UNIT: Duration = Duration::microseconds(250);

/// RFC 6298, 2.1: how long the first report is waited for.
const FIRST_WAIT: Duration = Duration::seconds(1);

/// draft-ietf-rmcat-gcc-02, 5.5: the climb in a second, and its bound over what arrived.
const CLIMB: f64 = 1.08;
const ABOVE_ARRIVED: f64 = 1.5;

/// draft-ietf-ccwg-bbr, 5.3.3: how far above what arrives a line is tried.
const STEP: f64 = 1.25;

/// Linux, net/ipv4/tcp_bbr.c, bbr_lt_bw_ratio: two measurements this close are the same,
/// and their average is what the line sustains.
const SAME: f64 = 1. / 8.;

/// RFC 5348, 4.3: the lowest value is one packet in 64 s.
const LOWEST: f64 = 1_200. * 8. / 64.;

/// The arrival clock of the reports has 24 bits of 64 ms and begins anew after 12 days.
const CLOCK_RESTART: Duration = Duration::days(1);

/// A picture that leaves or has left, and what was reported about it.
struct Picture {
    begun: Duration,
    packets: usize,
    bytes: usize,
    reported: Vec<Packet>,
}

/// The newest traffic on both clocks, in bits a second.
struct Interval {
    sent: f64,
    arrived: f64,
}

/// What two cuts in a row have found.
struct Found {
    rate: f64,
    /// The largest burst above it that ended in a queue.
    burst: f64,
}

/// What a line carries for long, although it may let bursts through faster.
#[derive(Default)]
struct Sustained {
    /// Bits a second that a busy line let through at the last cut.
    last: Option<f64>,
    found: Option<Found>,
    /// Bytes that have passed above it, now and at most since the last cut.
    above: f64,
    highest: f64,
    last_arrival: Option<Duration>,
}

impl Sustained {
    /// A cut that measures something else ends what was found.
    fn cut(&mut self, arrived: f64) {
        let before = self.found.take().map_or(0., |found| found.burst);
        self.found = self
            .last
            .replace(arrived)
            .filter(|last| (arrived - last).abs() <= SAME * last)
            .map(|last| Found {
                rate: (arrived + last) / 2.,
                burst: before.max(self.highest),
            });
        (self.above, self.highest) = (0., 0.);
    }

    fn arrived(&mut self, arrival: Duration, bytes: usize) {
        let before = self.last_arrival.replace(arrival);
        let rate = self.found.as_ref().map(|found| found.rate).or(self.last);
        if let Some((rate, before)) = rate.zip(before) {
            let sustained = rate / 8. * (arrival - before).as_seconds_f64();
            self.above = (self.above + bytes as f64 - sustained).max(0.);
            self.highest = self.highest.max(self.above);
        }
    }

    /// After each report. A larger burst than any before means that the line has changed.
    fn check(&mut self) {
        self.found = self.found.take().filter(|found| self.above <= found.burst);
    }

    /// The most to which a proof may lead.
    fn most(&self) -> f64 {
        self.found.as_ref().map_or(f64::INFINITY, |found| found.rate)
    }
}

pub(super) struct Line {
    /// Bits a second. None: nothing is known yet, the line is being opened.
    rate: Option<f64>,

    /// Why the value changed last.
    pub(super) reason: &'static str,

    pub(super) detector: Detector,

    /// When the line was opened with its first packet.
    begun: Option<Duration>,
    /// From the first one of which not everything is reported.
    pictures: VecDeque<Picture>,
    /// Reported packets, lost ones too, the newest last, each with the begin of its picture.
    recent: VecDeque<(Duration, Packet)>,

    /// When a transit was reported, and its length; the first one is the shortest.
    transits: VecDeque<(Duration, Duration)>,
    last_transit: Option<(Duration, Duration)>,
    variation: Duration,
    round_trip: Option<Duration>,

    /// No report since the line was opened, or since one was missed. Then only so many packets
    /// leave before the next report, whatever the value is. The receiver reports when a
    /// picture ends, so one that is longer leaves to its end.
    asking: bool,
    admitted: usize,
    ended: bool,
    wait: Duration,
    /// Since when a report is waited for.
    waiting: Option<Duration>,

    reported_at: Option<Duration>,
    /// After a cut nothing leaves before the line has taken the queue that stands on it.
    busy_until: Duration,
    /// Only traffic that left after the last cut can justify the next one.
    cut_after: Option<Duration>,
    sustained: Sustained,
    lost: usize,
    counted: usize,
    loss_judged: Option<Duration>,
}

impl Line {
    pub(super) fn new(estimator: Estimator) -> Self {
        Self {
            rate: None,
            reason: "",
            detector: Detector::new(estimator),
            begun: None,
            pictures: VecDeque::new(),
            recent: VecDeque::new(),
            transits: VecDeque::new(),
            last_transit: None,
            variation: Duration::ZERO,
            round_trip: None,
            asking: true,
            admitted: FRONT,
            ended: false,
            wait: FIRST_WAIT,
            waiting: None,
            reported_at: None,
            busy_until: Duration::ZERO,
            cut_after: None,
            sustained: Sustained::default(),
            lost: 0,
            counted: 0,
            loss_judged: None,
        }
    }

    /// Bits a second; 0 while nothing is known.
    pub(super) fn rate(&self) -> u32 {
        self.rate.map_or(0, |rate| rate.max(1.) as u32)
    }

    /// Sets the value from outside. None opens the line, as for another pair of addresses:
    /// nothing learned on the way before says anything about it.
    pub(super) fn set_rate(&mut self, rate: Option<f64>) {
        if rate.is_none() {
            *self = Self::new(self.detector.estimator);
        }
        self.asking = rate.is_none();
        self.rate = rate;
    }

    /// Whether one more packet may leave without a report.
    pub(super) fn admits(&self) -> bool {
        !self.asking || self.admitted > 0 || !self.ended
    }

    pub(super) fn busy_until(&self) -> Duration {
        self.busy_until
    }

    /// How long the next packet has to wait for one of these bytes. None while asking: the
    /// report comes only after the last packet of the picture.
    pub(super) fn space(&self, bytes: usize) -> Option<Duration> {
        self.time_for(bytes).filter(|_| !self.asking)
    }

    /// How long the line needs for these bytes. None while nothing is known.
    fn time_for(&self, bytes: usize) -> Option<Duration> {
        self.rate
            .map(|rate| Duration::seconds_f64(bytes as f64 * 8. / rate))
    }

    /// Called directly before a packet leaves, so that its departure is not earlier.
    pub(super) fn leaves(&mut self, now: Duration, bytes: usize, begins: bool, ends: bool) {
        self.begun.get_or_insert(now);
        if begins || self.pictures.is_empty() {
            self.pictures.push_back(Picture {
                begun: now,
                packets: 0,
                bytes: 0,
                reported: Vec::new(),
            });
        }
        let picture = self.pictures.back_mut().unwrap();
        picture.packets += 1;
        picture.bytes += bytes;
        self.admitted = self.admitted.saturating_sub(1);
        self.ended |= ends;
        self.waiting.get_or_insert(now);
    }

    /// When the wait for a report ends.
    pub(super) fn due(&self) -> Option<Duration> {
        let since = self.waiting?;
        let Some(round_trip) = self.round_trip.filter(|_| self.rate.is_some()) else {
            return Some(since + self.wait);
        };
        let index = self
            .pictures
            .iter()
            .position(|picture| picture.reported.len() < picture.packets)?;
        // When the last packet of a picture is lost, the next picture is the first whose
        // report can tell it.
        let next = self.pictures.get(index + 1)?;
        let oldest = &self.pictures[index];
        let packet = oldest.bytes / oldest.packets;
        // RFC 5348, 4.3.
        let wait = (round_trip * 4_i32).max(self.time_for(2 * packet)?);
        if self.asking {
            return Some(since + wait);
        }
        // A picture is reported when it is there, so the wait begins when the line has had
        // the time that it needs for it.
        let through = oldest.begun + self.time_for(oldest.bytes)?;
        Some(since.max(next.begun).max(through) + wait)
    }

    /// No report came although something is on its way. True when the value has changed.
    pub(super) fn overdue(&mut self, now: Duration) -> bool {
        if self.due().is_none_or(|due| now < due) {
            return false;
        }
        self.reason = "no report";
        // While nothing more leaves, silence says nothing more.
        self.waiting = None;
        (self.asking, self.admitted, self.ended) = (true, FRONT, false);
        match &mut self.rate {
            // RFC 5348, 4.4.
            Some(rate) => {
                *rate = (*rate / 2.).max(LOWEST);
                true
            }
            // RFC 6298, 5.5.
            None => {
                self.wait *= 2;
                false
            }
        }
    }

    /// A report has arrived. True when the value has changed.
    pub(super) fn report(&mut self, now: Duration, packets: &[Packet]) -> bool {
        // What left before the line was opened went another way.
        let Some(begun) = self.begun else {
            return false;
        };
        let packets = &packets[packets.partition_point(|packet| packet.departure < begun)..];
        let Some(newest) = packets.last().map(|packet| packet.departure) else {
            return false;
        };
        let before = self.rate;
        let elapsed = self.reported_at.map_or(Duration::ZERO, |last| now - last);
        self.reported_at = Some(now);

        // RFC 5348, 4.3.
        let sample = now - newest;
        self.round_trip = Some(self.round_trip.map_or(sample, |old| old * 0.9_f64 + sample * 0.1_f64));

        let clock_restarted = packets
            .iter()
            .find_map(|packet| packet.arrived())
            .zip(self.recent.iter().rev().find_map(|(_, packet)| packet.arrived()))
            .is_some_and(|(arrival, last)| arrival + CLOCK_RESTART < last);
        if clock_restarted {
            self.detector = Detector::new(self.detector.estimator);
            self.recent.clear();
            self.transits.clear();
            self.last_transit = None;
            self.sustained.last_arrival = None;
        }
        let (proof, firsts) = self.absorb(now, packets);
        let observed = self.detector.update(now, &firsts);

        let on_its_way = self
            .pictures
            .iter()
            .any(|picture| picture.reported.len() < picture.packets);
        self.waiting = on_its_way.then_some(now);

        match self.rate {
            None => {
                self.wait = FIRST_WAIT;
                self.reason = "opened";
                let arrived: usize = packets
                    .iter()
                    .filter(|packet| packet.arrived().is_some())
                    .map(|packet| packet.size)
                    .sum();
                let most = STEP * arrived as f64 * 8. / sample.max(ARRIVAL_UNIT).as_seconds_f64();
                self.rate = proof.map(|proof| proof.min(most));
            }
            Some(rate) => {
                let judged = self.judge(now, elapsed, rate, observed, proof);
                self.rate = Some(judged.max(LOWEST));
                let cut = self.cut_after == Some(now);
                if cut || now < self.busy_until {
                    let until = now + self.queued(sample);
                    // Later reports can only show that the queue goes sooner.
                    self.busy_until = if cut { until } else { until.min(self.busy_until) };
                    // An interval with this pause in it would not show a busy line.
                    self.cut_after = Some(self.busy_until);
                }
            }
        }
        (self.asking, self.admitted, self.ended) = (self.rate.is_none(), FRONT, false);
        self.rate != before
    }

    /// How long the line needs, at the new value, for what is on its way and has not been
    /// reported, beyond what a round trip without a queue holds.
    fn queued(&self, round_trip: Duration) -> Duration {
        let on_its_way: usize = self
            .pictures
            .iter()
            .map(|picture| {
                let reported: usize = picture.reported.iter().map(|packet| packet.size).sum();
                picture.bytes - reported
            })
            .sum();
        let queue = self.transits.back().map_or(Duration::ZERO, |last| last.1 - self.transits[0].1);
        let time = self.time_for(on_its_way).unwrap_or(Duration::ZERO);
        (time + queue - round_trip).max(Duration::ZERO)
    }

    fn judge(
        &mut self,
        now: Duration,
        elapsed: Duration,
        rate: f64,
        observed: bool,
        proof: Option<f64>,
    ) -> f64 {
        // draft-ietf-rmcat-gcc-02, section 6. Among so few packets that a single lost one
        // is above the limit, the loss is not known.
        if now - *self.loss_judged.get_or_insert(now) >= LOSS_UPDATE_INTERVAL
            && self.counted as f64 * LOSS_DECREASE_THRESHOLD >= 1.
        {
            let loss = self.lost as f64 / self.counted as f64;
            (self.lost, self.counted, self.loss_judged) = (0, 0, Some(now));
            if loss > LOSS_DECREASE_THRESHOLD {
                if let Some(interval) = self.interval(None, Duration::ZERO)
                    && interval.sent >= BETA * rate
                {
                    self.sustained.cut(interval.arrived);
                }
                self.reason = "loss";
                return rate * (1. - 0.5 * loss);
            }
        }

        if self.detector.usage == NetworkUsage::Over {
            if !observed {
                return rate;
            }
            let Some(interval) = self.interval(self.cut_after, Duration::ZERO) else {
                return rate;
            };
            self.cut_after = Some(now);
            // Only a busy line shows with what arrives how much it carries.
            return if interval.sent >= BETA * rate {
                self.sustained.cut(interval.arrived);
                self.reason = "queue on a busy line";
                rate.min(BETA * interval.arrived)
            } else {
                self.reason = "queue";
                BETA * rate
            };
        }

        let Some(interval) = self
            .round_trip
            .and_then(|round_trip| self.interval(None, round_trip))
        else {
            return rate;
        };
        if let Some(proof) = proof {
            let most = (STEP * interval.arrived).min(self.sustained.most());
            if proof.min(most) > rate {
                self.reason = "proof";
                return proof.min(most);
            }
        }

        // Without proof the value climbs only while it is really being used.
        if self.detector.usage == NetworkUsage::Normal && interval.sent >= BETA * rate {
            self.reason = "climb";
            let climbed = rate * CLIMB.powf(elapsed.as_seconds_f64().min(1.));
            return climbed.min(ABOVE_ARRIVED * interval.arrived).max(rate);
        }
        rate
    }

    /// Takes the packets of a report over. Returns the most that one of its pictures proves,
    /// and the first packet of each picture that arrived.
    fn absorb(&mut self, now: Duration, packets: &[Packet]) -> (Option<f64>, Vec<Packet>) {
        let mut touched = Vec::new();
        let mut firsts = Vec::new();
        for &packet in packets {
            self.counted += 1;
            self.lost += usize::from(packet.arrived().is_none());
            // A packet belongs to the last picture that had begun when it left.
            let Some(index) = self
                .pictures
                .iter()
                .rposition(|picture| picture.begun <= packet.departure)
            else {
                continue;
            };
            self.recent.push_back((self.pictures[index].begun, packet));
            if let Some(arrival) = packet.arrived() {
                self.sustained.arrived(arrival, packet.size);
                let transit = arrival - packet.departure;
                while self.transits.back().is_some_and(|(_, last)| *last >= transit) {
                    self.transits.pop_back();
                }
                self.transits.push_back((now, transit));
                let reported = &self.pictures[index].reported;
                if reported.iter().all(|packet| packet.arrived().is_none()) {
                    firsts.push(packet);
                    // RFC 3550, 6.4.1. After a long pause the clocks have drifted apart.
                    if let Some((at, last)) = self.last_transit.replace((now, transit))
                        && now - at < TRANSIT_WINDOW
                    {
                        self.variation += ((transit - last).abs() - self.variation) / 16_i32;
                    }
                }
            }
            self.pictures[index].reported.push(packet);
            if touched.last() != Some(&index) {
                touched.push(index);
            }
        }
        self.sustained.check();
        while self.transits.len() > 1 && self.transits[0].0 < now - TRANSIT_WINDOW {
            self.transits.pop_front();
        }
        if let Some(&(_, last)) = self.recent.back() {
            while self.recent[0].1.departure < last.departure - PACKETS_RECEIVED_WINDOW {
                self.recent.pop_front();
            }
        }

        let proof = touched
            .iter()
            .filter_map(|&index| self.proof(&self.pictures[index].reported))
            .reduce(f64::max);
        // Reports come in order, so nothing more is said about earlier pictures.
        if let Some(&index) = touched.last() {
            self.pictures.drain(..index);
        }
        if self.pictures.len() > 1 && self.pictures[0].reported.len() >= self.pictures[0].packets {
            self.pictures.pop_front();
        }
        (proof, firsts)
    }

    /// Each of the two is a lower bound, so the larger one counts.
    fn proof(&self, packets: &[Packet]) -> Option<f64> {
        let front = self.carried(&packets[..packets.len().min(FRONT)]);
        let whole = self.carried(packets);
        front.into_iter().chain(whole).reduce(f64::max)
    }

    /// Bits a second that these packets of one picture proved.
    fn carried(&self, packets: &[Packet]) -> Option<f64> {
        let mut arrived = packets
            .iter()
            .filter_map(|packet| packet.arrived().map(|arrival| (packet.departure, arrival, packet.size)));
        let first = arrived.next()?;
        let (mut departure, mut arrival, mut bytes) = (first.0, first.1, 0);
        for packet in arrived {
            departure = departure.max(packet.0);
            arrival = arrival.max(packet.1);
            bytes += packet.2;
        }
        if bytes == 0 {
            return None;
        }
        let shortest = self.transits.front()?.1;
        let time = (departure - first.0)
            .max(arrival - first.1)
            .max(arrival - first.0 - shortest)
            + self.variation
            + ARRIVAL_UNIT;
        Some(bytes as f64 * 8. / time.as_seconds_f64())
    }

    /// The newest traffic from the end of an earlier picture on, at least so long on both
    /// clocks. Only whole pictures: the packets of a front leave together, so an interval that
    /// begins among them would miss most of them.
    fn interval(&self, after: Option<Duration>, least: Duration) -> Option<Interval> {
        let mut newest: Option<(Duration, Duration)> = None;
        let mut later = Duration::MAX;
        let (mut sent, mut arrived) = (0, 0);
        for &(begun, packet) in self.recent.iter().rev() {
            if after.is_some_and(|after| packet.departure <= after) {
                return None;
            }
            if let Some(arrival) = packet.arrived() {
                let (last_departure, last_arrival) =
                    *newest.get_or_insert((packet.departure, arrival));
                let departures = last_departure - packet.departure;
                let arrivals = last_arrival - arrival;
                if begun < later
                    && departures >= least
                    && arrivals >= least.max(ARRIVAL_UNIT)
                {
                    return Some(Interval {
                        sent: sent as f64 * 8. / departures.as_seconds_f64(),
                        arrived: arrived as f64 * 8. / arrivals.as_seconds_f64(),
                    });
                }
                later = begun;
                arrived += packet.size;
            }
            if newest.is_some() {
                sent += packet.size;
            }
        }
        None
    }
}
