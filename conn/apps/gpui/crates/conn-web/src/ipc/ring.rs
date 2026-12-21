//! A triple-buffered seqlock frame ring in POSIX shared memory.
//!
//! The host paints each frame into one of three slots and publishes it; any number of readers
//! (Commander's `outgoing` view and an `observer`) copy the newest frame into a buffer they
//! reuse. Nothing blocks: the writer never waits for a reader, and a reader that a writer laps
//! sees the slot's sequence number change and copies again, so it never returns a torn frame.
//!
//! - The object comes from `shm_open(O_CREAT | O_EXCL)`, is opened a second time `O_RDONLY`
//!   before it is unlinked (only descriptors reach it), and is sized with a single `ftruncate`: macOS refuses a second `ftruncate` with
//!   `EINVAL`, even to the same size. A resize therefore allocates a fresh ring with a higher
//!   generation and retires the old one; it never resizes an object in place.
//! - The writer keeps both descriptors and hands readers only the `O_RDONLY` one, so no reader
//!   (an observer included) can map the ring writable.
//! - Each reader maps the object itself, from the descriptor it received, so its mapping stays
//!   valid until the reader drops it, whatever the writer does with its own.
//! - A reader copies the ring's geometry once at attach, checks it against the object's size,
//!   and never trusts the header's plain fields again; only the atomics are re-read.
//!
//! Layout: a header page, then three slots of `slot_bytes` (BGRA rows of `stride` bytes,
//! rounded up to 64 bytes).

use super::IpcError;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr::{NonNull, addr_of};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// Slots per ring.
pub const SLOTS: usize = 3;
/// The widest or tallest frame a ring holds, in device pixels.
pub const MAX_DIMENSION: u32 = 16_384;
const MAGIC: u64 = u64::from_le_bytes(*b"CONNRING");
const LAYOUT_VERSION: u32 = 1;
const DATA_OFFSET: usize = 4096;
const BYTES_PER_PIXEL: usize = 4;
/// Copy attempts before a read gives up as contended.
const READ_ATTEMPTS: u32 = 1024;

#[repr(C)]
struct RingHeader {
    magic: u64,
    version: u32,
    slot_count: u32,
    width: u32,
    height: u32,
    stride: u32,
    reserved: u32,
    generation: u64,
    slot_bytes: u64,
    data_offset: u64,
    total_bytes: u64,
    /// `frame_no << 2 | slot` of the newest published frame; 0 before the first.
    latest: AtomicU64,
    /// Non-zero once the writer replaced this ring.
    retired: AtomicU32,
    reserved2: u32,
    slots: [SlotHeader; SLOTS],
}

#[repr(C, align(64))]
struct SlotHeader {
    /// Seqlock: odd while the writer fills the slot.
    seq: AtomicU64,
    /// Frame number in the slot, written inside the seqlock.
    frame_no: AtomicU64,
}

const _: () = assert!(
    size_of::<RingHeader>() <= DATA_OFFSET,
    "header fits its page"
);

/// Size and generation of a ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingGeometry {
    /// Frame width in device pixels.
    pub width: u32,
    /// Frame height in device pixels.
    pub height: u32,
    /// Bytes per row (`width * 4`).
    pub stride: u32,
    /// The ring's generation.
    pub generation: u64,
}

impl RingGeometry {
    /// Bytes in one frame (`stride * height`).
    #[must_use]
    pub fn frame_len(&self) -> usize {
        self.stride as usize * self.height as usize
    }
}

/// What [`FrameRingReader::read_latest`] produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    /// A newer frame was copied into the buffer.
    Frame {
        /// Its frame number (rising within the ring).
        frame_no: u64,
    },
    /// No frame newer than the last one read.
    Unchanged,
    /// The writer lapped every attempt; try again later.
    Contended,
}

struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping is plain shared memory owned by this value; it holds no thread-affine
// state, and all concurrent access goes through atomics or the seqlock protocol.
unsafe impl Send for Mapping {}

impl Mapping {
    fn new(fd: BorrowedFd<'_>, len: usize, writable: bool) -> Result<Self, IpcError> {
        let prot = if writable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        // SAFETY: a fresh shared mapping of `len` bytes of an open descriptor at offset 0; the
        // kernel picks the address. Failure is reported as `MAP_FAILED`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error().into());
        }
        let ptr = NonNull::new(ptr.cast::<u8>()).ok_or(IpcError::Ring("null mapping".into()))?;
        Ok(Self { ptr, len })
    }

    fn header(&self) -> *const RingHeader {
        self.ptr.as_ptr().cast()
    }

    fn latest(&self) -> &AtomicU64 {
        // SAFETY: the mapping is at least one header long and page-aligned; `latest` is a
        // naturally aligned `AtomicU64` that lives as long as the mapping (`&self`).
        unsafe { &*addr_of!((*self.header()).latest) }
    }

    fn retired(&self) -> &AtomicU32 {
        // SAFETY: as for `latest`.
        unsafe { &*addr_of!((*self.header()).retired) }
    }

    fn slot(&self, index: usize) -> &SlotHeader {
        // SAFETY: `index < SLOTS` (callers check); slot headers are 64-byte aligned within the
        // page-aligned header and contain only atomics, valid for the mapping's lifetime.
        unsafe { &*addr_of!((*self.header()).slots[index]) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` describe a mapping this value created and nothing else unmaps.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

fn layout(width: u32, height: u32) -> Result<(u32, usize, usize), IpcError> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(IpcError::Ring(format!(
            "invalid frame size {width}x{height}"
        )));
    }
    let stride = width as usize * BYTES_PER_PIXEL;
    let slot_bytes = (stride * height as usize).next_multiple_of(64);
    let total = DATA_OFFSET + SLOTS * slot_bytes;
    let stride = u32::try_from(stride).map_err(|_| IpcError::Ring("stride".into()))?;
    Ok((stride, slot_bytes, total))
}

/// A fresh shared-memory object of `len` bytes: its read-write descriptor and a read-only one,
/// both opened before the name is unlinked.
fn create_shm(len: usize) -> Result<(OwnedFd, OwnedFd), IpcError> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let len_off =
        libc::off_t::try_from(len).map_err(|_| IpcError::Ring("ring too large".into()))?;
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        // macOS limits shared-memory names to 31 bytes.
        let name = format!(
            "/cwr{:x}.{:x}.{:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed) & 0xffff,
            nanos
        );
        let name = CString::new(name).map_err(|_| IpcError::Ring("shm name".into()))?;
        // SAFETY: `name` is a valid NUL-terminated string; the mode is passed as the promoted
        // `c_uint` the variadic `shm_open` expects.
        let raw = unsafe {
            libc::shm_open(
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600 as libc::c_uint,
            )
        };
        if raw < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(err.into());
        }
        // SAFETY: `raw` is a fresh descriptor this process owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // The readers' descriptor: the name is still linked, so this opens the same object.
        // SAFETY: `name` is a valid NUL-terminated string; no mode is needed without `O_CREAT`.
        let raw_reader = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY) };
        let reader_err = (raw_reader < 0).then(std::io::Error::last_os_error);
        // SAFETY: `name` is valid; unlinking before `ftruncate` is allowed on macOS, and the
        // object lives on through `fd` (and `raw_reader`).
        unsafe { libc::shm_unlink(name.as_ptr()) };
        if let Some(err) = reader_err {
            return Err(err.into());
        }
        // SAFETY: `raw_reader` is a fresh descriptor this process owns.
        let reader = unsafe { OwnedFd::from_raw_fd(raw_reader) };
        for open in [&fd, &reader] {
            // SAFETY: `open` is an open descriptor; setting close-on-exec has no other effect.
            unsafe { libc::fcntl(open.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // SAFETY: `fd` is a fresh, never-sized shared-memory object: its one permitted
        // `ftruncate`.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len_off) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        return Ok((fd, reader));
    }
    Err(IpcError::Ring("could not pick a unique shm name".into()))
}

/// Whether `fd` was opened read-only (`O_RDONLY`), as every ring descriptor handed to a reader
/// is.
///
/// # Errors
///
/// The I/O error from `fcntl`.
pub fn descriptor_is_read_only(fd: BorrowedFd<'_>) -> Result<bool, IpcError> {
    // SAFETY: `fcntl(F_GETFL)` only reads the flags of an open descriptor.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(flags & libc::O_ACCMODE == libc::O_RDONLY)
}

/// Tries to map the shared-memory object behind `fd` writable and shared
/// (`PROT_READ | PROT_WRITE`, `MAP_SHARED`), unmapping it again at once: the proof that a reader
/// cannot write a ring. A ring descriptor a reader got fails with an access error: `EPERM` from
/// XNU's POSIX shared memory (`EACCES` elsewhere).
///
/// # Errors
///
/// The I/O error from `fstat` or `mmap`.
pub fn probe_writable_mapping(fd: BorrowedFd<'_>) -> Result<(), IpcError> {
    // SAFETY: `stat` is plain data; all-zero is valid before `fstat` fills it.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `stat` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut stat) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let len = usize::try_from(stat.st_size)
        .ok()
        .filter(|len| *len > 0)
        .ok_or_else(|| IpcError::Ring("an empty descriptor".into()))?;
    Mapping::new(fd, len, true).map(drop)
}

/// The host's end of a ring.
pub struct FrameRingWriter {
    map: Mapping,
    /// `O_RDWR`: the writer's own.
    fd: OwnedFd,
    /// `O_RDONLY`: the only descriptor readers ever get.
    reader_fd: OwnedFd,
    geometry: RingGeometry,
    slot_bytes: usize,
    latest_slot: usize,
    next_frame: u64,
}

impl std::fmt::Debug for FrameRingWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameRingWriter")
            .field("geometry", &self.geometry)
            .field("next_frame", &self.next_frame)
            .finish_non_exhaustive()
    }
}

impl FrameRingWriter {
    /// Allocates a ring for `width x height` BGRA frames.
    ///
    /// # Errors
    ///
    /// [`IpcError::Ring`] for a size outside `1..=MAX_DIMENSION`, or the I/O error from
    /// `shm_open`, `ftruncate` or `mmap`.
    pub fn create(width: u32, height: u32, generation: u64) -> Result<Self, IpcError> {
        let (stride, slot_bytes, total) = layout(width, height)?;
        let (fd, reader_fd) = create_shm(total)?;
        let map = Mapping::new(fd.as_fd(), total, true)?;
        let header = RingHeader {
            magic: MAGIC,
            version: LAYOUT_VERSION,
            slot_count: SLOTS as u32,
            width,
            height,
            stride,
            reserved: 0,
            generation,
            slot_bytes: slot_bytes as u64,
            data_offset: DATA_OFFSET as u64,
            total_bytes: total as u64,
            latest: AtomicU64::new(0),
            retired: AtomicU32::new(0),
            reserved2: 0,
            slots: std::array::from_fn(|_| SlotHeader {
                seq: AtomicU64::new(0),
                frame_no: AtomicU64::new(0),
            }),
        };
        // SAFETY: the mapping is writable, page-aligned and larger than a header; no reader has
        // the descriptor yet, so nothing else accesses it.
        unsafe { std::ptr::write(map.ptr.as_ptr().cast::<RingHeader>(), header) };
        Ok(Self {
            map,
            fd,
            reader_fd,
            geometry: RingGeometry {
                width,
                height,
                stride,
                generation,
            },
            slot_bytes,
            latest_slot: SLOTS - 1,
            next_frame: 1,
        })
    }

    /// The ring's geometry.
    #[must_use]
    pub fn geometry(&self) -> RingGeometry {
        self.geometry
    }

    /// The descriptor to hand readers over `SCM_RIGHTS`: opened `O_RDONLY`, so a reader can map
    /// the ring only read-only.
    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.reader_fd.as_fd()
    }

    /// The writer's own `O_RDWR` descriptor. Never hand it to a reader.
    #[must_use]
    pub fn writer_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Publishes a frame of exactly [`RingGeometry::frame_len`] bytes and returns its number.
    ///
    /// # Errors
    ///
    /// [`IpcError::Ring`] when `bgra` has the wrong length.
    pub fn write_frame(&mut self, bgra: &[u8]) -> Result<u64, IpcError> {
        if bgra.len() != self.geometry.frame_len() {
            return Err(IpcError::Ring(format!(
                "frame of {} bytes, ring expects {}",
                bgra.len(),
                self.geometry.frame_len()
            )));
        }
        Ok(self.write_with(|_, slot| slot.copy_from_slice(bgra)))
    }

    /// Lets `fill` write the next frame straight into its slot, then publishes it and returns
    /// its number. `fill` gets the frame's number and exactly [`RingGeometry::frame_len`] bytes
    /// holding an older frame.
    pub fn write_with(&mut self, fill: impl FnOnce(u64, &mut [u8])) -> u64 {
        let index = (self.latest_slot + 1) % SLOTS;
        let frame_no = self.next_frame;
        let slot = self.map.slot(index);
        let seq = slot.seq.load(Ordering::Relaxed);
        slot.seq.store(seq.wrapping_add(1) | 1, Ordering::Relaxed);
        fence(Ordering::Release);
        // SAFETY: the slot's bytes lie within the writable mapping (`DATA_OFFSET + index *
        // slot_bytes + frame_len <= total`). This process is the only writer; readers in other
        // processes may read them concurrently, which the odd sequence number marks as invalid.
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(
                self.map
                    .ptr
                    .as_ptr()
                    .add(DATA_OFFSET + index * self.slot_bytes),
                self.geometry.frame_len(),
            )
        };
        fill(frame_no, bytes);
        slot.frame_no.store(frame_no, Ordering::Relaxed);
        slot.seq
            .store((seq.wrapping_add(1) | 1).wrapping_add(1), Ordering::Release);
        self.map
            .latest()
            .store(frame_no << 2 | index as u64, Ordering::Release);
        self.latest_slot = index;
        self.next_frame += 1;
        frame_no
    }

    /// Marks the ring replaced; readers see [`FrameRingReader::is_retired`].
    pub fn retire(&self) {
        self.map.retired().store(1, Ordering::Release);
    }

    /// Allocates the next-generation ring for a new size and retires this one. Readers keep
    /// their mapping of this ring until they attach to the new one.
    ///
    /// # Errors
    ///
    /// As [`FrameRingWriter::create`]; this ring stays live on error.
    pub fn resize(&self, width: u32, height: u32) -> Result<Self, IpcError> {
        let next = Self::create(width, height, self.geometry.generation + 1)?;
        self.retire();
        Ok(next)
    }
}

/// A reader's end of a ring, mapped from its own descriptor.
pub struct FrameRingReader {
    map: Mapping,
    geometry: RingGeometry,
    slot_bytes: usize,
    last_frame: u64,
    retries: u64,
}

impl std::fmt::Debug for FrameRingReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameRingReader")
            .field("geometry", &self.geometry)
            .field("last_frame", &self.last_frame)
            .finish_non_exhaustive()
    }
}

impl FrameRingReader {
    /// Maps the ring behind `fd` (as received over `SCM_RIGHTS`) and validates it. The
    /// descriptor is closed once mapped.
    ///
    /// # Errors
    ///
    /// [`IpcError::Ring`] when `fd` is not a ring (wrong kind of descriptor, too small, bad
    /// header or geometry), or the I/O error.
    pub fn attach(fd: OwnedFd) -> Result<Self, IpcError> {
        // SAFETY: `stat` is plain data; all-zero is valid before `fstat` fills it.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open and `stat` is writable.
        if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut stat) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let size = usize::try_from(stat.st_size).unwrap_or(0);
        let (_, _, max_total) = layout(MAX_DIMENSION, MAX_DIMENSION)?;
        if size < DATA_OFFSET || size > max_total.next_multiple_of(1 << 16) {
            return Err(IpcError::Ring(format!(
                "descriptor of {size} bytes is not a frame ring"
            )));
        }
        let map = Mapping::new(fd.as_fd(), size, false)?;
        drop(fd);
        let header = map.header();
        // SAFETY: the mapping holds at least a header page. The plain fields are read once, by
        // value, with volatile reads; they are validated below and never re-read.
        let (magic, version, slot_count, width, height, stride, generation, slot_bytes, offset) = unsafe {
            (
                std::ptr::read_volatile(addr_of!((*header).magic)),
                std::ptr::read_volatile(addr_of!((*header).version)),
                std::ptr::read_volatile(addr_of!((*header).slot_count)),
                std::ptr::read_volatile(addr_of!((*header).width)),
                std::ptr::read_volatile(addr_of!((*header).height)),
                std::ptr::read_volatile(addr_of!((*header).stride)),
                std::ptr::read_volatile(addr_of!((*header).generation)),
                std::ptr::read_volatile(addr_of!((*header).slot_bytes)),
                std::ptr::read_volatile(addr_of!((*header).data_offset)),
            )
        };
        if magic != MAGIC || version != LAYOUT_VERSION || slot_count != SLOTS as u32 {
            return Err(IpcError::Ring("bad ring header".into()));
        }
        let (expected_stride, expected_slot, total) = layout(width, height)?;
        if stride != expected_stride
            || slot_bytes != expected_slot as u64
            || offset != DATA_OFFSET as u64
            || total > size
        {
            return Err(IpcError::Ring(
                "ring geometry does not match its size".into(),
            ));
        }
        Ok(Self {
            map,
            geometry: RingGeometry {
                width,
                height,
                stride,
                generation,
            },
            slot_bytes: expected_slot,
            last_frame: 0,
            retries: 0,
        })
    }

    /// The ring's geometry.
    #[must_use]
    pub fn geometry(&self) -> RingGeometry {
        self.geometry
    }

    /// True once the writer replaced this ring.
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.map.retired().load(Ordering::Acquire) != 0
    }

    /// Copies that had to be retried because the writer lapped them.
    #[must_use]
    pub fn retries(&self) -> u64 {
        self.retries
    }

    /// Copies the newest frame into `buf` (resized to the frame length, reusing its memory) if
    /// it is newer than the last one read. A returned frame is never torn.
    pub fn read_latest(&mut self, buf: &mut Vec<u8>) -> ReadOutcome {
        self.read_latest_with(buf, || {})
    }

    /// [`Self::read_latest`] with a hook between copying and validating, for tests that stall a
    /// reader mid-copy.
    fn read_latest_with(&mut self, buf: &mut Vec<u8>, mut mid_copy: impl FnMut()) -> ReadOutcome {
        let len = self.geometry.frame_len();
        if buf.len() != len {
            buf.resize(len, 0);
        }
        for _ in 0..READ_ATTEMPTS {
            let latest = self.map.latest().load(Ordering::Acquire);
            let (frame, index) = (latest >> 2, (latest & 3) as usize);
            if frame == 0 || frame <= self.last_frame {
                return ReadOutcome::Unchanged;
            }
            if index >= SLOTS {
                return ReadOutcome::Contended;
            }
            let slot = self.map.slot(index);
            let before = slot.seq.load(Ordering::Acquire);
            if before & 1 == 1 {
                self.retries += 1;
                std::hint::spin_loop();
                continue;
            }
            let frame_no = slot.frame_no.load(Ordering::Relaxed);
            // SAFETY: the source lies within the mapping (validated at attach: `DATA_OFFSET +
            // SLOTS * slot_bytes <= size`) and `buf` holds `len` bytes. The writer may modify the
            // source concurrently; the sequence check below discards any such copy, and the bytes
            // are plain `u8`s with no invalid values.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.map
                        .ptr
                        .as_ptr()
                        .add(DATA_OFFSET + index * self.slot_bytes),
                    buf.as_mut_ptr(),
                    len,
                );
            }
            mid_copy();
            fence(Ordering::Acquire);
            let after = slot.seq.load(Ordering::Relaxed);
            if before != after || frame_no <= self.last_frame {
                self.retries += 1;
                continue;
            }
            self.last_frame = frame_no;
            return ReadOutcome::Frame { frame_no };
        }
        ReadOutcome::Contended
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn reader_for(writer: &FrameRingWriter) -> FrameRingReader {
        let fd = writer.fd().try_clone_to_owned().expect("dup ring fd");
        FrameRingReader::attach(fd).expect("attach")
    }

    fn frame(len: usize, value: u8) -> Vec<u8> {
        vec![value; len]
    }

    #[test]
    fn readers_copy_the_newest_frame_into_reused_buffers() {
        let mut writer = FrameRingWriter::create(64, 32, 1).expect("ring");
        let len = writer.geometry().frame_len();
        let mut outgoing = reader_for(&writer);
        let mut observer = reader_for(&writer);
        let mut buf_a = Vec::new();
        let mut buf_b = Vec::new();
        assert_eq!(
            outgoing.read_latest(&mut buf_a),
            ReadOutcome::Unchanged,
            "no frame yet"
        );

        for value in 1..=5u8 {
            writer.write_frame(&frame(len, value)).expect("write");
        }
        assert_eq!(
            outgoing.read_latest(&mut buf_a),
            ReadOutcome::Frame { frame_no: 5 },
            "newest frame"
        );
        assert!(buf_a.iter().all(|b| *b == 5), "frame 5 contents");
        let ptr = buf_a.as_ptr();
        assert_eq!(
            outgoing.read_latest(&mut buf_a),
            ReadOutcome::Unchanged,
            "nothing newer"
        );
        writer.write_frame(&frame(len, 6)).expect("write");
        assert_eq!(
            outgoing.read_latest(&mut buf_a),
            ReadOutcome::Frame { frame_no: 6 },
            "frame 6"
        );
        assert_eq!(buf_a.as_ptr(), ptr, "the reader buffer is reused");
        assert_eq!(
            observer.read_latest(&mut buf_b),
            ReadOutcome::Frame { frame_no: 6 },
            "second reader sees the same frame independently"
        );
    }

    #[test]
    fn a_reader_lapped_mid_copy_retries_instead_of_returning_a_torn_frame() {
        let mut writer = FrameRingWriter::create(16, 16, 1).expect("ring");
        let len = writer.geometry().frame_len();
        writer.write_frame(&frame(len, 1)).expect("write");
        let mut reader = reader_for(&writer);
        let mut buf = Vec::new();
        let mut stalled = false;
        // Stall the first copy while the writer laps the slot being read.
        let outcome = reader.read_latest_with(&mut buf, || {
            if !stalled {
                stalled = true;
                for value in 2..=4u8 {
                    writer.write_with(|_, slot| slot.fill(value));
                }
            }
        });
        assert_eq!(
            outcome,
            ReadOutcome::Frame { frame_no: 4 },
            "retried to the newest"
        );
        assert!(buf.iter().all(|b| *b == 4), "the returned frame is whole");
        assert!(reader.retries() >= 1, "the lapped copy was discarded");
    }

    #[test]
    fn concurrent_readers_never_see_torn_frames() {
        let writer = FrameRingWriter::create(256, 128, 1).expect("ring");
        let readers: Vec<_> = (0..2).map(|_| reader_for(&writer)).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let handles: Vec<_> = readers
            .into_iter()
            .enumerate()
            .map(|(id, mut reader)| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let (mut frames, mut torn) = (0u64, 0u64);
                    while !stop.load(Ordering::Relaxed) {
                        if let ReadOutcome::Frame { frame_no } = reader.read_latest(&mut buf) {
                            frames += 1;
                            let expected = (frame_no % 251) as u8;
                            if buf != vec![expected; buf.len()] {
                                torn += 1;
                            }
                            if id == 1 && frames % 16 == 0 {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        }
                    }
                    (frames, torn, reader.retries())
                })
            })
            .collect();
        let mut writer = writer;
        let started = std::time::Instant::now();
        while started.elapsed() < std::time::Duration::from_millis(400) {
            writer.write_with(|frame_no, slot| slot.fill((frame_no % 251) as u8));
        }
        stop.store(true, Ordering::Relaxed);
        for handle in handles {
            let (frames, torn, _) = handle.join().expect("reader thread");
            assert!(frames > 0, "reader saw frames");
            assert_eq!(torn, 0, "no torn frames ({frames} read)");
        }
    }

    #[test]
    fn resize_allocates_a_fresh_ring_and_old_readers_stay_valid() {
        let mut writer = FrameRingWriter::create(32, 32, 7).expect("ring");
        let len = writer.geometry().frame_len();
        writer.write_frame(&frame(len, 9)).expect("write");
        let mut old_reader = reader_for(&writer);

        let mut next = writer.resize(48, 40).expect("resize");
        assert_eq!(next.geometry().generation, 8, "generation rises");
        assert_eq!(next.geometry().width, 48, "new width");
        drop(writer); // The writer's own mapping and descriptor go away.

        assert!(old_reader.is_retired(), "old ring is retired");
        let mut buf = Vec::new();
        assert_eq!(
            old_reader.read_latest(&mut buf),
            ReadOutcome::Frame { frame_no: 1 },
            "the old mapping is still readable after the writer dropped it"
        );
        assert!(buf.iter().all(|b| *b == 9), "old frame intact");

        let mut new_reader = reader_for(&next);
        next.write_frame(&frame(next.geometry().frame_len(), 3))
            .expect("write");
        assert_eq!(
            new_reader.read_latest(&mut buf),
            ReadOutcome::Frame { frame_no: 1 },
            "new ring frame"
        );
        assert_eq!(buf.len(), 48 * 40 * 4, "buffer follows the new size");
    }

    #[test]
    fn a_second_ftruncate_is_never_needed() {
        // macOS refuses to size a shared-memory object twice; the ring sizes once at creation.
        let writer = FrameRingWriter::create(8, 8, 1).expect("ring");
        let (_, _, total) = layout(8, 8).expect("layout");
        // SAFETY: test-only `ftruncate` on a descriptor this test owns.
        let rc = unsafe {
            libc::ftruncate(
                writer.writer_fd().as_raw_fd(),
                libc::off_t::try_from(total).unwrap_or(0),
            )
        };
        assert_ne!(rc, 0, "macOS rejects a second ftruncate on a shm object");
    }

    #[test]
    fn non_ring_descriptors_are_refused() {
        let (read, write) = std::io::pipe().expect("pipe");
        let err = FrameRingReader::attach(OwnedFd::from(read)).expect_err("a pipe is not a ring");
        assert!(
            matches!(err, IpcError::Ring(_) | IpcError::Io(_)),
            "{err:?}"
        );
        drop(write);

        // A shared-memory object of the right size with a garbage header.
        let (fd, _reader) = create_shm(DATA_OFFSET * 4).expect("shm");
        let err = FrameRingReader::attach(fd).expect_err("garbage header");
        assert!(matches!(err, IpcError::Ring(_)), "{err:?}");

        assert!(FrameRingWriter::create(0, 10, 1).is_err(), "zero width");
        assert!(
            FrameRingWriter::create(MAX_DIMENSION + 1, 10, 1).is_err(),
            "oversized width"
        );
    }

    #[test]
    fn readers_get_a_read_only_descriptor_that_cannot_map_writable() {
        let mut writer = FrameRingWriter::create(16, 16, 1).expect("ring");
        let fd = writer.fd();
        // SAFETY: `fcntl(F_GETFL)` only reads the descriptor's flags.
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(
            flags & libc::O_ACCMODE,
            libc::O_RDONLY,
            "readers get O_RDONLY"
        );
        assert!(descriptor_is_read_only(fd).expect("flags"));
        assert!(!descriptor_is_read_only(writer.writer_fd()).expect("flags"));
        let (_, _, total) = layout(16, 16).expect("layout");
        assert!(total > 0);
        let err = probe_writable_mapping(fd).expect_err("no writable mapping");
        // POSIX names `EACCES`; XNU's POSIX shared memory refuses a writable mapping of a
        // read-only descriptor with `EPERM` (`pshm_mmap`).
        match err {
            IpcError::Io(err) => assert!(
                matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM)),
                "{err}"
            ),
            other => panic!("unexpected {other:?}"),
        }
        // SAFETY: `fcntl(F_GETFL)` only reads the descriptor's flags.
        let writer_flags = unsafe { libc::fcntl(writer.writer_fd().as_raw_fd(), libc::F_GETFL) };
        assert_eq!(
            writer_flags & libc::O_ACCMODE,
            libc::O_RDWR,
            "the writer keeps O_RDWR"
        );
        // The read-only descriptor still reads what the writer publishes.
        let mut reader = reader_for(&writer);
        let len = writer.geometry().frame_len();
        writer.write_frame(&frame(len, 9)).expect("write");
        let mut buf = Vec::new();
        assert!(matches!(
            reader.read_latest(&mut buf),
            ReadOutcome::Frame { .. }
        ));
        assert!(buf.iter().all(|&b| b == 9));
    }

    #[test]
    fn frames_of_the_wrong_length_are_refused() {
        let mut writer = FrameRingWriter::create(8, 8, 1).expect("ring");
        assert!(writer.write_frame(&[0; 3]).is_err(), "short frame");
    }
}
