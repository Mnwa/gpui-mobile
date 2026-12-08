//! iOS task dispatcher using Grand Central Dispatch (GCD).
//!
//! iOS shares the same GCD infrastructure as macOS, so this implementation
//! is nearly identical to the macOS dispatcher.

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

use gpui::{PlatformDispatcher, Priority, RunnableVariant};
use parking_lot::Mutex;
use std::{collections::VecDeque, thread};

use objc2::runtime::Bool;
use objc2::{class, msg_send};
use std::{ffi::c_void, ptr::NonNull, time::Duration};

// GCD types - these are the same on iOS and macOS
type dispatch_queue_t = *mut std::ffi::c_void;
type dispatch_time_t = u64;

const DISPATCH_TIME_NOW: dispatch_time_t = 0;
const DISPATCH_QUEUE_PRIORITY_HIGH: i64 = 2;
const DISPATCH_QUEUE_PRIORITY_DEFAULT: i64 = 0;
const DISPATCH_QUEUE_PRIORITY_LOW: i64 = -2;

// SAFETY: These are C functions from libdispatch
unsafe extern "C" {
    static _dispatch_main_q: std::ffi::c_void;
    fn dispatch_async_f(
        queue: dispatch_queue_t,
        context: *mut c_void,
        work: Option<unsafe extern "C" fn(*mut c_void)>,
    );
    fn dispatch_after_f(
        when: dispatch_time_t,
        queue: dispatch_queue_t,
        context: *mut c_void,
        work: Option<unsafe extern "C" fn(*mut c_void)>,
    );
    fn dispatch_get_global_queue(identifier: i64, flags: u64) -> dispatch_queue_t;
    fn dispatch_time(when: dispatch_time_t, delta: i64) -> dispatch_time_t;
}

pub(crate) fn dispatch_get_main_queue() -> dispatch_queue_t {
    std::ptr::addr_of!(_dispatch_main_q) as *const _ as dispatch_queue_t
}

fn priority_to_gcd(priority: Priority) -> i64 {
    match priority {
        Priority::High => DISPATCH_QUEUE_PRIORITY_HIGH,
        Priority::Low => DISPATCH_QUEUE_PRIORITY_LOW,
        _ => DISPATCH_QUEUE_PRIORITY_DEFAULT,
    }
}

pub(crate) struct IosDispatcher;

/// Main-thread runnables in the order they were dispatched. GCD's main queue only
/// wakes the main thread to run the next one, so [`flush_main_thread_tasks`] can
/// also run them synchronously.
static MAIN_THREAD_TASKS: Mutex<VecDeque<RunnableVariant>> = Mutex::new(VecDeque::new());

/// Run every main-thread runnable dispatched so far, and those they dispatch.
///
/// Since gpui 0.3.16 `cx.open_window` creates the window in a main-thread task, so
/// [`super::ffi::run_app`] calls this before returning: hosts read the window back
/// with `gpui_ios_get_window` right after. Call it on the main thread, outside any
/// GPUI update.
pub(crate) fn flush_main_thread_tasks() {
    loop {
        // Bind first: a guard in the `while let` scrutinee would be held while the
        // runnable runs, and deadlock when it dispatches another.
        let runnable = MAIN_THREAD_TASKS.lock().pop_front();
        let Some(runnable) = runnable else { break };
        runnable.run();
    }
}

unsafe extern "C" fn run_next_main_thread_task(_context: *mut c_void) {
    // Pop under the lock but run outside it: the runnable may dispatch more.
    let runnable = MAIN_THREAD_TASKS.lock().pop_front();
    if let Some(runnable) = runnable {
        runnable.run();
    }
}

impl PlatformDispatcher for IosDispatcher {
    fn is_main_thread(&self) -> bool {
        unsafe {
            let is_main: Bool = msg_send![class!(NSThread), isMainThread];
            is_main.as_bool()
        }
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        let context = runnable.into_raw().as_ptr() as *mut c_void;
        unsafe {
            dispatch_async_f(
                dispatch_get_global_queue(priority_to_gcd(priority), 0),
                context,
                Some(trampoline),
            );
        }
    }

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, _priority: Priority) {
        MAIN_THREAD_TASKS.lock().push_back(runnable);
        // One wake-up per runnable; a wake-up finding the queue already drained by
        // `flush_main_thread_tasks` does nothing.
        unsafe {
            dispatch_async_f(
                dispatch_get_main_queue(),
                std::ptr::null_mut(),
                Some(run_next_main_thread_task),
            );
        }
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        let context = runnable.into_raw().as_ptr() as *mut c_void;
        unsafe {
            let queue = dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_HIGH, 0);
            let when = dispatch_time(DISPATCH_TIME_NOW, duration.as_nanos() as i64);
            dispatch_after_f(when, queue, context, Some(trampoline));
        }
    }

    fn spawn_realtime(&self, f: Box<dyn FnOnce() + Send>) {
        // On iOS, we don't have direct realtime thread control like macOS.
        // Use a high-priority GCD queue as an approximation.
        thread::Builder::new()
            .name("gpui-ios-realtime".into())
            .spawn(move || {
                f();
            })
            .ok();
    }
}

unsafe extern "C" fn trampoline(runnable: *mut c_void) {
    let task = unsafe { RunnableVariant::from_raw(NonNull::new_unchecked(runnable as *mut ())) };
    task.run();
}
