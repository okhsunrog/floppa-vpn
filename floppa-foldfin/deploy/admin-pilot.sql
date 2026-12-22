-- Run once after migration 0027 and before registering the first pilot node.
-- Disabling a plan revokes its existing Foldfin credentials across all regions.
DO $pilot$
BEGIN
    LOCK TABLE plans IN SHARE ROW EXCLUSIVE MODE NOWAIT;
    IF NOT EXISTS (SELECT 1 FROM plans WHERE name = 'admin' AND NOT is_public) THEN
        RAISE EXCEPTION 'Foldfin pilot requires an existing private admin plan';
    END IF;

    UPDATE plans SET foldfin_enabled = (name = 'admin')
    WHERE foldfin_enabled IS DISTINCT FROM (name = 'admin');
END;
$pilot$;
