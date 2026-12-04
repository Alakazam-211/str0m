//! Bandwidth estimation.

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
pub struct Bwe<'a>(pub(crate) &'a mut Rtc);

impl<'a> Bwe<'a> {
    /// Configure the desired bitrate.
    ///
    /// Configure the bandwidth estimation system with the desired bitrate.
    /// **Note:** This only has an effect if BWE has been enabled via
    /// [`RtcConfig::enable_bwe`][crate::RtcConfig::enable_bwe].
    ///
    /// * `desired_bitrate` The bitrate you would like to eventually send at. The BWE system will try
    ///   to reach this bitrate by probing with padding packets. You should allocate your media bitrate
    ///   based on the estimated the BWE system produces via
    ///   [`Event::EgressBitrateEstimate`][crate::Event::EgressBitrateEstimate]. This rate might not
    ///   be reached if the network link cannot sustain the desired bitrate.
    ///
    /// ## Example
    ///
    /// Say you have three simulcast video tracks each with a high layer configured at 1.5Mbit/s.
    /// You should then set the desired bitrate to 4.5Mbit/s (or slightly higher). If the network
    /// link can sustain 4.5Mbit/s there will eventually be an
    /// [`Event::EgressBitrateEstimate`][crate::Event::EgressBitrateEstimate] with this estimate.
    pub fn set_desired_bitrate(&mut self, desired_bitrate: Bitrate) {
        self.0.session.set_bwe_desired_bitrate(desired_bitrate);
    }

    /// Reset the BWE with a new init_bitrate
    ///
    /// This discards the current estimator state and starts estimation again
    /// from `init_bitrate`. Normal transitions from audio-only to video sending
    /// do not require a reset: with TWCC negotiated, probing can discover
    /// capacity before video starts. The desired bitrate controls the capacity
    /// the estimator attempts to discover.
    pub fn reset(&mut self, init_bitrate: Bitrate) {
        self.0.session.reset_bwe(init_bitrate);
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
}
