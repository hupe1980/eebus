//! Message counters: numbering what is sent, and correlating what comes back.
//!
//! Every SPINE datagram carries a `msgCounter`, and every response carries the
//! `msgCounterReference` of the message it answers. Together they are what makes a
//! request and its answer a pair — and under §14a EnWG, what makes an acceptance or
//! rejection attributable to a particular limit (LPC implementation guide §4.1.5).
//!
//! A receiver has no rule to enforce on them. Counters ascend, but gaps are permitted
//! (`TC_SPINE_DATA_002`), and a message whose counter is "less or equal than the last" is
//! processed "as usual" (§5.2.3.1, `TC_SPINE_DATA_003`): the sender restarted, wrapped, or
//! numbered two messages in one order and wrote them in the other. SHIP's stream is ordered
//! and lossless, so nothing is delivered twice, and the engine drops nothing by its counter.

use crate::model::MsgCounter;

/// Allocates the message counters this node sends.
///
/// ```
/// use eebus::spine::MsgCounterSource;
///
/// let mut counters = MsgCounterSource::default();
/// assert_eq!(counters.next().0, 1);
/// assert_eq!(counters.next().0, 2);
/// ```
#[derive(Clone, Debug)]
pub struct MsgCounterSource {
    next: u64,
}

impl Default for MsgCounterSource {
    /// Starts at one, so that zero is never a valid counter and an unset field cannot be
    /// mistaken for a real one.
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl MsgCounterSource {
    /// A source starting from `start`.
    pub fn starting_at(start: u64) -> Self {
        Self { next: start.max(1) }
    }

    /// The next counter, wrapping back to one rather than to zero.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> MsgCounter {
        let value = self.next;
        self.next = self.next.checked_add(1).unwrap_or(1);
        MsgCounter(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_source_never_hands_out_zero() {
        let mut source = MsgCounterSource::starting_at(u64::MAX);
        assert_eq!(source.next().get(), u64::MAX);
        assert_eq!(source.next().get(), 1, "wraps to one, not to zero");
        assert_eq!(MsgCounterSource::starting_at(0).next().get(), 1);
    }
}
