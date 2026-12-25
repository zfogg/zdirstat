use super::{MAX_ENTRIES, NativePath, Record, record};
use crate::index::{
    EntryId, Error, Revision,
    generated::{FindEntryById, ListChildren, ListSubtree, ReadRootRevision},
    queries::ReadQuery,
};
use rusqlite::Connection;
use std::path::Path;

pub(in crate::index) fn descendants_range(scope: &Path) -> (Vec<u8>, Vec<u8>) {
    // Appending a component asks Path to handle volume roots and separators.
    let mut start = NativePath::new(&scope.join("x")).0;
    start.truncate(start.len() - if cfg!(windows) { 2 } else { 1 });
    let mut end = start.clone();
    *end.last_mut().expect("absolute descendant prefix") += 1;
    (start, end)
}

pub(in crate::index) fn entry_name(
    root: &NativePath,
    path: &NativePath,
) -> Result<NativePath, Error> {
    if path == root {
        return Ok(root.clone());
    }
    let decoded = path.decode()?;
    let name = decoded
        .file_name()
        .ok_or(Error::Invalid("index entry has no file name"))?;
    Ok(NativePath::new(Path::new(name)))
}

pub(in crate::index) fn join_native(parent: &NativePath, name: &NativePath) -> NativePath {
    let mut out = parent.0.clone();
    #[cfg(windows)]
    {
        if !out.ends_with(&[0x5c, 0x00]) {
            out.extend_from_slice(&[0x5c, 0x00]);
        }
    }
    #[cfg(not(windows))]
    {
        if !out.ends_with(b"/") {
            out.push(b'/');
        }
    }
    out.extend_from_slice(&name.0);
    NativePath(out)
}

#[derive(Default)]
pub(in crate::index) struct PathResolver {
    cache: std::collections::HashMap<i64, NativePath>,
}

impl PathResolver {
    pub(in crate::index) fn resolve(
        &mut self,
        connection: &Connection,
        id: i64,
        name: Vec<u8>,
        parent: Option<i64>,
    ) -> Result<NativePath, Error> {
        if let Some(path) = self.cache.get(&id) {
            return Ok(path.clone());
        }
        let path = match parent {
            None => NativePath(name),
            Some(parent_id) => {
                if !self.cache.contains_key(&parent_id) {
                    let (p_name, p_parent): (Vec<u8>, Option<i64>) = connection
                        .prepare_cached("SELECT name, parent FROM entries WHERE id = ?1")?
                        .query_row([parent_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
                    self.resolve(connection, parent_id, p_name, p_parent)?;
                }
                join_native(&self.cache[&parent_id], &NativePath(name))
            }
        };
        self.cache.insert(id, path.clone());
        Ok(path)
    }

    pub(in crate::index) fn resolve_id(
        &mut self,
        connection: &Connection,
        id: i64,
    ) -> Result<NativePath, Error> {
        if let Some(path) = self.cache.get(&id) {
            return Ok(path.clone());
        }
        let (name, parent): (Vec<u8>, Option<i64>) = connection
            .prepare_cached("SELECT name, parent FROM entries WHERE id = ?1")?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        self.resolve(connection, id, name, parent)
    }

    pub(in crate::index) fn record(
        &mut self,
        connection: &Connection,
        id: i64,
        name: Vec<u8>,
        parent: Option<i64>,
        bytes: &[u8],
    ) -> Result<Record, Error> {
        let path = self.resolve(connection, id, name, parent)?;
        record(id, path.0, parent, bytes)
    }
}

pub(in crate::index) fn root_id_for(
    connection: &Connection,
    root: &NativePath,
) -> Result<Option<i64>, Error> {
    use rusqlite::OptionalExtension;
    connection
        .prepare_cached("SELECT id FROM roots WHERE path = ?1")?
        .query_row([&root.0], |row| row.get(0))
        .optional()
        .map_err(Into::into)
}

pub(in crate::index) fn by_path(
    connection: &Connection,
    root: &NativePath,
    path: &NativePath,
) -> Result<Option<Record>, Error> {
    use rusqlite::OptionalExtension;
    let Some(root_id) = root_id_for(connection, root)? else {
        return Ok(None);
    };
    if path == root {
        return connection
            .prepare_cached(
                "SELECT id, parent, data FROM entries WHERE root_id = ?1 AND parent IS NULL",
            )?
            .query_row([root_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .optional()?
            .map(|(id, parent, data)| record(id, path.0.clone(), parent, &data))
            .transpose();
    }
    let root_decoded = root.decode()?;
    let path_decoded = path.decode()?;
    let Ok(rel) = path_decoded.strip_prefix(&root_decoded) else {
        return Ok(None);
    };
    let Some((mut current_id, _, mut current_data)) = connection
        .prepare_cached(
            "SELECT id, parent, data FROM entries WHERE root_id = ?1 AND parent IS NULL",
        )?
        .query_row([root_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let mut current_parent = None;
    let mut stmt = connection.prepare_cached(
        "SELECT id, parent, data FROM entries WHERE root_id = ?1 AND parent = ?2 AND name = ?3",
    )?;
    for component in rel.components() {
        let std::path::Component::Normal(name) = component else {
            return Ok(None);
        };
        let name_bytes = NativePath::new(Path::new(name));
        let Some((id, parent, data)) = stmt
            .query_row(
                rusqlite::params![root_id, current_id, &name_bytes.0],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        current_id = id;
        current_parent = parent;
        current_data = data;
    }
    Ok(Some(record(
        current_id,
        path.0.clone(),
        current_parent,
        &current_data,
    )?))
}

pub(in crate::index) fn by_id(
    connection: &Connection,
    root: &NativePath,
    id: EntryId,
) -> Result<Option<Record>, Error> {
    by_id_with(connection, root, id, &mut PathResolver::default())
}

pub(in crate::index) fn by_id_with(
    connection: &Connection,
    root: &NativePath,
    id: EntryId,
    resolver: &mut PathResolver,
) -> Result<Option<Record>, Error> {
    FindEntryById::builder()
        .root(&root.0)
        .id(id.0 as i64)
        .build()
        .optional(connection)?
        .map(|row| resolver.record(connection, row.id, row.path, row.parent, &row.data))
        .transpose()
}

pub(in crate::index) fn children(
    connection: &Connection,
    root: &NativePath,
    id: EntryId,
) -> Result<Vec<Record>, Error> {
    let mut resolver = PathResolver::default();
    let parent_path = resolver.resolve_id(connection, id.0 as i64)?;
    ListChildren::builder()
        .root(&root.0)
        .parent(Some(id.0 as i64))
        .limit(i64::from(MAX_ENTRIES) + 1)
        .build()
        .map_bounded(connection, MAX_ENTRIES, |row| {
            let full = join_native(&parent_path, &NativePath(row.path));
            record(row.id, full.0, row.parent, &row.data)
        })
}

pub(in crate::index) fn subtree(
    connection: &Connection,
    root: &NativePath,
    id: EntryId,
) -> Result<Vec<Record>, Error> {
    let mut resolver = PathResolver::default();
    ListSubtree::builder()
        .root(&root.0)
        .id(id.0 as i64)
        .limit(i64::from(MAX_ENTRIES) + 1)
        .build()
        .map_bounded(connection, MAX_ENTRIES, |row| {
            resolver.record(connection, row.id, row.path, row.parent, &row.data)
        })
}

pub(in crate::index) fn root_revision(
    connection: &Connection,
    root: &NativePath,
) -> Result<Revision, Error> {
    Ok(Revision(
        ReadRootRevision::builder()
            .path(&root.0)
            .build()
            .optional(connection)?
            .map_or(0, |row| row.revision) as u64,
    ))
}
