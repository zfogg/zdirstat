-- name: RememberCommitEntry :exec
INSERT OR IGNORE INTO commit_before(root, entry, prior)
VALUES (:root, :entry, :prior);

-- name: PageCommitEntries :many
SELECT entry, prior FROM commit_before
WHERE root = :root AND entry > :after
ORDER BY entry LIMIT :limit;

-- name: AddCommitDirty :exec
INSERT OR IGNORE INTO commit_dirty(root, entry) VALUES (:root, :entry);

-- name: SeedCommitAffected :exec
INSERT OR IGNORE INTO commit_affected(root, entry, parent)
SELECT e.root, e.id, e.parent FROM entries e
JOIN commit_dirty d ON d.root = e.root AND d.entry = e.id
WHERE e.root = :root;

-- name: ExpandCommitAffected :exec
INSERT OR IGNORE INTO commit_affected(root, entry, parent)
SELECT e.root, e.id, e.parent FROM entries e
JOIN commit_affected child ON child.root = e.root AND child.parent = e.id
WHERE e.root = :root;

-- name: PageCommitAffectedLeaves :many
SELECT a.entry, e.path, e.parent, e.data FROM commit_affected a
LEFT JOIN entries e ON e.root = a.root AND e.id = a.entry
WHERE a.root = :root AND a.entry > :after AND NOT EXISTS (
  SELECT 1 FROM commit_affected child
  WHERE child.root = a.root AND child.parent = a.entry
)
ORDER BY a.entry LIMIT :limit;

-- name: DeleteCommitAffected :exec
DELETE FROM commit_affected WHERE root = :root AND entry = :entry;

-- name: HasCommitAffected :one
SELECT CAST(EXISTS(SELECT 1 FROM commit_affected WHERE root = :root) AS INTEGER) AS present;

-- name: AddCommitObject :exec
INSERT INTO commit_object(root, object_key, dirty, needs_refresh)
VALUES (:root, :object_key, :dirty, :needs_refresh)
ON CONFLICT(root, object_key) DO UPDATE SET
  dirty = MAX(commit_object.dirty, excluded.dirty),
  needs_refresh = MAX(commit_object.needs_refresh, excluded.needs_refresh);

-- name: PageCommitObjects :many
SELECT object_key, needs_refresh FROM commit_object
WHERE root = :root AND dirty = 1 AND object_key > :after
ORDER BY object_key LIMIT :limit;

-- name: SetCommitObjectOwner :exec
UPDATE commit_object SET owner = :owner WHERE root = :root AND object_key = :object_key;

-- name: ReadCommitObjectOwner :one
SELECT owner FROM commit_object WHERE root = :root AND object_key = :object_key;

-- name: PageCommitObjectAliases :many
SELECT id, path, parent, data FROM entries
WHERE root = :root AND object = :object_key AND id > :after
ORDER BY id LIMIT :limit;

-- name: ClearCommitSubtree :exec
DELETE FROM commit_subtree WHERE root = :root;

-- name: SeedCommitSubtree :exec
INSERT OR IGNORE INTO commit_subtree(root, entry)
SELECT e.root, e.id FROM entries e WHERE e.root = :root AND e.id = :entry;

-- name: ExpandCommitSubtree :exec
INSERT OR IGNORE INTO commit_subtree(root, entry)
SELECT e.root, e.id FROM entries e
JOIN commit_subtree parent ON parent.root = e.root AND parent.entry = e.parent
WHERE e.root = :root;

-- name: PageCommitSubtree :many
SELECT entry FROM commit_subtree
WHERE root = :root AND entry > :after
ORDER BY entry LIMIT :limit;

-- name: InsertCommitDelta :exec
INSERT INTO commit_delta(root, kind, entry, data) VALUES (:root, :kind, :entry, :data);

-- name: PageCommitDelta :many
SELECT entry, data FROM commit_delta
WHERE root = :root AND kind = :kind AND entry > :after
ORDER BY entry LIMIT :limit;

-- name: MigrationEntries :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  id > :after
ORDER BY
  id
LIMIT 1024;

-- name: SetEntryExtension :exec
UPDATE entries
SET
  extension = :extension
WHERE
  id = :id;

-- name: ReadWatermark :one
SELECT
  revision
FROM state
LIMIT 2;

-- name: FindEntryByPath :one
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND path = :path;

-- name: FindEntryById :one
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND id = :id;

-- name: ListChildren :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND parent = :parent
ORDER BY
  id
LIMIT :limit;

-- name: VisitChildRollups :many
SELECT
  data
FROM entries
WHERE
  root = :root
  AND parent = :directory
ORDER BY
  id;

-- name: PageChildren :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND parent = :directory
  AND id > :after
ORDER BY
  id
LIMIT :limit;

-- name: PagePreviousChildren :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND parent = :directory
  AND id < :before
ORDER BY
  id DESC
LIMIT :limit;

-- name: ListSubtree :many
WITH RECURSIVE tree(id) AS (
  SELECT
    entries.id
  FROM entries
  WHERE
    entries.root = :root
    AND entries.id = :id
  UNION
  SELECT
    e.id
  FROM tree t CROSS
  JOIN entries e
  WHERE
    e.root = :root
    AND e.parent = t.id
  LIMIT :limit
)
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  entries.id IN (
  SELECT
    tree.id
  FROM tree
)
ORDER BY
  id;

-- name: ListRootEntries :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
ORDER BY
  id
LIMIT :limit;

-- name: ReadRootRevision :one
SELECT
  revision
FROM roots
WHERE
  path = :path;

-- name: ListRoots :many
SELECT
  path
FROM roots
WHERE
  revision > 0
ORDER BY
  path
LIMIT :limit;

-- name: ReadRootReference :one
SELECT
  reference
FROM roots
WHERE
  path = :path;

-- name: PageEntries :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND id > :after
ORDER BY
  id
LIMIT :limit;

-- name: VisitScopedEntries :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND path >= :lower
  AND path < :upper
ORDER BY
  path;

-- name: VisitRootEntries :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND path >= :lower
ORDER BY
  path;

-- name: PageExtensionEntries :many
SELECT
  id,
  path,
  parent,
  data
FROM entries
WHERE
  root = :root
  AND extension = :extension
  AND id > :after
ORDER BY
  id
LIMIT :limit;

-- name: ListRootTypeKeys :many
SELECT id,extension FROM entries INDEXED BY files_by_extension
WHERE root=:root AND extension IS NOT NULL LIMIT :limit;

-- name: ListSubtreeTypeKeys :many
SELECT id,extension FROM entries
WHERE root=:root AND path>=:lower AND path<:upper AND extension IS NOT NULL LIMIT :limit;

-- name: ReadRootScan :one
SELECT
  CAST (
    coalesce(
      CASE
        WHEN length(scan
      ) <= CAST (:max_bytes AS INTEGER
      ) THEN scan
      END, x'') AS BLOB) AS scan,
  CAST (coalesce(length(scan), -1) AS INTEGER) AS size
FROM roots
WHERE
  path = :path;

-- name: ReadSubtreeScan :one
SELECT
  s.path,
  CAST (
    coalesce(
      CASE
        WHEN length(s.scan
      ) <= CAST (:max_bytes AS INTEGER
      ) THEN s.scan
      END, x'') AS BLOB) AS scan,
  CAST (length(s.scan) AS INTEGER) AS size
FROM subtree_scans s
JOIN entries e
  ON e.id = s.entry
WHERE
  s.root = :root
  AND s.entry = :entry
  AND s.path = e.path;

-- name: ListSubtreeScans :many
SELECT
  s.entry,
  s.path,
  CAST (
    coalesce(
      CASE
        WHEN length(s.scan
      ) <= CAST (:max_bytes AS INTEGER
      ) THEN s.scan
      END, x'') AS BLOB) AS scan,
  CAST (length(s.scan) AS INTEGER) AS size
FROM subtree_scans s
JOIN entries e
  ON e.id = s.entry
WHERE
  s.root = :root
  AND s.path = e.path
ORDER BY
  s.entry
LIMIT :limit;

-- name: PageCommits :many
SELECT
  revision,
  CAST (
    coalesce(
      CASE
        WHEN length(data
      ) <= CAST (:max_bytes AS INTEGER
      ) THEN data
      END, x'') AS BLOB) AS data,
  format,
  CAST (coalesce(payload_size, length(data)) AS INTEGER) AS size
FROM commits
WHERE
  revision > :after
  AND revision <= :through
ORDER BY
  revision
LIMIT :limit;

-- name: PageLegacyCommits :many
SELECT
  revision,
  CAST (
    coalesce(
      CASE
        WHEN length(data
      ) <= CAST (:max_bytes AS INTEGER
      ) THEN data
      END, x'') AS BLOB) AS data,
  format,
  CAST (length(data) AS INTEGER) AS size
FROM commits
WHERE
  revision > :after
  AND revision <= :through
ORDER BY
  revision
LIMIT :limit;

-- name: ReadLegacyCommitSize :one
SELECT
  CAST (length(data) AS INTEGER) AS size
FROM commits
WHERE
  revision = :revision;

-- name: ReadCommitSize :one
SELECT
  CAST (coalesce(payload_size, length(data)) AS INTEGER) AS size
FROM commits
WHERE
  revision = :revision;

-- name: DeleteUncommittedRoot :exec
DELETE
FROM roots
WHERE
  path = :path
  AND revision = 0;

-- name: UpdateWatermark :exec
UPDATE state
SET
  revision = :revision
WHERE
  revision = :previous;

-- name: UpdateRootRevision :exec
UPDATE roots
SET
  revision = :revision,
  reference = :reference
WHERE
  path = :path;

-- name: InsertCommit :exec
INSERT INTO commits(revision, data, format, payload_size)
VALUES
  (:revision, x'', 3, :payload_size);

-- name: InsertCommitChunk :exec
INSERT INTO commit_chunks(revision, ordinal, data)
VALUES
  (:revision, :ordinal, :data);

-- name: ReadCommitChunk :one
SELECT
  data
FROM commit_chunks
WHERE
  revision = :revision
  AND ordinal = :ordinal;

-- name: ReadChunkedCommitSize :one
SELECT
  payload_size
FROM commits
WHERE
  revision = :revision
  AND format = 3;

-- name: EnsureRoot :exec
INSERT
  OR IGNORE INTO roots(path, revision)
VALUES
  (:path, 0);

-- name: ReadClock :one
SELECT
  stamp
FROM clocks
WHERE
  root = :root
  AND path = :path;

-- name: UpsertClock :exec
INSERT INTO clocks(root, path, stamp)
VALUES
  (:root, :path, :stamp)
  ON CONFLICT(root, path) DO UPDATE
SET
  stamp = excluded.stamp;

-- name: ReadIncarnation :one
SELECT
  incarnation
FROM clocks
WHERE
  root = :root
  AND path = :path;

-- name: UpdateIncarnation :exec
UPDATE clocks
SET
  incarnation = :incarnation
WHERE
  root = :root
  AND path = :path;

-- name: DeleteSubtreeScan :exec
DELETE
FROM subtree_scans
WHERE
  root = :root
  AND entry = :entry;

-- name: UpsertSubtreeScan :exec
INSERT INTO subtree_scans(root, entry, path, scan)
VALUES
  (:root, :entry, :path, :scan)
  ON CONFLICT(root, entry) DO UPDATE
SET
  path = excluded.path,
  scan = excluded.scan;

-- name: DeleteRootSubtreeScans :exec
DELETE
FROM subtree_scans
WHERE
  root = :root;

-- name: UpdateRootScan :exec
UPDATE roots
SET
  scan = :scan
WHERE
  path = :path;

-- name: InsertEntry :exec
INSERT INTO entries(root, path, parent, object, data, extension)
VALUES
  (:root, :path, :parent, :object, :data, :extension);

-- name: DeleteEntry :exec
DELETE
FROM entries
WHERE
  id = :id;

-- name: UpdateEntry :exec
UPDATE entries
SET
  path = :path,
  parent = :parent,
  object = :object,
  data = :data,
  extension = :extension
WHERE
  id = :id;

-- name: HasSubtreeScan :one
SELECT
  CAST (EXISTS (
    SELECT
      1
    FROM subtree_scans
    WHERE
      root = :root AND entry = :entry AND path = :path
) AS INTEGER
) AS present;

-- name: AppendScanNode :exec
INSERT INTO scan_nodes(position, pending, path, path_order, node)
VALUES
  (:position, :pending, :path, :path_order, :node);

-- name: FindScanNodeByPath :one
SELECT position, node FROM scan_nodes WHERE path = :path;

-- name: PageScanNodesByPath :many
SELECT path_order, node FROM scan_nodes WHERE path_order > :after ORDER BY path_order LIMIT :limit;

-- name: ReadScanNode :one
SELECT
  node
FROM scan_nodes
WHERE
  position = :position;

-- name: NextScanDirectory :one
SELECT
  position,
  node
FROM scan_nodes
WHERE
  pending = 1
ORDER BY
  position
LIMIT 1;

-- name: StoreScannedDirectory :exec
UPDATE scan_nodes
SET
  pending = 0,
  node = :node
WHERE
  position = :position;

-- name: RewindScanNodes :exec
DELETE
FROM scan_nodes
WHERE
  position >= :first;

-- name: PageScanNodes :many
SELECT
  position,
  node
FROM scan_nodes
WHERE
  position > :after
ORDER BY
  position
LIMIT :limit;

-- name: AppendSelectionMark :exec
INSERT INTO selection_marks(position, path, mark) VALUES (:position, :path, :mark);

-- name: ReadSelectionMark :one
SELECT mark FROM selection_marks WHERE position = :position;

-- name: FindSelectionMark :one
SELECT mark FROM selection_marks WHERE path = :path;

-- name: InsertTypeStageCohort :exec
INSERT INTO type_stage_cohorts(position, key, cohort) VALUES (:position, :key, :cohort);

-- name: UpdateTypeStageCohort :exec
UPDATE type_stage_cohorts SET cohort = :cohort WHERE key = :key;

-- name: FindTypeStageCohort :one
SELECT cohort FROM type_stage_cohorts WHERE key = :key;

-- name: PageTypeStageCohorts :many
SELECT position, cohort FROM type_stage_cohorts WHERE position > :after ORDER BY position LIMIT :limit;

-- name: InsertCandidateStageNode :exec
INSERT INTO candidate_stage_nodes(position, entry, data) VALUES (:position, :entry, :data);

-- name: UpdateCandidateStageNode :exec
UPDATE candidate_stage_nodes SET data = :data WHERE entry = :entry;

-- name: ReadCandidateStageNode :one
SELECT data FROM candidate_stage_nodes WHERE entry = :entry;

-- name: PageCandidateStageNodes :many
SELECT position, data FROM candidate_stage_nodes WHERE position > :after ORDER BY position LIMIT :limit;

-- name: ReverseCandidateStageNodes :many
SELECT position, data FROM candidate_stage_nodes WHERE position < :before ORDER BY position DESC LIMIT :limit;

-- name: ReadCandidateStageObject :one
SELECT data FROM candidate_stage_objects WHERE object = :object;

-- name: WriteCandidateStageObject :exec
INSERT INTO candidate_stage_objects(object, data) VALUES (:object, :data) ON CONFLICT(object) DO UPDATE SET data = excluded.data;

-- name: InsertCandidateEstimateSelection :exec
INSERT OR IGNORE INTO candidate_estimate_selection(entry) VALUES (:entry);

-- name: FindCandidateEstimateSelection :one
SELECT entry FROM candidate_estimate_selection WHERE entry = :entry;

-- name: ReadCandidateEstimateObject :one
SELECT data FROM candidate_estimate_objects WHERE object = :object;

-- name: InsertCandidateEstimateObject :exec
INSERT INTO candidate_estimate_objects(position, object, data) VALUES (:position, :object, :data);

-- name: UpdateCandidateEstimateObject :exec
UPDATE candidate_estimate_objects SET data = :data WHERE object = :object;

-- name: PageCandidateEstimateObjects :many
SELECT position, data FROM candidate_estimate_objects WHERE position > :after ORDER BY position LIMIT :limit;

-- name: InsertCandidateStageIssue :exec
INSERT OR IGNORE INTO candidate_stage_issues(path) VALUES (:path);

-- name: FindCandidateStageIssue :one
SELECT path FROM candidate_stage_issues WHERE path = :path;

-- name: MftInsertRecord :exec
INSERT INTO mft_records(number,reference,directory,reparse,observation) VALUES (:number,:reference,:directory,:reparse,:observation);
-- name: MftInsertLink :exec
INSERT OR IGNORE INTO mft_links(parent,record,name) VALUES (:parent,:record,:name);
-- name: MftGetRecord :one
SELECT reference,directory,reparse,observation FROM mft_records WHERE number = :number;
-- name: MftHasRecord :one
SELECT number FROM mft_records WHERE number = :number;
-- name: MftInsertPath :exec
INSERT INTO mft_paths(position,record,path,parent) VALUES (:position,:record,:path,:parent);
-- name: MftNextPath :one
SELECT position,record,path,parent FROM mft_paths WHERE expanded = 0 ORDER BY position LIMIT 1;
-- name: MftFinishPath :exec
UPDATE mft_paths SET expanded = 1 WHERE position = :position;
-- name: MftVisitDirectory :exec
INSERT INTO mft_seen_dirs(reference) VALUES (:reference);
-- name: MftPageLinks :many
SELECT record,name FROM mft_links WHERE parent = :parent AND (record > :after_record OR (record = :after_record AND name > :after_name)) ORDER BY record,name LIMIT :limit;
-- name: MftPagePaths :many
SELECT position,record,path,parent FROM mft_paths WHERE position > :after ORDER BY position LIMIT :limit;

-- name: MftInsertExpectedLink :exec
INSERT OR IGNORE INTO mft_expected_links(parent,record,name) VALUES (:parent,:record,:name);
-- name: MftFindMissingExpectedLink :one
SELECT e.record FROM mft_expected_links AS e JOIN mft_seen_dirs AS d ON d.reference=e.parent LEFT JOIN mft_links AS l ON l.parent=e.parent AND l.record=e.record AND l.name=e.name WHERE l.record IS NULL LIMIT 1;
