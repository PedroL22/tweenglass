// SPDX-License-Identifier: GPL-3.0-or-later
//! Scaling/sharpening filters as fullscreen fragment passes on the presenting
//! GPU (the GL versions ran on the iGPU and cost 60–95 ms per 1440p frame
//! under KWin's load, mostly uploads/downloads). Shaders are generated from
//! tools/phase0/filters.py by shaders/gen.py.
//!
//! pass 1: source -> target size, letterboxed (black bars drawn by the shader)
//! pass 2 (fsr, bcas): sharpening at target size, from an intermediate image

use anyhow::{anyhow, bail, Context, Result};
use ash::vk;

pub const FILTERS: &[&str] = &["off", "fsr", "sgsr", "bcas", "bicubic", "sharp_bilinear", "integer", "nearest"];

fn spirv(name: &str) -> Result<&'static [u8]> {
    Ok(match name {
        "fullscreen.vert" => include_bytes!("../shaders/fullscreen.vert.spv"),
        "fsr_0" => include_bytes!("../shaders/fsr_0.frag.spv"),
        "fsr_1" => include_bytes!("../shaders/fsr_1.frag.spv"),
        "bcas_0" => include_bytes!("../shaders/bcas_0.frag.spv"),
        "bcas_1" => include_bytes!("../shaders/bcas_1.frag.spv"),
        "sgsr_0" => include_bytes!("../shaders/sgsr_0.frag.spv"),
        "bicubic_0" => include_bytes!("../shaders/bicubic_0.frag.spv"),
        "sharp_bilinear_0" => include_bytes!("../shaders/sharp_bilinear_0.frag.spv"),
        "integer_0" => include_bytes!("../shaders/integer_0.frag.spv"),
        "nearest_0" => include_bytes!("../shaders/nearest_0.frag.spv"),
        other => bail!("no shader {other}"),
    })
}

/// Number of passes for a filter (0 = plain blit).
pub fn pass_count(filter: &str) -> usize {
    match filter {
        "off" => 0,
        "fsr" | "bcas" => 2,
        _ => 1,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Params {
    pub in_w: f32,
    pub in_h: f32,
    pub out_w: f32,
    pub out_h: f32,
    pub sharpness: f32,
}

/// An image the first pass renders into when there is a second pass.
struct Intermediate {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    extent: vk::Extent2D,
}

pub struct FilterChain {
    pub name: String,
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipelines: Vec<vk::Pipeline>,
    sampler: vk::Sampler,
    pool: vk::DescriptorPool,
    sets: Vec<vk::DescriptorSet>,
    intermediate: Option<Intermediate>,
    format: vk::Format,
}

fn module(device: &ash::Device, bytes: &[u8]) -> Result<vk::ShaderModule> {
    let code = ash::util::read_spv(&mut std::io::Cursor::new(bytes)).context("read SPIR-V")?;
    Ok(unsafe { device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)? })
}

impl FilterChain {
    pub fn new(device: &ash::Device, filter: &str, format: vk::Format) -> Result<Self> {
        let passes = pass_count(filter);
        if passes == 0 {
            bail!("filter {filter} has no shader passes");
        }
        unsafe {
            let binding = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            let set_layout =
                device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)?;
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)
                .size(std::mem::size_of::<Params>() as u32)];
            let set_layouts = [set_layout];
            let layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts).push_constant_ranges(&push),
                None,
            )?;
            let vert = module(device, spirv("fullscreen.vert")?)?;
            let mut pipelines = Vec::new();
            for n in 0..passes {
                let frag = module(device, spirv(&format!("{filter}_{n}"))?)?;
                let stages = [
                    vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vert).name(c"main"),
                    vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(frag).name(c"main"),
                ];
                let vin = vk::PipelineVertexInputStateCreateInfo::default();
                let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
                let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
                let rs = vk::PipelineRasterizationStateCreateInfo::default()
                    .polygon_mode(vk::PolygonMode::FILL)
                    .cull_mode(vk::CullModeFlags::NONE)
                    .line_width(1.0);
                let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
                let blend_att = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
                let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
                let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
                let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
                let formats = [format];
                let mut rendering = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);
                let info = vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vin)
                    .input_assembly_state(&ia)
                    .viewport_state(&vp)
                    .rasterization_state(&rs)
                    .multisample_state(&ms)
                    .color_blend_state(&blend)
                    .dynamic_state(&dynamic)
                    .layout(layout)
                    .push_next(&mut rendering);
                let p = device
                    .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                    .map_err(|(_, e)| anyhow!("create {filter} pass {n} pipeline: {e}"))?[0];
                device.destroy_shader_module(frag, None);
                pipelines.push(p);
            }
            device.destroy_shader_module(vert, None);
            // The shaders fetch texel centres themselves (and filter by hand).
            let sampler = device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::NEAREST)
                    .min_filter(vk::Filter::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let sizes = [vk::DescriptorPoolSize::default().ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).descriptor_count(passes as u32)];
            let pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default().max_sets(passes as u32).pool_sizes(&sizes),
                None,
            )?;
            let layouts = vec![set_layout; passes];
            let sets = device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&layouts))?;
            Ok(Self {
                name: filter.to_string(),
                device: device.clone(),
                set_layout,
                layout,
                pipelines,
                sampler,
                pool,
                sets,
                intermediate: None,
                format,
            })
        }
    }

    fn ensure_intermediate(&mut self, mem: &vk::PhysicalDeviceMemoryProperties, extent: vk::Extent2D) -> Result<()> {
        if self.pipelines.len() < 2 || self.intermediate.as_ref().is_some_and(|i| i.extent == extent) {
            return Ok(());
        }
        self.destroy_intermediate();
        unsafe {
            let d = &self.device;
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(self.format)
                    .extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED),
                None,
            )?;
            let req = d.get_image_memory_requirements(image);
            let ty = (0..mem.memory_type_count)
                .find(|&i| {
                    req.memory_type_bits & (1 << i) != 0
                        && mem.memory_types[i as usize].property_flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                })
                .ok_or_else(|| anyhow!("no device-local memory"))?;
            let memory = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)?;
            d.bind_image_memory(image, memory, 0)?;
            let view = view(d, image, self.format)?;
            self.intermediate = Some(Intermediate { image, memory, view, extent });
        }
        Ok(())
    }

    fn destroy_intermediate(&mut self) {
        if let Some(i) = self.intermediate.take() {
            unsafe {
                self.device.destroy_image_view(i.view, None);
                self.device.destroy_image(i.image, None);
                self.device.free_memory(i.memory, None);
            }
        }
    }

    /// Record the passes: `src` (in SHADER_READ_ONLY_OPTIMAL) -> `dst` (left in
    /// COLOR_ATTACHMENT_OPTIMAL). The caller transitions both around this.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        mem: &vk::PhysicalDeviceMemoryProperties,
        cmd: vk::CommandBuffer,
        src_view: vk::ImageView,
        src_size: (u32, u32),
        dst_image: vk::Image,
        dst_view: vk::ImageView,
        extent: vk::Extent2D,
        sharpness: f32,
    ) -> Result<()> {
        self.ensure_intermediate(mem, extent)?;
        let d = self.device.clone();
        let full = vk::Rect2D { offset: vk::Offset2D::default(), extent };
        let viewport = vk::Viewport { x: 0.0, y: 0.0, width: extent.width as f32, height: extent.height as f32, min_depth: 0.0, max_depth: 1.0 };
        let passes = self.pipelines.len();
        unsafe {
            for n in 0..passes {
                let last = n + 1 == passes;
                let (input_view, in_size) = if n == 0 {
                    (src_view, src_size)
                } else {
                    (self.intermediate.as_ref().unwrap().view, (extent.width, extent.height))
                };
                let (target, target_view) = if last {
                    (dst_image, dst_view)
                } else {
                    let i = self.intermediate.as_ref().unwrap();
                    (i.image, i.view)
                };
                let info = [vk::DescriptorImageInfo::default()
                    .sampler(self.sampler)
                    .image_view(input_view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                d.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(self.sets[n])
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&info)],
                    &[],
                );
                image_barrier(&d, cmd, target, vk::ImageLayout::UNDEFINED, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::AccessFlags::empty(), vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
                let att = [vk::RenderingAttachmentInfo::default()
                    .image_view(target_view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::DONT_CARE) // every pixel is written (bars included)
                    .store_op(vk::AttachmentStoreOp::STORE)];
                d.cmd_begin_rendering(cmd, &vk::RenderingInfo::default().render_area(full).layer_count(1).color_attachments(&att));
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipelines[n]);
                d.cmd_set_viewport(cmd, 0, &[viewport]);
                d.cmd_set_scissor(cmd, 0, &[full]);
                d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[self.sets[n]], &[]);
                let params = Params {
                    in_w: in_size.0 as f32,
                    in_h: in_size.1 as f32,
                    out_w: extent.width as f32,
                    out_h: extent.height as f32,
                    sharpness,
                };
                let bytes = std::slice::from_raw_parts(&params as *const Params as *const u8, std::mem::size_of::<Params>());
                d.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::FRAGMENT, 0, bytes);
                d.cmd_draw(cmd, 3, 1, 0, 0);
                d.cmd_end_rendering(cmd);
                if !last {
                    image_barrier(&d, cmd, target, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::SHADER_READ);
                }
            }
        }
        Ok(())
    }
}

impl Drop for FilterChain {
    fn drop(&mut self) {
        self.destroy_intermediate();
        unsafe {
            let d = &self.device;
            for p in self.pipelines.drain(..) {
                d.destroy_pipeline(p, None);
            }
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

pub fn view(device: &ash::Device, image: vk::Image, format: vk::Format) -> Result<vk::ImageView> {
    Ok(unsafe {
        device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
            None,
        )?
    })
}

pub fn image_barrier(
    d: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    from: vk::ImageLayout,
    to: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) {
    let b = vk::ImageMemoryBarrier::default()
        .old_layout(from)
        .new_layout(to)
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1));
    unsafe {
        d.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[], &[], &[b]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_filter_has_its_shaders() {
        for f in FILTERS {
            for n in 0..pass_count(f) {
                assert!(spirv(&format!("{f}_{n}")).is_ok(), "{f}_{n}");
            }
        }
        assert_eq!(pass_count("off"), 0);
        assert_eq!(pass_count("fsr"), 2);
        assert_eq!(pass_count("sgsr"), 1);
    }
}
