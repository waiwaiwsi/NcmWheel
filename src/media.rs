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
fn client_pid(pid:u32)->bool{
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
fn target()->Result<Option<ISimpleAudioVolume>>{unsafe{
    let en:IMMDeviceEnumerator=CoCreateInstance(&MMDeviceEnumerator,None,CLSCTX_ALL)?;
    let devices=en.EnumAudioEndpoints(eRender,DEVICE_STATE_ACTIVE)?;
    let mut matches=Vec::new();
    for i in 0..devices.GetCount()?{
        let dev=devices.Item(i)?;
        let mgr:IAudioSessionManager2=dev.Activate(CLSCTX_ALL,None)?;
        let sessions=mgr.GetSessionEnumerator()?;
        for j in 0..sessions.GetCount()?{
            let c=sessions.GetSession(j)?;
            if c.GetState()?!=AudioSessionStateActive{continue}
            let pid=c.cast::<IAudioSessionControl2>()?.GetProcessId()?;
            if pid!=0 && client_pid(pid){matches.push(c.cast::<ISimpleAudioVolume>()?)}
        }
    }
    Ok(control::unique(matches.into_iter()))
}}
fn send(s:&Session,a:Action,step:u8)->Result<bool>{
    match a{
        Action::Play=>if s.GetPlaybackInfo()?.PlaybackStatus()?==Status::Playing{Ok(true)}else{s.TryPlayAsync()?.get()},
        Action::Pause=>s.TryPauseAsync()?.get(),
        Action::Next=>s.TrySkipNextAsync()?.get(),
        Action::Previous=>s.TrySkipPreviousAsync()?.get(),
        Action::Up|Action::Down=>unsafe{
            let Some(v)=target()? else{return Ok(false)};
            let x=control::volume(v.GetMasterVolume()?,step,a==Action::Up);
            v.SetMasterVolume(x,std::ptr::null())?;
            Ok((v.GetMasterVolume()?-x).abs()<0.001)
        }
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
pub struct Media{
    menu:control::Menu,check:control::Recheck,text:(String,String),manager:Manager,session:Option<Session>,token:Option<windows::Foundation::EventRegistrationToken>,revision:Arc<AtomicU64>,
    seen:u64,next_check:Instant,next_art:Instant,state:State,speaker:bool,tier:usize,personal:f32,level:f32, saved:Option<(ISimpleAudioVolume,f32,f32)>,retry:Instant,step:u8,_apt:Apartment
}
impl Media{
    pub fn new(step:u8)->Result<Self>{
        unsafe{RoInitialize(RO_INIT_MULTITHREADED)?}
        let apt=Apartment;let now=Instant::now();
        Ok(Self{menu:Default::default(),check:Default::default(),text:Default::default(),manager:Manager::RequestAsync()?.get()?,session:None,token:None,
            revision:Arc::default(),seen:0,next_check:now,next_art:now,state:State::default(),speaker:false,tier:0,personal:0.,level:initial(),saved:None,retry:now,step,_apt:apt})
    }
    fn restore(&mut self){
        if let Some((v,old,last))=self.saved.take(){unsafe{
            if v.GetMasterVolume().is_ok_and(|x|(x-last).abs()<0.001){
                let ok=v.SetMasterVolume(old,std::ptr::null()).is_ok();
                crate::log(&format!("volume restore {old} ok={ok}"));
            }
        }}
    }
    fn unbind(&mut self){
        self.restore();
        if let (Some(s),Some(t))=(self.session.take(),self.token.take()){let _=s.RemoveMediaPropertiesChanged(t);}
        self.state.tune(false,false);
        self.menu=Default::default();
        if self.text!=Default::default(){
            self.text=Default::default();
            unsafe{crate::songs::set_song("���޸���","")}
        }
    }
    pub fn owns_session(&self)->bool{self.state.owned && self.session.is_some()}
    pub fn tick(&mut self,selected:bool,paused:bool,remote:bool,key:Option<Action>,mut show:impl FnMut(Option<(u64,Vec<u8>)>)){
        let now=Instant::now();
        if now>=self.next_check{
            self.next_check=now+Duration::from_secs(1);
            let current=find(&self.manager).ok().flatten();
            if current!=self.session {
                self.unbind();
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
        let Some(s)=&self.session else{return};
        if self.menu.open()!=paused {
            let playing=s.GetPlaybackInfo().and_then(|p|p.PlaybackStatus()).ok()==Some(Status::Playing);
            if let Some(a)=self.menu.transition(paused,self.state.owned,playing,selected){
                let ok=send(s,a,self.step).unwrap_or(false);
                crate::log(&format!("menu SMTC {a:?} accepted={ok}"));
                if !ok{self.menu.failed()}
            }
        }
        if paused{return}
        if let Some(a)=self.state.tune(true,selected){
            let ok=send(s,a,self.step).unwrap_or(false);
            crate::log(&format!("SMTC {:?} accepted={ok}",a));
            if !ok{self.state.owned=false;self.unbind();return}
        }
        if selected && self.saved.is_none() && now>=self.retry {
            self.retry=now+Duration::from_millis(500);
            if let Ok(Some(v))=target(){unsafe{
                if let Ok(old)=v.GetMasterVolume(){
                    self.personal=old.min(self.level);
                    self.speaker=remote;
                    let x=if remote{control::LEVELS[self.tier]}else{self.personal};
                    if v.SetMasterVolume(x,std::ptr::null()).is_ok(){
                        crate::log(&format!("NCM volume {old} -> {x}"));
                        self.saved=Some((v,old,x));
                    }
                }
            }}
        }
        if self.speaker!=remote{
            if let Some((v,_,last))=self.saved.as_mut(){unsafe{
                if remote {self.personal=v.GetMasterVolume().unwrap_or(*last);}
                let x=if remote{control::LEVELS[self.tier]}else{self.personal};
                if v.SetMasterVolume(x,std::ptr::null()).is_ok(){
                    *last=x;self.speaker=remote;
                    crate::log(&format!("NCM speaker={remote} volume={x}"));
                }
            }}
        }
        if let Some(a)=key{
            let ok=match a{
                Action::Up|Action::Down=>self.saved.as_mut().is_some_and(|(v,_,last)|unsafe{
                    let Ok(current)=v.GetMasterVolume() else{return false};
                    let tier=control::speaker_step(self.tier,a==Action::Up);
                    let x=if remote{control::LEVELS[tier]}else{control::volume(current,self.step,a==Action::Up)};
                    if v.SetMasterVolume(x,std::ptr::null()).is_err(){return false}
                    *last=x;
                    if remote{self.tier=tier;}
                    crate::log(&format!("NCM speaker={remote} volume={x}"));
                    v.GetMasterVolume().is_ok_and(|y|(y-x).abs()<0.001)
                }),
                _=>send(s,a,self.step).unwrap_or(false)
            };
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
            if rev!=self.revision.load(Ordering::Acquire){return}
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
    }
}
impl Media{
    pub fn pause_on_close(&mut self){
        if self.state.owned{if let Some(s)=&self.session{
            let ok=send(s,Action::Pause,self.step).unwrap_or(false);
            crate::log(&format!("exit: SMTC pause accepted={ok}"));
        }}
        self.restore();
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
    #[test] #[ignore="requires running local NetEase client, read only"]
    fn local_read(){
        let m=Media::new(5).unwrap();
        let s=find(&m.manager).unwrap().expect("unique NCM session");
        let props=s.TryGetMediaPropertiesAsync().unwrap().get().unwrap();
        let text=control::labels(&props.Title().unwrap().to_string(),&props.Artist().unwrap().to_string());
        println!("title chars {} artist chars {}",text.0.chars().count(),text.1.chars().count());
        let (_,p)=artwork(&props).unwrap().unwrap();
        assert_eq!(p.len(),262144);
        println!("RGBA bytes {} unique active audio {}",p.len(),target().unwrap().is_some());
    }
}




fn initial()->f32{
    std::fs::read_to_string(crate::our_dir().join("ncm_wheel_volume.txt")).ok()
        .and_then(|s|s.trim().parse::<u8>().ok()).filter(|x|*x<=100).unwrap_or(25) as f32/100.
}


