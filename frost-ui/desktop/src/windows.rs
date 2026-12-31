//! X11/XWayland output. Only windows created here can be read back.
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    properties::WmSizeHints,
    protocol::{xproto::*, Event},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use crate::{
    scale::{Plan, Scaler},
    Resolution,
};
x11rb::atom_manager! {
    Atoms: AtomsCookie { WM_PROTOCOLS, WM_DELETE_WINDOW, }
}

fn error(e: impl std::fmt::Display) -> String {
    format!("Frost X11: {e}")
}

pub struct Preview {
    res: Resolution,
    scaler: Scaler,
    conn: RustConnection,
    window: Window,
    buffer: Pixmap,
    gc: Gcontext,
    atoms: Atoms,
    verify: bool,
    pixels: Vec<u8>,
}

impl Preview {
    pub fn size(&self) -> Resolution {
        self.res
    }
    #[cfg(test)]
    pub fn new(res: Resolution, verify: bool) -> Result<Self, String> {
        Self::scaled(Plan::native(res), verify)
    }
    pub fn scaled(plan: Plan, verify: bool) -> Result<Self, String> {
        let create = |plan| Self::create(plan, "Frost - Demo", verify).map_err(error);
        match create(plan) {
            Err(_) if plan.output != plan.input => create(Plan::native(plan.input)),
            result => result,
        }
    }

    fn create(plan: Plan, title: &str, verify: bool) -> Result<Self, Box<dyn std::error::Error>> {
        let scaler = Scaler::new(plan)?;
        let res = plan.output;
        let (conn, index) = x11rb::connect(None)?;
        let setup = conn.setup();
        let screen = &setup.roots[index];
        if plan.output != plan.input
            && (res.width > screen.width_in_pixels || res.height > screen.height_in_pixels)
        {
            return Err("La salida ampliada excede el escritorio X11".into());
        }
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(4 * res.pixels())?;
        pixels.resize(4 * res.pixels(), 0);
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.visual_id == screen.root_visual)
            .ok_or("visual X11 ausente")?;
        if screen.root_depth != 24
            || setup.image_byte_order != ImageOrder::LSB_FIRST
            || !setup
                .pixmap_formats
                .iter()
                .any(|f| f.depth == 24 && f.bits_per_pixel == 32)
            || (visual.red_mask, visual.green_mask, visual.blue_mask) != (0xff0000, 0xff00, 0xff)
        {
            return Err("se requiere un visual X11 BGRX de 24 bits".into());
        }
        let window = conn.generate_id()?;
        let gc = conn.generate_id()?;
        let buffer = conn.generate_id()?;
        let atoms = Atoms::new(&conn)?.reply()?;
        conn.create_window(
            24,
            window,
            screen.root,
            0,
            0,
            res.width,
            res.height,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY)
                .background_pixel(screen.black_pixel),
        )?
        .check()?;
        let mut hints = WmSizeHints::new();
        hints.min_size = Some((res.width.into(), res.height.into()));
        hints.max_size = hints.min_size;
        hints.set_normal_hints(&conn, window)?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms.WM_PROTOCOLS,
            AtomEnum::ATOM,
            &[atoms.WM_DELETE_WINDOW],
        )?;
        conn.create_gc(gc, window, &CreateGCAux::new().graphics_exposures(0))?
            .check()?;
        conn.create_pixmap(24, buffer, window, res.width, res.height)?
            .check()?;
        conn.map_window(window)?.check()?;
        // Mapping is asynchronous under a window manager. Never read an unmapped window.
        let start = Instant::now();
        while conn.get_window_attributes(window)?.reply()?.map_state != MapState::VIEWABLE {
            if start.elapsed() > Duration::from_secs(2) {
                return Err("no se pudo mostrar la ventana".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
        let geometry = conn.get_geometry(window)?.reply()?;
        if (geometry.width, geometry.height) != (res.width, res.height) {
            return Err("Tamaño de ventana incompatible".into());
        }
        Ok(Self {
            res,
            conn,
            window,
            buffer,
            gc,
            atoms,
            verify,
            pixels,
            scaler,
        })
    }

    pub fn open(&self) -> Result<bool, String> {
        while let Some(event) = self.conn.poll_for_event().map_err(error)? {
            match event {
                Event::ClientMessage(e)
                    if e.window == self.window
                        && e.format == 32
                        && e.type_ == self.atoms.WM_PROTOCOLS
                        && e.data.as_data32()[0] == self.atoms.WM_DELETE_WINDOW =>
                {
                    return Ok(false)
                }
                Event::DestroyNotify(_) => return Ok(false),
                Event::Error(e) => return Err(format!("X11: {e:?}")),
                _ => {}
            }
        }
        Ok(true)
    }

    #[cfg(test)]
    pub fn player_host(res: Resolution) -> Result<Self, String> {
        Self::create(Plan::native(res), "Frost - mpv 30 fps", false).map_err(error)
    }
    #[cfg(test)]
    pub fn xid(&self) -> Window {
        self.window
    }

    fn read_bgrx(&self) -> Result<Vec<u8>, String> {
        let res = self.res;
        let bytes = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                0,
                0,
                res.width,
                res.height,
                u32::MAX,
            )
            .map_err(error)?
            .reply()
            .map_err(error)?
            .data;
        if bytes.len() != 4 * res.pixels() {
            return Err(error("lectura incompleta"));
        }
        Ok(bytes)
    }

    pub fn read_rgba(&self) -> Result<Vec<u8>, String> {
        let mut bytes = self.read_bgrx()?;
        for p in bytes.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
            p[3] = 255;
        }
        Ok(bytes)
    }

    pub fn present(&mut self, rgb: &[u8]) -> Result<(), String> {
        self.present_with_hud(rgb, None)
    }
    pub fn present_with_hud(
        &mut self,
        rgb: &[u8],
        hud: Option<&crate::hud::Panel>,
    ) -> Result<(), String> {
        let res = self.res;
        self.scaler.write(rgb, &mut self.pixels)?;
        // The panel touches only this window's private upload buffer, never
        // the input frames retained for optical flow or correctness checks.
        if let Some(panel) = hud {
            panel.paint(res, &mut self.pixels);
        }
        // Keep individual requests under X11's normal 256 KiB limit.
        upload(&self.conn, self.buffer, self.gc, res, &self.pixels)?;
        self.conn
            .copy_area(
                self.buffer,
                self.window,
                self.gc,
                0,
                0,
                0,
                0,
                res.width,
                res.height,
            )
            .map_err(error)?
            .check()
            .map_err(error)?;
        if self.verify
            && self
                .read_bgrx()?
                .as_chunks::<4>()
                .0
                .iter()
                .zip(self.pixels.as_chunks::<4>().0)
                .any(|(actual, expected)| actual[..3] != expected[..3])
        {
            return Err(error("los píxeles de la salida no coinciden"));
        }
        Ok(())
    }
}

pub fn pattern(res: Resolution, offset: usize) -> Vec<u8> {
    let width = res.width as usize;
    (0..res.pixels())
        .flat_map(|i| {
            let x = (i % width + width - offset % width) % width;
            let y = i / width;
            let texture = ((x * x * 7 + x * 23 + y * 31) % 251) as u8;
            [
                texture,
                texture,
                if (x / 80 + y / 60).is_multiple_of(2) {
                    220
                } else {
                    45
                },
            ]
        })
        .collect()
}

pub fn synthetic(
    res: Resolution,
    stop: &AtomicBool,
    mut frame: impl FnMut(&[u8]),
) -> Result<(), String> {
    let mut source =
        Preview::create(Plan::native(res), "Frost - Fuente de prueba", false).map_err(error)?;
    let mut offset = 0;
    while !stop.load(Ordering::Acquire) && source.open()? {
        let start = Instant::now();
        let rgb = pattern(res, offset);
        source.present(&rgb)?;
        let captured = source.read_rgba()?;
        if captured
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rgb.as_chunks::<3>().0)
            .any(|(p, q)| &p[..3] != q)
        {
            return Err(error("la captura sintética no coincide"));
        }
        frame(&captured);
        offset = (offset + 2) % res.width as usize;
        thread::sleep(Duration::from_millis(50).saturating_sub(start.elapsed()));
    }
    Ok(())
}

#[test]
#[ignore = "crea y cierra una vista X11 propia"]
fn close_preview() {
    let view = Preview::new(Resolution::SD, false).unwrap();
    assert!(view.open().unwrap());
    let event = ClientMessageEvent::new(
        32,
        view.window,
        view.atoms.WM_PROTOCOLS,
        [view.atoms.WM_DELETE_WINDOW, 0, 0, 0, 0],
    );
    view.conn
        .send_event(false, view.window, EventMask::NO_EVENT, event)
        .unwrap()
        .check()
        .unwrap();
    assert!(!view.open().unwrap());
}

#[test]
#[ignore = "requiere un servidor X11 virtual aislado"]
fn virtual_scaling() {
    use crate::{hud, scale::Filter};
    assert_eq!(std::env::var("FROST_VIRTUAL_TEST").as_deref(), Ok("1"));
    let source = pattern(Resolution::SD, 0);
    for (filter, q) in [
        (Filter::Nearest, 5),
        (Filter::Integer, 8),
        (Filter::Bilinear, 8),
    ] {
        let plan = Plan::new(Resolution::SD, filter, q);
        let mut view = Preview::scaled(plan, true).unwrap();
        assert_eq!(view.size(), plan.output);
        view.present(&source).unwrap();
        let pixels = view.read_rgba().unwrap();
        assert_eq!(pixels.len(), plan.output.pixels() * 4);
        let stride = plan.output.width as usize;
        assert_eq!(&pixels[..3], &source[..3]);
        assert_eq!(
            &pixels[pixels.len() - 4..pixels.len() - 1],
            &source[source.len() - 3..]
        );
        if filter == Filter::Integer {
            assert_eq!(
                &pixels[4 * (stride + 1)..4 * (stride + 1) + 3],
                &source[..3]
            );
        }
        if filter == Filter::Bilinear {
            assert_eq!(pixels[4 * (stride + 1)], 15);
        }
        let panel = hud::Panel::build(plan.output, &[true; hud::COUNT], |_| "1".into()).unwrap();
        view.present_with_hud(&source, Some(&panel)).unwrap();
        let painted = view.read_rgba().unwrap();
        assert_eq!(
            &painted[4 * (8 * stride + 8)..4 * (8 * stride + 8) + 3],
            &[135, 225, 244]
        );
        assert_eq!(&painted[4 * 200 * stride..], &pixels[4 * 200 * stride..]);
        view.present(&source).unwrap();
        assert_eq!(view.read_rgba().unwrap(), pixels);
        println!("{filter:?}: {} con HUD y sin HUD", plan.output);
    }
    let plan = Plan::new(Resolution::HD, Filter::Bilinear, 6);
    let mut view = Preview::scaled(plan, true).unwrap();
    let geometry = view
        .conn
        .get_geometry(view.window)
        .unwrap()
        .reply()
        .unwrap();
    let screen = view
        .conn
        .get_geometry(geometry.root)
        .unwrap()
        .reply()
        .unwrap();
    let fits = screen.width >= plan.output.width && screen.height >= plan.output.height;
    assert_eq!(view.size(), if fits { plan.output } else { plan.input });
    let source = pattern(Resolution::HD, 0);
    view.present(&source).unwrap();
    let image = view.read_rgba().unwrap();
    assert_eq!(image.len(), 4 * view.size().pixels());
    if !fits {
        assert!(image
            .as_chunks::<4>()
            .0
            .iter()
            .zip(source.as_chunks::<3>().0)
            .all(|(a, b)| &a[..3] == b));
    }
    println!(
        "Solicitud 720p → 1080p en {} × {}: {}",
        screen.width,
        screen.height,
        view.size()
    );
}

/// Validate full image and chunk offsets without allocating pixel buffers.
/// X11 PutImage destination Y is signed 16-bit. No wrapping/truncation.
fn put_image_layout(
    res: Resolution,
    bytes: usize,
    request_bytes: usize,
) -> Result<(usize, usize), String> {
    let width = usize::from(res.width);
    let height = usize::from(res.height);
    if width == 0 || height == 0 || height > i16::MAX as usize + 1 {
        return Err(error("geometría PutImage no representable"));
    }
    let row = width
        .checked_mul(4)
        .ok_or_else(|| error("fila desbordada"))?;
    let expected = row
        .checked_mul(height)
        .ok_or_else(|| error("imagen desbordada"))?;
    if bytes != expected {
        return Err(error("tamaño de imagen PutImage incorrecto"));
    }
    let rows = (request_bytes.saturating_sub(64) / row).min(height);
    if rows == 0 {
        return Err(error("límite de petición insuficiente para una fila"));
    }
    Ok((row, rows))
}

pub fn upload(
    conn: &RustConnection,
    buffer: Pixmap,
    gc: Gcontext,
    res: Resolution,
    pixels: &[u8],
) -> Result<(), String> {
    let (row_bytes, rows) = put_image_layout(
        res,
        pixels.len(),
        usize::from(conn.setup().maximum_request_length) * 4,
    )?;
    for (i, chunk) in pixels.chunks(row_bytes * rows).enumerate() {
        let y = i16::try_from(i * rows).map_err(error)?;
        let height = u16::try_from(chunk.len() / row_bytes).map_err(error)?;
        conn.put_image(
            ImageFormat::Z_PIXMAP,
            buffer,
            gc,
            res.width,
            height,
            0,
            y,
            0,
            24,
            chunk,
        )
        .map_err(error)?;
    }
    Ok(())
}

#[test]
fn put_image_checks_4k_8k_layout_without_allocating() {
    for res in [
        Resolution {
            width: 3840,
            height: 2160,
        },
        Resolution {
            width: 7680,
            height: 4320,
        },
    ] {
        let bytes = res.pixels() * 4;
        let (row, rows) = put_image_layout(res, bytes, 65535 * 4).unwrap();
        assert_eq!(row, res.width as usize * 4);
        assert!(rows > 0 && rows * row + 64 <= 65535 * 4);
        assert!(put_image_layout(res, bytes - 4, 65535 * 4).is_err());
    }
    let impossible = Resolution {
        width: 2,
        height: 32769,
    };
    assert!(put_image_layout(impossible, impossible.pixels() * 4, 65535 * 4).is_err());
    let zero = Resolution {
        width: 0,
        height: 1,
    };
    assert!(put_image_layout(zero, 0, 65535 * 4).is_err());
}
