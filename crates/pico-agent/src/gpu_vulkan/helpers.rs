use std::collections::BTreeSet;
use std::ptr;

use ash::vk;
use pico_ipc::control::VideoCodecCapability;

use super::context::GpuVulkanError;

pub(super) fn create_2d_layer_image_views(
    dev: &ash::Device,
    image: vk::Image,
    format: vk::Format,
    array_layers: u32,
) -> Result<Vec<vk::ImageView>, GpuVulkanError> {
    let mut views = Vec::with_capacity(array_layers as usize);
    for layer in 0..array_layers {
        let view_ci = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: layer,
                layer_count: 1,
            });
        match unsafe { dev.create_image_view(&view_ci, None) } {
            Ok(v) => views.push(v),
            Err(result) => {
                unsafe {
                    for v in views {
                        dev.destroy_image_view(v, None);
                    }
                }
                return Err(GpuVulkanError::VkCall {
                    op: "vkCreateImageView(cached_2d_layer)",
                    result,
                });
            }
        }
    }
    Ok(views)
}

pub(super) fn query_phys_device_uuid(
    instance: &ash::Instance,
    phys: vk::PhysicalDevice,
) -> [u8; 16] {
    let mut id_props = vk::PhysicalDeviceIDProperties::default();
    let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
    unsafe {
        instance.get_physical_device_properties2(phys, &mut props2);
    }
    id_props.device_uuid
}

pub(super) fn query_device_extension_names(
    instance: &ash::Instance,
    phys: vk::PhysicalDevice,
) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if let Ok(exts) = unsafe { instance.enumerate_device_extension_properties(phys) } {
        for ext in exts {
            if let Ok(cstr) = ext.extension_name_as_c_str()
                && let Ok(name) = cstr.to_str()
            {
                set.insert(name.to_owned());
            }
        }
    }
    set
}

pub fn map_xr_usage_to_vk_usage(xr_usage_flags: u64, format: u32) -> vk::ImageUsageFlags {
    let mut vk_usage = vk::ImageUsageFlags::TRANSFER_SRC
        | vk::ImageUsageFlags::TRANSFER_DST
        | vk::ImageUsageFlags::SAMPLED;
    let is_depth = matches!(format, 126 | 129 | 130);
    if is_depth || (xr_usage_flags & 0x02) != 0 {
        vk_usage |= vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT;
    } else {
        vk_usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
    }
    vk_usage
}

pub(super) fn sample_count_to_vk_flags(
    samples: u32,
) -> Result<vk::SampleCountFlags, GpuVulkanError> {
    match samples {
        1 => Ok(vk::SampleCountFlags::TYPE_1),
        2 => Ok(vk::SampleCountFlags::TYPE_2),
        4 => Ok(vk::SampleCountFlags::TYPE_4),
        8 => Ok(vk::SampleCountFlags::TYPE_8),
        16 => Ok(vk::SampleCountFlags::TYPE_16),
        other => Err(GpuVulkanError::Unsupported(format!(
            "unsupported Vulkan sample_count: {other}"
        ))),
    }
}

/// 针对单个 Vulkan Video 编码 Profile（H.264 8-bit / HEVC 8-bit Main / HEVC 10-bit Main10）
/// 调用 `vkGetPhysicalDeviceVideoCapabilitiesKHR` 及 `vkGetPhysicalDeviceVideoFormatPropertiesKHR`
/// 核验该 Profile 及其对应的 8-bit NV12 / 10-bit P010 SRC 与 DPB 图像格式真实可用，
/// 确保探测结论与 `VulkanVideoBackend::new` 严格一致。
pub(crate) fn probe_vk_video_encode_profile(
    vq_inst: &ash::khr::video_queue::Instance,
    phys: vk::PhysicalDevice,
    codec: VideoCodecCapability,
) -> bool {
    let (codec_op, bit_depth, expected_fmt) = match codec {
        VideoCodecCapability::H264 => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H264,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
        ),
        VideoCodecCapability::Hevc => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_8,
            vk::Format::G8_B8R8_2PLANE_420_UNORM,
        ),
        VideoCodecCapability::Hevc10Bit => (
            vk::VideoCodecOperationFlagsKHR::ENCODE_H265,
            vk::VideoComponentBitDepthFlagsKHR::TYPE_10,
            vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
        ),
    };

    const TUNING_CANDIDATES: [vk::VideoEncodeTuningModeKHR; 3] = [
        vk::VideoEncodeTuningModeKHR::ULTRA_LOW_LATENCY,
        vk::VideoEncodeTuningModeKHR::LOW_LATENCY,
        vk::VideoEncodeTuningModeKHR::DEFAULT,
    ];

    for tuning_mode in TUNING_CANDIDATES {
        let mut usage_info = vk::VideoEncodeUsageInfoKHR::default()
            .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
            .video_content_hints(vk::VideoEncodeContentFlagsKHR::DEFAULT)
            .tuning_mode(tuning_mode);

        let mut h264_prof = vk::VideoEncodeH264ProfileInfoKHR::default()
            .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN);
        let mut h265_prof = vk::VideoEncodeH265ProfileInfoKHR::default().std_profile_idc(
            if codec == VideoCodecCapability::Hevc10Bit {
                vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN_10
            } else {
                vk::native::StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN
            },
        );

        let mut profile = vk::VideoProfileInfoKHR::default()
            .video_codec_operation(codec_op)
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
            .luma_bit_depth(bit_depth)
            .chroma_bit_depth(bit_depth)
            .push_next(&mut usage_info);
        match codec {
            VideoCodecCapability::H264 => {
                profile = profile.push_next(&mut h264_prof);
            }
            VideoCodecCapability::Hevc | VideoCodecCapability::Hevc10Bit => {
                profile = profile.push_next(&mut h265_prof);
            }
        }

        let mut enc_caps = vk::VideoEncodeCapabilitiesKHR::default();
        let mut h264_caps = vk::VideoEncodeH264CapabilitiesKHR::default();
        let mut h265_caps = vk::VideoEncodeH265CapabilitiesKHR::default();
        let mut video_caps = vk::VideoCapabilitiesKHR::default().push_next(&mut enc_caps);
        match codec {
            VideoCodecCapability::H264 => {
                video_caps = video_caps.push_next(&mut h264_caps);
            }
            VideoCodecCapability::Hevc | VideoCodecCapability::Hevc10Bit => {
                video_caps = video_caps.push_next(&mut h265_caps);
            }
        }

        // SAFETY: `phys` 与 `profile` / `video_caps` 指针在本次调用期间有效且 pNext 链完整。
        let cap_rc = unsafe {
            (vq_inst.fp().get_physical_device_video_capabilities_khr)(
                phys,
                &profile,
                &mut video_caps,
            )
        };
        if cap_rc != vk::Result::SUCCESS {
            continue;
        }

        // 同时核验 SRC 与 DPB 图像格式，确保与 `VulkanVideoBackend::new` 真实可用能力严格一致。
        let profiles_slice = [profile];
        let mut formats_ok = true;
        for usage in [
            vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR,
            vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
        ] {
            let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(&profiles_slice);
            let fmt_info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
                .image_usage(usage)
                .push_next(&mut profile_list);
            let mut count = 0u32;
            let rc1 = unsafe {
                (vq_inst.fp().get_physical_device_video_format_properties_khr)(
                    phys,
                    &fmt_info,
                    &mut count,
                    ptr::null_mut(),
                )
            };
            if rc1 != vk::Result::SUCCESS || count == 0 {
                formats_ok = false;
                break;
            }
            let mut props = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
            let rc2 = unsafe {
                (vq_inst.fp().get_physical_device_video_format_properties_khr)(
                    phys,
                    &fmt_info,
                    &mut count,
                    props.as_mut_ptr(),
                )
            };
            if rc2 != vk::Result::SUCCESS || !props.iter().any(|p| p.format == expected_fmt) {
                formats_ok = false;
                break;
            }
        }
        if formats_ok {
            return true;
        }
    }

    false
}
