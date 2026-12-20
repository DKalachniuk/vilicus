//! Small hourly files. Only the current hour and the hour crossing the retention cutoff
//! need rewriting. Each window process has its own file, including across logon sessions.
use super::Sample;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use vilicus_protocol::performance::REPORTED_FRAMES;

const HOUR: u64 = 3_600_000;
pub(super) const DAY: u64 = 24 * HOUR;

fn files(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut files = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let Some((hour, pid)) = name
            .to_str()
            .and_then(|n| n.strip_prefix("ui-v1-")?.strip_suffix(".json"))
            .and_then(|n| n.split_once('-'))
        else {
            continue;
        };
        if let (Ok(hour), Ok(_)) = (hour.parse::<u64>(), pid.parse::<u32>())
            && item.file_type()?.is_file()
        {
            files.push((hour, item.path()));
        }
    }
    Ok(files)
}

fn read(path: &Path) -> io::Result<Vec<Sample>> {
    serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
}

fn replace(path: &Path, samples: &[Sample]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(&serde_json::to_vec(samples)?)?;
    tmp.persist(path)?;
    Ok(())
}

pub(super) fn save(dir: &Path, sample: &Sample) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!(
        "ui-v1-{}-{}.json",
        sample.end_ms / HOUR,
        std::process::id()
    ));
    let mut hour = match read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        other => other?,
    };
    hour.push(sample.clone());
    replace(&path, &hour)
}

pub(super) fn prune(dir: &Path, now: u64) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let cutoff = now.saturating_sub(DAY);
    let mut result = Ok(());
    for (hour, path) in files(dir)? {
        let change = match hour.cmp(&(cutoff / HOUR)) {
            std::cmp::Ordering::Less => fs::remove_file(path),
            std::cmp::Ordering::Equal => trim(&path, cutoff),
            std::cmp::Ordering::Greater => continue,
        };
        // Another window may already have expired this file.
        if let Err(e) = change
            && e.kind() != io::ErrorKind::NotFound
        {
            result = Err(e);
        }
    }
    result
}

fn trim(path: &Path, cutoff: u64) -> io::Result<()> {
    let mut rows = read(path)?;
    let before = rows.len();
    rows.retain(|r| r.end_ms >= cutoff);
    if rows.is_empty() {
        fs::remove_file(path)
    } else if rows.len() < before {
        replace(path, &rows)
    } else {
        Ok(())
    }
}

pub(super) fn history(dir: &Path, now: u64) -> io::Result<(Vec<Sample>, usize)> {
    let cutoff = now.saturating_sub(DAY);
    let mut rows = Vec::new();
    let mut unreadable = 0;
    for (hour, path) in files(dir)? {
        if (cutoff / HOUR..=now / HOUR).contains(&hour) {
            match read(&path) {
                Ok(file) => rows.extend(
                    file.into_iter()
                        .filter(|r| (cutoff..=now).contains(&r.end_ms))
                        .map(|mut sample| {
                            // Keep the full hour on disk. A sixth-place frame in this
                            // interval can never be in the report's five slowest frames.
                            let frames = &mut sample.foreground_frames;
                            if frames.len() > REPORTED_FRAMES {
                                frames.select_nth_unstable_by_key(REPORTED_FRAMES, |f| {
                                    std::cmp::Reverse((f.ui_us, f.end_ms))
                                });
                                frames.truncate(REPORTED_FRAMES);
                                frames.shrink_to_fit();
                            }
                            sample
                        }),
                ),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(_) => unreadable += 1,
            }
        }
    }
    Ok((rows, unreadable))
}
