//! Ignored, explicitly authorized headless physical-device pilot. No production
//! eligibility changes, desktop capture, compositor, scan-out or game A/B.
use super::*;
use ash::{Entry, Instance};
use std::{path::PathBuf, time::Duration};

struct InstanceOwner { _entry: Entry, instance: Instance }
impl Drop for InstanceOwner {
    fn drop(&mut self) { unsafe { self.instance.destroy_instance(None); } }
}
struct DeviceOwner(Device);
impl Drop for DeviceOwner {
    fn drop(&mut self) { unsafe { self.0.destroy_device(None); } }
}
const N:[u32;2]=[1920,1080];
const L:[u32;2]=[960,540];
const HOST:u64=3*3*1920*1080+2*3*960*540;
const MIB:u64=1024*1024;
const RESERVE:u64=128*MIB;
const SAMPLES:usize=8;
fn allocated(n:usize)->Vec<u8>{
    let mut v=Vec::new();v.try_reserve_exact(n).expect("fixture host allocation");
    assert_eq!(v.capacity(),n,"unexpected host allocation capacity");v.resize(n,0);v
}
fn rgb(x:i32,y:i32)->[u8;3]{
    [(25+(3*x+45).rem_euclid(200)) as u8,
     (25+(8*y+15).rem_euclid(200)) as u8,
     (25+(2*x+3*y+30).rem_euclid(200)) as u8]
}
fn shift_into(out:&mut[u8],shift:i32){
    for (i,p) in out.chunks_exact_mut(3).enumerate(){
        p.copy_from_slice(&rgb(i as i32%N[0] as i32-shift,i as i32/N[0] as i32));
    }
}
fn low_into(native:&[u8],out:&mut[u8]){
    for (i,p) in out.chunks_exact_mut(3).enumerate(){
        let x=2*(i%L[0] as usize)+1;let y=2*(i/L[0] as usize)+1;
        let j=3*(y*N[0] as usize+x);p.copy_from_slice(&native[j..j+3]);
    }
}
fn host_available()->Option<u64>{
    let data=std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut fields=data.lines().find(|line|line.starts_with("MemAvailable:"))?.split_whitespace();
    fields.next()?;let k=fields.next()?.parse::<u64>().ok()?;
    if fields.next()? != "kB"{return None;} k.checked_mul(1024)
}
struct Guards<'a>{
    instance:&'a Instance,physical:vk::PhysicalDevice,
    mem:vk::PhysicalDeviceMemoryProperties,temp:PathBuf,temp_limit:i64,load:Option<&'a str>,
}
impl Guards<'_>{
    fn readings(&self,allocation:u64)->Result<[u64;vk::MAX_MEMORY_HEAPS],String>{
        let available=host_available().ok_or("host MemAvailable unavailable")?;
        if available<RESERVE+HOST+allocation{return Err("host budget reserve".into());}
        let temp=std::fs::read_to_string(&self.temp).map_err(|_|"temperature unavailable")?
            .trim().parse::<i64>().map_err(|_|"invalid temperature")?;
        if !(0..self.temp_limit).contains(&temp){return Err("temperature above limit or invalid".into());}
        // A missing utilization counter is allowed for this isolated explicit
        // physical fixture only. It never authorizes gameplay/production.
        if let Some(path)=self.load{
            let load=std::fs::read_to_string(path).map_err(|_|"load counter unavailable")?
                .trim().parse::<u32>().map_err(|_|"invalid load counter")?;
            if load>15{return Err("GPU not idle enough".into());}
        }
        let mut budget=vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut props=vk::PhysicalDeviceMemoryProperties2::default().push_next(&mut budget);
        unsafe{self.instance.get_physical_device_memory_properties2(self.physical,&mut props);}
        let mut remaining=[0;vk::MAX_MEMORY_HEAPS];
        for (h,left) in remaining.iter_mut().enumerate().take(self.mem.memory_heap_count as usize){
            *left=budget.heap_budget[h].min(self.mem.memory_heaps[h].size)
                .saturating_sub(budget.heap_usage[h]).saturating_sub(RESERVE);
        }
        let required=vk::MemoryPropertyFlags::HOST_VISIBLE|vk::MemoryPropertyFlags::HOST_COHERENT;
        // Conservative recheck: every coherent candidate heap must retain
        // headroom; don't infer which heap the private allocation selected.
        let mut any=false;
        for t in &self.mem.memory_types[..self.mem.memory_type_count as usize]{
            if t.property_flags.contains(required){
                any=true;
                if remaining[t.heap_index as usize]<allocation{
                    return Err("measured coherent heap reserve".into());
                }
            }
        }
        if !any{return Err("no coherent heap".into());}
        Ok(remaining)
    }
}
fn summarize(name:&str,times:&mut[Duration]){
    times.sort_unstable();
    let at=|q:usize|times[(times.len()*q).div_ceil(100)-1].as_secs_f64()*1000.0;
    println!("{name}: n={} p50={:.3}ms p95={:.3}ms",times.len(),at(50),at(95));
}
#[test]
#[ignore="explicit physical idle authorization and stable adapter pin required; never run automatically"]
fn native_pair_physical_headless(){
    assert_eq!(std::env::var("FROST_NATIVE_PHYSICAL_FIXTURE").as_deref(),Ok("1"));
    assert_eq!(std::env::var("FROST_NATIVE_PHYSICAL_IDLE_ACK").as_deref(),Ok("YES"));
    assert!(std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none());
    let key:DeviceKey=std::env::var("FROST_OPTICAL_KEY").expect("exact device:driver UUID pin").parse().unwrap();
    let path=PathBuf::from(std::env::var("FROST_NATIVE_PHYSICAL_TEMP_FILE").expect("explicit temperature guard"));
    let temp=path.canonicalize().expect("temperature sysfs path");
    assert!(temp.starts_with("/sys/devices"));
    let name=temp.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("temp")&&name.ends_with("_input"));
    let temp_limit=std::env::var("FROST_NATIVE_PHYSICAL_MAX_MC").ok().map(|s|s.parse::<i64>().unwrap()).unwrap_or(75000);
    assert!((1..=80000).contains(&temp_limit));
    let slot_us=std::env::var("FROST_NATIVE_PHYSICAL_SLOT_US").ok().map(|s|s.parse::<u64>().unwrap()).unwrap_or(16667);
    assert!((1000..=33333).contains(&slot_us));
    let slot=Duration::from_micros(slot_us);
    unsafe {
        let entry=Entry::load().expect("system loader");
        let app=vk::ApplicationInfo::default().application_name(c"frost-native-physical-test-only").api_version(vk::API_VERSION_1_2);
        let instance=entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app),None).unwrap();
        let instance_owner=InstanceOwner{_entry:entry,instance};
        let instance=&instance_owner.instance;
        let (candidates,rejected)=crate::adapters::discover(instance).unwrap();
        let index=crate::adapters::select(&candidates,Some(key),|c|c.info.key)
            .unwrap_or_else(|e|panic!("{e}: {rejected:?}"));
        let c=&candidates[index];let phys=c.physical;
        let props=instance.get_physical_device_properties(phys);
        assert!(matches!(props.device_type,vk::PhysicalDeviceType::DISCRETE_GPU|vk::PhysicalDeviceType::INTEGRATED_GPU));
        assert_eq!(c.info.key,key);
        assert!(c.info.memory_budget_supported,"physical fixture requires live memory budget");
        let mem=instance.get_physical_device_memory_properties(phys);
        let g=Guards{instance,physical:phys,mem,temp,temp_limit,load:c.info.load_path.as_deref()};
        let remaining=g.readings(48*MIB).expect("initial physical budget/temperature/idle guard");
        let family=c.info.family;
        let priority=[1.0];let queues=[vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&priority)];
        let dev=DeviceOwner(instance.create_device(phys,&vk::DeviceCreateInfo::default().queue_create_infos(&queues),None).unwrap());
        let d=&dev.0;
        let mut id=PairId{device:key,source_epoch:1,first:1,second:2,field_epoch:1};
        let ctx=WorkerContext{device:d,queue:d.get_device_queue(family,0),family,key,limits:c.info.limits,
            min_storage_alignment:props.limits.min_storage_buffer_offset_alignment.max(1),
            max_stage_storage:props.limits.max_per_stage_descriptor_storage_buffers.min(props.limits.max_descriptor_set_storage_buffers),
            max_push_constants:props.limits.max_push_constants_size,
            memory:WorkerMemory{properties:mem,remaining:Some(remaining),old_total:0,old_heap:None}};
        let mut owner=NativePairOwner::create(ctx,id,N,L).expect("actual allocation requirements");
        let allocation=owner.allocation_bytes();
        println!("physical isolated fixture: {} key={key} native=1920x1080 low=960x540 host={HOST} logical_gpu={} actual_gpu={allocation} load_counter={} temperature_guard={:?} limit={temp_limit}mC slot={slot_us}us",
            c.info.name,owner.plan().total_bytes(),g.load.is_some(),g.temp);
        let mut a=allocated(3*(N[0]*N[1]) as usize);let mut b=allocated(a.len());
        let mut la=allocated(3*(L[0]*L[1]) as usize);let mut lb=allocated(la.len());let mut output=allocated(a.len());
        let mut fence=Vec::with_capacity(SAMPLES);let mut e2e=Vec::with_capacity(SAMPLES);
        shift_into(&mut a,0);
        for i in 0..=SAMPLES {
            g.readings(allocation).expect("before pair budget/temperature");
            if i>0 {
                id.first+=1;id.second+=1;id.field_epoch+=1;
                owner.retarget(id).expect("exact monotonic pair");
            }
            let shift=4*i as i32;
            shift_into(&mut b,shift+4);
            let start=Instant::now();
            let deadline=start+if i==0{Duration::from_millis(150)}else{slot};
            // Both estimator inputs are derived from these same immutable
            // native source slices. No hidden native resampling.
            low_into(&a,&mut la);low_into(&b,&mut lb);
            let result=owner.generate_into(id,[&a,&b],[&la,&lb],3,deadline,&mut output,||{
                g.readings(allocation).ok()?;
                let left=deadline.checked_duration_since(Instant::now())?;
                (!left.is_zero()).then_some(left)
            });
            let duration=start.elapsed();
            let done=result.expect("no late/failed physical candidate accepted");
            assert!(Instant::now()<deadline,"late result discarded");
            g.readings(allocation).expect("after pair temperature/budget");
            assert_eq!(done.info.id,id);assert!(output!=a && output!=b, "repeated original");
            // Exhaustive independent analytic check, outside candidate timing.
            let p=owner.plan().clone();let mapped=owner.test_mapped().unwrap();
            for (r,frame) in p.regions[..2].iter().zip([&a,&b]){
                assert!(&mapped[r.offset as usize..r.offset as usize+frame.len()]==frame, "native input changed");
            }
            let low=p.regions[2].offset as usize;
            assert!(&mapped[low..low+la.len()]==la && &mapped[low+la.len()..low+la.len()+lb.len()]==lb, "low input changed");
            let field=p.regions[3];let mut good=0;
            for bytes in mapped[field.offset as usize..(field.offset+field.bytes) as usize].chunks_exact(16){
                let read=|j|i32::from_ne_bytes(bytes[j..j+4].try_into().unwrap());
                assert_eq!(read(12),id.field_epoch);
                if read(8)==1{assert_eq!([read(0),read(4)],[2*65536,0]);good+=1;}
                else{assert_eq!([read(0),read(4),read(8)],[0;3]);}
            }
            let r=p.regions[5];let mut known=0;let mut fallback=0;
            for (j,pixel) in mapped[r.offset as usize..(r.offset+r.bytes) as usize].chunks_exact(4).enumerate(){
                assert_eq!(pixel[..3],output[3*j..3*j+3]);
                let x=(j%N[0] as usize) as i32;let y=(j/N[0] as usize) as i32;
                match pixel[3]{
                    1=>{fallback+=1;assert_eq!(pixel[..3],a[3*j..3*j+3]);}
                    2=>{known+=1;assert!((2..N[0] as i32-2).contains(&x));assert_eq!(pixel[..3],rgb(x-shift-2,y));}
                    _=>panic!("invalid native tag"),
                }
            }
            assert_eq!((known,fallback),(done.info.known,done.info.fallback));
            println!("pair {i} field_known={good} native_known={known} fallback={fallback} wrong=0 false_accept=0 fence={:.3}ms controlled_e2e={:.3}ms",done.submit_fence.as_secs_f64()*1000.0,duration.as_secs_f64()*1000.0);
            if i>0{fence.push(done.submit_fence);e2e.push(duration);}
            std::mem::swap(&mut a,&mut b);
        }
        summarize("submit/fence",&mut fence);summarize("controlled low+upload+record+fence+decode",&mut e2e);
        println!("fixture only: no capture/presentation, no game source A/B, not production eligibility");
    }
}
