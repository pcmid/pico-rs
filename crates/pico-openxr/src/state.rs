//! 全局 OpenXR 句柄注册表与实例/会话/空间/Swapchain 生命周期状态管理。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use openxr_sys::platform::{VkGetInstanceProcAddr, VkInstance};
use openxr_sys::{
    Action, ActionSet, HandTrackerEXT, Handle, Instance, Path, ReferenceSpaceType,
    Result as XrResult, Session, SessionState, Space, Swapchain, Time,
};
use pico_ipc::shm::{Posef, TrackingShmReader};
use pico_ipc::time::MonotonicNs;

use crate::hand::HandTrackerState;
use crate::input::{
    ActionSetState, ActionStateDef, InteractionProfileKind, PathTable, SessionInputState,
    SuggestedBindingEntry,
};
use crate::ipc::RenderIpcPool;
use crate::vulkan::{
    ImportedSwapchainBacking, SessionVulkanContext, SessionVulkanSync, VulkanLibrary,
};

/// 本运行时唯一固定 HMD `XrSystemId`（非零）。
pub const PICO_HMD_SYSTEM_ID: u64 = 1;

/// 本运行时支持的全部 OpenXR 扩展清单（按标准名称与规范版本对齐 `openxr-sys`）。
#[derive(Clone, Copy, Debug)]
pub struct SupportedExtensionDesc {
    pub name: &'static str,
    pub spec_version: u32,
}

pub const SUPPORTED_EXTENSIONS: &[SupportedExtensionDesc] = &[
    SupportedExtensionDesc {
        name: "XR_KHR_vulkan_enable",
        spec_version: openxr_sys::KHR_vulkan_enable_SPEC_VERSION,
    },
    SupportedExtensionDesc {
        name: "XR_KHR_vulkan_enable2",
        spec_version: openxr_sys::KHR_vulkan_enable2_SPEC_VERSION,
    },
    SupportedExtensionDesc {
        name: "XR_KHR_convert_timespec_time",
        spec_version: openxr_sys::KHR_convert_timespec_time_SPEC_VERSION,
    },
    SupportedExtensionDesc {
        name: "XR_EXT_hand_tracking",
        spec_version: openxr_sys::EXT_hand_tracking_SPEC_VERSION,
    },
    SupportedExtensionDesc {
        name: "XR_EXT_eye_gaze_interaction",
        spec_version: openxr_sys::EXT_eye_gaze_interaction_SPEC_VERSION,
    },
    SupportedExtensionDesc {
        name: "XR_BD_controller_interaction",
        spec_version: openxr_sys::BD_controller_interaction_SPEC_VERSION,
    },
    SupportedExtensionDesc {
        name: "XR_MND_headless",
        spec_version: openxr_sys::MND_headless_SPEC_VERSION,
    },
];

/// 支持的 Swapchain Vulkan 格式列表。
pub const SUPPORTED_SWAPCHAIN_FORMATS: &[i64] = &[
    43,  // VK_FORMAT_R8G8B8A8_SRGB
    37,  // VK_FORMAT_R8G8B8A8_UNORM
    50,  // VK_FORMAT_B8G8R8A8_SRGB
    44,  // VK_FORMAT_B8G8R8A8_UNORM
    97,  // VK_FORMAT_R16G16B16A16_SFLOAT
    129, // VK_FORMAT_D24_UNORM_S8_UINT
    126, // VK_FORMAT_D32_SFLOAT
    130, // VK_FORMAT_D32_SFLOAT_S8_UINT
];

#[derive(Clone, Copy, Debug, Default)]
pub struct EnabledExtensions {
    pub khr_vulkan_enable: bool,
    pub khr_vulkan_enable2: bool,
    pub khr_convert_timespec_time: bool,
    pub ext_hand_tracking: bool,
    pub ext_eye_gaze_interaction: bool,
    pub bd_controller_interaction: bool,
    pub mnd_headless: bool,
}

impl EnabledExtensions {
    pub fn enable_by_name(&mut self, name: &str) -> Result<(), XrResult> {
        match name {
            "XR_KHR_vulkan_enable" => self.khr_vulkan_enable = true,
            "XR_KHR_vulkan_enable2" => self.khr_vulkan_enable2 = true,
            "XR_KHR_convert_timespec_time" => self.khr_convert_timespec_time = true,
            "XR_EXT_hand_tracking" => self.ext_hand_tracking = true,
            "XR_EXT_eye_gaze_interaction" => self.ext_eye_gaze_interaction = true,
            "XR_BD_controller_interaction" => self.bd_controller_interaction = true,
            "XR_MND_headless" => self.mnd_headless = true,
            _ => return Err(XrResult::ERROR_EXTENSION_NOT_PRESENT),
        }
        Ok(())
    }

    pub fn supports_profile(&self, profile: InteractionProfileKind) -> bool {
        match profile {
            InteractionProfileKind::Pico4Controller
            | InteractionProfileKind::PicoNeo3Controller => self.bd_controller_interaction,
            InteractionProfileKind::ExtEyeGaze => self.ext_eye_gaze_interaction,
            InteractionProfileKind::OculusTouch
            | InteractionProfileKind::ValveIndex
            | InteractionProfileKind::MicrosoftMotion
            | InteractionProfileKind::HtcVive
            | InteractionProfileKind::KhrSimple => true,
        }
    }
}

#[derive(Clone, Debug)]
pub enum QueuedEvent {
    SessionStateChanged {
        session: Session,
        state: SessionState,
        time: Time,
    },
    InteractionProfileChanged {
        session: Session,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum SpaceKind {
    Reference {
        reference_type: ReferenceSpaceType,
        pose_in_reference_space: Posef,
    },
    Action {
        action: Action,
        subaction_path: Path,
        pose_in_action_space: Posef,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct SpaceState {
    pub session_raw: u64,
    pub kind: SpaceKind,
}

pub struct SwapchainState {
    pub server_id: u64,
    pub session_raw: u64,
    pub width: u32,
    pub height: u32,
    pub array_size: u32,
    pub backing: ImportedSwapchainBacking,
}

pub const LOCATED_POSE_RING_CAPACITY: usize = 8;

pub struct SessionStateEntry {
    pub server_session_id: u64,
    pub state: SessionState,
    pub running: bool,
    pub exit_requested: bool,
    pub wait_frame_in_flight: bool,
    pub pending_waited_frames: u8,
    pub frame_begun: bool,
    pub next_frame_wake_ns: Option<MonotonicNs>,
    pub located_pose_history: VecDeque<(MonotonicNs, pico_ipc::shm::PoseFrameData)>,
    pub vulkan_ctx: Option<SessionVulkanContext>,
    pub vulkan_sync: Option<Arc<Mutex<SessionVulkanSync>>>,
    pub input: SessionInputState,
    pub spaces: Vec<u64>,
    pub swapchains: Vec<u64>,
    pub hand_trackers: Vec<u64>,
}

impl SessionStateEntry {
    pub fn record_located_pose(
        &mut self,
        display_time: MonotonicNs,
        frame: pico_ipc::shm::PoseFrameData,
    ) {
        if let Some(existing) = self
            .located_pose_history
            .iter_mut()
            .find(|(t, _)| *t == display_time)
        {
            existing.1 = frame;
            return;
        }
        if self.located_pose_history.len() >= LOCATED_POSE_RING_CAPACITY {
            self.located_pose_history.pop_front();
        }
        self.located_pose_history.push_back((display_time, frame));
    }

    pub fn find_located_pose(
        &self,
        display_time: MonotonicNs,
    ) -> Option<&pico_ipc::shm::PoseFrameData> {
        self.located_pose_history
            .iter()
            .rev()
            .find(|(t, _)| *t == display_time)
            .map(|(_, f)| f)
    }
}

pub struct InstanceCore {
    pub handle: Instance,
    pub runtime_name: String,
    pub recommended_eye_extent: (u32, u32),
    pub enabled_extensions: EnabledExtensions,
    pub system_queried: bool,
    pub vulkan_graphics_requirements_queried: bool,
    pub cached_vk_gipa: Option<VkGetInstanceProcAddr>,
    pub cached_vk_instance: Option<VkInstance>,
    pub system_vulkan_lib: Option<VulkanLibrary>,
    pub paths: PathTable,
    pub events: VecDeque<QueuedEvent>,
    pub sessions: HashMap<u64, SessionStateEntry>,
    pub spaces: HashMap<u64, SpaceState>,
    pub swapchains: HashMap<u64, SwapchainState>,
    pub action_sets: HashMap<u64, ActionSetState>,
    pub actions: HashMap<u64, ActionStateDef>,
    pub suggested_bindings: BTreeMap<InteractionProfileKind, Vec<SuggestedBindingEntry>>,
    pub hand_trackers: HashMap<u64, HandTrackerState>,
}

// SAFETY: `cached_vk_instance` 仅在主机 Vulkan 生命周期内作为不透明指针读取。
unsafe impl Send for InstanceCore {}

impl InstanceCore {
    pub fn push_session_state(&mut self, session: Session, state: SessionState) {
        let now = MonotonicNs::now();
        self.events.push_back(QueuedEvent::SessionStateChanged {
            session,
            state,
            time: Time::from_nanos(now.as_ns()),
        });
    }

    pub fn push_interaction_profile_changed(&mut self, session: Session) {
        self.events
            .push_back(QueuedEvent::InteractionProfileChanged { session });
    }

    /// 优先使用 `enable2` 传入的 `pfnGetInstanceProcAddr`，否则按需加载 `libvulkan.so.1`。
    pub fn resolve_vk_gipa(&mut self) -> Option<VkGetInstanceProcAddr> {
        if let Some(gipa) = self.cached_vk_gipa {
            return Some(gipa);
        }
        if self.system_vulkan_lib.is_none() {
            self.system_vulkan_lib = VulkanLibrary::open_system();
        }
        self.system_vulkan_lib.as_ref().map(|lib| lib.gipa)
    }

    pub fn any_session_has_attached_action_sets(&self) -> bool {
        self.sessions.values().any(|s| s.input.is_attached())
    }
}

pub struct InstanceEntry {
    pub shm: Arc<TrackingShmReader>,
    pub ipc: RenderIpcPool,
    pub core: Mutex<InstanceCore>,
}

static NEXT_HANDLE_ID: AtomicU64 = AtomicU64::new(1);

pub fn alloc_raw_handle() -> u64 {
    loop {
        let id = NEXT_HANDLE_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

#[derive(Default)]
pub struct RuntimeRegistry {
    instances: HashMap<u64, Arc<InstanceEntry>>,
    session_owner: HashMap<u64, u64>,
    space_owner: HashMap<u64, u64>,
    swapchain_owner: HashMap<u64, u64>,
    action_set_owner: HashMap<u64, u64>,
    action_owner: HashMap<u64, u64>,
    hand_tracker_owner: HashMap<u64, u64>,
}

impl RuntimeRegistry {
    pub fn alloc_raw_handle(&mut self) -> u64 {
        alloc_raw_handle()
    }

    pub fn insert_instance(&mut self, raw: u64, entry: Arc<InstanceEntry>) {
        self.instances.insert(raw, entry);
    }

    pub fn get_instance(&self, instance: Instance) -> Result<Arc<InstanceEntry>, XrResult> {
        if instance == Instance::NULL {
            return Err(XrResult::ERROR_HANDLE_INVALID);
        }
        self.instances
            .get(&instance.into_raw())
            .cloned()
            .ok_or(XrResult::ERROR_HANDLE_INVALID)
    }

    pub fn register_session(&mut self, session_raw: u64, instance_raw: u64) {
        self.session_owner.insert(session_raw, instance_raw);
    }

    pub fn unregister_session(&mut self, session_raw: u64) {
        self.session_owner.remove(&session_raw);
    }

    pub fn instance_for_session(&self, session: Session) -> Result<Arc<InstanceEntry>, XrResult> {
        if session == Session::NULL {
            return Err(XrResult::ERROR_HANDLE_INVALID);
        }
        let &inst_raw = self
            .session_owner
            .get(&session.into_raw())
            .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
        self.instances
            .get(&inst_raw)
            .cloned()
            .ok_or(XrResult::ERROR_HANDLE_INVALID)
    }

    pub fn register_space(&mut self, space_raw: u64, instance_raw: u64) {
        self.space_owner.insert(space_raw, instance_raw);
    }

    pub fn unregister_space(&mut self, space_raw: u64) {
        self.space_owner.remove(&space_raw);
    }

    pub fn instance_for_space(&self, space: Space) -> Result<Arc<InstanceEntry>, XrResult> {
        if space == Space::NULL {
            return Err(XrResult::ERROR_HANDLE_INVALID);
        }
        let &inst_raw = self
            .space_owner
            .get(&space.into_raw())
            .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
        self.instances
            .get(&inst_raw)
            .cloned()
            .ok_or(XrResult::ERROR_HANDLE_INVALID)
    }

    pub fn register_swapchain(&mut self, swapchain_raw: u64, instance_raw: u64) {
        self.swapchain_owner.insert(swapchain_raw, instance_raw);
    }

    pub fn unregister_swapchain(&mut self, swapchain_raw: u64) {
        self.swapchain_owner.remove(&swapchain_raw);
    }

    pub fn instance_for_swapchain(
        &self,
        swapchain: Swapchain,
    ) -> Result<Arc<InstanceEntry>, XrResult> {
        if swapchain == Swapchain::NULL {
            return Err(XrResult::ERROR_HANDLE_INVALID);
        }
        let &inst_raw = self
            .swapchain_owner
            .get(&swapchain.into_raw())
            .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
        self.instances
            .get(&inst_raw)
            .cloned()
            .ok_or(XrResult::ERROR_HANDLE_INVALID)
    }

    pub fn register_action_set(&mut self, set_raw: u64, instance_raw: u64) {
        self.action_set_owner.insert(set_raw, instance_raw);
    }

    pub fn unregister_action_set(&mut self, set_raw: u64) {
        self.action_set_owner.remove(&set_raw);
    }

    pub fn instance_for_action_set(
        &self,
        action_set: ActionSet,
    ) -> Result<Arc<InstanceEntry>, XrResult> {
        if action_set == ActionSet::NULL {
            return Err(XrResult::ERROR_HANDLE_INVALID);
        }
        let &inst_raw = self
            .action_set_owner
            .get(&action_set.into_raw())
            .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
        self.instances
            .get(&inst_raw)
            .cloned()
            .ok_or(XrResult::ERROR_HANDLE_INVALID)
    }

    pub fn register_action(&mut self, action_raw: u64, instance_raw: u64) {
        self.action_owner.insert(action_raw, instance_raw);
    }

    pub fn unregister_action(&mut self, action_raw: u64) {
        self.action_owner.remove(&action_raw);
    }

    pub fn instance_for_action(&self, action: Action) -> Result<Arc<InstanceEntry>, XrResult> {
        if action == Action::NULL {
            return Err(XrResult::ERROR_HANDLE_INVALID);
        }
        let &inst_raw = self
            .action_owner
            .get(&action.into_raw())
            .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
        self.instances
            .get(&inst_raw)
            .cloned()
            .ok_or(XrResult::ERROR_HANDLE_INVALID)
    }

    pub fn register_hand_tracker(&mut self, tracker_raw: u64, instance_raw: u64) {
        self.hand_tracker_owner.insert(tracker_raw, instance_raw);
    }

    pub fn unregister_hand_tracker(&mut self, tracker_raw: u64) {
        self.hand_tracker_owner.remove(&tracker_raw);
    }

    pub fn instance_for_hand_tracker(
        &self,
        tracker: HandTrackerEXT,
    ) -> Result<Arc<InstanceEntry>, XrResult> {
        if tracker == HandTrackerEXT::NULL {
            return Err(XrResult::ERROR_HANDLE_INVALID);
        }
        let &inst_raw = self
            .hand_tracker_owner
            .get(&tracker.into_raw())
            .ok_or(XrResult::ERROR_HANDLE_INVALID)?;
        self.instances
            .get(&inst_raw)
            .cloned()
            .ok_or(XrResult::ERROR_HANDLE_INVALID)
    }

    pub fn remove_instance_cascade(&mut self, instance_raw: u64) -> Option<Arc<InstanceEntry>> {
        self.session_owner.retain(|_, owner| *owner != instance_raw);
        self.space_owner.retain(|_, owner| *owner != instance_raw);
        self.swapchain_owner
            .retain(|_, owner| *owner != instance_raw);
        self.action_set_owner
            .retain(|_, owner| *owner != instance_raw);
        self.action_owner.retain(|_, owner| *owner != instance_raw);
        self.hand_tracker_owner
            .retain(|_, owner| *owner != instance_raw);
        self.instances.remove(&instance_raw)
    }
}

static REGISTRY: OnceLock<Mutex<RuntimeRegistry>> = OnceLock::new();

pub fn global_registry() -> &'static Mutex<RuntimeRegistry> {
    REGISTRY.get_or_init(|| Mutex::new(RuntimeRegistry::default()))
}

pub fn lock_mutex<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
