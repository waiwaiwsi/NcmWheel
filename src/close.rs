use crate::log;
use std::sync::atomic::{AtomicBool,  AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, WPARAM};
use std::sync::OnceLock;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumWindows, GetAncestor, GetClassNameW, GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, SetWindowsHookExW, UnhookWindowsHookEx, CWPSTRUCT, GA_ROOTOWNER, GWL_EXSTYLE, HHOOK, MSG, SC_CLOSE,
    WH_CALLWNDPROC, WH_GETMESSAGE, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_SYSCOMMAND, WS_EX_TOOLWINDOW,
};
const MAX_WINDOWS: usize = 8;
static WINDOWS: [AtomicUsize; MAX_WINDOWS] = [const { AtomicUsize::new(0) }; MAX_WINDOWS];
static IN_HOOK: AtomicUsize = AtomicUsize::new(0);
struct InHook;
impl InHook { fn enter() -> InHook { IN_HOOK.fetch_add(1, Ordering::SeqCst); InHook } }
impl Drop for InHook { fn drop(&mut self) { IN_HOOK.fetch_sub(1, Ordering::SeqCst); } }
fn ends_window(message: u32, wparam: usize) -> bool {
    match message {
        WM_CLOSE | WM_DESTROY => true,
        WM_SYSCOMMAND => wparam & 0xfff0 == SC_CLOSE as usize,
        WM_ENDSESSION => wparam != 0,
        _ => false,
    }
}

fn watched(hwnd: usize) -> bool { hwnd != 0 && WINDOWS.iter().any(|w| w.load(Ordering::Relaxed) == hwnd) }

/// On the window's own thread, inside a hook.
fn seen(hwnd: HWND, message: u32, wparam: WPARAM) {
    if !ends_window(message, wparam) || !watched(hwnd as usize) { return; }
    hold();
}
/// WH_CALLWNDPROC: a message sent to a window of the thread, before its window procedure gets it.
unsafe extern "system" fn on_sent(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _in = InHook::enter();
    if code == 0 /* HC_ACTION */ && lparam != 0 {
        let m = &*(lparam as *const CWPSTRUCT);
        seen(m.hwnd, m.message, m.wParam);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

/// WH_GETMESSAGE: a posted message the thread just took from its queue.
unsafe extern "system" fn on_posted(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let _in = InHook::enter();
    if code == 0 /* HC_ACTION */ && lparam != 0 {
        let m = &*(lparam as *const MSG);
        seen(m.hwnd, m.message, m.wParam);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}
/// EnumWindows: the game windows of this process, as the runtime tells its own before the first frame (larp-gpu's
/// closes_game_window): visible, top-level, owned by no other window; and not a console or a tool window (the runtime's
/// black backdrop behind a borderless game window).
unsafe extern "system" fn each_window(hwnd: HWND, found: LPARAM) -> BOOL {
    let found = &mut *(found as *mut Vec<(usize, u32)>);
    let mut pid = 0u32;
    let tid = GetWindowThreadProcessId(hwnd, &mut pid);
    if tid == 0 || pid != std::process::id() || IsWindowVisible(hwnd) == 0 || GetAncestor(hwnd, GA_ROOTOWNER) != hwnd { return 1; }
    if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0 { return 1; }
    let mut class = [0u16; 64];
    let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
    if String::from_utf16_lossy(&class[..n.min(class.len())]) == "ConsoleWindowClass" { return 1; }
    if found.len() < MAX_WINDOWS { found.push((hwnd as usize, tid)); }
    1
}

/// Our thread's hooks: (window thread, its two hooks), and the threads that could not be hooked (not tried again).
pub struct Hooks(Vec<(u32, HHOOK, HHOOK)>, Vec<u32>);

impl Hooks {
    /// Look for the game windows again: new ones are watched and their threads hooked. True = a watched window is gone
    /// without a message of its end having been seen (it counts as a close).
    unsafe fn scan(&mut self) -> bool {
        let mut gone = false;
        for w in &WINDOWS {
            let h = w.load(Ordering::Relaxed);
            if h != 0 && IsWindow(h as HWND) == 0 { w.store(0, Ordering::Relaxed); gone = true; }
        }
        let mut found: Vec<(usize, u32)> = Vec::new();
        EnumWindows(Some(each_window), &mut found as *mut Vec<(usize, u32)> as LPARAM);
        for (hwnd, tid) in found {
            if watched(hwnd) || self.1.contains(&tid) { continue; }
            let Some(free) = WINDOWS.iter().find(|w| w.load(Ordering::Relaxed) == 0) else { break };
            if !self.0.iter().any(|h| h.0 == tid) {
                // this process's own thread, a procedure in this module: no module handle, nothing goes into other processes
                let sent = SetWindowsHookExW(WH_CALLWNDPROC, Some(on_sent), std::ptr::null_mut(), tid);
                let posted = SetWindowsHookExW(WH_GETMESSAGE, Some(on_posted), std::ptr::null_mut(), tid);
                if sent.is_null() || posted.is_null() {
                    log(&format!("close: the game window's thread {tid} could not be watched (error {}); closing the game will leave exit pause unavailable",
                        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)));
                    if !sent.is_null() { UnhookWindowsHookEx(sent); }
                    if !posted.is_null() { UnhookWindowsHookEx(posted); }
                    self.1.push(tid);
                    continue;
                }
                self.0.push((tid, sent, posted));
                log(&format!("close: watching the game window {hwnd:#x} (thread {tid}): pause on exit"));
            }
            free.store(hwnd, Ordering::Relaxed);
        }
        gone
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for w in &WINDOWS { w.store(0, Ordering::Relaxed); }
        for (_, sent, posted) in self.0.drain(..) { unsafe { UnhookWindowsHookEx(sent); UnhookWindowsHookEx(posted); } }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_in_every_form_the_runtime_takes() {
        assert!(ends_window(WM_CLOSE, 0));
        assert!(ends_window(WM_SYSCOMMAND, SC_CLOSE as usize));
        assert!(ends_window(WM_SYSCOMMAND, SC_CLOSE as usize | 2)); // the low four bits are the system's own
        assert!(ends_window(WM_DESTROY, 0));
        assert!(ends_window(WM_ENDSESSION, 1));
        assert!(!ends_window(WM_ENDSESSION, 0)); // the session does not end after all
        assert!(!ends_window(WM_SYSCOMMAND, 0xf020)); // minimize
        assert!(!ends_window(WM_SYSCOMMAND, 0xf100)); // the window menu (Alt)
        assert!(!ends_window(0x0011, 0)); // WM_QUERYENDSESSION: only a question
        assert!(!ends_window(0x0082, 0)); // WM_NCDESTROY follows WM_DESTROY
        assert!(!ends_window(0, 0));
    }

    #[test]
    fn only_watched_windows_count() {
        assert!(!watched(0));
        assert!(!watched(0x1234));
        WINDOWS[MAX_WINDOWS - 1].store(0x1234, Ordering::Relaxed);
        assert!(watched(0x1234));
        assert!(!watched(0x1238));
        WINDOWS[MAX_WINDOWS - 1].store(0, Ordering::Relaxed);
        assert!(!watched(0x1234));
    }
}
// The window callback never calls COM. Wake the existing media worker and
// bound the wait, even when a client does not respond.
static WORKER:OnceLock<std::thread::Thread>=OnceLock::new();
static OWNED:AtomicBool=AtomicBool::new(false);
static PENDING:AtomicBool=AtomicBool::new(false);
pub fn owned(value:bool){OWNED.store(value,Ordering::Release)}
fn hold(){
    if !OWNED.load(Ordering::Acquire) || PENDING.swap(true,Ordering::AcqRel){return}
    if let Some(worker)=WORKER.get(){
        worker.unpark();
        let start=Instant::now();
        while PENDING.load(Ordering::Acquire) && start.elapsed()<Duration::from_millis(350){
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
pub fn pending()->bool{PENDING.load(Ordering::Acquire)}
pub fn done(){owned(false);PENDING.store(false,Ordering::Release)}
impl Hooks{
    pub fn start()->Self{
        let _=WORKER.set(std::thread::current());
        let mut h=Hooks(Vec::new(),Vec::new());
        unsafe{h.scan();}
        h
    }
    pub fn refresh(&mut self){
        if unsafe{self.scan()} && OWNED.load(Ordering::Acquire){PENDING.store(true,Ordering::Release)}
    }
}
#[test]
fn no_close_action_for_unowned_session(){
    done();hold();assert!(!pending());
}
