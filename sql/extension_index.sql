CREATE
INDEX files_by_extension
  ON entries(root, extension, id)
WHERE
  extension IS NOT NULL;
