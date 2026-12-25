CREATE
INDEX files_by_extension
  ON entries(root_id, extension, id)
WHERE
  extension IS NOT NULL;
