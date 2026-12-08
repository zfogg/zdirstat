use super::{storage::*, *};
use crate::{
    accounting::{incomplete, sum},
    snapshot::{ByteSizes, EntryKind, ObjectId},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug)]
pub(super) enum Changes {
    Incremental(Vec<Change>),
    Refresh(Box<Refresh>),
}

#[derive(Debug)]
pub(super) struct Refresh {
    pub snapshot: Snapshot,
    pub direct: HashMap<PathBuf, Coverage>,
    pub links: HashMap<PathBuf, Option<u64>>,
}

pub(super) fn commit<'a>(
    database: &Path,
    updates: impl IntoIterator<Item = (u64, &'a Update)>,
    isolate_rejections: bool,
) -> Result<(Option<Commit>, Vec<super::RejectedUpdate>), Error> {
    let mut connection = connect(database, true, false)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut writers = BTreeMap::new();
    let mut rejected = Vec::new();
    for (ticket, update) in updates {
        if isolate_rejections {
            tx.execute_batch("SAVEPOINT queued_update")?;
        }
        match prepare_update(&tx, update, &writers) {
            Ok(writer) => {
                if isolate_rejections {
                    tx.execute_batch("RELEASE queued_update")?;
                }
                match writers.entry(writer.root.clone()) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(writer);
                    }
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().absorb(writer)
                    }
                }
            }
            Err(error) if isolate_rejections && error.is_rejected_update() => {
                tx.execute_batch("ROLLBACK TO queued_update; RELEASE queued_update")?;
                rejected.push(super::RejectedUpdate {
                    ticket,
                    root: update.root.clone(),
                    error,
                });
            }
            Err(error) => return Err(error),
        }
    }
    let mut journal = Vec::new();
    for (_, mut writer) in writers {
        writer.roll_up()?;
        if let Some(delta) = writer.finish()? {
            journal.push(delta);
        } else {
            tx.execute(
                "DELETE FROM roots WHERE path=? AND revision=0",
                [&writer.root.0],
            )?;
        }
    }
    if journal.is_empty() {
        tx.commit()?;
        return Ok((None, rejected));
    }
    let next = (watermark(&tx)?.0 as i64)
        .checked_add(1)
        .ok_or(Error::Invalid("index revision exhausted"))?;
    let revision = Revision(next as u64);
    tx.execute("UPDATE state SET revision=?", [next])?;
    for root in &journal {
        tx.execute(
            "UPDATE roots SET revision=?,reference=? WHERE path=?",
            params![next, bincode::serialize(&root.reference)?, root.root.0],
        )?;
    }
    tx.execute(
        "INSERT INTO commits VALUES (?,?)",
        params![next, bincode::serialize(&journal)?],
    )?;
    let result = commit_record(revision, journal)?;
    tx.commit()?;
    Ok((Some(result), rejected))
}

fn prepare_update<'a>(
    tx: &'a Connection,
    update: &Update,
    writers: &BTreeMap<NativePath, Writer<'a>>,
) -> Result<Writer<'a>, Error> {
    let path = normalized(&update.root)?;
    let root = NativePath::new(&path);
    let actual = root_revision(tx, &root)?;
    if actual != update.expected {
        return Err(Error::Conflict {
            actual,
            expected: update.expected,
        });
    }
    tx.execute(
        "INSERT OR IGNORE INTO roots(path,revision) VALUES (?,0)",
        [&root.0],
    )?;
    let mut writer = Writer::new(tx, root);
    match &update.changes {
        Changes::Incremental(changes) => {
            for change in changes {
                writer.apply(&path, change)?;
            }
        }
        Changes::Refresh(refresh) if !writers.contains_key(&writer.root) => {
            writer.refresh(refresh)?
        }
        Changes::Refresh(_) => {
            return Err(Error::Invalid(
                "refresh must precede incremental updates of the same root",
            ));
        }
    }
    Ok(writer)
}

struct Writer<'a> {
    db: &'a Connection,
    root: NativePath,
    before: BTreeMap<EntryId, Option<Record>>,
    dirty: HashSet<EntryId>,
    objects: HashSet<ObjectId>,
    scan: Option<Scan>,
}

impl<'a> Writer<'a> {
    fn new(db: &'a Connection, root: NativePath) -> Self {
        Self {
            db,
            root,
            before: BTreeMap::new(),
            dirty: HashSet::new(),
            objects: HashSet::new(),
            scan: None,
        }
    }

    fn absorb(&mut self, next: Self) {
        for (id, prior) in next.before {
            self.before.entry(id).or_insert(prior);
        }
        self.dirty.extend(next.dirty);
        self.objects.extend(next.objects);
    }

    fn check_path(root: &Path, path: &Path) -> Result<PathBuf, Error> {
        let path = normalized(path)?;
        if !path.starts_with(root) {
            return Err(Error::Invalid(
                "index update path is outside the selected root",
            ));
        }
        Ok(path)
    }

    fn get(&self, path: &Path) -> Result<Option<Record>, Error> {
        by_path(self.db, &self.root, &NativePath::new(path))
    }

    fn parent(&self, path: &Path) -> Result<Option<EntryId>, Error> {
        if NativePath::new(path) == self.root {
            return Ok(None);
        }
        let parent = path
            .parent()
            .ok_or(Error::Invalid("missing index parent path"))?;
        self.get(parent)?
            .filter(|record| record.data.metadata.kind == EntryKind::Directory)
            .map(|record| Some(record.id))
            .ok_or(Error::Invalid(
                "index parent has not been observed as a directory",
            ))
    }

    fn clock(&self, path: &NativePath) -> Result<Option<Stamp>, Error> {
        let previous: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT stamp FROM clocks WHERE root=? AND path=?",
                params![self.root.0, path.0],
                |row| row.get(0),
            )
            .optional()?;
        previous
            .map(|bytes| Ok(bincode::deserialize(&bytes)?))
            .transpose()
    }

    fn stamp(&self, path: &NativePath, at: Stamp) -> Result<(), Error> {
        if self.clock(path)?.is_some_and(|previous| previous > at) {
            return Err(Error::Stale(path.decode()?));
        }
        self.db.execute(
            "INSERT INTO clocks(root,path,stamp) VALUES (?,?,?) ON CONFLICT(root,path) DO UPDATE SET stamp=excluded.stamp",
            params![self.root.0,path.0,bincode::serialize(&at)?],
        )?;
        Ok(())
    }

    fn incarnation(&self, path: &NativePath) -> Result<Option<Stamp>, Error> {
        let bytes: Option<Option<Vec<u8>>> = self
            .db
            .prepare_cached("SELECT incarnation FROM clocks WHERE root=? AND path=?")?
            .query_row(params![self.root.0, path.0], |row| row.get(0))
            .optional()?;
        bytes
            .flatten()
            .map(|bytes| Ok(bincode::deserialize(&bytes)?))
            .transpose()
    }

    fn record_incarnation(&self, path: &NativePath, at: Stamp) -> Result<(), Error> {
        // The caller already stamped the path in this transaction.
        self.db
            .prepare_cached("UPDATE clocks SET incarnation=? WHERE root=? AND path=?")?
            .execute(params![bincode::serialize(&at)?, self.root.0, path.0])?;
        Ok(())
    }

    fn check_ancestry(&self, path: &Path, at: Stamp) -> Result<(), Error> {
        if NativePath::new(path) == self.root {
            return Ok(());
        }
        for ancestor in path.ancestors().skip(1) {
            let ancestor = NativePath::new(ancestor);
            if self
                .incarnation(&ancestor)?
                .is_some_and(|boundary| at < boundary)
            {
                return Err(Error::Stale(path.to_path_buf()));
            }
            if ancestor == self.root {
                break;
            }
        }
        Ok(())
    }

    fn note_replacement(
        &self,
        path: &NativePath,
        previous: Option<&Record>,
        metadata: &Metadata,
        at: Stamp,
    ) -> Result<bool, Error> {
        let old = previous.map(|record| &record.data.metadata);
        let replacement = old.is_some_and(|old| {
            (old.kind == EntryKind::Directory || metadata.kind == EntryKind::Directory)
                && (old.kind != metadata.kind
                    || old
                        .object
                        .zip(metadata.object)
                        .is_some_and(|(old, new)| old != new))
        });
        let recreated = old.is_none()
            && metadata.kind == EntryKind::Directory
            && self.incarnation(path)?.is_some();
        if replacement || recreated {
            self.record_incarnation(path, at)?;
        }
        Ok(replacement && old.is_some_and(|old| old.kind == EntryKind::Directory))
    }

    fn apply(&mut self, root: &Path, change: &Change) -> Result<(), Error> {
        match change {
            Change::Put {
                observation,
                coverage,
            } => {
                let path = Self::check_path(root, &observation.path)?;
                let mut metadata = Metadata {
                    kind: observation.kind,
                    object: observation.object,
                    links: observation.links,
                    bytes: observation.bytes,
                    observed: Some(observation.observed_at.into()),
                    object_observed: Some(observation.observed_at.into()),
                    modified: observation.modified_at.map(Stamp::from),
                    created: observation.created_at.map(Stamp::from),
                    direct: *coverage,
                    stale: false,
                };
                let at = observation.observed_at.into();
                let key = NativePath::new(&path);
                self.check_ancestry(&path, at)?;
                self.stamp(&key, at)?;
                let previous = self.get(&path)?;
                if self.note_replacement(&key, previous.as_ref(), &metadata, at)?
                    && let Some(record) = &previous
                {
                    for descendant in subtree(self.db, &self.root, record.id)? {
                        if descendant.id != record.id {
                            self.stamp(&descendant.path, at)?;
                            self.delete(descendant)?;
                        }
                    }
                }
                self.sync_alias_metadata(&key, &mut metadata)?;
                self.put(key, self.parent(&path)?, metadata, previous)?;
            }
            Change::Remove { path, at } => {
                let path = Self::check_path(root, path)?;
                self.check_ancestry(&path, (*at).into())?;
                self.remove_tree(&path, (*at).into())?;
            }
            Change::Move { from, to, at } => {
                let from = Self::check_path(root, from)?;
                let to = Self::check_path(root, to)?;
                self.check_ancestry(&from, (*at).into())?;
                self.check_ancestry(&to, (*at).into())?;
                self.move_tree(&from, &to, (*at).into())?;
            }
            Change::MarkStale { path, at } => {
                let path = Self::check_path(root, path)?;
                let at = (*at).into();
                self.check_ancestry(&path, at)?;
                self.stamp(&NativePath::new(&path), at)?;
                if let Some(root) = self.get(&path)? {
                    for record in subtree(self.db, &self.root, root.id)? {
                        self.stamp(&record.path, at)?;
                        let mut metadata = record.data.metadata.clone();
                        metadata.direct = Coverage::Unobserved;
                        metadata.stale = true;
                        self.put(record.path.clone(), record.parent, metadata, Some(record))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn remove_tree(&mut self, path: &Path, at: Stamp) -> Result<(), Error> {
        let key = NativePath::new(path);
        self.stamp(&key, at)?;
        self.record_incarnation(&key, at)?;
        if let Some(record) = self.get(path)? {
            for descendant in subtree(self.db, &self.root, record.id)? {
                self.stamp(&descendant.path, at)?;
                self.delete(descendant)?;
            }
        }
        Ok(())
    }

    fn sync_alias_metadata(
        &mut self,
        path: &NativePath,
        metadata: &mut Metadata,
    ) -> Result<(), Error> {
        let Some(object) = file_object(metadata) else {
            return Ok(());
        };
        let aliases = aliases(self.db, &self.root, object)?;
        if let Some(latest) = aliases
            .iter()
            .map(|record| &record.data.metadata)
            .filter(|alias| alias.object_observed > metadata.object_observed)
            .max_by_key(|alias| alias.object_observed)
        {
            copy_object_metadata(latest, metadata);
        }
        for alias in aliases {
            if &alias.path != path {
                let mut current = alias.data.metadata.clone();
                copy_object_metadata(metadata, &mut current);
                self.put(alias.path.clone(), alias.parent, current, Some(alias))?;
            }
        }
        Ok(())
    }

    fn move_tree(&mut self, from: &Path, to: &Path, at: Stamp) -> Result<(), Error> {
        if from == to {
            return Ok(());
        }
        if to.starts_with(from) || from.starts_with(to) {
            return Err(Error::Invalid(
                "cannot move an index subtree into or over its own ancestry",
            ));
        }
        let Some(source) = self.get(from)? else {
            if self.clock(&NativePath::new(from))? == Some(at)
                && self.clock(&NativePath::new(to))? == Some(at)
                && self.get(to)?.is_some()
            {
                return Ok(());
            }
            return Err(Error::Invalid("index move source does not exist"));
        };
        let parent = self.parent(to)?;
        self.remove_tree(to, at)?;
        self.stamp(&source.path, at)?;
        self.record_incarnation(&source.path, at)?;
        for mut record in subtree(self.db, &self.root, source.id)? {
            let old_path = record.path.decode()?;
            self.stamp(&record.path, at)?;
            self.remember(&record);
            let id = record.id;
            let new_path = if id == source.id {
                record.parent = parent;
                to.to_path_buf()
            } else {
                to.join(
                    old_path
                        .strip_prefix(from)
                        .map_err(|_| Error::Invalid("invalid subtree path"))?,
                )
            };
            record.path = NativePath::new(&new_path);
            self.stamp(&record.path, at)?;
            self.dirty.insert(id);
            self.save(&record)?;
        }
        Ok(())
    }

    fn refresh(&mut self, refresh: &Refresh) -> Result<(), Error> {
        let snapshot = &refresh.snapshot;
        let old = many(
            self.db,
            "SELECT id,path,parent,data FROM entries WHERE root=?",
            [&self.root.0],
        )?;
        let mut old: HashMap<_, _> = old
            .into_iter()
            .map(|record| (record.path.clone(), record))
            .collect();
        let mut entries: Vec<_> = snapshot.entries().collect();
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        let mut ids = HashMap::new();
        let finished = snapshot.times().finished_at.into();
        for entry in entries {
            let path = NativePath::new(&entry.path);
            let previous = old.remove(&path);
            let parent = entry.parent.map(|id| ids[&id]);
            let links = if entry.stale {
                previous
                    .as_ref()
                    .and_then(|record| record.data.metadata.links)
            } else {
                refresh.links.get(&entry.path).copied().flatten()
            };
            let metadata = Metadata {
                kind: entry.kind,
                object: entry.object,
                links,
                bytes: entry.observed_bytes,
                observed: entry.observed_at.map(Stamp::from),
                object_observed: entry.observed_at.map(Stamp::from),
                modified: entry.modified_at.map(Stamp::from),
                created: entry.created_at.map(Stamp::from),
                stale: entry.stale,
                direct: if entry.stale {
                    Coverage::Unobserved
                } else {
                    refresh
                        .direct
                        .get(&entry.path)
                        .copied()
                        .unwrap_or(entry.coverage)
                },
            };
            if !metadata.stale {
                let at = metadata.observed.unwrap_or(finished);
                self.stamp(&path, at)?;
                self.note_replacement(&path, previous.as_ref(), &metadata, at)?;
            }
            ids.insert(entry.id, self.put(path, parent, metadata, previous)?);
        }
        for record in old.into_values() {
            self.stamp(&record.path, finished)?;
            if record.data.metadata.kind == EntryKind::Directory {
                self.record_incarnation(&record.path, finished)?;
            }
            self.delete(record)?;
        }
        let scan = Scan::new(snapshot.times(), snapshot.issues());
        self.db.execute(
            "UPDATE roots SET scan=? WHERE path=?",
            params![bincode::serialize(&scan)?, self.root.0],
        )?;
        self.scan = Some(scan);
        Ok(())
    }

    fn put(
        &mut self,
        path: NativePath,
        parent: Option<EntryId>,
        metadata: Metadata,
        previous: Option<Record>,
    ) -> Result<EntryId, Error> {
        if let Some(mut record) = previous {
            if record.data.metadata != metadata || record.parent != parent {
                self.remember(&record);
                record.parent = parent;
                record.data.metadata = metadata;
                self.note_object(&record.data.metadata);
                self.dirty.insert(record.id);
                self.save(&record)?;
            }
            return Ok(record.id);
        }
        self.note_object(&metadata);
        let object = file_object(&metadata)
            .map(|object| bincode::serialize(&object))
            .transpose()?;
        let data = Data {
            metadata,
            rollup: Rollup::default(),
        };
        self.db.execute(
            "INSERT INTO entries(root,path,parent,object,data) VALUES (?,?,?,?,?)",
            params![
                self.root.0,
                path.0,
                parent.map(|id| id.0 as i64),
                object,
                bincode::serialize(&data)?
            ],
        )?;
        let id = EntryId(self.db.last_insert_rowid() as u64);
        self.before.insert(id, None);
        self.dirty.insert(id);
        Ok(id)
    }

    fn note_object(&mut self, metadata: &Metadata) {
        self.objects.extend(file_object(metadata));
    }

    fn remember(&mut self, record: &Record) {
        self.before
            .entry(record.id)
            .or_insert_with(|| Some(record.clone()));
        self.dirty.extend(record.parent);
        self.note_object(&record.data.metadata);
    }

    fn delete(&mut self, record: Record) -> Result<(), Error> {
        self.remember(&record);
        self.db
            .execute("DELETE FROM entries WHERE id=?", [record.id.0 as i64])?;
        Ok(())
    }

    fn save(&self, record: &Record) -> Result<(), Error> {
        let object = file_object(&record.data.metadata)
            .map(|object| bincode::serialize(&object))
            .transpose()?;
        self.db.execute(
            "UPDATE entries SET path=?,parent=?,object=?,data=? WHERE id=?",
            params![
                record.path.0,
                record.parent.map(|id| id.0 as i64),
                object,
                bincode::serialize(&record.data)?,
                record.id.0 as i64
            ],
        )?;
        Ok(())
    }

    fn roll_up(&mut self) -> Result<(), Error> {
        let mut owners = HashMap::new();
        for object in self.objects.drain() {
            let aliases = aliases(self.db, &self.root, object)?;
            let mut owner = None;
            for alias in aliases {
                self.dirty.insert(alias.id);
                let key = (alias.data.metadata.stale, alias.path.decode()?, alias.id);
                if owner.as_ref().is_none_or(|best| &key < best) {
                    owner = Some(key);
                }
            }
            if let Some((_, _, id)) = owner {
                owners.insert(object, id);
            }
        }
        let mut pending: Vec<_> = self.dirty.drain().collect();
        let mut affected = HashMap::new();
        while let Some(id) = pending.pop() {
            if affected.contains_key(&id) {
                continue;
            }
            if let Some(record) = by_id(self.db, &self.root, id)? {
                pending.extend(record.parent);
                affected.insert(id, record);
            }
        }
        let mut order = affected
            .into_values()
            .map(|record| Ok((record.path.decode()?.components().count(), record)))
            .collect::<Result<Vec<_>, Error>>()?;
        order.sort_unstable_by_key(|(depth, _)| std::cmp::Reverse(*depth));
        for (_, mut record) in order {
            let rollup = fold(&record, &owners, children(self.db, &self.root, record.id)?);
            if record.data.rollup != rollup {
                self.before
                    .entry(record.id)
                    .or_insert_with(|| Some(record.clone()));
                record.data.rollup = rollup;
                self.save(&record)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Option<JournalRoot>, Error> {
        let mut upsert = Vec::new();
        let mut removed = Vec::new();
        for (id, before) in std::mem::take(&mut self.before) {
            let after = by_id(self.db, &self.root, id)?;
            if before != after {
                match after {
                    Some(record) => upsert.push(record),
                    None => removed.push(id),
                }
            }
        }
        if upsert.is_empty() && removed.is_empty() && self.scan.is_none() {
            return Ok(None);
        }
        Ok(Some(JournalRoot {
            root: self.root.clone(),
            upsert,
            removed,
            reference: self
                .scan
                .as_ref()
                .map_or_else(|| Stamp::from(SystemTime::now()), Scan::reference),
            scan: self.scan.take(),
        }))
    }
}

fn file_object(metadata: &Metadata) -> Option<ObjectId> {
    if metadata.kind == EntryKind::File {
        metadata.object
    } else {
        None
    }
}

fn copy_object_metadata(from: &Metadata, to: &mut Metadata) {
    to.object_observed = from.object_observed;
    to.bytes = from.bytes;
    to.modified = from.modified;
    to.created = from.created;
    to.links = from.links;
}

fn fold(record: &Record, owners: &HashMap<ObjectId, EntryId>, children: Vec<Record>) -> Rollup {
    let metadata = &record.data.metadata;
    let mut rollup = Rollup {
        coverage: metadata.direct,
        ..Rollup::default()
    };
    if metadata.kind == EntryKind::File {
        rollup.newest = metadata.modified;
        rollup.earliest = metadata.created;
        rollup.contribution = match metadata.object {
            Some(object) if owners.get(&object) == Some(&record.id) => Some(metadata.bytes),
            Some(_) => None,
            None => Some(incomplete(metadata.bytes)),
        };
    }
    for child in children {
        let child_rollup = child.data.rollup;
        if child_rollup.coverage != Coverage::Complete && rollup.coverage == Coverage::Complete {
            rollup.coverage = Coverage::Partial;
        }
        rollup.counts.files +=
            child_rollup.counts.files + u64::from(child.data.metadata.kind == EntryKind::File);
        rollup.counts.directories += child_rollup.counts.directories
            + u64::from(child.data.metadata.kind == EntryKind::Directory);
        rollup.newest = rollup.newest.max(child_rollup.newest);
        if let Some(earliest) = child_rollup.earliest {
            rollup.earliest = Some(
                rollup
                    .earliest
                    .map_or(earliest, |current| current.min(earliest)),
            );
        }
        if let Some(bytes) = child_rollup.contribution {
            rollup.contribution =
                Some(
                    rollup
                        .contribution
                        .map_or(bytes, |prior: ByteSizes| ByteSizes {
                            apparent: sum(prior.apparent, bytes.apparent),
                            allocated: sum(prior.allocated, bytes.allocated),
                        }),
                );
        }
    }
    if rollup.coverage != Coverage::Complete {
        rollup.contribution = rollup.contribution.map(incomplete);
    }
    rollup
}
