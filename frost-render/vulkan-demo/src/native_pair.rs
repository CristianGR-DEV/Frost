//! Inactive first native-pair Vulkan integration milestone. This module owns
//! the geometry, allocation and dispatch ABI, not a live device or queue.
//! A future worker must obtain a real fence and live-budget approval before
//! submission and must not present until every native output is validated.
use crate::{adapters::DeviceKey, capacity::Limits};
use ash::{vk, Device};
use std::time::Instant;

pub const FIELD_SPIRV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/native-field.spv"));
pub const WARP_SPIRV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/native-warp.spv"));
const CEILING: u64 = 48 * 1024 * 1024; // experimental allocation peak, not free VRAM
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PairId {
    pub device: DeviceKey,
    pub source_epoch: u64,
    pub first: u64,
    pub second: u64,
    // Strictly positive shader generation marker (field ivec4.w). The
    // worker must never reuse a marker in-flight and clears both outputs.
    pub field_epoch: i32,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub offset: u64,
    pub bytes: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    Identity, Geometry, Capability, Overflow, Range, Allocation, Pending,
    Length, Stale, Deadline, UnknownCoverage, Repeated, SceneChange, Corrupt,
}
#[derive(Clone, Debug)]
pub struct Plan {
    id: PairId,
    native: [u32; 2],
    low: [u32; 2],
    regions: [Region; 6],
    native_rgb: usize,
    low_rgb: usize,
    total: u64,
    field_groups: [u32; 3],
    warp_groups: [u32; 3],
}
impl Plan {
    pub fn new(
        id: PairId, native: [u32; 2], low: [u32; 2], limits: Limits,
        min_storage_alignment: u64, max_stage_storage: u32,
    ) -> Result<Self, Reject> {
        if id.device.device_uuid == [0;16] || id.device.driver_uuid == [0;16]
            || id.source_epoch == 0 || id.first >= id.second || id.field_epoch <= 0 {
            return Err(Reject::Identity);
        }
        // Separate inactive X2 pilot; existing no-counter 720p guard is
        // untouched. 1080p native and <=720p flow are the only initial range.
        if native[0] == 0 || native[1] == 0 || native[0] > 1920 || native[1] > 1080
            || low[0] == 0 || low[1] == 0 || low[0] > 1280 || low[1] > 720
            || (0..2).any(|axis| low[axis] > native[axis] || native[axis] > 4*low[axis]) {
            return Err(Reject::Geometry);
        }
        if !min_storage_alignment.is_power_of_two() || max_stage_storage < 5 {
            return Err(Reject::Capability);
        }
        let area = |v:[u32;2]| u64::from(v[0])*u64::from(v[1]);
        let n=area(native); let f=area(low);
        let alignment=min_storage_alignment.max(16);
        let align = |v:u64,a:u64| v.checked_add(a-1).map(|v| v&!(a-1)).ok_or(Reject::Overflow);
        let sizes = [
            align(3*n,4)?, align(3*n,4)?, align(6*f,4)?,
            16*f, 4*n.div_ceil(16), 4*n,
        ];
        let mut regions=[Region::default();6]; let mut total=0u64;
        for (reg, bytes) in regions.iter_mut().zip(sizes) {
            if bytes > limits.storage_range { return Err(Reject::Range); }
            let offset=align(total,alignment)?;
            *reg=Region{offset,bytes};
            total=offset.checked_add(bytes).ok_or(Reject::Overflow)?;
        }
        let groups=|sz:[u32;2]| [sz[0].div_ceil(8),sz[1].div_ceil(8),1];
        let field_groups=groups(low); let warp_groups=groups(native);
        if field_groups.into_iter().zip(limits.max_dispatch).any(|(x,m)|x>m)
            || warp_groups.into_iter().zip(limits.max_dispatch).any(|(x,m)|x>m) {
            return Err(Reject::Capability);
        }
        if total > CEILING || total > limits.max_allocation || total > limits.coherent_heap_size
            || limits.coherent_budget_remaining.is_some_and(|b|total>b) {
            return Err(Reject::Allocation);
        }
        Ok(Self{id,native,low,regions,native_rgb:(3*n) as usize,low_rgb:(3*f) as usize,
            total,field_groups,warp_groups})
    }
    pub fn total_bytes(&self)->u64 { self.total }
    pub fn identity(&self)->PairId {self.id}
    pub fn native_size(&self)->[u32;2]{self.native}
    pub fn low_size(&self)->[u32;2]{self.low}
    /// Binding order matches the compiled shaders. No second motion field.
    pub fn producer_bindings(&self)->[Region;2] { [self.regions[2],self.regions[3]] }
    pub fn warp_bindings(&self)->[Region;5] {
        [self.regions[0],self.regions[1],self.regions[3],self.regions[4],self.regions[5]]
    }
    /// Real allocation preflight, not a geometry-only estimate. Call with
    /// requirements returned by vkGetBufferMemoryRequirements on THIS buffer
    /// and limits for the chosen coherent heap, immediately before allocating.
    pub fn admit(
        self, actual: vk::MemoryRequirements, memory_type_index: u32,
        memory_flags: vk::MemoryPropertyFlags, limits: Limits,
        old_total: u64, old_same_heap: u64, pending: bool,
    ) -> Result<Prepared, Reject> {
        if pending { return Err(Reject::Pending); }
        let required = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        if memory_type_index>=32 || actual.memory_type_bits & (1u32<<memory_type_index)==0
            || !memory_flags.contains(required) || !actual.alignment.is_power_of_two() {
            return Err(Reject::Capability);
        }
        if actual.size < self.total || actual.size > limits.max_allocation
            || actual.size.checked_add(old_total).ok_or(Reject::Overflow)? > CEILING
            || actual.size.checked_add(old_same_heap).ok_or(Reject::Overflow)? > limits.coherent_heap_size
            || limits.coherent_budget_remaining.is_some_and(|b| actual.size>b)
            || old_same_heap > old_total {
            return Err(Reject::Allocation);
        }
        Ok(Prepared{plan:self,allocation:actual.size})
    }
}

pub struct Prepared { plan:Plan, allocation:u64 }
impl Prepared {
    pub fn plan(&self)->&Plan { &self.plan }
    pub fn allocation_bytes(&self)->u64 { self.allocation }
    /// Bound to an immutable input pair by the future worker's native lease.
    /// No source scaling here. The caller must derive both low inputs from
    /// the exact same native leases; passing unrelated low frames is invalid.
    /// Coherent mapping must not be used by another thread or a GPU in flight.
    pub fn upload(
        &self, id:PairId, mapped:&mut[u8], native:[&[u8];2], low:[&[u8];2], pending:bool,
    )->Result<(),Reject> {
        if pending { return Err(Reject::Pending); }
        let p=&self.plan;
        if id!=p.id {return Err(Reject::Stale);}
        if mapped.len() as u64 != self.allocation || native.iter().any(|b|b.len()!=p.native_rgb)
            || low.iter().any(|b|b.len()!=p.low_rgb) {return Err(Reject::Length);}
        if native[0]==native[1] {return Err(Reject::Repeated);}
        if crate::gpu::strong_scene_change(native[0],native[1],p.native[0] as usize,p.native[1] as usize){
            return Err(Reject::SceneChange);
        }
        for (r, frame) in p.regions[..2].iter().zip(native) {
            let b=&mut mapped[r.offset as usize..(r.offset+r.bytes) as usize];
            b.fill(0); b[..frame.len()].copy_from_slice(frame);
        }
        let r=p.regions[2]; let b=&mut mapped[r.offset as usize..(r.offset+r.bytes) as usize];
        b.fill(0); b[..p.low_rgb].copy_from_slice(low[0]); b[p.low_rgb..2*p.low_rgb].copy_from_slice(low[1]);
        // Zero field, mask, and output for every new pair. Mask zero is
        // intentionally honest: no trusted semantic mask detector yet.
        for r in &p.regions[3..] { mapped[r.offset as usize..(r.offset+r.bytes) as usize].fill(0); }
        Ok(())
    }
    /// Decode only after a worker-owned fence completed successfully, never
    /// on timeout. A completed candidate is not yet a presented frame.
    pub fn decode_into(
        &self, id:PairId, mapped:&[u8], original:[&[u8];2], pending:bool, deadline:Instant, output:&mut[u8],
    )->Result<GeneratedInfo,Reject> {
        if pending {return Err(Reject::Pending);}
        if deadline<=Instant::now(){return Err(Reject::Deadline);}
        let p=&self.plan;
        if id!=p.id {return Err(Reject::Stale);}
        if mapped.len() as u64 != self.allocation || output.len()!=p.native_rgb || original.iter().any(|a| a.len()!=p.native_rgb){
            return Err(Reject::Length);
        }
        // A caller may not substitute another native lease with the same
        // numeric pair ID. This experimental exact comparison also catches
        // accidental writes to native inputs. Its CPU cost must be measured.
        for (r, frame) in p.regions[..2].iter().zip(original) {
            let start=r.offset as usize;
            if mapped[start..start+frame.len()]!=frame[..] {return Err(Reject::Stale);}
        }
        let r=p.regions[5]; let area=p.native_rgb/3;
        let mut known=0usize;
        for (i,pixel) in mapped[r.offset as usize..(r.offset+r.bytes) as usize].chunks_exact(4).enumerate() {
            match pixel[3] {
                1 if pixel[..3]==original[0][3*i..3*i+3] => {},
                2 => known+=1,
                // No static mask supplied; tag 3 cannot be emitted honestly.
                _ => return Err(Reject::Corrupt),
            }
            output[3*i..3*i+3].copy_from_slice(&pixel[..3]);
        }
        if known*3 < area*2 {return Err(Reject::UnknownCoverage);}
        if output==original[0] || output==original[1] {return Err(Reject::Repeated);}
        if deadline<=Instant::now(){return Err(Reject::Deadline);}
        Ok(GeneratedInfo{id,known,fallback:area-known})
    }
    /// Fixture/reference convenience only. The worker must use decode_into
    /// with a pre-admitted output lease; no second full native output buffer.
    #[cfg(test)]
    pub fn decode(&self,id:PairId,mapped:&[u8],original:[&[u8];2],pending:bool,deadline:Instant)->Result<GeneratedCandidate,Reject>{
        let mut rgb=Vec::new();rgb.try_reserve_exact(self.plan.native_rgb).map_err(|_|Reject::Allocation)?;
        rgb.resize(self.plan.native_rgb,0);
        let info=self.decode_into(id,mapped,original,pending,deadline,&mut rgb)?;
        Ok(GeneratedCandidate{id:info.id,rgb,known:info.known,fallback:info.fallback})
    }

}
#[derive(Debug,Clone,Copy)]
pub struct GeneratedInfo{pub id:PairId,pub known:usize,pub fallback:usize}
#[cfg(test)]
#[derive(Debug)]
pub struct GeneratedCandidate {
    pub id:PairId, pub rgb:Vec<u8>, pub known:usize, pub fallback:usize,
}

/// Actual command recording (not submission). The future same-device worker
/// creates descriptor sets from Plan bindings, pipelines from the validated
/// SPIR-V, and compatible push-constant layouts (48 bytes / 24 bytes).
#[derive(Clone,Copy)]
pub struct Pass {
    pub pipeline: vk::Pipeline,
    pub layout: vk::PipelineLayout,
    pub set: vk::DescriptorSet,
}
fn args_bytes<const N:usize>(args:[i32;N])->Vec<u8> {
    args.into_iter().flat_map(i32::to_ne_bytes).collect()
}
/// # Safety
/// Caller owns a recording command buffer on `device`, exactly one queue,
/// valid prepared resources and matching layouts/sets, finished coherent
/// uploads, no pending GPU work on the allocation, and current device pin.
/// Existing live-budget policy and absolute deadline still control actual
/// submission/reclaim; this helper does not submit or bypass those guards.
pub unsafe fn record_pair(
    device:&Device, cmd:vk::CommandBuffer, prepared:&Prepared, current:DeviceKey,
    producer:Pass, warp:Pass, radius:i32, deadline:Instant,
)->Result<(),Reject>{
    let p=&prepared.plan;
    if current!=p.id.device {return Err(Reject::Identity);}
    if deadline<=Instant::now(){return Err(Reject::Deadline);}
    if !(1..=8).contains(&radius){return Err(Reject::Geometry);}
    let low=p.low.map(|v|v as i32); let native=p.native.map(|v|v as i32);
    let field_push=args_bytes([low[0],low[1],radius,1,(radius+1)/2,p.id.field_epoch,1,2,0,0,0,0]);
    let warp_push=args_bytes([native[0],native[1],low[0],low[1],0,p.id.field_epoch]);
    let stage=vk::PipelineStageFlags::COMPUTE_SHADER;
    let host_write=vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::HOST_WRITE)
        .dst_access_mask(vk::AccessFlags::SHADER_READ|vk::AccessFlags::SHADER_WRITE);
    device.cmd_pipeline_barrier(cmd,vk::PipelineStageFlags::HOST,stage,vk::DependencyFlags::empty(),&[host_write],&[],&[]);
    let record=|pass:Pass,args:&[u8],groups:[u32;3]|{
        device.cmd_bind_pipeline(cmd,vk::PipelineBindPoint::COMPUTE,pass.pipeline);
        device.cmd_bind_descriptor_sets(cmd,vk::PipelineBindPoint::COMPUTE,pass.layout,0,&[pass.set],&[]);
        device.cmd_push_constants(cmd,pass.layout,vk::ShaderStageFlags::COMPUTE,0,args);
        device.cmd_dispatch(cmd,groups[0],groups[1],groups[2]);
    };
    record(producer,&field_push,p.field_groups);
    let field_barrier=vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE)
        .dst_access_mask(vk::AccessFlags::SHADER_READ);
    device.cmd_pipeline_barrier(cmd,stage,stage,vk::DependencyFlags::empty(),&[field_barrier],&[],&[]);
    record(warp,&warp_push,p.warp_groups);
    let host_barrier=vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE)
        .dst_access_mask(vk::AccessFlags::HOST_READ);
    device.cmd_pipeline_barrier(cmd,stage,vk::PipelineStageFlags::HOST,vk::DependencyFlags::empty(),&[host_barrier],&[],&[]);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn id()->PairId{PairId{device:DeviceKey{device_uuid:[1;16],driver_uuid:[2;16]},source_epoch:2,first:12,second:13,field_epoch:3}}
    fn limits()->Limits{Limits{storage_range:128<<20,max_allocation:128<<20,max_dispatch:[65535;3],
        coherent_heap_size:1<<30, coherent_budget_remaining:Some(128<<20)}}
    fn plan()->Plan{Plan::new(id(),[19,11],[10,6],limits(),256,5).unwrap()}
    fn prepare(p:Plan)->Prepared{
        let req=vk::MemoryRequirements{size:p.total_bytes(),alignment:256,memory_type_bits:1};
        p.admit(req,0,vk::MemoryPropertyFlags::HOST_VISIBLE|vk::MemoryPropertyFlags::HOST_COHERENT,limits(),0,0,false).unwrap()
    }
    #[test]fn native_1080_low_540_ranges(){
        let p=Plan::new(id(),[1920,1080],[960,540],limits(),256,5).unwrap();
        assert_eq!(p.producer_bindings()[1],p.warp_bindings()[2]);
        assert_eq!(p.regions[3].bytes,16*960*540);
        assert!(p.total_bytes()<CEILING);
        assert!(p.regions.windows(2).all(|w|w[0].offset+w[0].bytes<=w[1].offset));
        assert!(p.regions.iter().all(|r|r.offset%256==0));
        assert_eq!(p.field_groups,[120,68,1]); assert_eq!(p.warp_groups,[240,135,1]);
        assert!(Plan::new(id(),[1920,1080],[1920,1080],limits(),256,5).is_err());
        assert!(Plan::new(id(),[1920,1080],[200,100],limits(),256,5).is_err());
    }
    #[test]fn allocation_uses_actual_requirements_and_peak(){
        let p=plan(); let flags=vk::MemoryPropertyFlags::HOST_VISIBLE|vk::MemoryPropertyFlags::HOST_COHERENT;
        let req=vk::MemoryRequirements{size:p.total+4096,alignment:256,memory_type_bits:1};
        let mut l=limits(); l.coherent_budget_remaining=Some(p.total);
        assert!(matches!(p.clone().admit(req,0,flags,l,0,0,false),Err(Reject::Allocation)));
        assert!(matches!(p.clone().admit(req,0,flags,limits(),CEILING,0,false),Err(Reject::Allocation)));
        assert!(matches!(p.clone().admit(req,1,flags,limits(),0,0,false),Err(Reject::Capability)));
        assert!(matches!(p.admit(req,0,flags,limits(),0,0,true),Err(Reject::Pending)));
    }
    #[test]fn upload_keeps_native_and_clears_field_and_output(){
        let t=prepare(plan()); let p=t.plan(); let mut mapped=vec![0xff;t.allocation as usize];
        let a=vec![1;p.native_rgb];let b=vec![2;p.native_rgb];
        let la=vec![3;p.low_rgb];let lb=vec![4;p.low_rgb];
        t.upload(id(),&mut mapped,[&a,&b],[&la,&lb],false).unwrap();
        for (r,frame) in p.regions[..2].iter().zip([&a,&b]){
            assert_eq!(mapped[r.offset as usize..r.offset as usize+frame.len()],frame[..]);
        }
        for r in &p.regions[3..]{
            assert!(mapped[r.offset as usize..(r.offset+r.bytes) as usize].iter().all(|x|*x==0));
        }
        let cut_a=[240,10,5].repeat(p.native_rgb/3); let cut_b=[5,240,5].repeat(p.native_rgb/3);
        assert_eq!(t.upload(id(),&mut mapped,[&cut_a,&cut_b],[&la,&lb],false),Err(Reject::SceneChange));
        let mut wrong=id(); wrong.source_epoch+=1;
        assert_eq!(t.upload(wrong,&mut mapped,[&a,&b],[&la,&lb],false),Err(Reject::Stale));
    }
    #[test]fn typed_candidate_rejects_stale_incomplete_and_low_coverage(){
        let t=prepare(plan());let p=t.plan();let mut map=vec![0;t.allocation as usize];
        let a=vec![1;p.native_rgb];let b=vec![2;p.native_rgb];let r=p.regions[5];
        let la=vec![3;p.low_rgb];let lb=vec![4;p.low_rgb];
        t.upload(id(),&mut map,[&a,&b],[&la,&lb],false).unwrap();
        let deadline=Instant::now()+Duration::from_secs(3);
        assert!(matches!(t.decode(id(),&map,[&a,&b],false,deadline),Err(Reject::Corrupt)));
        let pixels=&mut map[r.offset as usize..(r.offset+r.bytes) as usize];
        for pix in pixels.chunks_exact_mut(4){pix.copy_from_slice(&[1,1,1,1]);}
        assert!(matches!(t.decode(id(),&map,[&a,&b],false,deadline),Err(Reject::UnknownCoverage)));
        for pix in map[r.offset as usize..(r.offset+r.bytes) as usize].chunks_exact_mut(4){
            pix.copy_from_slice(&[3,3,3,2]);
        }
        let c=t.decode(id(),&map,[&a,&b],false,deadline).unwrap();
        assert_eq!(c.known,p.native_rgb/3);assert_eq!(c.fallback,0);
        assert!(matches!(t.decode(id(),&map,[&b,&a],false,deadline),Err(Reject::Stale)));
        let mut wrong=id();wrong.second+=1;
        assert!(matches!(t.decode(wrong,&map,[&a,&b],false,deadline),Err(Reject::Stale)));
        assert!(matches!(t.decode(id(),&map,[&a,&b],true,deadline),Err(Reject::Pending)));
        assert!(matches!(t.decode(id(),&map,[&a,&b],false,Instant::now()),Err(Reject::Deadline)));
    }
}

#[cfg(test)]
mod fixture;

mod resources;
pub use resources::{NativePairOwner, RunError, Reclaim, CompletedNative};
pub(crate) use resources::{WorkerContext, WorkerMemory};

#[cfg(test)]
mod physical_fixture;
