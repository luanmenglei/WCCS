ALTER TABLE rooms ADD COLUMN machine_prefix text;
ALTER TABLE rooms ADD COLUMN ip_network cidr;
ALTER TABLE rooms ADD CHECK (ip_network IS NULL OR machine_prefix IS NOT NULL);
CREATE UNIQUE INDEX rooms_machine_prefix ON rooms(machine_prefix);
CREATE INDEX IF NOT EXISTS devices_observed_seat_ip ON devices(observed_ip)
    WHERE credential_hash IS NOT NULL AND NOT excluded;

CREATE VIEW seat_device_evidence AS
SELECT d.id, d.observed_ip, d.needs_review, d.last_seen, a.machine_name,
       regexp_replace(upper(a.machine_name), '-0*([0-9]+)$', '-\1') AS seat_name
FROM devices d LEFT JOIN image_applications a
  ON a.id=d.application_id AND a.device_id=d.id AND a.status='approved'
WHERE d.credential_hash IS NOT NULL AND NOT d.excluded;

CREATE FUNCTION match_seat(prefix text, network cidr, seat_no integer, fixed_ip text, editing_room text)
RETURNS TABLE(device_id text, observed_ip text, issue text) LANGUAGE sql STABLE AS $$
    SELECT d.id, d.observed_ip, CASE
        WHEN prefix IS NOT NULL AND (d.last_seen IS NULL OR d.observed_ip IS NULL) THEN 'no_heartbeat'
        WHEN network IS NOT NULL AND NOT (d.observed_ip::inet <<= network) THEN 'outside_range'
        WHEN EXISTS (SELECT 1 FROM devices x WHERE x.id<>d.id AND x.observed_ip=d.observed_ip
                     AND x.credential_hash IS NOT NULL AND NOT x.excluded) THEN 'duplicate_ip'
        WHEN d.needs_review THEN 'address_review' END
    FROM seat_device_evidence d
    WHERE (prefix IS NOT NULL AND d.seat_name=upper(prefix)||'-'||seat_no::text)
       OR (prefix IS NULL AND d.observed_ip=fixed_ip AND NOT EXISTS (
           SELECT 1 FROM rooms r WHERE r.id<>editing_room AND r.machine_prefix=regexp_replace(upper(d.machine_name), '-[0-9]+$', '')
             AND d.machine_name ~ '-[0-9]+$'))
$$;

CREATE VIEW seat_candidates AS
SELECT s.id AS seat_id, s.room_id, m.* FROM seats s JOIN rooms r ON r.id=s.room_id
CROSS JOIN LATERAL match_seat(r.machine_prefix,r.ip_network,s.number,s.expected_ip,r.id) m;

CREATE VIEW bound_seat_devices AS
SELECT c.seat_id, c.room_id, c.device_id FROM seat_candidates c
WHERE c.issue IS NULL AND NOT EXISTS (
    SELECT 1 FROM seat_candidates other WHERE other.seat_id=c.seat_id AND other.device_id<>c.device_id);

CREATE OR REPLACE FUNCTION device_room_scope(device text) RETURNS text[] LANGUAGE sql STABLE AS $$
    SELECT array_agg(DISTINCT room_id ORDER BY room_id) FROM bound_seat_devices WHERE device_id=device
$$;

UPDATE schema_version SET version=22;
