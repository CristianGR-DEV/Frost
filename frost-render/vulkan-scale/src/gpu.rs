use super::*;

/// Owns its device, pipeline, mapped buffers and pre-recorded command buffer.
/// Calls are serialized. Recreate to change geometry or filter.
pub struct Scaler {
    config: Config,
    selected_key: Option<DeviceKey>,
    intermediate_bytes: usize,
    nis: Option<NisConfig>,
    // Retain the loader until Drop destroys the device and instance.
    _entry: Entry,
    instance: Instance,
    device: Device,
    queue: vk::Queue,
    buffers: [vk::Buffer; 3],
    memory: [vk::DeviceMemory; 3],
    mapped: [*mut u8; 3],
    descriptors: vk::DescriptorPool,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::CommandPool,
    command: vk::CommandBuffer,
    pending: bool,
    #[cfg(test)]
    timer: Option<(vk::QueryPool, u64, f64)>,
}

#[derive(Clone, Copy)]
pub(crate) enum Selection {
    Pinned(DeviceKey),
    // Only unit test fixtures may open by index (including software Vulkan).
    FixtureIndex(usize),
}
impl Selection {
    fn validate(self) -> Result<(), Error> {
        match self {
            Self::Pinned(key) => { key.validate().map_err(Error::DevicePin)?; Ok(()) }
            Self::FixtureIndex(_) if cfg!(test) => Ok(()),
            Self::FixtureIndex(_) => Err(Error::Unsupported),
        }
    }
}

impl Scaler {
    /// Legacy numerical constructor retained for unit tests. Normal builds
    /// return Unsupported before creating a Vulkan instance. Use new_on.
    pub fn new(config: Config, device_index: usize) -> Result<Self, Error> {
        Self::new_inner(config, Selection::FixtureIndex(device_index), 0)
    }

    /// Exact, explicit device+driver pin. No implicit GPU substitution.
    pub fn new_on(config: Config, key: DeviceKey) -> Result<Self, Error> {
        Self::new_inner(config, Selection::Pinned(key), 0)
    }

    pub(crate) fn new_inner(
        config: Config,
        selection: Selection,
        intermediate_bytes: usize,
    ) -> Result<Self, Error> {
        Self::new_variant(config, selection, intermediate_bytes, None)
    }

    pub(crate) fn new_nis(nis: NisConfig, selection: Selection) -> Result<Self, Error> {
        Self::new_variant(nis.geometry, selection, 0, Some(nis))
    }
    fn new_variant(
        config: Config,
        selection: Selection,
        intermediate_bytes: usize,
        nis: Option<NisConfig>,
    ) -> Result<Self, Error> {
        selection.validate()?;
        let entry = load_entry()?;
        let info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        // SAFETY: all create-info chains and slices live through the calls.
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&info),
                None,
            )?
        };
        let mut estimate = config.estimate();
        estimate.intermediate_device_bytes = intermediate_bytes;
        if nis.is_some() {
            // Coefficients use host coherent memory; add to logical host
            // preflight with no effect on existing Scale/FSR estimates.
            estimate.input_rgb_bytes = estimate
                .input_rgb_bytes
                .saturating_add(nis::COEFFICIENT_BYTES);
        }
        let (device, family, props, _physical, selected_key) = match select(&instance, selection, config, estimate, nis)
        {
            Ok(v) => v,
            Err(e) => {
                unsafe { instance.destroy_instance(None) };
                return Err(e);
            }
        };
        let queue = unsafe { device.get_device_queue(family, 0) };
        let mut state = Self {
            config,
            selected_key,
            intermediate_bytes,
            nis,
            _entry: entry,
            instance,
            device,
            queue,
            buffers: Default::default(),
            memory: Default::default(),
            mapped: [std::ptr::null_mut(); 3],
            descriptors: Default::default(),
            set_layout: Default::default(),
            layout: Default::default(),
            pipeline: Default::default(),
            pool: Default::default(),
            command: Default::default(),
            pending: false,
            #[cfg(test)]
            timer: None,
        };
        #[cfg(test)]
        unsafe {
            // The handle returned by select belongs to this exact instance;
            // do not enumerate again to recover a possibly different GPU.
            let p = _physical;
            let props = state.instance.get_physical_device_properties(p);
            let bits = state
                .instance
                .get_physical_device_queue_family_properties(p)[family as usize]
                .timestamp_valid_bits;
            if bits > 0 {
                let info = vk::QueryPoolCreateInfo::default()
                    .query_type(vk::QueryType::TIMESTAMP)
                    .query_count(2);
                let pool = state.device.create_query_pool(&info, None)?;
                state.timer = Some((
                    pool,
                    u64::MAX >> (64 - bits),
                    props.limits.timestamp_period as f64,
                ));
            }
        }
        state.prepare(family, props)?;
        Ok(state)
    }

    /// Identity measured on the selected physical device in this instance,
    /// not an adapter index or UI preference. None only for legacy fixtures.
    pub fn device_key(&self) -> Option<DeviceKey> {
        self.selected_key
    }

    #[cfg(test)]
    pub(crate) fn dispatch_ms(&self) -> Result<f64, Error> {
        let (pool, mask, period) = self.timer.ok_or(Error::Unsupported)?;
        let mut ticks = [0u64; 2];
        // Called only after render has waited for this queue.
        unsafe {
            self.device.get_query_pool_results(
                pool,
                0,
                &mut ticks,
                vk::QueryResultFlags::TYPE_64,
            )?;
        }
        Ok((ticks[1].wrapping_sub(ticks[0]) & mask) as f64 * period / 1e6)
    }

    fn prepare(
        &mut self,
        family: u32,
        props: vk::PhysicalDeviceMemoryProperties,
    ) -> Result<(), Error> {
        let d = &self.device;
        let flags = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let storage = vk::DescriptorType::STORAGE_BUFFER;
        let compute = vk::ShaderStageFlags::COMPUTE;
        let fsr = self.intermediate_bytes != 0;
        let nis = self.nis;
        let sizes = [
            self.config.input_len() as u64,
            self.config.output_len() as u64,
            if nis.is_some() {
                nis::COEFFICIENT_BYTES as u64
            } else {
                self.intermediate_bytes as u64
            },
        ];
        let count = if fsr || nis.is_some() { 3 } else { 2 };
        let sizes = &sizes[..count];
        // SAFETY: exclusive initialization. Record handles immediately so Drop
        // also covers partial construction. No GPU work until render.
        unsafe {
            for (i, &size) in sizes.iter().enumerate() {
                self.buffers[i] = d.create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(size)
                        .usage(vk::BufferUsageFlags::STORAGE_BUFFER),
                    None,
                )?;
                let req = d.get_buffer_memory_requirements(self.buffers[i]);
                let required = if i == 2 && fsr {
                    vk::MemoryPropertyFlags::DEVICE_LOCAL
                } else {
                    flags
                };
                let ty = (0..props.memory_type_count)
                    .filter(|&j| {
                        req.memory_type_bits & (1 << j) != 0
                            && props.memory_types[j as usize]
                                .property_flags
                                .contains(required)
                    })
                    // Preserve the first compatible upload type. Prefer cached
                    // host reads for the output, falling back without requiring it.
                    .min_by_key(|&j| {
                        i == 1
                            && !props.memory_types[j as usize]
                                .property_flags
                                .contains(vk::MemoryPropertyFlags::HOST_CACHED)
                    })
                    .ok_or(Error::Unsupported)?;
                self.memory[i] = d.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(ty),
                    None,
                )?;
                d.bind_buffer_memory(self.buffers[i], self.memory[i], 0)?;
                if i < 2 || nis.is_some() {
                    self.mapped[i] = d
                        .map_memory(self.memory[i], 0, size, vk::MemoryMapFlags::empty())?
                        .cast();
                }
            }
            if nis.is_some() {
                // Immutable viewport bars are black for the life of this scaler.
                std::ptr::write_bytes(self.mapped[1], 0, self.config.output_len());
                // Official coefficient table is immutable and packed as vec4s.
                std::ptr::copy_nonoverlapping(
                    nis::COEFFICIENTS.as_ptr().cast::<u8>(),
                    self.mapped[2],
                    nis::COEFFICIENT_BYTES,
                );
            }
            let bindings: Vec<_> = (0..count as u32)
                .map(|i| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(i)
                        .descriptor_type(storage)
                        .descriptor_count(1)
                        .stage_flags(compute)
                })
                .collect();
            self.set_layout = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let pool_sizes = [vk::DescriptorPoolSize {
                ty: storage,
                descriptor_count: count as u32,
            }];
            self.descriptors = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
            let layouts = [self.set_layout];
            let sets = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.descriptors)
                    .set_layouts(&layouts),
            )?;
            for (i, &range) in sizes.iter().enumerate() {
                let buf = [vk::DescriptorBufferInfo {
                    buffer: self.buffers[i],
                    offset: 0,
                    range,
                }];
                d.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(sets[0])
                        .dst_binding(i as u32)
                        .descriptor_type(storage)
                        .buffer_info(&buf)],
                    &[],
                );
            }
            let params = self.config.0.map(u32::to_ne_bytes);
            let nis_params = nis.map(|n| n.words.map(u32::to_ne_bytes));
            let push_constants: &[u8] = if let Some(ref n) = nis_params {
                n.as_flattened()
            } else {
                params.as_flattened()
            };
            let ranges = [vk::PushConstantRange {
                stage_flags: compute,
                offset: 0,
                size: push_constants.len() as u32,
            }];
            self.layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&ranges),
                None,
            )?;
            let code: &[u8] = if nis.is_some() {
                include_bytes!(concat!(env!("OUT_DIR"), "/nis.spv"))
            } else if fsr && self.config.0[8] & 2 != 0 {
                include_bytes!(concat!(env!("OUT_DIR"), "/fsr1_packed.spv"))
            } else if fsr {
                include_bytes!(concat!(env!("OUT_DIR"), "/fsr1.spv"))
            } else {
                include_bytes!(concat!(env!("OUT_DIR"), "/scale.spv"))
            };
            let words = ash::util::read_spv(&mut Cursor::new(code)).map_err(|_| Error::Shader)?;
            let module =
                d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(compute)
                .module(module)
                .name(c"main");
            let result = d.create_compute_pipelines(
                vk::PipelineCache::null(),
                &[vk::ComputePipelineCreateInfo::default()
                    .layout(self.layout)
                    .stage(stage)],
                None,
            );
            d.destroy_shader_module(module, None);
            self.pipeline = match result {
                Ok(p) => p[0],
                Err((partial, e)) => {
                    for p in partial {
                        d.destroy_pipeline(p, None);
                    }
                    return Err(e.into());
                }
            };
            self.pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                None,
            )?;
            self.command = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(1),
            )?[0];
            let cmd = self.command;
            d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())?;
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.layout,
                0,
                &sets,
                &[],
            );
            d.cmd_push_constants(cmd, self.layout, compute, 0, push_constants);
            #[cfg(test)]
            if let Some((pool, ..)) = self.timer {
                d.cmd_reset_query_pool(cmd, pool, 0, 2);
                d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, pool, 0);
            }
            if fsr {
                // EASU writes the active rectangle (no letterbox pixels).
                d.cmd_dispatch(
                    cmd,
                    self.config.0[6].div_ceil(8),
                    self.config.0[7].div_ceil(8),
                    1,
                );
                // RCAS reads EASU's SSBO; the same private queue orders both passes.
                let intermediate = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ);
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[intermediate],
                    &[],
                    &[],
                );
                let mut rcas = self.config.0;
                rcas[8] |= 1;
                d.cmd_push_constants(
                    cmd,
                    self.layout,
                    compute,
                    0,
                    rcas.map(u32::to_ne_bytes).as_flattened(),
                );
            }
            let [gx, gy] = nis
                .map(|n| n.groups())
                .unwrap_or([self.config.0[2].div_ceil(8), self.config.0[3].div_ceil(8)]);
            d.cmd_dispatch(cmd, gx, gy, 1);
            #[cfg(test)]
            if let Some((pool, ..)) = self.timer {
                d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, pool, 1);
            }
            let barrier = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[barrier],
                &[],
                &[],
            );
            d.end_command_buffer(cmd)?;
        }
        Ok(())
    }

    /// Packed RGB8 only. Blocks until this private queue completes.
    pub fn render(&mut self, input: &[u8], output: &mut [u8]) -> Result<(), Error> {
        self.config.check(input, output)?;
        if self.pending {
            return Err(Error::Poisoned);
        }
        // SAFETY: private coherent mappings of checked lengths. Submission
        // publishes host writes. Barrier and idle wait precede readback.
        unsafe {
            std::ptr::copy_nonoverlapping(input.as_ptr(), self.mapped[0], input.len());
            let commands = [self.command];
            self.pending = true;
            self.device.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&commands)],
                vk::Fence::null(),
            )?;
            self.device.queue_wait_idle(self.queue)?;
            self.pending = false;
            std::ptr::copy_nonoverlapping(self.mapped[1], output.as_mut_ptr(), output.len());
        }
        Ok(())
    }
}

fn select(
    instance: &Instance,
    selection: Selection,
    config: Config,
    estimate: MemoryEstimate,
    nis: Option<NisConfig>,
) -> Result<(Device, u32, vk::PhysicalDeviceMemoryProperties, vk::PhysicalDevice, Option<DeviceKey>), Error> {
    selection.validate()?;
    // SAFETY: handles and metadata all belong to one live instance snapshot.
    unsafe {
        let physical = instance.enumerate_physical_devices()?;
        let descriptions: Vec<_> = physical.iter().enumerate()
            .map(|(index,&p)| capabilities::describe(instance,index,p))
            .collect();
        let index = match selection {
            Selection::Pinned(key) => identity::resolve(key,&descriptions,|d| d.key)
                .map_err(Error::DevicePin)?,
            Selection::FixtureIndex(index) => index,
        };
        let p = *physical.get(index).ok_or(Error::Unavailable)?;
        let info = descriptions.get(index).ok_or(Error::Unavailable)?;
        if !info.supports_estimate(estimate) {
            return Err(Error::Unsupported);
        }
        let pinned = matches!(selection, Selection::Pinned(_));
        if pinned && !info.pinnable() {
            return Err(Error::Unsupported);
        }
        let family = info.compute_family.ok_or(Error::Unsupported)?;
        if let Some(nis_config) = nis {
            let [gx,gy] = nis_config.groups();
            if !info.compute_limits.admits(
                [nis::LOCAL_SIZE,1,1],[gx,gy,1],112,nis::SHARED_BYTES,3
            ) {
                return Err(Error::Unsupported);
            }
        } else {
            if !info.compute_limits.admits(
                [8,8,1],[config.0[2].div_ceil(8),config.0[3].div_ceil(8),1],40,0,
                if estimate.intermediate_device_bytes!=0 {3} else {2}
            ) {
                return Err(Error::Unsupported);
            }
            if pinned && !info.supports_pinned_config(config,estimate) {
                return Err(Error::Unsupported);
            }
        }
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&[1.0])];
        let mut enable =
            vk::PhysicalDevice8BitStorageFeatures::default().storage_buffer8_bit_access(true);
        let create = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .push_next(&mut enable);
        Ok((
            instance.create_device(p, &create, None)?,
            family,
            instance.get_physical_device_memory_properties(p),
            p,
            info.key,
        ))
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        // SAFETY: private handles or Vulkan null handles on early return.
        unsafe {
            let d = &self.device;
            if self.pending {
                let _ = d.device_wait_idle();
            }
            d.destroy_command_pool(self.pool, None);
            #[cfg(test)]
            if let Some((pool, ..)) = self.timer {
                d.destroy_query_pool(pool, None);
            }
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_pool(self.descriptors, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
            for i in 0..3 {
                if !self.mapped[i].is_null() {
                    d.unmap_memory(self.memory[i]);
                }
                d.destroy_buffer(self.buffers[i], None);
                d.free_memory(self.memory[i], None);
            }
            d.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
