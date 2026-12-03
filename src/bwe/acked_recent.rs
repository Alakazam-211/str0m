//! The rate the remote received this sender's packets at over a fixed recent window, by their
//! remote receive times in TWCC reports. Observation only: nothing in the estimator reads it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::rtp_::{Bitrate, DataSize};

/// The window the acknowledged rate is measured over.
pub(crate) const ACKED_RECENT_WINDOW: Duration = Duration::from_millis(500);

/// Acknowledged packets of the last [`ACKED_RECENT_WINDOW`] of remote receive time.
#[derive(Debug, Default)]
pub(crate) struct AckedRecent {
    /// (remote receive time, size), in receive order.
    packets: VecDeque<(Instant, DataSize)>,
    /// The sum of `packets`' sizes.
    sum: i64,
    /// The first remote receive time seen (the rate needs a whole window of history).
    first: Option<Instant>,
    /// The newest remote receive time seen.
    newest: Option<Instant>,
}

impl AckedRecent {
    /// One acknowledged packet.
    pub(crate) fn push(&mut self, remote_recv_time: Instant, size: DataSize) {
        let newest = self
            .newest
            .map_or(remote_recv_time, |n| n.max(remote_recv_time));
        if newest.saturating_duration_since(remote_recv_time) >= ACKED_RECENT_WINDOW {
            // reported late, from before the window
            return;
        }
        self.newest = Some(newest);
        let _ = self.first.get_or_insert(remote_recv_time);
        self.packets.push_back((remote_recv_time, size));
        self.sum += size.as_bytes_i64();
        while let Some(&(t, s)) = self.packets.front() {
            if newest.saturating_duration_since(t) >= ACKED_RECENT_WINDOW {
                self.sum -= s.as_bytes_i64();
                self.packets.pop_front();
            } else {
                break;
            }
        }
    }

    /// The bytes acknowledged in the last [`ACKED_RECENT_WINDOW`] of remote receive time, over
    /// that window; `None` until a whole window has been seen.
    pub(crate) fn bitrate(&self) -> Option<Bitrate> {
        let newest = self.newest?;
        let first = self.first?;
        if newest.saturating_duration_since(first) < ACKED_RECENT_WINDOW {
            return None;
        }
        Some(DataSize::bytes(self.sum) / ACKED_RECENT_WINDOW)
    }
}

/// The packets this side sent with a transport-wide sequence number over the last
/// [`ACKED_RECENT_WINDOW`] of local send time, with the sizes the TWCC records carry, so the
/// rate compares with the acknowledged one. Observation only: nothing in the estimator reads it.
#[derive(Debug, Default)]
pub(crate) struct SentRecent {
    /// (local send time, size), in send order.
    packets: VecDeque<(Instant, DataSize)>,
    /// The first send time seen (the rate needs a whole window of history).
    first: Option<Instant>,
}

impl SentRecent {
    /// One packet sent at `at`.
    pub(crate) fn push(&mut self, at: Instant, size: DataSize) {
        let _ = self.first.get_or_insert(at);
        self.packets.push_back((at, size));
        while let Some(&(t, _)) = self.packets.front() {
            if at.saturating_duration_since(t) >= ACKED_RECENT_WINDOW {
                self.packets.pop_front();
            } else {
                break;
            }
        }
    }

    /// The bytes sent in the [`ACKED_RECENT_WINDOW`] up to `now`, over that window; `None`
    /// until a whole window has passed since the first packet.
    pub(crate) fn bitrate(&self, now: Instant) -> Option<Bitrate> {
        let first = self.first?;
        if now.saturating_duration_since(first) < ACKED_RECENT_WINDOW {
            return None;
        }
        let sum: i64 = self
            .packets
            .iter()
            .filter(|(t, _)| now.saturating_duration_since(*t) <= ACKED_RECENT_WINDOW)
            .map(|(_, s)| s.as_bytes_i64())
            .sum();
        Some(DataSize::bytes(sum) / ACKED_RECENT_WINDOW)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn rate_over_the_window() {
        let t0 = Instant::now();
        let mut a = AckedRecent::default();
        assert_eq!(a.bitrate(), None);
        // 1,250 bytes every 10 ms: 1 Mbit/s
        for i in 0..40 {
            a.push(t0 + Duration::from_millis(i * 10), DataSize::bytes(1_250));
        }
        assert_eq!(a.bitrate(), None, "less than a window seen");
        for i in 40..200 {
            a.push(t0 + Duration::from_millis(i * 10), DataSize::bytes(1_250));
        }
        assert_eq!(a.bitrate().map(|b| b.as_u64()), Some(1_000_000));
        // half the rate from 2 s on: after a window it reads 0.5 Mbit/s
        for i in 0..60 {
            a.push(
                t0 + Duration::from_millis(2_000 + i * 20),
                DataSize::bytes(1_250),
            );
        }
        assert_eq!(a.bitrate().map(|b| b.as_u64()), Some(500_000));
    }

    #[test]
    fn sent_rate_over_the_window_before_now() {
        let t0 = Instant::now();
        let mut s = SentRecent::default();
        // 1,250 bytes every 10 ms for 1 s: 1 Mbit/s
        for i in 0..100 {
            s.push(t0 + Duration::from_millis(i * 10), DataSize::bytes(1_250));
        }
        let now = t0 + Duration::from_millis(1_000);
        assert_eq!(s.bitrate(now).map(|b| b.as_u64()), Some(1_000_000));
        // nothing sent for 250 ms: half the window is empty
        let later = t0 + Duration::from_millis(1_250);
        assert_eq!(s.bitrate(later).map(|b| b.as_u64()), Some(500_000));
        assert_eq!(SentRecent::default().bitrate(now), None, "no packet yet");
    }
}
