use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// 数据面双向音频（上行麦克风采集与下行扬声器播放）及剪贴板的原子授权世代门禁。
#[derive(Debug)]
pub struct MediaSessionGate {
    authorized_gen: AtomicU64,
    next_gen: AtomicU64,
}

impl Default for MediaSessionGate {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaSessionGate {
    pub const fn new() -> Self {
        Self {
            authorized_gen: AtomicU64::new(0),
            next_gen: AtomicU64::new(1),
        }
    }

    pub fn grant(self: &Arc<Self>) -> MediaGrant {
        let mut generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        if generation == 0 {
            generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        }
        self.authorized_gen.store(generation, Ordering::Release);
        MediaGrant {
            gate: Arc::clone(self),
            generation,
        }
    }

    pub fn current_authorized_gen(&self) -> u64 {
        self.authorized_gen.load(Ordering::Acquire)
    }

    /// 数据面每帧强制校验：`frame_gen != 0 && frame_gen == authorized_gen`。
    pub fn is_frame_authorized(&self, frame_gen: u64) -> bool {
        frame_gen != 0 && frame_gen == self.authorized_gen.load(Ordering::Acquire)
    }
}

/// 仅在 `AuthorizedSession` 内持有的媒体授权守卫，`Drop` 时自动将当前世代清零。
#[derive(Debug)]
pub struct MediaGrant {
    gate: Arc<MediaSessionGate>,
    generation: u64,
}

impl MediaGrant {
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for MediaGrant {
    fn drop(&mut self) {
        let _ = self.gate.authorized_gen.compare_exchange(
            self.generation,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}
