//! Vulkan renderer.
//!
//! Everything the terminal draws is a textured quad. All quads share one
//! atlas texture and one pipeline, so a full screen is a single draw call.

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use vulkano::{
    Validated, VulkanError, VulkanLibrary,
    buffer::{
        Buffer, BufferContents, BufferCreateInfo, BufferUsage, Subbuffer,
        allocator::{SubbufferAllocator, SubbufferAllocatorCreateInfo},
    },
    command_buffer::{
        AutoCommandBufferBuilder, BufferImageCopy, CommandBufferUsage, CopyBufferToImageInfo,
        PrimaryCommandBufferAbstract, RenderPassBeginInfo, SubpassBeginInfo, SubpassContents,
        allocator::StandardCommandBufferAllocator,
    },
    descriptor_set::{
        DescriptorSet, WriteDescriptorSet,
        allocator::StandardDescriptorSetAllocator,
        layout::{
            DescriptorSetLayout, DescriptorSetLayoutBinding, DescriptorSetLayoutCreateInfo,
            DescriptorType,
        },
    },
    device::{
        Device, DeviceCreateInfo, DeviceExtensions, Queue, QueueCreateInfo, QueueFlags,
        physical::PhysicalDeviceType,
    },
    format::Format,
    image::{
        Image, ImageAspects, ImageCreateInfo, ImageLayout, ImageSubresourceLayers, ImageType,
        ImageUsage,
        sampler::{Filter, Sampler, SamplerAddressMode, SamplerCreateInfo},
        view::ImageView,
    },
    instance::{Instance, InstanceCreateInfo},
    memory::allocator::{AllocationCreateInfo, MemoryTypeFilter, StandardMemoryAllocator},
    pipeline::{
        DynamicState, GraphicsPipeline, PipelineBindPoint, PipelineLayout,
        PipelineShaderStageCreateInfo,
        graphics::{
            GraphicsPipelineCreateInfo,
            color_blend::{AttachmentBlend, ColorBlendAttachmentState, ColorBlendState},
            input_assembly::InputAssemblyState,
            multisample::MultisampleState,
            rasterization::RasterizationState,
            vertex_input::{Vertex, VertexDefinition},
            viewport::{Viewport, ViewportState},
        },
        layout::{PipelineLayoutCreateInfo, PushConstantRange},
    },
    render_pass::{Framebuffer, FramebufferCreateInfo, RenderPass, Subpass},
    shader::{ShaderModule, ShaderModuleCreateInfo, ShaderStages, spirv::bytes_to_words},
    swapchain::{
        CompositeAlpha, PresentMode, Surface, SurfaceInfo, Swapchain, SwapchainCreateInfo,
        SwapchainPresentInfo, acquire_next_image,
    },
    sync::{self, GpuFuture},
};
use winit::window::Window;

use crate::frame::Frame;
use witty_font::{ATLAS_SIZE, Atlas, DirtyRect};

/// Staging buffer used to upload atlas regions in bands. Keeping this small
/// avoids allocating a second full-size atlas (64 MiB at 4096²).
const ATLAS_STAGING_BYTES: usize = 8 * 1024 * 1024;

/// Largest dirty atlas region copied inside the frame's own command buffer.
const INLINE_UPLOAD_BYTES: usize = 2 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, BufferContents, Vertex)]
struct TextVertex {
    #[format(R32G32_SFLOAT)]
    position: [f32; 2],
    #[format(R32G32_SFLOAT)]
    uv: [f32; 2],
    #[format(R32G32B32A32_SFLOAT)]
    color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, BufferContents)]
struct PushConstants {
    srgb: u32,
}

pub struct GpuRenderer {
    device: Arc<Device>,
    queue: Arc<Queue>,
    swapchain: Arc<Swapchain>,
    images: Vec<Arc<Image>>,
    render_pass: Arc<RenderPass>,
    framebuffers: Vec<Arc<Framebuffer>>,
    pipeline: Arc<GraphicsPipeline>,
    pipeline_layout: Arc<PipelineLayout>,
    descriptor_set: Arc<DescriptorSet>,
    viewport: Viewport,
    window: Arc<Window>,
    command_allocator: Arc<StandardCommandBufferAllocator>,
    vertex_allocator: SubbufferAllocator,
    vertices: Vec<TextVertex>,
    atlas_image: Arc<Image>,
    atlas_staging: Subbuffer<[u8]>,
    /// Per-frame staging for incremental atlas uploads. Its arenas are
    /// recycled once the frame that read them is done, so the copy can be
    /// recorded into the frame's command buffer without waiting for the GPU.
    upload_allocator: SubbufferAllocator,
    atlas_version: u64,
    atlas_dirty: Option<DirtyRect>,
    srgb: bool,
    recreate_swapchain: bool,
    previous_frame_end: Option<Box<dyn GpuFuture>>,
}

impl GpuRenderer {
    pub fn new(window: Arc<Window>, atlas: &Atlas) -> Result<Self> {
        let library = VulkanLibrary::new().map_err(|e| anyhow!("failed to load Vulkan: {e}"))?;
        let required_extensions = Surface::required_extensions(&*window)?;
        let instance = Instance::new(
            library,
            InstanceCreateInfo {
                enabled_extensions: required_extensions,
                ..Default::default()
            },
        )?;
        let surface = Surface::from_window(instance.clone(), window.clone())?;

        let device_extensions = DeviceExtensions {
            khr_swapchain: true,
            ..DeviceExtensions::empty()
        };

        let mut candidates: Vec<_> = instance.enumerate_physical_devices()?.collect();
        candidates.sort_by_key(|device| match device.properties().device_type {
            PhysicalDeviceType::DiscreteGpu => 0,
            PhysicalDeviceType::IntegratedGpu => 1,
            PhysicalDeviceType::VirtualGpu => 2,
            PhysicalDeviceType::Cpu => 3,
            _ => 4,
        });

        let mut selected = None;
        for physical_device in candidates {
            if !physical_device
                .supported_extensions()
                .contains(&device_extensions)
            {
                continue;
            }
            let queue_family = physical_device
                .queue_family_properties()
                .iter()
                .enumerate()
                .find_map(|(index, family)| {
                    if family.queue_flags.contains(QueueFlags::GRAPHICS)
                        && physical_device
                            .presentation_support(index as u32, &*window)
                            .unwrap_or(false)
                    {
                        Some(index as u32)
                    } else {
                        None
                    }
                });
            if let Some(queue_family_index) = queue_family {
                selected = Some((physical_device, queue_family_index));
                break;
            }
        }

        let (physical_device, queue_family_index) = selected
            .ok_or_else(|| anyhow!("no Vulkan device supports graphics and presentation"))?;

        let (device, mut queues) = Device::new(
            physical_device.clone(),
            DeviceCreateInfo {
                enabled_extensions: device_extensions,
                queue_create_infos: vec![QueueCreateInfo {
                    queue_family_index,
                    ..Default::default()
                }],
                ..Default::default()
            },
        )?;
        let queue = queues.next().ok_or_else(|| anyhow!("no Vulkan queue"))?;

        let capabilities =
            physical_device.surface_capabilities(&surface, SurfaceInfo::default())?;
        let formats = physical_device.surface_formats(&surface, SurfaceInfo::default())?;
        let present_modes =
            physical_device.surface_present_modes(&surface, SurfaceInfo::default())?;
        if formats.is_empty() {
            bail!("surface reports no formats");
        }

        let preferences = [
            Format::B8G8R8A8_UNORM,
            Format::R8G8B8A8_UNORM,
            Format::B8G8R8A8_SRGB,
            Format::R8G8B8A8_SRGB,
        ];
        let (image_format, image_color_space) = preferences
            .iter()
            .find_map(|preferred| {
                formats
                    .iter()
                    .find(|(format, _)| format == preferred)
                    .copied()
            })
            .unwrap_or(formats[0]);
        let srgb = matches!(
            image_format,
            Format::B8G8R8A8_SRGB | Format::R8G8B8A8_SRGB | Format::A8B8G8R8_SRGB_PACK32
        );

        let window_size = window.inner_size();
        let extent = [
            window_size
                .width
                .clamp(
                    capabilities.min_image_extent[0],
                    capabilities.max_image_extent[0],
                )
                .max(1),
            window_size
                .height
                .clamp(
                    capabilities.min_image_extent[1],
                    capabilities.max_image_extent[1],
                )
                .max(1),
        ];
        let composite_alpha = capabilities
            .supported_composite_alpha
            .into_iter()
            .find(|alpha| *alpha == CompositeAlpha::Opaque)
            .unwrap_or(CompositeAlpha::Opaque);
        let present_mode = if present_modes.contains(&PresentMode::Mailbox) {
            PresentMode::Mailbox
        } else {
            PresentMode::Fifo
        };
        let mut min_image_count = capabilities.min_image_count.max(2);
        if let Some(max) = capabilities.max_image_count {
            min_image_count = min_image_count.min(max);
        }

        let (swapchain, images) = Swapchain::new(
            device.clone(),
            surface,
            SwapchainCreateInfo {
                min_image_count,
                image_format,
                image_color_space,
                image_extent: extent,
                image_usage: ImageUsage::COLOR_ATTACHMENT,
                composite_alpha,
                present_mode,
                ..Default::default()
            },
        )?;

        let render_pass = vulkano::single_pass_renderpass!(
            device.clone(),
            attachments: {
                color: {
                    format: image_format,
                    samples: 1,
                    load_op: Clear,
                    store_op: Store,
                },
            },
            pass: {
                color: [color],
                depth_stencil: {},
            },
        )?;

        let framebuffers = make_framebuffers(&images, &render_pass)?;

        let vs_words = bytes_to_words(include_bytes!(concat!(env!("OUT_DIR"), "/text.vert.spv")))?;
        let fs_words = bytes_to_words(include_bytes!(concat!(env!("OUT_DIR"), "/text.frag.spv")))?;
        let vs_module = unsafe {
            ShaderModule::new(
                device.clone(),
                ShaderModuleCreateInfo::new(vs_words.as_ref()),
            )?
        };
        let fs_module = unsafe {
            ShaderModule::new(
                device.clone(),
                ShaderModuleCreateInfo::new(fs_words.as_ref()),
            )?
        };
        let vs = vs_module
            .entry_point("main")
            .ok_or_else(|| anyhow!("vertex shader has no main"))?;
        let fs = fs_module
            .entry_point("main")
            .ok_or_else(|| anyhow!("fragment shader has no main"))?;

        let vertex_input_state = TextVertex::per_vertex().definition(&vs)?;
        let stages = vec![
            PipelineShaderStageCreateInfo::new(vs),
            PipelineShaderStageCreateInfo::new(fs),
        ];

        let mut atlas_binding =
            DescriptorSetLayoutBinding::descriptor_type(DescriptorType::CombinedImageSampler);
        atlas_binding.stages = ShaderStages::FRAGMENT;
        let set_layout = DescriptorSetLayout::new(
            device.clone(),
            DescriptorSetLayoutCreateInfo {
                bindings: [(0, atlas_binding)].into_iter().collect(),
                ..Default::default()
            },
        )?;

        let pipeline_layout = PipelineLayout::new(
            device.clone(),
            PipelineLayoutCreateInfo {
                set_layouts: vec![set_layout.clone()],
                push_constant_ranges: vec![PushConstantRange {
                    stages: ShaderStages::FRAGMENT,
                    offset: 0,
                    size: 4,
                }],
                ..Default::default()
            },
        )?;

        let subpass = Subpass::from(render_pass.clone(), 0)
            .ok_or_else(|| anyhow!("missing render subpass"))?;
        let pipeline = GraphicsPipeline::new(
            device.clone(),
            None,
            GraphicsPipelineCreateInfo {
                stages: stages.into(),
                vertex_input_state: Some(vertex_input_state),
                input_assembly_state: Some(InputAssemblyState::default()),
                viewport_state: Some(ViewportState::default()),
                rasterization_state: Some(RasterizationState::default()),
                multisample_state: Some(MultisampleState::default()),
                color_blend_state: Some(ColorBlendState::with_attachment_states(
                    subpass.num_color_attachments(),
                    ColorBlendAttachmentState {
                        blend: Some(AttachmentBlend::alpha()),
                        ..Default::default()
                    },
                )),
                dynamic_state: [DynamicState::Viewport].into_iter().collect(),
                subpass: Some(subpass.into()),
                ..GraphicsPipelineCreateInfo::layout(pipeline_layout.clone())
            },
        )?;

        let memory_allocator = Arc::new(StandardMemoryAllocator::new_default(device.clone()));
        let command_allocator = Arc::new(StandardCommandBufferAllocator::new(
            device.clone(),
            Default::default(),
        ));
        let descriptor_allocator = Arc::new(StandardDescriptorSetAllocator::new(
            device.clone(),
            Default::default(),
        ));

        let atlas_image = Image::new(
            memory_allocator.clone(),
            ImageCreateInfo {
                image_type: ImageType::Dim2d,
                format: Format::R8G8B8A8_UNORM,
                extent: [ATLAS_SIZE, ATLAS_SIZE, 1],
                usage: ImageUsage::TRANSFER_DST | ImageUsage::SAMPLED,
                ..Default::default()
            },
            AllocationCreateInfo::default(),
        )?;

        let atlas_view = ImageView::new_default(atlas_image.clone())?;
        let sampler = Sampler::new(
            device.clone(),
            SamplerCreateInfo {
                mag_filter: Filter::Nearest,
                min_filter: Filter::Nearest,
                address_mode: [SamplerAddressMode::ClampToEdge; 3],
                ..Default::default()
            },
        )?;
        let descriptor_set = DescriptorSet::new(
            descriptor_allocator,
            set_layout,
            [WriteDescriptorSet::image_view_sampler(
                0, atlas_view, sampler,
            )],
            [],
        )?;

        let atlas_staging = Buffer::from_iter(
            memory_allocator.clone(),
            BufferCreateInfo {
                usage: BufferUsage::TRANSFER_SRC,
                ..Default::default()
            },
            AllocationCreateInfo {
                memory_type_filter: MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
                ..Default::default()
            },
            vec![0u8; ATLAS_STAGING_BYTES],
        )?;

        let viewport = Viewport {
            offset: [0.0, 0.0],
            extent: [extent[0] as f32, extent[1] as f32],
            depth_range: 0.0..=1.0,
        };

        let vertex_allocator = SubbufferAllocator::new(
            memory_allocator.clone(),
            SubbufferAllocatorCreateInfo {
                arena_size: 1024 * 1024,
                buffer_usage: BufferUsage::VERTEX_BUFFER,
                memory_type_filter: MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
                ..Default::default()
            },
        );

        let upload_allocator = SubbufferAllocator::new(
            memory_allocator.clone(),
            SubbufferAllocatorCreateInfo {
                arena_size: 4 * 1024 * 1024,
                buffer_usage: BufferUsage::TRANSFER_SRC,
                memory_type_filter: MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
                ..Default::default()
            },
        );

        let mut renderer = Self {
            device: device.clone(),
            queue,
            swapchain,
            images,
            render_pass,
            framebuffers,
            pipeline,
            pipeline_layout,
            descriptor_set,
            viewport,
            window,
            command_allocator,
            vertex_allocator,
            vertices: Vec::new(),
            atlas_image,
            atlas_staging,
            upload_allocator,
            atlas_version: 0,
            atlas_dirty: None,
            srgb,
            recreate_swapchain: false,
            previous_frame_end: Some(sync::now(device).boxed()),
        };
        renderer.upload_atlas(atlas)?;
        Ok(renderer)
    }

    /// Mark the swapchain as stale after a window resize.
    pub fn notify_resized(&mut self) {
        self.recreate_swapchain = true;
    }

    /// Drop the atlas upload cache. Call this after replacing the font atlas.
    pub fn reset_atlas(&mut self) {
        self.atlas_version = 0;
        self.atlas_dirty = None;
    }

    pub fn render(
        &mut self,
        frame: &Frame,
        atlas: &Atlas,
        atlas_dirty: Option<DirtyRect>,
    ) -> Result<()> {
        // Keep regions from frames that did not reach the upload (for example
        // while the swapchain is being recreated).
        if let Some(dirty) = atlas_dirty {
            self.atlas_dirty = Some(match self.atlas_dirty {
                Some(pending) => pending.union(dirty),
                None => dirty,
            });
        }

        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }

        if let Some(previous) = self.previous_frame_end.as_mut() {
            previous.cleanup_finished();
        }

        if self.recreate_swapchain && !self.recreate()? {
            return Ok(());
        }

        // Large regions (start-up, font change, atlas reset) still use the
        // blocking path; small incremental ones ride along with the frame.
        let inline_upload = self.pending_inline_upload(atlas);
        if inline_upload.is_none() {
            self.upload_atlas(atlas)?;
        }

        let (image_index, suboptimal, acquire_future) =
            match acquire_next_image(self.swapchain.clone(), None) {
                Ok(value) => value,
                Err(Validated::Error(VulkanError::OutOfDate)) => {
                    self.recreate_swapchain = true;
                    self.window.request_redraw();
                    return Ok(());
                }
                Err(Validated::Error(error)) => return Err(error.into()),
                Err(Validated::ValidationError(error)) => return Err(error.into()),
            };
        if suboptimal {
            self.recreate_swapchain = true;
        }

        self.vertices.clear();
        for quad in &frame.quads {
            push_quad(
                &mut self.vertices,
                quad,
                frame.width as f32,
                frame.height as f32,
            );
        }
        if let Some(trail) = &frame.trail {
            push_trail(
                &mut self.vertices,
                trail,
                frame.width as f32,
                frame.height as f32,
            );
        }
        let draw_count = self.vertices.len() as u32;
        if self.vertices.is_empty() {
            self.vertices.push(TextVertex {
                position: [0.0, 0.0],
                uv: [0.0, 0.0],
                color: [0.0; 4],
            });
        }

        // Suballocate from a reusable arena instead of creating a device buffer
        // every frame; arenas are recycled once their frame is done.
        let vertex_buffer = self
            .vertex_allocator
            .allocate_slice::<TextVertex>(self.vertices.len() as u64)?;
        vertex_buffer.write()?.copy_from_slice(&self.vertices);

        let mut builder = AutoCommandBufferBuilder::primary(
            self.command_allocator.clone(),
            self.queue.queue_family_index(),
            CommandBufferUsage::OneTimeSubmit,
        )?;

        if let Some(rect) = inline_upload {
            let stride = (atlas.size * 4) as usize;
            let row_bytes = rect.width as usize * 4;
            let start_x = (rect.x * 4) as usize;
            let staging = self
                .upload_allocator
                .allocate_slice::<u8>((row_bytes * rect.height as usize) as u64)?;
            {
                let mut data = staging.write()?;
                for row in 0..rect.height as usize {
                    let src = (rect.y as usize + row) * stride + start_x;
                    let dst = row * row_bytes;
                    data[dst..dst + row_bytes].copy_from_slice(&atlas.data[src..src + row_bytes]);
                }
            }
            let mut info = CopyBufferToImageInfo::buffer_image(staging, self.atlas_image.clone());
            info.dst_image_layout = ImageLayout::General;
            info.regions = vec![BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: rect.width,
                image_subresource: ImageSubresourceLayers {
                    aspects: ImageAspects::COLOR,
                    mip_level: 0,
                    array_layers: 0..1,
                },
                image_offset: [rect.x, rect.y, 0],
                image_extent: [rect.width, rect.height, 1],
                ..Default::default()
            }]
            .into();
            builder.copy_buffer_to_image(info)?;
            self.atlas_version = atlas.version;
            self.atlas_dirty = None;
        }

        builder
            .begin_render_pass(
                RenderPassBeginInfo {
                    clear_values: vec![Some(clear_color(frame.clear, self.srgb).into())],
                    ..RenderPassBeginInfo::framebuffer(
                        self.framebuffers[image_index as usize].clone(),
                    )
                },
                SubpassBeginInfo {
                    contents: SubpassContents::Inline,
                    ..Default::default()
                },
            )?
            .set_viewport(0, [self.viewport.clone()].into_iter().collect())?
            .bind_pipeline_graphics(self.pipeline.clone())?
            .bind_vertex_buffers(0, vertex_buffer)?
            .bind_descriptor_sets(
                PipelineBindPoint::Graphics,
                self.pipeline_layout.clone(),
                0,
                self.descriptor_set.clone(),
            )?
            .push_constants(
                self.pipeline_layout.clone(),
                0,
                PushConstants {
                    srgb: self.srgb as u32,
                },
            )?;
        unsafe { builder.draw(draw_count, 1, 0, 0)? };
        builder.end_render_pass(Default::default())?;

        let command_buffer = builder.build()?;

        let future = self
            .previous_frame_end
            .take()
            .unwrap_or_else(|| sync::now(self.device.clone()).boxed())
            .join(acquire_future)
            .then_execute(self.queue.clone(), command_buffer)?
            .then_swapchain_present(
                self.queue.clone(),
                SwapchainPresentInfo::swapchain_image_index(self.swapchain.clone(), image_index),
            )
            .then_signal_fence_and_flush();

        match future {
            Ok(future) => {
                self.previous_frame_end = Some(future.boxed());
            }
            Err(Validated::Error(VulkanError::OutOfDate)) => {
                self.recreate_swapchain = true;
                // The frame may not have run, and with it an inline atlas
                // upload: upload the whole atlas again next time.
                if inline_upload.is_some() {
                    self.atlas_version = 0;
                }
                self.previous_frame_end = Some(sync::now(self.device.clone()).boxed());
                self.window.request_redraw();
            }
            Err(Validated::Error(error)) => return Err(error.into()),
            Err(Validated::ValidationError(error)) => return Err(error.into()),
        }

        Ok(())
    }

    /// Recreate the swapchain after a resize. Returns `false` if the window is
    /// not in a drawable state.
    fn recreate(&mut self) -> Result<bool> {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return Ok(false);
        }
        let extent = self
            .device
            .physical_device()
            .surface_capabilities(self.swapchain.surface(), Default::default())
            .map(|caps| {
                caps.current_extent.unwrap_or([
                    size.width
                        .clamp(caps.min_image_extent[0], caps.max_image_extent[0]),
                    size.height
                        .clamp(caps.min_image_extent[1], caps.max_image_extent[1]),
                ])
            })
            .unwrap_or([size.width, size.height]);
        if extent[0] == 0 || extent[1] == 0 {
            return Ok(false);
        }
        let (swapchain, images) = match self.swapchain.recreate(SwapchainCreateInfo {
            image_extent: extent,
            ..self.swapchain.create_info()
        }) {
            Ok(value) => value,
            // A resize race is recoverable: retry on the next redraw instead
            // of propagating an error that would trigger the CPU fallback.
            Err(Validated::Error(VulkanError::OutOfDate)) => {
                self.recreate_swapchain = true;
                self.window.request_redraw();
                return Ok(false);
            }
            Err(Validated::Error(error)) => return Err(error.into()),
            Err(Validated::ValidationError(error)) => return Err(error.into()),
        };
        self.framebuffers = make_framebuffers(&images, &self.render_pass)?;
        self.images = images;
        self.swapchain = swapchain;
        self.viewport.extent = [extent[0] as f32, extent[1] as f32];
        self.recreate_swapchain = false;
        Ok(true)
    }

    /// The dirty atlas region to copy inside this frame's command buffer, or
    /// `None` when nothing is pending or the region is large enough for the
    /// blocking banded path.
    fn pending_inline_upload(&self, atlas: &Atlas) -> Option<DirtyRect> {
        if atlas.version == self.atlas_version || self.atlas_version == 0 {
            return None;
        }
        let rect = self.atlas_dirty?;
        let bytes = rect.width as usize * rect.height as usize * 4;
        (rect.width > 0 && rect.height > 0 && bytes <= INLINE_UPLOAD_BYTES).then_some(rect)
    }

    fn upload_atlas(&mut self, atlas: &Atlas) -> Result<()> {
        if atlas.version == self.atlas_version {
            return Ok(());
        }

        // After the first upload only the accumulated dirty rectangle needs to
        // be copied. A full copy is used at startup and after a font change,
        // when there is no reliable dirty region yet.
        let rect = if self.atlas_version == 0 {
            DirtyRect {
                x: 0,
                y: 0,
                width: atlas.size,
                height: atlas.size,
            }
        } else {
            match self.atlas_dirty {
                Some(rect) => rect,
                None => return Ok(()),
            }
        };
        if rect.width == 0 || rect.height == 0 {
            self.atlas_version = atlas.version;
            self.atlas_dirty = None;
            return Ok(());
        }

        // Upload the rectangle in bands that fit the staging buffer. Rows are
        // packed tightly, so `buffer_row_length` is the rectangle width.
        let stride = (atlas.size * 4) as usize;
        let row_bytes = rect.width as usize * 4;
        let band_rows = (ATLAS_STAGING_BYTES / row_bytes)
            .max(1)
            .min(rect.height as usize);
        let start_x = (rect.x * 4) as usize;

        for band in (0..rect.height as usize).step_by(band_rows) {
            let rows = band_rows.min(rect.height as usize - band);
            {
                let mut staging = self
                    .atlas_staging
                    .write()
                    .map_err(|_| anyhow!("atlas staging buffer is poisoned"))?;
                for row in 0..rows {
                    let src = (rect.y as usize + band + row) * stride + start_x;
                    let dst = row * row_bytes;
                    staging[dst..dst + row_bytes]
                        .copy_from_slice(&atlas.data[src..src + row_bytes]);
                }
            }

            let mut builder = AutoCommandBufferBuilder::primary(
                self.command_allocator.clone(),
                self.queue.queue_family_index(),
                CommandBufferUsage::OneTimeSubmit,
            )?;
            let mut info = CopyBufferToImageInfo::buffer_image(
                self.atlas_staging.clone(),
                self.atlas_image.clone(),
            );
            info.dst_image_layout = ImageLayout::General;
            info.regions = vec![BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: rect.width,
                image_subresource: ImageSubresourceLayers {
                    aspects: ImageAspects::COLOR,
                    mip_level: 0,
                    array_layers: 0..1,
                },
                image_offset: [rect.x, rect.y + band as u32, 0],
                image_extent: [rect.width, rows as u32, 1],
                ..Default::default()
            }]
            .into();
            builder.copy_buffer_to_image(info)?;
            let command_buffer = builder.build()?;
            command_buffer
                .execute(self.queue.clone())?
                .then_signal_fence_and_flush()?
                .wait(None)?;
        }

        self.atlas_version = atlas.version;
        self.atlas_dirty = None;
        Ok(())
    }
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn clear_color(color: [f32; 4], srgb: bool) -> [f32; 4] {
    if srgb {
        [
            srgb_to_linear(color[0]),
            srgb_to_linear(color[1]),
            srgb_to_linear(color[2]),
            color[3],
        ]
    } else {
        color
    }
}

fn make_framebuffers(
    images: &[Arc<Image>],
    render_pass: &Arc<RenderPass>,
) -> Result<Vec<Arc<Framebuffer>>> {
    images
        .iter()
        .map(|image| {
            let view = ImageView::new_default(image.clone())?;
            Ok(Framebuffer::new(
                render_pass.clone(),
                FramebufferCreateInfo {
                    attachments: vec![view],
                    ..Default::default()
                },
            )?)
        })
        .collect()
}

fn push_quad(out: &mut Vec<TextVertex>, quad: &crate::frame::Quad, width: f32, height: f32) {
    let x0 = quad.x;
    let y0 = quad.y;
    let x1 = quad.x + quad.width;
    let y1 = quad.y + quad.height;
    let [u0, v0, u1, v1] = quad.uv;
    let color = quad.color;

    let vertex = |x: f32, y: f32, u: f32, v: f32| TextVertex {
        position: [x / width * 2.0 - 1.0, y / height * 2.0 - 1.0],
        uv: [u, v],
        color,
    };

    out.push(vertex(x0, y0, u0, v0));
    out.push(vertex(x1, y0, u1, v0));
    out.push(vertex(x1, y1, u1, v1));
    out.push(vertex(x0, y0, u0, v0));
    out.push(vertex(x1, y1, u1, v1));
    out.push(vertex(x0, y1, u0, v1));
}

/// The trail is a general quad, so its four corners are used as they are
/// instead of being expanded from a rectangle.
fn push_trail(out: &mut Vec<TextVertex>, trail: &crate::frame::TrailQuad, width: f32, height: f32) {
    let [u, v] = trail.uv;
    let vertex = |[x, y]: [f32; 2]| TextVertex {
        position: [x / width * 2.0 - 1.0, y / height * 2.0 - 1.0],
        uv: [u, v],
        color: trail.color,
    };
    let [tr, br, bl, tl] = trail.corners.map(vertex);
    for v in [tr, br, bl, tr, bl, tl] {
        out.push(v);
    }
}
