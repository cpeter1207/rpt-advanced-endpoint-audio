//! Bounded outbound PCM with source-time spans; never rebase dropped media.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rtrb::{Consumer, Producer, RingBuffer};

/// Error returned when a queue cannot be constructed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkQueueError {
    /// The requested capacity was zero.
    ZeroCapacity,
}

/// Immutable origin of a contiguous native-rate PCM span.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioSpan {
    /// Configuration generation that admitted these samples.
    pub generation: u64,
    /// Destination's receive-qualified burst identity.
    pub burst: u64,
    /// First sample on the stream timeline, including any previously dropped samples.
    pub source_start: u64,
    /// Physical stream identity; changes on reopen, not ordinary configuration reload.
    pub stream: u64,
    /// Immutable monotonic source time; absent until the native clock is observed.
    pub born_ns: Option<u64>,
}

/// One read never crosses a source span, even when later audio is already queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadSpan {
    /// Origin adjusted for any prefix consumed on a previous read.
    pub span: AudioSpan,
    /// Real samples copied to the output prefix.
    pub frames: usize,
    /// Station PCM isolation epoch carried separately from source provenance.
    pub isolation_epoch: u64,
}

#[derive(Default)]
struct Statistics {
    dropped: AtomicU64,
    shortfall: AtomicU64,
}

/// A plain outbound PCM queue before its producer and consumer are assigned.
pub struct LinkAudioQueue {
    producer: Producer<f32>,
    consumer: Consumer<f32>,
    spans: (Producer<ReadSpan>, Consumer<ReadSpan>),
    statistics: Arc<Statistics>,
}

/// Single producer endpoint for a [`LinkAudioQueue`].
pub struct LinkAudioProducer {
    producer: Producer<f32>,
    spans: Producer<ReadSpan>,
    statistics: Arc<Statistics>,
}

/// Single consumer endpoint for a [`LinkAudioQueue`].
pub struct LinkAudioConsumer {
    consumer: Consumer<f32>,
    spans: Consumer<ReadSpan>,
    pending: Option<ReadSpan>,
    pending_original_birth: Option<u64>,
    statistics: Arc<Statistics>,
}

impl LinkAudioQueue {
    /// Allocate a fixed-capacity SPSC queue outside the real-time path.
    pub fn new(capacity: usize, span_capacity: usize) -> Result<Self, LinkQueueError> {
        if capacity == 0 || span_capacity == 0 {
            return Err(LinkQueueError::ZeroCapacity);
        }
        let (producer, consumer) = RingBuffer::new(capacity);
        Ok(Self {
            producer,
            consumer,
            spans: RingBuffer::new(span_capacity),
            statistics: Arc::new(Statistics::default()),
        })
    }

    /// Split this queue into its single producer and single consumer endpoints.
    #[must_use]
    pub fn into_endpoints(self) -> (LinkAudioProducer, LinkAudioConsumer) {
        (
            LinkAudioProducer {
                producer: self.producer,
                spans: self.spans.0,
                statistics: Arc::clone(&self.statistics),
            },
            LinkAudioConsumer {
                consumer: self.consumer,
                spans: self.spans.1,
                pending: None,
                pending_original_birth: None,
                statistics: self.statistics,
            },
        )
    }
}

impl LinkAudioProducer {
    /// Write leading samples that fit and return the rejected newest-sample count.
    pub fn write(&mut self, span: AudioSpan, audio: &[f32]) -> usize {
        self.write_at_isolation_epoch(span, audio, 0)
    }

    /// Publish PCM under the station epoch captured at mix time.
    pub fn write_at_isolation_epoch(
        &mut self,
        span: AudioSpan,
        audio: &[f32],
        isolation_epoch: u64,
    ) -> usize {
        // Sole producer: a free descriptor cannot be taken by another writer.
        // Publish samples first; the consumer reads only after acquiring this span.
        let written = if self.spans.slots() == 0 {
            0
        } else {
            self.producer.push_partial_slice(audio).0.len()
        };
        if written != 0 {
            self.spans
                .push(ReadSpan {
                    span,
                    frames: written,
                    isolation_epoch,
                })
                .expect("reserved span");
        }
        let dropped = audio.len() - written;
        self.statistics.dropped.fetch_add(
            u64::try_from(dropped).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        dropped
    }

    /// Return the cumulative number of newest samples rejected because the queue was full.
    #[must_use]
    pub fn dropped_samples(&self) -> u64 {
        self.statistics.dropped.load(Ordering::Relaxed)
    }
}

impl LinkAudioConsumer {
    /// Newest native samples rejected by the single producer at queue capacity.
    pub fn dropped_samples(&self) -> u64 {
        self.statistics.dropped.load(Ordering::Relaxed)
    }
    /// Inspect the next published source span without consuming its samples.
    pub fn peek_span(&mut self) -> Option<ReadSpan> {
        if self.pending.is_none() {
            self.pending = self.spans.pop().ok();
            self.pending_original_birth = self.pending.and_then(|read| read.span.born_ns);
        }
        self.pending
    }
    /// Read a span and return its immutable original descriptor birth separately.
    /// The regular span birth still advances with any consumed prefix.
    pub fn read_span_with_original_birth(
        &mut self,
        output: &mut [f32],
    ) -> Option<(ReadSpan, Option<u64>)> {
        let read = self.read_span(output)?;
        Some((read, self.pending_original_birth))
    }

    /// Copy only the current span, leaving the unused output untouched.
    pub fn read_span(&mut self, output: &mut [f32]) -> Option<ReadSpan> {
        if output.is_empty() {
            return None;
        }
        self.peek_span()?;
        let pending = self.pending.as_mut().expect("current span");
        let count = pending.frames.min(output.len());
        // The acquired descriptor publishes all of its PCM before it becomes visible.
        self.consumer
            .pop_entire_slice(&mut output[..count])
            .expect("published span PCM");
        let read = ReadSpan {
            span: pending.span,
            frames: count,
            isolation_epoch: pending.isolation_epoch,
        };
        let next = pending.span.source_start.wrapping_add(count as u64);
        let elapsed = (u128::from(next) * 1_000_000_000 / 48_000)
            .saturating_sub(u128::from(pending.span.source_start) * 1_000_000_000 / 48_000);
        pending.span.born_ns = pending
            .span
            .born_ns
            .and_then(|time| time.checked_add(elapsed as u64));
        pending.span.source_start = next;
        pending.frames -= count;
        if pending.frames == 0 {
            self.pending = None;
        }
        Some(read)
    }

    /// Unclocked PCM for synchronous hosts; asynchronous egress uses `read_span`.
    /// Fill any shortfall with silence and return its length.
    pub fn read(&mut self, output: &mut [f32]) -> usize {
        self.read_at_isolation_epoch(output, 0)
    }

    /// Drop buffered samples from earlier station epochs before reading normal PCM.
    pub fn read_at_isolation_epoch(&mut self, output: &mut [f32], epoch: u64) -> usize {
        let mut read = 0;
        while read < output.len() {
            let Some(span) = self.read_span(&mut output[read..]) else {
                break;
            };
            if span.isolation_epoch == epoch {
                read += span.frames;
            }
        }
        output[read..].fill(0.0);
        let shortfall = output.len() - read;
        self.statistics.shortfall.fetch_add(
            u64::try_from(shortfall).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        shortfall
    }

    /// Return the cumulative output samples supplied as silence because the queue was empty.
    #[must_use]
    pub fn shortfall_samples(&self) -> u64 {
        self.statistics.shortfall.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
#[path = "link_queue_tests.rs"]
mod tests;

#[cfg(test)]
#[test]
fn partial_reads_keep_the_original_descriptor_birth_and_adjust_only_sample_birth() {
    let (mut writer, mut reader) = LinkAudioQueue::new(480, 2).unwrap().into_endpoints();
    let span = AudioSpan {
        generation: 1,
        burst: 2,
        source_start: 0,
        stream: 3,
        born_ns: Some(42),
    };
    assert_eq!(writer.write(span, &[0.125; 480]), 0);
    let mut output = [0.0; 240];
    let (first, birth) = reader.read_span_with_original_birth(&mut output).unwrap();
    assert_eq!(first.span.born_ns, Some(42));
    assert_eq!(birth, Some(42));
    let (second, birth) = reader.read_span_with_original_birth(&mut output).unwrap();
    assert_eq!(second.span.born_ns, Some(5_000_042));
    assert_eq!(birth, Some(42));
    assert!(reader.read_span_with_original_birth(&mut output).is_none());
}
