//! Bridge Media Foundation's asynchronous, single-stream transforms to
//! the synchronous encoder and decoder calls. No callbacks outlive the owner.

use super::{VtError, mf_error};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaEvent, IMFMediaEventGenerator, IMFShutdown, IMFTransform, MEError,
    METransformHaveOutput, METransformNeedInput, MF_E_ATTRIBUTENOTFOUND, MF_E_NO_EVENTS_AVAILABLE,
    MF_EVENT_FLAG_NO_WAIT, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::core::{Interface, Result as WinResult};

// Bound a failed driver's event wait. The shorter video deadlines are
// measured from real submission through presentation by the caller.
const LIMIT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Input,
    Output,
}

#[derive(Default)]
struct Pending {
    available: [u32; 2],
    failed: bool,
}

impl Pending {
    fn wait(
        &mut self,
        direction: Direction,
        limit: Duration,
        mut next: impl FnMut() -> WinResult<IMFMediaEvent>,
    ) -> Result<(), VtError> {
        if self.failed {
            return Err(VtError::Codec("asynchronous transform stopped".into()));
        }
        // After an error the owner must open a new transform. Events that
        // arrive late must never authorize an operation on a newer frame.
        self.failed = true;
        let start = Instant::now();
        let index = direction as usize;
        while self.available[index] == 0 {
            if start.elapsed() >= limit {
                return Err(VtError::Codec("Media Foundation event timeout".into()));
            }
            match next() {
                Ok(event) => self.accept(&event)?,
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_micros(100));
                }
                Err(error) => return Err(mf_error("GetEvent", &error)),
            }
        }
        self.available[index] -= 1;
        self.failed = false;
        Ok(())
    }

    #[allow(unsafe_code)]
    fn accept(&mut self, event: &IMFMediaEvent) -> Result<(), VtError> {
        // SAFETY: the caller retains the dequeued media event across both reads.
        let kind = unsafe {
            event
                .GetStatus()
                .and_then(windows::core::HRESULT::ok)
                .map_err(|e| mf_error("asynchronous event status", &e))?;
            event.GetType().map_err(|e| mf_error("event type", &e))?
        };
        let direction = if kind == METransformNeedInput.0 as u32 {
            Direction::Input
        } else if kind == METransformHaveOutput.0 as u32 {
            Direction::Output
        } else if kind == MEError.0 as u32 {
            return Err(VtError::Codec("asynchronous transform error".into()));
        } else {
            return Ok(());
        };
        // The driver may request the next input before producing the
        // current output. Preserve each permission for exactly one call.
        let slot = &mut self.available[direction as usize];
        *slot = slot
            .checked_add(1)
            .ok_or(VtError::Unsupported("too many pending media events"))?;
        Ok(())
    }
}

struct Shutdown(IMFShutdown);

impl Drop for Shutdown {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: this guard owns the shutdown interface. No work is
        // submitted after it drops, including when configuration failed.
        unsafe {
            let _ = self.0.Shutdown();
        }
    }
}

struct Stream {
    _shutdown: Shutdown,
    generator: IMFMediaEventGenerator,
    pending: Pending,
}

pub(super) struct Events(Option<Stream>);

impl Events {
    #[allow(unsafe_code)]
    pub(super) fn open(transform: &IMFTransform) -> WinResult<Self> {
        // SAFETY: the transform is active. The attribute store and every
        // queried interface are held by COM references until dropped.
        unsafe {
            let attrs = match transform.GetAttributes() {
                Ok(attrs) => attrs,
                Err(e) if e.code() == E_NOTIMPL => return Ok(Self(None)),
                Err(e) => return Err(e),
            };
            match attrs.GetUINT32(&MF_TRANSFORM_ASYNC) {
                Ok(0) => return Ok(Self(None)),
                Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => return Ok(Self(None)),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
            let shutdown = Shutdown(transform.cast()?);
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let generator = transform.cast()?;
            Ok(Self(Some(Stream {
                _shutdown: shutdown,
                generator,
                pending: Pending::default(),
            })))
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn wait(&mut self, direction: Direction) -> Result<(), VtError> {
        if let Some(stream) = &mut self.0 {
            // SAFETY: the generator stays alive and this owner is its sole
            // consumer. The nonblocking flag keeps the deadline enforceable.
            stream.pending.wait(direction, LIMIT, || unsafe {
                stream.generator.GetEvent(MF_EVENT_FLAG_NO_WAIT)
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{E_FAIL, S_OK};
    use windows::Win32::Media::MediaFoundation::{METransformMarker, MFCreateEventQueue};
    use windows::core::{GUID, IUnknown};

    #[test]
    #[allow(unsafe_code)]
    fn media_events_grant_one_operation_each_and_preserve_early_input() {
        super::super::MfRuntime::acquire().unwrap();
        // SAFETY: Media Foundation owns the synthetic queue. Every call
        // uses a live interface and the optional event payload is absent.
        unsafe {
            let queue = MFCreateEventQueue().unwrap();
            let mut pending = Pending::default();
            for event in [
                METransformNeedInput,
                METransformNeedInput,
                METransformMarker,
                METransformHaveOutput,
            ] {
                queue
                    .QueueEventParamUnk(event.0 as u32, &GUID::zeroed(), S_OK, None::<&IUnknown>)
                    .unwrap();
            }
            let next = || queue.GetEvent(MF_EVENT_FLAG_NO_WAIT.0);
            pending.wait(Direction::Input, LIMIT, next).unwrap();
            pending.wait(Direction::Output, LIMIT, next).unwrap();
            pending
                .wait(Direction::Input, LIMIT, || {
                    panic!("input was already requested")
                })
                .unwrap();
            assert!(
                pending
                    .wait(Direction::Output, Duration::ZERO, next)
                    .is_err()
            );
            // A late completion cannot be assigned to a different frame.
            assert!(
                pending
                    .wait(Direction::Input, LIMIT, || panic!("failed stream reused"))
                    .is_err()
            );
            for (kind, status) in [(MEError, S_OK), (METransformHaveOutput, E_FAIL)] {
                queue
                    .QueueEventParamUnk(kind.0 as u32, &GUID::zeroed(), status, None::<&IUnknown>)
                    .unwrap();
                let mut stream = Pending::default();
                assert!(stream.wait(Direction::Output, LIMIT, next).is_err());
            }
            queue.Shutdown().unwrap();
        }
    }
}
