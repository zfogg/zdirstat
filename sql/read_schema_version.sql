SELECT
  application_id,
  user_version,
  NOT EXISTS (
  SELECT
    1
  FROM sqlite_schema
)
FROM pragma_application_id(),
  pragma_user_version();
