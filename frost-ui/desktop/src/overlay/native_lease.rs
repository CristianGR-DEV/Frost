//! Standalone P1 native lease contract. CPU logical RGB payload only;
//! excludes X server/raw transport, GPU allocations and allocator overhead.
//! No optical flow or warp implemented; no integration into overlay.
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error { Invalid, Overflow, Budget, Allocation, Busy, Stale }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent { pub w: u32, pub h: u32 }
impl Extent {
    pub fn bytes(self, channels: usize) -> Result<usize, Error> {
        if self.w == 0 || self.h == 0 || channels == 0 { return Err(Error::Invalid); }
        usize::try_from(self.w).map_err(|_| Error::Overflow)?
            .checked_mul(usize::try_from(self.h).map_err(|_| Error::Overflow)?)
            .and_then(|n| n.checked_mul(channels)).ok_or(Error::Overflow)
    }
}
/// Host payload admission after fixed transport, before GPU allocations.
/// Native original reservation includes read scratch, queue, displayed and
/// worker-held unique native inputs. Worker references themselves are free.
/// Output and flow are separate classes, cannot consume original reserve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout { pub native: Extent, pub flow: Extent, pub originals: usize,
    pub outputs: usize, pub flow_buffers: usize }
impl Layout {
    pub fn budget(self) -> Result<(usize, usize), Error> {
        if self.originals < 2 || self.outputs == 0 || self.flow_buffers < 2 ||
           self.flow.w > self.native.w || self.flow.h > self.native.h { return Err(Error::Invalid); }
        let n=self.native.bytes(3)?; let l=self.flow.bytes(3)?;
        let reserve=n.checked_mul(self.originals).ok_or(Error::Overflow)?;
        let output=n.checked_mul(self.outputs).ok_or(Error::Overflow)?;
        let flow=l.checked_mul(self.flow_buffers).ok_or(Error::Overflow)?;
        let total=reserve.checked_add(output).and_then(|x|x.checked_add(flow)).ok_or(Error::Overflow)?;
        Ok((total,reserve))
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class { Original, Output, Flow }
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage { pub originals: usize, pub optional: usize }
struct Inner { total: usize, original_reserve: usize, usage: Mutex<Usage>, worker: AtomicBool }
#[derive(Clone)]
pub struct Pool(Arc<Inner>);
impl Pool {
    pub fn new(total: usize, original_reserve: usize) -> Result<Self,Error> {
        if original_reserve == 0 || original_reserve > total {return Err(Error::Invalid);}
        Ok(Self(Arc::new(Inner {total, original_reserve, usage: Mutex::new(Usage::default()),worker:AtomicBool::new(false)})))
    }
    pub fn admitted(layout: Layout, remaining: usize) -> Result<Self,Error> {
        let (required,reserve)=layout.budget()?;
        if required > remaining {return Err(Error::Budget);}
        Self::new(required,reserve)
    }
    pub fn usage(&self) -> Usage { *self.0.usage.lock().unwrap_or_else(|e|e.into_inner()) }
    fn reserve(&self, class: Class, bytes: usize) -> Result<Charge, Error> {
        if bytes == 0 {return Err(Error::Invalid);}
        let mut u=self.0.usage.lock().unwrap_or_else(|e|e.into_inner());
        let next=u.originals.checked_add(u.optional).and_then(|x|x.checked_add(bytes)).ok_or(Error::Overflow)?;
        if next > self.0.total {return Err(Error::Budget);}
        match class {
            Class::Original => u.originals += bytes,
            _ => {
                let v=u.optional.checked_add(bytes).ok_or(Error::Overflow)?;
                if v > self.0.total-self.0.original_reserve {return Err(Error::Budget);}
                u.optional=v;
            }
        }
        Ok(Charge {pool:self.clone(),class,bytes})
    }
    fn allocate(&self, class: Class, extent: Extent) -> Result<Buffer,Error> {
        let bytes=extent.bytes(3)?;
        let charge=self.reserve(class,bytes)?;
        Self::allocate_reserved(extent,charge)
    }
    fn allocate_reserved(extent:Extent,charge:Charge)->Result<Buffer,Error>{
        let bytes=extent.bytes(3)?;
        if charge.bytes!=bytes{return Err(Error::Invalid);}
        let mut pixels=Vec::new();
        pixels.try_reserve_exact(bytes).map_err(|_|Error::Allocation)?;
        // Payload contract only. Never retain unexpectedly enlarged capacity.
        if pixels.capacity()!=bytes {return Err(Error::Allocation);}
        pixels.resize(bytes,0);
        Ok(Buffer {pixels,extent,_charge:charge})
    }
    /// Reserve a prospective native source before any X read. Duplicate or
    /// failed read drops this reservation without allocating RGB pixels.
    pub fn prepare_capture(&self,extent:Extent)->Result<CapturePermit,Error>{
        let bytes=extent.bytes(3)?;
        Ok(CapturePermit{extent,charge:self.reserve(Class::Original,bytes)?})
    }
    pub fn drained(&self)->bool{
        self.usage()==Usage::default()&&!self.0.worker.load(Ordering::Acquire)
    }
    pub fn flow(&self, extent: Extent) -> Result<Buffer,Error> {self.allocate(Class::Flow,extent)}
    pub fn output(&self, extent: Extent) -> Result<Buffer,Error> {self.allocate(Class::Output,extent)}
    pub fn worker(&self) -> Result<WorkerLease, Error> {
        self.0.worker.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire)
            .map_err(|_|Error::Busy)?;
        Ok(WorkerLease(self.clone()))
    }
}
struct Charge { pool: Pool, class: Class, bytes: usize }
impl Drop for Charge {
    fn drop(&mut self) {
        let mut u=self.pool.0.usage.lock().unwrap_or_else(|e|e.into_inner());
        let v=if self.class==Class::Original {&mut u.originals}else{&mut u.optional};
        *v-=self.bytes;
    }
}
pub struct WorkerLease(Pool);
impl Drop for WorkerLease {
    fn drop(&mut self) {self.0.0.worker.store(false,Ordering::Release);}
}
/// Mutable only until converted to immutable frame. Vec ownership moves
/// into Arc<Buffer>; no copy of full pixels on Arc clone.
pub struct Buffer { pixels: Vec<u8>, extent: Extent, _charge: Charge }
impl Buffer {
    pub fn bytes(&self)->&[u8]{&self.pixels}
    pub fn bytes_mut(&mut self)->&mut [u8]{&mut self.pixels}
    pub fn extent(&self)->Extent{self.extent}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct SourceId { pub epoch:u64, pub seq:u64, pub at:Instant }
#[derive(Clone)]
pub struct Source { id:SourceId, buffer:Arc<Buffer> }
impl Source {
    pub fn id(&self)->SourceId{self.id}
    pub fn pixels(&self)->&[u8]{self.buffer.bytes()}
    pub fn extent(&self)->Extent{self.buffer.extent()}
    pub fn belongs_to(&self,pool:&Pool)->bool{
        Arc::ptr_eq(&self.buffer._charge.pool.0,&pool.0)
    }
    /// Legacy standalone helper still compares before allocating when caller
    /// already has data. Native X read path MUST use prepare_capture first.
    pub fn capture(pool:&Pool,extent:Extent,id:SourceId,raw:&[u8],
                   previous:Option<&Self>)->Result<Option<Self>,Error>{
        if same_native(pool,extent,id,raw,previous)? {return Ok(None);}
        let buffer=pool.allocate(Class::Original,extent)?;
        Ok(Some(Self::decode(id,raw,buffer)))
    }
    fn decode(id:SourceId,raw:&[u8],mut buffer:Buffer)->Self{
        for (src,dst) in raw.chunks_exact(4).zip(buffer.bytes_mut().chunks_exact_mut(3)){
            dst.copy_from_slice(&[src[2],src[1],src[0]]);
        }
        Self{id,buffer:Arc::new(buffer)}
    }
}
/// Pre-reserved *logical* native RGB payload. Raw XRGB belongs to fixed
/// transport allowance. Only distinct validated data allocates actual RGB.
pub struct CapturePermit{extent:Extent,charge:Charge}
impl CapturePermit{
    pub fn finish(self,id:SourceId,raw:&[u8],previous:Option<&Source>)->Result<Option<Source>,Error>{
        if same_native(&self.charge.pool,self.extent,id,raw,previous)? {return Ok(None);}
        let buffer=Pool::allocate_reserved(self.extent,self.charge)?;
        Ok(Some(Source::decode(id,raw,buffer)))
    }
}
fn same_native(pool:&Pool,extent:Extent,id:SourceId,raw:&[u8],previous:Option<&Source>)->Result<bool,Error>{
    if raw.len()!=extent.bytes(4)?||id.epoch==0||id.seq==0 {return Err(Error::Invalid);}
    if let Some(old)=previous{
        if !old.belongs_to(pool)||old.id.epoch!=id.epoch||old.extent()!=extent||
            old.id.seq>=id.seq||old.id.at>id.at{return Err(Error::Stale);}
        Ok(raw.chunks_exact(4).zip(old.pixels().chunks_exact(3))
            .all(|(p,rgb)|p[0]==rgb[2]&&p[1]==rgb[1]&&p[2]==rgb[0]))
    }else{Ok(false)}
}
#[derive(Clone)]
enum Pixels {
    NativeOriginal(Source),
    // Output must be separately admitted, produced by a future validated
    // native warp. Distinct from spatial scaling and ordinary originals.
    NativeGenerated { source:SourceId, produced:Arc<Buffer> },
    Spatial { source:SourceId, produced:Arc<Buffer> },
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Kind { Original, Generated, Spatial }
#[derive(Clone)]
pub struct Payload(Pixels);
impl Payload {
    pub fn original(source:Source)->Self{Self(Pixels::NativeOriginal(source))}
    pub fn native_generated(source: SourceId, extent:Extent, output:Buffer)->Result<Self,Error>{
        if output.extent()!=extent || output._charge.class!=Class::Output {return Err(Error::Invalid);}
        Ok(Self(Pixels::NativeGenerated {source,produced:Arc::new(output)}))
    }
    pub fn spatial(source:SourceId, extent:Extent, output:Buffer)->Result<Self,Error>{
        if output.extent()!=extent || output._charge.class!=Class::Output {return Err(Error::Invalid);}
        Ok(Self(Pixels::Spatial{source,produced:Arc::new(output)}))
    }
    pub fn id(&self)->SourceId {match &self.0 {Pixels::NativeOriginal(s)=>s.id,Pixels::NativeGenerated{source,..}|Pixels::Spatial{source,..}=>*source}}
    pub fn kind(&self)->Kind {match &self.0 {Pixels::NativeOriginal(_)=>Kind::Original,Pixels::NativeGenerated{..}=>Kind::Generated,Pixels::Spatial{..}=>Kind::Spatial}}
    pub fn extent(&self)->Extent {match &self.0 {Pixels::NativeOriginal(s)=>s.extent(),Pixels::NativeGenerated{produced,..}|Pixels::Spatial{produced,..}=>produced.extent()}}
    pub fn pixels(&self)->&[u8] {match &self.0 {Pixels::NativeOriginal(s)=>s.pixels(),Pixels::NativeGenerated{produced,..}|Pixels::Spatial{produced,..}=>produced.bytes()}}
}
/// One outstanding checked-copy ticket, absolute completion deadline.
/// The caller performs checked X11 copy; accepted completion is NOT scanout.
/// New epoch retires outstanding ticket, never credits stale events.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Ticket { epoch:u64, serial:u64, slot:u64, id:SourceId, kind:Kind, started:Instant, deadline:Instant, extent:Extent }
pub struct CopyGate { epoch:u64, extent:Extent, serial:u64, pending:Option<Ticket>, mapped_original:bool, last_seq:Option<u64>, last_slot:Option<u64>, last_original:Option<u64>, retired:bool }
impl CopyGate {
    pub fn new(epoch:u64,extent:Extent)->Self{Self{epoch,extent,serial:0,pending:None,mapped_original:false,last_seq:None,last_slot:None,last_original:None,retired:false}}
    pub fn reset(&mut self,epoch:u64,extent:Extent)->Result<(),Error>{
        if epoch<=self.epoch {return Err(Error::Stale);}
        self.epoch=epoch;self.extent=extent;self.pending=None;self.mapped_original=false;self.last_seq=None;self.last_slot=None;self.last_original=None;self.retired=false;Ok(())
    }
    pub fn begin(&mut self,p:&Payload,slot:u64,now:Instant,deadline:Instant,max_age:Duration, original_due:bool)->Result<Ticket,Error>{
        if self.pending.is_some() || (original_due && p.kind()==Kind::Generated){return Err(Error::Busy);}
        if self.retired || self.last_slot.is_some_and(|last|slot<=last) ||
            (p.kind()==Kind::Original && self.last_original.is_some_and(|last|p.id().seq<=last)) || self.last_seq.is_some_and(|seq|p.id().seq<seq) || p.id().epoch!=self.epoch || p.extent()!=self.extent || p.id().at>now ||
            now>=deadline || now.duration_since(p.id().at)>=max_age ||
            (p.kind()==Kind::Generated&&!self.mapped_original){return Err(Error::Stale);}
        let deadline=deadline.min(p.id().at.checked_add(max_age).ok_or(Error::Overflow)?);
        if now>=deadline{return Err(Error::Stale);}
        self.serial=self.serial.checked_add(1).ok_or(Error::Overflow)?;
        let t=Ticket{epoch:self.epoch,serial:self.serial,slot,id:p.id(),kind:p.kind(),started:now,deadline,extent:self.extent};
        self.last_slot=Some(slot);self.pending=Some(t);Ok(t)
    }
    pub fn complete(&mut self,t:Ticket,now:Instant,checked:bool)->Result<Kind,Error>{
        if self.pending!=Some(t) || t.epoch!=self.epoch {return Err(Error::Stale);}
        self.pending=None;
        if !checked || now>=t.deadline || now<t.started {self.mapped_original=false;return Err(Error::Stale);}
        if matches!(t.kind,Kind::Original|Kind::Spatial){self.mapped_original=true;}
        if t.kind==Kind::Original{self.last_original=Some(t.id.seq);}
        self.last_seq=Some(t.id.seq);Ok(t.kind)
    }
    pub fn retire(&mut self){self.pending=None;self.mapped_original=false;self.retired=true;}
}

#[cfg(test)]
mod tests {
 use super::*;
 const E:Extent=Extent{w:4,h:3};
 fn id(epoch:u64,seq:u64,at:Instant)->SourceId{SourceId{epoch,seq,at}}
 fn source(pool:&Pool,seq:u64,at:Instant)->Source{Source::capture(pool,E,id(1,seq,at),&[1;48],None).unwrap().unwrap()}
 #[test] fn exact_layout_and_overflow(){
   for (w,h,n,l) in [(1920,1080,6_220_800,1_555_200),(3840,2160,24_883_200,6_220_800),(7680,4320,99_532_800,24_883_200)] {
    let layout=Layout{native:Extent{w,h},flow:Extent{w:w/2,h:h/2},originals:4,outputs:2,flow_buffers:2};
    assert_eq!(layout.budget().unwrap(),(6*n+2*l,4*n));
    assert!(matches!(Pool::admitted(layout,6*n+2*l-1),Err(Error::Budget)));
    assert!(Pool::admitted(layout,6*n+2*l).is_ok());
   }
   assert_eq!((Extent{w:u32::MAX,h:u32::MAX}).bytes(4),Err(Error::Overflow));
   assert_eq!((Extent{w:0,h:1}).bytes(3),Err(Error::Invalid));
 }
 #[test] fn clone_and_original_priority(){
    let pool=Pool::new(108,72).unwrap();
    let t=Instant::now();
    let a=source(&pool,1,t);let b=a.clone();let extra=pool.output(E).unwrap();
    assert_eq!(pool.usage(),Usage{originals:36,optional:36});
    assert!(matches!(pool.flow(E),Err(Error::Budget)));
    let c=source(&pool,2,t);
    assert_eq!(pool.usage(),Usage{originals:72,optional:36});
    assert!(matches!(Source::capture(&pool,E,id(1,3,t),&[2;48],None),Err(Error::Budget)));
    drop(a);assert_eq!(pool.usage().originals,72);
    drop(b);assert_eq!(pool.usage().originals,36);
    drop(c);drop(extra);assert_eq!(pool.usage(),Usage::default());
 }
 #[test] fn native_unsampled_change_and_padding(){
    let pool=Pool::new(200,150).unwrap();let t=Instant::now();let mut raw=[0;48];
    raw[3]=11;let a=Source::capture(&pool,E,id(1,1,t),&raw,None).unwrap().unwrap();
    raw[3]=44;assert!(Source::capture(&pool,E,id(1,2,t),&raw,Some(&a)).unwrap().is_none());
    raw[0]=23; // top-left may not be sampled by 50% nearest center
    let b=Source::capture(&pool,E,id(1,2,t),&raw,Some(&a)).unwrap().unwrap();
    assert_eq!(&b.pixels()[..3],&[0,0,23]);assert_eq!(b.pixels().len(),36);
    assert!(matches!(Source::capture(&pool,E,id(2,3,t),&raw,Some(&b)),Err(Error::Stale)));
    assert!(matches!(Source::capture(&pool,E,id(1,3,t),&raw[..47],Some(&b)),Err(Error::Invalid)));
    assert_eq!(pool.usage().originals,72);
 }
 #[test] fn worker_survives_epoch_and_dropped_buffers(){
    let pool=Pool::new(144,72).unwrap();let t=Instant::now();
    let worker=pool.worker().unwrap();let a=source(&pool,1,t);let detached=a.clone();drop(a);
    assert_eq!(pool.usage().originals,36);let mut gate=CopyGate::new(1,E);gate.reset(2,E).unwrap();
    assert!(matches!(pool.worker(),Err(Error::Busy)));
    drop(detached);drop(worker);assert!(pool.worker().is_ok());assert_eq!(pool.usage(),Usage::default());
 }
 #[test] fn typed_outputs_and_ack(){
    let pool=Pool::new(216,108).unwrap();let t=Instant::now();let delay=Duration::from_millis(20);let age=Duration::from_millis(100);
    let first=Payload::original(source(&pool,1,t));
    let g=Payload::native_generated(id(1,2,t),E,pool.output(E).unwrap()).unwrap();
    let mut gate=CopyGate::new(1,E);
    assert!(Payload::native_generated(id(1,2,t),E,pool.flow(E).unwrap()).is_err());
    assert_eq!(pool.usage().optional,36);
    assert_eq!(gate.begin(&g,2,t,t+delay,age,false),Err(Error::Stale));
    let ticket=gate.begin(&first,1,t,t+delay,age,true).unwrap();
    assert_eq!(gate.begin(&g,2,t,t+delay,age,false),Err(Error::Busy));
    assert_eq!(gate.complete(ticket,t+Duration::from_millis(1),true),Ok(Kind::Original));
    assert_eq!(gate.begin(&first,2,t,t+delay,age,false),Err(Error::Stale));
    assert_eq!(gate.complete(ticket,t,true),Err(Error::Stale));
    assert_eq!(gate.begin(&g,2,t,t+delay,age,true),Err(Error::Busy));
    let next=gate.begin(&g,2,t,t+delay,age,false).unwrap();
    assert_eq!(gate.complete(next,t+delay,true),Err(Error::Stale));
    assert_eq!(gate.begin(&g,2,t,t+delay,age,false),Err(Error::Stale));
    let newer=Payload::original(source(&pool,3,t));
    let ticket=gate.begin(&newer,3,t,t+delay,age,false).unwrap();
    gate.reset(2,E).unwrap();
    assert_eq!(gate.complete(ticket,t,true),Err(Error::Stale));
    assert_eq!(gate.begin(&first,4,t,t+delay,age,false),Err(Error::Stale));
    drop(first);drop(g);drop(newer);assert_eq!(pool.usage(),Usage::default());
 }
 #[test] fn age_deadline_and_failure_release(){
    let pool=Pool::new(180,108).unwrap();let t=Instant::now();let a=Payload::original(source(&pool,1,t));
    let mut gate=CopyGate::new(1,E);
    let now=t+Duration::from_millis(90);let age=Duration::from_millis(100);
    let ticket=gate.begin(&a,1,now,t+Duration::from_secs(1),age,false).unwrap();
    assert_eq!(gate.complete(ticket,t+age,true),Err(Error::Stale));
    let ticket=gate.begin(&a,2,now,t+Duration::from_secs(1),age,false).unwrap();
    assert_eq!(gate.complete(ticket,now,false),Err(Error::Stale));
    gate.retire();assert_eq!(gate.begin(&a,3,now,t+Duration::from_secs(1),age,false),Err(Error::Stale));drop(a);assert_eq!(pool.usage(),Usage::default());
 }
}
