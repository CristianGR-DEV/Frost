//! Inactive native-pair worker seam. No existing overlay call and no new
//! device/queue. Native pixels, flow input, and one admitted output travel
//! together. Only the owning worker can execute, and only the presentation
//! owner may accept a timely result, after originals have priority.
#![allow(dead_code)]
use super::native_capture::{Admission,CaptureSession,Extent,Error,Kind,NativeWork,Payload,Source,SourceId};
use frost_vulkan_demo::{adapters::DeviceKey,native_pair::{CompletedNative,NativePairOwner,PairId,Reclaim,Reject,RunError}};
use std::time::{Duration,Instant};

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub(super) enum Route{CounterPilot,NoCounterPilot}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub(super) enum Refusal{Disabled,Geometry,Identity,Host(Error),Busy,OriginalDue,Stale,Deadline,NoCounterInactive,WrongOutput}
fn geometry(native:Extent,low:Extent)->bool{
    native.w>0&&native.h>0&&native.w<=1920&&native.h<=1080&&
        low.w>0&&low.h>0&&low.w<=1280&&low.h<=720&&low.w<=native.w&&low.h<=native.h&&
        native.w<=4*low.w&&native.h<=4*low.h
}
/// 1080/720 are narrow experimental pilot limits, NOT product resolution caps.
/// No-counter evidence is an assessment only; it cannot open the existing
/// no-counter worker, which is deliberately not yet wired or hardware-tested.
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub(super) enum EvidenceOrigin{Physical,SoftwareFixture}
#[derive(Clone,Copy,Debug)]
pub(super) struct PhysicalEvidence{
    pub origin:EvidenceOrigin,
    pub distinct_samples:usize,
    // Source-only baseline vs processed comparable source rate, plus
    // validated useful output, measured in the same delivery domain.
    pub source_before_mfps:u64,
    pub source_after_mfps:u64,
    pub useful_after_mfps:u64,
    pub source_before_p95:Duration,
    pub source_after_p95:Duration,
    pub fence_p95:Duration,
    pub end_to_end_p95:Duration,
    pub slot_budget:Duration,
    pub measured_host_available:usize,
    pub actual_gpu_allocation:usize,
    pub measured_gpu_budget:usize,
    // True for shared-memory/iGPU. Unknown sharing is not free memory.
    pub shared_memory:Option<bool>,
}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub(super) enum Assessment{Missing,SoftwareOnly,Geometry,Budget,TooFewSamples,NoUsefulGain,Deadline,EligibleEvidenceOnly}
pub(super) fn assess_no_counter(native:Extent,low:Extent,host:Admission,e:Option<PhysicalEvidence>)->Assessment{
    if !geometry(native,low){return Assessment::Geometry;}
    let Some(e)=e else{return Assessment::Missing;};
    if e.origin!=EvidenceOrigin::Physical{return Assessment::SoftwareOnly;}
    let Some(shared)=e.shared_memory else{return Assessment::Budget;};
    // Host Admission explicitly excludes GPU allocation bytes here; shared
    // heap adds the actual allocation once, not a fictional free allowance.
    let combined=host.total_payload.checked_add(if shared{e.actual_gpu_allocation}else{0});
    if e.actual_gpu_allocation==0||e.measured_gpu_budget<e.actual_gpu_allocation||
        combined.is_none_or(|v|v>e.measured_host_available){return Assessment::Budget;}
    if e.distinct_samples<16{return Assessment::TooFewSamples;}
    let before=u128::from(e.source_before_mfps);
    if before==0||u128::from(e.source_after_mfps)*100<before*95||
        u128::from(e.useful_after_mfps)*100<before*120||
        e.source_before_p95.is_zero()||e.source_after_p95.is_zero()||
        e.source_after_p95.as_nanos()*100>e.source_before_p95.as_nanos()*110{
        return Assessment::NoUsefulGain;
    }
    if e.fence_p95.is_zero()||e.end_to_end_p95<e.fence_p95||
        e.end_to_end_p95>e.slot_budget||e.slot_budget.is_zero(){return Assessment::Deadline;}
    Assessment::EligibleEvidenceOnly
}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub(super) struct Ticket{
    pair:PairId,left:SourceId,right:SourceId,slot:u64,deadline:Instant,native:Extent,low:Extent,
}
pub(super) struct NativeJob{ticket:Ticket,work:NativeWork}
impl NativeJob{
    pub fn identity(&self)->PairId{self.ticket.pair}
    pub fn extents(&self)->(Extent,Extent){(self.ticket.native,self.ticket.low)}
}
/// One admitted slot at a time; no delayed queue. A missed-original request
/// never schedules generated work. Neither a timeout nor a fatal result
/// acknowledges the ticket while a device may still hold the pair.
pub(super) struct WorkerGate{
    epoch:u64,key:DeviceKey,native:Extent,low:Extent,field_epoch:i32,
    last_slot:Option<u64>,last_right:Option<u64>,pending:Option<Ticket>,retired:bool,
}
impl WorkerGate{
    pub fn new(opt_in:bool,route:Route,epoch:u64,key:DeviceKey,native:Extent,low:Extent)->Result<Self,Refusal>{
        if !opt_in{return Err(Refusal::Disabled);}
        if route==Route::NoCounterPilot{return Err(Refusal::NoCounterInactive);}
        if epoch==0||key.device_uuid==[0;16]||key.driver_uuid==[0;16]{return Err(Refusal::Identity);}
        if !geometry(native,low){return Err(Refusal::Geometry);}
        Ok(Self{epoch,key,native,low,field_epoch:0,last_slot:None,last_right:None,pending:None,retired:false})
    }
    pub fn reserve(&mut self,session:&CaptureSession,left:Source,right:Source,slot:u64,
        now:Instant,deadline:Instant,max_age:Duration,original_due:bool)->Result<NativeJob,Refusal>{
        if original_due{return Err(Refusal::OriginalDue);}
        if self.pending.is_some(){return Err(Refusal::Busy);}
        let(a,b)=(left.id(),right.id());
        if self.retired||a.epoch!=self.epoch||b.epoch!=self.epoch||a.seq>=b.seq||
            a.at>=b.at||b.at>now||left.extent()!=self.native||right.extent()!=self.native||
            self.last_right.is_some_and(|seq|a.seq<seq)||self.last_slot.is_some_and(|last|slot<=last){
            return Err(Refusal::Stale);
        }
        let deadline=deadline.min(a.at.checked_add(max_age).ok_or(Refusal::Deadline)?);
        if deadline<=now{return Err(Refusal::Deadline);}
        let field_epoch=self.field_epoch.checked_add(1).ok_or(Refusal::Stale)?;
        // CaptureSession independently verifies both same-pool native sources,
        // consumes a single worker lease and pre-admits both low inputs+output.
        let work=session.native_work(left,right).map_err(Refusal::Host)?;
        if work.low_extent()!=self.low{return Err(Refusal::Geometry);}
        let pair=PairId{device:self.key,source_epoch:self.epoch,first:a.seq,second:b.seq,field_epoch};
        let ticket=Ticket{pair,left:a,right:b,slot,deadline,native:self.native,low:self.low};
        self.field_epoch=field_epoch;self.last_slot=Some(slot);self.last_right=Some(b.seq);self.pending=Some(ticket);
        Ok(NativeJob{ticket,work})
    }
    pub fn retire(&mut self){self.retired=true;/* retain pending identity until actual worker retirement */}
    pub fn drained(&self)->bool{self.pending.is_none()}
    /// Caller still has to use CopyGate and a checked real X11 copy. This
    /// return is a CPU candidate lease, NOT generated FPS or scan-out.
    pub fn accept(&mut self,reply:Reply,now:Instant,original_due:bool)->Result<Option<Payload>,Refusal>{
        let ticket=reply.ticket();
        if self.pending!=Some(ticket){return Err(Refusal::Stale);}
        match reply{
            Reply::Pending(_)|Reply::Fatal(_)=>return Ok(None),
            Reply::Rejected(_)=>{self.pending=None;return Ok(None);}
            Reply::Ready{payload,complete,..}=>{
                self.pending=None;
                if self.retired||now>=ticket.deadline||now<ticket.right.at||original_due{return Ok(None);}
                if complete.info.id!=ticket.pair||payload.kind()!=Kind::Generated||payload.id()!=ticket.left||
                    payload.extent()!=ticket.native||ticket.pair.source_epoch!=self.epoch{return Err(Refusal::WrongOutput);}
                Ok(Some(payload))
            }
        }
    }
    /// Only call after the owning runner has actually retired and its pending
    /// leases were dropped; this is not a timeout/cancellation shortcut.
    pub fn worker_retired(&mut self,ticket:Ticket)->Result<(),Refusal>{
        if !self.retired||self.pending!=Some(ticket){return Err(Refusal::Stale);}
        self.pending=None;Ok(())
    }
}
pub(super) enum Reply{
    Ready{ticket:Ticket,payload:Payload,complete:CompletedNative},Rejected(Ticket),Pending(Ticket),Fatal(Ticket),
}
impl Reply{
    fn ticket(&self)->Ticket{
        match self {Self::Ready{ticket,..}|Self::Rejected(ticket)|Self::Pending(ticket)|Self::Fatal(ticket)=>*ticket}
    }
}
/// Worker owns the borrowed-device GPU resources and retains the exact lease
/// while a submitted fence is pending. Field destruction order is important:
/// owner retires/drains FIRST, then the pending CPU source/output leases drop.
pub(super) struct NativeRunner<'gpu>{
    owner:NativePairOwner<'gpu>,pending:Option<NativeJob>,
}
impl<'gpu> NativeRunner<'gpu>{
    pub fn new(owner:NativePairOwner<'gpu>)->Self{Self{owner,pending:None}}
    pub fn execute(&mut self,mut job:NativeJob,radius:i32,initially_approved:bool,
        recheck:impl FnOnce()->Option<Duration>)->Reply{
        let t=job.ticket;
        if self.pending.is_some(){return Reply::Rejected(t);}
        if !initially_approved||Instant::now()>=t.deadline{return Reply::Rejected(t);}
        let p=self.owner.plan();
        if p.identity().device!=t.pair.device||p.native_size()!=[t.native.w,t.native.h]||
            p.low_size()!=[t.low.w,t.low.h]{return Reply::Rejected(t);}
        if p.identity()!=t.pair{
            if let Err(e)=self.owner.retarget(t.pair){
                return match e{
                    RunError::Poisoned|RunError::Vulkan(_)|RunError::Rejected(Reject::Pending)=>{
                        self.pending=Some(job);Reply::Fatal(t)
                    },_=>Reply::Rejected(t),
                };
            }
        }
        // No API accepts externally supplied low frames. Work itself derived
        // them from the two exact immutable native leases.
        let (native,low,output)=job.work.inputs_and_output();
        match self.owner.generate_into(t.pair,native,low,radius,t.deadline,output,recheck){
            Ok(complete) if complete.info.id==t.pair&&Instant::now()<t.deadline=>{
                match job.work.finish(){Ok(payload)=>Reply::Ready{ticket:t,payload,complete},Err(_)=>Reply::Rejected(t)}
            }
            Err(RunError::TimedOut)=>{self.pending=Some(job);Reply::Pending(t)}
            Err(RunError::Poisoned|RunError::Vulkan(_)|RunError::Rejected(Reject::Pending))=>{
                self.pending=Some(job);Reply::Fatal(t)
            }
            _=>Reply::Rejected(t),
        }
    }
    pub fn poll(&mut self)->Option<Reply>{
        let t=self.pending.as_ref()?.ticket;
        match self.owner.poll_discard(){
            Ok(Reclaim::PendingDiscard)=>Some(Reply::Pending(t)),
            Ok(Reclaim::ReclaimedDiscard)=>{drop(self.pending.take());Some(Reply::Rejected(t))}
            // Idle cannot acknowledge an uncertain/fatal worker; retire it.
            Ok(Reclaim::Idle)|Err(_)=>Some(Reply::Fatal(t)),
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use super::super::native_capture::{CopyGate,Layout};
    fn key()->DeviceKey{DeviceKey{device_uuid:[1;16],driver_uuid:[2;16]}}
    fn layout()->Layout{Layout{native:Extent{w:5,h:3},flow:Extent{w:2,h:2},originals:4,outputs:1,flow_buffers:2}}
    fn session()->CaptureSession{CaptureSession::new(1,layout(),8192,4096,0).unwrap()}
    fn pair(s:&mut CaptureSession,now:Instant)->(Source,Source){
        let t=now-Duration::from_millis(3);let mut raw=vec![0;5*3*4];
        let a=s.begin(t).unwrap().finish(&raw).unwrap().unwrap();
        raw[0]=255; // native unsampled motion must count as different source
        let b=s.begin(t+Duration::from_millis(1)).unwrap().finish(&raw).unwrap().unwrap();
        (a,b)
    }
    fn gate()->WorkerGate{WorkerGate::new(true,Route::CounterPilot,1,key(),layout().native,layout().flow).unwrap()}
    #[test]fn exact_pair_output_reservation_and_original_priority(){
        let mut s=session();let now=Instant::now();let(a,b)=pair(&mut s,now);
        let before=s.usage();let mut g=gate();
        let d=now+Duration::from_millis(17);let age=Duration::from_millis(100);
        assert!(matches!(g.reserve(&s,a.clone(),b.clone(),2,now,d,age,true),Err(Refusal::OriginalDue)));
        let mut job=g.reserve(&s,a.clone(),b.clone(),2,now,d,age,false).unwrap();
        assert_eq!(job.identity().first,a.id().seq);assert_eq!(job.identity().second,b.id().seq);
        let (native,low,out)=job.work.inputs_and_output();
        assert_eq!(native[0],a.pixels());assert_eq!(native[1],b.pixels());
        assert_eq!(low[0],low[1]);assert_eq!(out.len(),45);
        assert_eq!(s.usage().optional,before.optional+2*2*2*3+45);
        assert!(matches!(g.reserve(&s,a.clone(),b.clone(),3,now,d,age,false),Err(Refusal::Busy)));
        // Pure state test: pending is NOT acknowledgement; original remains
        // independently available and can be copied first. No GPU implied.
        assert!(g.accept(Reply::Pending(job.ticket),now,false).unwrap().is_none());
        let mut copies=CopyGate::new(1,layout().native);
        let original=Payload::original(a.clone());
        let t=copies.begin(&original,1,now,d,age,true).unwrap();
        assert_eq!(copies.complete(t,now,true),Ok(Kind::Original));
        g.retire();assert!(!g.drained());
        let ticket=job.ticket;drop(job); // simulates actual owner retirement
        g.worker_retired(ticket).unwrap();assert!(g.drained());assert_eq!(s.usage(),before);
        let mut packed=vec![0;60];s.pack_original(&b,&mut packed).unwrap();assert_eq!(packed[0],255);
    }
    #[test]fn wrong_pool_geometry_and_expiration_refuse(){
        let mut s=session();let mut other=session();let now=Instant::now();let(a,b)=pair(&mut s,now);
        let (alien,_)=pair(&mut other,now);let mut g=gate();let age=Duration::from_millis(100);
        assert!(matches!(g.reserve(&s,a.clone(),b.clone(),1,now,now,age,false),Err(Refusal::Deadline)));
        assert!(matches!(g.reserve(&s,alien,b,1,now,now+age,age,false),Err(Refusal::Host(Error::Stale))));
        assert!(g.drained());
    }
    #[test]fn no_counter_assessment_never_opens_route(){
        let s=session();let n=layout().native;let l=layout().flow;let host=s.admission();
        assert_eq!(assess_no_counter(n,l,host,None),Assessment::Missing);
        let mut e=PhysicalEvidence{origin:EvidenceOrigin::SoftwareFixture,distinct_samples:32,
            source_before_mfps:30000,source_after_mfps:30000,useful_after_mfps:55000,
            source_before_p95:Duration::from_millis(30),source_after_p95:Duration::from_millis(31),
            fence_p95:Duration::from_millis(5),end_to_end_p95:Duration::from_millis(10),slot_budget:Duration::from_millis(17),
            measured_host_available:8192,actual_gpu_allocation:1024,measured_gpu_budget:2048,shared_memory:Some(true)};
        assert_eq!(assess_no_counter(n,l,host,Some(e)),Assessment::SoftwareOnly);
        // Synthetic policy evidence exercises arithmetic only, never actual
        // physical measurement and never production eligibility.
        e.origin=EvidenceOrigin::Physical;
        assert_eq!(assess_no_counter(n,l,host,Some(e)),Assessment::EligibleEvidenceOnly);
        assert!(matches!(WorkerGate::new(true,Route::NoCounterPilot,1,key(),n,l),Err(Refusal::NoCounterInactive)));
        e.source_after_mfps=24000;assert_eq!(assess_no_counter(n,l,host,Some(e)),Assessment::NoUsefulGain);
        e.source_after_mfps=30000;e.end_to_end_p95=Duration::from_millis(25);
        assert_eq!(assess_no_counter(n,l,host,Some(e)),Assessment::Deadline);
        e.shared_memory=None;assert_eq!(assess_no_counter(n,l,host,Some(e)),Assessment::Budget);
        assert_eq!(assess_no_counter(Extent{w:3840,h:2160},l,host,Some(e)),Assessment::Geometry);
    }
}
