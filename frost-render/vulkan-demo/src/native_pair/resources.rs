//! Same-device resource owner for the inactive native-pair experiment.
//! Does not create a device/queue, select an adapter, enable production paths,
//! own original presentation, or replace live-budget admission. The current
//! 720p route is untouched. 1080p is an explicit PILOT ceiling only.
use super::*;
use std::{io::Cursor, time::Duration};

#[derive(Debug)]
pub enum RunError {
    Rejected(Reject), Vulkan(vk::Result), Shader, Poisoned, NoApproval, TimedOut,
}
impl std::fmt::Display for RunError {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        match self { Self::Vulkan(e)=>write!(f,"native-pair Vulkan: {e:?}"), _=>write!(f,"native-pair: {self:?}") }
    }
}
impl std::error::Error for RunError {}
impl From<Reject> for RunError { fn from(v:Reject)->Self{Self::Rejected(v)} }
impl From<vk::Result> for RunError { fn from(v:vk::Result)->Self{Self::Vulkan(v)} }
type R<T>=Result<T,RunError>;

/// Must be supplied by the already validated exclusive GPU worker.
/// No instance, device, physical adapter or queue creation takes place here.
/// The only software caller is an explicit cfg(test) fixture.
pub(crate) struct WorkerContext<'d> {
    pub device:&'d Device,
    pub queue:vk::Queue,
    pub family:u32,
    pub key:DeviceKey,
    pub limits:Limits,
    pub min_storage_alignment:u64,
    pub max_stage_storage:u32,
    pub max_push_constants:u32,
    pub memory:WorkerMemory,
}
pub(crate) struct WorkerMemory {
    pub properties:vk::PhysicalDeviceMemoryProperties,
    // Snapshot for the exact physical device at this allocation attempt.
    // None is unmeasured, NEVER "free". Static peak cap still applies.
    pub remaining:Option<[u64;vk::MAX_MEMORY_HEAPS]>,
    pub old_total:u64,
    pub old_heap:Option<usize>,
}
struct Raw<'d> {
    d:&'d Device,
    buffer:vk::Buffer, memory:vk::DeviceMemory, mapped:*mut u8, size:usize,
    set_layouts:Vec<vk::DescriptorSetLayout>, layouts:Vec<vk::PipelineLayout>,
    pipelines:Vec<vk::Pipeline>, modules:Vec<vk::ShaderModule>,
    pool:vk::DescriptorPool, commands:vk::CommandPool, fence:vk::Fence,
    pending:bool, poisoned:bool,
}
impl<'d> Raw<'d>{
    fn new(d:&'d Device)->Self{
        Self{d,buffer:vk::Buffer::null(),memory:vk::DeviceMemory::null(),mapped:std::ptr::null_mut(),
            size:0,set_layouts:vec![],layouts:vec![],pipelines:vec![],modules:vec![],
            pool:vk::DescriptorPool::null(),commands:vk::CommandPool::null(),fence:vk::Fence::null(),
            pending:false,poisoned:false}
    }
    fn idle(&self)->R<()>{
        if self.poisoned{return Err(RunError::Poisoned);}
        if self.pending{return Err(Reject::Pending.into());}
        Ok(())
    }
    unsafe fn mapped(&mut self)->R<&mut[u8]>{
        self.idle()?;
        if self.mapped.is_null(){return Err(Reject::Length.into());}
        Ok(std::slice::from_raw_parts_mut(self.mapped,self.size))
    }
    unsafe fn pass(&mut self,regions:&[Region],spv:&[u8],push_size:u32)->R<Pass>{
        let bindings:Vec<_>=(0..regions.len()).map(|i|
            vk::DescriptorSetLayoutBinding::default().binding(i as u32)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        ).collect();
        let set_layout=self.d.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),None)?;
        self.set_layouts.push(set_layout);
        let layouts=[set_layout];
        let push=[vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::COMPUTE).size(push_size)];
        let layout=self.d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&layouts).push_constant_ranges(&push),None)?;
        self.layouts.push(layout);
        let code=ash::util::read_spv(&mut Cursor::new(spv)).map_err(|_|RunError::Shader)?;
        let module=self.d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code),None)?;
        self.modules.push(module);
        let stage=vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE)
            .module(module).name(c"main");
        let pipeline=match self.d.create_compute_pipelines(vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default().layout(layout).stage(stage)],None){
            Ok(p)=>p[0],
            Err((partial,e))=>{for p in partial {if p!=vk::Pipeline::null(){self.d.destroy_pipeline(p,None);}}
                return Err(e.into());}
        };
        self.pipelines.push(pipeline);
        let set=self.d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(self.pool).set_layouts(&layouts))?[0];
        let infos:Vec<_>=regions.iter().map(|r|vk::DescriptorBufferInfo::default()
            .buffer(self.buffer).offset(r.offset).range(r.bytes)).collect();
        let writes:Vec<_>=infos.iter().enumerate().map(|(i,info)|vk::WriteDescriptorSet::default()
            .dst_set(set).dst_binding(i as u32).descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(std::slice::from_ref(info))).collect();
        self.d.update_descriptor_sets(&writes,&[]);
        Ok(Pass{pipeline,layout,set})
    }
    fn fail(&mut self,e:vk::Result)->RunError{self.poisoned=true;RunError::Vulkan(e)}
    unsafe fn begin(&mut self,cmd:vk::CommandBuffer)->R<()>{
        self.idle()?;
        self.d.flush_mapped_memory_ranges(&[vk::MappedMemoryRange::default()
            .memory(self.memory).offset(0).size(vk::WHOLE_SIZE)]).map_err(|e|self.fail(e))?;
        self.d.reset_command_pool(self.commands,vk::CommandPoolResetFlags::empty()).map_err(|e|self.fail(e))?;
        self.d.begin_command_buffer(cmd,&vk::CommandBufferBeginInfo::default()).map_err(|e|self.fail(e))?;
        Ok(())
    }
    unsafe fn end(&mut self,cmd:vk::CommandBuffer)->R<()>{
        self.d.end_command_buffer(cmd).map_err(|e|self.fail(e))
    }
    unsafe fn submit(&mut self,queue:vk::Queue,cmd:vk::CommandBuffer,deadline:Instant,wait:Duration)->R<()>{
        self.idle()?;
        if wait.is_zero()||Instant::now()>=deadline{return Err(Reject::Deadline.into());}
        self.d.reset_fences(&[self.fence]).map_err(|e|self.fail(e))?;
        if Instant::now()>=deadline{return Err(Reject::Deadline.into());}
        // Conservative on failed submit: retain ownership until teardown,
        // never infer that a driver error means the mapping can be overwritten.
        self.pending=true;
        self.d.queue_submit(queue,&[vk::SubmitInfo::default().command_buffers(&[cmd])],self.fence)
            .map_err(|e|self.fail(e))?;
        // Submission itself consumes time. Never use a stale deadline.
        let remaining=deadline.saturating_duration_since(Instant::now());
        let ns=wait.min(remaining).as_nanos().min(u128::from(u64::MAX)) as u64;
        match self.d.wait_for_fences(&[self.fence],true,ns){
            Ok(())=>self.pending=false,
            Err(vk::Result::TIMEOUT)=>return Err(RunError::TimedOut),
            Err(e)=>return Err(self.fail(e)),
        }
        self.d.invalidate_mapped_memory_ranges(&[vk::MappedMemoryRange::default()
            .memory(self.memory).offset(0).size(vk::WHOLE_SIZE)]).map_err(|e|self.fail(e))?;
        if Instant::now()>=deadline{return Err(Reject::Deadline.into());}
        Ok(())
    }
}
impl Drop for Raw<'_>{
    fn drop(&mut self){
        unsafe {
            // Normal timed-out path is poll_discard, not this blocking
            // teardown. Only owner retirement can wait here. Never destroy
            // resources still in use on timeout; device loss permits cleanup.
            if self.pending {
                match self.d.device_wait_idle(){
                    Ok(())|Err(vk::Result::ERROR_DEVICE_LOST)=>{},
                    Err(e)=>{
                        // Fence/device safety unproved; do not destroy any
                        // children. The owning worker must retire the device.
                        eprintln!("Frost native owner teardown could not prove device idle: {e:?}");
                        return;
                    }
                }
            }
            if self.fence!=vk::Fence::null(){self.d.destroy_fence(self.fence,None);}
            if self.commands!=vk::CommandPool::null(){self.d.destroy_command_pool(self.commands,None);}
            for p in self.pipelines.drain(..){self.d.destroy_pipeline(p,None);}
            for m in self.modules.drain(..){self.d.destroy_shader_module(m,None);}
            if self.pool!=vk::DescriptorPool::null(){self.d.destroy_descriptor_pool(self.pool,None);}
            for l in self.layouts.drain(..){self.d.destroy_pipeline_layout(l,None);}
            for l in self.set_layouts.drain(..){self.d.destroy_descriptor_set_layout(l,None);}
            if !self.mapped.is_null(){self.d.unmap_memory(self.memory);}
            if self.buffer!=vk::Buffer::null(){self.d.destroy_buffer(self.buffer,None);}
            if self.memory!=vk::DeviceMemory::null(){self.d.free_memory(self.memory,None);}
        }
    }
}

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum Reclaim { Idle, PendingDiscard, ReclaimedDiscard }

#[derive(Debug,Clone,Copy)]
pub struct CompletedNative{pub info:GeneratedInfo,pub upload_record:Duration,pub submit_fence:Duration,pub decode:Duration,pub total:Duration}

pub struct NativePairOwner<'d>{
    raw:Raw<'d>, prepared:Prepared, producer:Pass, warp:Pass,
    cmd:vk::CommandBuffer, queue:vk::Queue, key:DeviceKey, submitted_for_id:bool,
}
impl<'d> NativePairOwner<'d>{
    /// # Safety
    /// Context belongs to the validated pinned physical adapter and one
    /// exclusive existing worker/device/queue. No other queue submission or
    /// worker may occur while the owner lives. Memory snapshot must describe
    /// that physical device and existing allocations; no fabricated budget.
    /// Caller must be at an idle preparation boundary (no pending fences).
    pub(crate) unsafe fn create(
        ctx:WorkerContext<'d>,id:PairId,native:[u32;2],low:[u32;2],
    )->R<Self>{
        if ctx.key!=id.device||ctx.queue==vk::Queue::null(){return Err(Reject::Identity.into());}
        if ctx.max_push_constants<48{return Err(Reject::Capability.into());}
        if ctx.memory.old_total!=0 && !ctx.memory.old_heap.is_some_and(|h|h<ctx.memory.properties.memory_heap_count as usize){
            return Err(Reject::Allocation.into());
        }
        let p=Plan::new(id,native,low,ctx.limits,ctx.min_storage_alignment,ctx.max_stage_storage)?;
        let d=ctx.device;
        let mut raw=Raw::new(d);
        raw.buffer=d.create_buffer(&vk::BufferCreateInfo::default().size(p.total_bytes())
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER).sharing_mode(vk::SharingMode::EXCLUSIVE),None)?;
        let mut dedicated=vk::MemoryDedicatedRequirements::default();
        let mut requirements=vk::MemoryRequirements2::default().push_next(&mut dedicated);
        d.get_buffer_memory_requirements2(&vk::BufferMemoryRequirementsInfo2::default().buffer(raw.buffer),&mut requirements);
        let req=requirements.memory_requirements;
        let flags=vk::MemoryPropertyFlags::HOST_VISIBLE|vk::MemoryPropertyFlags::HOST_COHERENT;
        let mem=ctx.memory.properties;
        let mut chosen=None;
        // Prefer cached coherent host memory where available; keep actual
        // per-type and heap admission, including all old allocation bytes.
        for cached in [true,false]{
            for i in 0..mem.memory_type_count as usize {
                let t=mem.memory_types[i];
                if t.property_flags.contains(vk::MemoryPropertyFlags::HOST_CACHED)!=cached ||
                    !t.property_flags.contains(flags)||req.memory_type_bits&(1u32<<i)==0 {continue;}
                let heap=t.heap_index as usize;
                if heap>=mem.memory_heap_count as usize{continue;}
                let limits=Limits{coherent_heap_size:mem.memory_heaps[heap].size,
                    coherent_budget_remaining:ctx.memory.remaining.map(|b|b[heap]),..ctx.limits};
                let old_same=if ctx.memory.old_heap==Some(heap){ctx.memory.old_total}else{0};
                if let Ok(prepared)=p.clone().admit(req,i as u32,t.property_flags,limits,ctx.memory.old_total,old_same,false){
                    chosen=Some((i,prepared));break;
                }
            }
            if chosen.is_some(){break;}
        }
        let (index,prepared)=chosen.ok_or(Reject::Allocation)?;
        raw.size=usize::try_from(prepared.allocation_bytes()).map_err(|_|Reject::Overflow)?;
        let mut link=vk::MemoryDedicatedAllocateInfo::default().buffer(raw.buffer);
        let mut alloc=vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(index as u32);
        if dedicated.requires_dedicated_allocation!=0||dedicated.prefers_dedicated_allocation!=0{alloc=alloc.push_next(&mut link);}
        raw.memory=d.allocate_memory(&alloc,None)?;
        d.bind_buffer_memory(raw.buffer,raw.memory,0)?;
        raw.mapped=d.map_memory(raw.memory,0,vk::WHOLE_SIZE,vk::MemoryMapFlags::empty())?.cast();
        let sizes=[vk::DescriptorPoolSize::default().ty(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(7)];
        raw.pool=d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(2).pool_sizes(&sizes),None)?;
        let producer=raw.pass(&prepared.plan().producer_bindings(),FIELD_SPIRV,48)?;
        let warp=raw.pass(&prepared.plan().warp_bindings(),WARP_SPIRV,24)?;
        raw.commands=d.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(ctx.family),None)?;
        let cmd=d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(raw.commands)
            .level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1))?[0];
        raw.fence=d.create_fence(&vk::FenceCreateInfo::default(),None)?;
        Ok(Self{raw,prepared,producer,warp,cmd,queue:ctx.queue,key:ctx.key,submitted_for_id:false})
    }
    pub fn plan(&self)->&Plan{self.prepared.plan()}
    pub fn allocation_bytes(&self)->u64{self.prepared.allocation_bytes()}
    /// Reuse allocation only for same geometry, exact pinned device, strictly
    /// new field marker and monotonically evolving stream. No in-flight reuse.
    pub fn retarget(&mut self,id:PairId)->R<()>{
        self.raw.idle()?;
        let old=self.prepared.plan.id;
        if id.device!=old.device||id.source_epoch<old.source_epoch||id.first>=id.second
            ||id.field_epoch<=old.field_epoch
            ||(id.source_epoch==old.source_epoch&&id.first<old.second){
            return Err(Reject::Stale.into());
        }
        self.prepared.plan.id=id;
        self.submitted_for_id=false;
        Ok(())
    }
    /// Worker invokes only after its initial budget admission and while
    /// retaining exact native leases. An AFTER-recording callback must redo
    /// the live-budget check and supply its fence wait, or refuse submission.
    /// This does not bypass existing no-counter policy or grant publication.
    pub fn generate_into(
        &mut self,id:PairId,native:[&[u8];2],low:[&[u8];2],radius:i32,deadline:Instant,
        output:&mut[u8],recheck:impl FnOnce()->Option<Duration>,
    )->R<CompletedNative>{
        let start=Instant::now();
        self.raw.idle()?;
        if self.submitted_for_id{return Err(Reject::Stale.into());}
        if deadline<=Instant::now(){return Err(Reject::Deadline.into());}
        unsafe{
            self.prepared.upload(id,self.raw.mapped()?,native,low,false)?;
            self.raw.begin(self.cmd)?;
            record_pair(self.raw.d,self.cmd,&self.prepared,self.key,self.producer,self.warp,radius,deadline)?;
            self.raw.end(self.cmd)?;
            let recorded=Instant::now();
            let wait=recheck().ok_or(RunError::NoApproval)?;
            let submitted=Instant::now();
            // Consume this pair on a submission attempt, even if it times out.
            self.submitted_for_id=true;
            self.raw.submit(self.queue,self.cmd,deadline,wait)?;
            let completed=Instant::now();
            let info=self.prepared.decode_into(id,self.raw.mapped()?,native,false,deadline,output)?;
            let decoded=Instant::now();
            Ok(CompletedNative{info,upload_record:recorded.duration_since(start),submit_fence:completed.duration_since(submitted),decode:decoded.duration_since(completed),total:decoded.duration_since(start)})
        }
    }
    #[cfg(test)]
    pub(super) fn generate(&mut self,id:PairId,native:[&[u8];2],low:[&[u8];2],radius:i32,deadline:Instant,recheck:impl FnOnce()->Option<Duration>)->R<GeneratedCandidate>{
        let mut rgb=vec![0;self.prepared.plan.native_rgb];
        let c=self.generate_into(id,native,low,radius,deadline,&mut rgb,recheck)?;
        Ok(GeneratedCandidate{id:c.info.id,rgb,known:c.info.known,fallback:c.info.fallback})
    }
    /// Exactly one nonblocking status query. Reclaimed late output discarded,
    /// never read or reused. A later upload clears every output region.
    pub fn poll_discard(&mut self)->R<Reclaim>{
        if self.raw.poisoned{return Err(RunError::Poisoned);}
        if !self.raw.pending{return Ok(Reclaim::Idle);}
        match unsafe{self.raw.d.get_fence_status(self.raw.fence)}{
            Ok(true)=>{self.raw.pending=false;Ok(Reclaim::ReclaimedDiscard)}
            Ok(false)=>Ok(Reclaim::PendingDiscard),
            Err(e)=>Err(self.raw.fail(e)),
        }
    }
    // Only the explicit test can inspect bytes or inject field fixtures.
    #[cfg(test)]
    pub(super) unsafe fn test_mapped(&mut self)->R<&mut[u8]>{self.raw.mapped()}
    #[cfg(test)]
    pub(super) fn test_consumer_only(
        &mut self,id:PairId,native:[&[u8];2],low:[&[u8];2],cell:[i32;4],deadline:Instant
    )->R<GeneratedCandidate>{
        self.raw.idle()?;
        unsafe{
            self.prepared.upload(id,self.raw.mapped()?,native,low,false)?;
            let field=self.prepared.plan.regions[3];
            for c in self.raw.mapped()?[field.offset as usize..(field.offset+field.bytes) as usize].chunks_exact_mut(16){
                for (bytes,val) in c.chunks_exact_mut(4).zip(cell){bytes.copy_from_slice(&val.to_ne_bytes());}
            }
            self.raw.begin(self.cmd)?;
            let d=self.raw.d;let cmd=self.cmd;
            let host=vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::HOST_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ|vk::AccessFlags::SHADER_WRITE);
            d.cmd_pipeline_barrier(cmd,vk::PipelineStageFlags::HOST,vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),&[host],&[],&[]);
            d.cmd_bind_pipeline(cmd,vk::PipelineBindPoint::COMPUTE,self.warp.pipeline);
            d.cmd_bind_descriptor_sets(cmd,vk::PipelineBindPoint::COMPUTE,self.warp.layout,0,&[self.warp.set],&[]);
            let p=&self.prepared.plan;
            let args=args_bytes([p.native[0] as i32,p.native[1] as i32,p.low[0] as i32,p.low[1] as i32,0,id.field_epoch]);
            d.cmd_push_constants(cmd,self.warp.layout,vk::ShaderStageFlags::COMPUTE,0,&args);
            d.cmd_dispatch(cmd,p.warp_groups[0],p.warp_groups[1],1);
            let host=vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            d.cmd_pipeline_barrier(cmd,vk::PipelineStageFlags::COMPUTE_SHADER,vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),&[host],&[],&[]);
            self.raw.end(cmd)?;
            self.raw.submit(self.queue,cmd,deadline,Duration::from_secs(5))?;
            Ok(self.prepared.decode(id,self.raw.mapped()?,native,false,deadline)?)
        }
    }
}
