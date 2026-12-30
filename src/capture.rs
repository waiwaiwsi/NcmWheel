//! NetEase process loopback. Based on c4k3ss/beat.rs b8f305e (MIT).
use std::sync::Arc;
use windows::core::{implement,Interface,GUID,HRESULT,IUnknown,PROPVARIANT};
use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,IAgileObject,IAgileObject_Impl,COINIT_MULTITHREADED};
use crate::log;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentThreadId, OpenProcess, SetEvent, WaitForSingleObject, PROCESS_SYNCHRONIZE};

const SR: u32 = 48000;
const CH: usize = 8;
const MASK_7_1: u32 = 0x63f;
// An activation may finish after our 30s wait expires. Its callback owns the event and keeps unload blocked.
static ACTIVATIONS: AtomicU32 = AtomicU32::new(0);
// Once an activation is abandoned or finalized off-thread, COM cleanup may still execute DLL code after a count
// reaches zero. Conservatively keep this session loaded; only exiting the game resets this sticky guard.
static UNLOAD_BLOCKED: AtomicBool = AtomicBool::new(false);
struct ActivationWait<'a> { blocked: &'a AtomicBool, completed: bool }
impl Drop for ActivationWait<'_> {
    fn drop(&mut self) { if !self.completed { self.blocked.store(true, Ordering::SeqCst); } }
}
/// Shared by the waiting capture thread and the COM completion handler. A late callback still owns a valid event.
struct Activation { event: usize, owner: u32 }
impl Activation {
    fn new() -> Result<Arc<Self>, String> {
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) } as usize;
        if event == 0 { return Err("CreateEvent for activation failed".into()); }
        ACTIVATIONS.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(Self { event, owner: unsafe { GetCurrentThreadId() } }))
    }
}
impl Drop for Activation {
    fn drop(&mut self) {
        // If a Windows callback drops the last Arc, its COM Release epilogue still follows this destructor.
        if unsafe { GetCurrentThreadId() } != self.owner { UNLOAD_BLOCKED.store(true, Ordering::SeqCst); }
        unsafe { CloseHandle(self.event as _); }
        ACTIVATIONS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Done(Arc<Activation>);
impl Drop for Done {
    fn drop(&mut self) {
        // Mark before the handler's Arc field and generated COM Release epilogue run, even if the waiter still
        // holds another Arc. A zero Activation count later must never re-enable unload after off-thread cleanup.
        if unsafe { GetCurrentThreadId() } != self.0.owner { UNLOAD_BLOCKED.store(true, Ordering::SeqCst); }
    }
}
impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _op: Option<&IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        unsafe { SetEvent(self.0.event as _); }
        Ok(())
    }
}
impl IAgileObject_Impl for Done_Impl {}

/// PROPVARIANT holding a VT_BLOB (the layout ActivateAudioInterfaceAsync reads).
#[repr(C)]
struct BlobVariant { vt: u16, r1: u16, r2: u16, r3: u16, cb: u32, _pad: u32, p: *const u8 }

/// Capture until NetEase exits, an error happens or stop() is called.
unsafe fn capture(pid: u32) -> Result<(), String> {
    let proc_h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
    if proc_h.is_null() { return Err(format!("OpenProcess({pid}) failed")); }
    let ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
    let _close = Handles([ev, proc_h]); // also when a panic leaves capture_with (run restarts the capture)
    #[cfg(not(test))]
    if !crate::media::client_pid(pid){return Err("NetEase PID no longer matches".into())}
    capture_with(pid, proc_h as usize, ev as usize)
}

/// Closes capture()'s handles on every way out of it.
struct Handles([windows_sys::Win32::Foundation::HANDLE; 2]);
impl Drop for Handles {
    fn drop(&mut self) { for &h in &self.0 { if !h.is_null() { unsafe { CloseHandle(h); } } } }
}

/// An audio client on the process loopback of `pid`'s tree (not initialized yet).
unsafe fn loopback_client(pid: u32) -> Result<IAudioClient, String> {
    let activation = Activation::new()?;
    let done = activation.event;
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 { ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } },
    };
    let pv = BlobVariant { vt: 65 /* VT_BLOB */, r1: 0, r2: 0, r3: 0, cb: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                           _pad: 0, p: &params as *const _ as *const u8 };
    let handler: IActivateAudioInterfaceCompletionHandler = Done(activation.clone()).into();
    let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID,
        Some(&pv as *const BlobVariant as *const PROPVARIANT), &handler).map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;
    // A timeout/panic abandons the waiter. Do not infer unload safety from a later zero callback count.
    let mut wait = ActivationWait { blocked: &UNLOAD_BLOCKED, completed: false };
    let t0 = Instant::now();
    while WaitForSingleObject(done as _, 200) != WAIT_OBJECT_0 {
        if t0.elapsed() > Duration::from_secs(30) { return Err("audio activation did not complete in 30 s".into()); }
    }
    let mut hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    op.GetActivateResult(&mut hr, &mut unk).map_err(|e| format!("GetActivateResult: {e}"))?;
    hr.ok().map_err(|e| format!("process loopback activation: {e}"))?;
    let client: IAudioClient = unk.ok_or("no audio client")?.cast().map_err(|e| format!("IAudioClient: {e}"))?;
    wait.completed = true;
    Ok(client)
}

/// 32-bit float at SR in `channels` channels laid out as `mask`. Float: while NetEase is lowered to -80 dB for item 3
/// (inject.rs) the signal is 10000x smaller, which 16 bits would not hold; float keeps it exact.
fn float_format(channels: u16, mask: u32) -> WAVEFORMATEXTENSIBLE {
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX { wFormatTag: 0xfffe /* WAVE_FORMAT_EXTENSIBLE */, nChannels: channels, nSamplesPerSec: SR,
            nAvgBytesPerSec: SR * 4 * channels as u32, nBlockAlign: 4 * channels, wBitsPerSample: 32, cbSize: 22 },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
        dwChannelMask: mask,
        SubFormat: GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71), // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    }
}
const CAPTURE_SESSION: GUID = GUID::from_u128(0x6a3c1f52_8d47_4e0b_9b1e_5f2a7c93d41e);
unsafe fn init_capture(client: &IAudioClient, f: &WAVEFORMATEXTENSIBLE, session: Option<&GUID>) -> windows::core::Result<()> {
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        2_000_000, 0, &f.Format, session.map(|g| g as *const GUID))
}

/// A refused own session or 7.1 layout was logged (once per game).
static INIT_SAID: AtomicBool = AtomicBool::new(false);

unsafe fn capture_with(pid: u32, proc_h: usize, ev: usize) -> Result<(), String> {
    if ev == 0 { return Err("CreateEvent failed".into()); }
    // 7.1 in our own session, then 7.1 in the game's, then stereo the same way (stereo is what every version before
    // v0.3.3-rc.2 asked for; neither refusal has been seen). A client whose Initialize failed is not reused.
    let mut client = loopback_client(pid)?;
    let mut picked = None;
    let mut refused = Vec::new();
    for (k, (c, mask, own)) in [(CH, MASK_7_1, true), (CH, MASK_7_1, false), (2, 0x3, true), (2, 0x3, false)].into_iter().enumerate() {
        if k > 0 { client = loopback_client(pid)?; }
        match init_capture(&client, &float_format(c as u16, mask), own.then_some(&CAPTURE_SESSION)) {
            Ok(()) => { picked = Some((c, own)); break; }
            Err(e) => refused.push(format!("{} in {}: {e}", if c == 2 { "stereo" } else { "7.1" }, if own { "its own session" } else { "the game's" })),
        }
    }
    let Some((ch, own)) = picked else { return Err(format!("Initialize: {}", refused.join("; "))); };
    if !refused.is_empty() && !INIT_SAID.swap(true, Ordering::Relaxed) {
        log(&format!("beat: capture refused ({}); capturing {} in {}", refused.join("; "), if ch == 2 { "stereo" } else { "7.1" },
                     if own { "its own audio session" } else { "the game's audio session" }));
    }
    client.SetEventHandle(HANDLE(ev as *mut _)).map_err(|e| format!("SetEventHandle: {e}"))?;
    let cap: IAudioCaptureClient = client.GetService().map_err(|e| format!("GetService: {e}"))?;
    client.Start().map_err(|e| format!("Start: {e}"))?;
    log(&format!("WASAPI pid={pid} channels={ch} private_session={own}"));
    READY.store(pid,Ordering::Release);
    let mut res=Ok(());
    let mut stereo: Vec<f32> = Vec::with_capacity(8192);
    while WANT.load(Ordering::Acquire)==pid {
        if WaitForSingleObject(proc_h as _, 0) == WAIT_OBJECT_0 { log("beat: NetEase exited"); break; }
        WaitForSingleObject(ev as _, 100);
        loop {
            let n = match cap.GetNextPacketSize() { Ok(n) => n, Err(e) => { res = Err(format!("GetNextPacketSize: {e}")); break; } };
            if n == 0 { break; }
            let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut::<u8>(), 0u32, 0u32, 0u64);
            if let Err(e) = cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)) { res = Err(format!("GetBuffer: {e}")); break; }

            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null(){
                crate::source::push(None,frames as usize);
            }else{
                let s=std::slice::from_raw_parts(data as *const f32,frames as usize*ch);
                front_pair(s,ch,&mut stereo);
                crate::source::push(Some(&stereo),frames as usize);
            }
            cap.ReleaseBuffer(frames).map_err(|e|format!("ReleaseBuffer: {e}"))?;
        }
        if res.is_err(){break}
    }
    let _=client.Stop();
    res
}
fn front_pair(input: &[f32], ch: usize, out: &mut Vec<f32>) -> bool {
    let fin = |x: f32| if x.is_finite() { x } else { 0.0 };
    out.clear();
    let center = ch >= 3
        && input.chunks_exact(ch).all(|f| fin(f[0]) == 0.0 && fin(f[1]) == 0.0)
        && input.chunks_exact(ch).any(|f| fin(f[2]) != 0.0);
    let (l, r) = if center { (2, 2) } else { (0, 1) };
    out.extend(input.chunks_exact(ch).flat_map(|f| [fin(f[l]), fin(f[r])]));
    center
}

static WANT:AtomicU32=AtomicU32::new(0);
static READY:AtomicU32=AtomicU32::new(0);
static THREAD:std::sync::OnceLock<std::thread::Thread>=std::sync::OnceLock::new();
pub fn ready(pid:u32)->bool{pid!=0 && READY.load(Ordering::Acquire)==pid}
pub fn request(pid:u32){
    if WANT.swap(pid,Ordering::AcqRel)!=pid {if let Some(t)=THREAD.get(){t.unpark()}}
}
pub fn start()->Result<(),String>{
    let worker=std::thread::Builder::new().name("NcmWave".into()).spawn(||unsafe{
        if CoInitializeEx(None,COINIT_MULTITHREADED).is_err(){log("capture COM failed");return}
        while !crate::QUIT.load(Ordering::Acquire){
            let pid=WANT.load(Ordering::Acquire);
            if pid==0 {std::thread::park_timeout(Duration::from_secs(1));continue}
            let result=std::panic::catch_unwind(||capture(pid));
            READY.store(0,Ordering::Release);
            crate::source::enable(false);
            match result{Ok(Ok(()))=>{},Ok(Err(e))=>log(&format!("WASAPI: {e}")),Err(_)=>log("WASAPI panic")}
            if WANT.load(Ordering::Acquire)==pid{std::thread::park_timeout(Duration::from_secs(2))}
        }
        CoUninitialize();
    }).map_err(|e|e.to_string())?;
    let _=THREAD.set(worker.thread().clone());
    Ok(())
}
#[test]
#[ignore="Windows render endpoint; run this fixture alone"]
fn live_ring(){
    use crate::source;
    use windows::Win32::System::Com::{CoCreateInstance,CLSCTX_ALL};
    unsafe{
        CoInitializeEx(None,COINIT_MULTITHREADED).unwrap();
        let en:IMMDeviceEnumerator=CoCreateInstance(&MMDeviceEnumerator,None,CLSCTX_ALL).unwrap();
        let dev=en.GetDefaultAudioEndpoint(eRender,eConsole).unwrap();
        let out:IAudioClient=dev.Activate(CLSCTX_ALL,None).unwrap();
        let fmt=float_format(2,3);
        let id=GUID::from_u128(0x24746573_7470_46fe_8393_5f74c9a67bb0);
        out.Initialize(AUDCLNT_SHAREMODE_SHARED,AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,10000000,0,&fmt.Format,Some(&id)).unwrap();
        let v:ISimpleAudioVolume=out.GetService().unwrap();
        let rc:IAudioRenderClient=out.GetService().unwrap();
        let saved=v.GetMasterVolume().unwrap();
        let pid=std::process::id();
        start().unwrap();
        request(pid);
        for _ in 0..60{if ready(pid){break}std::thread::sleep(Duration::from_millis(50))}
        assert!(ready(pid),"WASAPI activation failed");
        let other:IAudioClient=dev.Activate(CLSCTX_ALL,None).unwrap();
        let second=GUID::from_u128(0x24746573_7470_46fe_8393_5f74c9a67bb1);
        other.Initialize(AUDCLNT_SHAREMODE_SHARED,AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,10000000,0,&fmt.Format,Some(&second)).unwrap();
        let v2:ISimpleAudioVolume=other.GetService().unwrap();
        let original=v2.GetMasterVolume().unwrap();
        v2.SetMasterVolume(0.43,std::ptr::null()).unwrap();
        let route=crate::media::fixture_route(pid,v.clone(),v2.clone());
        assert!((v.GetMasterVolume().unwrap()-source::LOW).abs()<0.000001);
        assert!((v2.GetMasterVolume().unwrap()-source::LOW).abs()<0.000001);
        std::thread::sleep(Duration::from_millis(400));
        source::enable(true);
        let n=out.GetBufferSize().unwrap().min(48000);
        let dst=std::slice::from_raw_parts_mut(rc.GetBuffer(n).unwrap() as *mut f32,2*n as usize);
        for (i,frame) in dst.chunks_exact_mut(2).enumerate(){
            frame.fill(0.);
            frame[usize::from(i>=16800)]=0.12*(i as f32*std::f32::consts::TAU/48.).sin();
        }
        rc.ReleaseBuffer(n,0).unwrap();
        out.Start().unwrap();
        let mut blk=[0.;768];
        let mut peaks=[[0f32;3];2];let mut sample=0;
        for _ in 0..150{
            std::thread::sleep(Duration::from_micros(5100));
            if source::render(&mut blk){
                for i in 0..256{
                    let l=blk[i];let r=blk[256+i];let m=blk[512+i];
                    assert!((m-(l+r)*0.5).abs()<0.000001);
                    if (4800..14400).contains(&sample)||(21600..31200).contains(&sample){
                        let pk=&mut peaks[usize::from(sample>16800)];
                        for (x,v) in pk.iter_mut().zip([l,r,m]){*x=x.max(v.abs())}
                    }
                    sample+=1;
                }
            }
        }
        out.Stop().unwrap();
        println!("peaks={peaks:?} {}",source::status());
        drop(route);
        let restored=v2.GetMasterVolume().unwrap();
        v2.SetMasterVolume(original,std::ptr::null()).unwrap();
        println!("restored both session levels: {} and {}",v.GetMasterVolume().unwrap(),restored);
        assert!((restored-0.43).abs()<0.00001);
        request(0);
        std::thread::sleep(Duration::from_millis(180));
        assert!((v.GetMasterVolume().unwrap()-saved).abs()<0.00001);
        for i in 0..2 {
            assert!((0.045..0.075).contains(&peaks[i][i]));
            assert!(peaks[i][1-i]<peaks[i][i]*0.125,"opposite channel within 18 dB");
        }
    }
}

#[test]
fn channels_exact(){
    let mut out=Vec::new();
    assert!(!front_pair(&[1.,0.,0.,0.,0.,0.,0.,0.,0.,1.,0.,0.,0.,0.,0.,0.],8,&mut out));
    assert_eq!(out,[1.,0.,0.,1.]);
    assert!(front_pair(&[0.,0.,0.3,0.,0.,0.,0.,0.],8,&mut out));
    assert_eq!(out,[0.3,0.3]);
}
