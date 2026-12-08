use anyhow::Result;
use std::{
    fmt,
    sync::{Condvar, Mutex, MutexGuard},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FreezeState {
    #[default]
    Running,
    Pausing,
    Paused,
    Cancelling,
    Finalizing,
}

#[derive(Default)]
pub struct FreezeControl {
    state: Mutex<FreezeState>,
    changed: Condvar,
}

#[derive(Debug)]
pub struct FreezeCancelled;

impl fmt::Display for FreezeCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Đã hủy nén. Thư mục gốc vẫn ở vị trí cũ.")
    }
}

impl std::error::Error for FreezeCancelled {}

impl FreezeControl {
    pub fn state(&self) -> FreezeState {
        *self.state.lock().unwrap()
    }

    pub fn toggle_pause(&self) {
        let mut state = self.state.lock().unwrap();
        match *state {
            FreezeState::Running => *state = FreezeState::Pausing,
            FreezeState::Pausing | FreezeState::Paused => {
                *state = FreezeState::Running;
                self.changed.notify_one();
            }
            FreezeState::Cancelling | FreezeState::Finalizing => {}
        }
    }

    pub fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        if *state != FreezeState::Finalizing {
            *state = FreezeState::Cancelling;
            self.changed.notify_one();
        }
    }

    pub fn checkpoint(&self) -> Result<()> {
        self.checkpoint_with(|| Ok(()))
    }

    pub fn checkpoint_with(&self, drain: impl FnOnce() -> Result<()>) -> Result<()> {
        self.ready(drain).map(drop)
    }

    pub fn begin_finalizing(&self) -> Result<()> {
        // Hold the same lock as cancel() across the transition to publishing the archive.
        *self.ready(|| Ok(()))? = FreezeState::Finalizing;
        Ok(())
    }

    fn ready(&self, drain: impl FnOnce() -> Result<()>) -> Result<MutexGuard<'_, FreezeState>> {
        let mut state = self.state.lock().unwrap();
        if *state == FreezeState::Pausing {
            drop(state);
            drain()?;
            state = self.state.lock().unwrap();
            loop {
                if *state == FreezeState::Pausing {
                    *state = FreezeState::Paused;
                }
                if *state != FreezeState::Paused {
                    break;
                }
                state = self.changed.wait(state).unwrap();
            }
        }
        if *state == FreezeState::Cancelling {
            return Err(FreezeCancelled.into());
        }
        Ok(state)
    }
}
