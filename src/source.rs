//! Live 48 kHz stereo ring adapted from c4k3ss/inject.rs (MIT).
use crate::{control::Action,inject::FRAMES};
use std::sync::atomic::{AtomicBool,AtomicU32,AtomicU64,Ordering};
const NFR:usize=65536;
const PREROLL:u32=2880;
const HIGH:u32=14400;
pub const LOW:f32=0.0001;
static FEED:AtomicBool=AtomicBool::new(false);
static LEVEL:AtomicU32=AtomicU32::new(50);
static LAST:AtomicU32=AtomicU32::new(0);
static SKIPS:AtomicU64=AtomicU64::new(0);
static UNDERRUNS:AtomicU64=AtomicU64::new(0);
static GATED:AtomicU64=AtomicU64::new(0);
static SIGNAL:AtomicU64=AtomicU64::new(0);
static RING: [AtomicU32; NFR * 2] = [const { AtomicU32::new(0) }; NFR * 2];
static W: AtomicU32 = AtomicU32::new(0);     // frames written (capture thread)
static R: AtomicU32 = AtomicU32::new(0);     // frames played (mixer)
static PRIMED: AtomicBool = AtomicBool::new(false);

pub fn enable(on:bool){
    if !on && FEED.swap(false,Ordering::AcqRel){
        R.store(W.load(Ordering::Acquire),Ordering::Release);
        PRIMED.store(false,Ordering::Release);
        LAST.store(0,Ordering::Relaxed);
    }else if on{FEED.store(true,Ordering::Release)}
}
pub fn action(a:Action,step:u8)->bool{
    if !matches!(a,Action::Up|Action::Down){return false}
    let old=LEVEL.load(Ordering::Relaxed);
    let new=if a==Action::Up{(old+step as u32).min(100)}else{old.saturating_sub(step as u32)};
    LEVEL.store(new,Ordering::Relaxed);
    crate::log(&format!("native gain {old}% -> {new}%"));
    true
}
pub fn status()->String{
    use Ordering::Relaxed;
    format!("live={} level={} frames={} signal_packets={} underruns={} skips={} gated={}",FEED.load(Relaxed),LEVEL.load(Relaxed),W.load(Relaxed),SIGNAL.load(Relaxed),UNDERRUNS.load(Relaxed),SKIPS.load(Relaxed),GATED.load(Relaxed))
}
pub fn push(data:Option<&[f32]>,frames:usize){
    if !FEED.load(Ordering::Acquire)||frames==0{return}
    let comp=1./LOW;
    if let Some(d)=data{
        let peak=d.iter().fold(0f32,|m,x|m.max(x.abs()))*comp;
        if peak>2.0 || !peak.is_finite(){GATED.fetch_add(1,Ordering::Relaxed);return}
        if peak>0.0001{SIGNAL.fetch_add(1,Ordering::Relaxed);}
    }
    let mut w = W.load(Ordering::Relaxed);
    for i in 0..frames {
        let at = (w as usize & (NFR - 1)) * 2;
        let (l, r) = match data { Some(d) => (d[2 * i] * comp, d[2 * i + 1] * comp), None => (0.0, 0.0) };
        RING[at].store(l.to_bits(), Ordering::Relaxed);
        RING[at + 1].store(r.to_bits(), Ordering::Relaxed);
        w = w.wrapping_add(1);
    }
    W.store(w, Ordering::Release);
}


pub fn render(blk:&mut [f32;FRAMES*3])->bool{
    let w = W.load(Ordering::Acquire);
    let mut r = R.load(Ordering::Relaxed);
    let mut avail = w.wrapping_sub(r);
    let mut ok = false;
    if !FEED.load(Ordering::Relaxed) || avail > NFR as u32 {
        r = w; PRIMED.store(false, Ordering::Relaxed);
    } else {
        if avail > HIGH { r = w.wrapping_sub(PREROLL); avail = PREROLL; SKIPS.fetch_add(1, Ordering::Relaxed); }
        if !PRIMED.load(Ordering::Relaxed) && avail >= PREROLL { PRIMED.store(true, Ordering::Relaxed); }
        if PRIMED.load(Ordering::Relaxed) {
            if avail >= FRAMES as u32 { ok = true; } else { PRIMED.store(false, Ordering::Relaxed); UNDERRUNS.fetch_add(1, Ordering::Relaxed); }
        }
    }

    if ok{
        let target=LEVEL.load(Ordering::Relaxed);
        let old=LAST.swap(target,Ordering::Relaxed) as f32;
        for k in 0..FRAMES {
            let gk=(old+(target as f32-old)*(k+1) as f32/FRAMES as f32)*0.01;
            let at = ((r as usize + k) & (NFR - 1)) * 2;
            let (l, rr) = (f32::from_bits(RING[at].load(Ordering::Relaxed)) * gk, f32::from_bits(RING[at + 1].load(Ordering::Relaxed)) * gk);
            blk[k] = l; blk[FRAMES + k] = rr; blk[2 * FRAMES + k] = (l + rr) * 0.5;
        }
        r = r.wrapping_add(FRAMES as u32);

    }else{blk.fill(0.0);}
    R.store(r,Ordering::Relaxed);
    ok
}
