//! Explicitly experimental metadata-only X11 prototype. No connection is opened
//! here, no window redirected, and no DMA-BUF escapes this module. The caller
//! supplies an authorized selection and a dedicated existing connection. The
//! driver submission/synchronization and import path is NOT proven.
use crate::{
    validate, Candidate, Capabilities, DrmNode, FrameId, ImportPlan, Plane, Reject, Source,
    Synchronization, Target, X11Visual,
};
use std::{
    fs::File,
    io::{Seek, SeekFrom},
    os::unix::fs::{FileTypeExt, MetadataExt},
};
use x11rb::{
    connection::Connection,
    protocol::{
        composite::ConnectionExt as _,
        dri3::ConnectionExt as _,
        xproto::{ConnectionExt as _, CreateGCAux, ImageOrder, MapState, WindowClass},
    },
};

#[derive(Debug)]
pub enum ProbeError {
    Protocol(String),
    Unsupported(&'static str),
    Invalid(Reject),
    SelectionChanged,
    Io(std::io::Error),
}
fn proto(e: impl std::fmt::Display) -> ProbeError {
    ProbeError::Protocol(e.to_string())
}

/// The selected target is not a request to choose a window automatically. The
/// backend's selection guard must check focus/identity/epoch and reject its own
/// overlay, foreign sessions, roots and stale/reused window IDs at each call.
pub struct Selection {
    pub window: u32,
    pub root: u32,
    pub visual: u32,
    pub target: Target,
}
#[derive(Debug)]
pub struct Metadata {
    pub plan: ImportPlan,
    pub drm_render_node: DrmNode,
}
impl Metadata {
    /// No public FD accessor: caller cannot import an unsynchronized pixmap.
    pub fn require_import_ready(&self) -> Result<(), ProbeError> {
        Err(ProbeError::Unsupported(
            "DRI3 export does not prove producer submission or external layout/queue acquisition",
        ))
    }
}
/// Linux dev_t encoding (glibc gnu_dev_major/minor). Only an exact render-node
/// identity is accepted; primary-node normalization is intentionally deferred.
fn render_node(dev: u64) -> Result<DrmNode, ProbeError> {
    let major = ((dev & 0x0000_0000_000f_ff00) >> 8) | ((dev & 0xffff_f000_0000_0000) >> 32);
    let minor = (dev & 0xff) | ((dev & 0x0000_0fff_fff0_0000) >> 12);
    if major != 226 || !(128..=191).contains(&minor) {
        return Err(ProbeError::Unsupported(
            "DRI3 Open did not return a DRM render node",
        ));
    }
    Ok(DrmNode {
        major: major as u32,
        minor: minor as u32,
    })
}
struct Pixmap<'a, C: Connection> {
    conn: &'a C,
    id: u32,
}
impl<C: Connection> Drop for Pixmap<'_, C> {
    fn drop(&mut self) {
        let _ = self.conn.free_pixmap(self.id);
        let _ = self.conn.flush();
    }
}
struct Gc<'a, C: Connection> {
    conn: &'a C,
    id: u32,
}
impl<C: Connection> Drop for Gc<'_, C> {
    fn drop(&mut self) {
        let _ = self.conn.free_gc(self.id);
        let _ = self.conn.flush();
    }
}
fn check_target<C: Connection>(
    conn: &C,
    s: &Selection,
    guard: &impl Fn(&Selection) -> bool,
) -> Result<X11Visual, ProbeError> {
    if !guard(s)
        || s.window == 0
        || s.window == s.root
        || conn.setup().roots.iter().any(|r| r.root == s.window)
        || s.target.source != Source::PrivateX11Copy
    {
        return Err(ProbeError::SelectionChanged);
    }
    let attr = conn
        .get_window_attributes(s.window)
        .map_err(proto)?
        .reply()
        .map_err(proto)?;
    let g = conn
        .get_geometry(s.window)
        .map_err(proto)?
        .reply()
        .map_err(proto)?;
    if attr.class != WindowClass::INPUT_OUTPUT
        || attr.map_state != MapState::VIEWABLE
        || attr.visual != s.visual
        || g.root != s.root
        || g.depth != 24
        || (u32::from(g.width), u32::from(g.height)) != s.target.extent
        || g.border_width != 0
    {
        return Err(ProbeError::SelectionChanged);
    }
    let screen = conn
        .setup()
        .roots
        .iter()
        .find(|r| r.root == s.root)
        .ok_or(ProbeError::SelectionChanged)?;
    let visual = screen
        .allowed_depths
        .iter()
        .filter(|d| d.depth == g.depth)
        .flat_map(|d| d.visuals.iter())
        .find(|v| v.visual_id == attr.visual)
        .ok_or(ProbeError::SelectionChanged)?;
    let fmt = conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|f| f.depth == g.depth)
        .ok_or(ProbeError::Unsupported("missing pixmap format"))?;
    let v = X11Visual {
        depth: g.depth,
        bits_per_pixel: fmt.bits_per_pixel,
        lsb_first: conn.setup().image_byte_order == ImageOrder::LSB_FIRST,
        red_mask: visual.red_mask,
        green_mask: visual.green_mask,
        blue_mask: visual.blue_mask,
    };
    v.format().map_err(ProbeError::Invalid)?;
    Ok(v)
}
/// Single-shot diagnostic: fresh name → private scratch → CopyArea → export.
/// Scratch is never reused, imported, or read by the CPU. Server protocol
/// ordering frees X resources safely after requests; driver-owned backing
/// handles remain its responsibility. A real reusable import must additionally
/// retain the slot through proven GPU completion and ownership release.
/// No production use; caller must explicitly perform selection authorization.
pub fn inspect_selected<C: Connection>(
    conn: &C,
    s: &Selection,
    frame: FrameId,
    caps: &Capabilities,
    guard: impl Fn(&Selection) -> bool,
) -> Result<Metadata, ProbeError> {
    let v = check_target(conn, s, &guard)?;
    if (frame.target_epoch, frame.geometry_epoch)
        != (s.target.target_epoch, s.target.geometry_epoch)
    {
        return Err(ProbeError::SelectionChanged);
    }
    let (w, h) = s.target.extent;
    if !(1..=4096).contains(&w) || !(1..=4096).contains(&h) {
        return Err(ProbeError::Invalid(Reject::Geometry));
    }
    let dri = conn
        .dri3_query_version(1, 2)
        .map_err(proto)?
        .reply()
        .map_err(proto)?;
    let comp = conn
        .composite_query_version(0, 4)
        .map_err(proto)?
        .reply()
        .map_err(proto)?;
    if (dri.major_version, dri.minor_version) < (1, 2)
        || (comp.major_version, comp.minor_version) < (0, 2)
    {
        return Err(ProbeError::Unsupported(
            "DRI3 >=1.2 and Composite >=0.2 required",
        ));
    }
    let device = File::from(
        conn.dri3_open(s.window, 0)
            .map_err(proto)?
            .reply()
            .map_err(proto)?
            .device_fd,
    );
    let dev = device.metadata().map_err(ProbeError::Io)?;
    if !dev.file_type().is_char_device() {
        return Err(ProbeError::Unsupported(
            "DRI3 device is not a character device",
        ));
    }
    let node = render_node(dev.rdev())?;
    if caps.render_node != Some(node) {
        return Err(ProbeError::Invalid(Reject::DeviceMismatch));
    }
    let modifiers = conn
        .dri3_get_supported_modifiers(s.window, 24, 32)
        .map_err(proto)?
        .reply()
        .map_err(proto)?;
    if !modifiers
        .window_modifiers
        .iter()
        .chain(&modifiers.screen_modifiers)
        .any(|m| {
            caps.modifiers.iter().any(|c| {
                c.modifier == *m && c.memory_planes == 1 && c.sampled_image && c.dma_buf_importable
            })
        })
    {
        return Err(ProbeError::Unsupported("no advertised compatible modifier"));
    }
    check_target(conn, s, &guard)?;
    let name = conn.generate_id().map_err(proto)?;
    // Already redirected target only; do not redirect, capture root, or retry a stale name.
    conn.composite_name_window_pixmap(s.window, name)
        .map_err(proto)?
        .check()
        .map_err(proto)?;
    let named = Pixmap { conn, id: name };
    let ng = conn
        .get_geometry(named.id)
        .map_err(proto)?
        .reply()
        .map_err(proto)?;
    if (u32::from(ng.width), u32::from(ng.height), ng.depth) != (w, h, 24) {
        return Err(ProbeError::SelectionChanged);
    }
    let scratch_id = conn.generate_id().map_err(proto)?;
    conn.create_pixmap(24, scratch_id, s.window, w as u16, h as u16)
        .map_err(proto)?
        .check()
        .map_err(proto)?;
    let scratch = Pixmap {
        conn,
        id: scratch_id,
    };
    let gc_id = conn.generate_id().map_err(proto)?;
    conn.create_gc(gc_id, scratch.id, &CreateGCAux::new().graphics_exposures(0))
        .map_err(proto)?
        .check()
        .map_err(proto)?;
    let gc = Gc { conn, id: gc_id };
    check_target(conn, s, &guard)?;
    conn.copy_area(named.id, scratch.id, gc.id, 0, 0, 0, 0, w as u16, h as u16)
        .map_err(proto)?
        .check()
        .map_err(proto)?;
    let reply = conn
        .dri3_buffers_from_pixmap(scratch.id)
        .map_err(proto)?
        .reply()
        .map_err(proto)?;
    if (
        u32::from(reply.width),
        u32::from(reply.height),
        reply.depth,
        reply.bpp,
    ) != (w, h, 24, 32)
        || reply.buffers.len() != 1
        || reply.strides.len() != 1
        || reply.offsets.len() != 1
    {
        return Err(ProbeError::Invalid(Reject::PlaneCount));
    }
    if !modifiers.window_modifiers.contains(&reply.modifier)
        && !modifiers.screen_modifiers.contains(&reply.modifier)
    {
        return Err(ProbeError::Invalid(Reject::ModifierUnsupported));
    }
    let mut buffer = File::from(
        reply
            .buffers
            .into_iter()
            .next()
            .expect("validated one plane"),
    );
    let size = buffer.seek(SeekFrom::End(0)).map_err(ProbeError::Io)?;
    // Metadata contract is evaluated with the intended synchronization mode;
    // this is NOT proof it happened. The FD remains private and drops here.
    let candidate = Candidate {
        frame,
        source: Source::PrivateX11Copy,
        synchronization: Synchronization::PrivateImplicitBridge,
        extent: (w, h),
        source_render_node: Some(node),
        format: v.format().map_err(ProbeError::Invalid)?,
        modifier: reply.modifier,
        planes: vec![Plane {
            offset: u64::from(reply.offsets[0]),
            row_pitch: u64::from(reply.strides[0]),
            object_size: Some(size),
        }],
    };
    let plan = validate(s.target, &candidate, caps).map_err(ProbeError::Invalid)?;
    check_target(conn, s, &guard)?;
    Ok(Metadata {
        plan,
        drm_render_node: node,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn node_identity_fail_closed() {
        assert_eq!(
            render_node(0xe280).unwrap(),
            DrmNode {
                major: 226,
                minor: 128
            }
        );
        assert!(render_node(0xe200).is_err());
        assert!(render_node(0xe2c0).is_err());
    }
}
