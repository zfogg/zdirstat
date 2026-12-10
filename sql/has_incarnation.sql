SELECT
  EXISTS (
  SELECT
    1
  FROM pragma_table_info('clocks')
  WHERE
    name = 'incarnation'
);
