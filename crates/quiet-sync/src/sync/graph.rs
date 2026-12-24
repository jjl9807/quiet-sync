//! Validate published objects under the user's GC read lock, before opening a write transaction.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use sha1::Digest;

use super::{
    Error, Result, SyncService,
    model::{self, CHUNK_SIZE, Chunks, Commit, Entry, Frame, Kind},
    objects,
};

const MAX_TREES: usize = 400;
const MAX_CHANGES: usize = 2_000;
const MAX_INLINE: usize = 1 << 20;
// Shared subtrees can expand exponentially. Charge every visit for encoded metadata and repeated path prefixes. A publication fails with TooLarge, while a diff may fall back to the client's tree walk.
const MAX_EXPANDED: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct File {
    pub(super) sha: String,
    pub(super) size: i64,
    pub(super) chunks: Option<String>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub(super) commit: Option<Commit>,
    pub(super) files: BTreeMap<String, File>,
    pub(super) objects: HashSet<String>,
}

#[derive(Default)]
pub(super) struct Diff {
    pub(super) before: BTreeMap<String, File>,
    pub(super) after: BTreeMap<String, File>,
    pub(super) inline: Vec<Frame>,
    paths: usize,
}

struct Reader<'a> {
    service: &'a SyncService,
    user: &'a str,
    trees: HashMap<String, (Arc<[Entry]>, usize)>,
    manifests: HashMap<String, (Chunks, usize)>,
    blobs: HashMap<String, i64>,
    remaining: usize,
    missing: Vec<String>,
}

impl<'a> Reader<'a> {
    fn new(service: &'a SyncService, user: &'a str) -> Self {
        Self {
            service,
            user,
            trees: HashMap::new(),
            manifests: HashMap::new(),
            blobs: HashMap::new(),
            remaining: MAX_EXPANDED,
            missing: vec![],
        }
    }

    fn charge(&mut self, amount: usize) -> Result<()> {
        self.remaining = self.remaining.checked_sub(amount).ok_or(Error::TooLarge)?;
        Ok(())
    }

    fn missing(&mut self, id: &str) -> Result<()> {
        if !self.missing.iter().any(|s| s == id) {
            self.missing.push(id.to_owned());
        }
        if self.missing.len() >= 100 {
            return Err(Error::Missing(std::mem::take(&mut self.missing)));
        }
        Ok(())
    }

    async fn get(&mut self, id: &str, kind: Kind) -> Result<Option<Frame>> {
        if self.missing.iter().any(|missing| missing == id) {
            return Ok(None);
        }
        match objects::read(self.service, self.user, id).await? {
            Some(f) if f.kind == kind => Ok(Some(f)),
            Some(_) => Err(Error::BadObject),
            None => {
                self.missing(id)?;
                Ok(None)
            }
        }
    }

    async fn tree(
        &mut self,
        id: &str,
        prefix: &str,
        inline: Option<&mut Diff>,
    ) -> Result<Arc<[Entry]>> {
        if !self.trees.contains_key(id) {
            let Some(frame) = self.get(id, Kind::Tree).await? else {
                return Ok(Arc::default());
            };
            let items = model::tree(&frame.body)?;
            self.trees
                .insert(id.to_owned(), (items.into(), frame.body.len()));
            if let Some(diff) = inline {
                diff.include(frame);
            }
        }
        let (items, encoded) = self.trees[id].clone();
        self.charge(encoded.saturating_add(prefix.len().saturating_mul(items.len())))?;
        Ok(items)
    }

    async fn snapshot(&mut self, id: &str, commit: Commit, published: bool) -> Result<Snapshot> {
        self.remaining = MAX_EXPANDED;
        let mut stack = vec![(String::new(), commit.tree.clone())];
        let mut result = Snapshot {
            commit: Some(commit),
            objects: HashSet::from([id.to_owned()]),
            files: BTreeMap::new(),
        };
        while let Some((prefix, tree)) = stack.pop() {
            result.objects.insert(tree.clone());
            for entry in self.tree(&tree, &prefix, None).await?.iter() {
                let path = format!("{prefix}{}", entry.name);
                if let Some(file) = file(entry) {
                    self.verify(&file, published, &mut result.objects).await?;
                    result.files.insert(path, file);
                } else {
                    stack.push((format!("{path}/"), entry.sha.clone()));
                }
            }
        }
        if !self.missing.is_empty() {
            return Err(Error::Missing(std::mem::take(&mut self.missing)));
        }
        Ok(result)
    }

    // A published file already passed the whole-file check. Recheck existence and size without downloading its contents on every edit.
    async fn blob(&mut self, id: &str, size: i64, published: bool) -> Result<()> {
        if let Some(&known) = self.blobs.get(id) {
            if known != size {
                return Err(Error::BadObject);
            }
            return Ok(());
        }
        if published {
            if !objects::verify_size(self.service, self.user, id, Kind::Blob, size).await? {
                return self.missing(id);
            }
        } else {
            let Some(frame) = self.get(id, Kind::Blob).await? else {
                return Ok(());
            };
            if frame.body.len() as i64 != size {
                return Err(Error::BadObject);
            }
        }
        self.blobs.insert(id.to_owned(), size);
        Ok(())
    }

    async fn verify(
        &mut self,
        file: &File,
        published: bool,
        objects: &mut HashSet<String>,
    ) -> Result<()> {
        let Some(id) = &file.chunks else {
            objects.insert(file.sha.clone());
            return self.blob(&file.sha, file.size, published).await;
        };
        if !self.manifests.contains_key(id) {
            let Some(frame) = self.get(id, Kind::Chunks).await? else {
                return Ok(());
            };
            let list = model::chunks(&frame.body)?;
            if list.size != file.size || list.sha != file.sha {
                return Err(Error::BadObject);
            }
            self.verify_chunks(&list, published).await?;
            self.manifests.insert(id.clone(), (list, frame.body.len()));
        }
        let (list, encoded) = &self.manifests[id];
        if list.size != file.size || list.sha != file.sha {
            return Err(Error::BadObject);
        }
        if objects.insert(id.clone()) {
            objects.extend(list.chunks.iter().cloned());
            self.charge(*encoded)?;
        }
        Ok(())
    }

    async fn verify_chunks(&mut self, list: &Chunks, published: bool) -> Result<()> {
        let mut digest = model::hasher(Kind::Blob, list.size as usize);
        let mut remaining = list.size;
        let mut last: Option<Frame> = None;
        let mut complete = true;
        for part in &list.chunks {
            let size = remaining.min(CHUNK_SIZE);
            remaining -= size;
            if published {
                self.blob(part, size, true).await?;
                continue;
            }
            // Reuse consecutive identical blocks, but feed every occurrence into the whole-file digest.
            if last.as_ref().is_none_or(|block| block.sha != *part) {
                last = self.get(part, Kind::Blob).await?;
            }
            let Some(block) = &last else {
                complete = false;
                continue;
            };
            if block.body.len() as i64 != size {
                return Err(Error::BadObject);
            }
            digest.update(&block.body);
            self.blobs.insert(part.clone(), size);
        }
        if !published && complete && format!("{:x}", digest.finalize()) != list.sha {
            return Err(Error::BadObject);
        }
        Ok(())
    }
}

fn file(e: &Entry) -> Option<File> {
    e.size.map(|size| File {
        sha: e.sha.clone(),
        size,
        chunks: e.chunks.clone(),
    })
}

impl Reader<'_> {
    async fn retained(&mut self, id: Option<&str>) -> Result<Snapshot> {
        let Some(id) = id else {
            return Ok(Snapshot::default());
        };
        let frame = self
            .get(id, Kind::Commit)
            .await?
            .ok_or(Error::Unavailable)?;
        let current = model::commit(&frame.body).map_err(|_| Error::Unavailable)?;
        self.snapshot(id, current, true)
            .await
            .map_err(|err| match err {
                Error::Missing(_) | Error::BadObject => Error::Unavailable,
                other => other,
            })
    }
}

// The caller pins the published root under the user's GC read lock.
pub(super) async fn snapshot(
    s: &SyncService,
    user: &str,
    commit: Option<&str>,
) -> Result<Snapshot> {
    Reader::new(s, user).retained(commit).await
}

pub(super) async fn snapshots(
    s: &SyncService,
    user: &str,
    from: Option<&str>,
    to: &str,
) -> Result<(Snapshot, Snapshot)> {
    let mut reader = Reader::new(s, user);
    let frame = reader
        .get(to, Kind::Commit)
        .await?
        .ok_or_else(|| Error::Missing(vec![to.to_owned()]))?;
    let next = model::commit(&frame.body)?;
    if next.parent.as_deref() != from {
        return Err(Error::BadObject);
    }
    let old = reader.retained(from).await?;
    Ok((old, reader.snapshot(to, next, false).await?))
}

type Directory = (String, Option<String>, Option<String>);

impl Diff {
    fn include(&mut self, frame: Frame) {
        let used: usize = self.inline.iter().map(|f| f.body.len()).sum();
        if used + frame.body.len() <= MAX_INLINE {
            self.inline.push(frame);
        }
    }

    fn compare(
        &mut self,
        prefix: &str,
        before: &[Entry],
        after: &[Entry],
        stack: &mut Vec<Directory>,
    ) -> Result<()> {
        let mut pairs = BTreeMap::<&str, (Option<&Entry>, Option<&Entry>)>::new();
        for e in before {
            pairs.entry(&e.name).or_default().0 = Some(e);
        }
        for e in after {
            pairs.entry(&e.name).or_default().1 = Some(e);
        }
        for (name, (a, b)) in pairs {
            if a == b {
                continue;
            }
            let path = format!("{prefix}{name}");
            let dir = |entry: &Entry| entry.size.is_none().then(|| entry.sha.clone());
            let left = a.and_then(dir);
            let right = b.and_then(dir);
            if left != right {
                stack.push((format!("{path}/"), left, right));
            }
            // A directory may replace a file at the same path, or vice versa.
            if [a, b].into_iter().flatten().any(|e| e.size.is_some()) {
                self.paths += 1;
                if self.paths > MAX_CHANGES {
                    return Err(Error::TooLarge);
                }
            }
            if let Some(f) = a.and_then(file) {
                self.before.insert(path.clone(), f);
            }
            if let Some(f) = b.and_then(file) {
                self.after.insert(path, f);
            }
        }
        Ok(())
    }
}

impl Reader<'_> {
    async fn root(
        &mut self,
        id: Option<&str>,
        inline: Option<&mut Diff>,
    ) -> Result<Option<String>> {
        let Some(id) = id else { return Ok(None) };
        let Some(frame) = self.get(id, Kind::Commit).await? else {
            return Err(if inline.is_none() {
                Error::Missing(vec![id.to_owned()])
            } else {
                Error::NotFound
            });
        };
        let tree = model::commit(&frame.body)?.tree;
        if let Some(diff) = inline {
            diff.include(frame);
        }
        Ok(Some(tree))
    }

    async fn entries(
        &mut self,
        id: Option<String>,
        prefix: &str,
        inline: Option<&mut Diff>,
    ) -> Result<Arc<[Entry]>> {
        let Some(id) = id else {
            return Ok(Arc::default());
        };
        if self.trees.len() == MAX_TREES && !self.trees.contains_key(&id) {
            return Err(Error::TooLarge);
        }
        let items = self.tree(&id, prefix, inline).await?;
        if !self.missing.is_empty() {
            return Err(Error::Missing(std::mem::take(&mut self.missing)));
        }
        Ok(items)
    }

    async fn changes(&mut self, from: Option<&str>, to: Option<&str>) -> Result<Diff> {
        let mut diff = Diff::default();
        let before = self.root(from, None).await?;
        let after = self.root(to, Some(&mut diff)).await?;
        let mut stack = vec![(String::new(), before, after)];
        while let Some((prefix, a, b)) = stack.pop() {
            if a == b {
                continue;
            }
            let left = self.entries(a, &prefix, None).await?;
            let right = self.entries(b, &prefix, Some(&mut diff)).await?;
            diff.compare(&prefix, &left, &right, &mut stack)?;
        }
        Ok(diff)
    }
}

pub(super) async fn diff(
    s: &SyncService,
    user: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Option<Diff>> {
    match Reader::new(s, user).changes(from, to).await {
        Ok(diff) => Ok(Some(diff)),
        Err(Error::TooLarge | Error::Missing(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests;
