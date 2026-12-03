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
            a.push(t0 + Duration::from_millis(2_000 + i * 20), DataSize::bytes(1_250));
        }
        assert_eq!(a.bitrate().map(|b| b.as_u64()), Some(500_000));
    }
}
