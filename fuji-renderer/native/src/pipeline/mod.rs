//! Fixed-parallel, bounded-memory tile execution for the native renderer.
//!
//! The pipeline owns neither a decoded image nor an output image. A single
//! producer streams rows from a rewindable cache source into a fixed worker
//! pool. Completed tiles are held in a bounded reorder window and written to
//! the sink strictly from top to bottom.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Instant;

use crate::color::{ColorError, CreativeProfile};
use crate::develop::{
    apply_pre_profile_in_place, apply_vibrance_in_place, linear_prophoto_to_srgb8,
    measure_pv2012_image_statistics_streaming, DevelopError, DevelopSettings,
    Pv2012ImageStatistics, StatisticsError,
};

/// A cache/source boundary error whose details remain safe to move to workers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineIoError(String);

impl PipelineIoError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for PipelineIoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PipelineIoError {}

/// Rewindable normalized-linear-ProPhoto rows supplied by the decode cache.
///
/// Implementations overwrite `destination` with exactly
/// `width * row_count * 3` interleaved values. The pipeline calls the source
/// from only one producer thread, so a seek-based cache reader needs no lock.
pub trait CacheRowSource: Send {
    fn dimensions(&self) -> [u32; 2];

    fn read_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        destination: &mut Vec<f32>,
    ) -> Result<(), PipelineIoError>;

    /// A cache may persist the descriptor and avoid four streaming passes.
    fn cached_statistics(&self) -> Option<Pv2012ImageStatistics> {
        None
    }
}

/// An output encoder/sink that accepts complete RGB8 rows in image order.
pub trait OrderedOutputSink {
    fn write_rows(
        &mut self,
        first_row: u32,
        row_count: u32,
        width: u32,
        rgb8: &[u8],
    ) -> Result<(), PipelineIoError>;
}

/// Cancellation shared by the request coordinator and all tile workers.
pub trait CancellationSignal: Sync {
    fn is_cancelled(&self) -> bool;
}

impl<Callback> CancellationSignal for Callback
where
    Callback: Fn() -> bool + Sync,
{
    fn is_cancelled(&self) -> bool {
        self()
    }
}

/// A reusable cancellation token for callers without their own request token.
#[derive(Debug, Default)]
pub struct RenderCancellation {
    cancelled: AtomicBool,
}

impl RenderCancellation {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

impl CancellationSignal for RenderCancellation {
    fn is_cancelled(&self) -> bool {
        self.is_cancelled()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileRenderOptions {
    worker_count: usize,
    tile_rows: u32,
    max_in_flight: usize,
}

impl TileRenderOptions {
    pub fn new(worker_count: usize, tile_rows: u32) -> Result<Self, PipelineError> {
        if !(1..=32).contains(&worker_count) {
            return Err(PipelineError::InvalidConfiguration(
                "worker count must be between 1 and 32".to_owned(),
            ));
        }
        if !(64..=128).contains(&tile_rows) {
            return Err(PipelineError::InvalidConfiguration(
                "tile rows must be between 64 and 128".to_owned(),
            ));
        }
        Ok(Self {
            worker_count,
            tile_rows,
            max_in_flight: worker_count + 1,
        })
    }

    pub const fn worker_count(self) -> usize {
        self.worker_count
    }

    pub const fn tile_rows(self) -> u32 {
        self.tile_rows
    }

    pub const fn max_in_flight(self) -> usize {
        self.max_in_flight
    }
}

impl Default for TileRenderOptions {
    fn default() -> Self {
        let workers = thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 8);
        Self {
            worker_count: workers,
            tile_rows: 96,
            max_in_flight: workers + 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileRenderReport {
    pub width: u32,
    pub height: u32,
    pub tile_count: usize,
    pub worker_count: usize,
    pub tile_rows: u32,
    pub max_in_flight_limit: usize,
    pub peak_in_flight: usize,
    pub peak_reorder_tiles: usize,
    pub statistics_from_cache: bool,
    pub elapsed_micros: u128,
}

#[derive(Debug)]
pub enum PipelineError {
    InvalidConfiguration(String),
    Source(PipelineIoError),
    Sink(PipelineIoError),
    Develop(DevelopError),
    Color(ColorError),
    Cancelled,
    Coordination(String),
}

impl fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(message) | Self::Coordination(message) => {
                formatter.write_str(message)
            }
            Self::Source(error) => write!(formatter, "tile source failed: {error}"),
            Self::Sink(error) => write!(formatter, "tile sink failed: {error}"),
            Self::Develop(error) => write!(formatter, "develop stage failed: {error}"),
            Self::Color(error) => write!(formatter, "profile stage failed: {error}"),
            Self::Cancelled => formatter.write_str("render cancelled or superseded"),
        }
    }
}

impl std::error::Error for PipelineError {}

impl From<DevelopError> for PipelineError {
    fn from(error: DevelopError) -> Self {
        Self::Develop(error)
    }
}

impl From<ColorError> for PipelineError {
    fn from(error: ColorError) -> Self {
        Self::Color(error)
    }
}

/// Render a cache source to an ordered RGB8 sink with fixed parallelism.
pub fn render_tiles<Source, Sink, Cancellation>(
    source: &mut Source,
    sink: &mut Sink,
    profile: &CreativeProfile,
    settings: DevelopSettings,
    options: TileRenderOptions,
    cancellation: &Cancellation,
) -> Result<TileRenderReport, PipelineError>
where
    Source: CacheRowSource,
    Sink: OrderedOutputSink,
    Cancellation: CancellationSignal,
{
    let started = Instant::now();
    settings.validate()?;
    let [width, height] = source.dimensions();
    if width == 0 || height == 0 {
        return Err(PipelineError::InvalidConfiguration(
            "source dimensions must be nonzero".to_owned(),
        ));
    }
    let row_samples = (width as usize).checked_mul(3).ok_or_else(|| {
        PipelineError::InvalidConfiguration("row size overflows usize".to_owned())
    })?;
    let tile_count = (height as usize).div_ceil(options.tile_rows as usize);
    let baseline_exposure_ev = profile.dcp().baseline_exposure_offset().unwrap_or(0.0);
    let total_exposure = settings.exposure + baseline_exposure_ev;
    let statistics_required = total_exposure > 0.0 || settings.whites > 0.0;
    let cached_statistics = source.cached_statistics();
    let statistics = if statistics_required {
        match cached_statistics {
            Some(value) => {
                value.validate()?;
                Some(value)
            }
            None => Some(measure_source_statistics(
                source,
                width,
                height,
                options.tile_rows,
                cancellation,
            )?),
        }
    } else {
        None
    };
    if cancellation.is_cancelled() {
        return Err(PipelineError::Cancelled);
    }

    let internal_abort = AtomicBool::new(false);
    let in_flight = AtomicUsize::new(0);
    let peak_in_flight = AtomicUsize::new(0);
    let mut peak_reorder_tiles = 0_usize;
    let execution = thread::scope(|scope| {
        let (credit_sender, credit_receiver) = mpsc::sync_channel(options.max_in_flight);
        for _ in 0..options.max_in_flight {
            credit_sender
                .send(TileBuffers::default())
                .expect("credit channel was just created");
        }
        let (job_sender, job_receiver) = mpsc::sync_channel(options.max_in_flight);
        let job_receiver = Arc::new(Mutex::new(job_receiver));
        let (event_sender, event_receiver) = mpsc::sync_channel(options.max_in_flight + 2);

        for _ in 0..options.worker_count {
            let receiver = Arc::clone(&job_receiver);
            let events = event_sender.clone();
            let abort = &internal_abort;
            scope.spawn(move || {
                worker_loop(
                    receiver,
                    events,
                    profile,
                    settings,
                    baseline_exposure_ev,
                    statistics.as_ref(),
                    cancellation,
                    abort,
                );
            });
        }
        drop(event_sender);

        let producer_events = {
            let (sender, receiver) = mpsc::sync_channel(1);
            let abort = &internal_abort;
            let in_flight = &in_flight;
            let peak = &peak_in_flight;
            scope.spawn(move || {
                producer_loop(
                    source,
                    height,
                    options.tile_rows,
                    row_samples,
                    credit_receiver,
                    job_sender,
                    sender,
                    cancellation,
                    abort,
                    in_flight,
                    peak,
                );
            });
            receiver
        };

        let mut producer_done: Option<ProducerSummary> = None;
        let mut completed_jobs = 0_usize;
        let mut next_tile = 0_usize;
        let mut reorder = BTreeMap::new();
        let mut first_error = None;

        loop {
            if producer_done
                .as_ref()
                .is_some_and(|summary| completed_jobs == summary.scheduled_tiles)
            {
                break;
            }
            if producer_done.is_none() {
                match producer_events.try_recv() {
                    Ok(summary) => {
                        let ProducerSummary {
                            scheduled_tiles,
                            unused_buffers,
                            error,
                        } = summary;
                        if let Some(buffers) = unused_buffers {
                            recycle_buffers(&credit_sender, &in_flight, buffers);
                        }
                        if first_error.is_none() {
                            first_error = error;
                        }
                        producer_done = Some(ProducerSummary::finished(scheduled_tiles));
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        internal_abort.store(true, Ordering::Release);
                        first_error.get_or_insert_with(|| {
                            PipelineError::Coordination(
                                "tile producer exited without a summary".to_owned(),
                            )
                        });
                        producer_done = Some(ProducerSummary::empty());
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }

            match event_receiver.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok(event) => {
                    completed_jobs += 1;
                    match event {
                        WorkerEvent::Complete(tile) => {
                            if cancellation.is_cancelled() || first_error.is_some() {
                                recycle_buffers(&credit_sender, &in_flight, tile.buffers);
                            } else {
                                reorder.insert(tile.index, tile);
                                peak_reorder_tiles = peak_reorder_tiles.max(reorder.len());
                            }
                        }
                        WorkerEvent::Stopped { buffers, error } => {
                            if let Some(error) = error {
                                internal_abort.store(true, Ordering::Release);
                                if first_error.is_none() {
                                    first_error = Some(error);
                                }
                            }
                            recycle_buffers(&credit_sender, &in_flight, buffers);
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if producer_done
                        .as_ref()
                        .map_or(true, |summary| completed_jobs != summary.scheduled_tiles)
                    {
                        first_error.get_or_insert_with(|| {
                            PipelineError::Coordination(
                                "tile workers exited before all scheduled tiles completed"
                                    .to_owned(),
                            )
                        });
                    }
                    break;
                }
            }

            if cancellation.is_cancelled() && first_error.is_none() {
                internal_abort.store(true, Ordering::Release);
                first_error = Some(PipelineError::Cancelled);
            }
            if first_error.is_some() {
                let buffered = std::mem::take(&mut reorder);
                for (_, tile) in buffered {
                    recycle_buffers(&credit_sender, &in_flight, tile.buffers);
                }
            } else {
                while let Some(tile) = reorder.remove(&next_tile) {
                    if let Err(error) = sink.write_rows(
                        tile.first_row,
                        tile.row_count,
                        width,
                        &tile.buffers.encoded,
                    ) {
                        internal_abort.store(true, Ordering::Release);
                        first_error = Some(PipelineError::Sink(error));
                    }
                    recycle_buffers(&credit_sender, &in_flight, tile.buffers);
                    if first_error.is_some() {
                        break;
                    }
                    next_tile += 1;
                }
            }
        }

        for (_, tile) in reorder {
            recycle_buffers(&credit_sender, &in_flight, tile.buffers);
        }
        if producer_done.is_none() {
            if let Ok(summary) = producer_events.recv() {
                let ProducerSummary {
                    scheduled_tiles,
                    unused_buffers,
                    error,
                } = summary;
                if let Some(buffers) = unused_buffers {
                    recycle_buffers(&credit_sender, &in_flight, buffers);
                }
                if first_error.is_none() {
                    first_error = error;
                }
                producer_done = Some(ProducerSummary::finished(scheduled_tiles));
            }
        }
        let scheduled = producer_done.map_or(0, |summary| summary.scheduled_tiles);
        if first_error.is_none() && (scheduled != tile_count || next_tile != tile_count) {
            first_error = Some(PipelineError::Coordination(format!(
                "render wrote {next_tile} of {tile_count} tiles ({scheduled} scheduled)"
            )));
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    });
    execution?;

    Ok(TileRenderReport {
        width,
        height,
        tile_count,
        worker_count: options.worker_count,
        tile_rows: options.tile_rows,
        max_in_flight_limit: options.max_in_flight,
        peak_in_flight: peak_in_flight.load(Ordering::Acquire),
        peak_reorder_tiles,
        statistics_from_cache: statistics_required && cached_statistics.is_some(),
        elapsed_micros: started.elapsed().as_micros(),
    })
}

pub(crate) fn measure_source_statistics<Source, Cancellation>(
    source: &mut Source,
    width: u32,
    height: u32,
    tile_rows: u32,
    cancellation: &Cancellation,
) -> Result<Pv2012ImageStatistics, PipelineError>
where
    Source: CacheRowSource,
    Cancellation: CancellationSignal,
{
    let expected_row_samples = (width as usize).checked_mul(3).ok_or_else(|| {
        PipelineError::InvalidConfiguration("row size overflows usize".to_owned())
    })?;
    let mut scratch = Vec::new();
    let result = measure_pv2012_image_statistics_streaming(|visitor| {
        let mut first_row = 0_u32;
        while first_row < height {
            if cancellation.is_cancelled() {
                return Err(StatisticsReadError::Cancelled);
            }
            let row_count = tile_rows.min(height - first_row);
            let expected = expected_row_samples
                .checked_mul(row_count as usize)
                .ok_or_else(|| {
                    StatisticsReadError::Source(PipelineIoError::new(
                        "statistics tile size overflows usize",
                    ))
                })?;
            scratch.resize(expected, 0.0);
            source
                .read_rows(first_row, row_count, &mut scratch)
                .map_err(StatisticsReadError::Source)?;
            if scratch.len() != expected {
                return Err(StatisticsReadError::Source(PipelineIoError::new(format!(
                    "source returned {} statistics samples; expected {expected}",
                    scratch.len()
                ))));
            }
            visitor(&scratch);
            first_row += row_count;
        }
        Ok(())
    });
    match result {
        Ok(statistics) => Ok(statistics),
        Err(StatisticsError::Develop(error)) => Err(PipelineError::Develop(error)),
        Err(StatisticsError::Source(StatisticsReadError::Cancelled)) => {
            Err(PipelineError::Cancelled)
        }
        Err(StatisticsError::Source(StatisticsReadError::Source(error))) => {
            Err(PipelineError::Source(error))
        }
    }
}

#[derive(Debug)]
enum StatisticsReadError {
    Cancelled,
    Source(PipelineIoError),
}

impl fmt::Display for StatisticsReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("cancelled"),
            Self::Source(error) => error.fmt(formatter),
        }
    }
}

#[derive(Default)]
struct TileBuffers {
    rgb: Vec<f32>,
    encoded: Vec<u8>,
}

struct TileJob {
    index: usize,
    first_row: u32,
    row_count: u32,
    buffers: TileBuffers,
}

struct CompletedTile {
    index: usize,
    first_row: u32,
    row_count: u32,
    buffers: TileBuffers,
}

enum WorkerEvent {
    Complete(CompletedTile),
    Stopped {
        buffers: TileBuffers,
        error: Option<PipelineError>,
    },
}

struct ProducerSummary {
    scheduled_tiles: usize,
    unused_buffers: Option<TileBuffers>,
    error: Option<PipelineError>,
}

impl ProducerSummary {
    const fn empty() -> Self {
        Self {
            scheduled_tiles: 0,
            unused_buffers: None,
            error: None,
        }
    }

    const fn finished(scheduled_tiles: usize) -> Self {
        Self {
            scheduled_tiles,
            unused_buffers: None,
            error: None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn producer_loop<Source, Cancellation>(
    source: &mut Source,
    height: u32,
    tile_rows: u32,
    row_samples: usize,
    credits: mpsc::Receiver<TileBuffers>,
    jobs: mpsc::SyncSender<TileJob>,
    summary: mpsc::SyncSender<ProducerSummary>,
    cancellation: &Cancellation,
    abort: &AtomicBool,
    in_flight: &AtomicUsize,
    peak_in_flight: &AtomicUsize,
) where
    Source: CacheRowSource,
    Cancellation: CancellationSignal,
{
    let mut scheduled_tiles = 0_usize;
    let mut first_row = 0_u32;
    let mut stopped_buffers = None;
    let mut error = None;
    while first_row < height {
        if cancellation.is_cancelled() {
            error = Some(PipelineError::Cancelled);
            break;
        }
        if abort.load(Ordering::Acquire) {
            break;
        }
        let mut buffers = match credits.recv() {
            Ok(buffers) => buffers,
            Err(_) => {
                error = Some(PipelineError::Coordination(
                    "tile credit channel closed".to_owned(),
                ));
                break;
            }
        };
        let current = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        update_peak(peak_in_flight, current);
        if cancellation.is_cancelled() || abort.load(Ordering::Acquire) {
            stopped_buffers = Some(buffers);
            if cancellation.is_cancelled() {
                error = Some(PipelineError::Cancelled);
            }
            break;
        }
        let row_count = tile_rows.min(height - first_row);
        let expected = match row_samples.checked_mul(row_count as usize) {
            Some(expected) => expected,
            None => {
                stopped_buffers = Some(buffers);
                error = Some(PipelineError::InvalidConfiguration(
                    "tile size overflows usize".to_owned(),
                ));
                break;
            }
        };
        buffers.rgb.resize(expected, 0.0);
        if let Err(source_error) = source.read_rows(first_row, row_count, &mut buffers.rgb) {
            stopped_buffers = Some(buffers);
            error = Some(PipelineError::Source(source_error));
            abort.store(true, Ordering::Release);
            break;
        }
        if buffers.rgb.len() != expected {
            let actual = buffers.rgb.len();
            stopped_buffers = Some(buffers);
            error = Some(PipelineError::Source(PipelineIoError::new(format!(
                "source returned {actual} tile samples; expected {expected}"
            ))));
            abort.store(true, Ordering::Release);
            break;
        }
        if cancellation.is_cancelled() || abort.load(Ordering::Acquire) {
            stopped_buffers = Some(buffers);
            if cancellation.is_cancelled() {
                error = Some(PipelineError::Cancelled);
            }
            break;
        }
        let job = TileJob {
            index: scheduled_tiles,
            first_row,
            row_count,
            buffers,
        };
        if let Err(send_error) = jobs.send(job) {
            stopped_buffers = Some(send_error.0.buffers);
            error = Some(PipelineError::Coordination(
                "tile worker queue closed".to_owned(),
            ));
            abort.store(true, Ordering::Release);
            break;
        }
        scheduled_tiles += 1;
        first_row += row_count;
    }
    let _ = summary.send(ProducerSummary {
        scheduled_tiles,
        unused_buffers: stopped_buffers,
        error,
    });
    // Publish the final scheduled count before closing the queue. This keeps
    // a very fast last worker from making the event channel appear abandoned
    // during the small producer-summary handoff window.
    drop(jobs);
}

#[allow(clippy::too_many_arguments)]
fn worker_loop<Cancellation>(
    jobs: Arc<Mutex<mpsc::Receiver<TileJob>>>,
    events: mpsc::SyncSender<WorkerEvent>,
    profile: &CreativeProfile,
    settings: DevelopSettings,
    baseline_exposure_ev: f64,
    statistics: Option<&Pv2012ImageStatistics>,
    cancellation: &Cancellation,
    abort: &AtomicBool,
) where
    Cancellation: CancellationSignal,
{
    loop {
        let job = {
            let receiver = jobs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            receiver.recv()
        };
        let Ok(mut job) = job else {
            return;
        };
        if cancellation.is_cancelled() || abort.load(Ordering::Acquire) {
            let _ = events.send(WorkerEvent::Stopped {
                buffers: job.buffers,
                error: None,
            });
            continue;
        }
        let result = render_one_tile(
            &mut job.buffers,
            profile,
            settings,
            baseline_exposure_ev,
            statistics,
        );
        if cancellation.is_cancelled() {
            let _ = events.send(WorkerEvent::Stopped {
                buffers: job.buffers,
                error: None,
            });
        } else if let Err(error) = result {
            abort.store(true, Ordering::Release);
            let _ = events.send(WorkerEvent::Stopped {
                buffers: job.buffers,
                error: Some(error),
            });
        } else {
            let _ = events.send(WorkerEvent::Complete(CompletedTile {
                index: job.index,
                first_row: job.first_row,
                row_count: job.row_count,
                buffers: job.buffers,
            }));
        }
    }
}

fn render_one_tile(
    buffers: &mut TileBuffers,
    profile: &CreativeProfile,
    settings: DevelopSettings,
    baseline_exposure_ev: f64,
    statistics: Option<&Pv2012ImageStatistics>,
) -> Result<(), PipelineError> {
    apply_pre_profile_in_place(&mut buffers.rgb, settings, baseline_exposure_ev, statistics)?;
    profile.apply_in_place(&mut buffers.rgb)?;
    apply_vibrance_in_place(&mut buffers.rgb, settings)?;
    linear_prophoto_to_srgb8(&buffers.rgb, &mut buffers.encoded)?;
    Ok(())
}

fn update_peak(peak: &AtomicUsize, value: usize) {
    let mut previous = peak.load(Ordering::Acquire);
    while value > previous {
        match peak.compare_exchange_weak(previous, value, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => previous = actual,
        }
    }
}

fn recycle_buffers(
    credits: &mpsc::SyncSender<TileBuffers>,
    in_flight: &AtomicUsize,
    buffers: TileBuffers,
) {
    in_flight.fetch_sub(1, Ordering::AcqRel);
    let _ = credits.send(buffers);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct MemorySource {
        width: u32,
        height: u32,
        pixels: Vec<f32>,
        statistics: Option<Pv2012ImageStatistics>,
        reads: Arc<AtomicUsize>,
        cancel_after_read: Option<(usize, Arc<RenderCancellation>)>,
    }

    impl CacheRowSource for MemorySource {
        fn dimensions(&self) -> [u32; 2] {
            [self.width, self.height]
        }

        fn read_rows(
            &mut self,
            first_row: u32,
            row_count: u32,
            destination: &mut Vec<f32>,
        ) -> Result<(), PipelineIoError> {
            let row_samples = self.width as usize * 3;
            let start = first_row as usize * row_samples;
            let end = start + row_count as usize * row_samples;
            destination.clear();
            destination.extend_from_slice(&self.pixels[start..end]);
            let reads = self.reads.fetch_add(1, Ordering::AcqRel) + 1;
            if let Some((threshold, token)) = &self.cancel_after_read {
                if reads >= *threshold {
                    token.cancel();
                }
            }
            Ok(())
        }

        fn cached_statistics(&self) -> Option<Pv2012ImageStatistics> {
            self.statistics
        }
    }

    #[derive(Default)]
    struct CollectSink {
        next_row: u32,
        bytes: Vec<u8>,
    }

    impl OrderedOutputSink for CollectSink {
        fn write_rows(
            &mut self,
            first_row: u32,
            row_count: u32,
            width: u32,
            rgb8: &[u8],
        ) -> Result<(), PipelineIoError> {
            if first_row != self.next_row {
                return Err(PipelineIoError::new("rows arrived out of order"));
            }
            if rgb8.len() != width as usize * row_count as usize * 3 {
                return Err(PipelineIoError::new("encoded tile has the wrong length"));
            }
            self.bytes.extend_from_slice(rgb8);
            self.next_row += row_count;
            Ok(())
        }
    }

    fn identity_profile() -> CreativeProfile {
        CreativeProfile::from_bytes(&identity_dcp(), None).expect("identity profile")
    }

    fn identity_dcp() -> Vec<u8> {
        const IFD_OFFSET: usize = 8;
        const ENTRY_COUNT: usize = 3;
        const DATA_OFFSET: usize = IFD_OFFSET + 2 + ENTRY_COUNT * 12 + 4;
        let mut data = vec![0_u8; DATA_OFFSET];
        data[0..4].copy_from_slice(b"II*\0");
        data[4..8].copy_from_slice(&(IFD_OFFSET as u32).to_le_bytes());
        data[IFD_OFFSET..IFD_OFFSET + 2].copy_from_slice(&(ENTRY_COUNT as u16).to_le_bytes());

        let dimensions_offset = data.len();
        for value in [2_u32, 2, 2] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        let look_offset = data.len();
        for _ in 0..8 {
            for value in [0.0_f32, 1.0, 1.0] {
                data.extend_from_slice(&value.to_le_bytes());
            }
        }
        let tone_offset = data.len();
        for value in [0.0_f32, 0.0, 1.0, 1.0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        write_ifd_entry(&mut data, 0, 50_981, 4, 3, dimensions_offset as u32);
        write_ifd_entry(&mut data, 1, 50_982, 11, 24, look_offset as u32);
        write_ifd_entry(&mut data, 2, 50_940, 11, 4, tone_offset as u32);
        data
    }

    fn write_ifd_entry(
        data: &mut [u8],
        index: usize,
        tag: u16,
        value_type: u16,
        count: u32,
        offset: u32,
    ) {
        let position = 10 + index * 12;
        data[position..position + 2].copy_from_slice(&tag.to_le_bytes());
        data[position + 2..position + 4].copy_from_slice(&value_type.to_le_bytes());
        data[position + 4..position + 8].copy_from_slice(&count.to_le_bytes());
        data[position + 8..position + 12].copy_from_slice(&offset.to_le_bytes());
    }

    fn generated_source(width: u32, height: u32) -> MemorySource {
        let mut state = 0x1234_5678_u32;
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 3);
        for _ in 0..pixels.capacity() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pixels.push((f64::from(state) / 4_294_967_295.0) as f32);
        }
        MemorySource {
            width,
            height,
            pixels,
            statistics: None,
            reads: Arc::new(AtomicUsize::new(0)),
            cancel_after_read: None,
        }
    }

    fn nontrivial_settings() -> DevelopSettings {
        DevelopSettings {
            exposure: 1.35,
            contrast: 37.25,
            highlights: -63.5,
            shadows: 81.25,
            whites: 72.0,
            blacks: -27.75,
            vibrance: 64.0,
            saturation: -37.5,
        }
    }

    #[test]
    fn one_and_many_workers_are_byte_exact_and_bounded() {
        let profile = identity_profile();
        let cancellation = RenderCancellation::default();
        let mut one_source = generated_source(37, 257);
        let mut many_source = generated_source(37, 257);
        let mut one_sink = CollectSink::default();
        let mut many_sink = CollectSink::default();
        let one = render_tiles(
            &mut one_source,
            &mut one_sink,
            &profile,
            nontrivial_settings(),
            TileRenderOptions::new(1, 64).unwrap(),
            &cancellation,
        )
        .unwrap();
        let many = render_tiles(
            &mut many_source,
            &mut many_sink,
            &profile,
            nontrivial_settings(),
            TileRenderOptions::new(4, 64).unwrap(),
            &cancellation,
        )
        .unwrap();
        assert_eq!(one_sink.bytes, many_sink.bytes);
        assert!(one.peak_in_flight <= one.max_in_flight_limit);
        assert!(many.peak_in_flight <= many.max_in_flight_limit);
        assert!(many.peak_reorder_tiles <= many.max_in_flight_limit);
        assert_eq!(many.tile_count, 5);
    }

    #[test]
    fn complete_pipeline_matches_python_fixture() {
        let row = [
            0.0,
            0.0,
            0.0,
            0.001,
            0.002,
            0.003,
            0.02,
            0.18,
            0.7,
            0.9,
            0.4,
            0.1,
            1.0,
            0.8,
            0.3,
            0.0,
            0.05,
            0.2,
            0.5,
            0.5,
            0.5,
            1.0,
            1.0,
            1.0,
            0.7,
            0.2,
            0.7,
            0.18,
            0.9,
            0.3,
            0.003_130_8,
            0.040_45,
            0.95,
            0.999,
            0.02,
            0.45,
        ];
        let pixels = row.repeat(64);
        let mut source = MemorySource {
            width: 12,
            height: 64,
            pixels,
            statistics: None,
            reads: Arc::new(AtomicUsize::new(0)),
            cancel_after_read: None,
        };
        let mut sink = CollectSink::default();
        render_tiles(
            &mut source,
            &mut sink,
            &identity_profile(),
            nontrivial_settings(),
            TileRenderOptions::new(3, 64).unwrap(),
            &RenderCancellation::default(),
        )
        .unwrap();
        let expected_row = [
            0, 0, 0, 2, 10, 13, 0, 129, 230, 255, 173, 135, 255, 236, 195, 0, 83, 151, 246, 246,
            246, 255, 255, 255, 255, 131, 245, 0, 255, 174, 0, 48, 223, 255, 0, 172,
        ];
        assert_eq!(sink.bytes, expected_row.repeat(64));
    }

    #[test]
    fn cancellation_stops_at_the_next_source_tile_boundary() {
        let cancellation = Arc::new(RenderCancellation::default());
        let mut source = generated_source(32, 640);
        source.cancel_after_read = Some((3, Arc::clone(&cancellation)));
        let reads = Arc::clone(&source.reads);
        let mut sink = CollectSink::default();
        let error = render_tiles(
            &mut source,
            &mut sink,
            &identity_profile(),
            DevelopSettings {
                exposure: -1.0,
                ..DevelopSettings::default()
            },
            TileRenderOptions::new(4, 64).unwrap(),
            cancellation.as_ref(),
        )
        .unwrap_err();
        assert!(matches!(error, PipelineError::Cancelled));
        assert_eq!(reads.load(Ordering::Acquire), 3);
        assert!(sink.next_row <= 2 * 64);
    }
}
