// SPDX-License-Identifier: GPL-3.0-or-later
//! The fps counter ("base / output") drawn into the presented frames, top-left.
//! The system monospace bold font (fontconfig), anti-aliased, digits 14 px
//! tall (the size settled on with the user), light text with a dark outline,
//! no box. A 5x7 bitmap font is the fallback when no font file is found.
//! Rasterised on the CPU only when the text changes, then alpha-blended over
//! the frame.

use crate::filter::{image_barrier, view};
use anyhow::{anyhow, Context, Result};
use ash::vk;

const SCALE: usize = 2;
const DIGIT_PX: f32 = 14.0; // height of a digit on screen
const ORIGIN: (f32, f32) = (18.0, 15.0); // px from the top-left corner
const TEXT_RGB: [u8; 3] = [0xe6, 0xe6, 0xe6];
const OUTLINE_ALPHA: u8 = 0xc0;

/// 5x7 glyphs, one byte per row, bit 4 = leftmost column.
fn glyph(c: char) -> [u8; 7] {
    match c {
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
        '3' => [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0c],
        '-' => [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
        'x' => [0x00, 0x00, 0x11, 0x0a, 0x04, 0x0a, 0x11],
        _ => [0; 7],
    }
}

/// The monospace bold font fontconfig picks (what GTK/Pango used for the old
/// counter), or $TWEENGLASS_HUD_FONT.
fn font() -> Option<&'static fontdue::Font> {
    static FONT: std::sync::OnceLock<Option<fontdue::Font>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        let path = std::env::var("TWEENGLASS_HUD_FONT").ok().or_else(|| {
            let out = std::process::Command::new("fc-match").args(["-f", "%{file}", "monospace:bold"]).output().ok()?;
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|p| !p.is_empty())
        })?;
        let bytes = std::fs::read(&path).ok()?;
        let f = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok();
        if f.is_some() {
            eprintln!("[renderer] fps counter font: {path}");
        }
        f
    })
    .as_ref()
}

/// Premultiplied RGBA pixels for `text`: anti-aliased with the system font when
/// there is one, else the bitmap font.
pub fn rasterize(text: &str) -> (usize, usize, Vec<u8>) {
    match font() {
        Some(f) => rasterize_font(f, text),
        None => rasterize_bitmap(text),
    }
}

fn rasterize_font(font: &fontdue::Font, text: &str) -> (usize, usize, Vec<u8>) {
    // Size the font so a digit is DIGIT_PX tall.
    let probe = font.metrics('0', 100.0).height.max(1) as f32;
    let px = DIGIT_PX * 100.0 / probe;
    let lm = font.horizontal_line_metrics(px);
    let ascent = lm.map_or(px, |l| l.ascent).ceil() as i32;
    let descent = lm.map_or(0.0, |l| -l.descent).ceil() as i32;
    let glyphs: Vec<(fontdue::Metrics, Vec<u8>)> = text.chars().map(|c| font.rasterize(c, px)).collect();
    let pad = 2usize; // room for the outline
    let w = (glyphs.iter().map(|(m, _)| m.advance_width).sum::<f32>().ceil() as usize + 2 * pad).max(1);
    let h = (ascent + descent) as usize + 2 * pad;
    let mut cov = vec![0f32; w * h];
    let mut pen = pad as f32;
    for (m, bmp) in &glyphs {
        let x0 = pen.round() as i32 + m.xmin;
        let y0 = pad as i32 + ascent - (m.height as i32 + m.ymin);
        for gy in 0..m.height {
            for gx in 0..m.width {
                let (x, y) = (x0 + gx as i32, y0 + gy as i32);
                if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                    let c = &mut cov[y as usize * w + x as usize];
                    *c = c.max(bmp[gy * m.width + gx] as f32 / 255.0);
                }
            }
        }
        pen += m.advance_width;
    }
    let mut px_out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let c = cov[y * w + x];
            // outline: the coverage grown by one pixel, in black
            let mut d = 0f32;
            for yy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for xx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    d = d.max(cov[yy * w + xx]);
                }
            }
            let o = d * OUTLINE_ALPHA as f32 / 255.0;
            let a = c + o * (1.0 - c);
            let i = (y * w + x) * 4;
            for k in 0..3 {
                px_out[i + k] = (TEXT_RGB[k] as f32 * c).round() as u8; // premultiplied, outline is black
            }
            px_out[i + 3] = (a * 255.0).round() as u8;
        }
    }
    (w, h, px_out)
}

/// Premultiplied RGBA pixels for `text` in the 5x7 bitmap font, with a 1-px outline (+1 px margin).
pub fn rasterize_bitmap(text: &str) -> (usize, usize, Vec<u8>) {
    let chars: Vec<char> = text.chars().collect();
    let (gw, gh) = (5 * SCALE, 7 * SCALE);
    let adv = gw + SCALE; // one scaled column of spacing
    let w = (chars.len() * adv).max(1) + 2;
    let h = gh + 2;
    let mut on = vec![false; w * h];
    for (i, c) in chars.iter().enumerate() {
        let g = glyph(*c);
        for (row, bits) in g.iter().enumerate() {
            for col in 0..5 {
                if bits & (0x10 >> col) != 0 {
                    for dy in 0..SCALE {
                        for dx in 0..SCALE {
                            let x = 1 + i * adv + col * SCALE + dx;
                            let y = 1 + row * SCALE + dy;
                            on[y * w + x] = true;
                        }
                    }
                }
            }
        }
    }
    let mut px = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            if on[y * w + x] {
                px[o..o + 3].copy_from_slice(&TEXT_RGB);
                px[o + 3] = 0xff;
            } else {
                let near = (y.saturating_sub(1)..=(y + 1).min(h - 1))
                    .any(|yy| (x.saturating_sub(1)..=(x + 1).min(w - 1)).any(|xx| on[yy * w + xx]));
                if near {
                    px[o + 3] = OUTLINE_ALPHA; // black, premultiplied
                }
            }
        }
    }
    (w, h, px)
}

pub struct Hud {
    device: ash::Device,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    texture: Option<Texture>,
    text: String,
    dirty: bool,
}

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    staging: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    size: (u32, u32),
}

fn shader(device: &ash::Device, bytes: &[u8]) -> Result<vk::ShaderModule> {
    let code = ash::util::read_spv(&mut std::io::Cursor::new(bytes)).context("read SPIR-V")?;
    Ok(unsafe { device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)? })
}

fn memory_type(mem: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> Result<u32> {
    (0..mem.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && mem.memory_types[i as usize].property_flags.contains(want))
        .ok_or_else(|| anyhow!("no memory type with {want:?}"))
}

impl Hud {
    pub fn new(device: &ash::Device, format: vk::Format) -> Result<Self> {
        unsafe {
            let binding = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            let set_layout = device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)?;
            let push = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX).size(24)];
            let sl = [set_layout];
            let layout = device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&sl).push_constant_ranges(&push), None)?;
            let vert = shader(device, include_bytes!("../shaders/hud.vert.spv"))?;
            let frag = shader(device, include_bytes!("../shaders/hud.frag.spv"))?;
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vert).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(frag).name(c"main"),
            ];
            let vin = vk::PipelineVertexInputStateCreateInfo::default();
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
            let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let rs = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
            // Premultiplied alpha over the frame.
            let blend_att = [vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::ONE)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD)
                .color_write_mask(vk::ColorComponentFlags::RGBA)];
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
            let pipeline = device
                .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                .map_err(|(_, e)| anyhow!("HUD pipeline: {e}"))?[0];
            device.destroy_shader_module(vert, None);
            device.destroy_shader_module(frag, None);
            let sampler = device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::NEAREST)
                    .min_filter(vk::Filter::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let sizes = [vk::DescriptorPoolSize::default().ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).descriptor_count(1)];
            let pool = device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None)?;
            let set = device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&sl))?[0];
            Ok(Self { device: device.clone(), set_layout, layout, pipeline, sampler, pool, set, texture: None, text: String::new(), dirty: false })
        }
    }

    pub fn set_text(&mut self, text: &str) {
        if text != self.text {
            self.text = text.to_string();
            self.dirty = true;
        }
    }

    /// Rasterise and stage the new text (call before recording; the previous
    /// frame's fence must have signalled).
    fn prepare(&mut self, mem: &vk::PhysicalDeviceMemoryProperties) -> Result<bool> {
        if !self.dirty {
            return Ok(false);
        }
        let (w, h, px) = rasterize(&self.text);
        let size = (w as u32, h as u32);
        let d = self.device.clone();
        unsafe {
            if self.texture.as_ref().is_none_or(|t| t.size != size) {
                self.destroy_texture();
                let image = d.create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(vk::Format::R8G8B8A8_UNORM)
                        .extent(vk::Extent3D { width: size.0, height: size.1, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED),
                    None,
                )?;
                let req = d.get_image_memory_requirements(image);
                let memory = d.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(memory_type(mem, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?),
                    None,
                )?;
                d.bind_image_memory(image, memory, 0)?;
                let view = view(&d, image, vk::Format::R8G8B8A8_UNORM)?;
                let staging = d.create_buffer(
                    &vk::BufferCreateInfo::default().size((w * h * 4) as u64).usage(vk::BufferUsageFlags::TRANSFER_SRC),
                    None,
                )?;
                let sreq = d.get_buffer_memory_requirements(staging);
                let staging_mem = d.allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(sreq.size).memory_type_index(memory_type(
                        mem,
                        sreq.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )?),
                    None,
                )?;
                d.bind_buffer_memory(staging, staging_mem, 0)?;
                let info = [vk::DescriptorImageInfo::default()
                    .sampler(self.sampler)
                    .image_view(view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                d.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(self.set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .image_info(&info)],
                    &[],
                );
                self.texture = Some(Texture { image, memory, view, staging, staging_mem, size });
            }
            let t = self.texture.as_ref().unwrap();
            let ptr = d.map_memory(t.staging_mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? as *mut u8;
            std::ptr::copy_nonoverlapping(px.as_ptr(), ptr, px.len());
            d.unmap_memory(t.staging_mem);
        }
        self.dirty = false;
        Ok(true)
    }

    /// Draw the counter over `dst` (in COLOR_ATTACHMENT_OPTIMAL; left there).
    pub fn record(
        &mut self,
        mem: &vk::PhysicalDeviceMemoryProperties,
        cmd: vk::CommandBuffer,
        dst_view: vk::ImageView,
        extent: vk::Extent2D,
    ) -> Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        let uploaded = self.prepare(mem)?;
        let Some(t) = self.texture.as_ref() else { return Ok(()) };
        let d = &self.device;
        unsafe {
            if uploaded {
                image_barrier(d, cmd, t.image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::SHADER_READ, vk::AccessFlags::TRANSFER_WRITE);
                let region = vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                    .image_extent(vk::Extent3D { width: t.size.0, height: t.size.1, depth: 1 });
                d.cmd_copy_buffer_to_image(cmd, t.staging, t.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
                image_barrier(d, cmd, t.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::SHADER_READ);
            }
            let full = vk::Rect2D { offset: vk::Offset2D::default(), extent };
            let att = [vk::RenderingAttachmentInfo::default()
                .image_view(dst_view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE)];
            d.cmd_begin_rendering(cmd, &vk::RenderingInfo::default().render_area(full).layer_count(1).color_attachments(&att));
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            d.cmd_set_viewport(cmd, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: extent.width as f32, height: extent.height as f32, min_depth: 0.0, max_depth: 1.0 }]);
            d.cmd_set_scissor(cmd, 0, &[full]);
            d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[self.set], &[]);
            let rect: [f32; 6] = [ORIGIN.0, ORIGIN.1, t.size.0 as f32, t.size.1 as f32, extent.width as f32, extent.height as f32];
            let bytes = std::slice::from_raw_parts(rect.as_ptr() as *const u8, 24);
            d.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::VERTEX, 0, bytes);
            d.cmd_draw(cmd, 4, 1, 0, 0);
            d.cmd_end_rendering(cmd);
        }
        Ok(())
    }

    fn destroy_texture(&mut self) {
        if let Some(t) = self.texture.take() {
            unsafe {
                self.device.destroy_image_view(t.view, None);
                self.device.destroy_image(t.image, None);
                self.device.free_memory(t.memory, None);
                self.device.destroy_buffer(t.staging, None);
                self.device.free_memory(t.staging_mem, None);
            }
        }
    }
}

impl Drop for Hud {
    fn drop(&mut self) {
        self.destroy_texture();
        unsafe {
            let d = &self.device;
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_are_14px_tall_with_outline() {
        let (w, h, px) = rasterize_bitmap("60 / 120");
        assert_eq!(h, 7 * SCALE + 2);
        assert_eq!(w, 8 * (5 * SCALE + SCALE) + 2);
        // some text pixels and some outline pixels, the rest transparent
        let alphas: Vec<u8> = px.chunks(4).map(|p| p[3]).collect();
        assert!(alphas.contains(&0xff) && alphas.contains(&OUTLINE_ALPHA) && alphas.contains(&0));
    }

    #[test]
    fn empty_text_rasterises_to_a_tiny_transparent_image() {
        let (_, _, px) = rasterize_bitmap("");
        assert!(px.chunks(4).all(|p| p[3] == 0));
        let (_, _, px) = rasterize("");
        assert!(px.chunks(4).all(|p| p[3] == 0));
    }

    #[test]
    fn system_font_digits_are_14px_tall() {
        let Some(f) = font() else { return }; // no fontconfig font here: the bitmap path is tested above
        let (w, h, px) = rasterize_font(f, "0");
        // rows with solid text (alpha from the glyph, not just the outline)
        let rows: Vec<usize> = (0..h).filter(|y| (0..w).any(|x| px[(y * w + x) * 4] > 0x80)).collect();
        let height = rows.last().unwrap() - rows.first().unwrap() + 1;
        assert!((13..=15).contains(&height), "digit height {height}");
        // anti-aliased: intermediate alpha values exist
        assert!(px.chunks(4).any(|p| p[3] > 0x20 && p[3] < 0xe0));
    }
}
