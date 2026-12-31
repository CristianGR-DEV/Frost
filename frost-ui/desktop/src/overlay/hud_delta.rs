//! Private transport for exclusive HUD repaints. All data belongs to one Surface.
use super::*;
use crate::{hud_layout::Rect as R, live::HudTransportStats};

const BACK: usize = 1024 * 1024;
const BAND: usize = 64 * 1024;
const META: usize = 16 * 1024; // control state, clip rectangles and bounded cookie list
const RESERVED: usize = BACK + BAND + META;

fn available_budget() -> Option<u64> {
    let mem = std::fs::read_to_string("/proc/meminfo").ok()?;
    mem.lines().find(|line| line.starts_with("MemAvailable:"))?
        .split_whitespace().nth(1)?.parse::<u64>().ok()?.checked_mul(1024).map(|n| n/8)
}

// The normal transport must already have been validated by Surface::new.
// Failure of this optional, stricter admission never rejects the video.
pub(super) fn allowed(target: &Target, rect: Rect, plan: Plan, fg: bool) -> bool {
    let Some(rest) = available_budget().and_then(|b| b.checked_sub(RESERVED as u64))
        else { return false };
    #[cfg(feature="large-output-experimental")]
    {
        target.monitor_extent(rect).is_ok_and(|monitor| {
            plan.validate_transport(monitor, fg, rest).is_ok()
        })
    }
    #[cfg(not(feature="large-output-experimental"))]
    {
        let _ = target;
        // Conservative bound for the legacy path: six BGRX payloads,
        // spatial RGB and up to 32 live processing frames.
        let output = rect.size.pixels() as u64;
        let input = plan.input.pixels() as u64;
        output * 27 + input * 3 * if fg {32} else {4} <= rest
    }
}

fn fits(r: R, s: Resolution) -> bool {
    r.width > 0 && r.height > 0
        && r.x.checked_add(r.width).is_some_and(|x| x <= u32::from(s.width))
        && r.y.checked_add(r.height).is_some_and(|y| y <= u32::from(s.height))
        && u64::from(r.width) * u64::from(r.height) <= (BACK/4) as u64
}

// B and A minus B. Each pixel occurs once, including during a corner jump.
fn union(a: Option<R>, b: Option<R>) -> [Option<R>;5] {
    let mut out = [b,None,None,None,None];
    let Some(a)=a else {return out};
    let Some(b)=b else {out[1]=Some(a);return out};
    let (ax,ay)=(a.x+a.width,a.y+a.height);
    let (x,y)=(a.x.max(b.x),a.y.max(b.y));
    let (right,bottom)=(ax.min(b.x+b.width),ay.min(b.y+b.height));
    if right<=x || bottom<=y {out[1]=Some(a);return out;}
    let rect=|x,y,width,height| (width>0 && height>0).then_some(R{x,y,width,height});
    out[1]=rect(a.x,a.y,a.width,y-a.y);
    out[2]=rect(a.x,bottom,a.width,ay-bottom);
    out[3]=rect(a.x,y,x-a.x,bottom-y);
    out[4]=rect(right,y,ax-right,bottom-y);
    out
}

fn rows(r:R, stride:usize) -> impl Iterator<Item=std::ops::Range<usize>> {
    (r.y..r.y+r.height).map(move |y| {
        let start=y as usize*stride+r.x as usize*4;
        start..start+r.width as usize*4
    })
}
fn bands(r:R, limit:usize) -> impl Iterator<Item=R> {
    let dx=(limit/4).max(1).min(r.width as usize);
    (r.x..r.x+r.width).step_by(dx).flat_map(move |x|{
        let width=(r.x+r.width-x).min(dx as u32);
        let dy=(limit/(width as usize*4)).max(1);
        (r.y..r.y+r.height).step_by(dy).map(move |y|R{
            x,y,width,height:(r.y+r.height-y).min(dy as u32)
        })
    })
}

#[derive(Default)]
pub(super) struct Cache {
    data:Vec<u8>,
    old:Option<R>,
    valid:bool,
    pub(super) stats:HudTransportStats,
}
impl Cache {
    pub(super) fn new(allow:bool)->Self {
        let mut c=Self::default();
        if allow && c.data.try_reserve_exact(BACK+BAND).is_ok(){
            if c.data.capacity()<=BACK+BAND {
                c.data.resize(BACK+BAND,0);
            } else { c.data=Vec::new(); }
        }
        c.stats.reserved_bytes=(c.data.capacity()+META) as u64;
        c
    }
    fn admits(&self, size:Resolution, next:Option<R>)->bool {
        self.data.len()==BACK+BAND && size.width<=32768 && size.height<=32768
            && next.is_none_or(|r|fits(r,size))
    }
    fn restore(&self,image:&mut [u8],stride:usize) {
        if let Some(a)=self.old {
            for (dst,src) in rows(a,stride).zip(self.data[..BACK].chunks_exact(a.width as usize*4)) {
                image[dst].copy_from_slice(src);
            }
        }
    }
    // No checked uploads for video without a visible panel. Re-enabling
    // needs a new, acknowledged video frame before any regional repaint.
    pub(super) fn save_video(&mut self,size:Resolution,image:&[u8],next:Option<R>)->bool {
        self.old=None;
        self.valid=false;
        next.is_some() && self.save(size,image,next)
    }
    fn save(&mut self,size:Resolution,image:&[u8],next:Option<R>)->bool {
        self.valid=false;
        if !self.admits(size,next) || image.len()!=size.pixels()*4 {return false;}
        if let Some(b)=next {
            for (src,dst) in rows(b,size.width as usize*4)
                .zip(self.data[..BACK].chunks_exact_mut(b.width as usize*4)) {
                dst.copy_from_slice(&image[src]);
            }
        }
        self.old=next;
        true
    }
    pub(super) fn commit(&mut self, saved:bool) {self.valid=saved && self.old.is_some();}
}

#[derive(PartialEq,Eq)]
pub(super) enum Repaint { Deferred, Retire, Done }

fn elapsed(start:Option<Instant>)->u64 {
    start.map_or(0,|t|u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX))
}

const VIDEO_BATCH: usize = 32;
const REGION_BATCH: usize = 8;

// Drain queued invalidations at batch boundaries without a geometry round trip.
fn can_send(index: usize, batch: usize, stopped: bool,
    current: impl FnOnce() -> Result<bool>) -> Result<bool> {
    if stopped { return Ok(false); }
    if index % batch == 0 { current() } else { Ok(true) }
}

// Any false/error retires the Surface, including its GC. Never retry a
// partially completed transaction. X11 focus and CopyArea are not atomic.
fn clipped_copy(
    install: impl FnOnce() -> Result<()>,
    current: impl FnOnce() -> Result<bool>,
    copy: impl FnOnce() -> Result<()>,
    clear: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    install()?;
    if !current()? { return Ok(false); }
    copy()?;
    clear()?;
    Ok(true)
}

impl Surface<'_> {
    fn batch_current(&self) -> Result<bool> {
        Ok(self.target.events()? && !self.target.invalidated.get() && !self.watch_tripped())
    }

    pub(super) fn checked_frame(&self) -> Result<bool> {
        let c = &self.target.d.c;
        let size = self.rect.size;
        let stride = usize::from(size.width) * 4;
        let limit = (usize::from(c.setup().maximum_request_length)*4).saturating_sub(64);
        if stride == 0 || limit < stride || self.upload.len() != size.pixels()*4 {
            return Err("BGRX inválido".into());
        }
        let bytes = limit / stride * stride;
        let mut chunks = self.upload.chunks(bytes).enumerate();
        while chunks.len() > 0 {
            let mut pending = [const { None }; VIDEO_BATCH];
            for (slot, (i, chunk)) in pending.iter_mut().zip(chunks.by_ref()) {
                if !can_send(i, VIDEO_BATCH, self.watch_tripped(), || self.batch_current())? {
                    return Ok(false);
                }
                *slot = Some(c.put_image(ImageFormat::Z_PIXMAP, self.buffer, self.gc,
                    size.width, u16::try_from(chunk.len()/stride)?, 0,
                    i16::try_from(i*(limit/stride))?, 0, 24, chunk)?);
            }
            // Barrier only. The caller validates the target after the last batch.
            c.get_input_focus()?.reply()?;
            for cookie in pending.into_iter().flatten() { cookie.check()?; }
        }
        Ok(true)
    }

    fn hud_visible(&self)->Result<bool>{
        Ok(self.mapped && self.health==CaptureHealth::Live && !self.watch_tripped()
            && self.target.rect(Some(self.window))?==Some(self.rect)
            && self.batch_current()?)
    }

    pub(super) fn repaint(&mut self,panel:Option<&hud::Panel>,diag:&Diagnostics)->Result<Repaint>{
        let start=diag.begin();
        let mut sample=HudTransportStats::default();
        let result=self.repaint_inner(panel,diag,&mut sample);
        if !matches!(&result,Ok(Repaint::Done | Repaint::Deferred)){
            self.hud_cache.valid=false;
            // Do not wait for the next controller tick on a failed transfer.
            let c=&self.target.d.c;
            let _=c.unmap_window(self.window);
            let _=c.flush();
            self.mapped=false;
        }
        if start.is_some(){
            sample.total_ns=elapsed(start);
            sample.attempts=1;
            match &result {
                Ok(Repaint::Deferred)=>sample.deferred=1,
                Ok(Repaint::Done) if sample.checked_bytes==0=>sample.unchanged=1,
                Ok(Repaint::Done)=>{sample.committed=1;sample.committed_bytes=sample.checked_bytes;}
                _=>sample.failed=1,
            }
            self.hud_cache.stats.add(sample);
        }
        result
    }

    fn repaint_inner(&mut self,panel:Option<&hud::Panel>,diag:&Diagnostics,
        sample:&mut HudTransportStats)->Result<Repaint>{
        if !self.hud_cache.valid {return Ok(Repaint::Deferred);}
        if !self.hud_visible()? {return Ok(Repaint::Retire);}
        let c=&self.target.d.c;
        let size=self.rect.size;
        let stride=size.width as usize*4;
        let a=self.hud_cache.old;
        let b=panel.and_then(|p|p.paint_bounds(size));
        let limit=BAND.min((usize::from(c.setup().maximum_request_length)*4).saturating_sub(64));
        if !self.hud_cache.admits(size,b) || limit<4 {
            return Ok(Repaint::Deferred);
        }
        if a.is_none() && b.is_none(){return Ok(Repaint::Done);}
        self.hud_cache.valid=false;
        let start=diag.begin();
        self.hud_cache.restore(&mut self.upload,stride);
        sample.restore_ns=elapsed(start);
        let start=diag.begin();
        if !self.hud_cache.save(size,&self.upload,b){return Ok(Repaint::Retire);}
        sample.save_next_ns=elapsed(start);
        let start=diag.begin();
        if let Some(p)=panel {p.paint(size,&mut self.upload);}
        sample.blend_ns=elapsed(start);
        let mut clip=[Rectangle{x:0,y:0,width:0,height:0};5];
        let mut n=0;
        for r in union(a,b).into_iter().flatten() {
            clip[n]=Rectangle{x:i16::try_from(r.x)?,y:i16::try_from(r.y)?,
                width:u16::try_from(r.width)?,height:u16::try_from(r.height)?};
            n+=1;
            for part in bands(r,limit) {
                if !can_send(sample.sent_bands as usize, REGION_BATCH, self.watch_tripped(),
                    || self.batch_current())? {
                    return Ok(Repaint::Retire);
                }
                let started=diag.begin();
                let len=(part.width*part.height*4) as usize;
                let dst=&mut self.hud_cache.data[BACK..BACK+len];
                for (src,row) in rows(part,stride).zip(dst.chunks_exact_mut(part.width as usize*4)){
                    row.copy_from_slice(&self.upload[src]);
                }
                sample.pack_ns=sample.pack_ns.saturating_add(elapsed(started));
                let started=diag.begin();
                let request=c.put_image(ImageFormat::Z_PIXMAP,self.buffer,self.gc,
                    u16::try_from(part.width)?,u16::try_from(part.height)?,
                    i16::try_from(part.x)?,i16::try_from(part.y)?,0,24,dst)?;
                sample.sent_bytes+=len as u64;
                sample.sent_bands+=1;
                let checked=request.check();
                sample.upload_ns=sample.upload_ns.saturating_add(elapsed(started));
                checked?;
                sample.checked_bytes+=len as u64;
                sample.checked_bands+=1;
            }
        }
        if !self.hud_visible()? {return Ok(Repaint::Retire);}
        let started=diag.begin();
        let status = clipped_copy(
            || {
                c.set_clip_rectangles(ClipOrdering::UNSORTED,self.gc,0,0,&clip[..n])?.check()?;
                Ok(())
            },
            || self.hud_visible(),
            || {
                c.copy_area(self.buffer,self.window,self.gc,0,0,0,0,size.width,size.height)?.check()?;
                Ok(())
            },
            || {
                c.change_gc(self.gc,&ChangeGCAux::new().clip_mask(0u32))?.check()?;
                Ok(())
            },
        );
        sample.copy_ns=elapsed(started);
        if !status? || !self.hud_visible()? {return Ok(Repaint::Retire);}
        self.hud_cache.commit(b.is_some());
        Ok(Repaint::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hud_layout::{Config,FrameState,Position,Preset};

    #[test]
    fn invalidation_blocks_next_batch_and_stop_blocks_any_band() {
        for batch in [VIDEO_BATCH, REGION_BATCH] {
            let mut polls = 0;
            for i in 0..=batch {
                let allowed = can_send(i, batch, false, || {
                    polls += 1;
                    Ok(polls == 1)
                }).unwrap();
                assert_eq!(allowed, i < batch);
                assert!(!can_send(i, batch, true, || panic!("already stopped")).unwrap());
            }
            assert_eq!(polls, 2);
            assert!(can_send(batch, batch, false, || Err("events".into())).is_err());
        }
    }

    #[test]
    fn recheck_after_clip_prevents_copy_and_gc_reuse() {
        use std::cell::RefCell;
        for outcome in 0..=3 {
            let calls = RefCell::new(Vec::new());
            let result = clipped_copy(
                || { calls.borrow_mut().push("clip ack"); Ok(()) },
                || {
                    calls.borrow_mut().push("current");
                    if outcome == 1 { return Err("target".into()); }
                    Ok(outcome >= 2)
                },
                || {
                    calls.borrow_mut().push("copy");
                    if outcome == 2 { return Err("copy".into()); }
                    Ok(())
                },
                || { calls.borrow_mut().push("clear"); Ok(()) },
            );
            let order = ["clip ack", "current", "copy", "clear"];
            let count = [2, 2, 3, 4][outcome];
            assert_eq!(calls.borrow().as_slice(), &order[..count]);
            assert_eq!(result.ok(), [Some(false), None, None, Some(true)][outcome]);
        }
    }

    #[test]
    fn off_skips_checked_upload_until_visible_video() {
        let size = Resolution::SD;
        let base = vec![47; size.pixels()*4];
        let bounds = Some(R{x:0,y:0,width:4,height:3});
        let mut cache = Cache::new(true);
        assert!(cache.save_video(size, &base, bounds));
        cache.commit(true);
        assert!(cache.valid);
        for _ in 0..3 {
            let checked = cache.save_video(size, &base, None);
            assert!(!checked);
            cache.commit(checked);
            assert!(!cache.valid && cache.old.is_none());
        }
        assert!(cache.save_video(size, &base, bounds));
        assert!(!cache.valid);
        cache.commit(false);
        assert!(!cache.valid);
        assert!(cache.save_video(size, &base, bounds));
        cache.commit(true);
        assert!(cache.valid);
        assert!(!Cache::new(false).save_video(size, &base, bounds));
    }

    #[test]
    fn exact_union_and_band_limits(){
        let mut cases=vec![None];
        for x in 0..4 {for y in 0..4 {for width in 1..=4-x {for height in 1..=4-y {
            cases.push(Some(R{x,y,width,height}));
        }}}}
        for &a in &cases {for &b in &cases {
            for limit in [4,12,16,128] {
                let mut coverage=[0u8;16];
                for p in union(a,b).into_iter().flatten().flat_map(|r|bands(r,limit)){
                    assert!((p.width*p.height*4) as usize<=limit);
                    for row in rows(p,4*4) {
                        for i in row.step_by(4){coverage[i/4]+=1;}
                    }
                }
                for i in 0..16u32 {
                    let hit=[a,b].into_iter().flatten().any(|r|r.x<=i%4 && i%4<r.x+r.width
                        && r.y<=i/4 && i/4<r.y+r.height);
                    assert_eq!(coverage[i as usize],u8::from(hit));
                }
            }
        }}
    }

    #[test]
    fn panel_changes_match_clean_video(){
        let size=Resolution::SD;
        let meter=hud::Meter::default();
        let base:Vec<u8>=(0..size.pixels()*4).map(|i|(i%251) as u8).collect();
        let mut image=base.clone();
        let mut server=base.clone();
        let mut cache=Cache::new(true);
        assert!(!cache.save_video(size,&image,None));
        let stride=size.width as usize*4;
        for (preset,position,opacity_percent) in [
            (Preset::Fps,Position::TopLeft,100),
            (Preset::Fps,Position::TopLeft,1),
            (Preset::Graphs,Position::TopLeft,50),
            (Preset::Graphs,Position::TopCenter,99),
            (Preset::Fps,Position::BottomRight,50),
            (Preset::Off,Position::BottomRight,0),
        ] {
            let panel=meter.panel(size,Config{preset,position,opacity_percent,..Default::default()},
                Stats::default(),FrameState::Live);
            let b=panel.as_ref().and_then(|p|p.paint_bounds(size));
            assert_eq!(b.is_some(),preset!=Preset::Off);
            let a=cache.old;
            if a.is_none() {
                assert!(!cache.valid);
                assert!(cache.save_video(size,&image,b));
            } else {
                assert!(cache.valid);
                cache.restore(&mut image,stride);
                assert_eq!(image,base);
                assert!(cache.save(size,&image,b));
            }
            assert!(!cache.valid); // simulated interruption cannot reuse a half-written cache
            let mut reference=base.clone();
            if let Some(p)=panel {
                p.paint(size,&mut image);
                p.paint(size,&mut reference);
            }
            for r in union(a,b).into_iter().flatten(){
                for band in bands(r,212) {
                    for row in rows(band,stride) {
                        server[row.clone()].copy_from_slice(&image[row]);
                    }
                }
            }
            assert_eq!(server,reference);
            cache.commit(b.is_some());
        }
        assert!(!cache.valid);
        assert_eq!(server,base);
        assert!(!Cache::new(false).save(size,&base,None));
        assert!(!fits(R{x:0,y:0,width:1024,height:257},Resolution::FHD));
    }
}
