use std::sync::Arc;

use ash::vk;

use super::pass::FramePreprocessPass;
use super::types::{PreprocessError, UploadedCpuImage};
use super::vulkan_helpers::{
    create_2d_layer_view, create_host_buffer, create_mip_bridge_texture, image_barrier,
};

impl FramePreprocessPass {
    /// 将当前预处理输出的 Y / UV 平面回读到 CPU（用于校验单测与色彩精度断言）。
    pub fn readback_planes_cpu(&mut self) -> Result<(Vec<u8>, Vec<u8>), PreprocessError> {
        let y_bytes = self.dst_y.width as usize
            * self.dst_y.height as usize
            * self.output_format.bytes_per_y_sample();
        let uv_bytes = self.dst_uv.width as usize
            * self.dst_uv.height as usize
            * self.output_format.bytes_per_uv_pair();
        let old_layout = self.planes_layout;
        let y_data = self.readback_single_plane(
            self.dst_y.image,
            self.dst_y.width,
            self.dst_y.height,
            y_bytes,
            old_layout,
        )?;
        let uv_data = self.readback_single_plane(
            self.dst_uv.image,
            self.dst_uv.width,
            self.dst_uv.height,
            uv_bytes,
            old_layout,
        )?;
        self.planes_layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        Ok((y_data, uv_data))
    }

    fn readback_single_plane(
        &mut self,
        image: vk::Image,
        width: u32,
        height: u32,
        byte_len: usize,
        old_layout: vk::ImageLayout,
    ) -> Result<Vec<u8>, PreprocessError> {
        let dev = self.ctx.device();
        let (buf, mem) = create_host_buffer(
            &self.ctx,
            byte_len as vk::DeviceSize,
            vk::BufferUsageFlags::TRANSFER_DST,
        )?;

        let copy_res = (|| -> Result<Vec<u8>, PreprocessError> {
            unsafe {
                dev.reset_fences(&[self.fence])
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetFences",
                        result,
                    })?;
                dev.reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetCommandBuffer",
                        result,
                    })?;
                dev.begin_command_buffer(
                    self.command_buffer,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|result| PreprocessError::VkCall {
                    op: "vkBeginCommandBuffer",
                    result,
                })?;

                if old_layout != vk::ImageLayout::TRANSFER_SRC_OPTIMAL {
                    let to_src = [image_barrier(
                        image,
                        vk::ImageAspectFlags::COLOR,
                        0,
                        old_layout,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::AccessFlags::SHADER_WRITE,
                        vk::AccessFlags::TRANSFER_READ,
                    )];
                    dev.cmd_pipeline_barrier(
                        self.command_buffer,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &to_src,
                    );
                }

                let region = [vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    },
                }];
                dev.cmd_copy_image_to_buffer(
                    self.command_buffer,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    buf,
                    &region,
                );
                dev.end_command_buffer(self.command_buffer)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkEndCommandBuffer",
                        result,
                    })?;

                let cbs = [self.command_buffer];
                let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
                self.ctx
                    .submit_graphics_compute(&submit, self.fence)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkQueueSubmit(readback)",
                        result,
                    })?;
                dev.wait_for_fences(&[self.fence], true, 5_000_000_000)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkWaitForFences(readback)",
                        result,
                    })?;

                let ptr = dev
                    .map_memory(
                        mem,
                        0,
                        byte_len as vk::DeviceSize,
                        vk::MemoryMapFlags::empty(),
                    )
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkMapMemory(readback)",
                        result,
                    })?;
                let slice = std::slice::from_raw_parts(ptr.cast::<u8>(), byte_len);
                let out = slice.to_vec();
                dev.unmap_memory(mem);
                Ok(out)
            }
        })();

        unsafe {
            dev.destroy_buffer(buf, None);
            dev.free_memory(mem, None);
        }
        copy_res
    }

    /// 将 CPU 侧 RGBA/BGRA 像素帧（如 `wl_shm` / PipeWire `SPA_DATA_MemFd` 兜底帧）上传为 GPU 纹理供预处理读取。
    pub fn upload_cpu_pixels(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        row_stride_bytes: u32,
        format: vk::Format,
    ) -> Result<UploadedCpuImage, PreprocessError> {
        let min_row = width.saturating_mul(4) as usize;
        let stride = (row_stride_bytes as usize).max(min_row);
        let needed_src = stride.saturating_mul(height as usize);
        if width == 0 || height == 0 || pixels.len() < needed_src {
            return Err(PreprocessError::InvalidParam(format!(
                "CPU pixel buffer too small: {width}x{height} stride={stride} len={}",
                pixels.len()
            )));
        }

        let dev = self.ctx.device();
        let packed_len = min_row * height as usize;
        let (staging_buf, staging_mem) = create_host_buffer(
            &self.ctx,
            packed_len as vk::DeviceSize,
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;

        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::SAMPLED,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let image = match unsafe { dev.create_image(&img_ci, None) } {
            Ok(im) => im,
            Err(result) => {
                unsafe {
                    dev.destroy_buffer(staging_buf, None);
                    dev.free_memory(staging_mem, None);
                }
                return Err(PreprocessError::VkCall {
                    op: "vkCreateImage(upload)",
                    result,
                });
            }
        };

        let reqs = unsafe { dev.get_image_memory_requirements(image) };
        let Some(mem_idx) = self
            .ctx
            .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| {
                self.ctx
                    .find_memory_type_index(reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            })
        else {
            unsafe {
                dev.destroy_image(image, None);
                dev.destroy_buffer(staging_buf, None);
                dev.free_memory(staging_mem, None);
            }
            return Err(PreprocessError::InvalidParam(
                "no compatible Vulkan memory type found for upload texture".to_owned(),
            ));
        };

        let alloc_ci = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_idx);
        let memory = match unsafe { dev.allocate_memory(&alloc_ci, None) } {
            Ok(m) => m,
            Err(result) => {
                unsafe {
                    dev.destroy_image(image, None);
                    dev.destroy_buffer(staging_buf, None);
                    dev.free_memory(staging_mem, None);
                }
                return Err(PreprocessError::VkCall {
                    op: "vkAllocateMemory(upload)",
                    result,
                });
            }
        };

        let upload_res = (|| -> Result<(), PreprocessError> {
            unsafe {
                dev.bind_image_memory(image, memory, 0).map_err(|result| {
                    PreprocessError::VkCall {
                        op: "vkBindImageMemory(upload)",
                        result,
                    }
                })?;
                let ptr = dev
                    .map_memory(
                        staging_mem,
                        0,
                        packed_len as vk::DeviceSize,
                        vk::MemoryMapFlags::empty(),
                    )
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkMapMemory(upload)",
                        result,
                    })?;
                let dst = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), packed_len);
                for row in 0..(height as usize) {
                    let src_off = row * stride;
                    let dst_off = row * min_row;
                    dst[dst_off..dst_off + min_row]
                        .copy_from_slice(&pixels[src_off..src_off + min_row]);
                }
                dev.unmap_memory(staging_mem);

                dev.reset_fences(&[self.fence])
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetFences",
                        result,
                    })?;
                dev.reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkResetCommandBuffer",
                        result,
                    })?;
                dev.begin_command_buffer(
                    self.command_buffer,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|result| PreprocessError::VkCall {
                    op: "vkBeginCommandBuffer",
                    result,
                })?;

                let to_dst = [image_barrier(
                    image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::TRANSFER_WRITE,
                )];
                dev.cmd_pipeline_barrier(
                    self.command_buffer,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_dst,
                );

                let region = [vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    },
                }];
                dev.cmd_copy_buffer_to_image(
                    self.command_buffer,
                    staging_buf,
                    image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &region,
                );

                let to_read = [image_barrier(
                    image,
                    vk::ImageAspectFlags::COLOR,
                    0,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                )];
                dev.cmd_pipeline_barrier(
                    self.command_buffer,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_read,
                );

                dev.end_command_buffer(self.command_buffer)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkEndCommandBuffer",
                        result,
                    })?;

                let cbs = [self.command_buffer];
                let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
                self.ctx
                    .submit_graphics_compute(&submit, self.fence)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkQueueSubmit(upload)",
                        result,
                    })?;
                dev.wait_for_fences(&[self.fence], true, 5_000_000_000)
                    .map_err(|result| PreprocessError::VkCall {
                        op: "vkWaitForFences(upload)",
                        result,
                    })?;
            }
            Ok(())
        })();

        unsafe {
            dev.destroy_buffer(staging_buf, None);
            dev.free_memory(staging_mem, None);
        }

        match upload_res {
            Ok(()) => match create_2d_layer_view(dev, image, format, 0) {
                Ok(view) => Ok(UploadedCpuImage {
                    ctx: Arc::clone(&self.ctx),
                    image,
                    memory,
                    view,
                    width,
                    height,
                    format,
                }),
                Err(err) => {
                    unsafe {
                        dev.destroy_image(image, None);
                        dev.free_memory(memory, None);
                    }
                    Err(err)
                }
            },
            Err(err) => {
                unsafe {
                    dev.destroy_image(image, None);
                    dev.free_memory(memory, None);
                }
                Err(err)
            }
        }
    }
    pub(super) fn ensure_mip_bridge(
        &mut self,
        width: u32,
        height: u32,
        mip_levels: u32,
        format: vk::Format,
    ) -> Result<(vk::Image, vk::ImageView), PreprocessError> {
        if let Some(existing) = self.mip_bridge.as_ref()
            && existing.width == width
            && existing.height == height
            && existing.mip_levels == mip_levels
            && existing.format == format
        {
            return Ok((existing.image, existing.view));
        }

        self.ctx.wait_graphics_compute_idle();
        if let Some(old) = self.mip_bridge.take() {
            old.destroy(self.ctx.device());
        }

        let created = create_mip_bridge_texture(&self.ctx, width, height, mip_levels, format)?;
        let res = (created.image, created.view);
        self.mip_bridge = Some(created);
        Ok(res)
    }
}
