//! Inactive P1 capture/flow-input prototype. Native originals never pass
//! through the reduced flow input. No optical flow or native warp here.
//! All tests are standalone; no X server/GPU or active overlay integration.
#![allow(dead_code)]
#[path = "native_lease.rs"]
mod lease;
pub(super) use lease::{Error,Extent,Layout,Source,SourceId,Usage};
use lease::{Buffer,CapturePermit,Pool,WorkerLease};
#[cfg(feature="native-pair-worker-experimental")]
pub(super) use lease::{Payload,Kind,CopyGate};
use std::time::Instant;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct Admission{
    /// Exact current conservative transport convention: two source XRGB
    /// and four output XRGB buffers, same native geometry (no spatial scale).
    pub fixed_transport:usize,
    /// Caller accounts separately for HUD/metadata/allocator/driver overhead.
    pub other_fixed:usize,
    pub lease_payload:usize,
    pub original_reserve:usize,
    pub total_payload:usize,
}
impl Admission{
    fn checked(layout:Layout, available:usize, logical_lease_limit:usize,other_fixed:usize)->Result<Self,Error>{
        // Fixed transport declaration is non-optional. Source raw SHM/
        // GetImage are covered here; don't count raw as source RGB lease.
        let fixed_transport=layout.native.bytes(4)?.checked_mul(6).ok_or(Error::Overflow)?;
        let(lease_payload,original_reserve)=layout.budget()?;
        let total_payload=fixed_transport.checked_add(other_fixed)
            .and_then(|n|n.checked_add(lease_payload)).ok_or(Error::Overflow)?;
        if total_payload>available||lease_payload>logical_lease_limit{return Err(Error::Budget);}
        Ok(Self{fixed_transport,other_fixed,lease_payload,original_reserve,total_payload})
    }
}
/// Owner retains this session until all detached old leases actually retire.
/// No public pool clone, no second worker or new epoch while old charge lives.
pub(super) struct CaptureSession{
    epoch:u64,layout:Layout,pool:Pool,admission:Admission,previous:Option<Source>,
    next_seq:u64,retired:bool,
}
impl CaptureSession{
    pub fn new(epoch:u64,layout:Layout,available:usize,logical_lease_limit:usize,other_fixed:usize)->Result<Self,Error>{
        if epoch==0||layout.originals<4{return Err(Error::Invalid);}
        // At least 4 native leases: source pair, pending/displayed and
        // incoming reservation. Distinct attached planner slots may require
        // more; caller calculates that before enabling, no silent eviction.
        let admission=Admission::checked(layout,available,logical_lease_limit,other_fixed)?;
        let pool=Pool::admitted(layout,admission.lease_payload)?;
        Ok(Self{epoch,layout,pool,admission,previous:None,next_seq:1,retired:false})
    }
    pub fn admission(&self)->Admission{self.admission}
    pub fn usage(&self)->Usage{self.pool.usage()}
    /// Must precede GetImage/SHM read. Earliest conservative source time is
    /// start, not a fictional application frame-production timestamp.
    pub fn begin(&mut self,start:Instant)->Result<Prepared<'_>,Error>{
        if self.retired||self.previous.as_ref().is_some_and(|p|start<p.id().at){return Err(Error::Stale);}
        let id=SourceId{epoch:self.epoch,seq:self.next_seq,at:start};
        // Check the sequence increment before accepting/copying pixels.
        let next_seq=self.next_seq.checked_add(1).ok_or(Error::Overflow)?;
        let permit=self.pool.prepare_capture(self.layout.native)?;
        Ok(Prepared{owner:self,permit,id,next_seq})
    }
    /// Exact native pixels for a selected original; no low-resolution scaler.
    /// Caller uses existing admitted upload Vec, doesn't allocate another
    /// full image. Freshness/slot deadline and HUD paint stay owner-side.
    pub fn pack_original(&self,source:&Source,bgrx:&mut[u8])->Result<(),Error>{
        if self.retired||!source.belongs_to(&self.pool)||source.id().epoch!=self.epoch||
            source.extent()!=self.layout.native{return Err(Error::Stale);}
        if bgrx.len()!=self.layout.native.bytes(4)?{return Err(Error::Invalid);}
        for (src,dst) in source.pixels().chunks_exact(3).zip(bgrx.chunks_exact_mut(4)){
            dst.copy_from_slice(&[src[2],src[1],src[0],0]);
        }
        Ok(())
    }
    /// Obtain one detached flow-input pair for the worker. Native source
    /// Arc references remain charged; low input buffers are separately
    /// admitted. Never pass these reduced RGB inputs as original output.
    pub fn flow_pair(&self,left:Source,right:Source)->Result<FlowPair,Error>{
        if self.retired||!left.belongs_to(&self.pool)||!right.belongs_to(&self.pool)||
            left.id().epoch!=self.epoch||right.id().epoch!=self.epoch||
            left.extent()!=self.layout.native||right.extent()!=self.layout.native||
            left.id().seq>=right.id().seq||left.id().at>=right.id().at{
            return Err(Error::Stale);
        }
        let worker=self.pool.worker()?;
        // Reserve both low buffers before deriving either input. Partial
        // allocation errors drop all successful charges automatically.
        let mut a=self.pool.flow(self.layout.flow)?;
        let mut b=self.pool.flow(self.layout.flow)?;
        sample_center(&left,&mut a)?;
        sample_center(&right,&mut b)?;
        Ok(FlowPair{left,right,a,b,_worker:worker})
    }
    #[cfg(feature="native-pair-worker-experimental")]
    pub fn native_work(&self,left:Source,right:Source)->Result<NativeWork,Error>{
        let pair=self.flow_pair(left,right)?;
        // Pre-admit the only generated output before any GPU work. A failure
        // returns the lower inputs and worker lease automatically.
        let output=self.pool.output(self.layout.native)?;
        Ok(NativeWork{pair,output})
    }
    pub fn retire(&mut self){self.retired=true;self.previous=None;}
    pub fn drained(&self)->bool{self.pool.drained()}
    /// Preserve old pool until detached source + flow + worker are released.
    /// No new pool during old epoch teardown; failed reconfig stays retired.
    pub fn reconfigure(&mut self,epoch:u64,layout:Layout,available:usize,logical_lease_limit:usize,other_fixed:usize)->Result<(),Error>{
        if !self.retired||epoch<=self.epoch{return Err(Error::Stale);}
        if !self.drained(){return Err(Error::Busy);}
        let new=Self::new(epoch,layout,available,logical_lease_limit,other_fixed)?;
        *self=new;Ok(())
    }
}
/// Exclusive borrow prevents a second preflight while a raw read is pending.
/// Drop before finish (read failure/stop) releases reservation unchanged.
pub(super) struct Prepared<'a>{
    owner:&'a mut CaptureSession,permit:CapturePermit,id:SourceId,next_seq:u64,
}
impl Prepared<'_>{
    pub fn finish(self,raw:&[u8])->Result<Option<Source>,Error>{
        let distinct=self.permit.finish(self.id,raw,self.owner.previous.as_ref())?;
        if let Some(ref s)=distinct{
            self.owner.previous=Some(s.clone()); // same Arc, no full copy
            self.owner.next_seq=self.next_seq;
        }
        Ok(distinct)
    }
}
/// Low-resolution inputs may be sent to a *future* verified field estimator.
/// Do not construct generated output from a resized low-RGB image.
/// No output generation API in this module.
pub(super) struct FlowPair{
    left:Source,right:Source,a:Buffer,b:Buffer,_worker:WorkerLease,
}
impl FlowPair{
    pub fn sources(&self)->(&Source,&Source){(&self.left,&self.right)}
    pub fn inputs(&self)->(&[u8],&[u8]){(self.a.bytes(),self.b.bytes())}
    pub fn extent(&self)->Extent{self.a.extent()}
}
/// Exact sources, derived low inputs and one pre-admitted output are kept
/// together. No public constructor accepts arbitrary lower RGB data.
#[cfg(feature="native-pair-worker-experimental")]
pub(super) struct NativeWork{pair:FlowPair,output:Buffer}
#[cfg(feature="native-pair-worker-experimental")]
impl NativeWork{
    pub fn sources(&self)->(&Source,&Source){self.pair.sources()}
    pub fn low_extent(&self)->Extent{self.pair.extent()}
    pub fn inputs_and_output(&mut self)->([&[u8];2],[&[u8];2],&mut[u8]){
        let (a,b)=self.pair.sources();let (la,lb)=self.pair.inputs();
        ([a.pixels(),b.pixels()],[la,lb],self.output.bytes_mut())
    }
    pub fn finish(self)->Result<Payload,Error>{
        let left=self.pair.sources().0;
        Payload::native_generated(left.id(),left.extent(),self.output)
    }
}
fn center_coord(dst:u32,source:u32,scaled:u32)->Result<usize,Error>{
    if dst>=scaled||source==0||scaled==0||scaled>source{return Err(Error::Invalid);}
    // floor((2*dst+1)*source/(2*scaled)) equals
    // floor((dst*source+floor(source/2))/scaled). Checked u64 avoids
    // a software 128-bit divide per low-resolution pixel.
    let numerator=u64::from(dst).checked_mul(u64::from(source))
        .and_then(|x|x.checked_add(u64::from(source/2))).ok_or(Error::Overflow)?;
    let at=numerator/u64::from(scaled);
    usize::try_from(at).map_err(|_|Error::Overflow)
}
fn sample_center(src:&Source,dst:&mut Buffer)->Result<(),Error>{
    let s=src.extent();let d=dst.extent();
    if d.w>s.w||d.h>s.h||dst.bytes().len()!=d.bytes(3)?||
        src.pixels().len()!=s.bytes(3)?{return Err(Error::Invalid);}
    let sw=usize::try_from(s.w).map_err(|_|Error::Overflow)?;
    let dw=usize::try_from(d.w).map_err(|_|Error::Overflow)?;
    for y in 0..d.h{
        let sy=center_coord(y,s.h,d.h)?;
        let srow=sy.checked_mul(sw).and_then(|x|x.checked_mul(3)).ok_or(Error::Overflow)?;
        let drow=usize::try_from(y).map_err(|_|Error::Overflow)?
            .checked_mul(dw).and_then(|x|x.checked_mul(3)).ok_or(Error::Overflow)?;
        for x in 0..d.w{
            let sx=center_coord(x,s.w,d.w)?;
            let si=srow+sx*3;
            let di=drow+usize::try_from(x).map_err(|_|Error::Overflow)?*3;
            // Checked extent and center bounds guarantee valid indices.
            dst.bytes_mut()[di..di+3].copy_from_slice(&src.pixels()[si..si+3]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::time::Duration;
    const MIB:usize=1024*1024;
    fn layout(w:u32,h:u32,fw:u32,fh:u32)->Layout{
        Layout{native:Extent{w,h},flow:Extent{w:fw,h:fh},originals:4,outputs:1,flow_buffers:2}
    }
    fn small()->CaptureSession{CaptureSession::new(1,layout(5,3,2,2),4096,1024,0).unwrap()}
    fn raw(extent:Extent)->Vec<u8>{
        let mut x=vec![0;extent.bytes(4).unwrap()];
        for (i,p) in x.chunks_exact_mut(4).enumerate(){
            p.copy_from_slice(&[(i*3%255) as u8,(i*7%255) as u8,(i*13%255) as u8,99]);
        }
        x
    }
    #[test] fn exact_admission_1080_4k_8k(){
        for(w,h,n,l) in [(1920,1080,6_220_800,1_555_200),(3840,2160,24_883_200,6_220_800),(7680,4320,99_532_800,24_883_200)]{
            let a=layout(w,h,w/2,h/2);let fixed=usize::try_from(w).unwrap()*usize::try_from(h).unwrap()*4*6;
            let host=5*n+2*l;let total=fixed+host+1024;
            assert_eq!(Admission::checked(a,total,host,1024).unwrap(),Admission{
                fixed_transport:fixed,other_fixed:1024,lease_payload:host,
                original_reserve:4*n,total_payload:total});
            assert!(matches!(CaptureSession::new(1,a,total-1,host,1024),Err(Error::Budget)));
            assert!(matches!(CaptureSession::new(1,a,total,host-1,1024),Err(Error::Budget)));
            if w>=3840{assert!(matches!(CaptureSession::new(1,a,total,64*MIB,1024),Err(Error::Budget)));}
        }
    }
    #[test] fn odd_native_exact_padding_and_unsampled_motion(){
        let mut session=small();let t=Instant::now();let extent=session.layout.native;
        let mut x=raw(extent);let a=session.begin(t).unwrap().finish(&x).unwrap().unwrap();
        let mut packed=vec![0;x.len()];session.pack_original(&a,&mut packed).unwrap();
        for (src,dst) in x.chunks_exact(4).zip(packed.chunks_exact(4)){assert_eq!(&src[..3],&dst[..3]);assert_eq!(dst[3],0);}
        for p in x.chunks_exact_mut(4){p[3]=11;}
        assert!(session.begin(t+Duration::from_millis(1)).unwrap().finish(&x).unwrap().is_none());
        x[0]^=255; // (0,0) not sampled by 5x3 -> 2x2 center input
        let b=session.begin(t+Duration::from_millis(2)).unwrap().finish(&x).unwrap().unwrap();
        assert_eq!(b.id().seq,2);
        let pair=session.flow_pair(a.clone(),b.clone()).unwrap();
        assert_eq!(pair.inputs().0,pair.inputs().1); // reduced flow unchanged, full source changed!
        assert_ne!(a.pixels(),b.pixels());
        session.pack_original(&b,&mut packed).unwrap();assert_eq!(packed[0],x[0]);
        assert!(matches!(session.flow_pair(a,b),Err(Error::Busy)));
        drop(pair);assert_eq!(session.usage().optional,0);
    }
    #[test] fn pressure_before_any_raw_read_and_reservation_drop(){
        let mut session=small();let t=Instant::now();let extent=session.layout.native;
        let native=extent.bytes(3).unwrap();let mut x=raw(extent);let mut frames=Vec::new();
        // Lease pool original may borrow optional bytes; exhaust exact
        // total without silently evicting any outstanding source.
        let mut i=0u64;
        loop{
            x[0]=i as u8;
            let prep=match session.begin(t+Duration::from_millis(i)){
                Ok(p)=>p,Err(Error::Budget)=>break,Err(e)=>panic!("{e:?}"),
            };
            frames.push(prep.finish(&x).unwrap().unwrap());i+=1;
        }
        assert!(i>=4);
        assert!(session.usage().originals>=4*native);
        assert!(session.begin(t+Duration::from_millis(i)).is_err());
        drop(frames);
        let usage=session.usage();
        let reservation=session.begin(t+Duration::from_millis(i)).unwrap();
        assert_eq!(reservation.owner.usage().originals,usage.originals+native);
        drop(reservation);
        assert_eq!(session.usage(),usage);
        let p=session.begin(t+Duration::from_millis(i)).unwrap();
        assert!(matches!(p.finish(&x[..x.len()-1]),Err(Error::Invalid)));
        assert_eq!(session.usage(),usage);
        // Current source was not modified by the malformed read.
        assert_eq!(session.previous.as_ref().unwrap().id().seq,i);
    }
    #[test] fn resize_holds_old_worker_and_sources_until_drained(){
        let mut session=small();let t=Instant::now();let mut x=raw(session.layout.native);
        let a=session.begin(t).unwrap().finish(&x).unwrap().unwrap();
        x[2]^=1;let b=session.begin(t+Duration::from_millis(1)).unwrap().finish(&x).unwrap().unwrap();
        let old=a.clone();let pair=session.flow_pair(a,b).unwrap();
        let next=layout(7,5,3,2);session.retire();
        assert!(matches!(session.begin(t),Err(Error::Stale)));
        assert!(matches!(session.reconfigure(2,next,4096,1024,0),Err(Error::Busy)));
        drop(pair);
        assert!(matches!(session.reconfigure(2,next,4096,1024,0),Err(Error::Busy)));
        drop(old);assert!(session.drained());
        assert!(matches!(session.reconfigure(2,next,1,1024,0),Err(Error::Budget)));
        assert!(session.drained());
        session.reconfigure(2,next,4096,1024,0).unwrap();
        let z=raw(next.native);let first=session.begin(t).unwrap().finish(&z).unwrap().unwrap();
        assert_eq!(first.id().epoch,2);assert_eq!(first.id().seq,1);
    }
    #[test] fn independent_pool_and_output_geometry_reject(){
        let mut a=small();let mut b=small();let t=Instant::now();let x=raw(a.layout.native);
        let first=a.begin(t).unwrap().finish(&x).unwrap().unwrap();
        let second=b.begin(t).unwrap().finish(&x).unwrap().unwrap();
        let mut dst=vec![0;x.len()];
        assert_eq!(b.pack_original(&first,&mut dst),Err(Error::Stale));
        assert_eq!(a.pack_original(&first,&mut dst[..x.len()-1]),Err(Error::Invalid));
        assert!(matches!(a.flow_pair(first,second),Err(Error::Stale)));
        assert_eq!(center_coord(u32::MAX-1,u32::MAX,u32::MAX).unwrap(),(u32::MAX-1)as usize);
    }
    #[test] fn full_401x201_source_remains_exact_with_half_flow(){
       let mut session=CaptureSession::new(1,layout(401,201,200,100),64*MIB,64*MIB,0).unwrap();
       let t=Instant::now();let mut x=raw(session.layout.native);
       let a=session.begin(t).unwrap().finish(&x).unwrap().unwrap();
       x[0]^=1;let b=session.begin(t+Duration::from_millis(1)).unwrap().finish(&x).unwrap().unwrap();
       let pair=session.flow_pair(a,b.clone()).unwrap();
       assert_eq!(pair.extent(),Extent{w:200,h:100});
       assert_eq!(pair.inputs().1.len(),200*100*3);
       let mut packed=vec![0;x.len()];session.pack_original(&b,&mut packed).unwrap();
       for (p,q) in x.chunks_exact(4).zip(packed.chunks_exact(4)){assert_eq!(&p[..3],&q[..3]);}
    }
    #[test] fn center_coordinate_matches_wide_reference(){
        for source in 1..=64u32{for scaled in 1..=source{for dst in 0..scaled{
            let expected=((2*u128::from(dst)+1)*u128::from(source)/(2*u128::from(scaled)))as usize;
            assert_eq!(center_coord(dst,source,scaled).unwrap(),expected);
        }}}
    }
}
