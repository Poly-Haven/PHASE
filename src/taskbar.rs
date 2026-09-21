//! The progress bar Windows draws inside PHASE's taskbar button.
//!
//! A card ingest runs for the better part of an hour, so it is the kind of job people
//! start and then go and do something else. The shell can show how far along it is without
//! the window being visible at all, which is the only place that information is useful
//! while PHASE is minimised.
//!
//! Flashing the button to say a job has finished is *not* here: egui already exposes that
//! as `ViewportCommand::RequestUserAttention`, which winit turns into `FlashWindowEx`.
//! Only the progress bar needs COM, because nothing in the egui/winit stack wraps
//! `ITaskbarList3`.
//!
//! Hand-rolled FFI rather than the `windows` crate, matching `removable_media`: this is
//! three calls into one interface, and the vtable layout below is fixed by COM forever.

#![allow(dead_code)]

use std::ffi::c_void;

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

/// `CLSID_TaskbarList` — {56FDF344-FD6D-11D0-958A-006097C9A090}
const CLSID_TASKBAR_LIST: Guid = Guid {
    data1: 0x56FD_F344,
    data2: 0xFD6D,
    data3: 0x11D0,
    data4: [0x95, 0x8A, 0x00, 0x60, 0x97, 0xC9, 0xA0, 0x90],
};

/// `IID_ITaskbarList3` — {EA1AFB91-9E28-4B86-90E9-9E9F8A5EEFAF}
const IID_ITASKBAR_LIST3: Guid = Guid {
    data1: 0xEA1A_FB91,
    data2: 0x9E28,
    data3: 0x4B86,
    data4: [0x90, 0xE9, 0x9E, 0x9F, 0x8A, 0x5E, 0xEF, 0xAF],
};

const CLSCTX_INPROC_SERVER: u32 = 0x1;
const COINIT_APARTMENTTHREADED: u32 = 0x2;

const TBPF_NOPROGRESS: u32 = 0x0;
const TBPF_INDETERMINATE: u32 = 0x1;
const TBPF_NORMAL: u32 = 0x2;

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, co_init: u32) -> i32;
    fn CoCreateInstance(
        rclsid: *const Guid,
        outer: *mut c_void,
        cls_context: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
}

/// The front of `ITaskbarList3`'s vtable, up to the last method we call.
///
/// The order is fixed by COM and by the inheritance chain: `IUnknown`'s three, then
/// `ITaskbarList`'s five, then `ITaskbarList2`'s one, then `ITaskbarList3`'s own. Every
/// preceding slot has to be declared to get the offsets right even though most are never
/// called; everything after `set_progress_state` is left out because we never reach it.
#[repr(C)]
struct ITaskbarList3Vtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    hr_init: unsafe extern "system" fn(*mut c_void) -> i32,
    add_tab: unsafe extern "system" fn(*mut c_void, isize) -> i32,
    delete_tab: unsafe extern "system" fn(*mut c_void, isize) -> i32,
    activate_tab: unsafe extern "system" fn(*mut c_void, isize) -> i32,
    set_active_alt: unsafe extern "system" fn(*mut c_void, isize) -> i32,
    mark_fullscreen_window: unsafe extern "system" fn(*mut c_void, isize, i32) -> i32,
    set_progress_value: unsafe extern "system" fn(*mut c_void, isize, u64, u64) -> i32,
    set_progress_state: unsafe extern "system" fn(*mut c_void, isize, u32) -> i32,
}

#[repr(C)]
struct ITaskbarList3 {
    vtbl: *const ITaskbarList3Vtbl,
}

/// What the taskbar button should show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// No bar.
    None,
    /// Work is happening but its size is not known yet — a card still being scanned.
    Indeterminate,
    /// How far along; only the ratio is used.
    Fraction { done: u64, total: u64 },
}

/// Steps the bar is reported in.
///
/// Not percent: an ingest runs for the better part of an hour, so one percent of it is
/// twenty seconds, and a bar quantised that coarsely sits at a visible zero for the first
/// twenty of them and then jumps. A thousand steps is finer than any taskbar button has
/// pixels, so the shell does the rounding and the bar starts moving within a couple of
/// seconds, while still cutting sixty frames a second down to a handful of COM calls.
const SCALE: u64 = 1000;

/// What was last handed to the shell. Compared to skip calls nothing would come of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shown {
    state: u32,
    filled: u64,
}

impl From<Progress> for Shown {
    fn from(progress: Progress) -> Shown {
        match progress {
            Progress::None => Shown {
                state: TBPF_NOPROGRESS,
                filled: 0,
            },
            Progress::Indeterminate => Shown {
                state: TBPF_INDETERMINATE,
                filled: 0,
            },
            // A fraction of nothing is work we cannot size yet, not work that is complete.
            Progress::Fraction { total: 0, .. } => Shown {
                state: TBPF_INDETERMINATE,
                filled: 0,
            },
            // Clamped because a retried file rewinds its byte counter, and a bar that
            // overshoots and snaps back reads as a glitch.
            Progress::Fraction { done, total } => Shown {
                state: TBPF_NORMAL,
                filled: (u128::from(done.min(total)) * u128::from(SCALE) / u128::from(total))
                    as u64,
            },
        }
    }
}

pub struct Taskbar {
    hwnd: isize,
    list: *mut ITaskbarList3,
    shown: Shown,
}

impl Taskbar {
    /// Connect to the shell's taskbar interface, or `None` if it will not have us.
    ///
    /// Never an error worth surfacing: the bar is a convenience, and PHASE works the same
    /// without it.
    pub fn new(hwnd: isize) -> Option<Taskbar> {
        if hwnd == 0 {
            return None;
        }
        unsafe {
            // winit's own OleInitialize has almost certainly done this already, and a
            // second call on the same apartment just returns S_FALSE. Deliberately never
            // paired with CoUninitialize — the interface lives as long as the process.
            let hr = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
            if hr < 0 {
                log::warn!("No taskbar progress: CoInitializeEx failed (0x{hr:08X})");
                return None;
            }

            let mut raw: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_TASKBAR_LIST,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_ITASKBAR_LIST3,
                &mut raw,
            );
            if hr < 0 || raw.is_null() {
                log::warn!("No taskbar progress: CoCreateInstance failed (0x{hr:08X})");
                return None;
            }

            // HrInit has to come before any other call on the interface.
            let list = raw.cast::<ITaskbarList3>();
            let hr = ((*(*list).vtbl).hr_init)(raw);
            if hr < 0 {
                ((*(*list).vtbl).release)(raw);
                log::warn!("No taskbar progress: HrInit failed (0x{hr:08X})");
                return None;
            }

            Some(Taskbar {
                hwnd,
                list,
                shown: Shown::from(Progress::None),
            })
        }
    }

    /// Push a progress state to the shell.
    ///
    /// Safe to call every frame: each call is a cross-process hop to explorer, so anything
    /// that would not move the bar by a thousandth is dropped here rather than sent.
    pub fn show(&mut self, progress: Progress) {
        let next = Shown::from(progress);
        if next == self.shown {
            return;
        }
        self.shown = next;
        unsafe {
            ((*(*self.list).vtbl).set_progress_state)(self.list.cast(), self.hwnd, next.state);
            if next.state == TBPF_NORMAL {
                ((*(*self.list).vtbl).set_progress_value)(
                    self.list.cast(),
                    self.hwnd,
                    next.filled,
                    SCALE,
                );
            }
        }
    }
}

impl Drop for Taskbar {
    fn drop(&mut self) {
        unsafe {
            // Leave the button clean rather than frozen mid-bar.
            ((*(*self.list).vtbl).set_progress_state)(
                self.list.cast(),
                self.hwnd,
                TBPF_NOPROGRESS,
            );
            ((*(*self.list).vtbl).release)(self.list.cast());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Progress, Shown, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL};

    #[test]
    fn a_fraction_is_reported_in_thousandths() {
        assert_eq!(Shown::from(Progress::Fraction { done: 1, total: 4 }).filled, 250);
        assert_eq!(Shown::from(Progress::Fraction { done: 0, total: 4 }).filled, 0);
        assert_eq!(Shown::from(Progress::Fraction { done: 4, total: 4 }).filled, 1000);
    }

    #[test]
    fn a_long_job_moves_the_bar_early_rather_than_sitting_at_zero() {
        // The regression: reported in whole percent, the first ~20 seconds of a 36-minute
        // card rounded to zero and the button looked like nothing was happening.
        let total = 235 * 1024 * 1024 * 1024u64;
        let after_20_seconds = 110 * 1024 * 1024 * 20u64;
        assert!(Shown::from(Progress::Fraction { done: after_20_seconds, total }).filled > 0);
    }

    #[test]
    fn byte_counts_far_beyond_u64_division_still_work() {
        // 235 GB cards are the normal case here, and `done * SCALE` overflows u64 well
        // before that, so the arithmetic widens to u128.
        let huge = u64::MAX / 2;
        assert_eq!(
            Shown::from(Progress::Fraction {
                done: huge,
                total: u64::MAX
            })
            .filled,
            499
        );
    }

    #[test]
    fn a_counter_that_rewound_past_its_total_does_not_overshoot() {
        // Retries rewind `bytes_done`; the bar must not report 3000 thousandths.
        assert_eq!(Shown::from(Progress::Fraction { done: 30, total: 10 }).filled, 1000);
    }

    #[test]
    fn work_of_unknown_size_is_indeterminate_not_finished() {
        assert_eq!(
            Shown::from(Progress::Fraction { done: 0, total: 0 }).state,
            TBPF_INDETERMINATE
        );
        assert_eq!(Shown::from(Progress::Indeterminate).state, TBPF_INDETERMINATE);
        assert_eq!(Shown::from(Progress::None).state, TBPF_NOPROGRESS);
        assert_eq!(
            Shown::from(Progress::Fraction { done: 1, total: 2 }).state,
            TBPF_NORMAL
        );
    }
}
