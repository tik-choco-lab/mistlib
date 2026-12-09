//! A host-registered C callback slot that can be replaced or cleared safely.
//!
//! Hosts such as the Unity Editor free the managed delegate behind a callback
//! when they unload a scripting domain (leaving Play Mode, recompiling), while
//! this library stays loaded. Replacing or clearing a slot therefore waits for
//! every invocation that started with an earlier callback to return, so the
//! host may free the previous callback as soon as the register call returns.

use std::sync::{Condvar, Mutex};
use std::thread::{self, ThreadId};

struct State<F> {
    callback: Option<F>,
    generation: u64,
    /// One entry per invocation in progress: the generation it started in
    /// and the thread running it.
    in_flight: Vec<(u64, ThreadId)>,
}

pub(crate) struct HostCallback<F: Copy> {
    state: Mutex<State<F>>,
    idle: Condvar,
}

impl<F: Copy> Default for HostCallback<F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: Copy> HostCallback<F> {
    pub(crate) const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                callback: None,
                generation: 0,
                in_flight: Vec::new(),
            }),
            idle: Condvar::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_set(&self) -> bool {
        self.lock().callback.is_some()
    }

    /// Replaces the callback (`None` clears it). On return, no invocation of
    /// an earlier callback is running or will start, except invocations on
    /// the calling thread itself (a callback that re-registers from inside
    /// its own invocation), which cannot be waited for without deadlocking.
    pub(crate) fn set(&self, callback: Option<F>) {
        let current = thread::current().id();
        let mut state = self.lock();
        state.callback = callback;
        let replaced = state.generation;
        state.generation += 1;
        while state
            .in_flight
            .iter()
            .any(|&(generation, thread)| generation <= replaced && thread != current)
        {
            state = self.idle.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Runs `invoke` with the registered callback, if any, without holding
    /// the slot lock. A nested invocation on a thread that is already inside
    /// this slot's callback is dropped, so a host that reports back through
    /// the same channel cannot recurse or deadlock. Returns whether `invoke`
    /// ran.
    pub(crate) fn call(&self, invoke: impl FnOnce(F)) -> bool {
        let current = thread::current().id();
        let (callback, generation) = {
            let mut state = self.lock();
            let Some(callback) = state.callback else {
                return false;
            };
            if state.in_flight.iter().any(|&(_, thread)| thread == current) {
                return false;
            }
            let generation = state.generation;
            state.in_flight.push((generation, current));
            (callback, generation)
        };

        struct Finish<'a, F: Copy> {
            slot: &'a HostCallback<F>,
            entry: (u64, ThreadId),
        }
        impl<F: Copy> Drop for Finish<'_, F> {
            fn drop(&mut self) {
                let mut state = self.slot.lock();
                if let Some(index) = state.in_flight.iter().position(|e| *e == self.entry) {
                    state.in_flight.swap_remove(index);
                }
                drop(state);
                self.slot.idle.notify_all();
            }
        }
        let _finish = Finish {
            slot: self,
            entry: (generation, current),
        };
        invoke(callback);
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<F>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    type Cb = fn(usize);

    #[test]
    fn cleared_slot_never_invokes_the_previous_callback() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn count(_: usize) {
            CALLS.fetch_add(1, Ordering::SeqCst);
        }
        let slot = HostCallback::<Cb>::new();
        assert!(!slot.call(|cb| cb(0)));
        slot.set(Some(count));
        assert!(slot.is_set());
        assert!(slot.call(|cb| cb(0)));
        slot.set(None);
        assert!(!slot.is_set());
        assert!(!slot.call(|cb| cb(0)));
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn clearing_waits_for_an_in_flight_invocation() {
        let slot = Arc::new(HostCallback::<Cb>::new());
        slot.set(Some(|_| {}));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let caller = {
            let slot = slot.clone();
            let finished = finished.clone();
            thread::spawn(move || {
                slot.call(|_| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    finished.store(true, Ordering::SeqCst);
                });
            })
        };
        entered_rx.recv().unwrap();
        let clearer = {
            let slot = slot.clone();
            let finished = finished.clone();
            thread::spawn(move || {
                slot.set(None);
                // The in-flight invocation must be over before set returns.
                finished.load(Ordering::SeqCst)
            })
        };
        thread::sleep(Duration::from_millis(100));
        assert!(!clearer.is_finished(), "clear returned during a callback");
        release_tx.send(()).unwrap();
        assert!(clearer.join().unwrap());
        caller.join().unwrap();
    }

    #[test]
    fn re_registering_from_inside_the_callback_does_not_deadlock() {
        static SLOT: HostCallback<Cb> = HostCallback::new();
        fn replace_self(_: usize) {
            SLOT.set(Some(|_| {}));
            // A nested invocation on the same thread is dropped, not recursed.
            assert!(!SLOT.call(|cb| cb(1)));
        }
        SLOT.set(Some(replace_self));
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            SLOT.call(|cb| cb(0));
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("re-registering from a callback deadlocked");
        assert!(SLOT.call(|cb| cb(0)));
    }
}
