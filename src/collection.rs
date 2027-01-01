use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// What a copy is called while it is being written; a run killed outright leaves one behind,
/// and the name lets the walk tell it from a film.
pub const PARTIAL: &str = ".partial";

/// The empty file that stops the walk: its folder and everything below it are not part of the
/// collection. A leading dot keeps nothing out.
pub const IGNORE: &str = ".reelignore";

/// `--ext` values as the walk compares them: lower case with one leading dot.
pub fn wanted_extensions(extensions: &[String]) -> HashSet<String> {
    extensions
        .iter()
        .map(|extension| format!(".{}", extension.to_lowercase().trim_start_matches('.')))
        .collect()
}

/// Every file below the root, without entering a folder that carries the marker; only those found
/// so far once Ctrl-C or SIGTERM came.
pub fn walk(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        if crate::copies::interrupted() {
            break;
        }
        // Like `os.walk`: a folder that cannot be listed is passed over in silence.
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        let mut files = Vec::new();
        let mut subfolders = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if path.is_dir() {
                // A link to a folder is neither entered nor a file, as with `os.walk`; reel's own
                // folder holds no film of the collection, the old originals of repairs included.
                if !kind.is_symlink() && entry.file_name() != crate::config::FOLDER {
                    subfolders.push(path);
                }
            } else {
                files.push(path);
            }
        }
        if files
            .iter()
            .any(|file| file.file_name() == Some(IGNORE.as_ref()))
        {
            continue;
        }
        found.extend(files);
        folders.extend(subfolders);
    }
    found
}

/// Python's `PurePath.suffix`: the last dot-part, but not a leading dot and not a trailing one.
fn suffix(name: &str) -> &str {
    match name.rfind('.') {
        Some(at) if at > 0 && at < name.len() - 1 => &name[at..],
        _ => "",
    }
}

fn name_of(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
}

/// Ours is decided by the name: `film.mp4.reel` belongs to us, `notes.reel` does not.
pub fn is_sidecar(candidate: &Path, extensions: &HashSet<String>) -> bool {
    let name = name_of(candidate);
    let own = suffix(name);
    own == ".reel" && extensions.contains(&suffix(&name[..name.len() - own.len()]).to_lowercase())
}

pub fn is_video(candidate: &Path, extensions: &HashSet<String>) -> bool {
    let name = name_of(candidate);
    let partial = !name.ends_with('.')
        && name
            .trim_start_matches('.')
            .split('.')
            .skip(1)
            .any(|part| format!(".{part}") == PARTIAL);
    extensions.contains(&suffix(name).to_lowercase()) && !partial && candidate.is_file()
}

/// Every sidecar of ours below the root, whether its video is still there or not.
pub fn find_sidecars(root: &Path, extensions: &HashSet<String>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = walk(root)
        .into_iter()
        .filter(|candidate| is_sidecar(candidate, extensions))
        .collect();
    found.sort();
    found
}

/// The folders reel's copies wait in. A copy is no film of the collection: whoever wants it
/// finds it beside its film.
const WAITING: [&str; 2] = [crate::chapters::FOLDER, crate::repair::FOLDER];

/// Every film below the root, without the copies waiting beside them.
pub fn find_videos(root: &Path, extensions: &HashSet<String>) -> Vec<PathBuf> {
    let waiting = |candidate: &Path| {
        candidate
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|folder| WAITING.iter().any(|name| folder == *name))
    };
    let mut found: Vec<PathBuf> = walk(root)
        .into_iter()
        .filter(|candidate| is_video(candidate, extensions) && !waiting(candidate))
        .collect();
    found.sort();
    found
}

/// The folder a path stands for: itself, or the one a named file lies in.
pub fn folder_of(path: &Path) -> &Path {
    if path.is_file() {
        path.parent().unwrap_or(Path::new(""))
    } else {
        path
    }
}

/// Everything below a directory, or the one file that was named, even inside a marked folder.
pub fn videos_at(path: &Path, extensions: &HashSet<String>) -> Vec<PathBuf> {
    if path.is_file() {
        vec![path.to_path_buf()]
    } else {
        find_videos(path, extensions)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A fresh empty folder for one test of this run.
    pub fn scratch(test: &str) -> PathBuf {
        let folder = std::env::temp_dir()
            .join(format!("reel-test-{}", std::process::id()))
            .join(test);
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn make(root: &Path, names: &[&str]) {
        for name in names {
            let entry = root.join(name);
            fs::create_dir_all(entry.parent().unwrap()).unwrap();
            fs::write(entry, "").unwrap();
        }
    }

    fn mp4() -> HashSet<String> {
        wanted_extensions(&["mp4".to_string()])
    }

    #[test]
    fn extensions_are_lower_case_with_one_dot() {
        let wanted = wanted_extensions(&["MKV".to_string(), ".ts".to_string(), "mp4".to_string()]);

        assert_eq!(
            wanted,
            HashSet::from([".mkv".to_string(), ".ts".to_string(), ".mp4".to_string()])
        );
    }

    #[test]
    fn a_folder_with_a_dot_is_walked_like_any_other() {
        let root = scratch("dot_folder");
        make(
            &root,
            &[".inbox/fresh.mp4", ".inbox/deeper/fresh.mp4", "Filme/a.mp4"],
        );

        assert_eq!(
            find_videos(&root, &mp4()),
            vec![
                root.join(".inbox/deeper/fresh.mp4"),
                root.join(".inbox/fresh.mp4"),
                root.join("Filme/a.mp4"),
            ]
        );
    }

    #[test]
    fn copies_waiting_in_the_folders_of_reel_are_no_films() {
        let root = scratch("waiting_folders");
        make(
            &root,
            &[
                "a.mp4",
                ".chapters/a.mp4",
                "Film/.repair/b.mp4",
                "Film/b.mp4",
            ],
        );

        assert_eq!(
            find_videos(&root, &mp4()),
            vec![root.join("Film/b.mp4"), root.join("a.mp4")]
        );
    }

    #[test]
    fn a_film_whose_own_name_starts_with_a_dot_is_found() {
        let root = scratch("dot_film");
        make(&root, &[".half-copied.mp4"]);

        assert_eq!(
            find_videos(&root, &mp4()),
            vec![root.join(".half-copied.mp4")]
        );
    }

    #[test]
    fn a_marked_folder_is_left_alone_with_everything_below_it() {
        let root = scratch("marked");
        make(
            &root,
            &[
                "Filme/a.mp4",
                "Filme/a.mp4.reel",
                "Weg/.reelignore",
                "Weg/b.mp4",
                "Weg/b.mp4.reel",
                "Weg/tiefer/c.mp4",
            ],
        );

        assert_eq!(find_videos(&root, &mp4()), vec![root.join("Filme/a.mp4")]);
        assert_eq!(
            find_sidecars(&root, &mp4()),
            vec![root.join("Filme/a.mp4.reel")]
        );
    }

    #[test]
    fn the_marker_in_the_root_leaves_the_whole_collection_alone() {
        let root = scratch("marked_root");
        make(&root, &[".reelignore", "Filme/a.mp4"]);

        assert_eq!(find_videos(&root, &mp4()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_named_file_is_taken_out_of_a_marked_folder_too() {
        let root = scratch("named_in_marked");
        make(&root, &["Weg/.reelignore", "Weg/b.mp4"]);

        assert_eq!(
            videos_at(&root.join("Weg/b.mp4"), &mp4()),
            vec![root.join("Weg/b.mp4")]
        );
    }

    #[test]
    fn a_marked_folder_given_as_the_root_stays_marked() {
        let root = scratch("marked_as_root");
        make(&root, &["Weg/.reelignore", "Weg/b.mp4"]);

        assert_eq!(videos_at(&root.join("Weg"), &mp4()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_directory_that_looks_like_a_film_is_not_one() {
        let root = scratch("dir_film");
        fs::create_dir_all(root.join("a.mp4")).unwrap();

        assert_eq!(find_videos(&root, &mp4()), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_copy_being_written_is_not_a_film() {
        let root = scratch("partial");
        make(&root, &["a.partial.mp4", "b.mp4"]);

        assert_eq!(find_videos(&root, &mp4()), vec![root.join("b.mp4")]);
    }

    #[test]
    fn the_extension_is_matched_without_regard_to_case() {
        let root = scratch("case");
        make(
            &root,
            &["A.MP4", "A.MP4.reel", "b.mkv", "notes.reel", "a.mp4.REEL"],
        );

        assert_eq!(find_videos(&root, &mp4()), vec![root.join("A.MP4")]);
        assert_eq!(find_sidecars(&root, &mp4()), vec![root.join("A.MP4.reel")]);
    }

    #[test]
    fn paths_sort_by_their_parts_like_python() {
        let root = scratch("sort");
        make(&root, &["a-b.mp4", "a/b.mp4"]);

        assert_eq!(
            find_videos(&root, &mp4()),
            vec![root.join("a/b.mp4"), root.join("a-b.mp4")]
        );
    }
}
