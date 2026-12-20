-- Station production shares the universe WAL. A completed reservation is
-- immutable and keeps the original end time even when the installer cancels.
CREATE TABLE IF NOT EXISTS manufacturing_blueprints(
 item_id INTEGER PRIMARY KEY REFERENCES items(id),
 material_level INTEGER NOT NULL DEFAULT 0 CHECK(material_level BETWEEN -100 AND 1000000),
 productivity_level INTEGER NOT NULL DEFAULT 0 CHECK(productivity_level BETWEEN -100 AND 1000000),
 licensed_runs INTEGER NOT NULL DEFAULT -1 CHECK(licensed_runs BETWEEN -1 AND 2147483647)
);
CREATE TABLE IF NOT EXISTS manufacturing_jobs(
 job_id INTEGER PRIMARY KEY,
 character_id INTEGER NOT NULL REFERENCES characters(id),
 station_id INTEGER NOT NULL CHECK(station_id>0),
 line_id INTEGER NOT NULL CHECK(line_id>0),
 blueprint_id INTEGER NOT NULL REFERENCES items(id),
 blueprint_type INTEGER NOT NULL CHECK(blueprint_type>0),
 product_type INTEGER NOT NULL CHECK(product_type>0),
 runs INTEGER NOT NULL CHECK(runs BETWEEN 1 AND 2147483647),
 quantity INTEGER NOT NULL CHECK(quantity BETWEEN 1 AND 2147483647),
 cost_minor INTEGER NOT NULL CHECK(cost_minor>0),
 installed_at INTEGER NOT NULL CHECK(installed_at>0),
 starts_at INTEGER NOT NULL CHECK(starts_at>=installed_at),
 ends_at INTEGER NOT NULL CHECK(ends_at>starts_at),
 status INTEGER NOT NULL DEFAULT 0 CHECK(status IN (0,1,2)),
 completed_at INTEGER,
 output_item INTEGER REFERENCES items(id),
 CHECK((status=0 AND completed_at IS NULL AND output_item IS NULL)
    OR (status=1 AND completed_at IS NOT NULL AND completed_at>=ends_at AND output_item IS NOT NULL)
    OR (status=2 AND completed_at IS NOT NULL AND completed_at>=installed_at AND output_item IS NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS manufacturing_active_print ON manufacturing_jobs(blueprint_id) WHERE status=0;
CREATE INDEX IF NOT EXISTS manufacturing_line_schedule ON manufacturing_jobs(station_id,line_id,ends_at);
CREATE INDEX IF NOT EXISTS manufacturing_line_busy ON manufacturing_jobs(station_id,ends_at,line_id);
CREATE INDEX IF NOT EXISTS manufacturing_owner ON manufacturing_jobs(character_id,status,job_id);
CREATE INDEX IF NOT EXISTS manufacturing_history ON manufacturing_jobs(character_id,job_id DESC) WHERE status<>0;
CREATE TABLE IF NOT EXISTS manufacturing_inputs(
 job_id INTEGER NOT NULL REFERENCES manufacturing_jobs(job_id),
 item_id INTEGER NOT NULL REFERENCES items(id),
 type_id INTEGER NOT NULL CHECK(type_id>0),
 quantity INTEGER NOT NULL CHECK(quantity>0),
 PRIMARY KEY(job_id,item_id)
) WITHOUT ROWID;
-- Persist the agreed return even across a catalog update or restart.
-- A cancellation forfeits these inputs along with the rest of the bill.
CREATE TABLE IF NOT EXISTS manufacturing_tool_returns(
 job_id INTEGER NOT NULL REFERENCES manufacturing_jobs(job_id),
 type_id INTEGER NOT NULL CHECK(type_id>0),
 quantity INTEGER NOT NULL CHECK(quantity BETWEEN 1 AND 40),
 damage_tenths INTEGER NOT NULL CHECK(damage_tenths BETWEEN 1 AND 999),
 PRIMARY KEY(job_id,type_id)
) WITHOUT ROWID;
-- Any inventory path (including trade, repackaging and trash) must leave
-- the installed item alone. Completion releases custody within its own tx.
CREATE TRIGGER IF NOT EXISTS manufacturing_lock_item BEFORE UPDATE ON items
 WHEN OLD.location_id BETWEEN 60000000 AND 60999999
 AND EXISTS(SELECT 1 FROM manufacturing_jobs WHERE status=0 AND blueprint_id=OLD.id)
 BEGIN SELECT RAISE(ABORT,'blueprint in use'); END;
CREATE TRIGGER IF NOT EXISTS manufacturing_lock_meta BEFORE UPDATE ON item_metadata
 WHEN OLD.flag_id=100 AND EXISTS(SELECT 1 FROM manufacturing_jobs WHERE status=0 AND blueprint_id=OLD.item_id)
 BEGIN SELECT RAISE(ABORT,'blueprint in use'); END;
CREATE TRIGGER IF NOT EXISTS manufacturing_keep_meta BEFORE DELETE ON item_metadata
 WHEN OLD.flag_id=100 AND EXISTS(SELECT 1 FROM manufacturing_jobs WHERE status=0 AND blueprint_id=OLD.item_id)
 BEGIN SELECT RAISE(ABORT,'blueprint in use'); END;
CREATE TRIGGER IF NOT EXISTS manufacturing_job_close BEFORE UPDATE ON manufacturing_jobs
 WHEN OLD.status<>0 OR NEW.status=0 OR OLD.job_id<>NEW.job_id OR OLD.character_id<>NEW.character_id
   OR OLD.blueprint_id<>NEW.blueprint_id OR OLD.blueprint_type<>NEW.blueprint_type
   OR OLD.station_id<>NEW.station_id OR OLD.line_id<>NEW.line_id OR OLD.product_type<>NEW.product_type
   OR OLD.runs<>NEW.runs OR OLD.quantity<>NEW.quantity OR OLD.cost_minor<>NEW.cost_minor
   OR OLD.installed_at<>NEW.installed_at OR OLD.starts_at<>NEW.starts_at OR OLD.ends_at<>NEW.ends_at
 BEGIN SELECT RAISE(ABORT,'immutable factory reservation'); END;
-- One-time repairs to pre-release manufacturing data, committed with their receipts.
CREATE TABLE IF NOT EXISTS manufacturing_upgrades(
 name TEXT PRIMARY KEY
) WITHOUT ROWID;
