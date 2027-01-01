//! Run on each OS with ALBUMEN_SYNTHETIC set to an isolated fixture directory.
//! h264.mp4, h265.mp4, live.mov (QuickTime content identifier) and motion.jpg
//! (XMP + appended MP4) must each contain two seconds of 320x180 video and audio.
//! Use an audio monitor to verify actual silence independently of these counters.
#![forbid(unsafe_code)]

use albumen_media::{VideoBackend, VideoSnapshot, embedded_clip, movie_identifier, open_video};
use albumen_model::{ByteRange, ImageFormat};
use std::fs;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

struct Clip {
    path: PathBuf,
    range: Option<ByteRange>,
}

impl Clip {
    fn open(&self) -> Box<dyn VideoBackend> {
        let mut player = open_video(&self.path, self.range).expect("open synthetic clip");
        player.set_muted(true).expect("mute");
        player.set_volume(0.35).expect("volume");
        player.play().expect("play");
        let first = wait(&mut *player, |s| s.playing && s.frame.is_some());
        let frame = first.frame.expect("video frame");
        assert_eq!((frame.width, frame.height), (320, 180));
        assert_eq!(frame.rgba.len(), 320 * 180 * 4);
        player
    }

    fn controls(&self) {
        let mut player = self.open();
        let p = &mut *player;
        let active = wait(p, |s| s.position_ms > 100 && s.duration_ms.is_some());
        assert!(
            active
                .duration_ms
                .is_some_and(|ms| (1900..=2150).contains(&ms))
        );
        p.pause().expect("pause");
        wait(p, |s| !s.playing);
        // Exercise the system rate API without requiring support for a particular codec.
        // A rejected rate must leave the paused session usable.
        for speed in [0.5, 0.75, 1., 1.25, 1.5, 2., 3., 1.] {
            let accepted = p.set_rate(speed);
            let snapshot = p.poll().expect("changing the rate must not fail playback");
            eprintln!(
                "Requested {speed}x, accepted by backend {accepted}, rejected by player {}",
                snapshot.rate_rejected.is_some()
            );
        }
        p.seek(550).expect("seek");
        p.seek(1250).expect("scrub");
        wait(p, |s| {
            !s.playing && s.frame.is_some() && s.position_ms.abs_diff(1250) < 120
        });
        p.set_muted(false).expect("unmute");
        p.set_volume(0.1).expect("volume");
        p.set_looping(true).expect("loop");
        p.play().expect("resume");
        wait(p, |s| s.playing && s.position_ms > 1600);
        wait(p, |s| {
            s.playing && !s.ended && s.position_ms < 800 && s.frame.is_some()
        });
        p.set_looping(false).expect("stop looping");
        p.seek(1700).expect("seek near end");
        wait(p, |s| s.ended && !s.playing);
        p.play().expect("replay");
        wait(p, |s| {
            s.playing && !s.ended && s.position_ms < 800 && s.frame.is_some()
        });
    }
}

fn wait(player: &mut dyn VideoBackend, ready: impl Fn(&VideoSnapshot) -> bool) -> VideoSnapshot {
    let start = Instant::now();
    loop {
        let state = player.poll().expect("poll player");
        if ready(&state) {
            return state;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out at {} ms, playing={}, ended={}",
            state.position_ms,
            state.playing,
            state.ended
        );
        sleep(Duration::from_millis(8));
    }
}

#[cfg(target_os = "linux")]
fn resources() -> String {
    let status = fs::read_to_string("/proc/self/status").expect("status");
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .expect("field")
            .trim()
    };
    format!(
        "fds={} threads={} rss={}",
        fs::read_dir("/proc/self/fd").expect("fd").count(),
        field("Threads:"),
        field("VmRSS:")
    )
}

#[cfg(windows)]
fn resources() -> String {
    let cmd = format!(
        "$p=Get-Process -Id {}; 'handles='+$p.HandleCount+' threads='+$p.Threads.Count+' rss='+$p.WorkingSet64",
        std::process::id()
    );
    let sample = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &cmd])
        .output()
        .expect("process counters");
    assert!(sample.status.success());
    String::from_utf8_lossy(&sample.stdout).trim().to_owned()
}

#[cfg(target_os = "macos")]
fn resources() -> String {
    let pid = std::process::id().to_string();
    let lines = |program: &str, args: &[&str]| {
        let sample = std::process::Command::new(program)
            .args(args)
            .output()
            .expect("process counters");
        assert!(sample.status.success());
        String::from_utf8_lossy(&sample.stdout).into_owned()
    };
    let fds = lines("lsof", &["-nP", "-a", "-p", &pid, "-Ff"])
        .lines()
        .filter(|line| {
            line.strip_prefix('f')
                .is_some_and(|fd| fd.starts_with(|c: char| c.is_ascii_digit()))
        })
        .count();
    let threads = lines("ps", &["-M", "-p", &pid]).lines().skip(1).count();
    let rss = lines("ps", &["-o", "rss=", "-p", &pid]);
    format!("fds={fds} threads={threads} rss={} KiB", rss.trim())
}

fn check() {
    #[cfg(target_os = "linux")]
    albumen_platform_linux::memory::return_large_blocks();
    let dir = PathBuf::from(std::env::var_os("ALBUMEN_SYNTHETIC").expect("set ALBUMEN_SYNTHETIC"));
    assert!(dir.is_absolute());
    let mut clips = Vec::new();
    for name in ["h264.mp4", "h265.mp4", "live.mov", "motion.jpg"] {
        let path = dir.join(name);
        let range = match name {
            "live.mov" => {
                let mut file = fs::File::open(&path).expect("Live sidecar");
                assert!(movie_identifier(&mut file).is_some());
                None
            }
            "motion.jpg" => {
                let bytes = fs::read(&path).expect("Motion Photo");
                let marker = b"http://ns.adobe.com/xap/1.0/\0";
                let at = bytes
                    .windows(marker.len())
                    .position(|v| v == marker)
                    .expect("XMP");
                let len = u16::from_be_bytes([bytes[at - 2], bytes[at - 1]]) as usize;
                let xmp = &bytes[at + marker.len()..at + len - 2];
                Some(embedded_clip(&bytes, ImageFormat::Jpeg, Some(xmp)).expect("embedded clip"))
            }
            _ => None,
        };
        let clip = Clip { path, range };
        clip.controls();
        eprintln!("{name} controls OK");
        clips.push(clip);
    }
    // Warm codec pools before sampling. Switch between active streams
    // without pausing or muting, just as on navigation.
    for i in 0..8 {
        drop(clips[i % clips.len()].open());
    }
    sleep(Duration::from_millis(500));
    eprintln!("warm {}", resources());
    let mut worst = Duration::ZERO;
    for i in 1..=50 {
        let mut player = clips[(i - 1) % clips.len()].open();
        player.set_muted(false).expect("unmute");
        wait(&mut *player, |s| s.playing && s.position_ms > 40);
        let now = Instant::now();
        drop(player);
        worst = worst.max(now.elapsed());
        if i % 10 == 0 {
            sleep(Duration::from_millis(500));
            eprintln!("{i} closes {}", resources());
        }
    }
    eprintln!("max drop {worst:?} (caller time only)");
}

fn main() {
    #[cfg(not(target_os = "macos"))]
    check();
    #[cfg(target_os = "macos")]
    {
        std::thread::spawn(|| {
            let success = std::panic::catch_unwind(check).is_ok();
            std::process::exit(i32::from(!success));
        });
        albumen_platform_mac::playback::run_main_loop();
    }
}
