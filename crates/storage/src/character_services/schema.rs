use super::super::Result;
use rusqlite::Transaction;

pub(crate) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE local_currency_policy(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        isk_minor_units_per_unit INTEGER NOT NULL CHECK(isk_minor_units_per_unit=100),
        aur_minor_units_per_unit INTEGER NOT NULL CHECK(aur_minor_units_per_unit=100)
      );
      INSERT INTO local_currency_policy VALUES(1,1,100,100);
      CREATE TABLE alliance_profiles(
        alliance_id INTEGER PRIMARY KEY CHECK(alliance_id>0),
        short_name TEXT NOT NULL CHECK(length(short_name)<=4096)
      );
      CREATE TABLE corporation_affiliations(
        corporation_id INTEGER PRIMARY KEY CHECK(corporation_id>0),
        alliance_id INTEGER REFERENCES alliance_profiles(alliance_id) CHECK(alliance_id IS NULL OR alliance_id>0),
        alliance_member_start_filetime INTEGER CHECK(alliance_member_start_filetime IS NULL OR alliance_member_start_filetime>0),
        war_faction_id INTEGER CHECK(war_faction_id IS NULL OR war_faction_id>0),
        policy_version INTEGER NOT NULL CHECK(policy_version>0),
        CHECK((alliance_id IS NULL AND alliance_member_start_filetime IS NULL)
          OR (alliance_id IS NOT NULL AND alliance_member_start_filetime IS NOT NULL))
      );
      CREATE TABLE current_corporation_memberships(
        character_id INTEGER PRIMARY KEY REFERENCES characters(id),
        corporation_id INTEGER NOT NULL REFERENCES corporation_affiliations(corporation_id),
        start_filetime INTEGER NOT NULL CHECK(typeof(start_filetime)='integer' AND start_filetime>0),
        title TEXT NOT NULL CHECK(length(title)<=4096),
        role_masks BLOB NOT NULL CHECK(typeof(role_masks)='blob' AND length(role_masks)=80)
      );
      CREATE INDEX current_corporation_memberships_corporation ON current_corporation_memberships(corporation_id,character_id);
      CREATE TABLE character_service_initializations(
        character_id INTEGER PRIMARY KEY REFERENCES characters(id),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        initialized_filetime INTEGER NOT NULL CHECK(typeof(initialized_filetime)='integer' AND initialized_filetime>0)
      );
      CREATE TABLE character_security(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        rating REAL NOT NULL CHECK(typeof(rating) IN ('real','integer') AND rating BETWEEN -1.0e308 AND 1.0e308)
      );
      CREATE TABLE character_bounties(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        minor_units INTEGER NOT NULL CHECK(typeof(minor_units)='integer' AND minor_units>=0)
      );
      CREATE TABLE item_custom_names(
        item_id INTEGER PRIMARY KEY REFERENCES items(id),
        custom_name TEXT CHECK(custom_name IS NULL OR length(custom_name)<=4096)
      );
      CREATE TABLE character_interior_placements(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        world_space_id INTEGER CHECK(world_space_id IS NULL OR (typeof(world_space_id)='integer' AND world_space_id>0))
      );
      CREATE TABLE mailbox_messages(message_id INTEGER PRIMARY KEY AUTOINCREMENT,character_id INTEGER NOT NULL REFERENCES character_service_initializations(character_id),sender_id INTEGER NOT NULL CHECK(sender_id>0),subject TEXT NOT NULL CHECK(length(subject)<=4096),body TEXT NOT NULL CHECK(length(body)<=10000),delivered_filetime INTEGER NOT NULL CHECK(typeof(delivered_filetime)='integer' AND delivered_filetime>0),read_filetime INTEGER CHECK(read_filetime IS NULL OR (typeof(read_filetime)='integer' AND read_filetime>=delivered_filetime)),to_characters TEXT NOT NULL DEFAULT '',to_list INTEGER,to_corporation INTEGER);
      CREATE INDEX mailbox_unread ON mailbox_messages(character_id,read_filetime,delivered_filetime);
      CREATE TABLE calendar_events(
        event_id INTEGER PRIMARY KEY AUTOINCREMENT,
        character_id INTEGER NOT NULL REFERENCES character_service_initializations(character_id),
        starts_filetime INTEGER NOT NULL CHECK(typeof(starts_filetime)='integer' AND starts_filetime>0),
        ends_filetime INTEGER NOT NULL CHECK(typeof(ends_filetime)='integer' AND ends_filetime>=starts_filetime),
        visible INTEGER NOT NULL CHECK(visible IN (0,1)), cancelled INTEGER NOT NULL CHECK(cancelled IN (0,1))
      );
      CREATE INDEX calendar_upcoming ON calendar_events(character_id,visible,cancelled,starts_filetime);
      CREATE TABLE notification_records(
        notification_id INTEGER PRIMARY KEY AUTOINCREMENT,
        character_id INTEGER NOT NULL REFERENCES character_service_initializations(character_id),
        event_type_id INTEGER NOT NULL CHECK(event_type_id>0), body TEXT NOT NULL CHECK(length(body)<=4096),
        created_filetime INTEGER NOT NULL CHECK(typeof(created_filetime)='integer' AND created_filetime>0),
        processed_filetime INTEGER CHECK(processed_filetime IS NULL OR (typeof(processed_filetime)='integer' AND processed_filetime>=created_filetime))
      );
      CREATE INDEX notification_unprocessed ON notification_records(character_id,processed_filetime,created_filetime);
      CREATE TABLE petition_messages(
        message_id INTEGER PRIMARY KEY AUTOINCREMENT,
        character_id INTEGER NOT NULL REFERENCES character_service_initializations(character_id),
        body TEXT NOT NULL CHECK(length(body)<=4096),
        created_filetime INTEGER NOT NULL CHECK(typeof(created_filetime)='integer' AND created_filetime>0),
        acknowledged_filetime INTEGER CHECK(acknowledged_filetime IS NULL OR (typeof(acknowledged_filetime)='integer' AND acknowledged_filetime>=created_filetime))
      );
      CREATE INDEX petition_waiting ON petition_messages(character_id,acknowledged_filetime,created_filetime);
      CREATE TABLE account_aur_balances(
        account_id INTEGER PRIMARY KEY REFERENCES accounts(id),
        minor_units INTEGER NOT NULL CHECK(typeof(minor_units)='integer' AND minor_units>=0),
        policy_version INTEGER NOT NULL CHECK(policy_version=1)
      );
      CREATE TABLE account_aur_entries(
        operation TEXT PRIMARY KEY CHECK(length(operation) BETWEEN 1 AND 256),
        account_id INTEGER NOT NULL REFERENCES account_aur_balances(account_id),
        delta_minor_units INTEGER NOT NULL CHECK(typeof(delta_minor_units)='integer' AND delta_minor_units<>0),
        balance_after INTEGER NOT NULL CHECK(typeof(balance_after)='integer' AND balance_after>=0)
      );
      CREATE TABLE tutorial_catalog_state(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        disabled_no_offerings INTEGER NOT NULL CHECK(disabled_no_offerings=1),
        policy_version INTEGER NOT NULL CHECK(policy_version=1)
      );
      INSERT INTO tutorial_catalog_state VALUES(1,1,1);
      CREATE TABLE character_tutorial_policy(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        policy_version INTEGER NOT NULL CHECK(policy_version=1), disabled INTEGER NOT NULL CHECK(disabled=1),
        configured_filetime INTEGER NOT NULL CHECK(typeof(configured_filetime)='integer' AND configured_filetime>0)
      );
      CREATE TABLE character_tutorial_events(
        event_id INTEGER PRIMARY KEY AUTOINCREMENT,
        character_id INTEGER NOT NULL REFERENCES character_tutorial_policy(character_id),
        event_type_id INTEGER NOT NULL CHECK(event_type_id=158),
        tutorial_id INTEGER CHECK(tutorial_id IS NULL), page_id INTEGER CHECK(page_id IS NULL),
        occurred_filetime INTEGER NOT NULL CHECK(typeof(occurred_filetime)='integer' AND occurred_filetime>0),
        policy_version INTEGER NOT NULL CHECK(policy_version=1)
      );
      CREATE INDEX character_tutorial_events_owned ON character_tutorial_events(character_id,event_id);
    "#)?;
    for (table, key, owner, context) in [
        (
            "current_corporation_memberships",
            "character_id",
            "character_id",
            true,
        ),
        (
            "character_service_initializations",
            "character_id",
            "character_id",
            false,
        ),
        ("character_security", "character_id", "character_id", false),
        ("character_bounties", "character_id", "character_id", false),
        (
            "character_interior_placements",
            "character_id",
            "character_id",
            true,
        ),
        ("calendar_events", "event_id", "character_id", false),
        (
            "notification_records",
            "notification_id",
            "character_id",
            false,
        ),
        ("petition_messages", "message_id", "character_id", false),
        (
            "character_tutorial_policy",
            "character_id",
            "character_id",
            false,
        ),
        (
            "character_tutorial_events",
            "event_id",
            "character_id",
            false,
        ),
    ] {
        guard_key(tx, table, key)?;
        if key != owner {
            tx.execute_batch(&format!("CREATE TRIGGER service_{table}_owner_immutable BEFORE UPDATE ON {table} WHEN NEW.{owner}<>OLD.{owner} BEGIN SELECT RAISE(ABORT,'service owner is immutable'); END;"))?;
        }
        for action in ["INSERT", "UPDATE", "DELETE"] {
            let row = if action == "INSERT" { "NEW" } else { "OLD" };
            let revision = if context {
                "context_revision=context_revision+1,data_revision=data_revision+1"
            } else {
                "data_revision=data_revision+1"
            };
            tx.execute_batch(&format!("CREATE TRIGGER service_{table}_{action} AFTER {action} ON {table} BEGIN UPDATE character_runtime SET {revision} WHERE character_id={row}.{owner}; END;"))?;
        }
    }
    for (table, key) in [
        ("corporation_affiliations", "corporation_id"),
        ("alliance_profiles", "alliance_id"),
        ("item_custom_names", "item_id"),
        ("account_aur_balances", "account_id"),
        ("account_aur_entries", "operation"),
        ("tutorial_catalog_state", "singleton"),
        ("local_currency_policy", "singleton"),
    ] {
        guard_key(tx, table, key)?;
    }
    for action in ["INSERT", "UPDATE", "DELETE"] {
        let row = if action == "INSERT" { "NEW" } else { "OLD" };
        tx.execute_batch(&format!("CREATE TRIGGER service_affiliation_{action} AFTER {action} ON corporation_affiliations BEGIN UPDATE character_runtime SET context_revision=context_revision+1,data_revision=data_revision+1 WHERE character_id IN (SELECT character_id FROM current_corporation_memberships WHERE corporation_id={row}.corporation_id); END;
          CREATE TRIGGER service_itemname_{action} AFTER {action} ON item_custom_names BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT owner_id FROM items WHERE id={row}.item_id) OR active_ship_id={row}.item_id; END;
          CREATE TRIGGER service_aur_{action} AFTER {action} ON account_aur_balances BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (SELECT id FROM characters WHERE account_id={row}.account_id); END;"))?;
        tx.execute_batch(&format!("CREATE TRIGGER service_aur_entry_{action} AFTER {action} ON account_aur_entries BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN (SELECT id FROM characters WHERE account_id={row}.account_id); END;"))?;
        tx.execute_batch(&format!("CREATE TRIGGER service_alliance_{action} AFTER {action} ON alliance_profiles BEGIN UPDATE character_runtime SET context_revision=context_revision+1,data_revision=data_revision+1 WHERE character_id IN (SELECT m.character_id FROM current_corporation_memberships m JOIN corporation_affiliations a ON a.corporation_id=m.corporation_id WHERE a.alliance_id={row}.alliance_id); END;"))?;
    }
    for table in [
        "character_service_initializations",
        "tutorial_catalog_state",
        "account_aur_entries",
        "local_currency_policy",
    ] {
        for action in ["UPDATE", "DELETE"] {
            tx.execute_batch(&format!("CREATE TRIGGER service_{table}_immutable_{action} BEFORE {action} ON {table} BEGIN SELECT RAISE(ABORT,'service policy or receipt is immutable'); END;"))?;
        }
    }
    Ok(())
}

fn guard_key(tx: &Transaction<'_>, table: &str, key: &str) -> Result<()> {
    tx.execute_batch(&format!("CREATE TRIGGER service_{table}_no_replace BEFORE INSERT ON {table} WHEN EXISTS(SELECT 1 FROM {table} WHERE {key}=NEW.{key}) BEGIN SELECT RAISE(ABORT,'service authority cannot be replaced'); END;
      CREATE TRIGGER service_{table}_key_immutable BEFORE UPDATE ON {table} WHEN NEW.{key}<>OLD.{key} BEGIN SELECT RAISE(ABORT,'service identity is immutable'); END;"))?;
    Ok(())
}
