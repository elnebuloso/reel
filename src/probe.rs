//! `probe` for every container reel reads. The first bytes of the file choose the demuxer; its
//! name does not, so a transport stream called `.mp4` is read as what it is.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::mp4::{self, Failed, Probe};
use crate::{mkv, ts};

/// What an ASF file, and so a WMV, starts with: the GUID of its header object.
const ASF: [u8; 16] = [
    0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C,
];

/// The container behind the first bytes of the file, named as ffmpeg names its demuxer; `None`
/// for anything else, which is left to the MP4 reader and its complaint. For `avi` and `asf`
/// reel has no reader, see `unread`.
pub fn container(path: &Path) -> Option<&'static str> {
    let mut head = [0u8; 1024];
    let mut file = File::open(path).ok()?;
    let mut read = 0;
    while read < head.len() {
        match file.read(&mut head[read..]) {
            Ok(0) | Err(_) => break,
            Ok(count) => read += count,
        }
    }
    let head = &head[..read];
    if mkv::sniff(head) {
        Some("matroska")
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"AVI ") {
        Some("avi")
    } else if head.starts_with(&ASF) {
        Some("asf")
    } else if ts::sniff(head).is_some() {
        Some("mpegts")
    } else {
        None
    }
}

/// The container of this film where reel knows it but has no reader for it.
pub fn unread(path: &Path) -> Option<&'static str> {
    container(path).filter(|name| matches!(*name, "avi" | "asf"))
}

pub fn probe(path: &Path) -> Result<Probe, Failed> {
    match container(path) {
        Some(name @ ("avi" | "asf")) => {
            Err(Failed(format!("reel cannot read the container ({name})")))
        }
        Some("matroska") => mkv::probe(path),
        Some("mpegts") => ts::probe(path),
        _ => mp4::probe(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_content_chooses_the_demuxer_and_the_name_does_not() {
        let data = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");
        let folder = std::env::temp_dir().join(format!("reel-probe-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for (film, name) in [
            ("fifth-of-a-second-with-sound.ts", "a.mp4"),
            ("one-second-of-motion.mkv", "b.ts"),
            ("one-second.mp4", "c.mkv"),
        ] {
            let renamed = folder.join(name);
            std::fs::copy(format!("{data}/{film}"), &renamed).unwrap();
            let expected = probe(Path::new(&format!("{data}/{film}"))).unwrap();
            assert_eq!(probe(&renamed), Ok(expected), "{film} as {name}");
        }
        assert_eq!(container(&folder.join("a.mp4")), Some("mpegts"));
        assert_eq!(container(&folder.join("b.ts")), Some("matroska"));
        assert_eq!(container(&folder.join("c.mkv")), None);
        for (film, name) in [("one-second.avi", "avi"), ("one-second.wmv", "asf")] {
            let renamed = folder.join("d.mp4");
            std::fs::copy(format!("{data}/{film}"), &renamed).unwrap();
            assert_eq!(unread(&renamed), Some(name));
        }
        assert_eq!(unread(&folder.join("a.mp4")), None);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    // The clips `make bench` makes; run with
    // `cargo test --release --locked -- --ignored testfile`.
    #[test]
    #[ignore]
    fn testfile_in_matroska_and_mpegts_probes_as_ffprobe_measured_it_within_the_time_budget() {
        for name in ["clip-h264.mkv", "clip-h264.ts"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(".tmp/bbb")
                .join(name);
            // ffprobe: duration=5.095000 in both
            assert_eq!(
                probe(&path),
                Ok(Probe {
                    duration: Some(5),
                    picture: Some((Some("h264"), Some(1280), Some(720))),
                    audio: 1,
                    subtitles: 0,
                    chapters: 0,
                }),
                "{name}"
            );
            let mut times: Vec<_> = (0..50)
                .map(|_| {
                    let started = std::time::Instant::now();
                    probe(&path).unwrap();
                    started.elapsed()
                })
                .collect();
            times.sort();
            let median = times[times.len() / 2];
            println!("probe of {name}: median {median:?}, best {:?}", times[0]);
            assert!(median.as_micros() <= 1_600, "{name}: median {median:?}");
        }
    }
}
