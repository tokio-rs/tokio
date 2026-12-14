//! Name resolution in an event loop's tick on `wasm32-unknown-emscripten`
//! without threads.
//!
//! `getaddrinfo` waits for a host lookup (`node:dns` under
//! `-sNODERAWSOCKETS`) on its caller's stack, which only JSPI can suspend,
//! and only in a promising activation. A tick from a host callback has none:
//! there the lookup fails with `EAI_AGAIN`, or under JSPI traps.
//! `emscripten_dns_lookup_promise` is the same lookup as a promise, which no
//! stack waits for: the host loop runs its handler, which wakes the task.
//!
//! Only a tick takes this path, so that only a build with event loops links
//! the function, which needs Emscripten 7.0.6.

use crate::loom::sync::{Arc, Mutex};
use crate::runtime::jspi;

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::ptr;
use std::task::{Context, Poll, Waker};
use std::vec;

/// `em_promise_t`.
type Promise = *mut c_void;

/// `em_promise_callback_t`.
type PromiseCallback =
    extern "C" fn(result: *mut *mut c_void, data: *mut c_void, value: *mut c_void) -> c_int;

const EM_PROMISE_FULFILL: c_int = 0;

/// `EAI_FAIL`.
const EAI_FAIL: c_int = -4;

extern "C" {
    /// `getaddrinfo` as a promise, fulfilled with the head of an `addrinfo`
    /// list to free with `freeaddrinfo`, or with a negative `EAI_*` code.
    fn emscripten_dns_lookup_promise(
        name: *const c_char,
        service: *const c_char,
        hints: *const libc::addrinfo,
    ) -> Promise;

    /// The handlers hold the Emscripten runtime alive until one has run.
    fn emscripten_promise_then(
        promise: Promise,
        on_fulfilled: PromiseCallback,
        on_rejected: PromiseCallback,
        data: *mut c_void,
    ) -> Promise;

    fn emscripten_promise_destroy(promise: Promise);
}

#[derive(Debug)]
struct Shared {
    port: u16,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    done: Option<io::Result<Vec<SocketAddr>>>,
    waker: Option<Waker>,
}

/// A lookup in flight on the host. Dropping it leaves the lookup to complete
/// unobserved.
#[derive(Debug)]
pub(crate) struct Lookup {
    shared: Arc<Shared>,
}

impl Lookup {
    /// Starts a lookup of `host`, whose addresses carry `port`.
    ///
    /// Returns `None` outside an event loop's tick, where the caller keeps
    /// the synchronous `getaddrinfo`, and for a name `CString` rejects,
    /// which is `std`'s error.
    pub(crate) fn start(host: &str, port: u16) -> Option<Lookup> {
        if !jspi::in_host_turn() {
            return None;
        }
        let name = CString::new(host).ok()?;
        let shared = Arc::new(Shared {
            port,
            state: Mutex::new(State::default()),
        });
        // The handlers' reference, taken back by the one that runs.
        let data = Arc::into_raw(shared.clone()) as *mut c_void;
        // SAFETY: `name` is read before the call returns, and a null service
        // and hints ask for the defaults. A handle is not the promise: both
        // can go once the handlers are chained.
        unsafe {
            let promise = emscripten_dns_lookup_promise(name.as_ptr(), ptr::null(), ptr::null());
            let chained = emscripten_promise_then(promise, fulfilled, rejected, data);
            emscripten_promise_destroy(chained);
            emscripten_promise_destroy(promise);
        }
        Some(Lookup { shared })
    }
}

impl Future for Lookup {
    type Output = io::Result<vec::IntoIter<SocketAddr>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.shared.state.lock();
        match state.done.take() {
            Some(done) => Poll::Ready(done.map(Vec::into_iter)),
            None => {
                match &mut state.waker {
                    Some(waker) => waker.clone_from(cx.waker()),
                    None => state.waker = Some(cx.waker().clone()),
                }
                Poll::Pending
            }
        }
    }
}

impl Shared {
    fn complete(&self, done: io::Result<Vec<SocketAddr>>) {
        let waker = {
            let mut state = self.state.lock();
            state.done = Some(done);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

extern "C" fn fulfilled(_: *mut *mut c_void, data: *mut c_void, value: *mut c_void) -> c_int {
    // SAFETY: the reference `Lookup::start` left for the handlers.
    let shared = unsafe { Arc::from_raw(data as *const Shared) };
    let done = if (value as isize) < 0 {
        Err(error(value as isize as c_int))
    } else {
        let list = value as *mut libc::addrinfo;
        // SAFETY: null, or a list the lookup allocated for us to free.
        unsafe {
            let addrs = addrs(list, shared.port);
            if !list.is_null() {
                libc::freeaddrinfo(list);
            }
            Ok(addrs)
        }
    };
    shared.complete(done);
    EM_PROMISE_FULFILL
}

/// The lookup itself threw, which rejects with no reason.
extern "C" fn rejected(_: *mut *mut c_void, data: *mut c_void, _: *mut c_void) -> c_int {
    // SAFETY: the reference `Lookup::start` left for the handlers.
    let shared = unsafe { Arc::from_raw(data as *const Shared) };
    shared.complete(Err(error(EAI_FAIL)));
    EM_PROMISE_FULFILL
}

/// The error `std` reports for a failed `getaddrinfo`.
fn error(code: c_int) -> io::Error {
    // SAFETY: `gai_strerror` returns a static string for any code.
    let detail = unsafe { CStr::from_ptr(libc::gai_strerror(code)) }.to_string_lossy();
    io::Error::other(format!("failed to lookup address information: {detail}"))
}

/// The addresses of an `addrinfo` list, each with `port`.
///
/// # Safety
///
/// `ai` is null or the head of a list `getaddrinfo` would produce.
unsafe fn addrs(mut ai: *const libc::addrinfo, port: u16) -> Vec<SocketAddr> {
    let mut addrs = Vec::new();
    while !ai.is_null() {
        // SAFETY: a node of the list, whose `ai_addr` is of its `ai_family`.
        unsafe {
            let info = &*ai;
            match info.ai_family {
                libc::AF_INET => {
                    let addr = &*(info.ai_addr as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes());
                    addrs.push(SocketAddr::new(ip.into(), port));
                }
                libc::AF_INET6 => {
                    let addr = &*(info.ai_addr as *const libc::sockaddr_in6);
                    let ip = Ipv6Addr::from(addr.sin6_addr.s6_addr);
                    addrs.push(SocketAddr::new(ip.into(), port));
                }
                _ => {}
            }
            ai = info.ai_next;
        }
    }
    addrs
}
