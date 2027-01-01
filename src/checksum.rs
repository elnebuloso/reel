//! The checksum of a film's content, which `reel check --level bitrot` compares without decoding.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use xxhash_rust::xxh3::Xxh3Default;

use crate::copies;
use crate::verify::Stop;

/// 128-bit xxh3: one core hashes faster than a disk reads, and bitrot is no adversary that a
/// cryptographic hash would have to stand up to.
pub const ALGORITHM: &str = "xxh3-128";

/// The checksum of the whole file, read rather than mapped: a sector the disk cannot read is an
/// error here, where under a map it would end the process. Given up like `until` once Ctrl-C or
/// SIGTERM came.
pub fn of(path: &Path) -> io::Result<String> {
    until(path, &copies::interrupted, &AtomicU64::new(0))
}

/// `of`, given up as soon as `stop` says so, with an error of kind `Interrupted`. Adds each
/// chunk read to `read`, for a display to tell how far it got.
pub fn until(path: &Path, stop: &Stop, read: &AtomicU64) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Xxh3Default::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match file.read(&mut buffer) {
            Ok(0) => return Ok(format!("{:032x}", hasher.digest128())),
            Ok(count) => {
                hasher.update(&buffer[..count]);
                read.fetch_add(count as u64, Ordering::Relaxed);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Two checksums from one read: the file as it would be cut to `length` with `patches` written
/// over it, and the file as it is. Given up like `of`.
pub fn of_both(
    path: &Path,
    length: u64,
    patches: &[(u64, Vec<u8>)],
) -> io::Result<(String, String)> {
    let mut file = File::open(path)?;
    let (mut before, mut now) = (Xxh3Default::new(), Xxh3Default::new());
    let mut buffer = vec![0; 1 << 20];
    let mut at = 0u64;
    loop {
        if copies::interrupted() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = &mut buffer[..read];
        now.update(chunk);
        let end = at + read as u64;
        if at < length {
            for (start, was) in patches {
                let stop = start + was.len() as u64;
                if *start < end && stop > at {
                    let (from, to) = ((*start).max(at), stop.min(end));
                    let source = &was[(from - start) as usize..(to - start) as usize];
                    chunk[(from - at) as usize..(to - at) as usize].copy_from_slice(source);
                }
            }
            before.update(&chunk[..(length.min(end) - at) as usize]);
        }
        at = end;
    }
    let shown = |hasher: Xxh3Default| format!("{:032x}", hasher.digest128());
    Ok((shown(before), shown(now)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_of_a_film_stays_what_it_was_when_it_was_written_down() {
        let film = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/one-second.mp4");
        let bytes = std::fs::read(film).unwrap();

        let sum = of(Path::new(film)).unwrap();

        assert_eq!(sum, format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&bytes)));
        assert_eq!(sum, "4ade394805b042735f364c6e103ba288");
    }

    #[test]
    fn a_checksum_counts_every_byte_it_reads() {
        let film = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/one-second.mp4");
        let read = AtomicU64::new(0);

        until(Path::new(film), &|| false, &read).unwrap();

        assert_eq!(read.into_inner(), std::fs::metadata(film).unwrap().len());
    }

    #[test]
    fn a_checksum_given_up_is_an_interruption() {
        let film = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/one-second.mp4");

        let given_up = until(Path::new(film), &|| true, &AtomicU64::new(0));

        assert_eq!(given_up.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn the_checksum_before_a_change_comes_through_a_patch_across_two_reads() {
        let root = crate::collection::tests::scratch("checksum_both");
        let path = root.join("video file");
        let before: Vec<u8> = (0..3u32 << 20).map(|at| (at % 251) as u8).collect();
        let mut after = before.clone();
        let at = (1 << 20) - 3;
        after[at..at + 6].copy_from_slice(b"change");
        after.extend(b"appended");
        std::fs::write(&path, &after).unwrap();

        let patch = (at as u64, before[at..at + 6].to_vec());
        let (was, now) = of_both(&path, before.len() as u64, &[patch]).unwrap();

        assert_eq!(
            was,
            format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&before))
        );
        assert_eq!(now, of(&path).unwrap());
    }
}
