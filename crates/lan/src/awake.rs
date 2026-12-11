//! Keeps Windows from putting this PC to sleep while other PCs may be playing on it.
use std::{sync::mpsc, thread};

/// Awake until this is dropped. The screen may still turn off.
pub(crate) struct Awake {
    _asleep: mpsc::Sender<()>,
}
impl Awake {
    pub(crate) fn keep() -> Self {
        let (asleep, dropped) = mpsc::channel::<()>();
        // Windows remembers the request for as long as the thread that made it lives.
        thread::spawn(move || {
            windows::stay_awake();
            let _ = dropped.recv();
        });
        Self { _asleep: asleep }
    }
}

#[allow(unsafe_code)]
mod windows {
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };

    pub(super) fn stay_awake() {
        // SAFETY: the call takes flags only.
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
    }
}
