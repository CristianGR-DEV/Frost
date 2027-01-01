//! Experimental Linux MIT-SHM 1.2 capture (not GPU zero-copy).
//! The caller owns a fresh named pixmap for each sample.
use rustix::{
    fs::{
        fallocate, fcntl_add_seals, ftruncate, memfd_create, FallocateFlags, MemfdFlags, SealFlags,
    },
    mm::{mmap, munmap, MapFlags, ProtFlags},
    net::{sockopt::socket_domain, AddressFamily},
};
use std::ptr::NonNull;
use x11rb::{
    connection::Connection,
    protocol::{
        shm::ConnectionExt as _,
        xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Pixmap, VisualClass, Window},
    },
    rust_connection::RustConnection,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// A single private mapping. UHD 4K fits; larger sources fall back to GetImage.
const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    width: u16,
    height: u16,
    depth: u8,
    len: usize,
}

impl Layout {
    fn new(width: u16, height: u16, depth: u8, bpp: u8, pad: u8) -> Option<Self> {
        if width == 0 || height == 0 || !matches!(depth, 24 | 32) || bpp != 32 || pad != 32 {
            return None;
        }
        let len = usize::from(width)
            .checked_mul(usize::from(height))?
            .checked_mul(4)?;
        (len <= MAX_BYTES && u32::try_from(len).is_ok() && len <= isize::MAX as usize).then_some(
            Self {
                width,
                height,
                depth,
                len,
            },
        )
    }

    fn accepts(self, width: u16, height: u16, depth: u8) -> bool {
        (self.width, self.height, self.depth) == (width, height, depth)
    }

    fn accepts_reply(self, depth: u8, visual: u32, length: u32, size: u32) -> bool {
        // Pixmaps have no visual in GetImage. No out-of-band payload.
        depth == self.depth && visual == 0 && length == 0 && size as usize == self.len
    }
}

struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    fn allocate(len: usize) -> Result<(Self, rustix::fd::OwnedFd)> {
        if len == 0 || len > MAX_BYTES {
            return Err("Invalid shared capture mapping size".into());
        }
        // Anonymous FD, never world-readable SysV SHM. Freeze the extent.
        let fd = memfd_create(
            "frost-x11-capture",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        ftruncate(&fd, len as u64)?;
        // Reserve storage before exposing the FD to X; allocation errors
        // choose GetImage rather than exposing a sparse segment to writes.
        fallocate(&fd, FallocateFlags::empty(), 0, len as u64)?;
        fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
        // SAFETY: fd was created here, sized and sealed above; no fixed
        // address, offset 0, read-only local mapping.
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::SHARED,
                &fd,
                0,
            )?
        };
        let Some(ptr) = NonNull::new(ptr.cast::<u8>()) else {
            // Address zero cannot be used for a Rust slice.
            let _ = unsafe { munmap(ptr, len) };
            return Err("Null shared capture mapping".into());
        };
        Ok((Self { ptr, len }, fd))
    }

    // SAFETY: the sole peer writer must have completed and may not write
    // during consume. The borrowed slice cannot escape the callback.
    unsafe fn consume<T>(&self, consume: impl FnOnce(&[u8]) -> T) -> T {
        consume(unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this exact successful mapping, not used after drop.
        let _ = unsafe { munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

pub(super) fn enabled() -> bool {
    matches!(std::env::var("FROST_X11_SHM").as_deref(), Ok("1"))
}

/// Only one Surface and capture thread use this segment. No SHM-backed
/// pixmaps or uploads; the trusted local X server is the sole peer writer.
pub(super) struct Capture<'a> {
    c: &'a RustConnection,
    seg: u32,
    layout: Layout,
    mapping: Mapping,
}

impl<'a> Capture<'a> {
    pub(super) fn open(
        c: &'a RustConnection,
        screen: usize,
        window: Window,
        width: u16,
        height: u16,
        depth: u8,
    ) -> Result<Self> {
        if socket_domain(c.stream())? != AddressFamily::UNIX {
            return Err("SHM capture requires a local Unix socket".into());
        }
        let version = c.shm_query_version()?.reply()?;
        if version.major_version != 1 || version.minor_version < 2 {
            return Err("SHM capture requires MIT-SHM 1.2 FD passing".into());
        }
        let setup = c.setup();
        if setup.image_byte_order != ImageOrder::LSB_FIRST {
            return Err("Unsupported SHM image byte order".into());
        }
        let format = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .ok_or("Unsupported SHM depth")?;
        let layout = Layout::new(
            width,
            height,
            depth,
            format.bits_per_pixel,
            format.scanline_pad,
        )
        .ok_or("Unsupported SHM layout or mapping size")?;
        let visual_id = c.get_window_attributes(window)?.reply()?.visual;
        let visual = setup
            .roots
            .get(screen)
            .and_then(|root| root.allowed_depths.iter().find(|d| d.depth == depth))
            .and_then(|d| d.visuals.iter().find(|v| v.visual_id == visual_id))
            .ok_or("Unknown SHM source visual")?;
        if visual.class != VisualClass::TRUE_COLOR
            || (visual.red_mask, visual.green_mask, visual.blue_mask) != (0xff0000, 0xff00, 0xff)
        {
            return Err("Unsupported SHM source visual".into());
        }
        let (mapping, fd) = Mapping::allocate(layout.len)?;
        let seg = c.generate_id()?;
        // Checked request, FD consumed by x11rb. Local mmap keeps its
        // kernel reference even after the transmitted descriptor closes.
        let capture = Self {
            c,
            seg,
            layout,
            mapping,
        };
        c.shm_attach_fd(seg, fd, false)?.check()?;
        Ok(capture)
    }

    pub(super) fn read<T>(
        &mut self,
        pixmap: Pixmap,
        width: u16,
        height: u16,
        depth: u8,
        consume: impl FnOnce(&[u8]) -> T,
    ) -> Result<T> {
        if !self.layout.accepts(width, height, depth) {
            return Err("SHM source geometry changed".into());
        }
        let reply = self
            .c
            .shm_get_image(
                pixmap,
                0,
                0,
                width,
                height,
                u32::MAX,
                u8::from(ImageFormat::Z_PIXMAP),
                self.seg,
                0,
            )?
            .reply()?;
        if !self
            .layout
            .accepts_reply(reply.depth, reply.visual, reply.length, reply.size)
        {
            return Err("Invalid SHM capture reply".into());
        }
        // SAFETY: synchronous successful GetImage reply proves this write
        // completed; metadata matches exactly. No other request can write
        // this private segment until consume returns.
        Ok(unsafe { self.mapping.consume(consume) })
    }
}

impl Drop for Capture<'_> {
    fn drop(&mut self) {
        // No upload or shared pixmap is in flight. Request detach and flush
        // without waiting for another response in cleanup. If disconnected,
        // server releases client resources. Its mapping is independent.
        if let Ok(cookie) = self.c.shm_detach(self.seg) {
            cookie.ignore_error();
        }
        let _ = self.c.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::{Seek, SeekFrom, Write},
    };

    #[test]
    fn exact_layout_and_bounds() {
        for depth in [24, 32] {
            for (w, h) in [(1, 1), (161, 91), (1280, 720), (1920, 1080), (3840, 2160)] {
                let l = Layout::new(w, h, depth, 32, 32).unwrap();
                assert_eq!(l.len, w as usize * h as usize * 4);
                assert!(l.accepts(w, h, depth));
                assert!(!l.accepts(w + 1, h, depth));
                assert!(!l.accepts(w, h, 16));
            }
        }
        for args in [
            (0, 1, 24, 32, 32),
            (1, 0, 24, 32, 32),
            (1, 1, 16, 32, 32),
            (1, 1, 24, 24, 32),
            (161, 91, 24, 32, 64),
            (4096, 2160, 24, 32, 32),
            (7680, 4320, 32, 32, 32),
            (u16::MAX, u16::MAX, 32, 32, 32),
        ] {
            assert!(Layout::new(args.0, args.1, args.2, args.3, args.4).is_none());
        }
    }

    #[test]
    fn reject_invalid_reply_before_read() {
        let l = Layout::new(161, 91, 32, 32, 32).unwrap();
        let n = l.len as u32;
        assert!(l.accepts_reply(32, 0, 0, n));
        assert!(!l.accepts_reply(24, 0, 0, n));
        assert!(!l.accepts_reply(32, 1, 0, n));
        assert!(!l.accepts_reply(32, 0, 1, n));
        assert!(!l.accepts_reply(32, 0, 0, n - 1));
        assert!(!l.accepts_reply(32, 0, 0, n + 4));
    }

    #[test]
    fn sealed_mapping_updates_without_old_bytes() {
        let (map, fd) = Mapping::allocate(64).unwrap();
        let mut writer = File::from(fd);
        assert!(writer.set_len(63).is_err());
        assert!(writer.set_len(65).is_err());
        for byte in [17u8, 193, 0] {
            writer.seek(SeekFrom::Start(0)).unwrap();
            writer.write_all(&[byte; 64]).unwrap();
            // SAFETY: synchronous writer not writing during consume.
            assert!(unsafe { map.consume(|bytes| bytes.iter().all(|&b| b == byte)) });
        }
        drop(writer);
        // SAFETY: no writer remains.
        assert!(unsafe { map.consume(|bytes| bytes.iter().all(|&b| b == 0)) });
        assert!(Mapping::allocate(0).is_err());
        assert!(Mapping::allocate(MAX_BYTES + 1).is_err());
    }

    // Exercise the real x11rb wire path on a disposable Unix socket pair.
    // The fixture is a small protocol peer, not an X compositor or GPU test.
    #[test]
    fn wire_fd_capture_and_bad_reply_are_isolated() {
        use std::{
            io::ErrorKind,
            os::unix::net::UnixStream,
            thread,
            time::{Duration, Instant},
        };
        use x11rb::{
            protocol::xproto::{Depth, Format, Screen, Setup, Visualtype},
            rust_connection::{DefaultStream, Stream},
            utils::RawFdContainer,
        };

        fn packet(stream: &DefaultStream, fds: &mut Vec<RawFdContainer>) -> Vec<u8> {
            fn fill(stream: &DefaultStream, fds: &mut Vec<RawFdContainer>, buf: &mut [u8]) {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut n = 0;
                while n < buf.len() {
                    assert!(Instant::now() < deadline, "mock X request timed out");
                    match Stream::read(stream, &mut buf[n..], fds) {
                        Ok(0) => panic!("mock X connection closed"),
                        Ok(got) => n += got,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(e) => panic!("mock X read: {e}"),
                    }
                }
            }
            let mut first = [0; 4];
            fill(stream, fds, &mut first);
            let len = u16::from_ne_bytes([first[2], first[3]]) as usize * 4;
            assert!((4..=128).contains(&len));
            let mut data = vec![0; len];
            data[..4].copy_from_slice(&first);
            fill(stream, fds, &mut data[4..]);
            data
        }

        fn reply(stream: &DefaultStream, data: &[u8]) {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut n = 0;
            while n < data.len() {
                assert!(Instant::now() < deadline, "mock X reply timed out");
                match Stream::write(stream, &data[n..], &mut Vec::new()) {
                    Ok(0) => panic!("mock X reply closed"),
                    Ok(got) => n += got,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("mock X write: {e}"),
                }
            }
        }

        fn u32_at(data: &[u8], at: usize) -> u32 {
            u32::from_ne_bytes(data[at..at + 4].try_into().unwrap())
        }
        let (client, peer) = UnixStream::pair().unwrap();
        let (client, _) = DefaultStream::from_unix_stream(client).unwrap();
        let (peer, _) = DefaultStream::from_unix_stream(peer).unwrap();
        let setup = Setup {
            resource_id_base: 0x01000000,
            resource_id_mask: 0x00ffffff,
            maximum_request_length: u16::MAX,
            image_byte_order: ImageOrder::LSB_FIRST,
            pixmap_formats: vec![Format {
                depth: 24,
                bits_per_pixel: 32,
                scanline_pad: 32,
            }],
            roots: vec![Screen {
                root: 1,
                root_depth: 24,
                root_visual: 100,
                allowed_depths: vec![Depth {
                    depth: 24,
                    visuals: vec![Visualtype {
                        visual_id: 100,
                        class: VisualClass::TRUE_COLOR,
                        red_mask: 0xff0000,
                        green_mask: 0xff00,
                        blue_mask: 0xff,
                        ..Visualtype::default()
                    }],
                }],
                ..Screen::default()
            }],
            ..Setup::default()
        };
        let c = RustConnection::for_connected_stream(client, setup).unwrap();
        let server = thread::spawn(move || {
            let mut seq = 0u16;
            let mut fds = Vec::new();
            let mut writer: Option<File> = None;
            let mut seg = 0u32;
            let mut reads = 0;
            loop {
                let req = packet(&peer, &mut fds);
                seq += 1;
                let mut out = vec![0; 32];
                out[0] = 1;
                out[2..4].copy_from_slice(&seq.to_ne_bytes());
                match (req[0], req[1]) {
                    (98, _) => {
                        assert_eq!(&req[8..15], b"MIT-SHM");
                        out[8] = 1;
                        out[9] = 128;
                    }
                    (128, 0) => {
                        out[8..10].copy_from_slice(&1u16.to_ne_bytes());
                        out[10..12].copy_from_slice(&2u16.to_ne_bytes());
                    }
                    (3, _) => {
                        assert_eq!(u32_at(&req, 4), 2);
                        out.resize(44, 0);
                        out[4..8].copy_from_slice(&3u32.to_ne_bytes());
                        out[8..12].copy_from_slice(&100u32.to_ne_bytes());
                        out[12..14].copy_from_slice(&1u16.to_ne_bytes());
                    }
                    (128, 6) => {
                        assert!(writer.is_none());
                        assert_eq!(fds.len(), 1);
                        assert_eq!(req[8], 0);
                        seg = u32_at(&req, 4);
                        let f = File::from(fds.remove(0));
                        assert_eq!(f.metadata().unwrap().len(), 16);
                        assert!(f.set_len(15).is_err());
                        writer = Some(f);
                        continue; // Void request; check sends a core roundtrip.
                    }
                    (43, _) => {} // GetInputFocus roundtrip
                    (128, 4) => {
                        assert_eq!(u32_at(&req, 4), 3 + reads);
                        assert_eq!(u32_at(&req, 24), seg);
                        assert_eq!(u32_at(&req, 28), 0);
                        let w = writer.as_mut().unwrap();
                        let byte = [17, 193, 81][reads as usize];
                        w.seek(SeekFrom::Start(0)).unwrap();
                        w.write_all(&[byte; 16]).unwrap();
                        out[1] = 24;
                        out[12..16].copy_from_slice(
                            &(if reads == 2 { 15u32 } else { 16u32 }).to_ne_bytes(),
                        );
                        reads += 1;
                    }
                    (128, 2) => {
                        assert_eq!(u32_at(&req, 4), seg);
                        assert_eq!(reads, 3);
                        assert!(fds.is_empty());
                        break;
                    }
                    other => panic!("unexpected mock X request {other:?}"),
                }
                reply(&peer, &out);
            }
        });

        let mut capture = Capture::open(&c, 0, 2, 2, 2, 24).unwrap();
        assert_eq!(
            capture.read(3, 2, 2, 24, |bytes| bytes.to_vec()).unwrap(),
            vec![17; 16]
        );
        assert_eq!(
            capture.read(4, 2, 2, 24, |bytes| bytes.to_vec()).unwrap(),
            vec![193; 16]
        );
        assert!(capture
            .read(5, 2, 2, 24, |_| panic!("bad reply exposed pixels"))
            .is_err());
        drop(capture);
        server.join().unwrap();
    }
}
