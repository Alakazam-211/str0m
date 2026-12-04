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
use std::fmt;
use std::time::{Duration, Instant};

use crate::Reason;
use crate::rtp_::{Bitrate, DataSize, TwccClusterId, TwccSendRecord, TwccSeq};
use crate::util::Soonest;

mod acked_bitrate_estimator;
mod acked_recent;
mod alr_detector;
pub(crate) mod api;
mod delay;
mod link_capacity_estimator;
mod loss_controller;
mod macros;
mod probe;
mod smoother;
mod time;

use acked_bitrate_estimator::AckedBitrateEstimator;
use acked_recent::{AckedRecent, SentRecent};
use alr_detector::AlrDetector;
use delay::DelayController;
use link_capacity_estimator::LinkCapacityEstimator;
use loss_controller::{LossController, LossControllerState};
use macros::log_loss;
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

const INITIAL_BITRATE_WINDOW: Duration = Duration::from_millis(500);
const BITRATE_WINDOW: Duration = Duration::from_millis(150);
const STARTUP_PHASE: Duration = Duration::from_secs(2);

pub struct Bwe {
    bwe: SendSideBandwidthEstimator,
    desired_bitrate: Bitrate,
    smoother: EstimateSmoother,
}

impl Bwe {
    pub fn new(initial: Bitrate) -> Self {
        let send_side_bwe = SendSideBandwidthEstimator::new(initial);
        Bwe {
            bwe: send_side_bwe,
            desired_bitrate: Bitrate::ZERO,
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

    pub fn update<'t>(
        &mut self,
        records: impl Iterator<Item = &'t crate::rtp_::TwccSendRecord>,
        now: Instant,
    ) {
        self.bwe.update(records, now);
    }

    pub fn poll_estimate(&mut self) -> Option<Bitrate> {
        self.smoother.poll()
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

    /// One packet sent with a transport-wide sequence number (observation only).
    pub fn on_twcc_sent(&mut self, size: DataSize, now: Instant) {
        self.bwe.sent_recent.push(now, size);
    }

    /// The rate of the packets sent with a transport-wide sequence number over the 500 ms
    /// before `now` (observation only).
    pub fn sent_recent_bitrate(&self, now: Instant) -> Option<Bitrate> {
        self.bwe.sent_recent.bitrate(now)
    }

    pub fn on_media_sent(&mut self, payload_size: DataSize, is_padding: bool, now: Instant) {
        if !is_padding {
            // Update ALR detector with media bytes sent
            self.bwe.on_media_sent(payload_size, now);
        }
    }

    pub fn is_overusing(&self) -> bool {
        self.bwe.is_overusing()
    }

    pub fn set_desired_bitrate(&mut self, v: Bitrate) {
        self.desired_bitrate = v;
    }
}

struct SendSideBandwidthEstimator {
    delay_controller: DelayController,
    loss_controller: LossController,
    acked_bitrate_estimator: AckedBitrateEstimator,
    /// The acknowledged rate over the last 500 ms, for the application only (nothing here
    /// reads it).
    acked_recent: AckedRecent,
    /// The sent rate over the last 500 ms with the same sizes, for the application only.
    sent_recent: SentRecent,
    /// Delivery over the packets the last TWCC report newly covered, for the application only.
    report_delivery: Option<api::ReportDelivery>,
    probe_control: ProbeControl,
    probe_estimator: ProbeEstimator,
    started_at: Option<Instant>,
    alr_detector: AlrDetector,
    link_capacity_estimator: LinkCapacityEstimator,
    last_updated_estimate: Option<Bitrate>,
}

impl SendSideBandwidthEstimator {
    pub fn new(initial_bitrate: Bitrate) -> Self {
        let mut alr_detector = AlrDetector::new();
        alr_detector.set_estimated_bitrate(initial_bitrate);

        let mut loss_controller = LossController::new();
        loss_controller.set_bandwidth_estimate(initial_bitrate);

        Self {
            delay_controller: DelayController::new(initial_bitrate),
            loss_controller,
            acked_bitrate_estimator: AckedBitrateEstimator::new(
                INITIAL_BITRATE_WINDOW,
                BITRATE_WINDOW,
            ),
            acked_recent: AckedRecent::default(),
            sent_recent: SentRecent::default(),
            report_delivery: None,
            probe_control: ProbeControl::new(),
            probe_estimator: ProbeEstimator::new(),
            started_at: None,
            alr_detector,
            link_capacity_estimator: LinkCapacityEstimator::new(),
            last_updated_estimate: None,
        }
    }

    /// Whether the delay-based detector currently signals overuse.
    ///
    /// This is useful for gating behaviors (like padding/probing) that would otherwise
    /// re-excite the system while we're already congested.
    pub fn is_overusing(&self) -> bool {
        self.delay_controller.is_overusing()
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
        let _ = self.started_at.get_or_insert(now);

        let send_records: Vec<_> = records.collect();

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

        let mut max_rtt = None;
        let mut count = 0;
        let mut lost = 0;
        let (mut acked_bytes, mut sent_bytes) = (0_u64, 0_u64);
        let mut acked_count = 0_u64;
        let (mut first_acked, mut first_sent) = (0_u64, 0_u64);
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
            });
        }
        for record in send_records.iter() {
            count += 1;
            let Ok(acked_packet) = (*record).try_into() else {
                lost += 1;
                continue;
            };
            acked_packets.push(acked_packet);
            max_rtt = max_rtt.max(record.rtt());
        }
        acked_packets.sort_by(AckedPacket::order_by_receive_time);

        for acked_packet in acked_packets.iter() {
            self.acked_bitrate_estimator
                .update(acked_packet.remote_recv_time, acked_packet.size);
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

        let loss = if count == 0 {
            0.0
        } else {
            lost as f64 / count as f64
        };
        log_loss!(loss);

        // During startup with no loss, use delay-based estimate directly
        if in_startup_phase(self.started_at, now) && loss <= 0.001 {
            self.loss_controller.set_bandwidth_estimate(delay_estimate);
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

        // Loss-based result is capped by delay_based_limit
        let loss_result = self.loss_controller.loss_based_result();
        if let Some(loss_estimate) = loss_result.bandwidth_estimate {
            if loss_estimate > delay_estimate {
                // Loss controller produced higher estimate than delay controller
                // Cap it at delay estimate (delay controller is the upper limit)
                self.loss_controller.set_bandwidth_estimate(delay_estimate);
            }
        }

        // Feed the (possibly combined) estimate into subcomponents wanting it.
        self.propagate_estimate();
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
        self.delay_controller
            .handle_timeout(self.acked_bitrate_estimator.current_estimate(), now);

        // Update probe control with desired bitrate.
        self.probe_control.set_desired_bitrate(desired_bitrate);

        // Empty media queues are application-limited too. Advance the budget
        // without charging probe/padding bytes, including before the first media.
        if do_probe {
            self.alr_detector.handle_timeout(now);
        }

        // Get ALR state and forward to both probe control and loss controller
        let alr_start_time = self.alr_detector.alr_start_time();
        if let Some(t) = alr_start_time {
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

    /// Get the latest estimate.
    pub fn last_estimate(&self) -> Option<Bitrate> {
        let delay_estimate = self.delay_controller.last_estimate();

        let loss_result = self.loss_controller.loss_based_result();

        // Only apply loss-based limiting when actively in a loss-limiting state
        match loss_result.state {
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
        }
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
        *self = Self::new(init_bitrate);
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
            })
        );
    }
}
