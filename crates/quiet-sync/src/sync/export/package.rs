//! A bounded ZIP writer pulls at most one blob or one chunk at a time.

use std::{
    collections::{BTreeMap, HashSet},
    io::{BufWriter, Write},
};

use chrono::{DateTime, Datelike, Timelike};
use tokio::runtime::Handle;
use zip::{
    ZipWriter,
    write::{SimpleFileOptions, StreamWriter},
};

use super::*;
use crate::{
    db::models::ExportRoot,
    sync::{
        graph::{self, File},
        model::{self, Kind},
        objects,
    },
};

pub(super) async fn build(
    s: &SyncService,
    job: &Export,
    key: &ObjectKey,
    mut roots: Vec<ExportRoot>,
) -> Result<(i64, i64)> {
    let mut output = s
        .store
        .archive_writer(key, s.config.data.max_export_size)
        .await?;
    let s = s.clone();
    let user = job.user_id.clone();
    let key = key.clone();
    let history = job.history;
    let offset = job.tz_offset.unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let runtime = Handle::current();
        let mut zip = ZipWriter::new_stream(BufWriter::with_capacity(
            128 << 10,
            &mut output as &mut dyn Write,
        ));
        roots.sort_unstable_by(|a, b| a.library_id.cmp(&b.library_id).then(a.seq.cmp(&b.seq)));
        let mut names = Names::default();
        let mut files = 0;
        let result = (|| {
            for group in roots.chunk_by(|a, b| a.library_id == b.library_id) {
                let base = names.reserve("", &group[0].library_name, true)?;
                zip.add_directory(&base, SimpleFileOptions::default())
                    .map_err(zip_error)?;
                let mut previous = BTreeMap::new();
                let mut modified = zip::DateTime::default();
                for root in group {
                    if s.stop.has_changed().unwrap_or(true) {
                        return Err(Error::Unavailable);
                    }
                    let snap =
                        runtime.block_on(graph::snapshot(&s, &user, root.commit_sha.as_deref()))?;
                    let time = snap.commit.as_ref().map_or(0, |c| c.time);
                    let local = DateTime::from_timestamp_millis(
                        time.saturating_add(i64::from(offset) * 60_000),
                    );
                    modified = local.and_then(zip_time).unwrap_or_default();
                    if history {
                        let stamp = local
                            .map(|d| d.format("%Y-%m-%d %H%M%S").to_string())
                            .unwrap_or_else(|| format!("v{}", root.seq));
                        for (path, file) in &snap.files {
                            if previous.get(path) == Some(file) {
                                continue;
                            }
                            let name =
                                names.file(&format!("{base} (history)"), path, Some(&stamp))?;
                            add(&mut zip, &s, &user, &name, file, modified)?;
                            files += 1;
                        }
                    }
                    previous = snap.files;
                }
                for (path, file) in previous {
                    let name = names.file(&base, &path, None)?;
                    add(&mut zip, &s, &user, &name, &file, modified)?;
                    files += 1;
                }
            }
            zip.finish()
                .map_err(zip_error)?
                .into_inner()
                .flush()
                .map_err(|_| Error::Unavailable)
        })();
        if let Err(error) = result {
            runtime.block_on(output.abort());
            return Err(if output.exceeded {
                Error::TooLarge
            } else {
                error
            });
        }
        let bytes = runtime.block_on(output.finish(&s.store, &key))?;
        Ok((bytes, files))
    })
    .await
    .map_err(|_| Error::Internal)?
}

// ZIP timestamps are local wall times, with a narrower year range than the protocol's milliseconds.
fn zip_time(d: DateTime<chrono::Utc>) -> Option<zip::DateTime> {
    zip::DateTime::from_date_and_time(
        d.year().try_into().ok()?,
        d.month() as u8,
        d.day() as u8,
        d.hour() as u8,
        d.minute() as u8,
        d.second() as u8,
    )
    .ok()
}

fn zip_error(error: zip::result::ZipError) -> Error {
    match error {
        zip::result::ZipError::Io(_) => Error::Unavailable,
        _ => Error::Invalid,
    }
}

type Archive<'a> = ZipWriter<StreamWriter<BufWriter<&'a mut dyn Write>>>;

fn add(
    zip: &mut Archive<'_>,
    s: &SyncService,
    user: &str,
    path: &str,
    file: &File,
    modified: zip::DateTime,
) -> Result<()> {
    zip.start_file(
        path,
        SimpleFileOptions::default().last_modified_time(modified),
    )
    .map_err(zip_error)?;
    let read = |id: &str, kind| {
        if s.stop.has_changed().unwrap_or(true) {
            return Err(Error::Unavailable);
        }
        Handle::current()
            .block_on(objects::read(s, user, id))?
            .filter(|frame| frame.kind == kind)
            .ok_or(Error::Unavailable)
    };
    let ids = match &file.chunks {
        Some(id) => model::chunks(&read(id, Kind::Chunks)?.body)?.chunks,
        None => vec![file.sha.clone()],
    };
    for id in ids {
        zip.write_all(&read(&id, Kind::Blob)?.body)
            .map_err(|_| Error::Unavailable)?;
    }
    Ok(())
}

// Reserve names case-insensitively, including history siblings and directories whose spelling changed on sanitization.
#[derive(Default)]
struct Names {
    used: HashSet<String>,
    directories: HashMap<(String, String), String>,
}

impl Names {
    fn reserve(&mut self, parent: &str, raw: &str, library: bool) -> Result<String> {
        let base = component(raw);
        let (stem, extension) = match base.rfind('.') {
            Some(dot) if !library && dot > 0 && base.len() - dot <= 32 => base.split_at(dot),
            _ => (base.as_str(), ""),
        };
        for n in 1.. {
            let suffix = if n == 1 {
                String::new()
            } else {
                format!(" ({n})")
            };
            let limit = if library { 245 } else { 255 } - suffix.len() - extension.len();
            let stem = &stem[..stem.floor_char_boundary(limit)];
            let name = format!("{parent}{stem}{suffix}{extension}");
            if name.len() > u16::MAX as usize - 12 {
                return Err(Error::TooLarge);
            }
            let folded = name.to_lowercase();
            let history = format!("{folded} (history)");
            if self.used.contains(&folded) || (library && self.used.contains(&history)) {
                continue;
            }
            self.used.insert(folded);
            if library {
                self.used.insert(history);
            }
            return Ok(name);
        }
        Err(Error::TooLarge)
    }

    fn file(&mut self, root: &str, path: &str, stamp: Option<&str>) -> Result<String> {
        let mut prefix = format!("{root}/");
        let mut parts = path.split('/');
        let file = parts.next_back().ok_or(Error::Invalid)?;
        for part in parts {
            let key = (prefix.clone(), part.to_owned());
            if let Some(dir) = self.directories.get(&key) {
                prefix = dir.clone();
            } else {
                prefix = format!("{}/", self.reserve(&prefix, part, false)?);
                self.directories.insert(key, prefix.clone());
            }
        }
        if let Some(stamp) = stamp {
            let name = match file.rsplit_once('.') {
                Some((base, ext)) if !base.is_empty() => format!("{base} ({stamp}).{ext}"),
                _ => format!("{file} ({stamp})"),
            };
            self.reserve(&prefix, &name, false)
        } else {
            self.reserve(&prefix, file, false)
        }
    }
}

fn component(input: &str) -> String {
    let name = input.replace(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c), "_");
    let name = name.trim_end_matches([' ', '.']);
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if name.is_empty() {
        "Untitled".to_owned()
    } else if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            base.strip_prefix(prefix)
                .is_some_and(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_digit())
        })
    {
        format!("_{name}")
    } else {
        name.to_owned()
    }
}
