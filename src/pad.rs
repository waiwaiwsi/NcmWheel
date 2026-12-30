use std::sync::{OnceLock,mpsc::{SyncSender,sync_channel,Receiver},atomic::AtomicUsize};
use crate::control::{Action,button};
pub static DEVICE:AtomicU64=AtomicU64::new(0);
pub static FOOT_OPEN:AtomicU64=AtomicU64::new(0);
// A vehicle/personal radio has its own title queries. Forget the old
// speaker so its hash cannot turn a fading car stream back into a Play.
fn observe_speaker(slot:&AtomicU64,remote:bool,open:bool,device:u64,previous:u64){
    if !remote {
        if slot.load(Ordering::Relaxed)!=0{slot.store(0,Ordering::Release);}
    }else if open && device!=previous{
        slot.store(device,Ordering::Release);
    }
}

#[test]
fn exiting_vehicle_needs_fresh_speaker_selection(){
    let slot=AtomicU64::new(0);
    let station=(1u64<<32)|setup::RC_HASH as u64;
    observe_speaker(&slot,true,true,station,0);
    assert_eq!(slot.load(Ordering::Acquire),station);
    observe_speaker(&slot,false,false,station,station);
    observe_speaker(&slot,true,false,station+1,station);
    assert_eq!(slot.load(Ordering::Acquire),0);
    observe_speaker(&slot,true,true,station+(1<<32),station);
    assert_eq!(slot.load(Ordering::Acquire) as u32,setup::RC_HASH);
}
static MODULE:AtomicUsize=AtomicUsize::new(0);
static KEYS:OnceLock<SyncSender<(std::time::Instant,Action)>>=OnceLock::new();
pub fn keys()->Receiver<(std::time::Instant,Action)>{
    let (tx,rx)=sync_channel(6);let _=KEYS.set(tx);rx
}
#[derive(Default)]
struct Wheel{rows:u64,titles:u64,open:bool,ours:bool}
impl Wheel{
    // A still-visible wheel need not rebuild its rows after Alt+Tab.
    // Keep observing it, but never reserve buttons while unfocused.
    fn observe(&mut self,allowed:bool,hud:Option<bool>,row:u64,title:u64,tuned:u32)->bool{
        self.active(hud==Some(true),row,title,tuned) && allowed
    }
    fn active(&mut self,left:bool,row:u64,title:u64,tuned:u32)->bool{
        if !left {self.open=false;self.ours=false}
        else {
            if (row>>32).saturating_sub(self.rows)>=20 {self.open=true}
            if title>>32!=self.titles {self.ours=title as u32==1}
            if tuned!=setup::RC_HASH {self.ours=false}
        }
        if !left {self.rows=row>>32;}self.titles=title>>32;
        self.open && self.ours
    }
}
#[test]
fn wheel_gate(){
    let mut w=Wheel::default();let t=setup::RC_HASH;
    let r=23<<32;let a=(5<<32)|1;
    assert!(!w.active(false,r,a,t));
    assert!(!w.active(true,r,a,t));
    assert!(w.active(true,2*r,2*a-1,t));
    assert!(!w.active(true,2*r,2*a-1,0));
    assert!(!w.active(false,2*r,a,t));
}
use std::sync::atomic::{AtomicU64,Ordering};
use windows_sys::Win32::{Foundation::HMODULE,System::LibraryLoader::{GetModuleHandleW,GetProcAddress},UI::WindowsAndMessaging::{GetForegroundWindow,GetWindowThreadProcessId}};
use crate::{game,setup,songs};
pub static ROW:AtomicU64=AtomicU64::new(0);
pub static TITLE:AtomicU64=AtomicU64::new(0);
pub fn mark(dst:&AtomicU64,v:u32){
    let seq=(dst.load(Ordering::Relaxed)>>32).wrapping_add(1);
    dst.store((seq<<32)|v as u64,Ordering::Relaxed);
}
#[repr(C)]
#[derive(Default)]
struct Pad{buttons:u16,triggers:[u8;2],sticks:[i16;4]}
unsafe fn vh()->HMODULE{
    GetModuleHandleW(windows_sys::w!("ViceHook.dll"))
}
macro_rules! api{($name:literal,$ty:ty)=>{{
    let module=vh();if module.is_null(){return}
    let Some(f)=GetProcAddress(module,concat!($name,"\0").as_ptr()) else{return};
    std::mem::transmute::<_, $ty>(f)
}}}
pub unsafe fn register(h:HMODULE){
    let register=api!("scriptRegister",unsafe extern "C" fn(HMODULE,unsafe extern "C" fn()));
    MODULE.store(h as usize,Ordering::Release);register(h,run)
}
pub unsafe fn unregister(h:HMODULE){
    let unregister=api!("scriptUnregister",unsafe extern "C" fn(HMODULE));
    unregister(h)
}
unsafe extern "C" fn run(){
    let wait=api!("scriptWait",unsafe extern "C" fn(u32));
    let read=api!("getPadState",unsafe extern "C" fn(*mut Pad)->i32);
    let kind=api!("getPadKind",unsafe extern "C" fn()->i32);
    let state=api!("gameState",unsafe extern "C" fn(*mut u32)->u32);
    let now=api!("radioStationNow",unsafe extern "C" fn()->u32);
    let hold=api!("holdGamePad",unsafe extern "C" fn(HMODULE,*const i8,u32)->i32);
    let mut wheel=Wheel::default();
    let mut session=SessionGate::default();
    let mut device_seq=0;
    let mut previous=0xffffu16;
    let mut prev=None;
    let mut last=std::time::Instant::now();
    let mut counters=[0u64;3];
    let start=last;
    crate::log("pad: ViceHook script active, context controls");
    loop{
        wait(0);
        let image=crate::image_base();
        if image==0 || !setup::row_in(){continue}
        let r=game::radio_object(image);
        if r==0{FOOT_OPEN.store(0,Ordering::Release);wheel=Wheel::default();previous=0xffff;continue}
        let mut pid=0;
        GetWindowThreadProcessId(GetForegroundWindow(),&mut pid);
        let mut pad=Pad::default();
        let xbox=read(&mut pad)!=0 && kind()==1;
        let focus=pid==std::process::id();
        let flags=state(std::ptr::null_mut());
        let left=focus && xbox && pad.buttons&4!=0;
        let row=ROW.load(Ordering::Relaxed);
        let title=TITLE.load(Ordering::Relaxed);
        let query=songs::WHEEL.load(Ordering::Relaxed);
        let tuned=now();
        
        let allowed=focus && xbox && flags==0;
        let hud=if allowed || wheel.open {quick_select(image)}else{None};
        let fresh=session.visible(start.elapsed().as_millis() as u64,allowed,left,hud,row);
        let visible=allowed && hud==Some(true);
        if visible && fresh {wheel.open=true;}
        let device=DEVICE.load(Ordering::Relaxed);
        let station=device as u32;
        let remote=game::rq(r+game::O_PLAYER_VEH)==0 && !game::radio_on(r);
        let active=wheel.observe(allowed,hud,row,title,if remote{station}else{tuned});
        observe_speaker(&FOOT_OPEN,remote,wheel.open,device,device_seq);
        device_seq=device;
        
        let mask=0x6003;
        let held=active && hold(MODULE.load(Ordering::Acquire) as HMODULE,b"NcmWheel\0".as_ptr().cast(),mask)!=0;
        let vehicle=game::rq(r+game::O_PLAYER_VEH)!=0;
        let radio=game::radio_on(r);
        
        let count=game::wheel_count(r);
        if held{
            if let Some(a)=button(true,true,focus,previous,pad.buttons){
                if let Some(tx)=KEYS.get(){let queued=tx.try_send((std::time::Instant::now(),a)).is_ok();crate::log(&format!("input {a:?} queued={queued}"));}
            }
        }
        previous=pad.buttons;
        let view=((hud,held,active,vehicle,radio,count,if visible{pad.buttons&0x6003}else{0}),focus,xbox,left,flags,tuned,row as u32,title as u32,query&3);
        if prev!=Some(view) || (left && last.elapsed().as_millis()>=500){
            let counts=[row>>32,title>>32,query>>2];
            let delta=[0,1,2].map(|i|counts[i].wrapping_sub(counters[i]));
            counters=counts;
            last=std::time::Instant::now();
            crate::log(&format!("pad {}ms focus={focus} xbox={xbox} left={left} flags={flags:x} tuned={tuned:x} row={:x} title={} stream={} changes={delta:?} vehicle={vehicle} radio={radio} slots={count} device={station:x} hud={hud:?} gate={active} held={held} dpad_bx={:x}",start.elapsed().as_millis(),row as u32,title as u32,query&3,if visible{pad.buttons&0x6003}else{0}));
            prev=Some(view);
        }
    }
}
#[test] fn pad_layout(){assert_eq!(std::mem::size_of::<Pad>(),12)}
#[test] fn marker(){let x=AtomicU64::new(0);mark(&x,1);mark(&x,8);assert_eq!(x.load(Ordering::Relaxed),(2u64<<32)|8)}




#[test]
fn conflict_and_release(){
    let mut w=Wheel::default();let t=setup::RC_HASH;
    let a=(1<<32)|1;let r=23<<32;
    assert!(!w.active(false,0,0,t));
    assert!(!w.active(true,9<<32,a,t));
    assert!(w.active(true,r,a,t));
    assert!(w.active(true,r,a,t));
    assert!(!w.active(true,r,2<<32,0));
    assert!(!w.active(true,r,2<<32,t));
    assert!(w.active(true,r,(3<<32)|1,t));
    assert!(!w.active(false,r,(3<<32)|1,t));
    assert!(!w.active(true,r,(3<<32)|1,t));
    assert_eq!(button(true,true,true,4,0x3004),None);
    assert_eq!(button(true,true,true,0x2004,0x2004),None);
}



// Xbox 1.0.2.1. Verify quick-select's class every time. Do not retain UI pointers.
fn quick_select(image:usize)->Option<bool>{
    fn read<const N:usize>(p:usize)->Option<[u8;N]>{
        if !(65536..0x7fff_ffff_ffff).contains(&p){return None}
        let mut bytes=[0;N];
        let ok=unsafe{windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),p as _,bytes.as_mut_ptr().cast(),N,std::ptr::null_mut())};
        (ok!=0).then_some(bytes)
    }
    fn ptr(p:usize)->Option<usize>{Some(usize::from_le_bytes(read(p)?))}
    let table=ptr(image+0x0999abd8)?.checked_add(32)?;
    let header=read::<10>(table)?;
    let entries=usize::from_le_bytes(header[..8].try_into().ok()?);
    let count=u16::from_le_bytes([header[8],header[9]]) as usize;
    if count==0 || count>256{return None}
    let (mut lo,mut hi)=(0,count);
    while lo<hi{
        let mid=(lo+hi)/2;
        let e=read::<16>(entries.checked_add(mid*16)?)?;
        match u32::from_le_bytes(e[..4].try_into().ok()?).cmp(&0x2c790e9c){
            std::cmp::Ordering::Less=>lo=mid+1,
            std::cmp::Ordering::Greater=>hi=mid,
            std::cmp::Ordering::Equal=>{
                let obj=usize::from_le_bytes(e[8..].try_into().ok()?);
                if ptr(ptr(obj)?.checked_add(40)?)?!=image+0x04df8430{return None}
                let d=read::<8>(obj.checked_add(52)?)?;
                if read::<10>(table)?!=header{return None}
                return Some(d[6]==2 && d[4]==0 && d[5]==0 && d[0]&3!=1)
            }
        }
    }
    None
}
#[derive(Default)]
struct SessionGate{rows:u64,until:u64,shown:bool}
impl SessionGate{
    fn visible(&mut self,ms:u64,allowed:bool,left:bool,hud:Option<bool>,row:u64)->bool{
        let seq=row>>32;
        if !allowed || self.shown && hud!=Some(true) {self.until=0;self.rows=seq;}
        if allowed && seq.saturating_sub(self.rows)>=20{
            self.rows=seq;self.until=ms+400;
        }
        self.shown=hud==Some(true);
        allowed && (self.shown || left && hud.is_none()) && self.until>0 && ms<=self.until
    }
}
#[test]
fn latched_wheel(){
    let mut s=SessionGate::default();
    let r=23<<32;
    assert!(!s.visible(100,true,false,Some(false),r));
    assert!(s.visible(150,true,false,Some(true),r));
    assert!(!s.visible(200,true,false,Some(false),r));
    assert!(!s.visible(220,true,false,Some(true),r));
    assert!(!s.visible(230,false,true,Some(true),2*r));
}
#[test]
fn four_actions_after_left_release(){
    for (k,a) in [(1,Action::Up),(2,Action::Down),(8192,Action::Next),(16384,Action::Previous)]{
        assert_eq!(button(true,true,true,4,k),Some(a));
        assert_eq!(button(true,true,true,k,k),None);
        assert_eq!(button(false,true,true,4,k),None);
    }
}


#[test]
fn focus_return_without_rebuilding_rows(){
    let mut w=Wheel::default();
    let row=23<<32;
    let t=setup::RC_HASH;
    let title=(1<<32)|1;
    assert!(w.observe(true,Some(true),row,title,t));
    assert!(!w.observe(false,Some(true),row,title,t));
    assert!(w.observe(true,Some(true),row,title,t));
    assert!(!w.observe(true,Some(false),row,title,t));
    assert!(!w.observe(true,Some(true),row,title,t));
}
