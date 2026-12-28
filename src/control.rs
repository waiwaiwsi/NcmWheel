//! Platform-independent decisions. No global media keys.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Action { Play, Pause, Next, Previous, Up, Down }
pub fn unique<T>(mut candidates: impl Iterator<Item=T>) -> Option<T> {
    let one=candidates.next()?;
    candidates.next().is_none().then_some(one)
}
pub fn client(id:&str)->bool { id.eq_ignore_ascii_case("cloudmusic.exe") }
pub fn matches_process(path:&str)->bool {
    path.eq_ignore_ascii_case(r"D:\CloudMusic\cloudmusic.exe")
}
pub fn volume(current:f32, step:u8, up:bool)->f32 {
    let delta=step.clamp(1,100) as f32/100.;
    (current+if up {delta} else {-delta}).clamp(0.,1.)
}
pub fn button(open:bool, highlighted:bool, focus:bool, previous:u16, now:u16)->Option<Action>{
    if !(open && highlighted && focus) {return None}
    if now & 3 == 3 || now & 0x9300 != 0 {return None}
    match now & !previous & 0x6003 {
        0x2000=>Some(Action::Next),0x4000=>Some(Action::Previous),
        1=>Some(Action::Up),2=>Some(Action::Down),_=>None
    }
}
#[derive(Default)]
pub struct State { pub owned:bool, pub artwork:Option<u64> }
impl State {
    pub fn tune(&mut self,connected:bool,selected:bool)->Option<Action>{
        if !connected {self.owned=false;return None}
        if selected==self.owned {return None}
        self.owned=selected;
        Some(if selected {Action::Play} else {Action::Pause})
    }
    pub fn changed(&mut self,hash:Option<u64>)->bool {
        std::mem::replace(&mut self.artwork,hash)!=hash
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test] fn identity(){
        let select=|ids:Vec<&'static str>|unique(ids.into_iter().filter(|x|client(x)));
        assert_eq!(select(vec!["chrome.exe","cloudmusic.exe"]),Some("cloudmusic.exe"));
        assert!(select(vec!["cloudmusic.exe.bak","cloudmusic_reporter.exe"]).is_none());
        assert!(select(vec!["cloudmusic.exe","CloudMusic.exe"]).is_none());
    }
    #[test] fn reconnect(){
        let mut s=State::default();
        let events=[(true,false),(true,true),(true,true),(false,true),(true,true),(true,false),(true,false)];
        assert_eq!(events.into_iter().filter_map(|(c,t)|s.tune(c,t)).collect::<Vec<_>>(),[Action::Play,Action::Play,Action::Pause]);
    }
    #[test] fn pad_edges(){
        for (k,a) in [(8192,Action::Next),(16384,Action::Previous),(5,Action::Up),(6,Action::Down)]{
            assert_eq!(button(true,true,true,0,k),Some(a));
            assert_eq!(button(true,true,true,k,k),None);
            assert_eq!(button(false,true,true,0,k),None);
            assert_eq!(button(true,false,true,0,k),None);
            assert_eq!(button(true,true,false,0,k),None);
        }
    }
    #[test] fn isolated_volume(){
        let paths=[r"C:\game.exe",r"D:\CloudMusic\cloudmusic.exe",r"C:\other\cloudmusic.exe"];
        let mut volumes=[0.4,1.,0.8];
        let i=unique((0..3).filter(|&i|matches_process(paths[i]))).unwrap();
        volumes[i]=volume(volumes[i],5,false);
        assert_eq!(volumes,[0.4,0.95,0.8]);
        assert_eq!(volume(0.99,5,true),1.);
        assert_eq!(volume(0.01,5,false),0.);
    }
    #[test] fn refresh_and_clear(){
        let mut s=State::default();
        assert_eq!([Some(1),Some(1),Some(2),None,None,Some(1)].map(|h|s.changed(h)),[true,false,true,true,false,true]);
    }
}
pub fn labels(title:&str,artist:&str)->(String,String){
    fn clean(x:&str)->String{x.chars().filter(|c|!c.is_control()).collect::<String>().trim().to_owned()}
    let name=clean(title);
    if name.is_empty(){return ("暂无歌曲".into(),String::new())}
    (name,clean(artist))
}
#[test] fn native_labels(){
    assert_eq!(labels("  测试曲名\0","歌手\n"),("测试曲名".into(),"歌手".into()));
    assert_eq!(labels(" ","旧歌手"),("暂无歌曲".into(),String::new()));
}

#[derive(Default)]
pub struct Recheck(u8);
impl Recheck {
    pub fn delay_ms(&mut self,changed:bool,has_art:bool,subscribed:bool)->u64{
        if changed {self.0=2;}
        match self.0 {
            2=>{self.0=1;250},
            1=>{self.0=0;400},
            _ if !has_art || !subscribed=>1000,
            _=>15000,
        }
    }
}
#[test] fn delayed_thumbnail(){
    let mut check=Recheck::default();
    assert_eq!([true,false,false].map(|new|check.delay_ms(new,true,true)),[250,400,15000]);
    assert_eq!(check.delay_ms(false,false,true),1000);
    assert_eq!(check.delay_ms(false,true,false),1000);
    assert_eq!(check.delay_ms(true,true,true),250);
}

// ViceHook 0.33 sdk/inc/main.h. Pause includes the period with no script ticks.
pub const MAP:u32=8;
pub const PAUSE_MENU:u32=16;
pub const PAUSED:u32=32;
pub const NOT_READY:u32=0x80000000;
pub fn pause_flag(bits:u32,known:u32,was_open:bool)->bool{
    if bits & known & (MAP|PAUSE_MENU|PAUSED)!=0{return true}
    was_open && (known & PAUSED==0 || bits&NOT_READY!=0)
}

#[derive(Default)]
pub struct Menu { open:bool, resume:bool }
impl Menu{
    pub fn transition(&mut self,open:bool,owned:bool,playing:bool,selected:bool)->Option<Action>{
        if open==self.open{return None}
        self.open=open;
        if open {
            self.resume=owned && playing;
            return self.resume.then_some(Action::Pause)
        }
        let resume=std::mem::take(&mut self.resume);
        (resume && owned && selected && !playing).then_some(Action::Play)
    }
    pub fn failed(&mut self){self.resume=false;}
    pub fn open(&self)->bool{self.open}
}
#[test]fn map_and_menu_during_script_stop(){
    let mut m=Menu::default();
    for mask in [MAP,PAUSE_MENU,PAUSED]{
        assert!(pause_flag(mask,mask,false));
        assert_eq!(m.transition(true,true,true,true),Some(Action::Pause));
        assert!(pause_flag(NOT_READY,0,true));
        assert_eq!(m.transition(true,true,false,true),None);
        assert!(!pause_flag(0,PAUSED,true));
        assert_eq!(m.transition(false,true,false,true),Some(Action::Play));
        assert_eq!(m.transition(false,true,true,true),None);
    }
}
#[test]fn manual_pause_and_unrelated_audio(){
    for (owned,playing) in [(true,false),(false,true)]{
        let mut m=Menu::default();
        assert_eq!(m.transition(true,owned,playing,true),None);
        assert_eq!(m.transition(false,owned,false,true),None);
    }
}
#[test]fn no_resume_after_leaving_or_failure(){
    for lost in [true,false]{
        let mut m=Menu::default();
        assert_eq!(m.transition(true,true,true,true),Some(Action::Pause));
        if !lost{m.failed()}
        assert_eq!(m.transition(false,true,false,!lost),None);
    }
}


#[test]
fn dpad(){
    for k in [0x1000,0x8000,0x100,0x200,0x1100,0x8100,3,0x2001]{
        assert_eq!(button(true,true,true,4,4|k),None);
    }
    for (k,a) in [(1,Action::Up),(2,Action::Down)]{
        assert_eq!(button(true,true,true,4,4|k),Some(a));
        assert_eq!(button(true,true,true,4|k,4|k),None);
        assert_eq!(button(true,true,true,4|k,4),None);
        assert_eq!(button(false,true,true,4,k),None);
    }    assert_eq!(volume(0.25,20,true),0.45);
    assert_eq!(volume(0.1,20,false),0.);
}
#[derive(Default)]

pub struct Speaker{live:bool,miss:u8}
impl Speaker{
    pub fn update(&mut self,eligible:bool,selection:Option<bool>,request:bool)->bool{
        if !eligible {*self=Self::default();return false}
        if let Some(ours)=selection{self.live=ours;self.miss=0;}
        if request {self.miss=0} else {self.miss=self.miss.saturating_add(1)}
        if self.miss>=8{self.live=false}
        self.live
    }
}
#[test]
fn speaker_lifecycle(){
    let mut s=Speaker::default();
    assert!(!s.update(true,None,true));
    assert!(!s.update(true,Some(false),true));
    assert!(s.update(true,Some(true),true));
    assert!(s.update(true,None,true));
    assert!(!s.update(true,Some(false),true));
    assert!(s.update(true,Some(true),true));
    for _ in 0..7{assert!(s.update(true,None,false))}
    assert!(!s.update(true,None,false));
    assert!(!s.update(false,Some(true),true));
}
pub const LEVELS:[f32;3]=[0.30,0.55,0.80];
pub fn speaker_step(i:usize,up:bool)->usize{
    if up {(i+1).min(2)} else {i.saturating_sub(1)}
}
#[test]
fn speaker_levels(){
    let mut i=0;
    for (up,v) in [(false,0.30),(true,0.55),(true,0.80),(true,0.80),(false,0.55),(false,0.30)]{
        i=speaker_step(i,up);assert_eq!(LEVELS[i],v)
    }
}
