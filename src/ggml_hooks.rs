//! Hooks into the statically linked ggml, installed with the linker's
//! `--wrap` option (see build.rs), for two things transcribe-cpp offers no
//! setting for:
//!
//! - Without a thread pool, ggml creates and joins its worker threads for
//!   every graph, i.e. for every decoded token. The hook supplies one pool
//!   that lives as long as the process; its threads sleep between runs.
//! - transcribe-cpp only checks its cancel token between decode steps, so an
//!   encoder run (most of the time spent) could not be stopped. The hook lets
//!   [`AbortFlag`] stop any graph at the next operation.
//!
//! The structs mirror ggml's headers, so Cargo.toml pins the exact version.

use std::os::raw::{c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};

const MAX_THREADS: usize = 512; // GGML_MAX_N_THREADS

#[repr(C)]
struct ThreadpoolParams {
    cpumask: [bool; MAX_THREADS],
    n_threads: c_int,
    prio: c_int,
    poll: u32,
    strict_cpu: bool,
    paused: bool,
}

#[repr(C)]
struct Cplan {
    work_size: usize,
    work_data: *mut u8,
    n_threads: c_int,
    threadpool: *mut c_void,
    abort_callback: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
    abort_callback_data: *mut c_void,
    use_ref: bool,
}

extern "C" {
    fn ggml_threadpool_params_default(n_threads: c_int) -> ThreadpoolParams;
    fn ggml_threadpool_new(params: *mut ThreadpoolParams) -> *mut c_void;
    fn ggml_threadpool_free(pool: *mut c_void);
    #[link_name = "__real_ggml_graph_compute"]
    fn real_graph_compute(graph: *mut c_void, plan: *mut Cplan) -> c_int;
}

struct Pool {
    threads: c_int,
    handle: *mut c_void,
}
// SAFETY: only used while the mutex around it is held.
unsafe impl Send for Pool {}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);

/// Stops the current and later graph computations of the thread that
/// installed it with [`AbortFlag::install`].
#[derive(Clone, Default)]
pub(crate) struct AbortFlag(Arc<AtomicBool>);

thread_local! {
    static ABORT: AtomicPtr<AtomicBool> = const { AtomicPtr::new(std::ptr::null_mut()) };
}

pub(crate) struct Installed<'a>(#[allow(dead_code)] &'a AbortFlag);

impl AbortFlag {
    pub(crate) fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Applies to graphs computed by this thread until the guard is dropped.
    pub(crate) fn install(&self) -> Installed<'_> {
        ABORT.with(|a| a.store(Arc::as_ptr(&self.0).cast_mut(), Ordering::Relaxed));
        Installed(self)
    }
}

impl Drop for Installed<'_> {
    fn drop(&mut self) {
        ABORT.with(|a| a.store(std::ptr::null_mut(), Ordering::Relaxed));
    }
}

unsafe extern "C" fn abort_requested(flag: *mut c_void) -> bool {
    (*(flag as *const AtomicBool)).load(Ordering::Relaxed)
}

#[no_mangle]
unsafe extern "C" fn __wrap_ggml_graph_compute(graph: *mut c_void, plan: *mut Cplan) -> c_int {
    let plan_ref = &mut *plan;
    let flag = ABORT.with(|a| a.load(Ordering::Relaxed));
    if !flag.is_null() && plan_ref.abort_callback.is_none() {
        plan_ref.abort_callback = Some(abort_requested);
        plan_ref.abort_callback_data = flag.cast();
    }
    if !plan_ref.threadpool.is_null() || plan_ref.n_threads < 2 {
        return real_graph_compute(graph, plan);
    }
    // One graph at a time per pool. If two models ever compute at once, the
    // second falls back to ggml's own per-graph threads.
    let Ok(mut pool) = POOL.try_lock() else {
        return real_graph_compute(graph, plan);
    };
    if pool.as_ref().is_none_or(|p| p.threads != plan_ref.n_threads) {
        if let Some(old) = pool.take() {
            ggml_threadpool_free(old.handle);
        }
        let mut params = ggml_threadpool_params_default(plan_ref.n_threads);
        let handle = ggml_threadpool_new(&mut params);
        if handle.is_null() {
            return real_graph_compute(graph, plan);
        }
        *pool = Some(Pool {
            threads: plan_ref.n_threads,
            handle,
        });
    }
    plan_ref.threadpool = pool.as_ref().map_or(std::ptr::null_mut(), |p| p.handle);
    let status = real_graph_compute(graph, plan);
    plan_ref.threadpool = std::ptr::null_mut();
    status
}
