//! Exercise the real desktop messages against an external player. No arbitrary
//! XID input: the only target is our own newly allocated mpv host window.
use crate::{windows::Preview, App, Message};
use std::{
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub struct Player {
    host: Preview,
    pub readback: bool,
    child: Mutex<Child>,
    encoder: Mutex<Child>,
}

impl Player {
    fn new(res: crate::Resolution, readback: bool) -> Self {
        let size = format!("{}x{}", res.width, res.height);
        let host = Preview::player_host(res).unwrap();
        let mut encoder = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size={size}:rate=30"),
                "-an",
                "-threads",
                "2",
                "-c:v",
                "mpeg4",
                "-q:v",
                "3",
                "-f",
                "matroska",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let child = Command::new("mpv")
            .args([
                "--no-config",
                "--no-audio",
                "--no-osc",
                "--no-input-default-bindings",
                "--no-terminal",
                "--vo=x11",
                &format!("--wid={}", host.xid()),
                "-",
            ])
            .stdin(encoder.stdout.take().unwrap())
            .spawn()
            .unwrap();
        Self {
            host,
            readback,
            child: Mutex::new(child),
            encoder: Mutex::new(encoder),
        }
    }
    fn running(&self) -> bool {
        self.child.lock().unwrap().try_wait().unwrap().is_none()
    }
    fn close(&self) {
        let mut encoder = self.encoder.lock().unwrap();
        let _ = encoder.kill();
        let _ = encoder.wait();
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
    fn moving(&self) {
        assert!(self.running());
        let a = self.host.read_rgba().unwrap();
        thread::sleep(Duration::from_millis(180));
        let b = self.host.read_rgba().unwrap();
        assert!(
            a.iter().zip(b).filter(|(x, y)| **x != *y).count() > 1000,
            "mpv no avanza"
        );
    }
    pub fn capture(&self, stop: &AtomicBool, mut frame: impl FnMut(&[u8])) -> Result<(), String> {
        while !stop.load(Ordering::Acquire) && self.running() && self.host.open()? {
            frame(&self.host.read_rgba()?);
            thread::sleep(Duration::from_millis(7));
        }
        Ok(())
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.close();
    }
}

#[test]
#[ignore = "ventana dedicada de mpv, ffmpeg y GPU"]
fn external_video() {
    measure(&[
        (crate::Resolution::SD, false, true),
        (crate::Resolution::HD, false, true),
        (crate::Resolution::HD, true, true),
    ]);
}
#[test]
#[ignore = "ventana mpv de 1920 × 1080 y GPU"]
fn full_hd_video() {
    measure(&[
        (crate::Resolution::FHD, false, true),
        (crate::Resolution::FHD, false, false),
    ]);
}
fn measure(cases: &[(crate::Resolution, bool, bool)]) {
    let mut app = App::new();
    for &(size, close_source, readback) in cases {
        app.update(Message::Resolution(size));
        let player = Arc::new(Player::new(size, readback));
        app.update(Message::Source(crate::SOURCE[1]));
        app.player = Some(player.clone());
        let start = Instant::now();
        app.update(Message::Start);
        while app.stats.elapsed < 10.1 {
            thread::sleep(Duration::from_millis(40));
            app.update(Message::Tick(Instant::now()));
            assert!(app.error.is_none(), "{:?}", app.error);
            assert!(
                start.elapsed() < Duration::from_secs(23),
                "timeout {:?}",
                app.stats
            );
            if start.elapsed() < Duration::from_secs(5) {
                assert!(app.live.is_none())
            }
        }
        let since = Instant::now();
        if close_source {
            player.close();
            while app.live.is_some() {
                thread::sleep(Duration::from_millis(10));
                app.update(Message::Tick(Instant::now()));
                assert!(since.elapsed() < Duration::from_secs(2));
            }
        } else {
            app.update(Message::Stop);
            while app.live.is_some() {
                thread::sleep(Duration::from_millis(10));
                app.update(Message::Tick(Instant::now()));
                assert!(since.elapsed() < Duration::from_secs(2));
            }
            assert!(since.elapsed() < Duration::from_secs(2));
        }
        let stats = app.stats;
        println!(
            "{size} readback={readback} close_source={close_source} stop={:?} {stats:?}",
            since.elapsed()
        );
        assert!(app.error.is_none(), "{:?}", app.error);
        assert!(stats.elapsed >= 10.0);
        println!(
            "FPS source={:.2} generated={:.2} output={:.2}",
            (stats.source - 1) as f64 / stats.elapsed,
            stats.generated as f64 / stats.elapsed,
            (stats.presented - 1) as f64 / stats.elapsed
        );
        println!(
            "latency avg={:.2}ms max={:.2}ms",
            stats.latency_total_ms / stats.source as f64,
            stats.latency_max_ms
        );
        assert!(stats.generated > 0);
        assert!(stats.distinct * 10 >= stats.generated * 9);
        if size != crate::Resolution::FHD {
            assert!(
                (stats.presented - 1) as f64 / stats.elapsed >= 54.0,
                "menos de 54 fps de salida"
            );
            assert!(
                (stats.source - 1) as f64 / stats.elapsed >= 27.0,
                "menos de 27 fps de entrada"
            );
        }
        assert_eq!(stats.presented, stats.source + stats.generated);
        if !close_source {
            player.moving();
            println!("mpv sigue reproduciendo después de Detener");
        }
        app.player = None;
    }
}
