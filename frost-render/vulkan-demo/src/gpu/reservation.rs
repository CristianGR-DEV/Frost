//! Frame storage belongs to exactly one logical device. No adapter rediscovery
//! or device migration is allowed during a resize.
use super::{vk, Device, Gpu, Result};
use crate::capacity::{self, Grid, ReservationPlan};

#[derive(Default)]
pub(super) struct Frames {
    // None only for the empty placeholder during setup and destruction.
    owner: Option<Device>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    heap: usize,
    pub(super) mapped: usize,
    pub(super) mapped_bytes: u64,
    pub(super) allocation_bytes: u64,
    pub(super) host_cached: bool,
}

impl Drop for Frames {
    fn drop(&mut self) {
        if let Some(d) = &self.owner {
            // The caller has either never submitted this candidate, proved
            // the old fence complete, or waited for device teardown.
            unsafe {
                if self.mapped != 0 {
                    d.unmap_memory(self.memory);
                }
                d.destroy_buffer(self.buffer, None);
                d.free_memory(self.memory, None);
            }
        }
    }
}

impl Frames {
    pub(super) unsafe fn bind_descriptor(&self, d: &Device, set: vk::DescriptorSet) {
        let buffers = [vk::DescriptorBufferInfo::default()
            .buffer(self.buffer)
            .range(self.mapped_bytes)];
        d.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(set)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&buffers)],
            &[],
        );
    }
}

impl Gpu {
    /// Explicit, synchronous preparation on the owning thread, outside any
    /// live deadline. Never waits for a pending fence and never shrinks.
    /// On InFlight call poll_live_completion() later and retry if idle.
    /// Legacy extents continue working after growth. For larger dimensions
    /// reserve the precise width/height and maximum number of slots first.
    pub fn ensure_capacity(
        &mut self,
        w: u32,
        h: u32,
        slots: u32,
        grid: Grid,
    ) -> Result<ReservationPlan> {
        self.opening.check_pilot_geometry(w, h, slots as usize)?;
        let decision = capacity::plan_reservation(
            (w, h),
            slots,
            grid,
            self.opening.reservation_limits(self.adapter.limits),
            self.objects.frames.mapped_bytes,
            self.pending.is_pending(),
        )?;
        let target = (w, h, slots);
        if let ReservationPlan::Grow(layout) = decision {
            // No host slice may be live across this operation. All fallible
            // work precedes the descriptor update. Drop rolls back the
            // candidate on allocation, binding, mapping or reset failure.
            let candidate = unsafe { self.allocate_frames(layout.buffer_bytes) }?;
            unsafe {
                self.device.reset_command_pool(
                    self.objects.commands,
                    vk::CommandPoolResetFlags::empty(),
                )?;
                candidate.bind_descriptor(&self.device, self.objects.set);
            }
            let old = std::mem::replace(&mut self.objects.frames, candidate);
            self.cached_source = None;
            self.previous = None;
            self.prepared = Some(target);
            drop(old);
        } else if self.prepared != Some(target) {
            self.cached_source = None;
            self.previous = None;
            self.prepared = Some(target);
        }
        Ok(decision)
    }

    /// Explicit deferred-only release at a session/geometry boundary. The
    /// caller must stop submitting and first poll any outstanding fence.
    /// No waiting, no new allocation, and no use of freed data. The descriptor
    /// is not usable until ensure_capacity creates/binds a replacement. A
    /// failed command-pool reset leaves the old reservation unchanged.
    /// Return Frost's former allocation size, NOT memory reclaimed by the OS.
    pub fn release_idle_frames(&mut self) -> Result<u64> {
        self.opening.ensure_releasable(self.pending.is_pending())?;
        if self.objects.frames.mapped_bytes == 0 {
            self.cached_source = None;
            self.previous = None;
            self.prepared = None;
            return Ok(0);
        }
        unsafe {
            self.device.reset_command_pool(
                self.objects.commands,
                vk::CommandPoolResetFlags::RELEASE_RESOURCES,
            )?;
        }
        self.cached_source = None;
        self.previous = None;
        self.prepared = None;
        let old = std::mem::take(&mut self.objects.frames);
        let released = old.allocation_bytes;
        drop(old);
        Ok(released)
    }

    /// Dormant native-pair resource experiment. Borrows this existing worker
    /// exclusively; never creates another device/queue. This is intentionally
    /// NOT called by the desktop and does not enable the no-counter pilot.
    /// Existing 720p guards remain unchanged; a separate validated admission
    /// policy is required before that route could ever call native generation.
    /// # Safety
    /// Caller is the exclusive GPU worker, may not leak the returned owner,
    /// and must retire this parent device if the owner reports a fatal error.
    #[cfg(feature = "native-pair-experimental")]
    #[allow(dead_code)] // intentionally not connected to the active worker
    pub unsafe fn prepare_native_pair_owner(
        &mut self, id: crate::native_pair::PairId, native: [u32;2], low: [u32;2],
    ) -> Result<crate::native_pair::NativePairOwner<'_>> {
        use crate::native_pair::{NativePairOwner, WorkerContext, WorkerMemory};
        if !matches!(self.opening, super::Opening::BoundedDeferred(_))
            || self.opening.key()!=Some(id.device) || self.adapter.key!=id.device
            || self.pending.is_pending() {
            return Err("native-pair resource experiment requires pinned idle bounded worker with existing counter route".into());
        }
        let instance=&self.instance.instance;
        let props=instance.get_physical_device_properties(self.physical);
        let mut budget=vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut memory=vk::PhysicalDeviceMemoryProperties2::default();
        if self.adapter.memory_budget_supported {memory=memory.push_next(&mut budget);}
        instance.get_physical_device_memory_properties2(self.physical,&mut memory);
        let properties=memory.memory_properties;
        let remaining=self.adapter.memory_budget_supported.then(||{
            std::array::from_fn(|heap|budget.heap_budget[heap].saturating_sub(budget.heap_usage[heap]))
        });
        let old=&self.objects.frames;
        let ctx=WorkerContext{device:&self.device,queue:self.queue,family:self.adapter.family,key:self.adapter.key,
            limits:self.adapter.limits,min_storage_alignment:props.limits.min_storage_buffer_offset_alignment.max(1),
            max_stage_storage:props.limits.max_per_stage_descriptor_storage_buffers.min(props.limits.max_descriptor_set_storage_buffers),
            max_push_constants:props.limits.max_push_constants_size,
            memory:WorkerMemory{properties,remaining,old_total:old.allocation_bytes,
                old_heap:(old.allocation_bytes>0).then_some(old.heap)}};
        NativePairOwner::create(ctx,id,native,low).map_err(Into::into)
    }

    /// Descriptor-visible bytes, excluding any allocation-only padding.
    pub fn mapped_bytes(&self) -> u64 {
        self.objects.frames.mapped_bytes
    }

    pub(super) unsafe fn allocate_frames(&self, bytes: u64) -> Result<Frames> {
        let d = &self.device;
        let mut next = Frames {
            owner: Some(Device::clone(d)),
            mapped_bytes: bytes,
            ..Default::default()
        };
        next.buffer = d.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(bytes)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER),
            None,
        )?;
        let mut dedicated = vk::MemoryDedicatedRequirements::default();
        let mut requirements = vk::MemoryRequirements2::default().push_next(&mut dedicated);
        d.get_buffer_memory_requirements2(
            &vk::BufferMemoryRequirementsInfo2::default().buffer(next.buffer),
            &mut requirements,
        );
        let req = requirements.memory_requirements;
        next.allocation_bytes = req.size;
        if let Some(ceiling) = self.opening.frame_ceiling() {
            // Aligned driver sizes, irrespective of old/new heap identity.
            // No extra memory is allocated if the static ceiling would be
            // exceeded. Explicit release when idle can avoid coexistence.
            capacity::check_bounded_peak(
                req.size,
                self.objects.frames.allocation_bytes,
                ceiling,
            )?;
        }
        let mut budget = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceMemoryProperties2::default();
        let measured = self.adapter.memory_budget_supported;
        if measured {
            properties = properties.push_next(&mut budget);
        }
        self.instance
            .instance
            .get_physical_device_memory_properties2(self.physical, &mut properties);
        let mem = properties.memory_properties;
        let flags = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let old = &self.objects.frames;
        let mut eligible = Vec::new();
        let mut rejected = Vec::new();
        for i in 0..mem.memory_type_count {
            let ty = mem.memory_types[i as usize];
            if req.memory_type_bits & (1 << i) == 0 || !ty.property_flags.contains(flags) {
                continue;
            }
            let heap = ty.heap_index as usize;
            let limits = capacity::Limits {
                coherent_heap_size: mem.memory_heaps[heap].size,
                coherent_budget_remaining: measured
                    .then(|| budget.heap_budget[heap].saturating_sub(budget.heap_usage[heap])),
                ..self.adapter.limits
            };
            let coexist = if old.heap == heap {
                old.allocation_bytes
            } else {
                0
            };
            match capacity::check_peak(req.size, coexist, limits) {
                Ok(()) => eligible.push((
                    !ty.property_flags
                        .contains(vk::MemoryPropertyFlags::HOST_CACHED),
                    i,
                    heap,
                )),
                Err(e) => rejected.push(format!("heap {heap}: {e}")),
            }
        }
        let (uncached, ty, heap) = eligible.into_iter().min().ok_or_else(|| {
            format!(
                "no compatible coherent heap for {} aligned bytes (mask {:#x}): {}",
                req.size,
                req.memory_type_bits,
                rejected.join(", ")
            )
        })?;
        next.heap = heap;
        next.host_cached = !uncached;
        let mut allocation = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(ty);
        let mut link = vk::MemoryDedicatedAllocateInfo::default().buffer(next.buffer);
        if dedicated.requires_dedicated_allocation != 0
            || dedicated.prefers_dedicated_allocation != 0
        {
            allocation = allocation.push_next(&mut link);
        }
        next.memory = d.allocate_memory(&allocation, None)?;
        d.bind_buffer_memory(next.buffer, next.memory, 0)?;
        next.mapped = d
            .map_memory(next.memory, 0, bytes, vk::MemoryMapFlags::empty())?
            .expose_provenance();
        Ok(next)
    }
}
