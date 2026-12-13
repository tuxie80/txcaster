use std::fs;
use std::path::{Path, PathBuf};

use super::types::VIDEO_EXTS;

/// Natural alphanumeric comparator so `S01E2.mp4` sorts before `S01E10.mp4`.
pub(super) fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(&ca), Some(&cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(&c) = ia.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut nb = String::new();
                while let Some(&c) = ib.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        ib.next();
                    } else {
                        break;
                    }
                }
                let va = na.trim_start_matches('0');
                let vb = nb.trim_start_matches('0');
                let ord = va.len().cmp(&vb.len()).then_with(|| va.cmp(vb));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(&ca), Some(&cb)) => {
                let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
                ia.next();
                ib.next();
            }
        }
    }
}

pub(super) fn list_sorted_videos_in_dir(dir: &Path) -> Vec<PathBuf> {
    let mut vids: Vec<PathBuf> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|de| de.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| VIDEO_EXTS.iter().any(|ext| e.eq_ignore_ascii_case(ext)))
                    .unwrap_or(false)
        })
        .collect();
    vids.sort_by(|a, b| {
        let na = a.file_name().unwrap_or_default().to_string_lossy();
        let nb = b.file_name().unwrap_or_default().to_string_lossy();
        natural_cmp(&na, &nb)
    });
    vids
}

pub(super) fn find_adjacent_video(current: &Path, step: isize) -> Option<PathBuf> {
    let raw_dir = current.parent()?;
    let dir = if raw_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        raw_dir
    };
    let cur_name = current.file_name()?;
    let vids = list_sorted_videos_in_dir(dir);
    let idx = vids.iter().position(|p| {
        if p == current {
            return true;
        }
        match p.file_name() {
            Some(name) => {
                #[cfg(any(target_os = "windows", target_os = "macos"))]
                {
                    name.to_string_lossy()
                        .eq_ignore_ascii_case(&cur_name.to_string_lossy())
                }
                #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                {
                    name == cur_name
                }
            }
            None => false,
        }
    })?;
    let target = idx as isize + step;
    if target >= 0 && (target as usize) < vids.len() {
        Some(vids[target as usize].clone())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_natural_sort_episode_order() {
        let mut list = vec!["Show_S01E10.mp4", "Show_S01E2.mp4", "Show_S01E1.mp4"];
        list.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(list, vec!["Show_S01E1.mp4", "Show_S01E2.mp4", "Show_S01E10.mp4"]);
    }

    #[test]
    fn test_find_adjacent_video_matches_by_filename() {
        let dir = std::env::temp_dir().join(format!("txcaster_adj_{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let e1 = dir.join("Show_S01E1.mp4");
        let e2 = dir.join("Show_S01E2.mp4");
        let e10 = dir.join("Show_S01E10.mp4");
        fs::write(&e1, b"x").unwrap();
        fs::write(&e2, b"x").unwrap();
        fs::write(&e10, b"x").unwrap();

        assert_eq!(find_adjacent_video(&e1, 1).as_deref(), Some(e2.as_path()));
        assert_eq!(find_adjacent_video(&e2, 1).as_deref(), Some(e10.as_path()));
        assert_eq!(find_adjacent_video(&e10, -1).as_deref(), Some(e2.as_path()));
        assert_eq!(find_adjacent_video(&e1, -1), None);
        assert_eq!(find_adjacent_video(&e10, 1), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
