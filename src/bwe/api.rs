//! Bandwidth estimation.

use std::time::Duration;

use crate::poll::RtcMut;
use crate::{Rtc, rtp_::Mid};

pub use crate::rtp_::Bitrate;

#[derive(Debug, PartialEq)]
#[non_exhaustive]
/// Bandwidth estimation kind.
pub enum BweKind {
    /// Transport wide congestion control.
    ///
    /// Emits the current estimate with `can_probe: true` when probing becomes
    /// available, initially using the configured starting bitrate. Estimate
    /// updates follow while probing is available. On loss of probing capability,
    /// emits the last reported estimate once with `can_probe: false`, then
    /// suppresses updates until probing becomes available again.
    Twcc {
        /// Estimated available bitrate. Initially this is the configured starting bitrate.
        /// When probing becomes unavailable, this retains the last estimate.
        estimate: Bitrate,
        /// Whether the local BWE can currently probe for capacity.
        ///
        /// Requires BWE to be enabled, SRTP keys, and a sending media section
        /// supporting TWCC feedback and the transport sequence extension.
        /// This does not guarantee that feedback is arriving.
        can_probe: bool,
    },
    /// REMB (Receiver Estimated Maximum Bitrate)
    Remb {
        /// Bitrate reported by the remote receiver.
        estimate: Bitrate,
        /// Media section associated with the report.
        mid: Mid,
    },
}

/// Access to the Bandwidth Estimate subsystem.
///
// The inner `RtcMut` arms the readiness on mutable deref only; see `crate::poll`.
pub struct Bwe<'a>(pub(crate) RtcMut<'a>);

impl<'a> Bwe<'a> {
    pub(crate) fn new(rtc: &'a mut Rtc) -> Self {
        Bwe(RtcMut::new(rtc))
    }

    /// Configure the minimum transmit bitrate and desired bandwidth.
    ///
    /// `minimum` is the total outgoing rate to sustain with media and padding. When
    /// media sends less, padding fills the gap, capped by the current bandwidth
    /// estimate. Padding is suppressed during overuse and requires an active sending
    /// media section with TWCC feedback and a usable padding source. This is not guaranteed bandwidth.
    /// The automatic 50 kbit/s padding target remains a floor, even with a zero
    /// minimum, and is also capped by the estimate. The minimum is clamped to
    /// `desired`; it does not force a probe or raise the estimate.
    ///
    /// `desired` is the bitrate you would like to eventually send at. BWE tries to
    /// discover this capacity through probing. It is not a hard ceiling: probes
    /// may exceed it, and the network may not sustain it. Allocate media using the
    /// estimates from [`Event::EgressBitrateEstimate`][crate::Event::EgressBitrateEstimate].
    ///
    /// Increasing the desired bitrate above the current estimate can trigger an allocation
    /// probe, whether or not the application is currently sending below its estimated capacity.
    /// Initial probing and congestion conditions can suppress this probe. Repeating or reducing
    /// the desired bitrate does not request an allocation probe.
    ///
    /// An SFU can set `minimum` to the rate needed to start its next video layer,
    /// and `desired` to the rate needed for its preferred quality. As the estimate
    /// grows, more padding is allowed until media can take its place. Lower the
    /// minimum when sustained traffic is no longer wanted.
    ///
    /// This only has an effect when BWE is enabled via
    /// [`RtcConfig::enable_bwe`][crate::RtcConfig::enable_bwe]. Both rates are retained
    /// across [`reset`][Self::reset].
    ///
    /// # Example
    ///
    /// ```
    /// # use str0m::{Rtc, bwe::Bitrate};
    /// # let mut rtc = Rtc::builder().enable_bwe(Some(Bitrate::kbps(300))).build(std::time::Instant::now());
    /// // Sustain traffic toward the next layer while probing for the preferred rate.
    /// rtc.bwe().set_bitrate(Bitrate::kbps(800), Bitrate::mbps(3));
    /// ```
    pub fn set_bitrate(&mut self, minimum: Bitrate, desired: Bitrate) {
        let mut m = self.0.mutate();
        m.session.set_bwe_bitrate(minimum, desired);
        // Reconfiguring BWE only re-arms the estimator/pacer timers; any probing
        // padding is produced later from the timeout path, so no event is queued.
        m.no_events();
    }

    /// Pad up to `rate` while the application runs a probe of its own, even above the current
    /// estimate (the pacer otherwise pads at most to the estimate); `None` ends it. As all
    /// padding, none while the delay-based detector signals overuse and none without media.
    /// Off (`None`) by default. The packets sent from the start (`now` when it turns on) to the
    /// end (`now` when it turns off) are the probe's span: [`Bwe::padded_delivery`].
    pub fn set_probe_padding(&mut self, rate: Option<Bitrate>, now: std::time::Instant) {
        let mut m = self.0.mutate();
        m.session.set_probe_padding(rate, now);
        m.no_events();
    }

    /// What the remote received of the packets sent during the last probe span
    /// ([`Bwe::set_probe_padding`]), from the TWCC reports so far: bytes and packets reported
    /// received and the span of their remote receive times; complete once a report covered a
    /// packet sent after the span ended. `None` before the first span.
    pub fn padded_delivery(&self) -> Option<PaddedDelivery> {
        self.0.session.padded_delivery()
    }

    /// Hold the estimate at or above `floor` (a rate the application measured delivered by a
    /// probe of its own) until it is cleared with `None`: the delay-based and loss-based
    /// estimates and the loss controller's increase window are raised to it, and kept there
    /// on every report, so the loss cap (about 1.5 x the acknowledged rate) does not take it
    /// back before the acknowledged rate catches up. The RTT backoff still applies. The
    /// application ends it. Off (`None`) by default.
    pub fn set_estimate_floor(&mut self, floor: Option<Bitrate>, now: std::time::Instant) {
        let mut m = self.0.mutate();
        m.session.set_estimate_floor(floor, now);
        m.no_events();
    }

    /// The probe-result guard, off (`None`, `None`) by default; it judges only a result under
    /// the current estimate. With `gap_share_max`, a probe
    /// cluster's result is not applied when the largest single gap between consecutive
    /// arrivals is at least that share of the cluster's arrival span (a late packet, such as an
    /// in-band resend of a lost packet that carries the original's sequence number, rather than
    /// a slower link, which spaces every packet out), and a later result of a cluster never
    /// undercuts an earlier one. With `min_packets_to_lower`, a result under the current
    /// estimate needs at least that many packets received.
    pub fn set_probe_result_guard(
        &mut self,
        gap_share_max: Option<f64>,
        min_packets_to_lower: Option<usize>,
    ) {
        let mut m = self.0.mutate();
        m.session
            .set_probe_result_guard(gap_share_max, min_packets_to_lower);
        m.no_events();
    }

    /// Reset the BWE with a new init_bitrate
    ///
    /// This discards the current estimator state and starts estimation again
    /// from `init_bitrate`. Normal transitions from audio-only to video sending
    /// do not require a reset: with TWCC negotiated, probing can discover
    /// capacity before video starts. The desired bitrate controls the capacity
    /// the estimator attempts to discover.
    pub fn reset(&mut self, init_bitrate: Bitrate) {
        let mut m = self.0.mutate();
        m.session.reset_bwe(init_bitrate);
        // Resetting the estimator moves no output, only timers.
        m.no_events();
    }

    /// The rate the remote acknowledged this side's packets at (TWCC), over the last 500 ms of
    /// the remote's receive times: the bytes of the packets the remote reported received in
    /// that window, over the window. Packets reported lost are not counted. `None` without BWE
    /// or until 500 ms of acknowledged packets have been seen.
    ///
    /// Read only: it does not change the estimate or anything else.
    pub fn acked_bitrate(&self) -> Option<Bitrate> {
        self.0.session.acked_recent_bitrate()
    }

    /// The rate this side sent packets with a transport-wide sequence number at over the 500 ms
    /// before `now`, with the sizes TWCC records (so it compares with
    /// [`Bwe::acked_bitrate`]). `None` without BWE or until 500 ms have passed since the
    /// first such packet.
    ///
    /// Read only: it does not change the estimate or anything else.
    pub fn sent_bitrate(&self, now: std::time::Instant) -> Option<Bitrate> {
        self.0.session.sent_recent_bitrate(now)
    }

    /// Delivery as the last TWCC report gave it, over the very packets it newly covered (a
    /// packet one report had lost and a later one received counts as sent once, with the first,
    /// and as received with the second): the
    /// bytes (and packets) of those it reported received against the bytes (and packets) of all
    /// of them, with the sizes TWCC records, and how many reports have been applied so far (to tell a new report).
    /// `None` without BWE or before the first report that covered a packet.
    ///
    /// Read only: it does not change the estimate or anything else.
    pub fn report_delivery(&self) -> Option<ReportDelivery> {
        self.0.session.report_delivery()
    }

    /// The estimate as it stands now, without the 3 s smoothing of
    /// [`Event::EgressBitrateEstimate`][crate::Event::EgressBitrateEstimate], and its parts:
    /// the delay-based and the loss-based estimates. It moves with each TWCC report applied and
    /// each timeout; `PeerStats::bwe_tx` is the same value, sampled once per stats
    /// interval. `None` without BWE.
    ///
    /// Read only: it does not change the estimate or anything else.
    pub fn raw_estimate(&self) -> Option<RawEstimate> {
        self.0.session.raw_estimate()
    }

    /// Whether the delay-based detector currently signals overuse (the one-way delay gradient
    /// over its threshold). `None` without BWE.
    ///
    /// Read only: it does not change the estimate or anything else.
    pub fn is_overusing(&self) -> Option<bool> {
        self.0.session.is_overusing()
    }
}

/// What the remote received of a probe span's packets ([`Bwe::padded_delivery`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaddedDelivery {
    /// Bytes of the span's packets reported received.
    pub bytes: u64,
    /// The span's packets reported received.
    pub packets: u64,
    /// From the first to the last remote receive time of those packets.
    pub recv_span: Duration,
    /// A report covered a packet sent after the span ended: the span's figures are final
    /// (late reports of its packets may still add to them).
    pub complete: bool,
}

/// The unsmoothed estimate and its parts ([`Bwe::raw_estimate`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawEstimate {
    /// The estimate: the delay-based one, limited by the loss-based one while the loss
    /// controller is limiting, or the RTT backoff's target while it applies. `None` before
    /// the first estimate.
    pub estimate: Option<Bitrate>,
    /// The delay-based estimate.
    pub delay_based: Option<Bitrate>,
    /// The loss-based estimate (it limits [`RawEstimate::estimate`] only while
    /// [`RawEstimate::loss_limited`]).
    pub loss_based: Option<Bitrate>,
    /// The loss controller is limiting (decreasing or recovering), not deferring to the delay.
    pub loss_limited: bool,
    /// The RTT backoff's target is the estimate.
    pub rtt_backoff: bool,
}

/// Delivery over the packets one TWCC report newly covered ([`Bwe::report_delivery`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportDelivery {
    /// Reports applied so far that covered at least one packet; changes with each new one.
    pub reports: u64,
    /// Bytes of the covered packets the remote reported received.
    pub acked_bytes: u64,
    /// Bytes of all the covered packets (received or lost).
    pub sent_bytes: u64,
    /// The covered packets the remote reported received.
    pub acked_packets: u64,
    /// All the covered packets (received or lost).
    pub sent_packets: u64,
    /// The covered packets that were media sent for the first time (not a resend on RTX, not
    /// padding) and reported received. A packet resent in-band (it keeps its transport-wide
    /// sequence number) was NACKed, so it does not count as received: a report can't tell which
    /// copy arrived.
    pub first_acked_packets: u64,
    /// The covered packets that were media sent for the first time.
    pub first_sent_packets: u64,
    /// The queue delay this report shows: the lowest one-way delay (remote receive time minus
    /// send time) among its packets reported received, above the lowest such per-report value
    /// of the last 30 s. `None` when the report has no packet reported received.
    pub queue_delay: Option<Duration>,
}
