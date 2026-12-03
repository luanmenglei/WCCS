ALTER TABLE distribution_devices ADD COLUMN last_job_id text;
UPDATE schema_version SET version=23;
