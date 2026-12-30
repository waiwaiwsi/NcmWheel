use super::control::{self,Action,State};
use windows::{core::{Interface,Result},Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status},
    Foundation::TypedEventHandler,Graphics::Imaging::*,
    Win32::{Media::Audio::*,System::{Com::*,WinRT::{RoInitialize,RoUninitialize,RO_INIT_MULTITHREADED}}}};
use std::sync::{Arc,atomic::{AtomicU64,Ordering}};
use std::time::{Instant,Duration};
use sha2::{Sha256,Digest};
struct Apartment;
impl Drop for Apartment {fn drop(&mut self){unsafe{RoUninitialize()}}}
fn find(m:&Manager)->Result<Option<Session>>{
    let list=m.GetSessions()?;
    let mut found=None;
    for i in 0..list.Size()?{
        let s=list.GetAt(i)?;
        if control::client(&s.SourceAppUserModelId()?.to_string()){
            if found.is_some(){return Ok(None)}
            found=Some(s)
        }
    }
    Ok(found)
}
pub(crate) fn client_pid(pid:u32)->bool{
    use windows_sys::Win32::{System::Threading::*,Foundation::CloseHandle};
    unsafe{
        let h=OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,0,pid);
        if h.is_null(){return false}
        let mut buf=[0u16;1024];let mut n=buf.len() as u32;
        let ok=QueryFullProcessImageNameW(h,0,buf.as_mut_ptr(),&mut n);
        CloseHandle(h);
        ok!=0 && control::matches_process(&String::from_utf16_lossy(&buf[..n as usize]))
    }
}
fn target()->Result<Option<(u32,ISimpleAudioVolume)>>{unsafe{
    let en:IMMDeviceEnumerator=CoCreateInstance(&MMDeviceEnumerator,None,CLSCTX_ALL)?;
    let devices=en.EnumAudioEndpoints(eRender,DEVICE_STATE_ACTIVE)?;
    let mut matches=Vec::new();
    for i in 0..devices.GetCount()?{
        let dev=devices.Item(i)?;
        let mgr:IAudioSessionManager2=dev.Activate(CLSCTX_ALL,None)?;
        let sessions=mgr.GetSessionEnumerator()?;
        for j in 0..sessions.GetCount()?{
            let c=sessions.GetSession(j)?;
            if c.GetState()?==AudioSessionStateExpired{continue}
            let pid=c.cast::<IAudioSessionControl2>()?.GetProcessId()?;
            if pid!=0 && client_pid(pid){matches.push((pid,c.cast::<ISimpleAudioVolume>()?))}
        }
    }
    Ok(control::unique(matches.into_iter()))
}}
fn send(s:&Session,a:Action)->Result<bool>{
    match a{
        Action::Play=>if s.GetPlaybackInfo()?.PlaybackStatus()?==Status::Playing{Ok(true)}else{s.TryPlayAsync()?.get()},
        Action::Pause=>s.TryPauseAsync()?.get(),
        Action::Next=>s.TrySkipNextAsync()?.get(),
        Action::Previous=>s.TrySkipPreviousAsync()?.get(),
        Action::Up|Action::Down=>Ok(false)
    }
}
type Props=windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties;
fn artwork(props:&Props)->Result<Option<(u64,Vec<u8>)>>{
    let Ok(thumb)=props.Thumbnail() else{return Ok(None)};
    let stream=thumb.OpenReadAsync()?.get()?;
    if !(1..=8388608).contains(&stream.Size()?){return Ok(None)}
    let d=BitmapDecoder::CreateAsync(&stream)?.get()?;
    let (w,h)=(d.PixelWidth()?,d.PixelHeight()?);
    if w.min(h)==0 || w.max(h)>8192 || w.max(h)>4*w.min(h){return Ok(None)}
    let t=BitmapTransform::new()?;
    let short=w.min(h);let (x,y)=(w*256/short,h*256/short);
    t.SetScaledWidth(x)?;t.SetScaledHeight(y)?;
    t.SetBounds(BitmapBounds{X:(x-256)/2,Y:(y-256)/2,Width:256,Height:256})?;
    t.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    let data=d.GetPixelDataTransformedAsync(BitmapPixelFormat::Rgba8,BitmapAlphaMode::Ignore,&t,
        ExifOrientationMode::IgnoreExifOrientation,ColorManagementMode::DoNotColorManage)?.get()?.DetachPixelData()?;
    if data.len()!=256*256*4{return Ok(None)}
    let mut pixels=data.to_vec();
    for a in pixels.iter_mut().skip(3).step_by(4){*a=255}
    let id=u64::from_le_bytes(Sha256::digest(&pixels)[..8].try_into().unwrap());
    Ok(Some((id,pixels)))
}


use crate::{capture,source};
// Record the scalar, never audio. Recover only this same live client session.
fn recovery()->std::path::PathBuf{crate::our_dir().join("ncm_session.restore")}
#[cfg(not(test))]
fn recover(){
    let Ok(t)=std::fs::read_to_string(recovery()) else{return};
    let Some((p,b))=t.split_once(' ') else{return};
    let (Ok(pid),Ok(bits))=(p.parse::<u32>(),b.parse::<u32>()) else{return};
    let saved=f32::from_bits(bits);
    if !(source::LOW..=1.).contains(&saved){return}
    if let Ok(Some((active,v)))=target(){unsafe{
        if active==pid && v.GetMasterVolume().is_ok_and(|x|(x-source::LOW).abs()<0.000001)
            && v.SetMasterVolume(saved,std::ptr::null()).is_ok(){
            crate::log("NCM restored previous session after interrupted exit");
            let _=std::fs::remove_file(recovery());
        }
    }}
}
struct Route{pid:u32,v:ISimpleAudioVolume,saved:f32,after:Instant}
impl Route{
    fn acquire(pid:u32,v:ISimpleAudioVolume,playing:bool)->Result<Option<Self>>{unsafe{
        let saved=v.GetMasterVolume()?;
        if v.GetMute()?.as_bool() || saved<source::LOW{return Ok(None)}
        if std::fs::write(recovery(),format!("{} {}",pid,saved.to_bits())).is_err(){
            crate::log("NCM cannot save previous level; not changing session");
            return Ok(None)
        }
        v.SetMasterVolume(source::LOW,std::ptr::null())?;
        let after=Instant::now()+Duration::from_millis(if playing{700}else{150});
        Ok(Some(Self{pid,v,saved,after}))
    }}
    fn level_ok(&self)->bool{unsafe{
        self.v.GetMasterVolume().is_ok_and(|v|(v-source::LOW).abs()<0.000001)
    }}
    fn valid(&self)->bool{unsafe{
        capture::ready(self.pid) && self.level_ok() && self.v.GetMute().is_ok_and(|x|!x.as_bool())
    }}
}
impl Drop for Route{
    fn drop(&mut self){
        source::enable(false);
        if self.level_ok(){
            let ok=unsafe{self.v.SetMasterVolume(self.saved,std::ptr::null()).is_ok()};
            if ok{let _=std::fs::remove_file(recovery());}
            crate::log(&format!("NCM restore session={ok}"));
        }
    }
}

// SMTC can report Paused before the client's render queue is silent.
// As in upstream inject.rs, keep only the session attenuation for 600 ms.
// Neither the mixer nor the control loop sleeps for this delay.
#[derive(Default)]
struct Tail(Option<Instant>);
impl Tail {
    fn arm(&mut self,now:Instant){self.0=Some(now+Duration::from_millis(600));}
    fn pending(&self,now:Instant)->bool{self.0.is_some_and(|due|now<due)}
    fn clear(&mut self)->bool{self.0.take().is_some()}
}

pub struct Media{
    tail:Tail,
    menu:control::Menu,check:control::Recheck,text:(String,String),manager:Manager,session:Option<Session>,token:Option<windows::Foundation::EventRegistrationToken>,revision:Arc<AtomicU64>,
    released:bool,last_playing:Option<bool>,route:Option<Route>,retry:Instant,seen:u64,next_check:Instant,next_art:Instant,state:State,_apt:Apartment
}
impl Media{
    pub fn new()->Result<Self>{
        unsafe{RoInitialize(RO_INIT_MULTITHREADED)?}
        let apt=Apartment;let now=Instant::now();
        #[cfg(not(test))] recover();
        Ok(Self{tail:Tail::default(),menu:Default::default(),check:Default::default(),text:Default::default(),manager:Manager::RequestAsync()?.get()?,session:None,token:None,
            released:false,last_playing:None,route:None,retry:now,revision:Arc::default(),seen:0,next_check:now,next_art:now,state:State::default(),_apt:apt})
    }
    fn unbind(&mut self){
        self.released=false;
        crate::source::enable(false);
        if let (Some(s),Some(t))=(self.session.take(),self.token.take()){let _=s.RemoveMediaPropertiesChanged(t);}
        self.route=None;capture::request(0);self.last_playing=None;
        self.state.tune(false,false);
        self.menu=Default::default();
        if self.text!=Default::default(){
            self.text=Default::default();
            unsafe{crate::songs::set_song("暂无歌曲","")}
        }
    }
    pub fn owns_session(&self)->bool{self.route.is_some()}
    pub fn tick(&mut self,selected:bool,paused:bool,key:Option<Action>,mut show:impl FnMut(Option<(u64,Vec<u8>)>)){
        let now=Instant::now();
        if self.tail.pending(now){return}
        if self.tail.clear(){self.route=None;}
        if !selected && self.state.owned {
            self.released=false;
            self.stop(true);
            return
        }
        if now>=self.next_check{
            self.next_check=now+Duration::from_secs(1);
            let current=find(&self.manager).ok().flatten();
            if current!=self.session {
                self.pause_on_close();self.unbind();
                if self.state.changed(None){show(None)}
                self.session=current;
                if let Some(s)=&self.session{
                    let r=self.revision.clone();
                    self.token=s.MediaPropertiesChanged(&TypedEventHandler::new(move|_,_|{
                        r.fetch_add(1,Ordering::Release);Ok(())
                    })).ok();
                    self.next_art=now;
                }
            }
        }
        let Some(s)=&self.session else{crate::source::enable(false);return};
        if !selected {
            self.released=false;
            capture::request(0);
            source::enable(false);
            return
        }
        if !self.state.owned {
            if paused || self.released || now<self.retry{return}
            self.retry=now+Duration::from_millis(150);
            let Ok(Some((pid,v)))=target() else{capture::request(0);return};
            capture::request(pid);
            if !capture::ready(pid){return}
            let playing=s.GetPlaybackInfo().and_then(|p|p.PlaybackStatus()).ok()==Some(Status::Playing);
            self.route=Route::acquire(pid,v,playing).ok().flatten();
            if self.route.is_none(){capture::request(0);self.released=true;crate::log("NCM output muted or unavailable");return}
            self.next_art=now;
            self.retry=now+Duration::from_secs(1);
        }
        let route=self.route.as_ref().unwrap();
        let mut valid=route.valid();
        if now>=self.retry {
            self.retry=now+Duration::from_secs(1);
            valid &= target().ok().flatten().is_some_and(|(p,v)| p==route.pid &&
                unsafe{v.GetMasterVolume().is_ok_and(|x|(x-source::LOW).abs()<0.000001)});
        }
        if !valid{
            self.pause_on_close();
            self.released=true;
            crate::log("NCM route changed, stopped; reselect station");
            return
        }
        if paused {source::enable(false);}
        if self.menu.open()!=paused {
            let playing=s.GetPlaybackInfo().and_then(|p|p.PlaybackStatus()).ok()==Some(Status::Playing);
            if let Some(a)=self.menu.transition(paused,self.state.owned,playing,selected){
                let ok=send(s,a).unwrap_or(false);
                crate::log(&format!("menu SMTC {a:?} accepted={ok}"));
                if !ok{self.menu.failed()}
            }
        }
        if paused{return}

        if let Some(a)=self.state.tune(true,selected){
            let ok=send(s,a).unwrap_or(false);
            crate::log(&format!("SMTC {:?} accepted={ok}",a));
            if !ok{self.state.owned=false;self.unbind();return}
        }
        if let Some(a)=key{
            let ok=send(s,a).unwrap_or(false);
            if ok { self.next_art=now;source::enable(false); }
            crate::log(&format!("wheel {a:?} accepted={ok}"));
        }
        let rev=self.revision.load(Ordering::Acquire);
        if self.seen!=rev || now>=self.next_art{
            let props=s.TryGetMediaPropertiesAsync().and_then(|op|op.get()).ok();
            let text=props.as_ref().map(|p|control::labels(
                &p.Title().unwrap_or_default().to_string(),
                &p.Artist().unwrap_or_default().to_string()
            )).unwrap_or_else(||control::labels("",""));
            let art=props.as_ref().and_then(|p|artwork(p).ok().flatten());
            if rev!=self.revision.load(Ordering::Acquire){crate::source::enable(false);return}
            let changed=self.text!=text || self.seen!=rev;
            if self.text!=text{
                unsafe{crate::songs::set_song(&text.0,&text.1)}
                self.text=text;
                crate::log("SMTC track metadata changed");
            }
            self.seen=rev;
            self.next_art=now+Duration::from_millis(self.check.delay_ms(changed,art.is_some(),self.token.is_some()));
            if self.state.changed(art.as_ref().map(|x|x.0)){show(art)}
        }
        let playing=s.GetPlaybackInfo().and_then(|p|p.PlaybackStatus()).ok()==Some(Status::Playing);
        if self.last_playing!=Some(playing){
            crate::log(&format!("NCM SMTC reported playing={playing}"));
            self.last_playing=Some(playing);
        }
        source::enable(playing && now>=route.after);
    }
}
impl Media{
    pub fn pause_on_close(&mut self){self.stop(false)}
    fn stop(&mut self,leaving:bool){
        crate::source::enable(false);
        if self.state.owned {if let Some(s)=&self.session{
            let ok=send(s,Action::Pause).unwrap_or(false);
            let mut stopped=false;
            for _ in 0..12{
                if s.GetPlaybackInfo().and_then(|p|p.PlaybackStatus()).is_ok_and(|st|st!=Status::Playing){stopped=true;break}
                std::thread::sleep(Duration::from_millis(15));
            }
            crate::log(&format!("NCM pause accepted={ok} stopped={stopped}"));
        }}
        self.state.owned=false;
        self.menu=Default::default();
        capture::request(0);
        if leaving && self.route.is_some(){
            self.tail.arm(Instant::now());
            crate::log("NCM off station: capture off, holding desktop level for 600ms");
        }else{
            self.tail.clear();
            self.route=None;
        }
        self.last_playing=None;
    }
}
impl Drop for Media{
    fn drop(&mut self){
        self.pause_on_close();
        self.unbind()
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn tail_restores_once_after_pause(){
        let mut t=Tail::default();
        let now=Instant::now();
        assert!(!t.pending(now));
        t.arm(now);
        assert!(t.pending(now+Duration::from_millis(599)));
        assert!(!t.pending(now+Duration::from_millis(600)));
        assert!(t.clear());
        assert!(!t.clear());
        t.arm(now);
        assert!(t.clear()); // close cannot rely on a future worker tick
        assert!(!t.pending(now));
    }
    #[test] #[ignore="requires running local NetEase client, read only"]
    fn local_read(){
        let m=Media::new().unwrap();
        let s=find(&m.manager).unwrap().expect("unique NCM session");
        let props=s.TryGetMediaPropertiesAsync().unwrap().get().unwrap();
        let text=control::labels(&props.Title().unwrap().to_string(),&props.Artist().unwrap().to_string());
        println!("title chars {} artist chars {}",text.0.chars().count(),text.1.chars().count());
        let (_,p)=artwork(&props).unwrap().unwrap();
        assert_eq!(p.len(),262144);
        println!("RGBA bytes {} unique audio session {}",p.len(),target().unwrap().is_some());
    }
}






#[cfg(test)]
pub(crate) fn fixture_route(pid:u32,v:ISimpleAudioVolume)->impl Drop{
    Route::acquire(pid,v,false).unwrap().unwrap()
}
