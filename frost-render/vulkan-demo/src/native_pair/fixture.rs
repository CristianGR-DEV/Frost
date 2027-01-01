//! Explicit software-only Vulkan fixture. This is compiled solely by
//! cfg(test), ignored by the normal suite, and never selectable by a user
//! profile or the production adapter discovery/worker.
use super::*;
use ash::{Entry, Instance};
use super::resources::{RunError,Reclaim};
use std::{ffi::CStr, path::Path, time::Duration};

struct InstanceOwner { _entry: Entry, instance: Instance }
impl Drop for InstanceOwner {
    fn drop(&mut self) { unsafe { self.instance.destroy_instance(None); } }
}
struct DeviceOwner(Device);
impl Drop for DeviceOwner {
    fn drop(&mut self) { unsafe { self.0.destroy_device(None); } }
}
fn rgb(x:i32,y:i32)->[u8;3]{[(45+3*x) as u8,(15+9*y) as u8,(30+2*x+3*y) as u8]}
fn source(size:[u32;2],shift:i32)->Vec<u8>{
    (0..size[1] as i32).flat_map(|y|(0..size[0] as i32).flat_map(move|x|rgb(x-shift,y))).collect()
}
fn low_nearest(native:&[u8],n:[u32;2],l:[u32;2])->Vec<u8>{
    let mut out=Vec::new();
    for y in 0..l[1] {
        for x in 0..l[0] {
            let nx=(2*x+1)*n[0]/(2*l[0]);let ny=(2*y+1)*n[1]/(2*l[1]);
            let i=(3*(ny*n[0]+nx)) as usize;
            out.extend_from_slice(&native[i..i+3]);
        }
    }
    out
}
fn checked_sources(p:&Plan,mapped:&[u8],a:&[u8],b:&[u8],la:&[u8],lb:&[u8]){
    for (r,frame) in p.regions[..2].iter().zip([a,b]){
        assert_eq!(&mapped[r.offset as usize..r.offset as usize+frame.len()],frame);
    }
    let low=p.regions[2].offset as usize;
    assert_eq!(&mapped[low..low+la.len()],la);
    assert_eq!(&mapped[low+la.len()..low+la.len()+lb.len()],lb);
}
#[test]
#[ignore = "explicit private llvmpipe fixture only; not production eligibility or performance"]
fn native_pair_software_dispatch(){
    assert_eq!(std::env::var("FROST_NATIVE_SOFTWARE_FIXTURE").as_deref(),Ok("1"));
    assert!(std::env::var_os("DISPLAY").is_none());
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    assert!(std::env::var_os("VK_ICD_FILENAMES").is_none());
    let icd=std::env::var("VK_DRIVER_FILES").expect("single explicit private ICD");
    assert!(!icd.contains(':') && Path::new(&icd).file_name().unwrap()=="lvp_icd.json");
    assert!(Path::new(&icd).is_absolute() && Path::new(&icd).is_file());
    assert_eq!(std::env::var("MESA_SHADER_CACHE_DISABLE").as_deref(),Ok("true"));
    assert_eq!(std::env::var("LP_NUM_THREADS").as_deref(),Ok("2"));
    unsafe {
        let entry=Entry::load().expect("private fixture loader");
        let app=vk::ApplicationInfo::default().application_name(c"frost-native-test-only")
            .api_version(vk::API_VERSION_1_1);
        let instance=entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app),None).unwrap();
        let owner=InstanceOwner{_entry:entry,instance};
        let instance=&owner.instance;
        // Refuse EVERY non-software or ambiguous device. No production
        // adapters::inspect call/override and never a real GPU selection.
        let devices=instance.enumerate_physical_devices().expect("explicit ICD");
        assert_eq!(devices.len(),1,"fixture requires exactly one software device");
        let physical=devices[0];
        let mut ids=vk::PhysicalDeviceIDProperties::default();
        let mut maintenance=vk::PhysicalDeviceMaintenance3Properties::default();
        let mut props2=vk::PhysicalDeviceProperties2::default().push_next(&mut ids).push_next(&mut maintenance);
        instance.get_physical_device_properties2(physical,&mut props2);
        let props=props2.properties;
        let name=CStr::from_ptr(props.device_name.as_ptr()).to_string_lossy();
        assert!(props.device_type==vk::PhysicalDeviceType::CPU);
        assert!(name.to_lowercase().contains("llvmpipe"),"wrong test ICD/device");
        assert!(props.api_version>=vk::API_VERSION_1_1);
        let key=DeviceKey{device_uuid:ids.device_uuid,driver_uuid:ids.driver_uuid};
        assert_ne!(key.device_uuid,[0;16]);assert_ne!(key.driver_uuid,[0;16]);
        let id=PairId{device:key,source_epoch:1,first:1,second:2,field_epoch:31};
        let family=instance.get_physical_device_queue_family_properties(physical).iter()
            .position(|q|q.queue_count>0&&q.queue_flags.contains(vk::QueueFlags::COMPUTE)).unwrap() as u32;
        let prio=[1.0];let queues=[vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&prio)];
        let d=DeviceOwner(instance.create_device(physical,&vk::DeviceCreateInfo::default().queue_create_infos(&queues),None).unwrap());
        let d=&d.0;let queue=d.get_device_queue(family,0);
        let mem=instance.get_physical_device_memory_properties(physical);
        let required=vk::MemoryPropertyFlags::HOST_VISIBLE|vk::MemoryPropertyFlags::HOST_COHERENT;
        let candidates:Vec<_>=mem.memory_types[..mem.memory_type_count as usize].iter().enumerate()
            .filter(|(_,t)|t.property_flags.contains(required)).collect();
        let heap_max=candidates.iter().map(|(_,t)|mem.memory_heaps[t.heap_index as usize].size).max().unwrap();
        let limits=Limits{storage_range:props.limits.max_storage_buffer_range as u64,
            max_allocation:maintenance.max_memory_allocation_size,max_dispatch:props.limits.max_compute_work_group_count,
            coherent_heap_size:heap_max,coherent_budget_remaining:None};
        let n=[64,24];let l=[32,12];
        let ctx=WorkerContext{device:d,queue,family,key,limits,
            min_storage_alignment:props.limits.min_storage_buffer_offset_alignment.max(1),
            max_stage_storage:props.limits.max_per_stage_descriptor_storage_buffers.min(props.limits.max_descriptor_set_storage_buffers),
            max_push_constants:props.limits.max_push_constants_size,
            memory:WorkerMemory{properties:mem,remaining:None,old_total:0,old_heap:None}};
        let mut f=NativePairOwner::create(ctx,id,n,l).unwrap();
        let p=f.plan().clone();
        assert!(f.allocation_bytes()<128*1024,"tiny fixture only");
        println!("shared owner software fixture: {name}, requested={} actual={} heap bound={heap_max}",
            p.total_bytes(),f.allocation_bytes());
        let a=source(n,0);let b=source(n,4);
        let la=low_nearest(&a,n,l);let lb=low_nearest(&b,n,l);
        let cut_a=[240,10,5].repeat((n[0]*n[1]) as usize);
        let cut_b=[5,240,5].repeat((n[0]*n[1]) as usize);
        let cut_la=low_nearest(&cut_a,n,l);let cut_lb=low_nearest(&cut_b,n,l);
        let deadline=|| Instant::now()+Duration::from_secs(5);
        assert!(matches!(f.generate(id,[&a,&a],[&la,&la],3,deadline(),||Some(Duration::from_secs(5))),Err(RunError::Rejected(Reject::Repeated))));
        assert!(matches!(f.generate(id,[&cut_a,&cut_b],[&cut_la,&cut_lb],3,deadline(),||Some(Duration::from_secs(5))),Err(RunError::Rejected(Reject::SceneChange))));
        assert!(matches!(f.generate(id,[&a,&b],[&la,&lb],3,Instant::now(),||Some(Duration::from_secs(5))),Err(RunError::Rejected(Reject::Deadline))));
        assert!(matches!(f.generate(id,[&a,&b],[&la,&lb],3,deadline(),||None),Err(RunError::NoApproval)));
        let c=f.generate(id,[&a,&b],[&la,&lb],3,deadline(),||Some(Duration::from_secs(5))).unwrap();
        let mapped=f.test_mapped().unwrap();checked_sources(&p,mapped,&a,&b,&la,&lb);
        let field=p.regions[3]; let field_data=&mapped[field.offset as usize..(field.offset+field.bytes) as usize];
        let mut field_known=0;let mut vector_mismatch=0;
        for data in field_data.chunks_exact(16){
            let v:Vec<_>=data.chunks_exact(4).map(|w|i32::from_ne_bytes(w.try_into().unwrap())).collect();
            assert_eq!(v[3],id.field_epoch);
            if v[2]==1 {field_known+=1;if v[0]!=2*65536||v[1]!=0 {vector_mismatch+=1;}}
            else {assert_eq!(v[..3],[0,0,0]);}
        }
        let output=p.regions[5];let pixels=&mapped[output.offset as usize..(output.offset+output.bytes) as usize];
        let mut known=0;let mut fallback=0;let mut wrong=0;let mut false_accept=0;
        for (i,pixel) in pixels.chunks_exact(4).enumerate(){
            let x=(i%(n[0] as usize)) as i32;let y=(i/(n[0] as usize)) as i32;
            match pixel[3]{
                1=>{fallback+=1;assert_eq!(pixel[..3],a[3*i..3*i+3]);}
                2=>{known+=1;if x<2||x>=n[0] as i32-2 {false_accept+=1;}
                    if pixel[..3]!=rgb(x-2,y){wrong+=1;}},
                x=>panic!("invalid native output status {x}"),
            }
        }
        println!("real producer+consumer: low known={field_known}/{} wrong vectors={vector_mismatch}, native known={known} fallback={fallback} wrong RGB={wrong} out-of-bounds known={false_accept}",
            l[0]*l[1]);
        assert_eq!(vector_mismatch,0,"known low field vectors must match analytic motion");
        assert_eq!(wrong,0,"known native pixels must match the independent analytic midpoint");
        assert_eq!(false_accept,0,"out-of-bounds fixture pixels must not be accepted");
        assert!(known>=((n[0]*n[1]) as usize)*2/3);
        assert_eq!(c.known,known);assert_eq!(c.fallback,fallback);
        assert!(matches!(f.generate(id,[&a,&b],[&la,&lb],3,deadline(),||Some(Duration::from_secs(1))),Err(RunError::Rejected(Reject::Stale))));
        let mut stale=id; stale.source_epoch+=1;
        assert!(matches!(f.generate(stale,[&a,&b],[&la,&lb],3,deadline(),||Some(Duration::from_secs(1))),Err(RunError::Rejected(Reject::Stale))));
        // Test actual consumer's stale-epoch and unknown branches by
        // dispatching it alone with input field fixture. No fake production
        // result: all output must fallback and typed decoder reject coverage.
        let mut inconsistent=a.clone();
        for y in 8..12 { for x in 20..24 {
            let i=(3*(y*n[0]+x)) as usize;
            inconsistent[i]=if inconsistent[i]<128 {255} else {0};
        }}
        let low_inconsistent=low_nearest(&inconsistent,n,l);
        for mode in ["stale", "unknown", "native_inconsistent"] {
            let (second,low_second)=if mode=="native_inconsistent" {(&inconsistent,&low_inconsistent)} else {(&b,&lb)};
            let epoch=if mode=="stale"{id.field_epoch-1}else{id.field_epoch};
            let known=if mode=="unknown"{0}else{1};
            let motion=if mode=="native_inconsistent"{0}else{2*65536i32};
            let outcome=f.test_consumer_only(id,[&a,second],[&la,low_second],[motion,0,known,epoch],deadline());
            let mapped=f.test_mapped().unwrap();checked_sources(&p,mapped,&a,second,&la,low_second);
            let pixels=&mapped[output.offset as usize..(output.offset+output.bytes) as usize];
            let mut rejected=0;
            for (i,pixel) in pixels.chunks_exact(4).enumerate(){
                // For the zero-motion synthetic field only, native source
                // agreement establishes exact equal-pixel output, otherwise
                // one endpoint changed by >40 and must fallback.
                let expected=if mode=="native_inconsistent" && a[3*i..3*i+3]==second[3*i..3*i+3]{2}else{1};
                assert_eq!(pixel[3],expected);assert_eq!(pixel[..3],a[3*i..3*i+3]);
                rejected+=usize::from(expected==1);
            }
            if mode=="native_inconsistent" {
                assert_eq!(rejected,16);assert!(matches!(outcome,Err(RunError::Rejected(Reject::Repeated))));
                println!("{mode}: {rejected} changed pixels correctly fallback; typed decoder rejects repeated original");
            } else {
                assert!(matches!(outcome,Err(RunError::Rejected(Reject::UnknownCoverage))));
                println!("{mode}: {rejected} exact fallback pixels; no known output");
            }
        }
        assert!(matches!(f.retarget(id),Err(RunError::Rejected(Reject::Stale))));
        let next=PairId{first:2,second:3,field_epoch:32,..id};
        f.retarget(next).unwrap();
        let c0=source(n,8);let lc=low_nearest(&c0,n,l);
        let out=f.generate(next,[&b,&c0],[&lb,&lc],3,deadline(),||Some(Duration::from_secs(5))).unwrap();
        assert_eq!(out.id,next);assert!(out.known>0);
        assert_eq!(f.poll_discard().unwrap(),Reclaim::Idle);
        assert_eq!(f.plan().total_bytes(),p.total_bytes());
        println!("same allocation retargeted to a new source pair and field epoch; known={}",out.known);
        // Force a real one-nanosecond wait; timing-dependent completion is
        // honest (the fixture does not assume a GPU takes a particular time).
        let tiny=PairId{first:3,second:4,field_epoch:33,..id};
        let newer=PairId{first:4,second:5,field_epoch:34,..id};
        f.retarget(tiny).unwrap();
        let d0=source(n,12);let ld=low_nearest(&d0,n,l);
        match f.generate(tiny,[&c0,&d0],[&lc,&ld],3,deadline(),||Some(Duration::from_nanos(1))){
            Err(RunError::TimedOut)=>{
                assert!(matches!(f.retarget(newer),Err(RunError::Rejected(Reject::Pending))));
                assert!(matches!(f.generate(tiny,[&c0,&d0],[&lc,&ld],3,deadline(),||Some(Duration::from_secs(1))),Err(RunError::Rejected(Reject::Pending))));
                assert!(matches!(f.test_mapped(),Err(RunError::Rejected(Reject::Pending))));
                let until=deadline();
                loop{
                    match f.poll_discard().unwrap(){
                        Reclaim::ReclaimedDiscard=>break,
                        Reclaim::PendingDiscard=>{assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(2));},
                        Reclaim::Idle=>panic!("lost pending fence"),
                    }
                }
                assert!(matches!(f.generate(tiny,[&c0,&d0],[&lc,&ld],3,deadline(),||Some(Duration::from_secs(1))),Err(RunError::Rejected(Reject::Stale))));
                f.retarget(newer).unwrap();
                println!("real 1ns timeout: mapping/upload/retarget blocked; reclaimed late output discarded; fresh epoch admitted");
            }
            Ok(out)=>{assert_eq!(out.id,tiny);println!("1ns wait completed before timeout; pending branch not exercised on this run");}
            Err(e)=>panic!("unexpected tiny wait result: {e:?}"),
        }

    }
}
