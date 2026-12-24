// SPDX-License-Identifier: MPL-2.0

//! The element's rules in made-up time: pictures go through the pacer into a simulated
//! line, whose reports go back into the estimate. Only the last test uses the real element.

use super::*;

const PACKET: usize = 1200;

fn ms(value: i64) -> Duration {
    Duration::milliseconds(value)
}

fn packet(size: usize, ends: bool) -> gst::Buffer {
    let mut bytes = vec![0; size.max(2)];
    bytes[1] = if ends { 0x80 } else { 0 };
    gst::Buffer::from_slice(bytes)
}

/// Takes `rate` bits a second. Everything in excess queues before it.
struct Wire {
    rate: f64,
    /// So many bytes pass at once, and are earned again while less is sent than it takes.
    burst: f64,
    delay: Duration,
    /// Arrivals are handed over together at multiples of this time.
    lump: Duration,
    /// What would arrive in this time arrives at its end.
    held: (Duration, Duration),
    /// Extra time of each picture on its way.
    uneven: fn(u32) -> Duration,
    /// The receiver's clock against ours.
    clock: f64,
    lost: fn(usize) -> bool,
    silent: bool,

    free_at: Duration,
    earned: f64,
    last_arrival: Duration,
    sent: usize,
}

impl Wire {
    fn new(rate: f64) -> Self {
        Self {
            rate,
            burst: 0.,
            delay: ms(20),
            lump: Duration::ZERO,
            held: (Duration::ZERO, Duration::ZERO),
            uneven: |_| Duration::ZERO,
            clock: 1.,
            lost: |_| false,
            silent: false,
            free_at: Duration::ZERO,
            earned: 0.,
            last_arrival: Duration::ZERO,
            sent: 0,
        }
    }

    fn pass(&mut self, now: Duration, size: usize, picture: u32) -> Option<Duration> {
        self.sent += 1;
        if (self.lost)(self.sent) {
            return None;
        }
        let begin = self.free_at.max(now);
        let earned = (begin - self.free_at).as_seconds_f64() * self.rate / 8.;
        let missing = size as f64 - (self.earned + earned).min(self.burst);
        self.earned = (-missing).max(0.);
        self.free_at = begin + Duration::seconds_f64(missing.max(0.) * 8. / self.rate);
        let mut arrival = self.free_at + self.delay + (self.uneven)(picture);
        if arrival >= self.held.0 && arrival < self.held.1 {
            arrival = self.held.1;
        }
        if !self.lump.is_zero() {
            let lumps = (arrival.as_seconds_f64() / self.lump.as_seconds_f64()).ceil();
            arrival = self.lump * lumps;
        }
        self.last_arrival = self.last_arrival.max(arrival);
        Some(self.last_arrival)
    }
}

struct Run {
    state: State,
    wire: Wire,
    now: Duration,
    pictures: u32,
    waiting: VecDeque<(u32, usize)>,
    unreported: Vec<Packet>,
    reports: VecDeque<(Duration, Vec<Packet>)>,
    /// When each packet left, and of which picture it is.
    left: Vec<(Duration, u32)>,
    /// Each value, when it began and why.
    values: Vec<(Duration, f64, &'static str)>,
    longest_way: Duration,
}

impl Run {
    /// Starts with an unknown line.
    fn new(wire: Wire) -> Self {
        gst::init().unwrap();
        Self {
            state: State::default(),
            wire,
            now: ms(1000),
            pictures: 0,
            waiting: VecDeque::new(),
            unreported: Vec::new(),
            reports: VecDeque::new(),
            left: Vec::new(),
            values: Vec::new(),
            longest_way: Duration::ZERO,
        }
    }

    fn with_value(wire: Wire, value: f64) -> Self {
        let mut run = Self::new(wire);
        run.state.line.set_rate(Some(value));
        run
    }

    fn value(&self) -> f64 {
        self.state.line.rate() as f64
    }

    fn picture(&mut self, bytes: usize) {
        self.pictures += 1;
        let mut packets = 0;
        let mut rest = bytes;
        while rest > 0 {
            let size = rest.min(PACKET);
            rest -= size;
            packets += 1;
            self.state.buffers.push_back(packet(size, rest == 0));
        }
        self.waiting.push_back((self.pictures, packets));
        self.step();
    }

    fn note(&mut self) {
        let value = self.value();
        if self.values.last().is_none_or(|(_, last, _)| *last != value) {
            self.values.push((self.now, value, self.state.line.reason));
        }
    }

    fn step(&mut self) {
        while self.reports.front().is_some_and(|(at, _)| *at <= self.now) {
            let (_, packets) = self.reports.pop_front().unwrap();
            self.state.line.report(self.now, &packets);
            self.note();
        }
        self.state.line.overdue(self.now);
        self.note();
        loop {
            let list = self.state.leaving(self.now);
            if list.is_empty() {
                break;
            }
            for buffer in list {
                self.leave(buffer.size());
            }
        }
    }

    fn leave(&mut self, size: usize) {
        let (picture, packets) = self.waiting.front_mut().unwrap();
        *packets -= 1;
        self.left.push((self.now, *picture));
        let arrival = self.wire.pass(self.now, size, *picture);
        if let Some(arrival) = arrival {
            self.longest_way = self.longest_way.max(arrival - self.now);
        }
        self.unreported.push(Packet {
            departure: self.now,
            arrival: arrival.map_or(Duration::ZERO, |at| at * self.wire.clock),
            size,
        });
        // The receiver reports when the last packet of a picture is there.
        if *packets == 0 {
            self.waiting.pop_front();
            if let Some(arrival) = arrival
                && !self.wire.silent
            {
                self.reports
                    .push_back((arrival + self.wire.delay, mem::take(&mut self.unreported)));
            }
        }
    }

    fn until(&mut self, end: Duration) {
        loop {
            let next = [
                self.reports.front().map(|(at, _)| *at),
                self.state.wake_at(self.now),
            ]
            .into_iter()
            .flatten()
            .min()
            .filter(|at| *at < end);
            let Some(at) = next else { break };
            self.now = self.now.max(at);
            self.step();
        }
        self.now = end;
        self.step();
    }

    /// Pictures of this size for this time, as the engine takes them: none while an earlier
    /// one still waits.
    fn pictures_for(&mut self, time: Duration, each: Duration, bytes: impl Fn(&Self) -> usize) {
        let end = self.now + time;
        while self.now < end {
            if self.state.buffers.is_empty() {
                self.picture(bytes(self));
            }
            self.until(self.now + each);
        }
    }

    /// How often the value fell since then.
    fn falls(&self, begin: Duration) -> usize {
        let values: Vec<_> = self.since(begin).collect();
        values.windows(2).filter(|pair| pair[1] < pair[0]).count()
    }

    fn since(&self, begin: Duration) -> impl Iterator<Item = f64> {
        self.values
            .iter()
            .filter(move |(at, ..)| *at >= begin)
            .map(|(_, value, _)| *value)
    }

    /// For the message of a test that fails.
    fn history(&self, begin: Duration) -> String {
        self.values
            .iter()
            .filter(|(at, ..)| *at >= begin)
            .map(|(at, value, reason)| {
                format!("\n{:6} ms {:9.0} {reason}", (*at - begin).whole_milliseconds(), value)
            })
            .collect()
    }
}

const PICTURE: Duration = Duration::microseconds(33_333);

/// As much as the value allows until the next picture.
fn full(run: &Run) -> usize {
    ((run.value() * PICTURE.as_seconds_f64() / 8.) as usize).clamp(100, 60_000)
}

#[test]
fn an_unknown_line_gets_ten_packets_and_the_rest_at_what_they_showed() {
    let mut run = Run::new(Wire::new(5e6));
    run.picture(8 * PACKET);
    run.picture(32 * PACKET);
    assert_eq!(run.value(), 0.);
    assert_eq!(run.left.len(), 10);
    // The first picture needs 15.4 ms on this line, and 40 ms there and back. Its report
    // proves the line, but no more than a quarter above what arrived in this time.
    run.until(ms(1055));
    assert_eq!(run.left.len(), 10);
    run.until(ms(1056));
    let step = 1.25 * (8 * PACKET * 8) as f64 / 55.36e-3;
    assert!((run.value() - step).abs() < 0.01 * step, "{}", run.value());
    run.until(ms(1300));
    assert_eq!(run.left.len(), 40);
    let gaps = run.left[18..].windows(2).map(|pair| pair[1].0 - pair[0].0);
    assert!(gaps.min().unwrap() > Duration::ZERO);
    assert!(run.longest_way < ms(60), "{}", run.longest_way);
}

#[test]
fn a_long_first_picture_leaves_to_its_end_because_only_that_is_reported() {
    let mut run = Run::new(Wire::new(5e6));
    run.picture(40 * PACKET);
    run.picture(5 * PACKET);
    assert_eq!(run.left.len(), 40);
    run.until(ms(1200));
    assert_eq!(run.left.len(), 45);
    assert!((3e6..=5e6).contains(&run.value()), "{}", run.value());
}

#[test]
fn an_unknown_line_without_a_report_gets_ten_more_after_one_two_and_four_seconds() {
    let mut run = Run::new(Wire::new(5e6));
    run.wire.silent = true;
    for _ in 0..12 {
        run.picture(5 * PACKET);
    }
    run.until(ms(12_000));
    let begins = run.left.iter().step_by(10).map(|(at, _)| (*at - ms(1000)).whole_milliseconds());
    assert_eq!(begins.collect::<Vec<_>>(), [0, 1000, 3000, 7000]);
    assert_eq!(run.value(), 0.);
}

#[test]
fn another_way_is_opened_again_and_old_packets_say_nothing_about_it() {
    let mut run = Run::with_value(Wire::new(20e6), 10e6);
    run.pictures_for(ms(500), PICTURE, full);
    assert!(run.value() > 15e6);
    run.wire.rate = 1e6;
    run.state.line.set_rate(None);
    run.state.free_at = None;
    run.until(run.now + ms(30));
    assert_eq!(run.value(), 0.);
    run.picture(30 * PACKET);
    run.until(run.now + ms(400));
    assert!((0.7e6..=1e6).contains(&run.value()), "{}", run.value());
}

#[test]
fn proofs_raise_the_value_by_a_quarter_in_each_round_trip_and_never_above_the_line() {
    for paced_by_transport in [false, true] {
        let mut run = Run::with_value(Wire::new(10e6), 1e6);
        run.state.paced_by_transport = paced_by_transport;
        // Ten steps lead from 1 to 9 Mbit/s. A round trip takes two pictures here, and the
        // step after it is seen one picture later.
        run.pictures_for(ms(1000), PICTURE, full);
        assert!((7e6..=10e6).contains(&run.value()), "{}", run.value());
        run.pictures_for(ms(5000), PICTURE, full);
        let highest = run.since(Duration::ZERO).fold(0., f64::max);
        assert!(highest <= 10.8e6, "{highest}");
        assert!(run.longest_way < ms(150), "{}", run.longest_way);
    }
}

#[test]
fn lumps_and_uneven_transit_are_no_proof_of_a_faster_line() {
    let mut lumps = Wire::new(4e6);
    lumps.lump = ms(50);
    let mut uneven = Wire::new(4e6);
    uneven.uneven = |picture| ms([0, 13, 4, 21, 8][picture as usize % 5]);
    for wire in [lumps, uneven] {
        let mut run = Run::with_value(wire, 1e6);
        run.pictures_for(ms(10_000), PICTURE, |_| 12 * PACKET);
        let highest = run.since(Duration::ZERO).fold(0., f64::max);
        assert!(highest <= 4e6, "{highest}");
    }
}

#[test]
fn typing_for_a_minute_leaves_the_value_alone() {
    let mut run = Run::with_value(Wire::new(100e6), 8e6);
    run.wire.uneven = |picture| ms([0, 3, 1, 2][picture as usize % 4]);
    run.pictures_for(ms(60_000), ms(200), |_| 300);
    assert_eq!(run.value(), 8e6);
}

#[test]
fn clocks_that_drift_apart_for_an_hour_change_nothing() {
    for clock in [1. + 100e-6, 1. - 100e-6] {
        let mut run = Run::with_value(Wire::new(10e6), 4e6);
        run.wire.clock = clock;
        run.pictures_for(ms(3_600_000), ms(200), |_| 300);
        assert_eq!(run.value(), 4e6);
        run.until(run.now + ms(3_600_000));
        run.pictures_for(ms(600), PICTURE, full);
        assert!(run.value() > 7e6, "{}", run.value());
    }
}

#[test]
fn a_hold_up_costs_at_most_fifteen_percent_for_each_interval() {
    let mut run = Run::with_value(Wire::new(100e6), 8e6);
    run.pictures_for(ms(1000), PICTURE, |_| 2 * PACKET);
    let (begin, before) = (run.now, run.value());
    run.wire.held = (begin, begin + ms(120));
    run.pictures_for(ms(1000), PICTURE, |_| 2 * PACKET);
    let mut last = (begin - ms(100), before);
    for (at, value, _) in run.values.iter().filter(|(at, ..)| *at >= begin) {
        if *value < last.1 {
            assert!(*value >= 0.84 * last.1, "{} to {value}", last.1);
            assert!(*at - last.0 >= ms(99));
            last = (*at, *value);
        }
    }
    run.pictures_for(ms(200), PICTURE, |_| 40_000);
    assert!(run.value() >= before);
}

#[test]
fn a_busy_line_that_becomes_slower_is_followed_at_once() {
    let mut run = Run::with_value(Wire::new(10e6), 8e6);
    run.pictures_for(ms(2000), PICTURE, full);
    let begin = run.now;
    run.wire.rate = 2e6;
    run.pictures_for(ms(1500), PICTURE, full);
    assert!((1.2e6..=2.1e6).contains(&run.value()), "{}", run.value());
    // Nothing leaves before the queue is gone, so what leaves then does not wait.
    run.until(run.now.max(run.state.line.busy_until()));
    run.longest_way = Duration::ZERO;
    run.pictures_for(ms(3000), PICTURE, full);
    assert!(run.longest_way < ms(150), "{}{}", run.longest_way, run.history(begin));
    assert!((1.4e6..=2.1e6).contains(&run.value()), "{}", run.value());
}

#[test]
fn a_growing_queue_is_found_behind_the_packets_of_a_picture_that_wait_for_each_other() {
    let mut run = Run::with_value(Wire::new(2.5e6), 3.5e6);
    run.pictures_for(ms(3000), PICTURE, full);
    run.longest_way = Duration::ZERO;
    run.pictures_for(ms(10_000), PICTURE, full);
    // A picture needs 33 ms at the value of the line, and 20 ms there.
    assert!(run.longest_way < ms(120), "{}", run.longest_way);
    assert!((1.9e6..=2.8e6).contains(&run.value()), "{}", run.value());
}

#[test]
fn a_whole_picture_proves_more_than_its_front_when_the_transit_is_uneven() {
    let mut wire = Wire::new(100e6);
    wire.uneven = |picture| ms([0, 13, 4, 21, 8][picture as usize % 5]);
    let mut run = Run::with_value(wire, 4e6);
    run.state.paced_by_transport = true;
    // The front of 11 kB in 12 ms of variation proves less than 8 Mbit/s.
    run.pictures_for(ms(2000), PICTURE, |_| 60_000);
    let highest = run.since(Duration::ZERO).fold(0., f64::max);
    assert!(highest > 12e6, "{highest}");
}

#[test]
fn a_burst_proves_no_more_than_a_step_above_what_arrived() {
    let mut wire = Wire::new(500e3);
    wire.burst = 100_000.;
    wire.earned = 100_000.;
    let mut run = Run::new(wire);
    run.picture(10 * PACKET);
    run.until(ms(1100));
    // 12 kB in a round trip of 40 ms, and a quarter more.
    assert!((2.9e6..=3.01e6).contains(&run.value()), "{}", run.value());
}

#[test]
fn a_line_with_bursts_is_known_after_two_cuts_until_it_becomes_faster() {
    let mut wire = Wire::new(500e3);
    wire.burst = 100_000.;
    let mut run = Run::with_value(wire, 400e3);
    let mut longest = Vec::new();
    for _ in 0..12 {
        run.pictures_for(ms(10_000), ms(200), |_| 600);
        run.longest_way = Duration::ZERO;
        run.pictures_for(ms(10_000), PICTURE, full);
        longest.push(run.longest_way.whole_milliseconds());
    }
    assert!(longest[6..].iter().all(|way| *way < 500), "{longest:?}");
    run.wire.rate = 10e6;
    run.wire.burst = 0.;
    run.pictures_for(ms(15_000), PICTURE, full);
    assert!(run.value() > 7e6, "{}", run.value());
}

#[test]
fn a_missing_report_halves_the_value_and_silence_alone_does_not() {
    let mut run = Run::with_value(Wire::new(10e6), 8e6);
    run.pictures_for(ms(1000), PICTURE, full);
    // The last report is on its way.
    run.until(run.now + ms(200));
    let before = run.value();
    run.until(run.now + ms(60_000));
    assert_eq!(run.value(), before);

    // The next picture would be the first to tell that the last packet of this one is lost.
    run.wire.silent = true;
    run.picture(3 * PACKET);
    run.until(run.now + ms(60_000));
    assert_eq!(run.value(), before);
    run.picture(3 * PACKET);
    run.until(run.now + ms(60_000));
    assert!((run.value() - before / 2.).abs() <= 1., "{}", run.value());

    run.pictures_for(ms(1000), PICTURE, |_| 3 * PACKET);
    assert!(run.value() <= before / 8., "{}", run.value());
    run.pictures_for(ms(3_600_000), ms(10_000), |_| 300);
    assert!(run.value() > 0.);
}

#[test]
fn a_picture_after_an_outage_leaves_to_its_end_and_the_value_comes_back() {
    let mut run = Run::with_value(Wire::new(2.5e6), 2e6);
    run.pictures_for(ms(1000), PICTURE, full);
    run.wire.silent = true;
    run.pictures_for(ms(3000), PICTURE, |_| 12 * PACKET);
    run.wire.silent = false;
    // The wait has become as long as the outage was at most.
    let (begin, left) = (run.now, run.left.len());
    run.pictures_for(ms(3000), PICTURE, |_| 12 * PACKET);
    let whole = &run.left[left..left + 12];
    assert_eq!(whole[0].1, whole[11].1);
    assert_eq!(whole[0].0, whole[11].0);
    assert!(whole[0].0 < begin + ms(3000));
    run.pictures_for(ms(3000), PICTURE, full);
    assert!(run.value() > 1.9e6, "{}", run.value());
}

#[test]
fn a_picture_that_needs_long_is_not_a_missing_report() {
    let mut run = Run::with_value(Wire::new(500e3), 450e3);
    run.state.paced_by_transport = true;
    run.pictures_for(ms(1000), PICTURE, full);
    let before = run.value();
    let begin = run.now;
    run.picture(60_000);
    run.until(begin + ms(1500));
    assert!(run.since(begin).all(|value| value >= before));
}

#[test]
fn ten_percent_loss_lowers_the_value() {
    let mut run = Run::with_value(Wire::new(100e6), 8e6);
    run.wire.lost = |packet| packet % 5 == 0;
    run.pictures_for(ms(400), PICTURE, |_| 2 * PACKET);
    assert!(run.falls(ms(1000)) > 0);
    let mut run = Run::with_value(Wire::new(100e6), 8e6);
    run.wire.lost = |packet| packet % 50 == 0;
    run.pictures_for(ms(5000), PICTURE, |_| 2 * PACKET);
    run.pictures_for(ms(60_000), ms(200), |_| 2 * PACKET);
    assert_eq!(run.falls(ms(1000)), 0);
}

#[test]
fn the_front_leaves_at_once_the_rest_at_the_value_and_a_pause_earns_nothing() {
    let mut run = Run::with_value(Wire::new(1e9), 9.6e6);
    run.until(ms(60_000));
    // A packet takes 1 ms.
    run.picture(30 * PACKET);
    assert_eq!(run.left.len(), 10);
    run.wire.silent = true;
    run.until(ms(60_010));
    assert_eq!(run.left.len(), 11);
    run.until(ms(60_020));
    assert_eq!(run.left.len(), 21);

    let mut run = Run::with_value(Wire::new(1e9), 9.6e6);
    run.state.paced_by_transport = true;
    run.picture(30 * PACKET);
    assert_eq!(run.left.len(), 30);
}

#[test]
fn the_element_releases_packets_in_order_and_stops() {
    gst::init().unwrap();
    let bwe = glib::Object::new::<super::super::BandwidthEstimator>();
    let mut harness = gst_check::Harness::with_element(&bwe, Some("sink"), Some("src"));
    harness.play();
    harness.set_src_caps(gst::Caps::builder("application/x-rtp").build());
    for size in [1_000, 1_100, 1_200] {
        harness.push(packet(size, true)).unwrap();
    }
    for size in [1_000, 1_100, 1_200] {
        assert_eq!(harness.pull().unwrap().size(), size);
    }
    assert!(harness.push_event(gst::event::FlushStart::new()));
    assert!(harness.push_event(gst::event::FlushStop::new(true)));
    let segment = gst::FormattedSegment::<gst::format::Time>::new();
    assert!(harness.push_event(gst::event::Segment::new(&segment)));
    harness.push(packet(400, true)).unwrap();
    assert_eq!(harness.pull().unwrap().size(), 400);

    // Nothing was reported, so ten packets may leave at first.
    for _ in 0..10 {
        harness.push(packet(400, true)).unwrap();
    }
    for _ in 0..6 {
        assert_eq!(harness.pull().unwrap().size(), 400);
    }
    assert!(harness.try_pull().is_none());
    assert_eq!(bwe.property::<u32>("waiting-bytes"), 4 * 400);
    assert_eq!(bwe.property::<u32>("estimated-bitrate"), 0);
    bwe.set_property("estimated-bitrate", 5_000_000u32);
    for _ in 0..4 {
        assert_eq!(harness.pull().unwrap().size(), 400);
    }

    bwe.set_state(gst::State::Null).unwrap();
    let state = bwe.imp().state.lock().unwrap();
    assert_eq!(state.flow_return, Err(gst::FlowError::Flushing));
    assert!(state.buffers.is_empty());
}
