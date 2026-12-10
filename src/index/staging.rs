use std::{io, ops::ControlFlow, path::Path};

use rusqlite::Connection;
use tempfile::TempPath;

use crate::scan::Node;

use super::{
    generated::{
        AppendScanNode, NextScanDirectory, PageScanNodes, ReadScanNode, RewindScanNodes,
        StoreScannedDirectory,
    },
    queries::{self, ReadQuery, WriteQuery},
};

const STAGE_BATCH: usize = 1024;

/// Provisional traversal data. SQLite owns both the observed nodes and the pending
/// directory queue. The file is private to one scan and removed after its connection closes.
pub(crate) struct DiskTree {
    connection: Connection,
    _file: TempPath,
    len: usize,
}

impl DiskTree {
    pub(crate) fn new(directory: &Path) -> io::Result<Self> {
        let file = tempfile::Builder::new()
            .prefix("zdirstat-scan-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(io::Error::other)?;
        queries::batch(
            &connection,
            "CreateScanStage",
            include_str!("../../sql/scan_stage.sql"),
        )
        .map_err(io::Error::other)?;
        queries::batch(
            &connection,
            "BeginScanStage",
            include_str!("../../sql/begin_scan_stage.sql"),
        )
        .map_err(io::Error::other)?;
        Ok(Self {
            connection,
            _file: file,
            len: 0,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn append(&mut self, node: &Node, pending: bool) -> io::Result<()> {
        let bytes = bincode::serialize(node).map_err(io::Error::other)?;
        AppendScanNode::builder()
            .position(self.len as i64)
            .pending(i64::from(pending))
            .node(&bytes)
            .build()
            .execute(&self.connection)
            .map_err(io::Error::other)?;
        self.len += 1;
        if self.len.is_multiple_of(STAGE_BATCH) {
            queries::batch(
                &self.connection,
                "FlushScanStage",
                include_str!("../../sql/flush_scan_stage.sql"),
            )
            .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub(crate) fn get(&self, position: usize) -> io::Result<Node> {
        let row = ReadScanNode::builder()
            .position(position as i64)
            .build()
            .one(&self.connection)
            .map_err(io::Error::other)?;
        bincode::deserialize(&row.node).map_err(io::Error::other)
    }

    pub(crate) fn next_directory(&self) -> io::Result<Option<(usize, Node)>> {
        NextScanDirectory
            .optional(&self.connection)
            .map_err(io::Error::other)?
            .map(|row| {
                let node = bincode::deserialize(&row.node).map_err(io::Error::other)?;
                Ok((row.position as usize, node))
            })
            .transpose()
    }

    pub(crate) fn finish_directory(&self, position: usize, node: &Node) -> io::Result<()> {
        let bytes = bincode::serialize(node).map_err(io::Error::other)?;
        StoreScannedDirectory::builder()
            .position(position as i64)
            .node(&bytes)
            .build()
            .execute(&self.connection)
            .map_err(io::Error::other)?;
        Ok(())
    }

    pub(crate) fn rewind(&mut self, first: usize) -> io::Result<()> {
        RewindScanNodes::builder()
            .first(first as i64)
            .build()
            .execute(&self.connection)
            .map_err(io::Error::other)?;
        self.len = first;
        Ok(())
    }

    /// Visit staged observations in parent-first order without loading the
    /// entire tree. A consumer can stop between records without losing the
    /// staged data or retaining an unbounded queue.
    pub(crate) fn visit(
        &self,
        mut visitor: impl FnMut(usize, Node) -> io::Result<ControlFlow<()>>,
    ) -> io::Result<ControlFlow<()>> {
        let mut after = -1;
        let mut seen = 0;
        while seen < self.len {
            let page = PageScanNodes::builder()
                .after(after)
                .limit(STAGE_BATCH as i64)
                .build()
                .map(&self.connection, Ok::<_, rusqlite::Error>)
                .map_err(io::Error::other)?;
            for row in &page {
                after = row.position;
                let position = usize::try_from(row.position)
                    .map_err(|_| io::Error::other("invalid index scan staging position"))?;
                if position != seen {
                    return Err(io::Error::other("incomplete index scan staging data"));
                }
                let node = bincode::deserialize(&row.node).map_err(io::Error::other)?;
                if visitor(position, node)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                seen += 1;
            }
            if page.is_empty() {
                return Err(io::Error::other("incomplete index scan staging data"));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    // Existing snapshot consumers need an owned tree; streaming consumers can
    // use `visit` without imposing that allocation.
    pub(crate) fn into_snapshot_nodes(self) -> io::Result<Vec<Node>> {
        let mut nodes = Vec::with_capacity(self.len);
        let _ = self.visit(|_, node| {
            nodes.push(node);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(nodes)
    }
}
