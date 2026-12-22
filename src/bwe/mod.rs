//! Google Congestion Control (GoogCC) Bandwidth Estimation based on TWCC feedback.
//!
//! This implementation is ported from libWebRTC's GoogCC and goes beyond the simplified
//! IETF draft (<https://datatracker.ietf.org/doc/html/draft-ietf-rmcat-gcc-02>) to include
//! WebRTC's production features:
//!
//! - Delay-based control (trendline estimator with AIMD rate control)
//! - Loss-based control (with inherent loss rate estimation)
//! - Probe controller with state machine and multi-stage probing strategy
//! - ALR (Application Limited Region) detection and periodic probing
//! - Link capacity estimation from ALR probes
//!
//! The probe controller in particular closely matches WebRTC's `ProbeController` behavior
//! and default constants, enabling compatible bandwidth discovery with WebRTC endpoints.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use crate::Reason;
use crate::rtp_::{Bitrate, DataSize, TwccClusterId, TwccSendRecord, TwccSeq};
use crate::util::Soonest;

mod acked_recent;
mod alr_detector;
pub(crate) mod api;
mod delay;
mod link_capacity_estimator;
mod loss_controller;
mod macros;
mod probe;
mod robust_throughput_estimator;
mod smoother;
mod time;

use acked_recent::{AckedRecent, SentRecent};
use alr_detector::AlrDetector;
use delay::DelayController;
use link_capacity_estimator::LinkCapacityEstimator;
use loss_controller::{LossController, LossControllerState};
use macros::log_loss;
use robust_throughput_estimator::RobustThroughputEstimator;
use smoother::EstimateSmoother;

pub(crate) use macros::{log_pacer_media_debt, log_pacer_padding_debt};
#[cfg(test)]
pub(crate) use probe::ProbeKind;
pub(crate) use probe::{BandwidthLimitedCause, ProbeEstimator};
pub(crate) use probe::{ProbeClusterState, ProbeControl};

#[cfg(feature = "_internal_test_exports")]
pub use probe::ProbeClusterConfig;
#[cfg(not(feature = "_internal_test_exports"))]
pub(crate) use probe::ProbeClusterConfig;

const STARTUP_PHASE: Duration = Duration::from_secs(2);
/// The queue delay of a report ([`api::ReportDelivery::queue_delay`]) is measured above the
/// lowest per-report one-way delay offset of this long.
const QUEUE_DELAY_MIN_WINDOW: Duration = Duration::from_secs(30);
/// Loss-limited (decreasing) is evidence about the packets TWCC reported on. With no report
/// for this long (nothing sent: no media and no probes), that evidence is stale: the loss
/// controller forgets it and returns to delay-based, so probing (blocked while loss-limited) can
/// find capacity again; the probes' own feedback then builds new loss evidence.
const LOSS_EVIDENCE_STALE: Duration = Duration::from_secs(2);

/// Diagnostic: what one sent RTP packet was, for the estimator line's sent-bytes window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagSentKind {
    Video,
    Audio,
    /// Padding outside a probe cluster.
    Padding,
    /// Any packet sent in a probe cluster (media, resend or padding).
    Probe,
}

/// Diagnostic: the bytes sent over the last second, by kind.
#[derive(Debug, Default)]
struct DiagSent {
    sent: VecDeque<(Instant, DiagSentKind, u32)>,
    newest: Option<Instant>,
}

impl DiagSent {
    const WINDOW: Duration = Duration::from_secs(1);

    fn note(&mut self, kind: DiagSentKind, bytes: usize, now: Instant) {
        self.sent.push_back((now, kind, bytes as u32));
        self.newest = Some(now);
        while let Some((t, _, _)) = self.sent.front() {
            if now.saturating_duration_since(*t) > Self::WINDOW {
                self.sent.pop_front();
            } else {
                break;
            }
        }
    }

    /// (video, audio, padding, probe) bytes in the second before the newest send.
    fn bytes(&self) -> (u64, u64, u64, u64) {
        let mut b = (0, 0, 0, 0);
        let Some(newest) = self.newest else {
            return b;
        };
        for (t, k, n) in &self.sent {
            if newest.saturating_duration_since(*t) > Self::WINDOW {
                continue;
            }
            let n = u64::from(*n);
            match k {
                DiagSentKind::Video => b.0 += n,
                DiagSentKind::Audio => b.1 += n,
                DiagSentKind::Padding => b.2 += n,
                DiagSentKind::Probe => b.3 += n,
            }
        }
        b
    }
}

pub struct Bwe {
    bwe: SendSideBandwidthEstimator,
    desired_bitrate: Bitrate,
    minimum_bitrate: Bitrate,
    smoother: EstimateSmoother,
}

impl Bwe {
    pub fn new(initial: Bitrate) -> Self {
        let send_side_bwe = SendSideBandwidthEstimator::new(initial);
        Bwe {
            bwe: send_side_bwe,
            desired_bitrate: Bitrate::ZERO,
            minimum_bitrate: Bitrate::ZERO,
            smoother: EstimateSmoother::new(),
        }
    }

    pub fn handle_timeout(&mut self, now: Instant, do_probe: bool) -> Option<ProbeClusterConfig> {
        let result = self.bwe.handle_timeout(self.desired_bitrate, do_probe, now);
        if let Some(estimate) = self.bwe.last_estimate() {
            self.smoother.record(now, estimate);
        }
        result
    }

    pub fn start_probe(&mut self, config: ProbeClusterConfig, now: Instant) -> bool {
        self.bwe.start_probe(config, now)
    }

    pub fn end_probe(&mut self, now: Instant, cluster_id: TwccClusterId) {
        self.bwe.end_probe(now, cluster_id);
    }

    pub fn reset(&mut self, init_bitrate: Bitrate) {
        self.bwe.reset(init_bitrate);
    }

    /// Loss-limited evidence turns stale without feedback (`RtcConfig::
    /// set_bwe_stale_loss_recovery`; off by default).
    pub fn set_stale_loss_recovery(&mut self, enabled: bool) {
        self.bwe.stale_loss_recovery = enabled;
    }

    pub fn update<'t>(
        &mut self,
        records: impl Iterator<Item = &'t crate::rtp_::TwccSendRecord>,
        now: Instant,
    ) {
        self.bwe.update(records, now);
    }

    pub fn poll_estimate(&mut self, smoothing: bool) -> Option<Bitrate> {
        self.smoother.poll(smoothing)
    }

    pub fn poll_timeout(&self) -> (Option<Instant>, Reason) {
        self.bwe.poll_timeout()
    }

    pub fn last_estimate(&self) -> Option<Bitrate> {
        self.bwe.last_estimate()
    }

    /// The rate the remote received the acknowledged packets at over the last 500 ms of its
    /// receive time (observation only).
    pub fn acked_recent_bitrate(&self) -> Option<Bitrate> {
        self.bwe.acked_recent.bitrate()
    }

    /// Delivery over the packets the last TWCC report newly covered (observation only).
    pub fn report_delivery(&self) -> Option<api::ReportDelivery> {
        self.bwe.report_delivery
    }

    /// The unsmoothed estimate and its parts (observation only).
    pub fn raw_estimate(&self) -> api::RawEstimate {
        self.bwe.raw_estimate()
    }

    /// One packet sent with a transport-wide sequence number (observation only).
    pub fn on_twcc_sent(&mut self, size: DataSize, now: Instant) {
        self.bwe.sent_recent.push(now, size);
    }

    /// The rate of the packets sent with a transport-wide sequence number over the 500 ms
    /// before `now` (observation only).
    pub fn sent_recent_bitrate(&self, now: Instant) -> Option<Bitrate> {
        self.bwe.sent_recent.bitrate(now)
    }

    /// Diagnostic: one sent RTP packet's kind and payload size, for the estimator line.
    pub(crate) fn diag_note_sent(&mut self, kind: DiagSentKind, bytes: usize, now: Instant) {
        self.bwe.diag_sent.note(kind, bytes, now);
    }

    pub fn on_media_sent(&mut self, payload_size: DataSize, is_padding: bool, now: Instant) {
        if !is_padding {
            // Update ALR detector with media bytes sent
            self.bwe.on_media_sent(payload_size, now);
        }
    }

    pub fn on_twcc_packet_sent(&mut self, now: Instant) {
        self.bwe.rtt_backoff.on_packet_sent(now);
    }

    pub fn is_overusing(&self) -> bool {
        self.bwe.is_overusing()
    }

    pub fn set_bitrate(&mut self, minimum: Bitrate, desired: Bitrate) {
        self.minimum_bitrate = minimum.min(desired);
        self.desired_bitrate = desired;
    }

    pub fn minimum_bitrate(&self) -> Bitrate {
        self.minimum_bitrate
    }

    /// The probe span starts ([`api::Bwe::set_probe_padding`]).
    pub fn padded_span_start(&mut self, now: Instant) {
        self.bwe.padded = Some(PaddedSpan {
            start: now,
            end: None,
            bytes: 0,
            packets: 0,
            first_recv: None,
            last_recv: None,
            complete: false,
        });
    }

    /// The probe span ends.
    pub fn padded_span_end(&mut self, now: Instant) {
        if let Some(p) = &mut self.bwe.padded {
            p.end.get_or_insert(now);
        }
    }

    /// [`api::Bwe::padded_delivery`].
    pub fn padded_delivery(&self) -> Option<api::PaddedDelivery> {
        let p = self.bwe.padded.as_ref()?;
        let recv_span = match (p.first_recv, p.last_recv) {
            (Some(a), Some(b)) => b.saturating_duration_since(a),
            _ => Duration::ZERO,
        };
        Some(api::PaddedDelivery {
            bytes: p.bytes,
            packets: p.packets,
            recv_span,
            complete: p.complete,
        })
    }

    /// [`api::Bwe::set_estimate_floor`]: the estimators are raised to the floor at once, and
    /// the smoothed estimate restarts from it so the next estimate event carries it.
    pub fn set_estimate_floor(&mut self, floor: Option<Bitrate>, now: Instant) {
        self.bwe.estimate_floor = floor;
        if floor.is_some() {
            self.bwe.apply_floor(now);
            if let Some(e) = self.bwe.last_estimate() {
                self.smoother.restart(now, e);
            }
        }
    }
}

/// The packets sent during an application's probe span and what of them was reported received
/// ([`api::Bwe::padded_delivery`]).
#[derive(Debug, Clone, Copy)]
struct PaddedSpan {
    start: Instant,
    end: Option<Instant>,
    bytes: u64,
    packets: u64,
    first_recv: Option<Instant>,
    last_recv: Option<Instant>,
    complete: bool,
}

struct SendSideBandwidthEstimator {
    rtt_backoff: RttBasedBackoff,
    delay_controller: DelayController,
    loss_controller: LossController,
    acked_bitrate_estimator: RobustThroughputEstimator,
    /// The acknowledged rate over the last 500 ms, for the application only (nothing here
    /// reads it).
    acked_recent: AckedRecent,
    /// The sent rate over the last 500 ms with the same sizes, for the application only.
    sent_recent: SentRecent,
    /// Delivery over the packets the last TWCC report newly covered, for the application only.
    report_delivery: Option<api::ReportDelivery>,
    /// Each report's lowest one-way delay offset (µs) over the last [`QUEUE_DELAY_MIN_WINDOW`],
    /// increasing from the front (the front is the window's minimum), for
    /// [`api::ReportDelivery::queue_delay`].
    report_delay_mins: VecDeque<(Instant, i128)>,
    probe_control: ProbeControl,
    probe_estimator: ProbeEstimator,
    /// Diagnostic: the sent-bytes window by kind (the estimator line only).
    diag_sent: DiagSent,
    // First nonempty transport feedback; starts loss estimation and enables ALR probing.
    started_at: Option<Instant>,
    alr_detector: AlrDetector,
    link_capacity_estimator: LinkCapacityEstimator,
    last_updated_estimate: Option<Bitrate>,
    /// When a TWCC report last covered sent packets (`update`).
    last_feedback: Option<Instant>,
    /// Loss-limited evidence turns stale without feedback (off by default).
    stale_loss_recovery: bool,
    /// The application's estimate floor ([`api::Bwe::set_estimate_floor`]; `None` by default).
    estimate_floor: Option<Bitrate>,
    /// The application's last probe span ([`api::Bwe::padded_delivery`]).
    padded: Option<PaddedSpan>,
}

#[derive(Default)]
struct RttBasedBackoff {
    // For each acknowledged packet, send time plus time pending at the receiver.
    // The latest such instant gives the minimum propagation RTT in the report.
    propagation_origin: Option<Instant>,
    last_feedback: Option<Instant>,
    last_sent: Option<Instant>,
    last_decrease: Option<Instant>,
    target: Option<Bitrate>,
}

impl RttBasedBackoff {
    fn on_packet_sent(&mut self, now: Instant) {
        self.propagation_origin.get_or_insert(now);
        self.last_sent = Some(now);
    }

    fn on_feedback(&mut self, sorted_packets: &[AckedPacket], now: Instant) {
        let Some(last) = sorted_packets.last() else {
            return;
        };

        self.propagation_origin = sorted_packets
            .iter()
            .map(|packet| {
                let pending = last.remote_recv_time - packet.remote_recv_time;
                packet.local_send_time + pending
            })
            .max();
        self.last_feedback = Some(now);
    }

    fn update(
        &mut self,
        now: Instant,
        current_target: Option<Bitrate>,
        delay_limit: Option<Bitrate>,
    ) {
        // Feedback silence contributes only through the time of the last send.
        let corrected_rtt = self
            .last_feedback
            .max(self.last_sent)
            .zip(self.propagation_origin)
            .map(|(end, origin)| end.saturating_duration_since(origin));
        if corrected_rtt.unwrap_or_default() <= Duration::from_secs(3) {
            self.target = None;
            return;
        }

        let Some(mut target) = current_target else {
            return;
        };
        let floor = Bitrate::kbps(5);
        let interval_elapsed = self
            .last_decrease
            .is_none_or(|last| now - last >= Duration::from_secs(1));
        if target > floor && interval_elapsed {
            target = (target * 0.8).max(floor);
            self.last_decrease = Some(now);
        }
        self.target = Some(
            delay_limit
                .map_or(target, |limit| target.min(limit))
                .max(MIN_BITRATE),
        );
    }
}

const MIN_BITRATE: Bitrate = Bitrate::kbps(40);

impl SendSideBandwidthEstimator {
    pub fn new(initial_bitrate: Bitrate) -> Self {
        let mut alr_detector = AlrDetector::new();
        alr_detector.set_estimated_bitrate(initial_bitrate);

        let mut loss_controller = LossController::new();
        loss_controller.set_bandwidth_estimate(initial_bitrate);

        Self {
            rtt_backoff: RttBasedBackoff::default(),
            delay_controller: DelayController::new(initial_bitrate),
            loss_controller,
            acked_bitrate_estimator: RobustThroughputEstimator::default(),
            acked_recent: AckedRecent::default(),
            sent_recent: SentRecent::default(),
            report_delivery: None,
            report_delay_mins: VecDeque::new(),
            probe_control: ProbeControl::new(),
            probe_estimator: ProbeEstimator::new(),
            diag_sent: DiagSent::default(),
            started_at: None,
            alr_detector,
            link_capacity_estimator: LinkCapacityEstimator::new(),
            last_updated_estimate: None,
            last_feedback: None,
            stale_loss_recovery: false,
            estimate_floor: None,
            padded: None,
        }
    }

    /// Whether the delay-based detector currently signals overuse.
    ///
    /// This is useful for gating behaviors (like padding/probing) that would otherwise
    /// re-excite the system while we're already congested.
    pub fn is_overusing(&self) -> bool {
        self.delay_controller.is_overusing()
    }

    /// The estimate as it stands now, unsmoothed, and its parts ([`api::RawEstimate`]).
    pub fn raw_estimate(&self) -> api::RawEstimate {
        let loss = self.loss_controller.loss_based_result();
        api::RawEstimate {
            estimate: self.last_estimate(),
            delay_based: self.delay_controller.last_estimate(),
            loss_based: loss.bandwidth_estimate,
            loss_limited: !matches!(loss.state, LossControllerState::DelayBased),
            rtt_backoff: self.rtt_backoff.target.is_some(),
        }
    }

    /// Update ALR detector with actual bytes sent.
    ///
    /// Should be called for media packets (not padding/probes).
    /// This is typically called from the session's packet sending logic.
    pub fn on_media_sent(&mut self, bytes: DataSize, now: Instant) {
        self.alr_detector.on_bytes_sent(bytes, now);
    }

    /// Record a packet from a TWCC report.
    pub fn update<'t>(&mut self, records: impl Iterator<Item = &'t TwccSendRecord>, now: Instant) {
        self.update_estimators(records, now);
        if self.estimate_floor.is_some() {
            self.apply_floor(now);
            self.propagate_estimate();
        }
    }

    /// Raises the delay-based estimate, the loss-based estimate and the loss controller's
    /// increase window to the application's floor.
    fn apply_floor(&mut self, now: Instant) {
        let Some(floor) = self.estimate_floor else {
            return;
        };
        self.delay_controller.raise_to(floor, now);
        self.loss_controller.raise_to(floor);
    }

    fn update_estimators<'t>(
        &mut self,
        records: impl Iterator<Item = &'t TwccSendRecord>,
        now: Instant,
    ) {
        let send_records: Vec<_> = records.collect();
        if send_records.is_empty() {
            return;
        }
        self.last_feedback = Some(now);
        let current_target = self.last_estimate();
        let _ = self.started_at.get_or_insert(now);

        // Feed records to probe estimator for analysis and process any new probe results
        let mut latest_probe_result = None;
        for (config, bitrate) in self.probe_estimator.update(send_records.iter().copied()) {
            // A cluster whose target the desired-bitrate cap brought below the estimate cannot
            // show that the link carries that estimate: a result below it is no evidence of a
            // lower capacity and is not applied. Delay- and loss-based decreases still lower
            // the estimate as before.
            if config.capped_below().is_some_and(|e| bitrate < e) {
                continue;
            }
            latest_probe_result = Some(bitrate);

            // Update link capacity estimator for every successful ALR probe, not just the latest.
            // The estimator internally takes the max of all probe results, building up knowledge
            // of proven link capacity. This differs from the delay controller, which only receives
            // the latest probe result (matching WebRTC's FetchAndResetLastEstimatedBitrate behavior).
            if config.is_alr_probe() {
                self.link_capacity_estimator.update_from_probe(bitrate, now);
            }
        }

        let mut acked_packets = vec![];

        let mut count = 0;
        let mut lost = 0;
        let (mut acked_bytes, mut sent_bytes) = (0_u64, 0_u64);
        let mut acked_count = 0_u64;
        let (mut first_acked, mut first_sent) = (0_u64, 0_u64);
        if let Some(p) = &mut self.padded {
            for record in send_records.iter() {
                let sent = record.local_send_time();
                if sent < p.start {
                    continue;
                }
                if p.end.is_some_and(|e| sent >= e) {
                    p.complete = true;
                    continue;
                }
                if let Some(recv) = record.remote_recv_time() {
                    p.bytes += record.size() as u64;
                    p.packets += 1;
                    p.first_recv = Some(p.first_recv.map_or(recv, |f| f.min(recv)));
                    p.last_recv = Some(p.last_recv.map_or(recv, |l| l.max(recv)));
                }
            }
        }
        for record in send_records.iter() {
            let received = record.remote_recv_time().is_some();
            // A late packet was counted sent (and lost) by the report that had it lost: now it
            // is only counted received, so each packet is counted sent once.
            let counted = received && record.late();
            if !counted {
                sent_bytes += record.size() as u64;
            }
            if received {
                acked_bytes += record.size() as u64;
                acked_count += 1;
            }
            if record.first_send() {
                first_sent += u64::from(!counted);
                // A packet resent in-band was NACKed: its first transmission is taken as lost,
                // as a report can't tell which copy arrived.
                first_acked += u64::from(received && !record.resent_inband());
            }
        }
        if !send_records.is_empty() {
            let reports = self.report_delivery.map_or(0, |d| d.reports) + 1;
            let queue_delay = self.report_queue_delay(&send_records, now);
            self.report_delivery = Some(api::ReportDelivery {
                reports,
                acked_bytes,
                sent_bytes,
                acked_packets: acked_count,
                sent_packets: send_records
                    .iter()
                    .filter(|r| !(r.late() && r.remote_recv_time().is_some()))
                    .count() as u64,
                first_acked_packets: first_acked,
                first_sent_packets: first_sent,
                queue_delay,
            });
        }
        for record in send_records.iter() {
            count += 1;
            let Ok(acked_packet) = (*record).try_into() else {
                lost += 1;
                continue;
            };
            acked_packets.push(acked_packet);
        }
        acked_packets.sort_by(AckedPacket::order_by_receive_time);

        self.rtt_backoff.on_feedback(&acked_packets, now);
        self.acked_bitrate_estimator.update(&acked_packets);
        for acked_packet in acked_packets.iter() {
            self.acked_recent
                .push(acked_packet.remote_recv_time, acked_packet.size);
        }
        let acked_bitrate = self.acked_bitrate_estimator.current_estimate();

        // Use the latest probe result from this update, if any
        let probe_result = latest_probe_result;

        let is_probe_result = probe_result.is_some();

        // Update delay controller with the latest probe result
        let maybe_estimate =
            self.delay_controller
                .update(&acked_packets, acked_bitrate, probe_result, now);

        let Some(delay_estimate) = maybe_estimate else {
            return;
        };

        // Apply the new delay limit (or probe target) before the RTT decrease.
        let current_target = if is_probe_result {
            Some(delay_estimate)
        } else {
            current_target.map(|rate| rate.min(delay_estimate))
        };
        self.rtt_backoff
            .update(now, current_target, Some(delay_estimate));

        let loss = if count == 0 {
            0.0
        } else {
            lost as f64 / count as f64
        };
        log_loss!(loss);

        // During startup with no loss, use delay-based estimate directly
        if in_startup_phase(self.started_at, now) && loss <= 0.001 {
            self.loss_controller.set_bandwidth_estimate(delay_estimate);
            self.diag_log("update_startup", acked_bitrate, probe_result, loss);
            return;
        }

        // When probe succeeds, set bandwidth directly
        if is_probe_result {
            self.loss_controller.set_bandwidth_estimate(delay_estimate);
        }

        if let Some(acked_bitrate) = acked_bitrate {
            self.loss_controller.set_acknowledged_bitrate(acked_bitrate);
        }

        // This corresponds to UpdateLossBasedEstimator + UpdateEstimate
        self.loss_controller
            .update_bandwidth_estimate(&send_records, delay_estimate);

        // Feed the (possibly combined) estimate into subcomponents wanting it.
        self.propagate_estimate();
        self.diag_log("update", acked_bitrate, probe_result, loss);
    }

    pub fn poll_timeout(&self) -> (Option<Instant>, Reason) {
        let delay_timeout = Some(self.delay_controller.poll_timeout());
        let probe_timeout = Some(self.probe_control.poll_timeout());
        let probe_estimator_timeout = Some(self.probe_estimator.poll_timeout());
        (delay_timeout, Reason::BweDelayControl)
            .soonest((probe_timeout, Reason::BweProbeControl))
            .soonest((probe_estimator_timeout, Reason::BweProbeEstimator))
    }

    /// Handle periodic timeout for BWE components.
    pub fn handle_timeout(
        &mut self,
        desired_bitrate: Bitrate,
        do_probe: bool,
        now: Instant,
    ) -> Option<ProbeClusterConfig> {
        let current_target = self.last_estimate();
        self.delay_controller
            .handle_timeout(self.acked_bitrate_estimator.current_estimate(), now);

        self.rtt_backoff
            .update(now, current_target, self.delay_controller.last_estimate());
        if self.last_estimate() != current_target {
            self.diag_log("timeout", self.acked_bitrate_estimator.current_estimate(), None, 0.0);
        }

        // Update probe control with desired bitrate.
        self.probe_control.set_desired_bitrate(desired_bitrate);

        // Empty media queues are application-limited too. Advance the budget
        // without charging probe/padding bytes, including before the first media.
        if do_probe {
            self.alr_detector.handle_timeout(now);
        }

        // Get ALR state and forward to both probe control and loss controller
        let alr_start_time = self.alr_detector.alr_start_time();
        // ALR probing requires feedback for at least one sent packet.
        if let Some(t) = alr_start_time.filter(|_| self.started_at.is_some()) {
            self.probe_control.set_alr_start_time(t);
        } else {
            self.probe_control.set_alr_stop_time(now);
        }

        self.loss_controller.set_alr_start_time(alr_start_time);

        // Get link capacity estimate and forward to loss controller.
        let link_capacity = self.link_capacity_estimator.capacity_estimate(now);
        self.loss_controller
            .set_link_capacity_estimate(link_capacity);

        // Clean up expired probe cluster state
        self.probe_estimator.handle_timeout(now);

        // Loss-limited with nothing reported for a while: the loss evidence is stale.
        if self.stale_loss_recovery
            && self.loss_evidence_stale(now)
            && self.loss_controller.loss_based_result().state == LossControllerState::Decreasing
        {
            self.loss_controller.forget_loss_state();
        }

        // Feed the current estimate into subcontrollers, if it changed.
        self.propagate_estimate();

        // If we can't probe, clear any pending/active probes
        if !do_probe {
            self.probe_estimator.clear_probes();
        }

        self.probe_control.enable(do_probe);

        // Timeout-driven probe logic (WebRTC `Process()` equivalent).
        self.probe_control.handle_timeout(now)
    }

    fn propagate_estimate(&mut self) {
        // Do we have a value?
        let Some(estimate) = self.last_estimate() else {
            return;
        };
        // Did it change?
        if self.last_updated_estimate == Some(estimate) {
            return;
        }

        let cause = self.bandwidth_limited_cause();

        self.probe_control.set_estimated_bitrate(estimate, cause);
        self.alr_detector.set_estimated_bitrate(estimate);

        // Don't update until this changes.
        self.last_updated_estimate = Some(estimate);
    }

    fn bandwidth_limited_cause(&self) -> BandwidthLimitedCause {
        if self.delay_controller.is_overusing() {
            return BandwidthLimitedCause::DelayBasedLimitedDelayIncreased;
        }

        match self.loss_controller.loss_based_result().state {
            LossControllerState::DelayBased => BandwidthLimitedCause::DelayBasedLimited,
            LossControllerState::Increasing => BandwidthLimitedCause::LossLimitedBweIncreasing,
            LossControllerState::Decreasing => BandwidthLimitedCause::LossLimitedBwe,
        }
    }

    /// No TWCC report has covered sent packets for [`LOSS_EVIDENCE_STALE`].
    fn loss_evidence_stale(&self, now: Instant) -> bool {
        self.last_feedback
            .is_some_and(|t| now.saturating_duration_since(t) >= LOSS_EVIDENCE_STALE)
    }

    /// The queue delay one report shows ([`api::ReportDelivery::queue_delay`]): its lowest
    /// one-way delay offset (remote receive time minus send time; the two clocks differ by a
    /// constant) above the lowest per-report offset of the last [`QUEUE_DELAY_MIN_WINDOW`].
    fn report_queue_delay(
        &mut self,
        records: &[&TwccSendRecord],
        now: Instant,
    ) -> Option<Duration> {
        let offset = records
            .iter()
            .filter_map(|r| {
                let recv = r.remote_recv_time()?;
                let send = r.local_send_time();
                Some(match recv.checked_duration_since(send) {
                    Some(d) => d.as_micros() as i128,
                    None => -(send.duration_since(recv).as_micros() as i128),
                })
            })
            .min()?;
        let mins = &mut self.report_delay_mins;
        while mins.back().is_some_and(|b| b.1 >= offset) {
            mins.pop_back();
        }
        mins.push_back((now, offset));
        while mins
            .front()
            .is_some_and(|f| now.saturating_duration_since(f.0) > QUEUE_DELAY_MIN_WINDOW)
        {
            mins.pop_front();
        }
        let min = mins.front().map_or(offset, |f| f.1);
        Some(Duration::from_micros((offset - min).max(0) as u64))
    }

    /// Get the latest estimate.
    /// Diagnostic: the estimator's inputs and parts after an update.
    fn diag_log(&self, site: &'static str, acked: Option<Bitrate>, probe: Option<Bitrate>, loss: f64) {
        let l = self.loss_controller.loss_based_result();
        let (upper, capacity, alr, avg_loss) = self.loss_controller.diag_bounds();
        let (sent_video, sent_audio, sent_padding, sent_probe) = self.diag_sent.bytes();
        debug!(
            target: "str0m::bwe::diag",
            site,
            upper_bound = upper,
            link_capacity = ?capacity,
            alr,
            avg_loss,
            acked = ?acked.map(|b| b.as_u64()),
            probe = ?probe.map(|b| b.as_u64()),
            delay = ?self.delay_controller.last_estimate().map(|b| b.as_u64()),
            overusing = self.delay_controller.is_overusing(),
            loss_state = ?l.state,
            last_cause = ?self.probe_control.diag_last_cause(),
            loss_bw = ?l.bandwidth_estimate.map(|b| b.as_u64()),
            rtt_target = ?self.rtt_backoff.target.map(|b| b.as_u64()),
            floor = ?self.estimate_floor.map(|b| b.as_u64()),
            estimate = ?self.last_estimate().map(|b| b.as_u64()),
            loss,
            sent_video_1s = sent_video,
            sent_audio_1s = sent_audio,
            sent_padding_1s = sent_padding,
            sent_probe_1s = sent_probe,
            "bwe_diag"
        );
    }

    pub fn last_estimate(&self) -> Option<Bitrate> {
        if let Some(target) = self.rtt_backoff.target {
            return Some(target);
        }

        let floor = self.estimate_floor;
        let delay_estimate = self.delay_controller.last_estimate();

        let loss_result = self.loss_controller.loss_based_result();
        let floored = |e: Option<Bitrate>| match (e, floor) {
            (Some(e), Some(f)) => Some(e.max(f)),
            (e, _) => e,
        };

        // Only apply loss-based limiting when actively in a loss-limiting state
        floored(match loss_result.state {
            LossControllerState::DelayBased => {
                // Loss controller defers to delay-based estimate
                delay_estimate
            }
            LossControllerState::Decreasing | LossControllerState::Increasing => {
                // Loss controller is actively limiting or recovering
                match (delay_estimate, loss_result.bandwidth_estimate) {
                    (Some(de), Some(le)) => Some(de.min(le)),
                    (None, le @ Some(_)) => le,
                    (de @ Some(_), None) => de,
                    (None, None) => None,
                }
            }
        })
    }

    /// Start analyzing a probe cluster.
    ///
    /// This should be called when the pacer starts sending a probe cluster,
    /// to tell the estimator which cluster to watch for in TWCC feedback.
    /// Returns `true` if the probe was started, `false` if rejected.
    pub fn start_probe(&mut self, config: ProbeClusterConfig, now: Instant) -> bool {
        self.probe_estimator.probe_start(config, now)
    }

    /// End a probe cluster and mark it for cleanup.
    ///
    /// This should be called when the pacer finishes sending a probe cluster.
    /// The estimator will continue collecting feedback for a cluster history period
    /// to allow late-arriving TWCC reports to refine the estimate.
    pub fn end_probe(&mut self, now: Instant, cluster_id: TwccClusterId) {
        self.probe_estimator.end_probe(now, cluster_id);
    }

    pub fn reset(&mut self, init_bitrate: Bitrate) {
        let stale_loss_recovery = self.stale_loss_recovery;
        *self = Self::new(init_bitrate);
        self.stale_loss_recovery = stale_loss_recovery;
    }
}

/// A RTP packet that has been sent and acknowledged by the receiver in a TWCC report.
#[derive(Debug, Copy, Clone)]
pub struct AckedPacket {
    /// The TWCC sequence number
    seq_no: TwccSeq,
    /// The size of the packets in bytes.
    size: DataSize,
    /// When we sent the packet
    local_send_time: Instant,
    /// When the packet was received at the remote, note this Instant is only usable with other
    /// instants of the same type i.e. those that represent a TWCC reported receive time for this
    /// session.
    remote_recv_time: Instant,
    /// The local time when received confirmation that the other side received the seq i.e. when we
    /// received the TWCC report for this packet.
    local_recv_time: Instant,
}

impl AckedPacket {
    fn rtt(&self) -> Duration {
        self.local_recv_time - self.local_send_time
    }

    fn order_by_receive_time(lhs: &Self, rhs: &Self) -> Ordering {
        if lhs.remote_recv_time != rhs.remote_recv_time {
            lhs.remote_recv_time.cmp(&rhs.remote_recv_time)
        } else if lhs.local_send_time != rhs.local_send_time {
            lhs.local_send_time.cmp(&rhs.local_send_time)
        } else {
            lhs.seq_no.cmp(&rhs.seq_no)
        }
    }
}

// NB: Extracted for lifetime reasons
fn in_startup_phase(started_at: Option<Instant>, now: Instant) -> bool {
    started_at
        .map(|s| now.duration_since(s) <= STARTUP_PHASE)
        .unwrap_or(false)
}

impl TryFrom<&TwccSendRecord> for AckedPacket {
    type Error = ();

    fn try_from(value: &TwccSendRecord) -> Result<Self, Self::Error> {
        let Some(remote_recv_time) = value.remote_recv_time() else {
            return Err(());
        };
        let Some(local_recv_time) = value.local_recv_time() else {
            return Err(());
        };

        Ok(Self {
            seq_no: value.seq(),
            size: value.size().into(),
            local_send_time: value.local_send_time(),
            remote_recv_time,
            local_recv_time,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BandwidthUsage {
    Overuse,
    Normal,
    Underuse,
}

impl fmt::Display for BandwidthUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BandwidthUsage::Overuse => write!(f, "overuse"),
            BandwidthUsage::Normal => write!(f, "normal"),
            BandwidthUsage::Underuse => write!(f, "underuse"),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::rtp_::TwccPacketId;

    #[test]
    fn rtt_backoff_tracks_sends_during_feedback_silence_and_recovers() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut bwe = Bwe::new(Bitrate::kbps(100));
        bwe.on_twcc_packet_sent(start);
        bwe.on_twcc_packet_sent(at(3000));
        bwe.handle_timeout(at(3500), false);
        assert_eq!(bwe.last_estimate(), Some(Bitrate::kbps(100)));

        bwe.on_twcc_packet_sent(at(3501));
        bwe.handle_timeout(at(3501), false);
        assert_eq!(bwe.last_estimate(), Some(Bitrate::kbps(80)));
        let lost = TwccSendRecord::test_new(TwccPacketId::new(1u64), start, 240, at(4500), None);
        bwe.update([&lost].into_iter(), at(4500));
        bwe.handle_timeout(at(4500), false);
        assert_eq!(bwe.last_estimate(), Some(Bitrate::kbps(80)));
        bwe.handle_timeout(at(4501), false);
        assert_eq!(bwe.last_estimate(), Some(Bitrate::kbps(64)));

        bwe.on_twcc_packet_sent(at(4502));
        let ack = TwccSendRecord::test_new(
            TwccPacketId::new(2u64),
            at(4502),
            240,
            at(4550),
            Some(at(4510)),
        );
        bwe.update([&ack].into_iter(), at(4550));
        assert!(bwe.last_estimate().unwrap() > Bitrate::kbps(64));
    }

    #[test]
    fn rtt_backoff_subtracts_receiver_wait_and_applies_target_limits() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut bwe = Bwe::new(Bitrate::kbps(100));
        let ack = |id, sent, received| {
            TwccSendRecord::test_new(
                TwccPacketId::new(id),
                at(sent),
                240,
                at(5000),
                Some(at(received)),
            )
        };
        // The reordered packet waits 2 s at the receiver. Its corrected RTT is 2.9 s.
        let early = ack(2u64, 100, 1000);
        let late = ack(1u64, 0, 3000);
        bwe.update([&late, &early].into_iter(), at(5000));
        assert!(bwe.bwe.rtt_backoff.target.is_none());

        let backoff = &mut bwe.bwe.rtt_backoff;
        backoff.on_packet_sent(at(5101));
        backoff.update(at(5101), Some(Bitrate::kbps(100)), Some(Bitrate::kbps(70)));
        assert_eq!(backoff.target, Some(Bitrate::kbps(70)));
        backoff.update(at(5102), backoff.target, Some(Bitrate::kbps(6)));
        assert_eq!(backoff.target, Some(MIN_BITRATE));
        backoff.update(at(6101), backoff.target, None);
        assert_eq!(backoff.target, Some(MIN_BITRATE));
    }

    #[test]
    fn alr_probing_waits_for_nonempty_transport_feedback() {
        let start = Instant::now();
        let desired = Bitrate::mbps(3);
        let mut bwe = SendSideBandwidthEstimator::new(Bitrate::kbps(300));

        // Initial discovery must work before feedback or media exists.
        assert!(bwe.handle_timeout(desired, true, start).is_some());
        assert!(bwe.handle_timeout(desired, true, start).is_some());
        for second in 1..=7 {
            let now = start + Duration::from_secs(second);
            bwe.update(std::iter::empty(), now);
            assert!(
                bwe.handle_timeout(desired, true, now).is_none(),
                "empty feedback must not authorize periodic ALR probes"
            );
        }
        assert!(bwe.alr_detector.alr_start_time().is_some());
        assert!(bwe.started_at.is_none());

        // Feedback for an actual sent packet authorizes ALR discovery.
        let now = start + Duration::from_secs(8);
        let record = TwccSendRecord::test_new(
            TwccPacketId::new(1u64),
            now - Duration::from_millis(20),
            240,
            now,
            Some(now - Duration::from_millis(10)),
        );
        bwe.update(std::iter::once(&record), now);
        let probe = bwe.handle_timeout(desired, true, now).unwrap();
        assert!(probe.is_alr_probe());

        // A reset starts discovery afresh, including the feedback requirement.
        bwe.reset(Bitrate::kbps(300));
        assert!(bwe.handle_timeout(desired, true, now).is_some());
        assert!(bwe.handle_timeout(desired, true, now).is_some());
        for second in 1..=7 {
            assert!(
                bwe.handle_timeout(desired, true, now + Duration::from_secs(second))
                    .is_none()
            );
        }
    }

    #[test]
    fn bitrate_targets_survive_estimator_reset() {
        let mut bwe = Bwe::new(Bitrate::kbps(300));
        bwe.set_bitrate(Bitrate::kbps(800), Bitrate::mbps(3));
        bwe.reset(Bitrate::kbps(200));
        assert_eq!(bwe.minimum_bitrate(), Bitrate::kbps(800));
        assert_eq!(bwe.desired_bitrate, Bitrate::mbps(3));
        assert_eq!(bwe.last_estimate(), Some(Bitrate::kbps(200)));
    }

    #[test]
    fn minimum_is_clamped_to_desired_and_can_be_cleared() {
        let mut bwe = Bwe::new(Bitrate::kbps(300));
        bwe.set_bitrate(Bitrate::mbps(2), Bitrate::mbps(1));
        assert_eq!(bwe.minimum_bitrate(), Bitrate::mbps(1));
        assert_eq!(bwe.desired_bitrate, Bitrate::mbps(1));
        bwe.set_bitrate(Bitrate::ZERO, Bitrate::mbps(1));
        assert_eq!(bwe.minimum_bitrate(), Bitrate::ZERO);
        assert_eq!(bwe.desired_bitrate, Bitrate::mbps(1));
    }
}

#[cfg(test)]
mod report_delivery_test {
    use super::*;
    use crate::rtp_::{Twcc, TwccPacketId, TwccRecvRegister, TwccSendRegister};

    #[test]
    fn report_delivery_counts_a_late_packet_sent_once() {
        let now = Instant::now();
        let mut send = TwccSendRegister::new(100);
        for i in 0..5_u64 {
            send.register_seq(TwccPacketId::new(i), now, 100);
        }
        let mut recv = TwccRecvRegister::new(100);
        let mut bwe = SendSideBandwidthEstimator::new(Bitrate::kbps(1000));
        let (mut acked, mut sent) = (0, 0);
        let ms = Duration::from_millis;
        for (seq, at) in [(1_u64, 10), (3, 20), (2, 25), (4, 30)] {
            recv.update_seq(seq.into(), now + ms(at));
            let twcc = recv.build_report(1000).unwrap();
            if let Some(records) = send.apply_report(twcc, now + ms(at + 20)) {
                bwe.update(records, now + ms(at + 20));
                let d = bwe.report_delivery.unwrap();
                acked += d.first_acked_packets;
                sent += d.first_sent_packets;
            }
        }
        // 1..=4 each counted sent once and received once; 2 was reported lost, then received
        assert_eq!((acked, sent), (4, 4));
    }

    #[test]
    fn report_delivery_counts_a_packet_resent_in_band_lost() {
        let now = Instant::now();
        let mut send = TwccSendRegister::new(100);
        for i in 0..5_u64 {
            send.register_seq(TwccPacketId::new(i), now, 100);
        }
        // 2 was NACKed and resent in-band (same transport-wide sequence number)
        send.mark_resent_inband(2);
        let mut recv = TwccRecvRegister::new(100);
        let mut bwe = SendSideBandwidthEstimator::new(Bitrate::kbps(1000));
        let (mut acked, mut sent) = (0, 0);
        let ms = Duration::from_millis;
        for (seq, at) in [(1_u64, 10), (3, 20), (2, 25), (4, 30)] {
            recv.update_seq(seq.into(), now + ms(at));
            let twcc = recv.build_report(1000).unwrap();
            if let Some(records) = send.apply_report(twcc, now + ms(at + 20)) {
                bwe.update(records, now + ms(at + 20));
                let d = bwe.report_delivery.unwrap();
                acked += d.first_acked_packets;
                sent += d.first_sent_packets;
            }
        }
        assert_eq!((acked, sent), (3, 4));
    }

    #[test]
    fn report_delivery_counts_the_packets_a_report_covers() {
        // base seq 1, four statuses: 1 and 2 received, 3 not received, 4 received
        let buf = [
            0, 0, 0, 1, // sender ssrc
            0, 0, 0, 2, // media ssrc
            0, 1, // base seq
            0, 4, // status count
            0, 0, 0, // reference time
            0, // feedback count
            0x20, 0x00, // run of 0 small delta
            0x20, 0x01, // run of 1 small delta
            0x00, 0x00, // run of 0 not received
            0x20, 0x00, // run of 0 small delta
            0xe1, 0x00, // 2-bit vector: large, not received, small, 4 x not received
            0x04, // small delta 1ms
            0x01, 0x90, // large delta 100ms
            0x08, // small delta 2ms
        ];
        let now = Instant::now();
        let mut reg = TwccSendRegister::new(25);
        for i in 0..6_u64 {
            reg.register_seq(TwccPacketId::new(i), now, 100 * (i as usize + 1));
            if i == 2 {
                // seq 2 is a resend (or padding)
                reg.mark_last_not_first_send();
            }
        }
        let mut bwe = SendSideBandwidthEstimator::new(Bitrate::kbps(1000));
        assert_eq!(bwe.report_delivery, None);
        let twcc = Twcc::try_from(&buf[..]).unwrap();
        let records = reg.apply_report(twcc, now).expect("a report");
        bwe.update(records, now);
        // the report covers seqs 1..=4 (200, 300, 400 and 500 bytes); 3 was not received
        assert_eq!(
            bwe.report_delivery,
            Some(api::ReportDelivery {
                reports: 1,
                acked_bytes: 200 + 300 + 500,
                sent_bytes: 200 + 300 + 400 + 500,
                acked_packets: 3,
                sent_packets: 4,
                // first sends: 1, 3 and 4; 3 was not received
                first_acked_packets: 2,
                first_sent_packets: 3,
                // the first report: its lowest one-way delay is the window's minimum
                queue_delay: Some(Duration::ZERO),
            })
        );
    }
}

#[cfg(test)]
mod raw_estimate_test {
    use super::*;
    use crate::rtp_::{TwccPacketId, TwccSendRecord};

    #[test]
    fn raw_estimate_is_the_unsmoothed_estimate_and_its_parts() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut bwe = SendSideBandwidthEstimator::new(Bitrate::kbps(1000));
        let raw = bwe.raw_estimate();
        assert_eq!(raw.estimate, bwe.last_estimate());
        assert!(!raw.loss_limited);
        assert!(!raw.rtt_backoff);
        // reports move it with the estimate itself, with no smoothing between
        for i in 0..50_u64 {
            let r = TwccSendRecord::test_new(
                TwccPacketId::new(i),
                ms(i * 10),
                1000,
                ms(i * 10 + 40),
                Some(ms(i * 10 + 20)),
            );
            bwe.update([&r].into_iter(), ms(i * 10 + 40));
            let raw = bwe.raw_estimate();
            assert_eq!(raw.estimate, bwe.last_estimate());
            assert_eq!(raw.delay_based, bwe.delay_controller.last_estimate());
            assert_eq!(
                raw.loss_based,
                bwe.loss_controller.loss_based_result().bandwidth_estimate
            );
        }
    }
}

#[cfg(test)]
mod report_queue_delay_test {
    use super::*;
    use crate::rtp_::TwccPacketId;

    #[test]
    fn report_queue_delay_is_the_lowest_offset_above_the_30_s_minimum() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let rec = |id: u64, sent: u64, recv: Option<u64>, at: u64| {
            TwccSendRecord::test_new(TwccPacketId::new(id), ms(sent), 1000, ms(at), recv.map(ms))
        };
        let mut bwe = SendSideBandwidthEstimator::new(Bitrate::kbps(1000));
        // One-way delays 20 and 30 ms: the lowest, 20 ms, is the window's minimum.
        let (a, b) = (rec(1, 0, Some(20), 40), rec(2, 5, Some(35), 40));
        bwe.update([&a, &b].into_iter(), ms(40));
        assert_eq!(
            bwe.report_delivery.unwrap().queue_delay,
            Some(Duration::ZERO)
        );
        // Lowest 70 ms (a lost packet does not count): 50 ms of queue.
        let (c, d) = (rec(3, 100, Some(170), 200), rec(4, 105, None, 200));
        bwe.update([&c, &d].into_iter(), ms(200));
        assert_eq!(
            bwe.report_delivery.unwrap().queue_delay,
            Some(Duration::from_millis(50))
        );
        // Only lost packets: no reading.
        let e = rec(5, 300, None, 400);
        bwe.update([&e].into_iter(), ms(400));
        assert_eq!(bwe.report_delivery.unwrap().queue_delay, None);
        // 31 s later the earlier minimum has left the window.
        let f = rec(6, 31_000, Some(31_070), 31_100);
        bwe.update([&f].into_iter(), ms(31_100));
        assert_eq!(
            bwe.report_delivery.unwrap().queue_delay,
            Some(Duration::ZERO)
        );
    }
}

#[cfg(test)]
mod idle_loss_limited_test {
    use super::*;
    use crate::rtp_::{TwccPacketId, TwccSendRecord};

    #[test]
    fn loss_limited_with_nothing_sent_probes_again() {
        let start = Instant::now();
        let mut bwe = SendSideBandwidthEstimator::new(Bitrate::kbps(1000));
        bwe.stale_loss_recovery = true;
        let mut seq = 0_u64;
        let mut now = start;
        // 10 s of 40 packets of 1200 bytes every 100 ms (~3.8 Mbit/s), half of them lost
        for _ in 0..100 {
            let mut records = Vec::new();
            for i in 0..40 {
                let sent = now + Duration::from_micros(2_500 * i);
                let recv = (i % 2 == 0).then(|| sent + Duration::from_millis(30));
                records.push(TwccSendRecord::test_new(
                    TwccPacketId::new(seq),
                    sent,
                    1200,
                    now + Duration::from_millis(100),
                    recv,
                ));
                seq += 1;
            }
            now += Duration::from_millis(100);
            bwe.update(records.iter(), now);
            let _ = bwe.handle_timeout(Bitrate::mbps(2), true, now);
        }
        assert_eq!(
            bwe.loss_controller.loss_based_result().state,
            LossControllerState::Decreasing
        );
        assert_eq!(
            bwe.bandwidth_limited_cause(),
            BandwidthLimitedCause::LossLimitedBwe
        );
        // Nothing sent from here: no reports. The loss evidence turns stale and a probe follows.
        let quiet = now;
        let mut probe_at = None;
        while now < quiet + Duration::from_secs(10) {
            now += Duration::from_millis(10);
            if bwe.handle_timeout(Bitrate::mbps(2), true, now).is_some() {
                probe_at = Some(now - quiet);
                break;
            }
        }
        let at = probe_at.expect("a probe after the loss evidence turned stale");
        assert!(
            at >= LOSS_EVIDENCE_STALE,
            "probed at {at:?}, before the evidence was stale"
        );
        assert_eq!(
            bwe.loss_controller.loss_based_result().state,
            LossControllerState::DelayBased
        );
        assert_eq!(
            bwe.bandwidth_limited_cause(),
            BandwidthLimitedCause::DelayBasedLimited
        );
    }
}
