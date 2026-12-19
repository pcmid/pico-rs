use std::ptr;

use ash::vk;
use pico_agent::preprocess::{
    FramePreprocessPass, PreprocessInputSource, PreprocessSourceRect, PreprocessTextureViewDesc,
};
use pico_agent::runtime::RuntimeControlCommand;
use pico_agent::video_encoder::{
    VideoCodecProfile, VideoEncoderBackend, VideoEncoderConfig, VulkanVideoBackend,
};
use tokio::sync::{mpsc, oneshot};

use crate::bitstream_verifier::LocalBitstreamVerifierSink;

pub(crate) struct ClientVkUploadRig {
    device: ash::Device,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    cmd_bufs: Vec<vk::CommandBuffer>,
    staging_bufs: Vec<vk::Buffer>,
    staging_mems: Vec<vk::DeviceMemory>,
    cursor: usize,
    width: u32,
    height: u32,
}

impl ClientVkUploadRig {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        device: ash::Device,
        queue_family: u32,
        queue: vk::Queue,
        width: u32,
        height: u32,
        ring_len: usize,
    ) -> Self {
        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys) };
        let pool_ci = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { device.create_command_pool(&pool_ci, None) }
            .expect("client vkCreateCommandPool 失败");
        let alloc_ci = vk::CommandBufferAllocateInfo::default()
            .command_pool(cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(ring_len as u32);
        let cmd_bufs = unsafe { device.allocate_command_buffers(&alloc_ci) }
            .expect("client vkAllocateCommandBuffers 失败");

        let byte_size = u64::from(width) * u64::from(height) * 4;
        let mut staging_bufs = Vec::with_capacity(ring_len);
        let mut staging_mems = Vec::with_capacity(ring_len);
        for _ in 0..ring_len {
            let buf_ci = vk::BufferCreateInfo::default()
                .size(byte_size)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let buf = unsafe { device.create_buffer(&buf_ci, None) }.unwrap();
            let reqs = unsafe { device.get_buffer_memory_requirements(buf) };
            let mem_idx = (0..mem_props.memory_type_count)
                .find(|&i| {
                    (reqs.memory_type_bits & (1u32 << i)) != 0
                        && mem_props.memory_types[i as usize].property_flags.contains(
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )
                })
                .expect("未找到 HOST_VISIBLE 显存类型");
            let ai = vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(mem_idx);
            let mem = unsafe { device.allocate_memory(&ai, None) }.unwrap();
            unsafe { device.bind_buffer_memory(buf, mem, 0) }.unwrap();
            staging_bufs.push(buf);
            staging_mems.push(mem);
        }

        Self {
            device,
            queue,
            cmd_pool,
            cmd_bufs,
            staging_bufs,
            staging_mems,
            cursor: 0,
            width,
            height,
        }
    }

    /// 异步向客户端导入的 OpenXR Swapchain 图像提交四象限校验图渲染（绝不调用 `vkQueueWaitIdle`）。
    pub(crate) fn submit_async_pattern_render(&mut self, dst_image: vk::Image, rgba: &[u8]) {
        let idx = self.cursor % self.cmd_bufs.len();
        self.cursor += 1;
        let cb = self.cmd_bufs[idx];
        let buf = self.staging_bufs[idx];
        let mem = self.staging_mems[idx];

        unsafe {
            let mapped = self
                .device
                .map_memory(mem, 0, rgba.len() as u64, vk::MemoryMapFlags::empty())
                .unwrap();
            ptr::copy_nonoverlapping(rgba.as_ptr(), mapped.cast::<u8>(), rgba.len());
            self.device.unmap_memory(mem);

            self.device
                .reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())
                .unwrap();
            self.device
                .begin_command_buffer(
                    cb,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .unwrap();

            let to_dst = [vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)];
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_dst,
            );

            let region = [vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(0)
                .buffer_image_height(0)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_offset(vk::Offset3D::default())
                .image_extent(vk::Extent3D {
                    width: self.width,
                    height: self.height,
                    depth: 1,
                })];
            self.device.cmd_copy_buffer_to_image(
                cb,
                buf,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );

            let to_general = [vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(dst_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ)];
            self.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_general,
            );
            self.device.end_command_buffer(cb).unwrap();

            let cbs = [cb];
            let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
            self.device
                .queue_submit(self.queue, &submit, vk::Fence::null())
                .expect("客户端异步提交渲染命令失败");
        }
    }
}

impl Drop for ClientVkUploadRig {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.queue_wait_idle(self.queue);
            for (&b, &m) in self.staging_bufs.iter().zip(self.staging_mems.iter()) {
                self.device.destroy_buffer(b, None);
                self.device.free_memory(m, None);
            }
            self.device.destroy_command_pool(self.cmd_pool, None);
        }
    }
}

pub(crate) type OpenXrCodecVerifyResults = (
    Vec<(
        VideoCodecProfile,
        &'static str,
        LocalBitstreamVerifierSink,
        usize,
    )>,
    usize,
    usize,
);

pub(crate) fn spawn_openxr_zero_copy_consumer(
    mut frame_rx: mpsc::Receiver<pico_agent::openxr_ipc::SubmittedOpenXrFrame>,
    consumer_control_tx: mpsc::Sender<RuntimeControlCommand>,
    profiles: [(VideoCodecProfile, &'static str); 3],
    frames_per_codec: u32,
    dst_w: u32,
    dst_h: u32,
    all_consumed_tx: oneshot::Sender<()>,
) -> tokio::task::JoinHandle<OpenXrCodecVerifyResults> {
    let total_expected_frames = frames_per_codec as usize * profiles.len();
    tokio::task::spawn_blocking(move || {
        let mut results: Vec<(
            VideoCodecProfile,
            &'static str,
            LocalBitstreamVerifierSink,
            usize,
        )> = Vec::new();
        let mut deferred_released_total = 0usize;
        let mut sync_fd_received_total = 0usize;

        let mut active_codec_idx = 0usize;
        let mut active_codec_frames = 0u32;
        let mut preprocess_opt: Option<FramePreprocessPass> = None;
        let mut encoder_opt: Option<VulkanVideoBackend> = None;
        let mut sink = LocalBitstreamVerifierSink::new();

        for global_idx in 0..total_expected_frames {
            let submitted = frame_rx
                .blocking_recv()
                .unwrap_or_else(|| panic!("服务端未收到第 {global_idx} 帧 OpenXR 帧"));
            assert!(
                submitted.sync_fd.is_some(),
                "真实 Vulkan 客户端 xrEndFrame 必须经 SCM_RIGHTS 传入有效 SYNC_FD"
            );
            sync_fd_received_total += 1;

            let (sc_id, slot_idx, sc_images) = submitted
                .vulkan_slots
                .first()
                .expect("服务端必须持有真实 VulkanSwapchainImages 槽位");
            let slot_img = sc_images.slot_image(*slot_idx).expect("slot_index 越界");
            let server_ctx = sc_images.context().clone();
            let (profile, label) = profiles[active_codec_idx];

            if preprocess_opt.is_none() {
                preprocess_opt = Some(
                    FramePreprocessPass::new(
                        server_ctx.clone(),
                        dst_w,
                        dst_h,
                        profile.required_input_format(),
                    )
                    .expect("创建服务端 FramePreprocessPass 失败"),
                );
                let mut ecfg = VideoEncoderConfig::new(profile, dst_w, dst_h, 60, 6_000_000);
                ecfg.gop_size = 30;
                encoder_opt = Some(
                    VulkanVideoBackend::new(server_ctx.clone(), ecfg)
                        .expect("创建服务端 VulkanVideoBackend 失败"),
                );
            }

            let preprocess = preprocess_opt.as_mut().unwrap();
            let encoder = encoder_opt.as_mut().unwrap();
            let copy_target = encoder.prepare_input_target();

            let sess_id = submitted.session_id;
            let sc_id = *sc_id;
            let slot_idx = *slot_idx;
            let tx_rel = consumer_control_tx.clone();
            let mut callback_ran = false;

            preprocess
                .process_frame(
                    &PreprocessInputSource::Single {
                        source: PreprocessTextureViewDesc {
                            image: slot_img,
                            cached_view: sc_images.slot_image_view(slot_idx, 0),
                            format: vk::Format::from_raw(sc_images.format as i32),
                            array_layer: 0,
                            src_rect: PreprocessSourceRect::FULL,
                            current_layout: vk::ImageLayout::GENERAL,
                        },
                        swap_rb: false,
                        flip_y: false,
                    },
                    submitted.sync_fd,
                    Some(copy_target),
                    || {
                        // GPU 读取源图完成后立刻通知 DaemonCore 归还 Swapchain 槽位为 Free
                        let (r_tx, r_rx) = oneshot::channel();
                        tx_rel
                            .blocking_send(RuntimeControlCommand::CompleteOpenXrConsume {
                                session_id: sess_id,
                                swapchain_id: sc_id,
                                slot_index: slot_idx,
                                reply: r_tx,
                            })
                            .expect("发送 CompleteOpenXrConsume 失败");
                        r_rx.blocking_recv()
                            .expect("等待 CompleteOpenXrConsume 应答失败")
                            .expect("CompleteOpenXrConsume 归还槽位失败");
                        callback_ran = true;
                    },
                )
                .unwrap_or_else(|e| panic!("[{label}] GPU 预处理等待 SYNC_FD 失败: {e}"));
            assert!(callback_ran);
            deferred_released_total += 1;

            let pkt = encoder
                .encode_prepared_frame(submitted.display_time.as_ns())
                .unwrap_or_else(|e| panic!("[{label}] VulkanVideoBackend 编码失败: {e}"));
            sink.push(pkt);

            active_codec_frames += 1;
            if active_codec_frames == frames_per_codec {
                results.push((
                    profile,
                    label,
                    std::mem::take(&mut sink),
                    active_codec_frames as usize,
                ));
                preprocess_opt = None;
                encoder_opt = None;
                active_codec_idx += 1;
                active_codec_frames = 0;
            }
        }

        let _ = all_consumed_tx.send(());
        (results, sync_fd_received_total, deferred_released_total)
    })
}
