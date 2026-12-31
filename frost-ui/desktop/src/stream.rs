//! GStreamer 1.x. Only the portal's restricted PipeWire connection is accepted.
use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    os::fd::{AsRawFd, BorrowedFd},
    ptr::null_mut,
};

type Ptr = *mut c_void;
const NULL: c_int = 1;
const PLAYING: c_int = 4;
const ERROR: u32 = 1 << 1;
const FATAL_PARSE_ERRORS: u32 = 1;
use crate::Resolution;

// Read-only prefix of GstVideoMeta through stride (GST_VIDEO_MAX_PLANES = 4).
// If there is no video meta, GStreamer uses the default layout from caps.
#[repr(C)]
struct VideoMeta {
    meta_flags: u32,
    meta_info: Ptr,
    buffer: Ptr,
    flags: u32,
    format: c_int,
    id: c_int,
    width: u32,
    height: u32,
    planes: u32,
    offset: [usize; 4],
    stride: [c_int; 4],
}

#[link(name = "gstvideo-1.0")]
extern "C" {
    fn gst_buffer_get_video_meta(buffer: Ptr) -> *const VideoMeta;
}
#[link(name = "gstapp-1.0")]
extern "C" {
    fn gst_app_sink_try_pull_sample(sink: Ptr, timeout: u64) -> Ptr;
    fn gst_app_sink_is_eos(sink: Ptr) -> c_int;
}
#[link(name = "gstreamer-1.0")]
extern "C" {
    fn gst_init_check(argc: *mut c_int, argv: *mut *mut *mut c_char, error: *mut Ptr) -> c_int;
    fn gst_parse_launch_full(
        description: *const c_char,
        context: Ptr,
        flags: u32,
        error: *mut Ptr,
    ) -> Ptr;
    fn gst_bin_get_by_name(bin: Ptr, name: *const c_char) -> Ptr;
    fn gst_element_get_bus(element: Ptr) -> Ptr;
    fn gst_element_set_state(element: Ptr, state: c_int) -> c_int;
    fn gst_object_unref(object: Ptr);
    fn gst_bus_pop_filtered(bus: Ptr, filter: u32) -> Ptr;
    fn gst_message_unref(message: Ptr);
    fn gst_message_parse_error(message: Ptr, error: *mut Ptr, debug: *mut *mut c_char);
    fn gst_sample_get_buffer(sample: Ptr) -> Ptr;
    fn gst_sample_unref(sample: Ptr);
    fn gst_buffer_get_size(buffer: Ptr) -> usize;
    fn gst_buffer_extract(buffer: Ptr, offset: usize, dest: Ptr, size: usize) -> usize;
}

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *const c_char,
}
#[link(name = "glib-2.0")]
extern "C" {
    fn g_error_free(error: Ptr);
}
unsafe fn take_error(error: Ptr) -> String {
    if error.is_null() {
        return "Error de GStreamer".into();
    }
    let text = CStr::from_ptr((*error.cast::<GError>()).message)
        .to_string_lossy()
        .into_owned();
    g_error_free(error);
    text
}

// Owned references only. The pipeline must stop before releasing the portal fd,
// including on cancellation or unwinding a Rust callback.
struct Object(Ptr);
impl Drop for Object {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { gst_object_unref(self.0) }
        }
    }
}
struct Pipeline {
    element: Object,
}
impl Drop for Pipeline {
    fn drop(&mut self) {
        unsafe {
            gst_element_set_state(self.element.0, NULL);
        }
    }
}

pub fn stream(
    res: Resolution,
    fd: BorrowedFd<'_>,
    node: u32,
    serial: Option<u64>,
    active: impl FnMut() -> bool,
    frame: impl FnMut(&[u8]),
) -> Result<(), String> {
    if node == 0 || node == u32::MAX || matches!(serial, Some(0 | u64::MAX)) || fd.as_raw_fd() < 0 {
        return Err("Origen de PipeWire no válido".into());
    }
    let target = match serial {
        Some(id) => format!("target-object={id}"),
        None => format!("path={node}"),
    };
    run(
        res,
        &format!("pipewiresrc fd={} {target}", fd.as_raw_fd()),
        active,
        frame,
    )
}

fn run(
    res: Resolution,
    source: &str,
    mut active: impl FnMut() -> bool,
    mut frame: impl FnMut(&[u8]),
) -> Result<(), String> {
    if !active() {
        return Ok(());
    }
    // Only numeric values enter this fixed pipeline. Reject partial parses so a
    // missing property can never silently select the system default source.
    let Resolution { width, height } = res;
    let bytes = res.pixels() * 4;
    let description = CString::new(format!(
        "{source} ! video/x-raw,pixel-aspect-ratio=1/1 ! videoconvertscale add-borders=true ! \
        video/x-raw,format=RGBA,width={width},height={height},pixel-aspect-ratio=1/1 ! \
        appsink name=frames sync=false max-buffers=1 drop=true enable-last-sample=false"
    ))
    .unwrap();
    let mut pixels = vec![0u8; bytes];
    // All GStreamer calls run on the capture thread. Buffer and metadata are
    // borrowed until sample_unref. Rust callbacks see an owned, bounded copy.
    unsafe {
        let mut err = null_mut();
        if gst_init_check(null_mut(), null_mut(), &mut err) == 0 {
            return Err(take_error(err));
        }
        let raw = gst_parse_launch_full(
            description.as_ptr(),
            null_mut(),
            FATAL_PARSE_ERRORS,
            &mut err,
        );
        let object = Object(raw);
        if raw.is_null() || !err.is_null() {
            return Err(take_error(err));
        }
        let _pipeline = Pipeline { element: object };
        let sink = Object(gst_bin_get_by_name(raw, c"frames".as_ptr()));
        let bus = Object(gst_element_get_bus(raw));
        if sink.0.is_null() || bus.0.is_null() {
            return Err("Falta la salida de GStreamer".into());
        }
        let start = gst_element_set_state(raw, PLAYING);
        while active() {
            let message = gst_bus_pop_filtered(bus.0, ERROR);
            if !message.is_null() {
                gst_message_parse_error(message, &mut err, null_mut());
                gst_message_unref(message);
                return Err(take_error(err));
            }
            if start == 0 || gst_app_sink_is_eos(sink.0) != 0 {
                return Err("Fin de la captura".into());
            }
            let sample = gst_app_sink_try_pull_sample(sink.0, 20_000_000);
            if sample.is_null() {
                continue;
            }
            let buffer = gst_sample_get_buffer(sample);
            let valid = !buffer.is_null()
                && gst_buffer_get_size(buffer) == bytes
                && gst_buffer_get_video_meta(buffer).as_ref().is_none_or(|m| {
                    (m.width, m.height, m.planes, m.offset[0], m.stride[0])
                        == (width.into(), height.into(), 1, 0, i32::from(width) * 4)
                })
                && gst_buffer_extract(buffer, 0, pixels.as_mut_ptr().cast(), bytes) == bytes;
            gst_sample_unref(sample);
            if !valid {
                return Err("Fotograma RGBA incompatible".into());
            }
            if !active() {
                break;
            }
            frame(&pixels);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn converts_and_letterboxes_real_video() {
        for res in [Resolution::SD, Resolution::HD, Resolution::FHD] {
            let done = std::cell::Cell::new(false);
            let start = std::time::Instant::now();
            run(res,
            "videotestsrc pattern=red is-live=true ! video/x-raw,format=RGB,width=320,height=240 ! identity",
            || !done.get() && start.elapsed().as_secs() < 5,
            |rgba| {
                assert_eq!(rgba.len(), res.pixels()*4);
                assert_eq!(&rgba[..4], &[0, 0, 0, 255]);
                let center = (res.pixels()/2+res.width as usize/2)*4;
                assert_eq!(&rgba[center..center + 4], &[255, 0, 0, 255]);
                done.set(true);
            },
        )
        .unwrap();
            assert!(done.get());
        }
    }
}
