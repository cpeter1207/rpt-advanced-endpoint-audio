//! Native sample, clock and observation primitives shared by the station and its audio gateways.
mod headroom;
mod isolation;
mod link_queue;
pub mod receive_status;
pub mod source_clock;
pub mod status_meter;

pub use headroom::{PeakGuard, signed_pcm16};
pub use isolation::{MediaIsolation, MediaIsolationClaim};
pub use link_queue::{
    AudioSpan, LinkAudioConsumer, LinkAudioProducer, LinkAudioQueue, LinkQueueError, ReadSpan,
};

/// Pure sample timing and resumable receive leases shared by RTC owners.
pub mod webrtc_timing;
