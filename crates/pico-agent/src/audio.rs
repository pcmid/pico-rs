mod bridge;
mod pipeline;
mod pipewire_backend;
mod pipewire_worker;
mod routing;

const LOG_TARGET: &str = module_path!();

pub use bridge::{AudioBridge, AudioBridgeStats, AudioGateDecision};
pub use pipeline::{
    AUDIO_BITS_PER_SAMPLE, AUDIO_BYTES_PER_SAMPLE, AUDIO_CHANNELS, AUDIO_FRAME_STRIDE_BYTES,
    AUDIO_PCM_10MS_BYTES, AUDIO_PCM_10MS_FRAMES, AUDIO_SAMPLE_RATE_HZ, AudioError,
    DEFAULT_SILENCE_HANGOVER_FRAMES, DEFAULT_SILENCE_PEAK_THRESHOLD_I16, DownlinkAudioPipeline,
    DownlinkCaptureMode, DownlinkPipelineStats, PCM_FRAME_BYTES_10MS,
    PIPEWIRE_VIRTUAL_MIC_NODE_DESC, PIPEWIRE_VIRTUAL_MIC_NODE_NAME,
    PIPEWIRE_VIRTUAL_SINK_NODE_DESC, PIPEWIRE_VIRTUAL_SINK_NODE_NAME, PcmAudioFormat, PcmFrame10ms,
    PcmFrameChunker, SilenceGate, SilenceGateDecision,
};
pub use pipewire_backend::PipeWireAudioBackend;
pub use routing::{
    AudioIoBackend, HmdMetadataAction, HmdRoutePhase, HmdRouteTracker, QuitFlushDecision,
    RestoreFlushTracker, build_pipewire_48khz_s16le_pod, fill_pcm_from_ring_nonblocking,
    probe_pipewire_runtime_available, push_rt_pcm_slice_to_10ms_channel,
};

#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
use pipewire as pw;

#[cfg(test)]
use crate::media_gate::MediaSessionGate;

#[cfg(test)]
use self::pipewire_backend::{PwWorkerCommand, PwWorkerHandle, TestWorkerSpawner};

#[cfg(test)]
mod tests;
