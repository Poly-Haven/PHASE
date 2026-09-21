//! Removable-drive detection, per-card fingerprinting, and safe-eject.
//!
//! The fingerprint scheme was validated against a standalone Python prototype across
//! multiple PCs/readers before being ported here, and `signature` must keep matching it —
//! that is the card's identity. `nearest_bucket_gb` has since diverged from the prototype
//! to stop cards that measure fractionally over their marketed size being mislabelled; it
//! only feeds `friendly_name`, which is a display label, never an identity.
#![allow(dead_code)]

use anyhow::{anyhow, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::Mutex;

/// Drive letter -> (volume serial, whether its root held `DCIM`). See [`has_dcim`].
static DCIM_SEEN: Mutex<BTreeMap<char, (u32, bool)>> = Mutex::new(BTreeMap::new());

#[link(name = "kernel32")]
extern "system" {
    fn GetLogicalDrives() -> u32;
    fn GetDriveTypeW(lpRootPathName: *const u16) -> u32;
    fn GetVolumeInformationW(
        lpRootPathName: *const u16,
        lpVolumeNameBuffer: *mut u16,
        nVolumeNameSize: u32,
        lpVolumeSerialNumber: *mut u32,
        lpMaximumComponentLength: *mut u32,
        lpFileSystemFlags: *mut u32,
        lpFileSystemNameBuffer: *mut u16,
        nFileSystemNameSize: u32,
    ) -> i32;
    fn GetDiskFreeSpaceExW(
        lpDirectoryName: *const u16,
        lpFreeBytesAvailable: *mut u64,
        lpTotalNumberOfBytes: *mut u64,
        lpTotalNumberOfFreeBytes: *mut c_void,
    ) -> i32;
    fn CreateFileW(
        lpFileName: *const u16,
        dwDesiredAccess: u32,
        dwShareMode: u32,
        lpSecurityAttributes: *mut c_void,
        dwCreationDisposition: u32,
        dwFlagsAndAttributes: u32,
        hTemplateFile: *mut c_void,
    ) -> *mut c_void;
    fn DeviceIoControl(
        hDevice: *mut c_void,
        dwIoControlCode: u32,
        lpInBuffer: *const c_void,
        nInBufferSize: u32,
        lpOutBuffer: *mut c_void,
        nOutBufferSize: u32,
        lpBytesReturned: *mut u32,
        lpOverlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(hObject: *mut c_void) -> i32;
    fn SetThreadErrorMode(dwNewMode: u32, lpOldMode: *mut u32) -> i32;
}

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const SEM_FAILCRITICALERRORS: u32 = 0x0001;

/// `STORAGE_BUS_TYPE` values that mean the device itself can be unplugged.
const BUS_TYPE_1394: u32 = 0x04;
const BUS_TYPE_USB: u32 = 0x07;
const BUS_TYPE_SD: u32 = 0x0C;
const BUS_TYPE_MMC: u32 = 0x0D;

/// How many times to try locking the volume before reporting it as in use, and how long to
/// wait between attempts — together, a little over a second of patience.
const LOCK_ATTEMPTS: usize = 8;
const LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(150);
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const IOCTL_STORAGE_MEDIA_REMOVAL: u32 = 0x002D_4804;
const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;

/// A fingerprint for a card's own filesystem — stable across reformatting-free reinsertion,
/// across readers, and across PCs. Deliberately excludes the reader's hardware/device serial
/// (`IOCTL_STORAGE_QUERY_PROPERTY`), which testing showed is tied to the reader slot, not the
/// card: swapping cards in the same slot reports an identical value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardFingerprint {
    pub drive_letter: char,
    pub label: String,
    pub volume_serial: u32,
    pub fs_type: String,
    pub total_bytes: u64,
    /// First 16 hex chars of sha256(volume_serial|total_bytes|fs_type). Opaque; use this (not
    /// `friendly_name`) for identity/dedup logic — the friendly name is a lossy display label.
    pub signature: String,
    /// e.g. "64GB_88c252" — a human-glanceable label, not a unique key.
    pub friendly_name: String,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// How far above a bucket a card may measure and still be called that bucket.
///
/// Usable capacity is normally a little *under* the marketed number, but not always: a
/// 512 GB CFexpress card measures 512.04 GB and a 256 GB one 256.06 GB, and with a strict
/// ceiling each lands on the next multiple of 20 and gets labelled "520GB" / "260GB". A
/// tenth of a percent absorbs that over-provisioning and stays far below the gap between
/// any two real capacities — 504 GB still rounds up to 512, not down to 500.
const BUCKET_TOLERANCE: f64 = 1.001;

/// Marketed capacities cluster around round-20 numbers (500, 1000) or powers of two
/// (64, 128, 512). Measured/usable capacity is nearly always a bit under the marketed
/// number, so bucket up (ceiling) to whichever of the two is the closer fit from above —
/// the label never undersells the card by more than [`BUCKET_TOLERANCE`].
fn nearest_bucket_gb(size_gb: f64) -> u64 {
    if size_gb <= 0.0 {
        return 0;
    }
    let target = size_gb / BUCKET_TOLERANCE;
    let ceil_20 = (target / 20.0).ceil() as u64 * 20;
    let ceil_pow2 = 2u64.pow(target.log2().ceil() as u32);
    ceil_20.min(ceil_pow2)
}

/// Suppress the shell's "Please insert a disk into drive X:" dialog for this thread.
///
/// An empty card-reader slot still reports `DRIVE_REMOVABLE`, so any thread that polls
/// removable drives on a timer will eventually query one with no media in it. Without this
/// Windows helpfully puts a modal dialog in front of the user. Call once per polling
/// thread; it is inherited by nothing and affects no other thread.
pub fn suppress_no_media_dialogs() {
    unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, std::ptr::null_mut()) };
}

/// All currently-mounted drive letters that should be offered as memory cards.
pub fn list_card_drives() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u32)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (b'A' + i as u8) as char)
        .filter(|&letter| is_card_drive(letter))
        .collect()
}

fn drive_type(drive_letter: char) -> u32 {
    let root = to_wide(&format!("{drive_letter}:\\"));
    unsafe { GetDriveTypeW(root.as_ptr()) }
}

/// Whether a drive letter should be offered as a memory card.
///
/// Most readers set the SCSI removable-media bit and Windows turns that into
/// `DRIVE_REMOVABLE`, but CFexpress readers generally do not: they are USB-to-NVMe bridges
/// that hand the card over as an ordinary fixed disk. The Transcend TS-RDE2 tested here
/// reports `DRIVE_FIXED` with a 512 GB exFAT volume full of NEFs, so filtering on
/// `DRIVE_REMOVABLE` alone misses the card completely and silently.
///
/// Nothing at the device layer separates such a reader from a USB SSD — same bus, same
/// fixed-media bit, same everything — so for the fixed case we ask the filesystem instead
/// and require the `DCIM` directory that DCF makes every camera write. That is what keeps
/// somebody's external backup drive from turning up as a card to ingest. Genuinely
/// removable media is accepted without that check, so a blank card still shows up (as an
/// empty one) the way it always has.
fn is_card_drive(drive_letter: char) -> bool {
    match drive_type(drive_letter) {
        DRIVE_REMOVABLE => true,
        DRIVE_FIXED => is_hotplug_bus(drive_letter) && has_dcim(drive_letter),
        _ => false,
    }
}

/// Whether a drive letter is hardware the user can physically unplug — the looser test,
/// used for eject, where we already know the drive is a card because we just ingested it.
fn is_unpluggable(drive_letter: char) -> bool {
    match drive_type(drive_letter) {
        DRIVE_REMOVABLE => true,
        DRIVE_FIXED => is_hotplug_bus(drive_letter),
        _ => false,
    }
}

fn is_hotplug_bus(drive_letter: char) -> bool {
    matches!(
        bus_type(drive_letter),
        Some(BUS_TYPE_USB | BUS_TYPE_SD | BUS_TYPE_MMC | BUS_TYPE_1394)
    )
}

/// Whether a drive's root holds a `DCIM` directory, remembered per drive letter and volume.
///
/// The probe is a single stat, but it would otherwise run against every hot-pluggable fixed
/// disk on every poll, and an external USB drive that has spun down deserves to stay asleep
/// rather than be woken every two seconds to be told it is still not a camera card. The
/// volume serial is part of the key, so swapping media re-probes.
fn has_dcim(drive_letter: char) -> bool {
    let serial = volume_serial(drive_letter);
    if let Ok(seen) = DCIM_SEEN.lock() {
        if let Some(&(cached, verdict)) = seen.get(&drive_letter) {
            if Some(cached) == serial {
                return verdict;
            }
        }
    }

    let verdict = std::path::Path::new(&format!("{drive_letter}:\\DCIM")).is_dir();
    if let (Ok(mut seen), Some(serial)) = (DCIM_SEEN.lock(), serial) {
        seen.insert(drive_letter, (serial, verdict));
    }
    verdict
}

/// Forget the remembered `DCIM` verdicts so the next poll looks at the filesystem again.
///
/// Wired to the ingest screen's refresh button: if someone has just put a `DCIM` folder on
/// a drive that was rejected, that button is how they say so.
pub fn forget_dcim_cache() {
    if let Ok(mut seen) = DCIM_SEEN.lock() {
        seen.clear();
    }
}

/// The volume serial of a mounted drive. Answered from the mounted volume's own metadata,
/// so unlike a directory probe it does not reach the disk.
fn volume_serial(drive_letter: char) -> Option<u32> {
    let root = to_wide(&format!("{drive_letter}:\\"));
    let mut serial: u32 = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    (ok != 0).then_some(serial)
}

/// The `STORAGE_BUS_TYPE` behind a volume, or `None` if the device will not answer.
fn bus_type(drive_letter: char) -> Option<u32> {
    let path = to_wide(&format!("\\\\.\\{drive_letter}:"));
    // Zero desired access is deliberate: it is all a property query needs, and unlike
    // GENERIC_READ it does not require administrator rights.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle as isize == -1 {
        return None;
    }

    // STORAGE_PROPERTY_QUERY { StorageDeviceProperty, PropertyStandardQuery, .. }.
    let query: [u32; 3] = [0, 0, 0];
    // Room for the whole STORAGE_DEVICE_DESCRIPTOR: the fields we want are at the front,
    // but the call wants space for the vendor/product strings trailing them.
    let mut buf = [0u8; 512];
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr() as *const c_void,
            std::mem::size_of_val(&query) as u32,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(handle) };

    if ok == 0 {
        return None;
    }
    bus_type_from_descriptor(&buf[..(returned as usize).min(buf.len())])
}

/// Pick `BusType` out of a `STORAGE_DEVICE_DESCRIPTOR`, where it sits at byte 28 after
/// four DWORD string offsets.
fn bus_type_from_descriptor(descriptor: &[u8]) -> Option<u32> {
    let field: [u8; 4] = descriptor.get(28..32)?.try_into().ok()?;
    Some(u32::from_le_bytes(field))
}

/// Reads the fingerprint for a card drive. Returns `None` if the drive letter isn't one, or
/// the media isn't ready (e.g. an empty reader slot).
pub fn fingerprint(drive_letter: char) -> Option<CardFingerprint> {
    let root = format!("{drive_letter}:\\");
    let root_wide = to_wide(&root);

    if !is_card_drive(drive_letter) {
        return None;
    }

    let mut label_buf = [0u16; 261];
    let mut fs_buf = [0u16; 261];
    let mut serial: u32 = 0;
    let ok = unsafe {
        GetVolumeInformationW(
            root_wide.as_ptr(),
            label_buf.as_mut_ptr(),
            label_buf.len() as u32,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_buf.as_mut_ptr(),
            fs_buf.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }

    let label_len = label_buf.iter().position(|&c| c == 0).unwrap_or(0);
    let label = String::from_utf16_lossy(&label_buf[..label_len]);
    let fs_len = fs_buf.iter().position(|&c| c == 0).unwrap_or(0);
    let fs_type = String::from_utf16_lossy(&fs_buf[..fs_len]);

    let mut total: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(root_wide.as_ptr(), std::ptr::null_mut(), &mut total, std::ptr::null_mut())
    };
    if ok == 0 {
        // Media can be pulled between the GetVolumeInformationW call above and here; don't
        // let a transient failure silently degrade the fingerprint to a "0GB" signature.
        return None;
    }
    let total_bytes = total;

    let canonical = format!("{serial:08X}|{total_bytes}|{fs_type}");
    let digest = Sha256::digest(canonical.as_bytes());
    let full_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let signature = full_hex[..16].to_string();

    let size_gb_rounded = nearest_bucket_gb(total_bytes as f64 / 1_000_000_000.0);
    let friendly_name = format!("{size_gb_rounded}GB_{}", &signature[..6]);

    Some(CardFingerprint {
        drive_letter,
        label,
        volume_serial: serial,
        fs_type,
        total_bytes,
        signature,
        friendly_name,
    })
}

/// Locks, dismounts, and ejects a removable volume — the same sequence Windows uses for
/// "Safely Remove Hardware". A `FSCTL_LOCK_VOLUME` failure means something still has a file
/// open on the drive; surface that to the user rather than a generic error.
pub fn safe_eject(drive_letter: char) -> Result<()> {
    // The looser test on purpose: by the time we eject, the drive has already been accepted
    // and ingested, and a card whose DCIM folder was renamed mid-session must still eject.
    if !is_unpluggable(drive_letter) {
        return Err(anyhow!("{drive_letter}:\\ is not a removable drive"));
    }

    let path = format!("\\\\.\\{drive_letter}:");
    let path_wide = to_wide(&path);
    let handle = unsafe {
        CreateFileW(
            path_wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle as isize == -1 {
        return Err(anyhow!("CreateFileW failed: {}", std::io::Error::last_os_error()));
    }

    let result = (|| {
        lock_volume(handle)?;
        ioctl(handle, FSCTL_DISMOUNT_VOLUME).map_err(|e| anyhow!("dismount failed: {e}"))?;

        let allow_removal: u8 = 0;
        let mut bytes_returned: u32 = 0;
        unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_MEDIA_REMOVAL,
                &allow_removal as *const _ as *const c_void,
                1,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            );
        }

        // Not all readers implement media eject (e.g. some SD/XQD reader hardware); a failure
        // here still leaves the volume safely dismounted, so treat it as a soft success.
        let _ = ioctl(handle, IOCTL_STORAGE_EJECT_MEDIA);

        Ok(())
    })();

    unsafe { CloseHandle(handle) };
    result
}

/// Take an exclusive lock on the volume, retrying briefly before giving up.
///
/// `FSCTL_LOCK_VOLUME` fails outright if *any* process still has a handle anywhere on the
/// volume, and the handles that matter here are usually momentary: PHASE finishing its own
/// summary write, a shell thumbnail worker, an indexer waking up because a directory just
/// changed. Windows retries for the same reason; a single attempt turns an eject that would
/// have worked a moment later into an error the user can do nothing about.
fn lock_volume(handle: *mut c_void) -> Result<()> {
    let mut last = None;
    for attempt in 0..LOCK_ATTEMPTS {
        match ioctl(handle, FSCTL_LOCK_VOLUME) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last = Some(err);
                if attempt + 1 < LOCK_ATTEMPTS {
                    std::thread::sleep(LOCK_RETRY_DELAY);
                }
            }
        }
    }
    let detail = last
        .map(|err| err.to_string())
        .unwrap_or_else(|| "unknown error".to_string());
    Err(anyhow!("volume is in use, close open files first ({detail})"))
}

fn ioctl(handle: *mut c_void, code: u32) -> std::result::Result<(), std::io::Error> {
    let mut bytes_returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::nearest_bucket_gb;

    #[test]
    fn buckets_to_whichever_of_round_20_or_power_of_2_is_closer_from_above() {
        assert_eq!(nearest_bucket_gb(63.8), 64);
        assert_eq!(nearest_bucket_gb(108.7), 120);
        assert_eq!(nearest_bucket_gb(510.1), 512);
        assert_eq!(nearest_bucket_gb(504.0), 512);
    }

    #[test]
    fn never_undersells_the_card_by_more_than_the_tolerance() {
        for tenth in 1..2000 {
            let size_gb = tenth as f64 / 10.0;
            let bucket = nearest_bucket_gb(size_gb) as f64;
            assert!(
                bucket * super::BUCKET_TOLERANCE >= size_gb,
                "{size_gb} GB labelled as {bucket} GB"
            );
        }
    }

    #[test]
    fn a_card_measuring_fractionally_over_its_marketed_size_keeps_that_size() {
        // Real cards: 512042991616 and 256060514304 bytes. Before the tolerance these
        // rounded up to the next multiple of 20 and read as "520GB" and "260GB".
        assert_eq!(nearest_bucket_gb(512.042991616), 512);
        assert_eq!(nearest_bucket_gb(256.060514304), 256);
        // A card that really is bigger still rounds up rather than being squeezed down:
        // 517 GB is well outside the tolerance, so it is not a 512 GB card.
        assert_eq!(nearest_bucket_gb(517.0), 520);
        assert_eq!(nearest_bucket_gb(530.0), 540);
    }

    #[test]
    fn zero_or_negative_is_zero() {
        assert_eq!(nearest_bucket_gb(0.0), 0);
        assert_eq!(nearest_bucket_gb(-5.0), 0);
    }

    /// A descriptor long enough to hold the fields we read, with `BusType` where Windows
    /// puts it. Guards the one thing that is easy to get wrong by hand: the byte offset.
    fn descriptor_with_bus(bus: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 36];
        buf[28..32].copy_from_slice(&bus.to_le_bytes());
        buf
    }

    #[test]
    fn bus_type_is_read_from_byte_28_of_the_descriptor() {
        use super::{bus_type_from_descriptor, BUS_TYPE_USB};
        assert_eq!(
            bus_type_from_descriptor(&descriptor_with_bus(BUS_TYPE_USB)),
            Some(BUS_TYPE_USB)
        );
        // 0x11 is NVMe — an internal disk, which must not read as a hot-pluggable bus.
        assert_eq!(bus_type_from_descriptor(&descriptor_with_bus(0x11)), Some(0x11));
    }

    #[test]
    fn a_short_descriptor_reports_no_bus_rather_than_reading_past_it() {
        use super::bus_type_from_descriptor;
        assert_eq!(bus_type_from_descriptor(&[]), None);
        assert_eq!(bus_type_from_descriptor(&descriptor_with_bus(7)[..30]), None);
    }

    // Manual check against real hardware: `cargo test -- --ignored --nocapture manual_print`.
    #[test]
    #[ignore]
    fn manual_print_removable_drives() {
        for i in 0..26u32 {
            let letter = (b'A' + i as u8) as char;
            let kind = super::drive_type(letter);
            if kind != super::DRIVE_REMOVABLE && kind != super::DRIVE_FIXED {
                continue;
            }
            println!(
                "{letter}:\\  drive_type={kind}  bus={:?}  dcim={}  card={}",
                super::bus_type(letter),
                super::has_dcim(letter),
                super::is_card_drive(letter),
            );
        }
        println!();
        for letter in super::list_card_drives() {
            match super::fingerprint(letter) {
                Some(fp) => println!("{fp:?}"),
                None => println!("{letter}:\\ not ready / no media"),
            }
        }
    }
}
