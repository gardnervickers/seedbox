//! A single local handoff for committed events and optional frame facts.
use super::*;
#[cfg(test)]
mod tests;

/// One drain of committed events and bounded frame facts. Events are never
/// capacity-limited: consumers apply required bookkeeping from them once before
/// publishing them. Frame facts carry explicit loss watermarks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushResults {
    pub position: Position,
    pub events: Vec<Event>,
    pub frames: FrameFacts,
}

/// The data a first TCP or UDP fragment over IPv4 carries.
fn transport_data(frame: &[u8]) -> Option<&[u8]> {
    let packet = frame.get(12..)?.strip_prefix(&[8, 0])?;
    let total = u16::from_be_bytes([*packet.get(2)?, *packet.get(3)?]);
    // An Ethernet frame can be padded past the packet's end.
    let packet = packet.get(..usize::from(total))?;
    let fragment = u16::from_be_bytes([*packet.get(6)?, *packet.get(7)?]) & 0x1fff;
    let segment = packet.get(usize::from(packet[0] & 0x0f) * 4..)?;
    let header = match (*packet.get(9)?, fragment) {
        (6, 0) => usize::from(*segment.get(12)? >> 4) * 4,
        (17, 0) => 8,
        _ => return None,
    };
    segment.get(header..)
}

/// Bounded copies of routing facts, owned only by the host observer session.
#[derive(Clone, Default)]
pub(super) struct FrameObservations {
    pub(super) capacity: usize,
    pub(super) frames: VecDeque<FrameFact>,
    pub(super) omitted: u64,
}
impl FrameObservations {
    pub(super) fn record(&mut self, fact: FrameFact) {
        if self.capacity == 0 {
            return;
        }
        if self.frames.len() < self.capacity {
            self.frames.push_back(fact);
        } else {
            self.omitted = self.omitted.saturating_add(1);
        }
    }
    /// How the data in `frame` begins, if anyone will see it.
    pub(super) fn head(&self, frame: &[u8]) -> Vec<u8> {
        if self.capacity == 0 {
            return Vec::new();
        }
        let data = transport_data(frame).unwrap_or_default();
        data[..data.len().min(FRAME_HEAD)].to_vec()
    }
    pub(super) fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        let discarded = self.frames.len().saturating_sub(capacity);
        self.frames.truncate(capacity);
        self.omitted = self.omitted.saturating_add(discarded as u64);
    }
    pub(super) fn drain(&mut self) -> FrameFacts {
        FrameFacts {
            facts: self.frames.drain(..).collect(),
            omitted: std::mem::take(&mut self.omitted),
        }
    }
    pub(super) fn mark(&self) -> (usize, u64) {
        (self.frames.len(), self.omitted)
    }
    pub(super) fn discard(&mut self, mark: (usize, u64)) {
        self.frames.truncate(mark.0);
        self.omitted = mark.1;
    }
}
