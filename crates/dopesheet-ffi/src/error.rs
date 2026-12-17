use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};

use dopesheet_core::error::CoreError;

/// Fixed-width result code for the C ABI.
pub type DsStatus = i32;

pub const DS_STATUS_OK: DsStatus = 0;
pub const DS_STATUS_NULL_POINTER: DsStatus = 1;
pub const DS_STATUS_INVALID_ARGUMENT: DsStatus = 2;
pub const DS_STATUS_OUT_OF_RANGE: DsStatus = 3;
pub const DS_STATUS_INVALID_DATA: DsStatus = 4;
pub const DS_STATUS_CAPACITY_EXCEEDED: DsStatus = 5;
pub const DS_STATUS_STALE_DOCUMENT: DsStatus = 6;
pub const DS_STATUS_INTERNAL_PANIC: DsStatus = 99;

pub(crate) type Result<T> = std::result::Result<T, Error>;

pub(crate) struct Error {
    status: DsStatus,
    message: String,
}

impl Error {
    pub(crate) fn new(status: DsStatus, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn decode(error: CoreError) -> Self {
        match error {
            CoreError::CapacityExceeded { .. } => error.into(),
            _ => Self::new(DS_STATUS_INVALID_DATA, error.to_string()),
        }
    }
}

impl From<CoreError> for Error {
    fn from(error: CoreError) -> Self {
        let status = match error {
            CoreError::CapacityExceeded { .. } => DS_STATUS_CAPACITY_EXCEEDED,
            CoreError::DocumentMismatch { .. }
            | CoreError::InstanceMismatch { .. }
            | CoreError::HistoryHeadMismatch { .. } => DS_STATUS_STALE_DOCUMENT,
            CoreError::InvalidHandle(_)
            | CoreError::InvalidTickRange { .. }
            | CoreError::ArithmeticOverflow => DS_STATUS_OUT_OF_RANGE,
            CoreError::InvariantViolation(_) => DS_STATUS_INVALID_DATA,
            _ => DS_STATUS_INVALID_ARGUMENT,
        };
        Self::new(status, error.to_string())
    }
}

const PANIC_MESSAGE: &CStr = c"internal Rust panic";

thread_local! {
    static LAST_ERROR: RefCell<Cow<'static, CStr>> = const { RefCell::new(Cow::Borrowed(c"")) };
}

fn set_message(message: Cow<'static, CStr>) {
    let _ = LAST_ERROR.try_with(|slot| {
        if let Ok(mut slot) = slot.try_borrow_mut() {
            *slot = message;
        }
    });
}

fn contain<T>(on_error: impl FnOnce(DsStatus) -> T, work: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(value) => value,
        Err(payload) => {
            // Reclaim standard `&'static str` / `String` panic payloads (infallible Drop);
            // only forget unknown custom payloads whose Drop could unwind across `extern "C"`.
            let payload = match payload.downcast::<&'static str>() {
                Ok(text) => {
                    drop(text);
                    None
                }
                Err(payload) => match payload.downcast::<String>() {
                    Ok(text) => {
                        drop(text);
                        None
                    }
                    Err(other) => Some(other),
                },
            };
            if let Some(other) = payload {
                std::mem::forget(other);
            }
            set_message(Cow::Borrowed(PANIC_MESSAGE));
            on_error(DS_STATUS_INTERNAL_PANIC)
        }
    }
}

pub(crate) fn call<T>(on_error: impl Fn(DsStatus) -> T, work: impl FnOnce() -> Result<T>) -> T {
    contain(&on_error, || {
        set_message(Cow::Borrowed(c""));
        match work() {
            Ok(value) => value,
            Err(error) => {
                let message = CString::new(error.message)
                    .map_or(Cow::Borrowed(c"dopesheet error"), Cow::Owned);
                set_message(message);
                on_error(error.status)
            }
        }
    })
}

pub(crate) fn status(work: impl FnOnce() -> Result<()>) -> DsStatus {
    call(
        |status| status,
        || {
            work()?;
            Ok(DS_STATUS_OK)
        },
    )
}

pub(crate) fn last_error() -> *const c_char {
    contain(
        |_| PANIC_MESSAGE.as_ptr(),
        || {
            LAST_ERROR
                .try_with(|slot| {
                    slot.try_borrow()
                        .map_or(c"".as_ptr(), |message| message.as_ptr())
                })
                .unwrap_or(c"".as_ptr())
        },
    )
}
