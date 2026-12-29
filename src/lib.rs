//! NcmWheel, derived from c4k3ss MIT station and wheel code. See LICENSE.
#![allow(clippy::missing_safety_doc)]
mod inject;
mod source;
mod capture;

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, FreeLibrary, GetLastError, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HMODULE, HINSTANCE, TRUE};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW, GetModuleHandleW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS};
use windows_sys::Win32::System::ProcessStatus::{EnumProcessModules, GetModuleFileNameExW, GetModuleInformation, MODULEINFO};
use windows_sys::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
use windows_sys::Win32::System::Threading::{CreateMutexW, CreateThread, GetCurrentProcess};

mod game;
mod hook;
mod setup;
pub mod probe;
pub mod icon;
// research tools (exports for tools/inject.py `call`), built with `--features dev` only
#[cfg(feature = "dev")] pub mod watch;
#[cfg(feature = "dev")] pub mod textlog;
#[cfg(feature = "dev")] pub mod natlog;
#[cfg(feature = "dev")] pub mod rec;
pub mod songs;
pub mod silence;


pub mod dance;











/// The game build every address in this DLL is for: the Xbox Series master build 1.0.2.1 (larp maps it as
/// larp-image-b99f876b74d4a77f.dll; other runtimes as <runtime>-image-<hash>.dll). Its PE header says this; it is only
/// logged (a runtime may edit the header). The build is told by its code: signature().
const GAME_TIMESTAMP: u32 = 0x6af7_83d4;
/// The game image was found by its code (signature()): exports that touch game memory refuse to run before that.
static BUILD_OK: AtomicBool = AtomicBool::new(false);
pub fn build_ok() -> bool { BUILD_OK.load(Ordering::SeqCst) }

/// main_thread is running (set in DllMain, cleared when it returns)
pub(crate) static RUNNING: AtomicBool = AtomicBool::new(false);
/// unload requested (vi_link_stop): main_thread stops waiting/retrying and returns
pub(crate) static QUIT: AtomicBool = AtomicBool::new(false);

/// Sleep `secs` in 100 ms steps; false = unload requested.
fn nap(secs: u64) -> bool {
    for _ in 0..secs * 10 { if QUIT.load(Ordering::SeqCst) { return false; } std::thread::sleep(std::time::Duration::from_millis(100)); }
    !QUIT.load(Ordering::SeqCst)
}
static IMAGE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static mut OUR_MODULE: HMODULE = std::ptr::null_mut();
/// This copy owns the game patches (named mutex per process: a second ncm_wheel.dll, e.g. inject.py load next to the
/// Larp\mods copy, stays idle and must not tear anything down on unload)
static ACTIVE: AtomicBool = AtomicBool::new(false);
static mut INSTANCE: HANDLE = std::ptr::null_mut();

/// Log file next to the DLL: ncm_wheel.log (append).
pub fn log(msg: &str) {
    let path = our_dir().join("ncm_native.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        // one write per line: two threads' lines do not mix (writeln! writes in pieces; the file is opened to append)
        let _ = f.write_all(format!("{:>6} {}\n", t % 100000, msg).as_bytes());
    }
}

pub fn our_dir() -> std::path::PathBuf {
    let p = our_path();
    p.parent().map(|d| d.to_path_buf()).unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// A path as the log shows it, without the player's Windows user name (logs get pasted into public issues): the profile
/// folder reads %USERPROFILE%, and the name reads <user> wherever else it shows (C:\Users\<name>, Wine's \home\<name>,
/// or any folder named like the profile).
pub fn log_path(p: &std::path::Path) -> String {
    let user = std::env::var("USERNAME").ok();
    hide_user(p, std::env::var_os("USERPROFILE").map(std::path::PathBuf::from).as_deref(), user.as_deref())
}

fn hide_user(p: &std::path::Path, home: Option<&std::path::Path>, user: Option<&str>) -> String {
    use std::path::{Component, Prefix};
    // \\?\C: is C: and \\?\UNC\server\share is \\server\share: the same folder either way
    let key = |c: &Component| match c {
        Component::Prefix(x) => match x.kind() {
            Prefix::VerbatimDisk(d) | Prefix::Disk(d) => format!("{}:", (d as char).to_ascii_lowercase()),
            Prefix::VerbatimUNC(s, h) | Prefix::UNC(s, h) => format!(r"\\{}\{}", s.to_string_lossy(), h.to_string_lossy()).to_lowercase(),
            _ => c.as_os_str().to_string_lossy().to_lowercase(),
        },
        _ => c.as_os_str().to_string_lossy().to_lowercase(),
    };
    let parts: Vec<Component> = p.components().collect();
    let hs: Vec<Component> = home.map(|h| h.components().collect()).unwrap_or_default();
    // the profile's own folder name; a home of only a drive (or nothing) would match every path on it
    let name = match hs.last() { Some(c @ Component::Normal(_)) => Some(key(c)), _ => None };
    // the profile folder's name and the account name: they differ after a rename, or as C:\Users\Bob.PC
    let names: Vec<String> = name.iter().cloned().chain(user.map(str::to_lowercase)).filter(|n| !n.is_empty()).collect();
    let named = |n: &str| names.iter().any(|x| x == n);
    let inside = name.is_some() && parts.len() >= hs.len() && parts.iter().zip(&hs).all(|(a, b)| key(a) == key(b));
    let (mut out, skip) = if inside { (std::path::PathBuf::from("%USERPROFILE%"), hs.len()) } else { (std::path::PathBuf::new(), 0) };
    let (mut normal, mut users) = (0, false);
    for c in &parts[skip..] {
        if let Component::Prefix(x) = c {
            if let Prefix::UNC(s, h) | Prefix::VerbatimUNC(s, h) = x.kind() {
                // a server or share named like the user: \\server\Bob
                let hide = |n: &std::ffi::OsStr| {
                    let n = n.to_string_lossy();
                    if named(&n.to_lowercase()) { "<user>".to_string() } else { n.into_owned() }
                };
                out.push(format!(r"\\{}\{}", hide(s), hide(h)));
                continue;
            }
        }
        if let Component::Normal(_) = c {
            normal += 1;
            let k = key(c);
            if (normal == 2 && users) || named(&k) { out.push("<user>"); continue; }
            if normal == 1 && !inside { users = k == "users" || k == "home"; }
        }
        out.push(c.as_os_str());
    }
    out.display().to_string()
}

/// Full path of this DLL.
pub fn our_path() -> std::path::PathBuf {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(OUR_MODULE, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n]))
}

/// The process we are loaded into is rundll32 (the updater's box helper, which only needs the vi_box export and must not
/// start anything). Any other host is a game runtime (larp.exe, or whatever loads .asi files).
fn host_is_rundll32() -> bool {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    String::from_utf16_lossy(&buf[..n]).to_lowercase().ends_with("\\rundll32.exe")
}

/// Code bytes of build 1.0.2.1 where this DLL hooks it (function entries and call instructions): (hits, sites) in the
/// module at `base`. Runtimes patch other places in the image (larp: tex_lock and 13 loads); an earlier copy of this
/// DLL leaves its music guard in, and another mod may hook a few of these, so most of them is enough (is_game).
unsafe fn signature(base: usize, size: usize) -> (usize, usize) {
    let mut sites: Vec<(usize, Vec<u8>)> = vec![
        (silence::FN_CREATE_STREAM, silence::PROLOGUE.to_vec()),
        (songs::FN_TEXT_RESOLVE, songs::PRO_RESOLVE.to_vec()),
        (songs::FN_TITLE_KEY, songs::PRO_KEY.to_vec()),
        (songs::FN_ARTIST_KEY, songs::PRO_KEY.to_vec()),
        (songs::FN_TITLE_STREAM_KEY, songs::PRO_STREAM_KEY.to_vec()),
        (songs::FN_ARTIST_STREAM_KEY, songs::PRO_STREAM_KEY.to_vec()),
    ];
    for s in dance::SITES { sites.push((s, hook::rel32_call(base + s, base + dance::FN_STREAM_FOR).to_vec())); }
    for s in dance::DIRECT { sites.push((s, hook::rel32_call(base + s, base + dance::FN_STATION_STREAM).to_vec())); }
    let hits = sites.iter().enumerate().filter(|(index,(rva, want))| {
        let matched=
        rva + want.len() <= size && probe::readable(base + rva, want.len())
            && std::slice::from_raw_parts((base + rva) as *const u8, want.len()) == want.as_slice();
        let matched = matched || (*index==1 && size==0xB06D000 && pe_timestamp(base)==GAME_TIMESTAMP && hook::vice_text(base+rva));
        if !matched && size==0xB06D000 && pe_timestamp(base)==GAME_TIMESTAMP {
            static MISSES:std::sync::atomic::AtomicUsize=std::sync::atomic::AtomicUsize::new(0);
            let bit=1usize<<index;
            if MISSES.fetch_or(bit,Ordering::Relaxed)&bit==0 {log(&format!("signature mismatch at upstream site #{}",index));}
        }
        matched
    }).count();
    (hits, sites.len())
}
fn is_game((hits, sites): (usize, usize)) -> bool { hits == sites }

/// The module list: the game image (found by its code), or else whether a module of 16 MB or more named like a
/// runtime's game image (`*-image-*`) is there with other code (another game build, or not filled in yet).
enum Scan { Game { base: usize, size: usize, name: String, sig: (usize, usize) }, Other { name: String, sig: (usize, usize) }, Nothing }

unsafe fn scan_modules() -> Scan {
    let proc = GetCurrentProcess();
    // Darner maps the game into the main module. Its size differs from the disk PE.
    // The main executable is pinned for the life of the process.
    let main=GetModuleHandleW(std::ptr::null());
    if !main.is_null(){
        let mut info:MODULEINFO=std::mem::zeroed();
        if GetModuleInformation(proc,main,&mut info,std::mem::size_of::<MODULEINFO>() as u32)!=0{
            let base=info.lpBaseOfDll as usize;
            let size=info.SizeOfImage as usize;
            if size==0xB06D000 && pe_timestamp(base)==GAME_TIMESTAMP{
                let sig=signature(base,size);
                static REPORTED: AtomicBool=AtomicBool::new(false);
                if !REPORTED.swap(true,Ordering::Relaxed){
                    log(&format!("Darner running build size {size:#x}, matched {}/{} sites",sig.0,sig.1));
                }
                if is_game(sig){return Scan::Game{base,size,name:"Darner main".into(),sig}}
                return Scan::Other{name:"Darner main".into(),sig}
            }
        }
    }
    let mut mods = [std::ptr::null_mut::<core::ffi::c_void>(); 1024];
    let mut needed = 0u32;
    if EnumProcessModules(proc, mods.as_mut_ptr() as *mut HMODULE, (mods.len() * 8) as u32, &mut needed) == 0 { return Scan::Nothing; }
    let n = (needed as usize / 8).min(mods.len());
    let mut other = Scan::Nothing;
    for &m in &mods[..n] {
        // a reference of our own while it is looked at: the module cannot be unloaded under the reads (gone: skipped)
        let mut held: HMODULE = std::ptr::null_mut();
        if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, m as *const u16, &mut held) == 0 || held != m as HMODULE {
            if !held.is_null() { FreeLibrary(held); }
            continue;
        }
        let r = look_at(proc, held);
        FreeLibrary(held);
        match r {
            Some(Scan::Game { base, size, name, sig }) => return Scan::Game { base, size, name, sig },
            Some(o) => other = o,
            None => {}
        }
    }
    other
}

/// One module, held by the caller: the game, a runtime image module with other code, or None.
unsafe fn look_at(proc: HANDLE, m: HMODULE) -> Option<Scan> {
    let mut info = MODULEINFO { lpBaseOfDll: std::ptr::null_mut(), SizeOfImage: 0, EntryPoint: std::ptr::null_mut() };
    if GetModuleInformation(proc, m, &mut info, std::mem::size_of::<MODULEINFO>() as u32) == 0 { return None; }
    let (base, size) = (info.lpBaseOfDll as usize, info.SizeOfImage as usize);
    if size < 0x100_0000 { return None; } // the game is ~185 MB; a runtime's small Xbox system DLLs are under 1 MB
    let mut buf = [0u16; 512];
    let len = GetModuleFileNameExW(proc, m, buf.as_mut_ptr(), buf.len() as u32) as usize;
    let path = String::from_utf16_lossy(&buf[..len]);
    let name = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string();
    let sig = signature(base, size);
    if is_game(sig) { return Some(Scan::Game { base, size, name, sig }); }
    if name.to_lowercase().contains("-image-") { Some(Scan::Other { name, sig }) } else { None }
}

static FOUND: std::sync::Mutex<Option<(usize, usize)>> = std::sync::Mutex::new(None);

/// The game image (base, size), once found by its code; it stays mapped for the life of the process.
pub fn find_image() -> Option<(usize, usize)> {
    let found = FOUND.lock().ok().and_then(|f| *f);
    if found.is_some() { return found; }
    match unsafe { scan_modules() } {
        Scan::Game { base, size, .. } => { if let Ok(mut f) = FOUND.lock() { *f = Some((base, size)); } Some((base, size)) }
        _ => None,
    }
}

/// The image's PE header TimeDateStamp (0 if the header is not there).
unsafe fn pe_timestamp(base: usize) -> u32 {
    if !probe::readable(base, 0x40) || core::ptr::read_unaligned(base as *const u16) != 0x5a4d { return 0; }
    let e = core::ptr::read_unaligned((base + 0x3c) as *const u32) as usize;
    if e > 0x1000 || !probe::readable(base + e, 0x18) || core::ptr::read_unaligned((base + e) as *const u32) != 0x4550 { return 0; }
    core::ptr::read_unaligned((base + e + 8) as *const u32)
}

pub fn image_base() -> usize { IMAGE.load(Ordering::SeqCst) }
/// Wait (reads only) until the game has what the install steps use: the station list, the wheel's UI table and the
/// icon slot table. Loaded from Larp\mods\ the DLL starts with the process, long before
/// those exist; loaded into a running game they are all there at once. Returns the (current) radio object.
unsafe fn wait_ready(image: usize) -> Option<usize> {
    let t0 = std::time::Instant::now();
    let mut last = String::new();
    loop {
        let r = game::radio_object(image);
        let missing: Vec<&str> = if r == 0 { vec!["radio object"] } else {
            [("stations", setup::template_ready(r)), ("wheel UI table", setup::ui_ready(r)), ("icon slots", icon::ready(image))]
                .iter().filter(|p| !p.1).map(|p| p.0).collect()
        };
        if missing.is_empty() {
            let waited = t0.elapsed().as_secs();
            if waited >= 2 {
                log(&format!("ready after {waited} s; settling 5 s"));
                if !nap(5) { return None; }
            }
            let r = game::radio_object(image);
            return if r != 0 { Some(r) } else { None };
        }
        let m = missing.join(", ");
        if m != last { log(&format!("ready: waiting for {m} ({} s)", t0.elapsed().as_secs())); last = m; }
        if !nap(2) { return None; }
    }
}

/// Run `f` until it succeeds, at most `tries` times `secs` apart; logs each new failure. None = gave up.
fn retry<T>(what: &str, tries: u32, secs: u64, mut f: impl FnMut() -> Result<T, String>) -> Option<T> {
    let mut last = String::new();
    for i in 0..tries {
        match f() {
            Ok(v) => { if i > 0 { log(&format!("{what}: ok on try {}", i + 1)); } return Some(v); }
            Err(e) => { if e != last { log(&format!("{what}: {e} (try {}/{tries})", i + 1)); last = e; } }
        }
        if i + 1 < tries && !nap(secs) { log(&format!("{what}: unload requested, stopping")); return None; }
    }
    log(&format!("{what}: gave up after {tries} tries"));
    None
}

/// A bug of ours that panics is logged, and ends only the thread it happened on: the background threads (std threads:
/// link, files, update, close) and the start-up thread (main_thread catches it) stop, the game goes on; the beat capture
/// restarts a few times first (beat.rs run), and the link thread puts Spotify's volume back (inject.rs). Release builds
/// unwind for this (Cargo.toml); with panic = "abort" up to v0.3.1 any such slip ended the whole game, without a larp
/// crash report (v0.3.1: the beat thread, after a long session). A panic inside a game hook still ends the game: it
/// cannot unwind into the game's code.
fn log_panics() {
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let name = std::thread::current().name().unwrap_or("start-up").to_string();
        log(&format!("BUG (please report it with this log): the {name} thread panicked: {info}"));
        print(info);
    }));
}

unsafe extern "system" fn main_thread(_: *mut core::ffi::c_void) -> u32 {
    log_panics();
    match std::panic::catch_unwind(|| start_up()) {
        Ok(rc) => rc,
        Err(_) => { RUNNING.store(false, Ordering::SeqCst); 1 } // logged by the hook; what is in stays in
    }
}

fn start_up() -> u32 { unsafe {
    log(&format!("ncm_wheel WASAPI loaded from {}", log_path(&our_dir())));
    // one active copy per game process
    let name: Vec<u16> = format!("Local\\ncm_wheel_{}", std::process::id()).encode_utf16().chain(Some(0)).collect();
    let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
    if h.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
        log("another ncm_wheel.dll is already active in this game; this copy stays idle");
        if !h.is_null() { CloseHandle(h); }
        RUNNING.store(false, Ordering::SeqCst);
        return 1;
    }
    INSTANCE = h; ACTIVE.store(true, Ordering::SeqCst);
    // the game image, by its code. A process with none (a launcher that also loads .asi files) never gets past this and
    // is not counted as a start by the updater. A runtime's image module with other code for a minute: another build.

    let mut other_since: Option<std::time::Instant> = None;
    let mut waited_logged = false;
    let t0 = std::time::Instant::now();
    let (base, _size) = loop {
        let scan = scan_modules();
        match scan {
            Scan::Game { base, size, name, sig } => {
                log(&format!("game image {name} at {base:#x} size {size:#x}: code of build 1.0.2.1 ({}/{} sites)", sig.0, sig.1));
                if let Ok(mut f) = FOUND.lock() { *f = Some((base, size)); }
                break (base, size);
            }
            Scan::Other { name, sig } => {
                let since = *other_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed().as_secs() >= 60 {
                    log(&format!("unsupported game build: {name} has other code ({}/{} sites of the Xbox build 1.0.2.1); \
                                  nothing patched, the radio stays as it is", sig.0, sig.1));

                    RUNNING.store(false, Ordering::SeqCst);
                    return 1;
                }
            }
            Scan::Nothing => other_since = None,
        }
        if !waited_logged && t0.elapsed().as_secs() >= 60 { log("waiting for the game image (none loaded yet)"); waited_logged = true; }
        if !nap(1) { RUNNING.store(false, Ordering::SeqCst); return 1; }
    };
    let ts = pe_timestamp(base);
    log(&format!("image header timestamp {ts:#x}{}", if ts == GAME_TIMESTAMP { "" } else { " (not 1.0.2.1's; edited by the runtime?)" }));
    if ts != GAME_TIMESTAMP || _size != 0xB06D000 || our_dir().join("minuo_radio.asi").exists() { log("build mismatch or installed MinuoRadio; stopping"); return 1; }
    BUILD_OK.store(true, Ordering::SeqCst);
    let Some(r) = wait_ready(base) else { log("start-up stopped (unload requested or radio object gone)"); RUNNING.store(false, Ordering::SeqCst); return 1; };

    let mut s = String::new();
    let _ = write!(s, "radio object {:#x}: stations {} wheel {} current {:#x} radio_on {}", r, game::station_count(r),
                   game::wheel_count(r), game::current_station(r), game::radio_on(r));
    log(&s);
    for i in 0..game::wheel_count(r) as usize {
        let st = game::station_at(r, i);
        let h = if st != 0 { game::station_hash(st) } else { 0 };
        log(&format!("  wheel[{i}] station {st:#x} hash {h:#010x}"));
    }
    if !probe::readable(base+inject::VT_WAVE_PLAYER,8) ||
        game::rq(base+inject::VT_WAVE_PLAYER)!=base+inject::FN_GENERATE {
        log("WavePlayer mismatch; no station registered"); return 1;
    }
    IMAGE.store(base, Ordering::SeqCst);
    // The callback and the WASAPI worker can outlive a loader reload.
    let mut pinned=std::ptr::null_mut();
    if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
        windows_sys::Win32::System::LibraryLoader::GET_MODULE_HANDLE_EX_FLAG_PIN,
        OUR_MODULE as *const u16,&mut pinned)==0 {log("cannot pin capture module");return 1;}
    if let Err(e)=capture::start(){ log(&format!("native source error: {e}"));return 1; }
    // step 2: the v1 recipe in-process
    let Some(clone) = retry("add_station", 30, 2, || setup::add_station(base,r)) else { RUNNING.store(false, Ordering::SeqCst); return 1; };
    // the music guard first: self-contained, survives unloads (see silence.rs); covers the old 0x219a62 call-site hook too

    // the station name, then the text lookup's hook that answers it (and the song names, step 4), then our wheel row
    // that hands its key out
    setup::write_name(clone + setup::NAME_OFF, "网易云音乐");
    let (_tbuf, _abuf, _sgen) = match songs::install(base, clone + setup::NAME_OFF) {
        Ok(x) => x,
        Err(e) => {
            log(&format!("songs: {e}; no song names on the wheel{}, the station plays without them",
                         if songs::name_in() { "" } else { " and no station name" }));
            (0, 0, 0)
        }
    };

    let row = retry("row", 30, 2, || setup::install_row(base, r)) == Some(true);
    
    // step 3: the wheel icon (embedded PNG, optionally overridden by icon_rgba.bin next to the DLL); 1/2/8 = not there yet.
    // Our slot and texture follow in the loop at the end (icon::keep), once the game's own icons are loaded.
    // (without our row the wheel never asks for our icon: nothing to install)
    if row {
        retry("icon", 24, 5, || match icon::vi_icon_install(std::ptr::null()) {
            0 => Ok(()),
            rc @ (1 | 2 | 8) => Err(format!("install returned {rc}")),
            rc => { log(&format!("icon install failed: {rc} (not retried)")); Ok(()) }
        });
    } else { log("icon: not installed (no wheel row of ours)"); }
    let step=std::fs::read_to_string(our_dir().join("ncm_wheel_step.txt")).ok()
        .and_then(|s|s.trim().parse::<u8>().ok()).filter(|x|(1..=100).contains(x)).unwrap_or(20);
    let mut client: Option<media::Media>=None;
    let mut retry_at=std::time::Instant::now();
    let mut windows=close::Hooks::start();
    let mut scan_at=std::time::Instant::now();
    let keys=pad::keys();let mut steady=0u8;
    let mut stats_at=std::time::Instant::now();
    let mut last_hits=0;
    let mut grace=0u8;


    let mut paused=false;
    let vh=GetModuleHandleW("ViceHook.dll".encode_utf16().chain(Some(0)).collect::<Vec<_>>().as_ptr());
    type GameState=unsafe extern "C" fn(*mut u32)->u32;
    let query:Option<GameState>=if vh.is_null(){None}else{
        windows_sys::Win32::System::LibraryLoader::GetProcAddress(vh,b"gameState\0".as_ptr())
            .map(|f|std::mem::transmute::<_,GameState>(f))
    };
    if query.is_none(){log("ViceHook gameState unavailable");} 
    while !QUIT.load(Ordering::SeqCst) {
        let now=std::time::Instant::now();
        if now>=scan_at { windows.refresh(); scan_at=now+std::time::Duration::from_secs(2); }
        if close::pending(){
            source::enable(false);
            if let Some(m)=client.as_mut(){m.pause_on_close();}
            close::done();
            log("exit: close request handled");
            // A cancelled close must not tear down the radio or immediately restart music.
            for _ in 0..100 {
                if QUIT.load(Ordering::SeqCst){break}
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            continue;
        }
        if client.is_none() && now>=retry_at {
            client=media::Media::new().ok();
            retry_at=now+std::time::Duration::from_secs(3);
        }
        if let Some(query)=query{
            let mut known=0;
            let bits=query(&mut known);
            let now_paused=control::pause_flag(bits,known,paused);
            if now_paused!=paused{
                paused=now_paused;
                log(&format!("map/menu pause={paused} flags={bits:#x} known={known:#x}"));
            }
        }
        if !paused {
        let selected=game::radio_object(base)==r && game::radio_on(r) &&
            game::player_station(base,r)==clone;
        let hits=inject::HITS.load(Ordering::Relaxed);
        let rendering=hits!=last_hits;
        last_hits=hits;
        // Never auto-start the client on an unrelated car radio or a short preload.
        let speaker=game::radio_object(base)==r && !game::radio_on(r) &&
            game::rq(r+game::O_PLAYER_VEH)==0 &&
            pad::FOOT_OPEN.load(Ordering::Acquire) as u32==setup::RC_HASH;
        grace=if !speaker{0}else if rendering{6}else{grace.saturating_sub(1)};
        steady=if selected || grace>0 {steady.saturating_add(1)}else{0};
        }
        let key=keys.try_iter().find(|(t,_)|t.elapsed().as_millis()<350).map(|(_,a)|a);
        let transport=key.filter(|&a| !source::action(a,step));
        {
            if let Some(m)=client.as_mut(){
                m.tick(steady>=3,paused,transport,icon::show_art);
                close::owned(m.owns_session());
            }else{source::enable(false)}
        }
        if now>=stats_at {
            stats_at=now+std::time::Duration::from_secs(10);
            log(&format!("native hits={} blocks={} lost={} late={} muted={} menu={} {}",inject::HITS.load(Ordering::Relaxed),
                inject::BLOCKS.load(Ordering::Relaxed),inject::SPINS_LOST.load(Ordering::Relaxed),
                inject::OUT_OF_ORDER.load(Ordering::Relaxed),inject::MUTED.load(Ordering::Relaxed),paused,source::status()));
        }
        if let Some(msg)=inject::take_overlap(){log(&msg);}
        icon::keep(base); // 10 times a second: a new cover goes up within 0.1 s of being read
        #[cfg(feature = "dev")] textlog::drain(false);
        #[cfg(feature = "dev")] setup::dev_tick();
        std::thread::park_timeout(std::time::Duration::from_millis(100));
    }
    #[cfg(feature = "dev")] textlog::drain(true);
    RUNNING.store(false, Ordering::SeqCst);
    0
} }

#[no_mangle]
pub unsafe extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, reserved: *mut core::ffi::c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        OUR_MODULE = hinst as HMODULE;
        if host_is_rundll32() { return TRUE; } // ACTIVE stays false: detach touches nothing
        pad::register(hinst);
        if !RUNNING.swap(true, Ordering::SeqCst) {
            let _ = CreateThread(std::ptr::null(), 0, Some(main_thread), std::ptr::null(), 0, std::ptr::null_mut());
        }
    } else if reason == DLL_PROCESS_DETACH {
        if reserved.is_null(){pad::unregister(hinst);}
        // an idle second copy owns nothing: leave the active copy's patches alone
        if !ACTIVE.load(Ordering::SeqCst) { return TRUE; }
        // FreeLibrary (reserved null): our row out first, so the wheel stops asking for our name and icon before their
        // hooks go. At process exit (non-null) every other thread is already gone, maybe holding a lock the row and icon
        // removals take, and nothing they undo outlives the process (our code and data stay mapped till the end)
        let unload = reserved.is_null();
        if unload { setup::teardown_row(); }
        if !INSTANCE.is_null() { CloseHandle(INSTANCE); INSTANCE = std::ptr::null_mut(); }

        #[cfg(feature = "dev")] { watch::vi_watch_clear(std::ptr::null()); natlog::vi_natlog_off(std::ptr::null()); }
        songs::teardown();


        if unload { inject::teardown(); }
        silence::teardown();
        #[cfg(feature = "dev")] textlog::vi_textlog_off(std::ptr::null());
        if unload { icon::vi_icon_remove(std::ptr::null()); }
        // the clone page stays (never freed, so nothing dangles); the clone stays on the wheel with no row: no name, no icon
    }
    TRUE
}

// keep GetModuleHandleW referenced for later steps (hook installation) without a warning
#[allow(dead_code)]
fn _unused() { let _ = unsafe { GetModuleHandleW(std::ptr::null()) }; }

/// Signature check on image files (mapped read-only as image resources, nothing runs):
/// VI_IMAGES="<file>;<file>" cargo test --lib live_signature -- --ignored --nocapture
#[cfg(test)]
mod live_signature {
    #[test]
    #[ignore]
    fn image_files() {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LOAD_LIBRARY_AS_DATAFILE};
        for p in std::env::var("VI_IMAGES").unwrap_or_default().split(';').filter(|p| !p.is_empty()) {
            let w: Vec<u16> = p.encode_utf16().chain(Some(0)).collect();
            let h = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_AS_IMAGE_RESOURCE | LOAD_LIBRARY_AS_DATAFILE) };
            if h.is_null() { println!("{p}: not mapped"); continue; }
            let base = h as usize & !3;
            let size = unsafe { let e = core::ptr::read_unaligned((base + 0x3c) as *const u32) as usize; core::ptr::read_unaligned((base + e + 0x50) as *const u32) as usize };
            let sig = unsafe { super::signature(base, size) };
            println!("{p}: size {size:#x} timestamp {:#x} signature {}/{} game={}", unsafe { super::pe_timestamp(base) }, sig.0, sig.1, super::is_game(sig));
            unsafe { FreeLibrary(h) };
        }
    }
}

#[cfg(test)]
mod log_path_tests {
    use super::hide_user;
    use std::path::Path;
    #[test]
    fn the_user_name_stays_out_of_the_log() {
        let home = Some(Path::new(r"C:\Users\Bob"));
        let cases = [
            (r"C:\Users\Bob\AppData\Local\AmericasLauncher\plugins", home, r"%USERPROFILE%\AppData\Local\AmericasLauncher\plugins"),
            (r"c:\users\BOB\mods", home, r"%USERPROFILE%\mods"),
            (r"C:\Users\Bob", home, "%USERPROFILE%"),
            (r"\\?\C:\Users\Bob\Games\mods", home, r"%USERPROFILE%\Games\mods"),
            (r"\\?\D:\Profiles\Bob\Games\mods", Some(Path::new(r"D:\Profiles\Bob\")), r"%USERPROFILE%\Games\mods"),
            (r"\\?\UNC\server\share\Bob\mods", Some(Path::new(r"\\server\share\Bob")), r"%USERPROFILE%\mods"),
            (r"C:\Users\Bobby\mods", home, r"C:\Users\<user>\mods"),
            (r"\\?\C:\Users\Alice\mods", home, r"\\?\C:\Users\<user>\mods"),
            (r"C:\Users\Alice\Games\mods", None, r"C:\Users\<user>\Games\mods"),
            (r"D:\Games\bob\mods", home, r"D:\Games\<user>\mods"),
            (r"\\server\Bob\Games\mods", home, r"\\server\<user>\Games\mods"),
            (r"\\?\UNC\nas\Bob\mods", home, r"\\nas\<user>\mods"),
            (r"\\server\share\mods", home, r"\\server\share\mods"),
            (r"Z:\home\deck\.wine\drive_c\users\deck\Games\mods", Some(Path::new(r"C:\users\deck")),
             r"Z:\home\<user>\.wine\drive_c\users\<user>\Games\mods"),
            (r"D:\Portfolio\vodka-release\v0.5.5\mods", home, r"D:\Portfolio\vodka-release\v0.5.5\mods"),
            (r"D:\Games\Users\mods", home, r"D:\Games\Users\mods"),
            (r"C:\Users\Bob\mods", Some(Path::new(r"C:\")), r"C:\Users\<user>\mods"),
            (r"C:\Users\Bob\mods", Some(Path::new("")), r"C:\Users\<user>\mods"),
        ];
        for (p, h, want) in cases { assert_eq!(hide_user(Path::new(p), h, None), want, "{p}"); }
        // the account name, when the profile folder is named otherwise
        let pc = Some(Path::new(r"C:\Users\Bob.PC"));
        assert_eq!(hide_user(Path::new(r"D:\Music\Bob\broken.flac"), pc, Some("Bob")), r"D:\Music\<user>\broken.flac");
        assert_eq!(hide_user(Path::new(r"C:\Users\Bob.PC\mods"), pc, Some("Bob")), r"%USERPROFILE%\mods");
        assert_eq!(hide_user(Path::new(r"\\bob\share\mods"), None, Some("Bob")), r"\\<user>\share\mods");
        assert_eq!(hide_user(Path::new(r"D:\Games\mods"), None, Some("")), r"D:\Games\mods");
    }
}


mod control;
mod pad;
mod media;
mod close;
















